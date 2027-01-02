package com.pocket4d.mobile.data

import com.pocket4d.mobile.ui.P4dIcons
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test
import java.io.EOFException
import java.io.IOException
import java.net.ProtocolException
import java.net.SocketException
import java.net.SocketTimeoutException

class AppUpdaterTest {

    // -----------------------------------------------------------------------
    // isNewerVersion
    // -----------------------------------------------------------------------

    @Test
    fun `isNewerVersion detects major minor and patch bumps numerically`() {
        assertTrue(AppUpdater.isNewerVersion("0.2.1", "v1.0.0"))
        assertTrue(AppUpdater.isNewerVersion("0.2.1", "v0.3.0"))
        assertTrue(AppUpdater.isNewerVersion("0.2.1", "v0.2.2"))
        // Numeric comparison rather than lexicographic ("10" > "2")
        assertTrue(AppUpdater.isNewerVersion("0.2.2", "v0.2.10"))
        assertTrue(AppUpdater.isNewerVersion("0.9.9", "v0.10.0"))
        assertTrue(AppUpdater.isNewerVersion("1.9.9", "2.0.0"))
    }

    @Test
    fun `isNewerVersion handles lowercase uppercase and missing v prefix`() {
        assertTrue(AppUpdater.isNewerVersion("0.2.1", "v0.2.2"))
        assertTrue(AppUpdater.isNewerVersion("0.2.1", "V0.2.2"))
        assertTrue(AppUpdater.isNewerVersion("0.2.1", "0.2.2"))
        assertTrue(AppUpdater.isNewerVersion("v0.2.1", "V0.3.0"))
        assertTrue(AppUpdater.isNewerVersion(" 0.2.1 ", " v0.2.2 "))
    }

    @Test
    fun `isNewerVersion returns false for equal and older versions`() {
        assertFalse(AppUpdater.isNewerVersion("0.2.1", "v0.2.1"))
        assertFalse(AppUpdater.isNewerVersion("v0.2.1", "0.2.1"))
        assertFalse(AppUpdater.isNewerVersion("0.2.1", "v0.2.0"))
        assertFalse(AppUpdater.isNewerVersion("0.3.0", "v0.2.9"))
        assertFalse(AppUpdater.isNewerVersion("1.0.0", "v0.9.9"))
        assertFalse(AppUpdater.isNewerVersion("0.2.10", "v0.2.2"))
    }

    @Test
    fun `isNewerVersion ignores prerelease tags containing hyphen and invalid inputs`() {
        assertFalse(AppUpdater.isNewerVersion("0.2.1", "v0.2.2-rc.1"))
        assertFalse(AppUpdater.isNewerVersion("0.2.1", "v0.3.0-alpha"))
        assertFalse(AppUpdater.isNewerVersion("0.2.1", "1.0.0-beta.2"))
        assertFalse(AppUpdater.isNewerVersion("0.2.1", ""))
        assertFalse(AppUpdater.isNewerVersion("0.2.1", "latest"))
        assertFalse(AppUpdater.isNewerVersion("0.2.1", "v0.2"))
        assertFalse(AppUpdater.isNewerVersion("invalid", "v0.3.0"))
    }

    // -----------------------------------------------------------------------
    // parseSha256Sums
    // -----------------------------------------------------------------------

    @Test
    fun `parseSha256Sums parses two-space and asterisk formats case-insensitively`() {
        val hashA = "a1b2c3d4e5f60718293a4b5c6d7e8f90123456789abcdef0123456789abcdef0"
        val hashBUpper = "ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789"
        val content = "\uFEFF" +
            "$hashA  p4d-windows-x64-v0.3.0.zip\r\n" +
            "$hashBUpper *p4d-android-arm64-v0.3.0.apk\r\n"

        assertEquals(
            hashA,
            AppUpdater.parseSha256Sums(content, "p4d-windows-x64-v0.3.0.zip"),
        )
        assertEquals(
            hashBUpper.lowercase(),
            AppUpdater.parseSha256Sums(content, "p4d-android-arm64-v0.3.0.apk"),
        )
    }

    @Test
    fun `parseSha256Sums returns null for missing entries and invalid hashes or separators`() {
        val validHash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        val shortHash = validHash.dropLast(1) // 63 chars
        val longHash = "${validHash}0" // 65 chars
        val nonHexHash = "g" + validHash.drop(1)

        val content = """
            $validHash  p4d-windows-x64-v0.3.0.zip
            $shortHash  p4d-android-arm64-short.apk
            $longHash  p4d-android-arm64-long.apk
            $nonHexHash  p4d-android-arm64-nonhex.apk
            $validHash p4d-android-arm64-single-space.apk
        """.trimIndent()

        assertNull(AppUpdater.parseSha256Sums(content, "p4d-android-arm64-missing.apk"))
        assertNull(AppUpdater.parseSha256Sums(content, "p4d-android-arm64-short.apk"))
        assertNull(AppUpdater.parseSha256Sums(content, "p4d-android-arm64-long.apk"))
        assertNull(AppUpdater.parseSha256Sums(content, "p4d-android-arm64-nonhex.apk"))
        assertNull(AppUpdater.parseSha256Sums(content, "p4d-android-arm64-single-space.apk"))
        assertNull(AppUpdater.parseSha256Sums(content, ""))
    }

    // -----------------------------------------------------------------------
    // parseLatestReleaseJson
    // -----------------------------------------------------------------------

    @Test
    fun `parseLatestReleaseJson extracts release metadata APK asset and SHA256SUMS`() {
        val json = """
            {
              "tag_name": "v0.3.0",
              "html_url": "https://github.com/biground/Pocket4D/releases/tag/v0.3.0",
              "body": "### Pocket4D v0.3.0\n- Android in-app update\n- \"SHA-256\" verified \u2713",
              "draft": false,
              "prerelease": false,
              "assets": [
                {
                  "name": "p4d-windows-x64-v0.3.0-setup.exe",
                  "size": 42000000,
                  "browser_download_url": "https://github.com/biground/Pocket4D/releases/download/v0.3.0/p4d-windows-x64-v0.3.0-setup.exe"
                },
                {
                  "name": "p4d-android-arm64-v0.3.0.apk",
                  "size": 25165824,
                  "browser_download_url": "https://github.com/biground/Pocket4D/releases/download/v0.3.0/p4d-android-arm64-v0.3.0.apk"
                },
                {
                  "name": "SHA256SUMS.txt",
                  "size": 512,
                  "browser_download_url": "https://github.com/biground/Pocket4D/releases/download/v0.3.0/SHA256SUMS.txt"
                }
              ]
            }
        """.trimIndent()

        val release = AppUpdater.parseLatestReleaseJson(json)
        assertNotNull(release)
        release!!
        assertEquals("v0.3.0", release.tagName)
        assertEquals("0.3.0", release.normalizedVersion)
        assertEquals(
            "https://github.com/biground/Pocket4D/releases/tag/v0.3.0",
            release.htmlUrl,
        )
        assertTrue(release.body.contains("Android in-app update"))
        assertTrue(release.body.contains("\"SHA-256\""))
        assertEquals("p4d-android-arm64-v0.3.0.apk", release.apkName)
        assertEquals(25_165_824L, release.apkSize)
        assertEquals(
            "https://github.com/biground/Pocket4D/releases/download/v0.3.0/p4d-android-arm64-v0.3.0.apk",
            release.apkDownloadUrl,
        )
        assertEquals(
            "https://github.com/biground/Pocket4D/releases/download/v0.3.0/SHA256SUMS.txt",
            release.sha256SumsUrl,
        )
    }

    @Test
    fun `parseLatestReleaseJson returns null when APK asset is missing`() {
        val json = """
            {
              "tag_name": "v0.3.0",
              "html_url": "https://github.com/biground/Pocket4D/releases/tag/v0.3.0",
              "body": null,
              "assets": [
                {
                  "name": "p4d-windows-x64-v0.3.0.zip",
                  "size": 1024,
                  "browser_download_url": "https://github.com/biground/Pocket4D/releases/download/v0.3.0/p4d-windows-x64-v0.3.0.zip"
                },
                {
                  "name": "SHA256SUMS.txt",
                  "size": 128,
                  "browser_download_url": "https://github.com/biground/Pocket4D/releases/download/v0.3.0/SHA256SUMS.txt"
                }
              ]
            }
        """.trimIndent()

        assertNull(AppUpdater.parseLatestReleaseJson(json))
    }

    @Test
    fun `parseLatestReleaseJson returns null when SHA256SUMS asset is missing`() {
        val json = """
            {
              "tag_name": "v0.3.0",
              "html_url": "https://github.com/biground/Pocket4D/releases/tag/v0.3.0",
              "body": "Notes",
              "assets": [
                {
                  "name": "p4d-android-arm64-v0.3.0.apk",
                  "size": 20000000,
                  "browser_download_url": "https://github.com/biground/Pocket4D/releases/download/v0.3.0/p4d-android-arm64-v0.3.0.apk"
                }
              ]
            }
        """.trimIndent()

        assertNull(AppUpdater.parseLatestReleaseJson(json))
    }

    @Test
    fun `parseLatestReleaseJson rejects non-HTTPS download URLs and malformed JSON`() {
        val insecureJson = """
            {
              "tag_name": "v0.3.0",
              "html_url": "https://github.com/biground/Pocket4D/releases/tag/v0.3.0",
              "body": "",
              "assets": [
                {
                  "name": "p4d-android-arm64-v0.3.0.apk",
                  "size": 20000000,
                  "browser_download_url": "http://example.com/p4d-android-arm64-v0.3.0.apk"
                },
                {
                  "name": "SHA256SUMS.txt",
                  "size": 256,
                  "browser_download_url": "https://github.com/biground/Pocket4D/releases/download/v0.3.0/SHA256SUMS.txt"
                }
              ]
            }
        """.trimIndent()

        assertNull(AppUpdater.parseLatestReleaseJson(insecureJson))
        assertNull(AppUpdater.parseLatestReleaseJson("{not valid json"))
        assertNull(AppUpdater.parseLatestReleaseJson("[]"))
    }

    @Test
    fun `latest release API URL targets biground Pocket4D repo`() {
        assertEquals(
            "https://api.github.com/repos/biground/Pocket4D/releases/latest",
            AppUpdater.LATEST_RELEASE_API_URL,
        )
    }

    @Test
    fun `download vector icon uses 24dp viewport`() {
        val icon = P4dIcons.Download
        assertEquals("P4d.Download", icon.name)
        assertEquals(24f, icon.viewportWidth)
        assertEquals(24f, icon.viewportHeight)
    }

    // -----------------------------------------------------------------------
    // WO-203: GitCode mirror parsing, Auto fallback & per-download temp file
    // -----------------------------------------------------------------------

    @Test
    fun `parseLatestReleaseJson parses GitCode payload missing size html_url and ignores source archives`() {
        val gitcodeJson = """
            {
              "tag_name": "v0.2.3",
              "name": "v0.2.3",
              "body": "Pocket4D v0.2.3 中文发布说明",
              "created_at": "2027-01-01T01:57:36+08:00",
              "prerelease": false,
              "assets": [
                {
                  "name": "p4d-android-arm64-v0.2.3.apk",
                  "browser_download_url": "https://raw.gitcode.com/biground/Pocket4D/archive/refs/heads/v0.2.3.zip",
                  "type": "source"
                },
                {
                  "name": "p4d-android-arm64-v0.2.3.apk",
                  "browser_download_url": "https://raw.gitcode.com/biground/Pocket4D/archive/refs/tags/v0.2.3.apk"
                },
                {
                  "name": "p4d-android-arm64-v0.2.3.apk",
                  "browser_download_url": "https://gitcode.com/biground/Pocket4D/releases/download/v0.2.3/p4d-android-arm64-v0.2.3.apk",
                  "type": "attach"
                },
                {
                  "name": "SHA256SUMS.txt",
                  "browser_download_url": "https://gitcode.com/biground/Pocket4D/releases/download/v0.2.3/SHA256SUMS.txt",
                  "type": "attach"
                }
              ]
            }
        """.trimIndent()

        val release = AppUpdater.parseLatestReleaseJson(gitcodeJson, source = UpdateMirror.GITCODE)
        assertNotNull(release)
        release!!
        assertEquals("v0.2.3", release.tagName)
        assertEquals("https://gitcode.com/biground/Pocket4D/releases/tag/v0.2.3", release.htmlUrl)
        assertEquals("2027-01-01T01:57:36+08:00", release.publishedAt)
        assertEquals(UpdateMirror.GITCODE, release.source)
        assertEquals("p4d-android-arm64-v0.2.3.apk", release.apkName)
        assertEquals(0L, release.apkSize)
        assertEquals(
            "https://gitcode.com/biground/Pocket4D/releases/download/v0.2.3/p4d-android-arm64-v0.2.3.apk",
            release.apkDownloadUrl,
        )
        assertEquals(
            "https://gitcode.com/biground/Pocket4D/releases/download/v0.2.3/SHA256SUMS.txt",
            release.sha256SumsUrl,
        )
    }

    @Test
    fun `checkLatestReleaseWithFetcher handles Auto GitCode-first and GitHub fallback`() = runBlocking {
        val gitcodeValidJson = """
            {
              "tag_name": "v0.3.0",
              "created_at": "2027-01-01T00:00:00Z",
              "assets": [
                {
                  "name": "p4d-android-arm64-v0.3.0.apk",
                  "browser_download_url": "https://gitcode.com/biground/Pocket4D/releases/download/v0.3.0/p4d-android-arm64-v0.3.0.apk"
                },
                {
                  "name": "SHA256SUMS.txt",
                  "browser_download_url": "https://gitcode.com/biground/Pocket4D/releases/download/v0.3.0/SHA256SUMS.txt"
                }
              ]
            }
        """.trimIndent()
        val gitcodeMissingSumsJson = """
            {
              "tag_name": "v0.3.0",
              "assets": [
                {
                  "name": "p4d-android-arm64-v0.3.0.apk",
                  "browser_download_url": "https://gitcode.com/biground/Pocket4D/releases/download/v0.3.0/p4d-android-arm64-v0.3.0.apk"
                }
              ]
            }
        """.trimIndent()
        val githubValidJson = """
            {
              "tag_name": "v0.3.0",
              "html_url": "https://github.com/biground/Pocket4D/releases/tag/v0.3.0",
              "published_at": "2027-01-01T00:00:00Z",
              "assets": [
                {
                  "name": "p4d-android-arm64-v0.3.0.apk",
                  "size": 30000000,
                  "browser_download_url": "https://github.com/biground/Pocket4D/releases/download/v0.3.0/p4d-android-arm64-v0.3.0.apk"
                },
                {
                  "name": "SHA256SUMS.txt",
                  "size": 256,
                  "browser_download_url": "https://github.com/biground/Pocket4D/releases/download/v0.3.0/SHA256SUMS.txt"
                }
              ]
            }
        """.trimIndent()

        // 1. Auto prefers GitCode when complete & newer without touching GitHub
        val visited1 = mutableListOf<UpdateMirror>()
        val r1 = AppUpdater.checkLatestReleaseWithFetcher("0.2.3", UpdateSource.AUTO) { mirror ->
            visited1 += mirror
            if (mirror == UpdateMirror.GITCODE) gitcodeValidJson else error("GitHub should not be called")
        }
        assertTrue(r1 is UpdateCheckResult.UpdateAvailable)
        assertEquals(UpdateMirror.GITCODE, (r1 as UpdateCheckResult.UpdateAvailable).release.source)
        assertEquals(listOf(UpdateMirror.GITCODE), visited1)

        // 2. Auto falls back to GitHub when GitCode throws network error
        val visited2 = mutableListOf<UpdateMirror>()
        val r2 = AppUpdater.checkLatestReleaseWithFetcher("0.2.3", UpdateSource.AUTO) { mirror ->
            visited2 += mirror
            when (mirror) {
                UpdateMirror.GITCODE -> throw IOException("gitcode timeout")
                UpdateMirror.GITHUB -> githubValidJson
            }
        }
        assertTrue(r2 is UpdateCheckResult.UpdateAvailable)
        assertEquals(UpdateMirror.GITHUB, (r2 as UpdateCheckResult.UpdateAvailable).release.source)
        assertEquals(listOf(UpdateMirror.GITCODE, UpdateMirror.GITHUB), visited2)

        // 3. Auto falls back to GitHub when GitCode lacks SHA256SUMS.txt
        val visited3 = mutableListOf<UpdateMirror>()
        val r3 = AppUpdater.checkLatestReleaseWithFetcher("0.2.3", UpdateSource.AUTO) { mirror ->
            visited3 += mirror
            when (mirror) {
                UpdateMirror.GITCODE -> gitcodeMissingSumsJson
                UpdateMirror.GITHUB -> githubValidJson
            }
        }
        assertTrue(r3 is UpdateCheckResult.UpdateAvailable)
        assertEquals(UpdateMirror.GITHUB, (r3 as UpdateCheckResult.UpdateAvailable).release.source)
        assertEquals(listOf(UpdateMirror.GITCODE, UpdateMirror.GITHUB), visited3)

        // 4. Explicit GITHUB / GITCODE never touch the other mirror
        val rGh = AppUpdater.checkLatestReleaseWithFetcher("0.2.3", UpdateSource.GITHUB) { mirror ->
            assertEquals(UpdateMirror.GITHUB, mirror)
            githubValidJson
        }
        assertEquals(UpdateMirror.GITHUB, (rGh as UpdateCheckResult.UpdateAvailable).release.source)

        val rGc = AppUpdater.checkLatestReleaseWithFetcher("0.2.3", UpdateSource.GITCODE) { mirror ->
            assertEquals(UpdateMirror.GITCODE, mirror)
            gitcodeValidJson
        }
        assertEquals(UpdateMirror.GITCODE, (rGc as UpdateCheckResult.UpdateAvailable).release.source)
    }

    @Test
    fun `UpdateSource wire mapping and unique per-download part filenames`() {
        assertEquals(UpdateSource.AUTO, UpdateSource.fromWire(null))
        assertEquals(UpdateSource.AUTO, UpdateSource.fromWire("unknown"))
        assertEquals(UpdateSource.GITCODE, UpdateSource.fromWire("gitcode"))
        assertEquals(UpdateSource.GITHUB, UpdateSource.fromWire("GITHUB"))

        assertEquals(
            "https://api.gitcode.com/api/v5/repos/biground/Pocket4D/releases/latest",
            AppUpdater.GITCODE_LATEST_RELEASE_API_URL,
        )
        assertEquals(
            "https://gitcode.com/biground/Pocket4D/releases/tag",
            AppUpdater.GITCODE_RELEASE_TAG_BASE_URL,
        )

        val p1 = AppUpdater.buildTempPartFileName("p4d-android-arm64-v0.3.0.apk", 1L, 1700000000000L)
        val p2 = AppUpdater.buildTempPartFileName("p4d-android-arm64-v0.3.0.apk", 2L, 1700000000000L)
        assertNotEquals(p1, p2)
        assertTrue(p1.endsWith(".part"))
        assertTrue(p2.endsWith(".part"))
    }

    // -----------------------------------------------------------------------
    // WO-210: 4G+VPN transient stream error classification & bounded retry
    // -----------------------------------------------------------------------

    @Test
    fun `isRetryableDownloadException classifies transient stream errors vs non-retryable failures`() {
        // Retryable transient network / stream exceptions
        assertTrue(AppUpdater.isRetryableDownloadException(EOFException("unexpected end of stream")))
        assertTrue(AppUpdater.isRetryableDownloadException(IOException("unexpected end of stream on Connection")))
        assertTrue(AppUpdater.isRetryableDownloadException(SocketTimeoutException("Read timed out")))
        assertTrue(AppUpdater.isRetryableDownloadException(ProtocolException("unexpected end of stream")))
        assertTrue(AppUpdater.isRetryableDownloadException(SocketException("Connection reset")))
        assertTrue(
            AppUpdater.isRetryableDownloadException(
                IOException("wrapper", EOFException("premature eof")),
            ),
        )
        assertTrue(
            AppUpdater.isRetryableDownloadException(
                AppUpdater.HttpStatusException(503, "下载安装包失败（HTTP 503）"),
            ),
        )

        // Strictly non-retryable integrity, HTTP 4xx, and cancellation failures
        assertFalse(
            AppUpdater.isRetryableDownloadException(
                AppUpdater.ApkSha256MismatchException("APK SHA-256 校验失败，已中止安装"),
            ),
        )
        assertFalse(
            AppUpdater.isRetryableDownloadException(
                IOException("APK SHA-256 校验失败，已中止安装"),
            ),
        )
        assertFalse(
            AppUpdater.isRetryableDownloadException(
                AppUpdater.HttpStatusException(404, "下载安装包失败（HTTP 404）"),
            ),
        )
        assertFalse(
            AppUpdater.isRetryableDownloadException(
                IOException("下载安装包失败（HTTP 404）"),
            ),
        )
        assertFalse(
            AppUpdater.isRetryableDownloadException(
                CancellationException("下载已取消"),
            ),
        )
        assertFalse(
            AppUpdater.isRetryableDownloadException(
                IllegalArgumentException("bad argument"),
            ),
        )
    }

    @Test
    fun `executeWithDownloadRetry retries transient EOF up to 3 attempts and aborts immediately on non-retryable errors`() =
        runBlocking {
            // 1. Transient EOFException / unexpected end of stream retries cleanly with configured backoff
            var transientAttempts = 0
            val recordedDelays = mutableListOf<Long>()
            val recovered = AppUpdater.executeWithDownloadRetry(
                maxAttempts = 3,
                backoffMs = longArrayOf(600L, 1_500L),
                delayFn = { recordedDelays += it },
            ) { attempt ->
                transientAttempts = attempt
                when (attempt) {
                    1 -> throw EOFException("unexpected end of stream")
                    2 -> throw IOException("unexpected end of stream on com.android.okhttp")
                    else -> "verified-apk"
                }
            }
            assertEquals("verified-apk", recovered)
            assertEquals(3, transientAttempts)
            assertEquals(listOf(600L, 1_500L), recordedDelays)

            // 2. SHA-256 mismatch is never retried
            var shaAttempts = 0
            val shaDelays = mutableListOf<Long>()
            try {
                AppUpdater.executeWithDownloadRetry(
                    maxAttempts = 3,
                    backoffMs = longArrayOf(600L, 1_500L),
                    delayFn = { shaDelays += it },
                ) { attempt ->
                    shaAttempts = attempt
                    throw AppUpdater.ApkSha256MismatchException("APK SHA-256 校验失败，已中止安装")
                }
                fail("expected ApkSha256MismatchException")
            } catch (_: AppUpdater.ApkSha256MismatchException) {
                // expected
            }
            assertEquals(1, shaAttempts)
            assertTrue(shaDelays.isEmpty())

            // 3. HTTP 404 is never retried
            var notFoundAttempts = 0
            val notFoundDelays = mutableListOf<Long>()
            try {
                AppUpdater.executeWithDownloadRetry(
                    maxAttempts = 3,
                    backoffMs = longArrayOf(600L, 1_500L),
                    delayFn = { notFoundDelays += it },
                ) { attempt ->
                    notFoundAttempts = attempt
                    throw AppUpdater.HttpStatusException(404, "下载安装包失败（HTTP 404）")
                }
                fail("expected HttpStatusException")
            } catch (e: AppUpdater.HttpStatusException) {
                assertEquals(404, e.statusCode)
            }
            assertEquals(1, notFoundAttempts)
            assertTrue(notFoundDelays.isEmpty())

            // 4. CancellationException propagates immediately without retry
            var cancelAttempts = 0
            try {
                AppUpdater.executeWithDownloadRetry(
                    maxAttempts = 3,
                    backoffMs = longArrayOf(600L, 1_500L),
                    delayFn = { fail("must not delay on cancellation") },
                ) { attempt ->
                    cancelAttempts = attempt
                    throw CancellationException("user cancelled")
                }
                fail("expected CancellationException")
            } catch (_: CancellationException) {
                // expected
            }
            assertEquals(1, cancelAttempts)
        }
}
