package com.pocket4d.mobile.data

import android.content.ClipData
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.core.content.FileProvider
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext
import java.io.ByteArrayOutputStream
import java.io.EOFException
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.net.HttpURLConnection
import java.net.ProtocolException
import java.net.SocketException
import java.net.SocketTimeoutException
import java.net.URL
import java.nio.file.Files
import java.nio.file.StandardCopyOption
import java.security.MessageDigest
import java.util.Locale
import java.util.concurrent.atomic.AtomicLong
import kotlin.coroutines.coroutineContext

enum class UpdateSource(val wire: String, val label: String) {
    AUTO("auto", "自动"),
    GITCODE("gitcode", "GitCode"),
    GITHUB("github", "GitHub");

    companion object {
        fun fromWire(raw: String?): UpdateSource = when (raw?.trim()?.lowercase(Locale.ROOT)) {
            "gitcode" -> GITCODE
            "github" -> GITHUB
            else -> AUTO
        }
    }
}

enum class UpdateMirror(val wire: String, val label: String) {
    GITCODE("gitcode", "GitCode 国内镜像"),
    GITHUB("github", "GitHub 官方"),
}

data class AndroidReleaseInfo(
    val tagName: String,
    val htmlUrl: String,
    val body: String,
    val apkName: String,
    val apkDownloadUrl: String,
    val apkSize: Long,
    val sha256SumsUrl: String,
    val publishedAt: String = "",
    val source: UpdateMirror = UpdateMirror.GITHUB,
) {
    val normalizedVersion: String
        get() = tagName.trim().let { raw ->
            if (raw.startsWith("v", ignoreCase = true)) raw.substring(1) else raw
        }
}

sealed class UpdateCheckResult {
    data class UpdateAvailable(val release: AndroidReleaseInfo) : UpdateCheckResult()
    data class UpToDate(val currentVersion: String, val latestVersion: String?) : UpdateCheckResult()
}

/**
 * Android in-app self-updater (`WO-199` / `WO-203`):
 * - Checks GitCode domestic mirror / GitHub Releases `latest` over HTTPS (auto fallback to GitHub).
 * - Stream-downloads `p4d-android-arm64-*.apk` to a unique per-download temp `.part` file with real byte progress.
 * - Mandatory SHA-256 verification against `SHA256SUMS.txt` using constant-time `MessageDigest.isEqual`.
 * - Atomically promotes verified APK and launches the system package installer via `FileProvider`.
 */
object AppUpdater {
    const val LATEST_RELEASE_API_URL =
        "https://api.github.com/repos/biground/Pocket4D/releases/latest"
    const val GITHUB_RELEASE_TAG_BASE_URL =
        "https://github.com/biground/Pocket4D/releases/tag"
    const val GITHUB_RELEASE_DOWNLOAD_BASE_URL =
        "https://github.com/biground/Pocket4D/releases/download"
    const val GITCODE_LATEST_RELEASE_API_URL =
        "https://api.gitcode.com/api/v5/repos/biground/Pocket4D/releases/latest"
    const val GITCODE_RELEASE_TAG_BASE_URL =
        "https://gitcode.com/biground/Pocket4D/releases/tag"

    private const val GITHUB_ACCEPT = "application/vnd.github+json"
    private const val GITCODE_ACCEPT = "application/json"
    private const val USER_AGENT = "Pocket4D-Android"
    private const val CONNECT_TIMEOUT_MS = 15_000
    private const val READ_TIMEOUT_MS = 15_000
    private const val DOWNLOAD_BUFFER_BYTES = 64 * 1024
    private const val MAX_REDIRECTS = 5
    private const val MAX_METADATA_BYTES = 2 * 1024 * 1024
    private const val MAX_DOWNLOAD_ATTEMPTS = 3
    private val DOWNLOAD_RETRY_BACKOFF_MS = longArrayOf(600L, 1_500L)
    private const val APK_UPDATES_DIR = "apk-updates"
    private const val SHA256SUMS_ASSET_NAME = "SHA256SUMS.txt"
    private const val FALLBACK_VERSION_NAME = "0.2.1"

    internal class ApkSha256MismatchException(message: String) : IOException(message)

    internal class HttpStatusException(
        val statusCode: Int,
        message: String,
    ) : IOException(message)

    private val NON_RETRYABLE_MESSAGE_MARKERS = listOf(
        "sha-256",
        "sha256",
        "校验失败",
        "校验值",
        "校验文件",
        "http 400",
        "http 401",
        "http 403",
        "http 404",
        "http 410",
    )

    private val RETRYABLE_MESSAGE_MARKERS = listOf(
        "unexpected end of stream",
        "premature eof",
        "connection reset",
        "broken pipe",
        "stream was reset",
        "connection closed",
        "timed out",
        "timeout",
        "end of input",
        "truncated",
    )

    /**
     * Classifies whether [error] represents a transient stream/socket failure (such as
     * `EOFException` / `unexpected end of stream` on 4G+VPN) that is safe to retry.
     *
     * Strictly returns `false` for `CancellationException`, SHA-256 integrity mismatches,
     * and client-side HTTP 4xx errors (e.g. HTTP 404).
     */
    internal fun isRetryableDownloadException(error: Throwable): Boolean {
        val chain = collectCauseChain(error)
        for (item in chain) {
            if (item is CancellationException) return false
            if (item is ApkSha256MismatchException) return false
            if (item is HttpStatusException) {
                return item.statusCode == HttpURLConnection.HTTP_BAD_GATEWAY ||
                    item.statusCode == HttpURLConnection.HTTP_UNAVAILABLE ||
                    item.statusCode == HttpURLConnection.HTTP_GATEWAY_TIMEOUT ||
                    item.statusCode == HttpURLConnection.HTTP_CLIENT_TIMEOUT
            }
            val msg = item.message?.lowercase(Locale.ROOT).orEmpty()
            if (NON_RETRYABLE_MESSAGE_MARKERS.any { msg.contains(it) }) {
                return false
            }
        }
        for (item in chain) {
            if (item is EOFException ||
                item is SocketTimeoutException ||
                item is ProtocolException ||
                item is SocketException
            ) {
                return true
            }
            if (item is IOException) {
                val msg = item.message?.lowercase(Locale.ROOT).orEmpty()
                if (RETRYABLE_MESSAGE_MARKERS.any { msg.contains(it) }) {
                    return true
                }
            }
        }
        return false
    }

    private fun collectCauseChain(root: Throwable, maxDepth: Int = 8): List<Throwable> {
        val out = ArrayList<Throwable>(4)
        var current: Throwable? = root
        var depth = 0
        while (current != null && depth < maxDepth && out.none { it === current }) {
            out.add(current)
            current = current.cause
            depth++
        }
        return out
    }

    internal suspend fun <T> executeWithDownloadRetry(
        maxAttempts: Int = MAX_DOWNLOAD_ATTEMPTS,
        backoffMs: LongArray = DOWNLOAD_RETRY_BACKOFF_MS,
        delayFn: suspend (Long) -> Unit = { delay(it) },
        block: suspend (attempt: Int) -> T,
    ): T {
        val attempts = maxAttempts.coerceAtLeast(1)
        var lastError: Throwable? = null
        for (attempt in 1..attempts) {
            coroutineContext.ensureActive()
            try {
                return block(attempt)
            } catch (e: CancellationException) {
                throw e
            } catch (t: Throwable) {
                if (coroutineContext[Job]?.isCancelled == true) {
                    throw CancellationException("下载已取消", t)
                }
                lastError = t
                if (attempt >= attempts || !isRetryableDownloadException(t)) {
                    throw t
                }
                val waitMs = backoffMs.getOrElse(attempt - 1) { backoffMs.lastOrNull() ?: 0L }
                if (waitMs > 0L) {
                    delayFn(waitMs)
                }
            }
        }
        throw lastError ?: IOException("下载失败")
    }

    private val SEMVER_TRIPLE_REGEX = Regex("^(\\d+)\\.(\\d+)\\.(\\d+)$")
    private val SHA256_LINE_REGEX = Regex("^([0-9a-fA-F]{64})(?:  | \\*)(.+)$")
    private val APK_ASSET_NAME_REGEX = Regex("^p4d-android-arm64-[A-Za-z0-9._-]+\\.apk$")
    private val downloadPartSeq = AtomicLong(0L)

    internal fun buildTempPartFileName(
        apkName: String,
        downloadGen: Long,
        timestampMs: Long,
    ): String = "$apkName.$downloadGen.$timestampMs.part"

    // -----------------------------------------------------------------------
    // Pure, JVM-testable functions
    // -----------------------------------------------------------------------

    /**
     * Returns `true` strictly when [latestTag] represents a newer stable `major.minor.patch`
     * release than [currentVersion]. Strips a single leading `v`/`V`, compares numeric components,
     * and ignores prerelease tags containing `-`.
     */
    fun isNewerVersion(currentVersion: String, latestTag: String): Boolean {
        val cleanedLatest = stripVersionPrefix(latestTag)
        if (cleanedLatest.isEmpty() || cleanedLatest.contains('-')) return false

        val cleanedCurrent = stripVersionPrefix(currentVersion).substringBefore('-')
        val currentParts = parseSemverTriple(cleanedCurrent) ?: return false
        val latestParts = parseSemverTriple(cleanedLatest) ?: return false

        for (i in 0..2) {
            if (latestParts[i] != currentParts[i]) {
                return latestParts[i] > currentParts[i]
            }
        }
        return false
    }

    /**
     * Extracts the expected 64-character lowercase hex SHA-256 digest for [targetFileName] from
     * standard `sha256sum` output (`<hash>  <filename>` or `<hash> *<filename>`).
     */
    fun parseSha256Sums(content: String, targetFileName: String): String? {
        val target = targetFileName.trim()
        if (target.isEmpty()) return null

        val normalizedContent = content.removePrefix("\uFEFF")
        for (rawLine in normalizedContent.lineSequence()) {
            val line = rawLine.trimEnd('\r')
            if (line.isBlank()) continue
            val match = SHA256_LINE_REGEX.matchEntire(line) ?: continue
            val digestHex = match.groupValues[1]
            val entryName = match.groupValues[2].trimEnd()
            if (entryName == target || entryName == "./$target") {
                return digestHex.lowercase(Locale.ROOT)
            }
        }
        return null
    }

    /**
     * Parses a GitCode or GitHub Releases API JSON payload for `tag_name`, `html_url`, `body`,
     * `published_at`/`created_at`, the `p4d-android-arm64-*.apk` asset (`name`/`browser_download_url`/`size`),
     * and the `SHA256SUMS.txt` asset (`browser_download_url`).
     * Ignores GitCode source archive entries (`type == "source"` or `raw.gitcode.com/.../archive/...`).
     * Returns `null` if JSON is invalid, `tag_name` is missing, or either required asset is missing.
     */
    fun parseLatestReleaseJson(
        json: String,
        source: UpdateMirror = UpdateMirror.GITHUB,
    ): AndroidReleaseInfo? {
        val root = try {
            SimpleJsonParser.parseObject(json)
        } catch (_: IllegalArgumentException) {
            return null
        } ?: return null

        val tagName = (root["tag_name"] as? String)?.trim()?.takeIf { it.isNotEmpty() }
            ?: return null
        val fallbackTagBase = when (source) {
            UpdateMirror.GITCODE -> GITCODE_RELEASE_TAG_BASE_URL
            UpdateMirror.GITHUB -> GITHUB_RELEASE_TAG_BASE_URL
        }
        val htmlUrl = (root["html_url"] as? String)?.trim()?.takeIf { it.isNotEmpty() }
            ?: "$fallbackTagBase/$tagName"
        val body = (root["body"] as? String).orEmpty()
        val publishedAt = (root["published_at"] as? String)?.trim()?.takeIf { it.isNotEmpty() }
            ?: (root["created_at"] as? String)?.trim().orEmpty()
        val assets = root["assets"] as? List<*> ?: return null

        var apkName: String? = null
        var apkDownloadUrl: String? = null
        var apkSize = 0L
        var sha256SumsUrl: String? = null

        for (item in assets) {
            val obj = item as? Map<*, *> ?: continue
            val assetType = (obj["type"] as? String)?.trim()
            if (assetType.equals("source", ignoreCase = true)) continue

            val name = (obj["name"] as? String)?.trim() ?: continue
            val downloadUrl = (obj["browser_download_url"] as? String)?.trim() ?: continue
            if (!isHttpsUrl(downloadUrl) || isGitCodeSourceArchiveUrl(downloadUrl)) continue

            when {
                name.equals(SHA256SUMS_ASSET_NAME, ignoreCase = true) && sha256SumsUrl == null -> {
                    sha256SumsUrl = downloadUrl
                }
                isSafeApkAssetName(name) && apkName == null -> {
                    val sizeNum = (obj["size"] as? Number)?.toLong() ?: 0L
                    apkName = name
                    apkDownloadUrl = downloadUrl
                    apkSize = sizeNum.coerceAtLeast(0L)
                }
            }
        }

        val resolvedApkName = apkName ?: return null
        val resolvedApkUrl = apkDownloadUrl ?: return null
        val resolvedSumsUrl = sha256SumsUrl ?: return null

        return AndroidReleaseInfo(
            tagName = tagName,
            htmlUrl = htmlUrl,
            body = body,
            apkName = resolvedApkName,
            apkDownloadUrl = resolvedApkUrl,
            apkSize = apkSize,
            sha256SumsUrl = resolvedSumsUrl,
            publishedAt = publishedAt,
            source = source,
        )
    }

    // -----------------------------------------------------------------------
    // Network check, streaming download & mandatory SHA-256 verification
    // -----------------------------------------------------------------------

    internal suspend fun checkLatestReleaseWithFetcher(
        currentVersion: String,
        source: UpdateSource,
        fetchJson: suspend (UpdateMirror) -> String,
    ): UpdateCheckResult {
        suspend fun queryMirror(mirror: UpdateMirror): Pair<String?, AndroidReleaseInfo?> {
            val responseBody = fetchJson(mirror)
            val parsedRoot = try {
                SimpleJsonParser.parseObject(responseBody)
            } catch (_: IllegalArgumentException) {
                null
            } ?: throw IOException("更新信息响应格式异常，请稍后重试")

            val rawTag = (parsedRoot["tag_name"] as? String)?.trim()
                ?.let { stripVersionPrefix(it).takeIf(String::isNotEmpty) }
            val release = parseLatestReleaseJson(responseBody, source = mirror)
            return rawTag to release
        }

        fun evaluateSingle(rawTag: String?, release: AndroidReleaseInfo?): UpdateCheckResult {
            if (release == null) {
                return UpdateCheckResult.UpToDate(
                    currentVersion = currentVersion,
                    latestVersion = rawTag,
                )
            }
            return if (isNewerVersion(currentVersion, release.tagName)) {
                UpdateCheckResult.UpdateAvailable(release)
            } else {
                UpdateCheckResult.UpToDate(
                    currentVersion = currentVersion,
                    latestVersion = release.normalizedVersion,
                )
            }
        }

        return when (source) {
            UpdateSource.GITCODE -> {
                val (rawTag, release) = queryMirror(UpdateMirror.GITCODE)
                evaluateSingle(rawTag, release)
            }
            UpdateSource.GITHUB -> {
                val (rawTag, release) = queryMirror(UpdateMirror.GITHUB)
                evaluateSingle(rawTag, release)
            }
            UpdateSource.AUTO -> {
                var gitcodeError: Throwable? = null
                var gitcodeResult: Pair<String?, AndroidReleaseInfo?>? = null
                try {
                    gitcodeResult = queryMirror(UpdateMirror.GITCODE)
                } catch (e: CancellationException) {
                    throw e
                } catch (t: Throwable) {
                    gitcodeError = t
                }

                val gcRelease = gitcodeResult?.second
                if (gcRelease != null) {
                    if (isNewerVersion(currentVersion, gcRelease.tagName)) {
                        return UpdateCheckResult.UpdateAvailable(gcRelease)
                    }
                    // GitCode is not newer than currentVersion; check GitHub best-effort in case
                    // the mirror has not synced a newer release yet.
                    val ghRelease = try {
                        queryMirror(UpdateMirror.GITHUB).second
                    } catch (e: CancellationException) {
                        throw e
                    } catch (_: Throwable) {
                        null
                    }
                    return if (ghRelease != null &&
                        isNewerVersion(gcRelease.tagName, ghRelease.tagName) &&
                        isNewerVersion(currentVersion, ghRelease.tagName)
                    ) {
                        UpdateCheckResult.UpdateAvailable(ghRelease)
                    } else {
                        UpdateCheckResult.UpToDate(
                            currentVersion = currentVersion,
                            latestVersion = gcRelease.normalizedVersion,
                        )
                    }
                }

                // GitCode either failed or returned a release missing APK / SHA256SUMS.txt -> fallback to GitHub.
                try {
                    val (ghRawTag, ghRelease) = queryMirror(UpdateMirror.GITHUB)
                    evaluateSingle(ghRawTag, ghRelease)
                } catch (e: CancellationException) {
                    throw e
                } catch (ghErr: Throwable) {
                    val gcErr = gitcodeError
                    if (gcErr != null) {
                        val gcMsg = gcErr.message?.trim()?.takeIf { it.isNotEmpty() } ?: gcErr.javaClass.simpleName
                        val ghMsg = ghErr.message?.trim()?.takeIf { it.isNotEmpty() } ?: ghErr.javaClass.simpleName
                        throw IOException("GitCode 镜像检查失败（$gcMsg），自动回退 GitHub 亦失败（$ghMsg）", ghErr)
                    }
                    // GitCode responded with a valid release envelope (no Android asset) and GitHub is unreachable.
                    UpdateCheckResult.UpToDate(
                        currentVersion = currentVersion,
                        latestVersion = gitcodeResult?.first,
                    )
                }
            }
        }
    }

    suspend fun checkLatestRelease(
        currentVersion: String,
        source: UpdateSource = UpdateSource.AUTO,
    ): UpdateCheckResult = withContext(Dispatchers.IO) {
        checkLatestReleaseWithFetcher(currentVersion, source) { mirror ->
            when (mirror) {
                UpdateMirror.GITCODE -> fetchHttpsText(
                    urlString = GITCODE_LATEST_RELEASE_API_URL,
                    accept = GITCODE_ACCEPT,
                    notFoundMessage = "暂未找到可用发布版本",
                    rateLimitMessage = "GitCode API 请求过于频繁，请稍后再试",
                )
                UpdateMirror.GITHUB -> fetchHttpsText(
                    urlString = LATEST_RELEASE_API_URL,
                    accept = GITHUB_ACCEPT,
                    notFoundMessage = "暂未找到可用发布版本",
                    rateLimitMessage = "GitHub API 请求过于频繁，请稍后再试",
                )
            }
        }
    }

    private fun buildGithubFallbackRelease(release: AndroidReleaseInfo): AndroidReleaseInfo? {
        if (!isSafeReleaseTag(release.tagName) || !isSafeApkAssetName(release.apkName)) {
            return null
        }
        val tag = release.tagName.trim()
        return release.copy(
            htmlUrl = "$GITHUB_RELEASE_TAG_BASE_URL/$tag",
            apkDownloadUrl = "$GITHUB_RELEASE_DOWNLOAD_BASE_URL/$tag/${release.apkName}",
            sha256SumsUrl = "$GITHUB_RELEASE_DOWNLOAD_BASE_URL/$tag/$SHA256SUMS_ASSET_NAME",
            source = UpdateMirror.GITHUB,
        )
    }

    suspend fun downloadAndVerifyApk(
        context: Context,
        release: AndroidReleaseInfo,
        onProgress: (downloaded: Long, total: Long) -> Unit,
        onVerifying: () -> Unit = {},
        source: UpdateSource = UpdateSource.AUTO,
    ): File = withContext(Dispatchers.IO) {
        try {
            downloadAndVerifySingleApk(
                context = context,
                release = release,
                onProgress = onProgress,
                onVerifying = onVerifying,
            )
        } catch (e: CancellationException) {
            throw e
        } catch (gcErr: Throwable) {
            if (source == UpdateSource.AUTO && release.source == UpdateMirror.GITCODE) {
                val fallback = buildGithubFallbackRelease(release)
                if (fallback != null) {
                    return@withContext try {
                        downloadAndVerifySingleApk(
                            context = context,
                            release = fallback,
                            onProgress = onProgress,
                            onVerifying = onVerifying,
                        )
                    } catch (e: CancellationException) {
                        throw e
                    } catch (ghErr: Throwable) {
                        val gcMsg = gcErr.message?.trim()?.takeIf { it.isNotEmpty() } ?: gcErr.javaClass.simpleName
                        val ghMsg = ghErr.message?.trim()?.takeIf { it.isNotEmpty() } ?: ghErr.javaClass.simpleName
                        throw IOException("GitCode 镜像下载失败（$gcMsg），自动回退 GitHub 亦失败（$ghMsg）", ghErr)
                    }
                }
            }
            throw gcErr
        }
    }

    private suspend fun downloadAndVerifySingleApk(
        context: Context,
        release: AndroidReleaseInfo,
        onProgress: (downloaded: Long, total: Long) -> Unit,
        onVerifying: () -> Unit = {},
    ): File {
        if (!isSafeApkAssetName(release.apkName)) {
            throw IOException("安装包文件名异常，已中止下载")
        }
        if (!isHttpsUrl(release.sha256SumsUrl) || !isHttpsUrl(release.apkDownloadUrl)) {
            throw IOException("仅支持通过 HTTPS 下载更新包")
        }

        // 1. Mandatory: fetch SHA256SUMS.txt over HTTPS BEFORE downloading APK
        coroutineContext.ensureActive()
        val sumsContent = fetchHttpsText(
            urlString = release.sha256SumsUrl,
            accept = "text/plain, application/octet-stream",
            notFoundMessage = "未找到 SHA256SUMS.txt 校验文件，已中止下载",
            rateLimitMessage = "下载校验文件受限，请稍后再试",
        )
        val expectedHex = parseSha256Sums(sumsContent, release.apkName)
            ?: throw IOException("未在 SHA256SUMS.txt 中找到安装包校验值，已中止下载")
        val expectedDigestBytes = hexToBytes(expectedHex)

        // 2. Stream-download APK into a unique per-download temp .part file while hashing incrementally.
        //    Retries transient 4G+VPN stream errors cleanly (resetting .part and SHA-256 digest),
        //    while propagating CancellationException, HTTP 4xx, and SHA-256 mismatches immediately.
        val updatesDir = File(context.applicationContext.cacheDir, APK_UPDATES_DIR).apply { mkdirs() }
        val downloadGen = downloadPartSeq.incrementAndGet()
        val startedAtMs = System.currentTimeMillis()
        val partFile = File(
            updatesDir,
            buildTempPartFileName(release.apkName, downloadGen, startedAtMs),
        )
        val finalFile = File(updatesDir, release.apkName)

        return executeWithDownloadRetry {
            runCatching { partFile.delete() }
            val digest = MessageDigest.getInstance("SHA-256")
            var connection: HttpURLConnection? = null
            var cancelHandle: kotlinx.coroutines.DisposableHandle? = null

            try {
                coroutineContext.ensureActive()
                val conn = openHttpsGetFollowingRedirects(
                    initialUrl = release.apkDownloadUrl,
                    accept = "application/octet-stream",
                )
                connection = conn
                cancelHandle = coroutineContext[Job]?.invokeOnCompletion { cause ->
                    if (cause != null) {
                        runCatching { conn.disconnect() }
                    }
                }

                val statusCode = conn.responseCode
                if (statusCode != HttpURLConnection.HTTP_OK) {
                    throw HttpStatusException(statusCode, "下载安装包失败（HTTP $statusCode）")
                }

                val contentLength = conn.contentLengthLong
                val totalBytes = when {
                    contentLength > 0L -> contentLength
                    release.apkSize > 0L -> release.apkSize
                    else -> -1L
                }
                onProgress(0L, totalBytes)

                val buffer = ByteArray(DOWNLOAD_BUFFER_BYTES)
                var downloaded = 0L
                var lastReportBytes = 0L
                var lastReportTimeMs = System.currentTimeMillis()

                conn.inputStream.use { input ->
                    FileOutputStream(partFile).use { fos ->
                        while (true) {
                            coroutineContext.ensureActive()
                            val read = input.read(buffer)
                            if (read < 0) break
                            if (read == 0) continue

                            fos.write(buffer, 0, read)
                            digest.update(buffer, 0, read)
                            downloaded += read

                            val now = System.currentTimeMillis()
                            if (downloaded - lastReportBytes >= DOWNLOAD_BUFFER_BYTES || now - lastReportTimeMs >= 100L) {
                                lastReportBytes = downloaded
                                lastReportTimeMs = now
                                onProgress(downloaded, totalBytes)
                            }
                        }
                        fos.flush()
                    }
                }

                coroutineContext.ensureActive()
                if (contentLength > 0L && downloaded < contentLength) {
                    throw EOFException(
                        "unexpected end of stream: downloaded $downloaded of $contentLength bytes",
                    )
                }
                onProgress(downloaded, if (totalBytes > 0L) totalBytes else downloaded)

                // 3. Constant-time SHA-256 verification (non-retryable integrity error on mismatch)
                onVerifying()
                val actualDigestBytes = digest.digest()
                if (!MessageDigest.isEqual(actualDigestBytes, expectedDigestBytes)) {
                    runCatching { partFile.delete() }
                    throw ApkSha256MismatchException("APK SHA-256 校验失败，已中止安装")
                }

                // 4. Atomically move .part -> final APK and clean up older files
                moveAtomicallyOrReplace(partFile, finalFile)
                cleanupOlderUpdateFiles(
                    updatesDir = updatesDir,
                    keepFileName = finalFile.name,
                    deletePartsOlderThanMs = startedAtMs,
                )

                finalFile
            } catch (e: CancellationException) {
                runCatching { partFile.delete() }
                throw e
            } catch (t: Throwable) {
                runCatching { partFile.delete() }
                if (coroutineContext[Job]?.isCancelled == true) {
                    throw CancellationException("下载已取消", t)
                }
                throw t
            } finally {
                cancelHandle?.dispose()
                runCatching { connection?.disconnect() }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Installer & Version helpers
    // -----------------------------------------------------------------------

    fun readCurrentVersionName(context: Context): String {
        return runCatching {
            val pkgInfo = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                context.packageManager.getPackageInfo(
                    context.packageName,
                    PackageManager.PackageInfoFlags.of(0L),
                )
            } else {
                @Suppress("DEPRECATION")
                context.packageManager.getPackageInfo(context.packageName, 0)
            }
            pkgInfo.versionName?.trim()?.takeIf { it.isNotEmpty() }
        }.getOrNull() ?: FALLBACK_VERSION_NAME
    }

    fun canInstallPackages(context: Context): Boolean =
        context.packageManager.canRequestPackageInstalls()

    fun createInstallIntent(context: Context, apkFile: File): Intent {
        val uri = FileProvider.getUriForFile(
            context,
            "${context.packageName}.fileprovider",
            apkFile,
        )
        return Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, "application/vnd.android.package-archive")
            clipData = ClipData.newUri(context.contentResolver, apkFile.name, uri)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
        }
    }

    fun createUnknownSourcesSettingsIntent(context: Context): Intent {
        return Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES).apply {
            data = Uri.parse("package:${context.packageName}")
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    private suspend fun fetchHttpsText(
        urlString: String,
        accept: String,
        notFoundMessage: String,
        rateLimitMessage: String,
    ): String = executeWithDownloadRetry {
        var connection: HttpURLConnection? = null
        var cancelHandle: kotlinx.coroutines.DisposableHandle? = null
        try {
            coroutineContext.ensureActive()
            val conn = openHttpsGetFollowingRedirects(urlString, accept)
            connection = conn
            cancelHandle = coroutineContext[Job]?.invokeOnCompletion { cause ->
                if (cause != null) {
                    runCatching { conn.disconnect() }
                }
            }

            val code = conn.responseCode
            when {
                code == HttpURLConnection.HTTP_OK -> {
                    val out = ByteArrayOutputStream()
                    val buf = ByteArray(16 * 1024)
                    var total = 0
                    conn.inputStream.use { input ->
                        while (true) {
                            coroutineContext.ensureActive()
                            val n = input.read(buf)
                            if (n < 0) break
                            total += n
                            if (total > MAX_METADATA_BYTES) {
                                throw IOException("响应内容超出安全大小上限")
                            }
                            out.write(buf, 0, n)
                        }
                    }
                    out.toString(Charsets.UTF_8.name())
                }
                code == HttpURLConnection.HTTP_FORBIDDEN || code == 429 -> {
                    throw HttpStatusException(code, rateLimitMessage)
                }
                code == HttpURLConnection.HTTP_NOT_FOUND -> {
                    throw HttpStatusException(code, notFoundMessage)
                }
                else -> {
                    throw HttpStatusException(code, "请求失败（HTTP $code）")
                }
            }
        } catch (e: CancellationException) {
            throw e
        } catch (t: Throwable) {
            if (coroutineContext[Job]?.isCancelled == true) {
                throw CancellationException("请求已取消", t)
            }
            throw t
        } finally {
            cancelHandle?.dispose()
            runCatching { connection?.disconnect() }
        }
    }

    private suspend fun openHttpsGetFollowingRedirects(
        initialUrl: String,
        accept: String,
    ): HttpURLConnection {
        var currentUrl = parseStrictHttpsUrl(initialUrl)
        var redirects = 0

        while (true) {
            coroutineContext.ensureActive()
            val conn = (currentUrl.openConnection() as HttpURLConnection).apply {
                requestMethod = "GET"
                instanceFollowRedirects = false
                connectTimeout = CONNECT_TIMEOUT_MS
                readTimeout = READ_TIMEOUT_MS
                setRequestProperty("Accept", accept)
                setRequestProperty("Accept-Encoding", "identity")
                setRequestProperty("Connection", "close")
                setRequestProperty("User-Agent", USER_AGENT)
            }

            val code = try {
                val hopCancelHandle = coroutineContext[Job]?.invokeOnCompletion { cause ->
                    if (cause != null) {
                        runCatching { conn.disconnect() }
                    }
                }
                try {
                    conn.responseCode
                } finally {
                    hopCancelHandle?.dispose()
                }
            } catch (t: Throwable) {
                runCatching { conn.disconnect() }
                if (coroutineContext[Job]?.isCancelled == true) {
                    throw CancellationException("请求已取消", t)
                }
                throw t
            }

            if (code == HttpURLConnection.HTTP_MOVED_PERM ||
                code == HttpURLConnection.HTTP_MOVED_TEMP ||
                code == HttpURLConnection.HTTP_SEE_OTHER ||
                code == 307 ||
                code == 308
            ) {
                val location = conn.getHeaderField("Location")?.trim()
                runCatching { conn.disconnect() }
                if (location.isNullOrEmpty()) {
                    throw IOException("重定向缺少目标地址")
                }
                redirects++
                if (redirects > MAX_REDIRECTS) {
                    throw IOException("重定向次数过多")
                }
                val resolved = URL(currentUrl, location)
                if (!resolved.protocol.equals("https", ignoreCase = true)) {
                    throw IOException("拒绝不安全的非 HTTPS 重定向")
                }
                currentUrl = resolved
                continue
            }

            return conn
        }
    }

    private fun parseStrictHttpsUrl(raw: String): URL {
        val url = URL(raw)
        if (!url.protocol.equals("https", ignoreCase = true)) {
            throw IOException("仅允许 HTTPS 连接")
        }
        return url
    }

    private fun isHttpsUrl(raw: String): Boolean =
        raw.startsWith("https://", ignoreCase = true) && raw.length > "https://".length

    private fun isGitCodeSourceArchiveUrl(raw: String): Boolean {
        val parsed = runCatching { URL(raw) }.getOrNull() ?: return false
        return parsed.host.equals("raw.gitcode.com", ignoreCase = true) &&
            parsed.path.contains("/archive/", ignoreCase = true)
    }

    private fun isSafeReleaseTag(tag: String): Boolean {
        val trimmed = tag.trim()
        if (trimmed.isEmpty() ||
            trimmed.contains('/') ||
            trimmed.contains('\\') ||
            trimmed.contains("..") ||
            trimmed.any { it.isWhitespace() || it.isISOControl() }
        ) {
            return false
        }
        return parseSemverTriple(stripVersionPrefix(trimmed)) != null
    }

    private fun isSafeApkAssetName(name: String): Boolean {
        if (name.contains('/') || name.contains('\\') || name.contains("..")) return false
        return APK_ASSET_NAME_REGEX.matches(name)
    }

    private fun stripVersionPrefix(raw: String): String {
        val trimmed = raw.trim()
        return if (trimmed.startsWith("v", ignoreCase = true)) trimmed.substring(1) else trimmed
    }

    private fun parseSemverTriple(version: String): LongArray? {
        val match = SEMVER_TRIPLE_REGEX.matchEntire(version) ?: return null
        val major = match.groupValues[1].toLongOrNull() ?: return null
        val minor = match.groupValues[2].toLongOrNull() ?: return null
        val patch = match.groupValues[3].toLongOrNull() ?: return null
        return longArrayOf(major, minor, patch)
    }

    private fun hexToBytes(hex: String): ByteArray {
        val out = ByteArray(hex.length / 2)
        for (i in out.indices) {
            val hi = Character.digit(hex[i * 2], 16)
            val lo = Character.digit(hex[i * 2 + 1], 16)
            out[i] = ((hi shl 4) or lo).toByte()
        }
        return out
    }

    private fun moveAtomicallyOrReplace(partFile: File, finalFile: File) {
        try {
            Files.move(
                partFile.toPath(),
                finalFile.toPath(),
                StandardCopyOption.REPLACE_EXISTING,
                StandardCopyOption.ATOMIC_MOVE,
            )
        } catch (_: IOException) {
            Files.move(
                partFile.toPath(),
                finalFile.toPath(),
                StandardCopyOption.REPLACE_EXISTING,
            )
        }
    }

    private fun cleanupOlderUpdateFiles(
        updatesDir: File,
        keepFileName: String,
        deletePartsOlderThanMs: Long,
    ) {
        runCatching {
            updatesDir.listFiles()?.forEach { file ->
                if (!file.isFile || file.name == keepFileName) return@forEach
                val isStaleApk = file.name.endsWith(".apk", ignoreCase = true)
                val isStalePart = file.name.endsWith(".part", ignoreCase = true) &&
                    file.lastModified() < deletePartsOlderThanMs
                if (isStaleApk || isStalePart) {
                    file.delete()
                }
            }
        }
    }
}

/**
 * Minimal RFC 8259 pure-Kotlin JSON parser so [AppUpdater.parseLatestReleaseJson] runs identically
 * on both Android ART and plain JVM unit tests (where Android's `org.json` stub throws).
 */
internal class SimpleJsonParser private constructor(private val src: String) {
    private var pos = 0

    companion object {
        fun parseObject(json: String): Map<String, Any?>? {
            val parser = SimpleJsonParser(json)
            parser.skipWhitespace()
            if (parser.pos >= parser.src.length || parser.src[parser.pos] != '{') return null
            val obj = parser.readObject()
            parser.skipWhitespace()
            if (parser.pos != parser.src.length) return null
            return obj
        }
    }

    private fun skipWhitespace() {
        while (pos < src.length) {
            when (src[pos]) {
                ' ', '\t', '\r', '\n' -> pos++
                else -> return
            }
        }
    }

    private fun readValue(): Any? {
        skipWhitespace()
        if (pos >= src.length) throw IllegalArgumentException("Unexpected end of JSON")
        return when (src[pos]) {
            '{' -> readObject()
            '[' -> readArray()
            '"' -> readString()
            't' -> readLiteral("true", true)
            'f' -> readLiteral("false", false)
            'n' -> readLiteral("null", null)
            '-', in '0'..'9' -> readNumber()
            else -> throw IllegalArgumentException("Unexpected char '${src[pos]}' at $pos")
        }
    }

    private fun readObject(): Map<String, Any?> {
        expect('{')
        val result = LinkedHashMap<String, Any?>()
        skipWhitespace()
        if (peek('}')) {
            pos++
            return result
        }
        while (true) {
            skipWhitespace()
            val key = readString()
            skipWhitespace()
            expect(':')
            val value = readValue()
            result[key] = value
            skipWhitespace()
            when {
                peek(',') -> pos++
                peek('}') -> {
                    pos++
                    return result
                }
                else -> throw IllegalArgumentException("Expected ',' or '}' at $pos")
            }
        }
    }

    private fun readArray(): List<Any?> {
        expect('[')
        val result = ArrayList<Any?>()
        skipWhitespace()
        if (peek(']')) {
            pos++
            return result
        }
        while (true) {
            result.add(readValue())
            skipWhitespace()
            when {
                peek(',') -> pos++
                peek(']') -> {
                    pos++
                    return result
                }
                else -> throw IllegalArgumentException("Expected ',' or ']' at $pos")
            }
        }
    }

    private fun readString(): String {
        expect('"')
        val sb = StringBuilder()
        while (pos < src.length) {
            val ch = src[pos++]
            when {
                ch == '"' -> return sb.toString()
                ch == '\\' -> {
                    if (pos >= src.length) throw IllegalArgumentException("Unterminated escape")
                    when (val esc = src[pos++]) {
                        '"' -> sb.append('"')
                        '\\' -> sb.append('\\')
                        '/' -> sb.append('/')
                        'b' -> sb.append('\b')
                        'f' -> sb.append('\u000C')
                        'n' -> sb.append('\n')
                        'r' -> sb.append('\r')
                        't' -> sb.append('\t')
                        'u' -> {
                            if (pos + 4 > src.length) throw IllegalArgumentException("Invalid unicode escape")
                            val hex = src.substring(pos, pos + 4)
                            val codePoint = hex.toIntOrNull(16)
                                ?: throw IllegalArgumentException("Invalid unicode escape \\u$hex")
                            sb.append(codePoint.toChar())
                            pos += 4
                        }
                        else -> throw IllegalArgumentException("Invalid escape \\$esc")
                    }
                }
                ch.code < 0x20 -> throw IllegalArgumentException("Unescaped control char in string")
                else -> sb.append(ch)
            }
        }
        throw IllegalArgumentException("Unterminated string")
    }

    private fun readNumber(): Number {
        val start = pos
        if (peek('-')) pos++
        if (pos >= src.length || src[pos] !in '0'..'9') {
            throw IllegalArgumentException("Invalid number at $start")
        }
        if (src[pos] == '0') {
            pos++
        } else {
            while (pos < src.length && src[pos] in '0'..'9') pos++
        }
        var isFloat = false
        if (peek('.')) {
            isFloat = true
            pos++
            if (pos >= src.length || src[pos] !in '0'..'9') {
                throw IllegalArgumentException("Invalid fraction at $pos")
            }
            while (pos < src.length && src[pos] in '0'..'9') pos++
        }
        if (pos < src.length && (src[pos] == 'e' || src[pos] == 'E')) {
            isFloat = true
            pos++
            if (pos < src.length && (src[pos] == '+' || src[pos] == '-')) pos++
            if (pos >= src.length || src[pos] !in '0'..'9') {
                throw IllegalArgumentException("Invalid exponent at $pos")
            }
            while (pos < src.length && src[pos] in '0'..'9') pos++
        }
        val token = src.substring(start, pos)
        return if (isFloat) {
            token.toDoubleOrNull() ?: throw IllegalArgumentException("Invalid double $token")
        } else {
            token.toLongOrNull() ?: token.toDoubleOrNull()
                ?: throw IllegalArgumentException("Invalid number $token")
        }
    }

    private fun readLiteral(literal: String, value: Any?): Any? {
        if (!src.startsWith(literal, pos)) {
            throw IllegalArgumentException("Expected '$literal' at $pos")
        }
        pos += literal.length
        return value
    }

    private fun expect(expected: Char) {
        if (pos >= src.length || src[pos] != expected) {
            throw IllegalArgumentException("Expected '$expected' at $pos")
        }
        pos++
    }

    private fun peek(ch: Char): Boolean = pos < src.length && src[pos] == ch
}
