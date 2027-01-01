package com.pocket4d.mobile.ui

import com.pocket4d.mobile.data.RemoteFileTransfer
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.cancel
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

class Wo208ImagePreviewTest {
    @Test
    fun wo208_imageExtensionAndMimeDetection() {
        assertTrue(isSupportedImageExtension("docs/diagram.png"))
        assertTrue(isSupportedImageExtension("shots/IMG_001.JPEG"))
        assertTrue(isSupportedImageExtension("assets/hero.webp#L1"))
        assertTrue(isSupportedImageExtension("icon.svg"))
        assertTrue(isRasterImagePath("shots/photo.jpg"))
        assertTrue(isRasterImagePath("anim.gif"))
        assertTrue(isRasterImagePath("capture.bmp"))
        assertFalse(isRasterImagePath("vector.svg"))
        assertFalse(isSupportedImageExtension("README.md"))
        assertFalse(isSupportedImageExtension("src/Main.kt"))
        assertFalse(isSupportedImageExtension("no_extension"))

        assertEquals("image/png", inferImageMimeFromExtension("screen.PNG"))
        assertEquals("image/jpeg", inferImageMimeFromExtension("a/b/c.jpg"))
        assertEquals("image/jpeg", inferImageMimeFromExtension("a/b/c.jpeg"))
        assertEquals("image/webp", inferImageMimeFromExtension("pic.webp"))
        assertEquals("image/gif", inferImageMimeFromExtension("loop.gif"))
        assertEquals("image/bmp", inferImageMimeFromExtension("raw.bmp"))
        assertEquals("image/svg+xml", inferImageMimeFromExtension("logo.svg"))
        assertNull(inferImageMimeFromExtension("report.pdf"))
    }

    @Test
    fun wo208_sanitizeGalleryFilenameEnforcesSafeNamesAndMimeBinding() {
        assertEquals(
            "architecture.png",
            RemoteFileTransfer.sanitizeImageGalleryFileName("docs/architecture.png", "image/png"),
        )
        // Spoofed extension is replaced by verified MIME extension; double extensions collapse cleanly.
        assertEquals(
            "shot.jpg",
            RemoteFileTransfer.sanitizeImageGalleryFileName("../../shot.html", "image/jpeg"),
        )
        assertEquals(
            "report_pdf.jpg",
            RemoteFileTransfer.sanitizeImageGalleryFileName("../../report.pdf.html", "image/jpeg"),
        )
        // Windows reserved device name + illegal characters + BiDi override stripped.
        val reserved = RemoteFileTransfer.sanitizeImageGalleryFileName("CON.png", "image/png")
        assertTrue(reserved.startsWith("file_CON"))
        assertTrue(reserved.endsWith(".png"))

        val dirty = RemoteFileTransfer.sanitizeImageGalleryFileName(
            "a/b/截图\u202E:test*?.webp",
            "image/webp",
        )
        assertFalse(dirty.contains('\u202E'))
        assertFalse(dirty.contains(':'))
        assertFalse(dirty.contains('*'))
        assertTrue(dirty.endsWith(".webp"))
        assertTrue(dirty.toByteArray(Charsets.UTF_8).size <= 120)

        // Overlong UTF-8 filename truncates safely on Unicode code point boundaries <= 120 bytes.
        val hugeName = "中文超长截图文件名".repeat(20) + ".png"
        val sanitizedHuge = RemoteFileTransfer.sanitizeImageGalleryFileName(hugeName, "image/png")
        assertTrue(sanitizedHuge.endsWith(".png"))
        assertTrue(sanitizedHuge.toByteArray(Charsets.UTF_8).size <= 120)
    }

    @Test
    fun wo208_extractInlineMarkdownImagesResolvesLocalAndSkipsCodeAndTraversal() {
        val md = """
            先看架构图：

            ![架构总览](file:///C:/work/my-repo/docs/arch.png)

            行内对比图 ![旧版](assets/old.webp) 与 ![新版](./assets/new.jpg) 都很清晰。

            ```markdown
            ![代码块里的假图](docs/ignored.png)
            ```

            忽略外链 ![外链](https://example.com/a.png)、普通链接 [README](README.md) 和越界图 ![坏图](../../etc/secret.png)。
        """.trimIndent()

        val extracted = extractInlineMarkdownImages(
            markdown = md,
            workspaceRootPath = "C:/work/my-repo",
            workspaceName = "my-repo",
        )

        assertEquals(
            listOf("docs/arch.png", "assets/old.webp", "assets/new.jpg"),
            extracted.map { it.resolvedRelativePath },
        )
        assertEquals(listOf("架构总览", "旧版", "新版"), extracted.map { it.alt })
        assertTrue(extracted.all { it.isRaster })
    }

    @Test
    fun wo208_threadAttachmentVirtualPathAndAspectRatioHelpers() {
        val orig = buildThreadAttachmentVirtualPath("thr-99", "img-0123456789abcdef01234567.png")
        assertEquals(".p4d-thread-attachments/thr-99/img-0123456789abcdef01234567.png", orig)
        assertTrue(isThreadAttachmentVirtualPath(orig!!))

        val thumb = buildThreadAttachmentThumbVirtualPath(
            "thr-99",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        assertEquals(".p4d-thread-attachments/thr-99/thumbs/0123456789abcdef01234567.png", thumb)

        assertNull(buildThreadAttachmentVirtualPath("../escape", "img-abc.png"))
        assertNull(buildThreadAttachmentVirtualPath("thr-99", "../secret.png"))
        assertNull(buildThreadAttachmentThumbVirtualPath("thr-99", "not-hex"))
        assertFalse(isThreadAttachmentVirtualPath("docs/diagram.png"))

        val (wideW, wideH) = computeThumbnailAspectDp(1920, 1080, 200f, 180f)
        assertEquals(200f, wideW, 0.5f)
        assertEquals(112.5f, wideH, 0.5f)

        val (tallW, tallH) = computeThumbnailAspectDp(600, 1200, 200f, 180f)
        assertEquals(90f, tallW, 0.5f)
        assertEquals(180f, tallH, 0.5f)
    }

    @Test
    fun wo208_hostScopedCacheBlocksStaleRepopulationAndCancelsInFlightOnClearHost() = runBlocking {
        val backing = LinkedHashMap<String, String>()
        val discarded = CopyOnWriteArrayList<String>()
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
        try {
            val cache = HostScopedAsyncValueCache<String>(
                scope = scope,
                getCachedValue = { key -> backing[key] },
                putCachedValue = { key, value -> backing[key] = value },
                removeKeysWithPrefix = { prefix ->
                    backing.keys.removeAll { it.startsWith(prefix) }
                },
                onDiscardStaleValue = { stale -> discarded.add(stale) },
            )

            val keyA1 = ChatImageThumbnailCache.cacheKey("hostA", "ws1", "a1.png")
            val keyA2 = ChatImageThumbnailCache.cacheKey("hostA", "ws1", "a2.png")
            val keyB1 = ChatImageThumbnailCache.cacheKey("hostB", "ws1", "b1.png")

            // Populate hostB first to verify clearHost("hostA") does not disturb other hosts.
            assertEquals("bmp-b1", cache.getOrLoad("hostB", keyB1) { "bmp-b1" })
            assertEquals("bmp-b1", cache.getCached(keyB1))

            // 1. In-flight synchronous/native blocking load (e.g. BitmapFactory.decodeFile) that
            // returns a decoded bitmap after clearHost("hostA") bumps generation MUST NOT
            // repopulate cache and MUST trigger onDiscardStaleValue.
            val enteredBlockingLoad = CountDownLatch(1)
            val releaseBlockingLoad = CountDownLatch(1)
            val finishedDiscard = CountDownLatch(1)
            val cacheWithDiscardSignal = HostScopedAsyncValueCache<String>(
                scope = scope,
                getCachedValue = { key -> backing[key] },
                putCachedValue = { key, value -> backing[key] = value },
                removeKeysWithPrefix = { prefix ->
                    backing.keys.removeAll { it.startsWith(prefix) }
                },
                onDiscardStaleValue = { stale ->
                    discarded.add(stale)
                    finishedDiscard.countDown()
                },
            )
            // Populate hostB via cacheWithDiscardSignal too so both paths run on the same instance.
            assertEquals("bmp-b1", cacheWithDiscardSignal.getOrLoad("hostB", keyB1) { "bmp-b1" })

            val blockingJob = async(Dispatchers.IO) {
                cacheWithDiscardSignal.getOrLoad("hostA", keyA1) {
                    enteredBlockingLoad.countDown()
                    releaseBlockingLoad.await(5, TimeUnit.SECONDS)
                    "stale-bmp-a1"
                }
            }
            assertTrue(enteredBlockingLoad.await(5, TimeUnit.SECONDS))

            // 2. Normal cancellable in-flight load for hostA MUST be cancelled on clearHost("hostA").
            val enteredCancellableLoad = CompletableDeferred<Unit>()
            val cancelledObserved = CompletableDeferred<Boolean>()
            val cancellableJob = async(Dispatchers.IO) {
                cacheWithDiscardSignal.getOrLoad("hostA", keyA2) {
                    try {
                        enteredCancellableLoad.complete(Unit)
                        CompletableDeferred<Unit>().await()
                        "never-reached"
                    } catch (e: kotlinx.coroutines.CancellationException) {
                        cancelledObserved.complete(true)
                        throw e
                    }
                }
            }
            enteredCancellableLoad.await()

            val genBefore = cacheWithDiscardSignal.generationOf("hostA")
            cacheWithDiscardSignal.clearHost("hostA")
            assertEquals(genBefore + 1L, cacheWithDiscardSignal.generationOf("hostA"))
            assertTrue(cancelledObserved.await())
            assertNull(cancellableJob.await())

            // Release the blocking load after clearHost; it must NOT repopulate cache.
            releaseBlockingLoad.countDown()
            assertTrue(finishedDiscard.await(5, TimeUnit.SECONDS))
            assertNull(blockingJob.await())
            assertNull(cacheWithDiscardSignal.getCached(keyA1))
            assertTrue(discarded.contains("stale-bmp-a1"))

            // hostB remains untouched.
            assertEquals("bmp-b1", cacheWithDiscardSignal.getCached(keyB1))

            // A fresh load for hostA under the new generation succeeds cleanly.
            assertEquals(
                "fresh-bmp-a1",
                cacheWithDiscardSignal.getOrLoad("hostA", keyA1) { "fresh-bmp-a1" },
            )
            assertEquals("fresh-bmp-a1", cacheWithDiscardSignal.getCached(keyA1))
        } finally {
            scope.cancel()
        }
    }
}
