package com.pocket4d.mobile.data

import com.pocket4d.mobile.ui.P4dIcons
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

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
}
