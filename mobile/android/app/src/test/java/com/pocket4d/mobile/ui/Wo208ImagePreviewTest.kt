package com.pocket4d.mobile.ui

import com.pocket4d.mobile.data.RemoteFileTransfer
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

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
}
