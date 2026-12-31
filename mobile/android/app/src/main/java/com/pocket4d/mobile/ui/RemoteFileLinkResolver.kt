package com.pocket4d.mobile.ui

import com.pocket4d.mobile.data.InteractionPayload
import com.pocket4d.mobile.data.RemoteFileTransfer
import com.pocket4d.mobile.data.SequencedTranscriptItem
import com.pocket4d.mobile.data.ToolPayload
import com.pocket4d.mobile.data.TranscriptItem
import java.io.ByteArrayOutputStream
import java.util.Locale

private val WEB_SCHEMES = setOf("http", "https", "mailto")
private val MULTI_CHAR_SCHEME_REGEX = Regex("""^[A-Za-z][A-Za-z0-9+.-]{1,}:""")
private val WINDOWS_DRIVE_PATH_REGEX = Regex("""^[A-Za-z]:[/\\]""")
private val LEADING_SLASH_WINDOWS_DRIVE_REGEX = Regex("""^/+([A-Za-z]:/)""")
private val HTML_COMMENT_REGEX = Regex("""<!--[\s\S]*?-->""")
private val HEAD_OPEN_TAG_REGEX = Regex("""<head(?:\s[^>]*)?>""", RegexOption.IGNORE_CASE)
private val HTML_OPEN_TAG_REGEX = Regex("""<html(?:\s[^>]*)?>""", RegexOption.IGNORE_CASE)

internal const val SANDBOXED_HTML_CSP_META =
    """<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; connect-src 'none'; media-src data:; object-src 'none'; frame-src 'none'; base-uri 'none'; form-action 'none';">"""

internal const val SANDBOXED_SVG_CSP_META =
    """<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:; connect-src 'none'; media-src 'none'; object-src 'none'; frame-src 'none'; base-uri 'none'; form-action 'none';">"""

private fun unwrapLinkDestination(rawUrl: String): String {
    val trimmed = rawUrl.trim()
    return if (trimmed.length >= 2 && trimmed.startsWith('<') && trimmed.endsWith('>')) {
        trimmed.substring(1, trimmed.length - 1).trim()
    } else {
        trimmed
    }
}

/**
 * Returns `true` for standard external web/mail links (`http://`, `https://`, `mailto:`).
 */
internal fun isWebOrExternalLink(rawUrl: String): Boolean {
    val cleaned = unwrapLinkDestination(rawUrl)
    val colon = cleaned.indexOf(':')
    if (colon <= 1) return false
    val scheme = cleaned.substring(0, colon).lowercase(Locale.ROOT)
    return scheme in WEB_SCHEMES
}

/**
 * Returns `true` when [rawUrl] is a `file://` URI or a local/workspace-relative file path
 * (and NOT `http`/`https`/`mailto`/`thread://`/`p4d://` or another non-file URI scheme).
 */
internal fun isRemoteFileLinkCandidate(rawUrl: String): Boolean {
    val cleaned = unwrapLinkDestination(rawUrl)
    if (cleaned.isEmpty() || cleaned.startsWith('#')) return false
    if (cleaned.startsWith("file://", ignoreCase = true)) return true
    if (WINDOWS_DRIVE_PATH_REGEX.containsMatchIn(cleaned)) return true
    if (MULTI_CHAR_SCHEME_REGEX.containsMatchIn(cleaned)) return false
    return true
}

/**
 * Strict UTF-8 percent-decoder that preserves literal `+` characters (unlike `URLDecoder`, which
 * corrupts filenames like `c++.md` into `c  .md`). Malformed `%` escapes are preserved literally.
 */
internal fun percentDecodeUtf8(input: String): String {
    if (!input.contains('%')) return input
    val sb = StringBuilder(input.length)
    val byteBuf = ByteArrayOutputStream()
    var i = 0
    while (i < input.length) {
        val ch = input[i]
        if (ch == '%' && i + 2 < input.length) {
            val hi = hexDigitValue(input[i + 1])
            val lo = hexDigitValue(input[i + 2])
            if (hi >= 0 && lo >= 0) {
                byteBuf.write((hi shl 4) or lo)
                i += 3
                continue
            }
        }
        if (byteBuf.size() > 0) {
            sb.append(String(byteBuf.toByteArray(), Charsets.UTF_8))
            byteBuf.reset()
        }
        sb.append(ch)
        i++
    }
    if (byteBuf.size() > 0) {
        sb.append(String(byteBuf.toByteArray(), Charsets.UTF_8))
    }
    return sb.toString()
}

private fun hexDigitValue(ch: Char): Int = when (ch) {
    in '0'..'9' -> ch - '0'
    in 'a'..'f' -> ch - 'a' + 10
    in 'A'..'F' -> ch - 'A' + 10
    else -> -1
}

/**
 * Extracts a clean, human-readable filename from a `file:///` URI or relative/absolute path
 * (stripping `#L...` fragments, query strings, and percent-encoding).
 */
internal fun extractFileNameFromLink(rawUrl: String): String {
    var cleaned = unwrapLinkDestination(rawUrl)
    cleaned = cleaned.substringBefore('#').substringBefore('?').trim()
    if (cleaned.startsWith("file://", ignoreCase = true)) {
        cleaned = cleaned.substring(7)
        if (cleaned.startsWith("localhost/", ignoreCase = true)) {
            cleaned = cleaned.substring("localhost".length)
        }
    }
    cleaned = percentDecodeUtf8(cleaned).replace('\\', '/').trimEnd('/')
    return cleaned.substringAfterLast('/')
}

private fun normalizeRootPath(rawRoot: String): String {
    var root = unwrapLinkDestination(rawRoot)
    if (root.startsWith("file://", ignoreCase = true)) {
        root = root.substring(7)
        if (root.startsWith("localhost/", ignoreCase = true)) {
            root = root.substring("localhost".length)
        }
        root = percentDecodeUtf8(root)
    }
    root = root.replace('\\', '/')
    if (root.startsWith("//?/")) {
        root = root.removePrefix("//?/")
    }
    root = LEADING_SLASH_WINDOWS_DRIVE_REGEX.replaceFirst(root, "$1")
    return root.trimEnd('/')
}

/**
 * Resolves a remote file link (`file:///` URI, desktop absolute path, or workspace-relative path)
 * into a clean, validated workspace-relative path safe to pass to `read_file` / `read_file_bytes`.
 *
 * Handles:
 * - Windows `file:///C:/Users/.../repo/docs/a.html#L10-L20` (case-insensitive drive prefix match)
 * - POSIX `file:///Users/me/repo/README.md#section`
 * - Percent-encoded UTF-8 filenames (`%20`, `%E6%B5%8B%E8%AF%95.md`) without corrupting `+`
 * - Relative links (`./docs/a.html`, `docs/a.html`, `README.md`)
 * - Links inside an already-opened Markdown document via optional [baseFilePath]
 * - Fallback resolution via [workspaceName] when [workspaceRootPath] is unavailable on mobile
 * - Strict rejection of path traversal (`../secret`, `docs/../../secret`), UNC hosts, sibling
 *   prefixes (`/repo-secret`), control chars, NTFS ADS colons, and non-file URI schemes.
 */
internal fun resolveRemoteFileLink(
    rawUrl: String,
    workspaceRootPath: String? = null,
    workspaceName: String? = null,
    baseFilePath: String? = null,
): String? {
    val cleaned = unwrapLinkDestination(rawUrl)
    if (!isRemoteFileLinkCandidate(cleaned)) return null

    // Strip `#L10-L20` / `#anchor` fragment and optional `?query`
    val withoutFragment = cleaned.substringBefore('#').substringBefore('?').trim()
    if (withoutFragment.isEmpty()) return null
    if (withoutFragment.any { it.code < 0x20 || it.code == 0x7F }) return null

    var normalizedPath: String
    if (withoutFragment.startsWith("file://", ignoreCase = true)) {
        var remainder = withoutFragment.substring(7)
        if (remainder.startsWith("localhost/", ignoreCase = true)) {
            remainder = remainder.substring("localhost".length)
        }
        // Must start with `/` (local file URI); reject remote UNC host like `file://server/share/a`
        if (!remainder.startsWith('/')) return null
        normalizedPath = percentDecodeUtf8(remainder).replace('\\', '/')
        if (normalizedPath.startsWith("//?/")) {
            normalizedPath = normalizedPath.removePrefix("//?/")
        }
        normalizedPath = LEADING_SLASH_WINDOWS_DRIVE_REGEX.replaceFirst(normalizedPath, "$1")
    } else {
        normalizedPath = percentDecodeUtf8(withoutFragment).replace('\\', '/')
        if (normalizedPath.startsWith("//?/")) {
            normalizedPath = normalizedPath.removePrefix("//?/")
        }
    }

    if (normalizedPath.isEmpty() || normalizedPath.any { it.code < 0x20 || it.code == 0x7F }) {
        return null
    }
    // Reject UNC paths (`//server/share/...`)
    if (normalizedPath.startsWith("//")) return null

    val isWindowsAbs = normalizedPath.length >= 3 &&
        normalizedPath[0].isLetter() &&
        normalizedPath[1] == ':' &&
        normalizedPath[2] == '/'
    val isPosixAbs = normalizedPath.startsWith("/")

    if (isWindowsAbs || isPosixAbs) {
        val candidateRel = stripWorkspacePrefix(
            absPath = normalizedPath,
            isWindowsAbs = isWindowsAbs,
            workspaceRootPath = workspaceRootPath,
            workspaceName = workspaceName,
        ) ?: return null
        // Absolute path already resolved against workspace root -> NEVER allow `..`
        return normalizeSafeRelativeSegments(candidateRel, baseDirSegments = emptyList(), allowParentPop = false)
    }

    // Relative path: reject any colon (drive-relative `C:foo` or NTFS ADS `foo:stream`)
    if (normalizedPath.contains(':')) return null

    val baseDirSegments = baseFilePath
        ?.let { RemoteFileTransfer.validateRelativePath(it) }
        ?.split('/')
        ?.dropLast(1)
        .orEmpty()

    return normalizeSafeRelativeSegments(
        rawRelative = normalizedPath,
        baseDirSegments = baseDirSegments,
        allowParentPop = baseDirSegments.isNotEmpty(),
    )
}

private fun stripWorkspacePrefix(
    absPath: String,
    isWindowsAbs: Boolean,
    workspaceRootPath: String?,
    workspaceName: String?,
): String? {
    val explicitRoot = workspaceRootPath?.trim()?.takeIf { it.isNotEmpty() }
    if (explicitRoot != null) {
        val normRoot = normalizeRootPath(explicitRoot)
        if (normRoot.isEmpty()) return null
        val rootIsWindows = normRoot.length >= 2 && normRoot[0].isLetter() && normRoot[1] == ':'
        val prefix = "$normRoot/"
        val ignoreCase = isWindowsAbs || rootIsWindows
        return if (absPath.length > prefix.length && absPath.startsWith(prefix, ignoreCase = ignoreCase)) {
            absPath.substring(prefix.length)
        } else {
            null
        }
    }

    // Fallback when mobile only has `workspaceName` (desktop never transmits raw local paths in workspace list)
    val cleanWsName = workspaceName?.trim()?.takeIf { it.isNotEmpty() } ?: return null
    val rawSegments = absPath.split('/').filter { it.isNotEmpty() }
    if (rawSegments.size < 2) return null
    // Match directory segment (exclude final filename segment) searching right-to-left
    var matchIdx = -1
    for (idx in (rawSegments.lastIndex - 1) downTo 0) {
        val seg = rawSegments[idx]
        if (seg.equals(cleanWsName, ignoreCase = isWindowsAbs)) {
            matchIdx = idx
            break
        }
    }
    if (matchIdx < 0 || matchIdx >= rawSegments.lastIndex) return null
    return rawSegments.subList(matchIdx + 1, rawSegments.size).joinToString("/")
}

private fun normalizeSafeRelativeSegments(
    rawRelative: String,
    baseDirSegments: List<String>,
    allowParentPop: Boolean,
): String? {
    if (rawRelative.isEmpty() || rawRelative.contains(':')) return null
    val stack = ArrayList<String>(baseDirSegments.size + 8)
    stack.addAll(baseDirSegments)

    val parts = rawRelative.split('/')
    for (seg in parts) {
        when (seg) {
            "" -> return null
            "." -> continue
            ".." -> {
                if (!allowParentPop || stack.isEmpty()) return null
                stack.removeAt(stack.lastIndex)
            }
            else -> stack.add(seg)
        }
    }
    if (stack.isEmpty()) return null
    return RemoteFileTransfer.validateRelativePath(stack.joinToString("/"))
}

/**
 * Best-effort inference of the desktop host's workspace root path from command/approval `cwd`
 * entries already present in the thread transcript. Trims subdirectory `cwd` values back up to
 * [workspaceName] when known so sibling workspace directories resolve cleanly.
 */
internal fun inferWorkspaceRootPathFromTranscript(
    items: List<SequencedTranscriptItem>,
    workspaceName: String?,
): String? {
    val cleanWsName = workspaceName?.trim()?.takeIf { it.isNotEmpty() }
    val candidates = mutableListOf<String>()
    for (entry in items) {
        val cwd = when (val item = entry.item) {
            is TranscriptItem.ToolCall -> (item.record.payload as? ToolPayload.Command)?.cwd
            is TranscriptItem.Interaction -> (item.card.payload as? InteractionPayload.Approval)?.detail?.cwd
            else -> null
        }?.trim()?.takeIf { it.isNotEmpty() } ?: continue

        val norm = normalizeRootPath(cwd)
        val isWin = norm.length >= 2 && norm[0].isLetter() && norm[1] == ':'
        val isPosix = norm.startsWith("/")
        if (!isWin && !isPosix) continue

        if (cleanWsName != null) {
            val parts = norm.split('/')
            val matchIdx = parts.indexOfLast { it.equals(cleanWsName, ignoreCase = isWin) }
            if (matchIdx >= 0) {
                val rootCandidate = parts.subList(0, matchIdx + 1).joinToString("/")
                if (rootCandidate.isNotEmpty()) {
                    return rootCandidate
                }
            }
        } else {
            candidates.add(norm)
        }
    }
    return candidates.minByOrNull { it.length }
}

/**
 * Injects the offline self-contained CSP `<meta>` tag directly into [rawHtml] while preserving
 * `<!DOCTYPE html>`, `<html ...>`, `<body ...>`, `<meta name="viewport">`, inline CSS, and inline JS.
 * External network requests remain blocked at BOTH the CSP layer AND Android WebView engine layer.
 */
internal fun buildSandboxedHtmlDocument(rawHtml: String): String {
    val clean = rawHtml.removePrefix("\uFEFF")
    // Mask HTML comments with equal-length spaces so tag matching never matches commented-out tags
    val masked = HTML_COMMENT_REGEX.replace(clean) { m -> " ".repeat(m.value.length) }

    val headMatch = HEAD_OPEN_TAG_REGEX.find(masked)
    if (headMatch != null) {
        val insertPos = headMatch.range.last + 1
        return buildString(clean.length + SANDBOXED_HTML_CSP_META.length + 16) {
            append(clean, 0, insertPos)
            append(SANDBOXED_HTML_CSP_META)
            append(clean, insertPos, clean.length)
        }
    }

    val htmlMatch = HTML_OPEN_TAG_REGEX.find(masked)
    if (htmlMatch != null) {
        val insertPos = htmlMatch.range.last + 1
        val injectedHead = "<head><meta charset=\"UTF-8\">$SANDBOXED_HTML_CSP_META</head>"
        return buildString(clean.length + injectedHead.length + 16) {
            append(clean, 0, insertPos)
            append(injectedHead)
            append(clean, insertPos, clean.length)
        }
    }

    return "<!DOCTYPE html><html><head><meta charset=\"UTF-8\">" +
        "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0\">" +
        "$SANDBOXED_HTML_CSP_META</head><body>$clean</body></html>"
}

/**
 * Wraps raw SVG XML into a strictly script-disabled, network-blocked responsive viewer page.
 */
internal fun buildSandboxedSvgDocument(rawSvg: String, checkerboard: Boolean = false): String {
    val clean = rawSvg.removePrefix("\uFEFF")
    val bgCss = if (checkerboard) {
        "background-color:#ccc;background-image:linear-gradient(45deg,#999 25%,transparent 25%),linear-gradient(-45deg,#999 25%,transparent 25%),linear-gradient(45deg,transparent 75%,#999 75%),linear-gradient(-45deg,transparent 75%,#999 75%);background-size:24px 24px;background-position:0 0,0 12px,12px -12px,-12px 0;"
    } else {
        "background:transparent;"
    }
    return """<!DOCTYPE html><html><head><meta charset="UTF-8"><meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=5.0, user-scalable=yes">$SANDBOXED_SVG_CSP_META<style>html,body{margin:0;padding:12px;width:100%;min-height:100%;box-sizing:border-box;display:flex;align-items:center;justify-content:center;$bgCss}svg{max-width:100%;max-height:92vh;width:auto;height:auto;display:block;}</style></head><body>$clean</body></html>"""
}
