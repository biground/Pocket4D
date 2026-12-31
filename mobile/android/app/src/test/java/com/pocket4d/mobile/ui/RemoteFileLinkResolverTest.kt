package com.pocket4d.mobile.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class RemoteFileLinkResolverTest {

    @Test
    fun `resolves Windows file URI with fragment against explicit workspace root case-insensitively`() {
        val url = "file:///C:/Users/cyt4b/Documents/WorkSpace/AAABiground/gpui-harness-workbench/docs/wo191-quota-particles-demo.html#L10-L20"
        val resolvedForward = resolveRemoteFileLink(
            rawUrl = url,
            workspaceRootPath = "C:/Users/cyt4b/Documents/WorkSpace/AAABiground/gpui-harness-workbench",
        )
        assertEquals("docs/wo191-quota-particles-demo.html", resolvedForward)

        val resolvedBackslashCaseDiff = resolveRemoteFileLink(
            rawUrl = url,
            workspaceRootPath = """c:\users\cyt4b\documents\workspace\aaabiground\gpui-harness-workbench\""",
        )
        assertEquals("docs/wo191-quota-particles-demo.html", resolvedBackslashCaseDiff)
    }

    @Test
    fun `resolves Windows file URI via workspaceName fallback when rootPath is absent`() {
        val url = "file:///C:/Users/cyt4b/Documents/WorkSpace/AAABiground/gpui-harness-workbench/docs/wo191-quota-particles-demo.html#L10-L20"
        val resolved = resolveRemoteFileLink(
            rawUrl = url,
            workspaceRootPath = null,
            workspaceName = "gpui-harness-workbench",
        )
        assertEquals("docs/wo191-quota-particles-demo.html", resolved)
    }

    @Test
    fun `resolves POSIX macOS and Linux file URI with and without line fragments`() {
        assertEquals(
            "README.md",
            resolveRemoteFileLink(
                rawUrl = "file:///Users/me/repo/README.md",
                workspaceRootPath = "/Users/me/repo",
            ),
        )
        assertEquals(
            "src/lib.rs",
            resolveRemoteFileLink(
                rawUrl = "file://localhost/Users/me/repo/src/lib.rs#L42",
                workspaceRootPath = "/Users/me/repo/",
            ),
        )
        assertEquals(
            "README.md",
            resolveRemoteFileLink(
                rawUrl = "file:///Users/me/repo/README.md#overview",
                workspaceRootPath = null,
                workspaceName = "repo",
            ),
        )
    }

    @Test
    fun `decodes percent-encoded UTF-8 Chinese filenames, spaces, and preserves literal plus`() {
        assertEquals(
            "docs/测试.md",
            resolveRemoteFileLink(
                rawUrl = "file:///C:/Users/me/repo/docs/%E6%B5%8B%E8%AF%95.md",
                workspaceRootPath = "C:/Users/me/repo",
            ),
        )
        assertEquals(
            "docs/my report/c++ guide.md",
            resolveRemoteFileLink(
                rawUrl = "file:///C:/Users/me/repo/docs/my%20report/c++%20guide.md#L1-L5",
                workspaceRootPath = "C:/Users/me/repo",
            ),
        )
        assertEquals(
            "docs/测试 文档.html",
            resolveRemoteFileLink(
                rawUrl = "<./docs/%E6%B5%8B%E8%AF%95%20%E6%96%87%E6%A1%A3.html>",
                workspaceRootPath = null,
            ),
        )
    }

    @Test
    fun `normalizes relative links and supports baseFilePath inside opened markdown`() {
        assertEquals("docs/a.html", resolveRemoteFileLink("./docs/a.html", null))
        assertEquals("docs/a.html", resolveRemoteFileLink("docs/a.html", null))
        assertEquals("README.md", resolveRemoteFileLink("README.md", null))
        assertEquals("docs/a.html", resolveRemoteFileLink("./docs/./a.html#L5", null))

        // Links inside an already-opened Markdown document (`docs/guide.md`)
        assertEquals(
            "docs/demo.html",
            resolveRemoteFileLink("./demo.html", baseFilePath = "docs/guide.md"),
        )
        assertEquals(
            "README.md",
            resolveRemoteFileLink("../README.md", baseFilePath = "docs/guide.md"),
        )
        assertNull(
            resolveRemoteFileLink("../../outside-secret.txt", baseFilePath = "docs/guide.md"),
        )
    }

    @Test
    fun `strictly rejects path traversal, outside-root paths, sibling prefixes, UNC, and web schemes`() {
        // Traversal
        assertNull(resolveRemoteFileLink("../secret", "C:/Users/me/repo"))
        assertNull(resolveRemoteFileLink("docs/../../secret.txt", "C:/Users/me/repo"))
        assertNull(resolveRemoteFileLink("..", "C:/Users/me/repo"))
        assertNull(resolveRemoteFileLink("file:///C:/Users/me/repo/../secret.txt", "C:/Users/me/repo"))

        // Outside root & sibling prefix attack (`/repo` vs `/repo-secret`)
        assertNull(resolveRemoteFileLink("file:///C:/Users/me/repo-secret/key.txt", "C:/Users/me/repo"))
        assertNull(resolveRemoteFileLink("file:///etc/passwd", "/Users/me/repo"))
        assertNull(resolveRemoteFileLink("file://evil-server/share/a.txt", "C:/Users/me/repo"))

        // Control chars & NTFS ADS / drive-relative
        assertNull(resolveRemoteFileLink("docs/a.txt%00.png", "C:/Users/me/repo"))
        assertNull(resolveRemoteFileLink("docs/a.txt:hidden", "C:/Users/me/repo"))
        assertNull(resolveRemoteFileLink("C:relative.txt", "C:/Users/me/repo"))

        // Non-file schemes & anchors
        assertNull(resolveRemoteFileLink("https://example.com/docs/a.html", "C:/Users/me/repo"))
        assertNull(resolveRemoteFileLink("http://localhost:8080/index.html", "C:/Users/me/repo"))
        assertNull(resolveRemoteFileLink("mailto:dev@example.com", "C:/Users/me/repo"))
        assertNull(resolveRemoteFileLink("thread://host-1/thread-1", "C:/Users/me/repo"))
        assertNull(resolveRemoteFileLink("p4d://open", "C:/Users/me/repo"))
        assertNull(resolveRemoteFileLink("javascript:alert(1)", "C:/Users/me/repo"))
        assertNull(resolveRemoteFileLink("#section-anchor", "C:/Users/me/repo"))

        assertFalse(isRemoteFileLinkCandidate("https://example.com"))
        assertFalse(isRemoteFileLinkCandidate("thread://h/t"))
        assertFalse(isRemoteFileLinkCandidate("p4d://foo"))
        assertTrue(isRemoteFileLinkCandidate("file:///C:/repo/a.html"))
        assertTrue(isRemoteFileLinkCandidate("./docs/a.md"))
    }

    @Test
    fun `inline markdown parser emits Image spans and preserves file links`() {
        val text = "查看 [演示页](file:///C:/repo/docs/demo.html) 以及 ![效果图](./assets/shot.png) 和 ![](assets/empty-alt.svg)"
        val spans = parseInlineMarkdownSpans(text)
        val links = spans.filterIsInstance<InlineMdSpan.Link>()
        val images = spans.filterIsInstance<InlineMdSpan.Image>()
        assertEquals(listOf("演示页" to "file:///C:/repo/docs/demo.html"), links.map { it.label to it.url })
        assertEquals(
            listOf("效果图" to "./assets/shot.png", "" to "assets/empty-alt.svg"),
            images.map { it.alt to it.url },
        )
    }

    @Test
    fun `buildSandboxedHtmlDocument injects offline CSP right after real head tag and preserves body attributes`() {
        val raw = """<!DOCTYPE html><!-- <head>fake</head> --><html lang="zh"><head><title>Demo</title></head><body class="dark"><script>console.log(1)</script></body></html>"""
        val wrapped = buildSandboxedHtmlDocument(raw)
        assertTrue(wrapped.contains("""<head>$SANDBOXED_HTML_CSP_META<title>Demo</title></head>"""))
        assertTrue(wrapped.contains("""<body class="dark">"""))
        assertTrue(wrapped.contains("connect-src 'none'"))
        assertTrue(wrapped.contains("script-src 'unsafe-inline'"))

        val svgDoc = buildSandboxedSvgDocument("""<svg xmlns="http://www.w3.org/2000/svg"></svg>""")
        assertTrue(svgDoc.contains("script-src 'none'"))
        assertTrue(svgDoc.contains("<svg"))
    }
}
