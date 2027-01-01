package com.pocket4d.mobile.ui

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.Matrix
import android.media.ExifInterface
import android.util.LruCache
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.data.RemoteFileErrorKind
import com.pocket4d.mobile.data.RemoteFileException
import com.pocket4d.mobile.data.RemoteFileTransfer
import com.pocket4d.mobile.ui.theme.P4dSpace
import com.pocket4d.mobile.ui.theme.p4dColors
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.isActive
import kotlinx.coroutines.withContext
import java.io.File
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.min
import kotlin.math.roundToInt

internal const val THREAD_ATTACHMENT_VIRTUAL_PREFIX = ".p4d-thread-attachments"

internal val RASTER_IMAGE_EXTENSIONS = setOf("png", "jpg", "jpeg", "webp", "gif", "bmp")
internal val SUPPORTED_IMAGE_EXTENSIONS = RASTER_IMAGE_EXTENSIONS + "svg"

private val INLINE_MD_IMAGE_REGEX = Regex("""!\[([^]]*)]\(([^)]+)\)""")
private val SHA256_PREFIX_HEX_REGEX = Regex("^[0-9a-fA-F]{24,}$")

internal data class MarkdownImageLoadContext(
    val hostId: String,
    val sharedWorkspaceId: String,
    val workspaceRootPath: String? = null,
    val workspaceName: String? = null,
    val canLoadWorkspaceImages: Boolean = false,
)

internal data class ExtractedMarkdownImage(
    val alt: String,
    val rawUrl: String,
    val resolvedRelativePath: String,
    val isRaster: Boolean,
)

internal fun isSupportedImageExtension(pathOrName: String): Boolean {
    val clean = pathOrName.substringBefore('#').substringBefore('?').trim()
    val leaf = clean.replace('\\', '/').substringAfterLast('/')
    val dot = leaf.lastIndexOf('.')
    if (dot <= 0 || dot >= leaf.lastIndex) return false
    val ext = leaf.substring(dot + 1).lowercase(Locale.ROOT)
    return ext in SUPPORTED_IMAGE_EXTENSIONS
}

internal fun isRasterImagePath(pathOrName: String): Boolean {
    val clean = pathOrName.substringBefore('#').substringBefore('?').trim()
    val leaf = clean.replace('\\', '/').substringAfterLast('/')
    val dot = leaf.lastIndexOf('.')
    if (dot <= 0 || dot >= leaf.lastIndex) return false
    val ext = leaf.substring(dot + 1).lowercase(Locale.ROOT)
    return ext in RASTER_IMAGE_EXTENSIONS
}

internal fun inferImageMimeFromExtension(pathOrName: String): String? {
    val clean = pathOrName.substringBefore('#').substringBefore('?').trim()
    val leaf = clean.replace('\\', '/').substringAfterLast('/')
    val dot = leaf.lastIndexOf('.')
    if (dot <= 0 || dot >= leaf.lastIndex) return null
    return when (leaf.substring(dot + 1).lowercase(Locale.ROOT)) {
        "png" -> "image/png"
        "jpg", "jpeg" -> "image/jpeg"
        "webp" -> "image/webp"
        "gif" -> "image/gif"
        "bmp" -> "image/bmp"
        "svg" -> "image/svg+xml"
        else -> null
    }
}

internal fun isThreadAttachmentVirtualPath(relativePath: String): Boolean {
    val trimmed = relativePath.trim().replace('\\', '/')
    val first = trimmed.split('/').firstOrNull { it.isNotEmpty() && it != "." } ?: return false
    return first == THREAD_ATTACHMENT_VIRTUAL_PREFIX
}

internal fun buildThreadAttachmentVirtualPath(threadId: String, relPath: String): String? {
    val tid = threadId.trim()
    if (tid.isEmpty() || tid == "." || tid == ".." || tid.contains('/') || tid.contains('\\') || tid.contains(':')) {
        return null
    }
    if (tid.any { it.code < 0x20 || it.code == 0x7F }) return null
    val validRel = RemoteFileTransfer.validateRelativePath(relPath) ?: return null
    return "$THREAD_ATTACHMENT_VIRTUAL_PREFIX/$tid/$validRel"
}

internal fun buildThreadAttachmentThumbVirtualPath(threadId: String, sha256: String): String? {
    val cleanSha = sha256.trim().lowercase(Locale.ROOT)
    if (!SHA256_PREFIX_HEX_REGEX.matches(cleanSha)) return null
    return buildThreadAttachmentVirtualPath(threadId, "thumbs/${cleanSha.take(24)}.png")
}

internal fun computeThumbnailAspectDp(
    width: Int,
    height: Int,
    maxWidthDp: Float = 200f,
    maxHeightDp: Float = 180f,
): Pair<Float, Float> {
    if (width <= 0 || height <= 0) {
        return min(172f, maxWidthDp) to min(124f, maxHeightDp)
    }
    val w = width.toFloat()
    val h = height.toFloat()
    val scale = min(maxWidthDp / w, maxHeightDp / h).coerceAtMost(1f)
    val dispW = (w * scale).coerceIn(min(56f, maxWidthDp), maxWidthDp)
    val dispH = (h * scale).coerceIn(min(56f, maxHeightDp), maxHeightDp)
    return dispW to dispH
}

/**
 * Extracts resolvable local/workspace Markdown image references `![alt](url)` while skipping
 * fenced code blocks and deduplicating by resolved relative path (`WO-208`).
 */
internal fun extractInlineMarkdownImages(
    markdown: String,
    workspaceRootPath: String? = null,
    workspaceName: String? = null,
): List<ExtractedMarkdownImage> {
    if (markdown.isBlank() || !markdown.contains("![")) return emptyList()
    val out = ArrayList<ExtractedMarkdownImage>()
    val seen = HashSet<String>()
    var activeFence: String? = null

    for (line in markdown.lines()) {
        val trimmed = line.trimStart()
        if (activeFence != null) {
            if (trimmed.startsWith(activeFence)) {
                activeFence = null
            }
            continue
        }
        if (trimmed.startsWith("```") || trimmed.startsWith("~~~")) {
            activeFence = trimmed.take(3)
            continue
        }
        for (match in INLINE_MD_IMAGE_REGEX.findAll(line)) {
            val alt = match.groupValues[1].trim()
            val rawUrl = match.groupValues[2].trim()
            if (isWebOrExternalLink(rawUrl)) continue
            val resolved = resolveRemoteFileLink(
                rawUrl = rawUrl,
                workspaceRootPath = workspaceRootPath,
                workspaceName = workspaceName,
            ) ?: if (!workspaceRootPath.isNullOrBlank() && !workspaceName.isNullOrBlank()) {
                resolveRemoteFileLink(
                    rawUrl = rawUrl,
                    workspaceRootPath = null,
                    workspaceName = workspaceName,
                )
            } else {
                null
            } ?: continue
            if (!isSupportedImageExtension(resolved)) continue
            if (seen.add(resolved)) {
                out.add(
                    ExtractedMarkdownImage(
                        alt = alt,
                        rawUrl = rawUrl,
                        resolvedRelativePath = resolved,
                        isRaster = isRasterImagePath(resolved),
                    )
                )
            }
        }
    }
    return out
}

/**
 * Per-host generation-guarded, in-flight deduplicated async value cache (`WO-208`).
 * Bumping a host's generation in [clearHost] atomically evicts cached entries, cancels & removes
 * matching in-flight jobs, and guarantees a stale/revoked host load can NEVER repopulate the cache.
 */
internal class HostScopedAsyncValueCache<V : Any>(
    private val scope: CoroutineScope,
    private val getCachedValue: (key: String) -> V?,
    private val putCachedValue: (key: String, value: V) -> Unit,
    private val removeKeysWithPrefix: (prefix: String) -> Unit,
    private val onDiscardStaleValue: (V) -> Unit = {},
) {
    private data class InFlightEntry<V>(
        val generation: Long,
        val deferred: Deferred<V?>,
    )

    private val lock = Any()
    private val hostGeneration = ConcurrentHashMap<String, AtomicLong>()
    private val inFlight = ConcurrentHashMap<String, InFlightEntry<V>>()

    fun generationOf(hostId: String): Long =
        hostGeneration.computeIfAbsent(hostId) { AtomicLong(0L) }.get()

    fun inFlightCount(): Int = inFlight.size

    fun getCached(key: String): V? = synchronized(lock) { getCachedValue(key) }

    fun clearHost(hostId: String) {
        val prefix = "$hostId|"
        val toCancel: List<Deferred<V?>>
        synchronized(lock) {
            hostGeneration.computeIfAbsent(hostId) { AtomicLong(0L) }.incrementAndGet()
            removeKeysWithPrefix(prefix)
            toCancel = inFlight.entries
                .filter { it.key.startsWith(prefix) }
                .mapNotNull { entry ->
                    if (inFlight.remove(entry.key, entry.value)) entry.value.deferred else null
                }
        }
        toCancel.forEach { it.cancel() }
    }

    suspend fun getOrLoad(
        hostId: String,
        key: String,
        loader: suspend () -> V?,
    ): V? {
        val entry: InFlightEntry<V> = synchronized(lock) {
            getCachedValue(key)?.let { return it }
            val startGen = generationOf(hostId)
            val existing = inFlight[key]
            if (existing != null && existing.generation == startGen && existing.deferred.isActive) {
                existing
            } else {
                lateinit var created: InFlightEntry<V>
                val deferred = scope.async(start = CoroutineStart.LAZY) {
                    try {
                        val loaded = loader()
                        if (loaded != null) {
                            val committed = synchronized(lock) {
                                if (generationOf(hostId) == startGen) {
                                    putCachedValue(key, loaded)
                                    true
                                } else {
                                    false
                                }
                            }
                            if (!committed) {
                                onDiscardStaleValue(loaded)
                                return@async null
                            }
                        }
                        loaded
                    } finally {
                        inFlight.remove(key, created)
                    }
                }
                created = InFlightEntry(generation = startGen, deferred = deferred)
                inFlight[key] = created
                created
            }
        }
        entry.deferred.start()
        val result = try {
            entry.deferred.await()
        } catch (ce: CancellationException) {
            if (!currentCoroutineContext().isActive) throw ce
            return null
        } catch (_: Throwable) {
            return null
        }
        return if (result != null && generationOf(hostId) == entry.generation) {
            result
        } else {
            null
        }
    }
}

/**
 * Bounded in-memory LruCache + in-flight deduplicated remote image thumbnail loader (`WO-208`).
 * Ensures smooth LazyColumn scrolling with zero redundant Peer RPC fetches on recomposition,
 * while strictly isolating per-host generations across host revocation/removal.
 */
internal object ChatImageThumbnailCache {
    private const val MAX_MEMORY_BYTES = 24 * 1024 * 1024 // 24 MiB decoded thumbnail cache
    private const val THUMB_MAX_EDGE_PX = 512

    private val loaderScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val bitmapCache = object : LruCache<String, Bitmap>(MAX_MEMORY_BYTES) {
        override fun sizeOf(key: String, value: Bitmap): Int =
            value.allocationByteCount.coerceAtLeast(1024)
    }
    private val cache = HostScopedAsyncValueCache<Bitmap>(
        scope = loaderScope,
        getCachedValue = { key -> bitmapCache.get(key) },
        putCachedValue = { key, bmp -> bitmapCache.put(key, bmp) },
        removeKeysWithPrefix = { prefix ->
            val snap = bitmapCache.snapshot()
            snap.keys.filter { it.startsWith(prefix) }.forEach { bitmapCache.remove(it) }
        },
        onDiscardStaleValue = { bmp ->
            if (!bmp.isRecycled) bmp.recycle()
        },
    )

    fun cacheKey(hostId: String, sharedWorkspaceId: String, path: String): String =
        "$hostId|$sharedWorkspaceId|$path"

    fun getCached(hostId: String, sharedWorkspaceId: String, path: String): Bitmap? =
        cache.getCached(cacheKey(hostId, sharedWorkspaceId, path))

    fun clearHost(hostId: String) {
        cache.clearHost(hostId)
    }

    suspend fun loadThumbnail(
        context: Context,
        hostId: String,
        sharedWorkspaceId: String,
        primaryPath: String,
        fallbackPath: String? = null,
    ): Bitmap? {
        if (hostId.isBlank() || sharedWorkspaceId.isBlank() || primaryPath.isBlank()) return null
        val key = cacheKey(hostId, sharedWorkspaceId, primaryPath)
        val appCtx = context.applicationContext
        return cache.getOrLoad(hostId = hostId, key = key) {
            val cached = try {
                RemoteFileTransfer.fetchOriginalToCache(
                    context = appCtx,
                    hostId = hostId,
                    sharedWorkspaceId = sharedWorkspaceId,
                    relativePath = primaryPath,
                )
            } catch (e: RemoteFileException) {
                if (fallbackPath != null && fallbackPath != primaryPath &&
                    e.kind == RemoteFileErrorKind.NOT_FOUND
                ) {
                    RemoteFileTransfer.fetchOriginalToCache(
                        context = appCtx,
                        hostId = hostId,
                        sharedWorkspaceId = sharedWorkspaceId,
                        relativePath = fallbackPath,
                    )
                } else {
                    return@getOrLoad null
                }
            } catch (ce: CancellationException) {
                throw ce
            } catch (_: Throwable) {
                return@getOrLoad null
            }
            decodeBoundedThumbnailBitmap(cached.file, cached.mimeType, THUMB_MAX_EDGE_PX)
        }
    }

    private fun decodeBoundedThumbnailBitmap(file: File, mimeType: String, maxEdgePx: Int): Bitmap? {
        if (!file.isFile || mimeType == "image/svg+xml") return null
        return runCatching {
            val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
            BitmapFactory.decodeFile(file.absolutePath, bounds)
            val rawW = bounds.outWidth
            val rawH = bounds.outHeight
            if (rawW <= 0 || rawH <= 0 || rawW > 32_768 || rawH > 32_768) return null

            var sample = 1
            while ((rawW / (sample * 2)) >= maxEdgePx || (rawH / (sample * 2)) >= maxEdgePx) {
                sample *= 2
            }
            val opts = BitmapFactory.Options().apply {
                inSampleSize = sample
                inPreferredConfig = Bitmap.Config.ARGB_8888
            }
            val rawBmp = BitmapFactory.decodeFile(file.absolutePath, opts) ?: return null
            applyExifOrientationIfNeeded(file, mimeType, rawBmp)
        }.getOrNull()
    }

    private fun applyExifOrientationIfNeeded(file: File, mimeType: String, bitmap: Bitmap): Bitmap {
        if (mimeType != "image/jpeg" && mimeType != "image/webp") return bitmap
        val matrix = Matrix()
        runCatching {
            val exif = ExifInterface(file.absolutePath)
            when (exif.getAttributeInt(ExifInterface.TAG_ORIENTATION, ExifInterface.ORIENTATION_NORMAL)) {
                ExifInterface.ORIENTATION_ROTATE_90 -> matrix.postRotate(90f)
                ExifInterface.ORIENTATION_ROTATE_180 -> matrix.postRotate(180f)
                ExifInterface.ORIENTATION_ROTATE_270 -> matrix.postRotate(270f)
                ExifInterface.ORIENTATION_FLIP_HORIZONTAL -> matrix.postScale(-1f, 1f)
                ExifInterface.ORIENTATION_FLIP_VERTICAL -> matrix.postScale(1f, -1f)
                ExifInterface.ORIENTATION_TRANSPOSE -> {
                    matrix.postRotate(90f)
                    matrix.postScale(-1f, 1f)
                }
                ExifInterface.ORIENTATION_TRANSVERSE -> {
                    matrix.postRotate(270f)
                    matrix.postScale(-1f, 1f)
                }
            }
        }
        if (matrix.isIdentity) return bitmap
        return runCatching {
            val transformed = Bitmap.createBitmap(bitmap, 0, 0, bitmap.width, bitmap.height, matrix, true)
            if (transformed !== bitmap) bitmap.recycle()
            transformed
        }.getOrDefault(bitmap)
    }
}

private enum class ThumbnailLoadPhase {
    LOADING,
    LOADED,
    FAILED,
}

/**
 * Rounded, aspect-ratio-preserving lazy-loaded chat image thumbnail with subtle loading skeleton
 * and graceful error fallback (`WO-208`). Tapping opens the fullscreen zoomable image viewer.
 */
@Composable
internal fun RemoteChatImageThumbnail(
    hostId: String,
    sharedWorkspaceId: String,
    primaryPath: String,
    displayName: String,
    fallbackPath: String? = null,
    knownWidth: Int = 0,
    knownHeight: Int = 0,
    maxWidthDp: Float = 196f,
    maxHeightDp: Float = 176f,
    enabled: Boolean = true,
    onClick: () -> Unit,
) {
    val p4d = p4dColors()
    val context = LocalContext.current
    val key = remember(hostId, sharedWorkspaceId, primaryPath) {
        ChatImageThumbnailCache.cacheKey(hostId, sharedWorkspaceId, primaryPath)
    }
    var bitmap by remember(key) {
        mutableStateOf(
            if (enabled) ChatImageThumbnailCache.getCached(hostId, sharedWorkspaceId, primaryPath) else null
        )
    }
    var phase by remember(key, enabled) {
        mutableStateOf(
            when {
                bitmap != null -> ThumbnailLoadPhase.LOADED
                !enabled -> ThumbnailLoadPhase.FAILED
                else -> ThumbnailLoadPhase.LOADING
            }
        )
    }

    LaunchedEffect(key, enabled) {
        if (!enabled) {
            phase = ThumbnailLoadPhase.FAILED
            return@LaunchedEffect
        }
        if (bitmap != null) {
            phase = ThumbnailLoadPhase.LOADED
            return@LaunchedEffect
        }
        phase = ThumbnailLoadPhase.LOADING
        val loaded = withContext(Dispatchers.IO) {
            ChatImageThumbnailCache.loadThumbnail(
                context = context,
                hostId = hostId,
                sharedWorkspaceId = sharedWorkspaceId,
                primaryPath = primaryPath,
                fallbackPath = fallbackPath,
            )
        }
        if (loaded != null) {
            bitmap = loaded
            phase = ThumbnailLoadPhase.LOADED
        } else {
            phase = ThumbnailLoadPhase.FAILED
        }
    }

    val (boxW, boxH) = remember(bitmap, knownWidth, knownHeight, maxWidthDp, maxHeightDp) {
        val w = bitmap?.width ?: knownWidth
        val h = bitmap?.height ?: knownHeight
        computeThumbnailAspectDp(w, h, maxWidthDp, maxHeightDp)
    }
    val shape = RoundedCornerShape(12.dp)

    Box(
        modifier = Modifier
            .width(boxW.roundToInt().dp)
            .height(boxH.roundToInt().dp)
            .clip(shape)
            .background(p4d.fill)
            .border(P4dSpace.hairline, p4d.sepStrong, shape)
            .clickable(role = Role.Button, onClick = onClick),
        contentAlignment = Alignment.Center,
    ) {
        when (phase) {
            ThumbnailLoadPhase.LOADED -> {
                val bmp = bitmap
                if (bmp != null) {
                    Image(
                        bitmap = bmp.asImageBitmap(),
                        contentDescription = displayName,
                        contentScale = ContentScale.Fit,
                        modifier = Modifier
                            .width(boxW.roundToInt().dp)
                            .height(boxH.roundToInt().dp),
                    )
                }
            }
            ThumbnailLoadPhase.LOADING -> {
                Column(
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                    modifier = Modifier.padding(10.dp),
                ) {
                    DeliveryLoadingMark(16, p4d.t3)
                    Text(
                        text = displayName,
                        fontSize = 11.sp,
                        color = p4d.t3,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
            ThumbnailLoadPhase.FAILED -> {
                Column(
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(5.dp),
                    modifier = Modifier.padding(10.dp),
                ) {
                    Icon(
                        imageVector = P4dIcons.Image,
                        contentDescription = null,
                        modifier = Modifier.size(20.dp),
                        tint = p4d.accent,
                    )
                    Text(
                        text = displayName,
                        fontSize = 11.5.sp,
                        fontFamily = FontFamily.Monospace,
                        color = p4d.t2,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        }
    }
}
