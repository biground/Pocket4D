@file:OptIn(
    androidx.compose.material3.ExperimentalMaterial3Api::class,
    androidx.compose.foundation.ExperimentalFoundationApi::class,
)

package com.pocket4d.mobile.ui

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.animation.expandVertically
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.shrinkVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.CenterAlignedTopAppBar
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.data.InteractionCard
import com.pocket4d.mobile.data.RemoteFileTransfer
import com.pocket4d.mobile.data.RemoteImageAttachment
import com.pocket4d.mobile.data.RemoteThreadReference
import com.pocket4d.mobile.data.ToolCallRecord
import com.pocket4d.mobile.data.ToolPayload
import com.pocket4d.mobile.data.formatUploadByteSize
import com.pocket4d.mobile.ui.theme.P4dSpace
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors
import kotlinx.coroutines.delay
import java.util.Locale
import kotlin.math.sin

private val REFERENCED_FILE_REGEX = Regex(
    """(?:`|\(|@)([A-Za-z0-9_.\-/]+?\.(?:png|jpe?g|webp|gif|bmp|svg|pdf|html?|md|markdown|json|kt|kts|java|rs|ts|tsx|js|jsx|py|go|toml|yaml|yml|xml|css|sh|sql|txt|csv|log))(?:#L\d+(?:-L?\d+)?)?(?:`|\)|\s|$)""",
    RegexOption.IGNORE_CASE,
)

private val MARKDOWN_LINK_DEST_REGEX = Regex("""!?\[[^\]]*]\(([^)]+)\)""")

private val CITE_REF_REGEX = Regex(
    """([A-Za-z0-9_.\-/]+?\.(?:kt|kts|java|rs|ts|tsx|js|jsx|py|go|md|json|xml)#L\d+(?:-L?\d+)?)""",
    RegexOption.IGNORE_CASE,
)

private val IMAGE_EXTS = setOf("png", "jpg", "jpeg", "webp", "gif", "bmp", "svg")

private fun extractReferencedRelativePaths(
    content: String,
    workspaceRootPath: String? = null,
    workspaceName: String? = null,
): List<String> {
    if (content.isBlank()) return emptyList()
    val out = linkedSetOf<String>()
    MARKDOWN_LINK_DEST_REGEX.findAll(content).forEach { match ->
        val rawUrl = match.groupValues[1].trim()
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
        }
        if (resolved != null) {
            out.add(resolved)
            if (out.size >= 6) return out.toList()
        }
    }
    REFERENCED_FILE_REGEX.findAll(content).forEach { match ->
        val raw = match.groupValues[1].trim()
        if (raw.isEmpty() || raw.length > 260) return@forEach
        if (raw.startsWith("http", ignoreCase = true) || raw.startsWith("www.", ignoreCase = true)) return@forEach
        val valid = RemoteFileTransfer.validateRelativePath(raw) ?: return@forEach
        out.add(valid)
        if (out.size >= 6) return out.toList()
    }
    return out.toList()
}

private fun extractCitations(content: String): List<String> {
    if (content.isBlank()) return emptyList()
    return CITE_REF_REGEX.findAll(content).map { it.groupValues[1] }.distinct().take(3).toList()
}

/**
 * 1:1 with `.msg-user` + `.bubble` in `wo188-mobile-redesign-opus.html`:
 * Right-aligned warm-surface bubble (`maxWidth 84%`, `p4d.bubble`, corners `20/20/6/20`),
 * inline jade/teal `/skill` capsules, image thumbnails grid (tapping opens lightbox/viewer),
 * code citation badge (`P4dIcons.Link`), and search-hit highlighting.
 */
@Composable
internal fun UserMessageBubble(
    content: String,
    references: List<RemoteThreadReference> = emptyList(),
    images: List<RemoteImageAttachment> = emptyList(),
    searchHighlight: EntrySearchHighlight? = null,
    hostId: String = "",
    sharedWorkspaceId: String? = null,
    threadId: String = "",
    canReadThread: Boolean = false,
    canLoadWorkspaceImages: Boolean = false,
    workspaceRootPath: String? = null,
    workspaceName: String? = null,
    onOpenAttachmentImage: ((attachment: RemoteImageAttachment, siblings: List<RemoteImageAttachment>) -> Unit)? = null,
    onOpenFile: ((path: String, siblings: List<String>) -> Unit)? = null,
    onOpenRemoteFile: ((rawUrl: String, siblings: List<String>) -> Unit)? = null,
    isPinned: Boolean = false,
    canPin: Boolean = false,
    isPinHighlighted: Boolean = false,
    onTogglePin: (() -> Unit)? = null,
) {
    val p4d = p4dColors()
    val clipboard = LocalClipboardManager.current
    var menuOpen by remember { mutableStateOf(false) }
    var selecting by remember { mutableStateOf(false) }

    val referencedPaths = remember(content, workspaceRootPath, workspaceName) {
        extractReferencedRelativePaths(content, workspaceRootPath, workspaceName)
    }
    val imagePaths = remember(referencedPaths) {
        referencedPaths.filter {
            it.substringAfterLast('.', "").lowercase(Locale.ROOT) in IMAGE_EXTS
        }
    }
    val citations = remember(content) { extractCitations(content) }
    val shape = RoundedCornerShape(
        topStart = 20.dp,
        topEnd = 20.dp,
        bottomEnd = 6.dp,
        bottomStart = 20.dp,
    )

    BoxWithConstraints(
        modifier = Modifier
            .fillMaxWidth()
            .padding(start = 16.dp, end = 12.dp),
    ) {
        val bubbleMaxWidth = maxWidth * 0.84f
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.End,
            verticalAlignment = Alignment.Bottom,
        ) {
            if (canPin && onTogglePin != null) {
                Box(
                    modifier = Modifier
                        .padding(end = 4.dp, bottom = 2.dp)
                        .size(28.dp)
                        .clip(CircleShape)
                        .background(if (isPinned) p4d.accentTint else Color.Transparent)
                        .clickable(role = Role.Button, onClick = onTogglePin),
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = P4dIcons.Pin,
                        contentDescription = if (isPinned) "取消置顶" else "置顶消息",
                        modifier = Modifier.size(14.dp),
                        tint = if (isPinned) p4d.accent else p4d.t3.copy(alpha = 0.7f),
                    )
                }
            }
            Box {
                Column(
                    modifier = Modifier
                        .widthIn(max = bubbleMaxWidth)
                        .clip(shape)
                        .background(if (isPinHighlighted) p4d.accentTint else p4d.bubble)
                        .then(
                            if (isPinHighlighted) Modifier.border(1.dp, p4d.accent, shape)
                            else Modifier
                        )
                        .combinedClickable(
                            onClick = {},
                            onLongClick = { menuOpen = true },
                        )
                        .padding(start = 14.dp, end = 14.dp, top = 10.dp, bottom = 11.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    if (references.isNotEmpty()) {
                        Row(
                            modifier = Modifier
                                .horizontalScroll(rememberScrollState()),
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            references.forEach { ref ->
                                val title = ref.title.trim().ifBlank { ref.threadId.ifBlank { "引用会话" } }
                                val remoteHost = ref.hostId?.trim()?.takeIf {
                                    it.isNotEmpty() && !it.equals("local", ignoreCase = true)
                                }
                                Row(
                                    modifier = Modifier
                                        .clip(RoundedCornerShape(8.dp))
                                        .background(p4d.fill)
                                        .border(0.5.dp, p4d.sep, RoundedCornerShape(8.dp))
                                        .padding(horizontal = 8.dp, vertical = 4.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.spacedBy(5.dp),
                                ) {
                                    HarnessAvatar(
                                        harness = ref.harness,
                                        size = 15.dp,
                                        ringColor = p4d.bubble,
                                    )
                                    Text(
                                        text = title,
                                        fontSize = 12.sp,
                                        fontWeight = FontWeight.Medium,
                                        color = p4d.t1,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                        modifier = Modifier.widthIn(max = 180.dp),
                                    )
                                    if (ref.pinnedItemSeq != null) {
                                        Text(
                                            text = "#${ref.pinnedItemSeq}",
                                            fontSize = 11.sp,
                                            fontFamily = FontFamily.Monospace,
                                            color = p4d.accent,
                                            maxLines = 1,
                                        )
                                    }
                                    if (remoteHost != null) {
                                        Text(
                                            text = "@${remoteHost.take(10)}",
                                            fontSize = 11.sp,
                                            color = p4d.t3,
                                            maxLines = 1,
                                        )
                                    }
                                }
                            }
                        }
                    }

                    if (content.isNotBlank()) {
                        Text(
                            text = buildInlineMarkdownString(
                                text = content,
                                p4d = p4d,
                                highlightSkills = true,
                                searchHighlight = searchHighlight,
                                onOpenRemoteFile = onOpenRemoteFile?.let { cb ->
                                    { url -> cb(url, referencedPaths) }
                                },
                            ),
                            fontSize = P4dTypeScale.primary,
                            lineHeight = 24.sp,
                            color = p4d.t1,
                        )
                    }

                    if (images.isNotEmpty()) {
                        val canLoadAttThumbs = canReadThread &&
                            hostId.isNotBlank() &&
                            !sharedWorkspaceId.isNullOrBlank() &&
                            threadId.isNotBlank()
                        val (thumbMaxW, thumbMaxH) = if (images.size == 1) {
                            192f to 176f
                        } else {
                            132f to 116f
                        }
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .horizontalScroll(rememberScrollState()),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            images.forEach { img ->
                                val origVirtual = buildThreadAttachmentVirtualPath(threadId, img.relPath)
                                val thumbVirtual = buildThreadAttachmentThumbVirtualPath(threadId, img.sha256)
                                    ?: origVirtual
                                if (canLoadAttThumbs && thumbVirtual != null) {
                                    RemoteChatImageThumbnail(
                                        hostId = hostId,
                                        sharedWorkspaceId = sharedWorkspaceId!!,
                                        primaryPath = thumbVirtual,
                                        fallbackPath = origVirtual,
                                        displayName = img.displayName,
                                        knownWidth = img.width,
                                        knownHeight = img.height,
                                        maxWidthDp = thumbMaxW,
                                        maxHeightDp = thumbMaxH,
                                        enabled = true,
                                        onClick = { onOpenAttachmentImage?.invoke(img, images) },
                                    )
                                } else {
                                    Row(
                                        modifier = Modifier
                                            .clip(RoundedCornerShape(10.dp))
                                            .background(p4d.fill)
                                            .clickable(enabled = onOpenAttachmentImage != null) {
                                                onOpenAttachmentImage?.invoke(img, images)
                                            }
                                            .padding(horizontal = 10.dp, vertical = 6.dp),
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                                    ) {
                                        Icon(
                                            imageVector = P4dIcons.Image,
                                            contentDescription = null,
                                            modifier = Modifier.size(16.dp),
                                            tint = p4d.accent,
                                        )
                                        Text(
                                            text = img.displayName,
                                            fontSize = 13.sp,
                                            fontWeight = FontWeight.Medium,
                                            color = p4d.t1,
                                            maxLines = 1,
                                            overflow = TextOverflow.Ellipsis,
                                        )
                                        if (img.byteLen > 0L) {
                                            Text(
                                                text = formatUploadByteSize(img.byteLen),
                                                fontSize = 11.sp,
                                                color = p4d.t3,
                                                maxLines = 1,
                                            )
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if (imagePaths.isNotEmpty() && onOpenFile != null) {
                        val canLoadWsThumbs = canLoadWorkspaceImages &&
                            hostId.isNotBlank() &&
                            !sharedWorkspaceId.isNullOrBlank()
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .horizontalScroll(rememberScrollState()),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            imagePaths.take(4).forEach { imgPath ->
                                if (canLoadWsThumbs && isRasterImagePath(imgPath)) {
                                    RemoteChatImageThumbnail(
                                        hostId = hostId,
                                        sharedWorkspaceId = sharedWorkspaceId!!,
                                        primaryPath = imgPath,
                                        displayName = imgPath.substringAfterLast('/'),
                                        maxWidthDp = if (imagePaths.size == 1) 188f else 132f,
                                        maxHeightDp = if (imagePaths.size == 1) 160f else 112f,
                                        enabled = true,
                                        onClick = { onOpenFile(imgPath, imagePaths) },
                                    )
                                } else {
                                    Box(
                                        modifier = Modifier
                                            .widthIn(min = 120.dp, max = 160.dp)
                                            .aspectRatio(16f / 10f)
                                            .clip(RoundedCornerShape(12.dp))
                                            .background(p4d.codeBg)
                                            .clickable(role = Role.Button) { onOpenFile(imgPath, imagePaths) },
                                        contentAlignment = Alignment.Center,
                                    ) {
                                        Column(
                                            horizontalAlignment = Alignment.CenterHorizontally,
                                            verticalArrangement = Arrangement.spacedBy(4.dp),
                                            modifier = Modifier.padding(8.dp),
                                        ) {
                                            Icon(P4dIcons.Image, contentDescription = null, modifier = Modifier.size(18.dp), tint = p4d.accent)
                                            Text(
                                                text = imgPath.substringAfterLast('/'),
                                                fontSize = 11.sp,
                                                fontFamily = FontFamily.Monospace,
                                                color = p4d.codeT,
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                            )
                                        }
                                    }
                                }
                            }
                        }
                    }

                    citations.forEach { cite ->
                        val relPath = cite.substringBefore('#')
                        Row(
                            modifier = Modifier
                                .clip(RoundedCornerShape(6.dp))
                                .clickable(enabled = onOpenFile != null && RemoteFileTransfer.validateRelativePath(relPath) != null) {
                                    onOpenFile?.invoke(relPath, listOf(relPath))
                                }
                                .padding(vertical = 2.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(5.dp),
                        ) {
                            Icon(P4dIcons.Link, contentDescription = null, modifier = Modifier.size(15.dp), tint = p4d.accent)
                            Text(
                                text = cite.substringAfterLast('/'),
                                fontFamily = FontFamily.Monospace,
                                fontSize = 13.sp,
                                color = p4d.accent,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }
                }

                DropdownMenu(
                    expanded = menuOpen,
                    onDismissRequest = { menuOpen = false },
                    containerColor = p4d.elev,
                ) {
                    DropdownMenuItem(
                        text = { Text("复制", color = p4d.t1) },
                        leadingIcon = { Icon(P4dIcons.Copy, null, Modifier.size(18.dp), tint = p4d.t2) },
                        onClick = {
                            menuOpen = false
                            copyBoundedToClipboard(clipboard, content)
                        },
                    )
                    DropdownMenuItem(
                        text = { Text("选择文本", color = p4d.t1) },
                        leadingIcon = { Icon(P4dIcons.File, null, Modifier.size(18.dp), tint = p4d.t2) },
                        onClick = {
                            menuOpen = false
                            selecting = true
                        },
                    )
                    if (canPin && onTogglePin != null) {
                        DropdownMenuItem(
                            text = { Text(if (isPinned) "取消置顶" else "置顶消息", color = if (isPinned) p4d.accent else p4d.t1) },
                            leadingIcon = {
                                Icon(
                                    imageVector = if (isPinned) P4dIcons.Unpin else P4dIcons.Pin,
                                    contentDescription = null,
                                    modifier = Modifier.size(18.dp),
                                    tint = if (isPinned) p4d.accent else p4d.t2,
                                )
                            },
                            onClick = {
                                menuOpen = false
                                onTogglePin()
                            },
                        )
                    }
                }
            }
        }
    }

    if (selecting) {
        MessageSelectionSheet(text = content) { selecting = false }
    }
}

/**
 * 1:1 with `.msg-ai` in `wo188-mobile-redesign-opus.html`:
 * Bubble-free full-width editorial reader (`padding(horizontal = 20.dp)`),
 * clean 24dp Harness avatar + model name + timestamp header, full Markdown body.
 */
@Composable
internal fun AssistantMessageRow(
    content: String,
    isStreaming: Boolean,
    harness: String? = null,
    modelLabel: String? = null,
    timestamp: String = "",
    searchHighlight: EntrySearchHighlight? = null,
    workspaceRootPath: String? = null,
    workspaceName: String? = null,
    imageContext: MarkdownImageLoadContext? = null,
    canOpenFiles: Boolean = true,
    onOpenFile: ((path: String, siblings: List<String>) -> Unit)? = null,
    onOpenRemoteFile: ((rawUrl: String, siblings: List<String>) -> Unit)? = null,
    isPinned: Boolean = false,
    canPin: Boolean = false,
    isPinHighlighted: Boolean = false,
    onTogglePin: (() -> Unit)? = null,
    onCopyToast: (() -> Unit)? = null,
) {
    val p4d = p4dColors()
    val clipboard = LocalClipboardManager.current
    var menuOpen by remember { mutableStateOf(false) }
    var selecting by remember { mutableStateOf(false) }

    val referencedFiles = remember(content, isStreaming, canOpenFiles, workspaceRootPath, workspaceName) {
        if (isStreaming || !canOpenFiles || onOpenFile == null) emptyList()
        else extractReferencedRelativePaths(content, workspaceRootPath, workspaceName)
    }
    val inlineMarkdownRasterPaths = remember(content, isStreaming, imageContext) {
        if (isStreaming || imageContext == null || !imageContext.canLoadWorkspaceImages) {
            emptySet()
        } else {
            extractInlineMarkdownImages(
                markdown = content,
                workspaceRootPath = imageContext.workspaceRootPath,
                workspaceName = imageContext.workspaceName,
            ).filter { it.isRaster }.map { it.resolvedRelativePath }.toSet()
        }
    }
    val extraReferencedFiles = remember(referencedFiles, inlineMarkdownRasterPaths) {
        referencedFiles.filterNot { it in inlineMarkdownRasterPaths }
    }

    val highlightShape = RoundedCornerShape(14.dp)
    Box(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = if (isPinHighlighted) 12.dp else 20.dp)
            .then(
                if (isPinHighlighted) {
                    Modifier
                        .clip(highlightShape)
                        .background(p4d.accentTint.copy(alpha = 0.55f))
                        .border(1.dp, p4d.accent, highlightShape)
                        .padding(horizontal = 8.dp, vertical = 10.dp)
                } else {
                    Modifier
                }
            ),
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .combinedClickable(
                    enabled = !isStreaming && content.isNotBlank(),
                    onClick = {},
                    onLongClick = { menuOpen = true },
                ),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            // Subtle assistant meta header (`24dp` circular Harness avatar + model/harness name + time)
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                HarnessAvatar(
                    harness = harness,
                    size = 24.dp,
                    ringColor = p4d.bg,
                )
                Text(
                    text = modelLabel?.takeIf { it.isNotBlank() } ?: harnessDisplayName(harness),
                    fontSize = P4dTypeScale.secondary,
                    fontWeight = FontWeight.SemiBold,
                    color = p4d.t1,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                if (timestamp.isNotBlank()) {
                    Text(
                        text = timestamp,
                        fontSize = P4dTypeScale.secondary,
                        color = p4d.t3,
                        style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                    )
                }
            }

            if (content.isNotBlank()) {
                MarkdownContent(
                    text = content,
                    selectable = false,
                    searchHighlight = searchHighlight,
                    imageContext = if (!isStreaming) imageContext else null,
                    onOpenImagePath = { path -> onOpenFile?.invoke(path, referencedFiles) },
                    onOpenRemoteFile = if (canOpenFiles) {
                        onOpenRemoteFile?.let { cb ->
                            { rawUrl -> cb(rawUrl, referencedFiles) }
                        }
                    } else null,
                )
            }
            if (isStreaming && content.isBlank()) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    P4dTypingDots(color = p4d.blue)
                    Text("正在生成回复", fontSize = P4dTypeScale.secondary, color = p4d.t3)
                }
            }

            if (extraReferencedFiles.isNotEmpty() && onOpenFile != null) {
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    extraReferencedFiles.forEach { relPath ->
                        InlineFileLinkRow(
                            relativePath = relPath,
                            onClick = { onOpenFile(relPath, referencedFiles) },
                        )
                    }
                }
            }

            if (!isStreaming && content.isNotBlank()) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Row(
                        modifier = Modifier
                            .height(28.dp)
                            .clip(RoundedCornerShape(8.dp))
                            .clickable(role = Role.Button) {
                                copyBoundedToClipboard(clipboard, content)
                                onCopyToast?.invoke()
                            }
                            .padding(horizontal = 8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        Icon(
                            imageVector = P4dIcons.Copy,
                            contentDescription = "复制",
                            modifier = Modifier.size(14.dp),
                            tint = p4d.t3,
                        )
                        Text(
                            text = "复制",
                            fontSize = 12.sp,
                            color = p4d.t3,
                        )
                    }

                    if (canPin && onTogglePin != null) {
                        Row(
                            modifier = Modifier
                                .height(28.dp)
                                .clip(RoundedCornerShape(8.dp))
                                .background(if (isPinned) p4d.accentTint else Color.Transparent)
                                .clickable(role = Role.Button, onClick = onTogglePin)
                                .padding(horizontal = 8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(4.dp),
                        ) {
                            Icon(
                                imageVector = P4dIcons.Pin,
                                contentDescription = if (isPinned) "取消置顶" else "置顶消息",
                                modifier = Modifier.size(14.dp),
                                tint = if (isPinned) p4d.accent else p4d.t3,
                            )
                            Text(
                                text = if (isPinned) "已置顶" else "置顶",
                                fontSize = 12.sp,
                                fontWeight = if (isPinned) FontWeight.SemiBold else FontWeight.Normal,
                                color = if (isPinned) p4d.accent else p4d.t3,
                            )
                        }
                    }
                }
            }
        }

        DropdownMenu(
            expanded = menuOpen,
            onDismissRequest = { menuOpen = false },
            containerColor = p4d.elev,
        ) {
            DropdownMenuItem(
                text = { Text("复制", color = p4d.t1) },
                leadingIcon = { Icon(P4dIcons.Copy, null, Modifier.size(18.dp), tint = p4d.t2) },
                onClick = {
                    menuOpen = false
                    copyBoundedToClipboard(clipboard, content)
                    onCopyToast?.invoke()
                },
            )
            DropdownMenuItem(
                text = { Text("选择文本", color = p4d.t1) },
                leadingIcon = { Icon(P4dIcons.File, null, Modifier.size(18.dp), tint = p4d.t2) },
                onClick = {
                    menuOpen = false
                    selecting = true
                },
            )
            if (canPin && onTogglePin != null) {
                DropdownMenuItem(
                    text = { Text(if (isPinned) "取消置顶" else "置顶消息", color = if (isPinned) p4d.accent else p4d.t1) },
                    leadingIcon = {
                        Icon(
                            imageVector = if (isPinned) P4dIcons.Unpin else P4dIcons.Pin,
                            contentDescription = null,
                            modifier = Modifier.size(18.dp),
                            tint = if (isPinned) p4d.accent else p4d.t2,
                        )
                    },
                    onClick = {
                        menuOpen = false
                        onTogglePin()
                    },
                )
            }
        }
    }

    if (selecting) {
        MessageSelectionSheet(text = content) { selecting = false }
    }
}

@Composable
private fun InlineFileLinkRow(
    relativePath: String,
    onClick: () -> Unit,
) {
    val p4d = p4dColors()
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = 44.dp)
            .clip(RoundedCornerShape(10.dp))
            .background(p4d.fill)
            .clickable(role = Role.Button, onClick = onClick)
            .padding(horizontal = 12.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Icon(P4dIcons.File, contentDescription = null, modifier = Modifier.size(18.dp), tint = p4d.t3)
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
            Text(
                text = relativePath.substringAfterLast('/'),
                fontSize = P4dTypeScale.secondary,
                fontFamily = FontFamily.Monospace,
                fontWeight = FontWeight.Medium,
                color = p4d.t1,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            val parent = relativePath.substringBeforeLast('/', "")
            if (parent.isNotBlank()) {
                Text(
                    text = parent,
                    fontSize = P4dTypeScale.badge,
                    color = p4d.t3,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        Icon(P4dIcons.ChevronRight, contentDescription = null, modifier = Modifier.size(16.dp), tint = p4d.t3)
    }
}

@Composable
internal fun MessageSelectionSheet(text: String, dismiss: () -> Unit) {
    val p4d = p4dColors()
    P4dSheet(dismiss = dismiss, containerColor = p4d.elev) {
        CenterAlignedTopAppBar(
            title = { Text("选择文本", maxLines = 1, fontSize = P4dTypeScale.nav, fontWeight = FontWeight.SemiBold, color = p4d.t1) },
            expandedHeight = 48.dp,
            windowInsets = WindowInsets(0),
            colors = TopAppBarDefaults.centerAlignedTopAppBarColors(containerColor = Color.Transparent),
            actions = {
                TextButton(onClick = dismiss) {
                    Text("完成", color = p4d.accent, fontWeight = FontWeight.SemiBold)
                }
            },
        )
        P4dHairline(color = p4d.sep)
        SelectionContainer(Modifier.weight(1f, fill = false)) {
            Text(
                text = text,
                modifier = Modifier
                    .fillMaxWidth()
                    .verticalScroll(rememberScrollState())
                    .padding(horizontal = 20.dp, vertical = 14.dp),
                fontSize = P4dTypeScale.primary,
                lineHeight = 26.sp,
                color = p4d.t1,
            )
        }
    }
}

internal fun formatProcessGroupHeaderTitle(
    records: List<ToolCallRecord>,
    threadIsRunning: Boolean,
): String {
    val latest = records.lastOrNull()
    if (!threadIsRunning || latest == null) {
        return "已完成 ${records.size} 个步骤"
    }
    if (latest.isRunningStatus) {
        return if (latest.isThinking) "正在思考" else "正在${toolActionLabel(latest)}"
    }
    return if (latest.isThinking) {
        "思考完成 · 生成中"
    } else {
        "已完成 ${records.size} 个步骤 · 生成中"
    }
}

/**
 * 1:1 with `.proc` + `.steps` in `wo188-mobile-redesign-opus.html`:
 * Collapses tool calls & reasoning by default into a single 40dp compact pill bar (`p4d.fill`, `12dp` radius).
 * Smoothly expands into timeline steps (7dp colored dots + 1dp vertical connector) and inline red/green Diff cards!
 */
@Composable
internal fun ProcessGroupView(
    groupKey: String,
    records: List<ToolCallRecord>,
    isRunning: Boolean,
    onOpenTool: (ToolCallRecord) -> Unit,
) {
    val p4d = p4dColors()
    var expanded by remember(groupKey) { mutableStateOf(false) }
    val chevronAngle by animateFloatAsState(if (expanded) 180f else 0f, tween(300), label = "proc-chev")
    val totalDurationMs = remember(records) { records.mapNotNull { it.durationMs }.sum() }

    val headerTitle = remember(records, isRunning) {
        formatProcessGroupHeaderTitle(records, isRunning)
    }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .height(40.dp)
                .clip(RoundedCornerShape(12.dp))
                .background(p4d.fill)
                .clickable(role = Role.Button) { expanded = !expanded }
                .padding(start = 12.dp, end = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            if (isRunning) {
                WorkingMark(16.dp, p4d.blue)
            } else {
                Icon(
                    imageVector = P4dIcons.CheckCircle,
                    contentDescription = null,
                    modifier = Modifier.size(18.dp),
                    tint = p4d.green,
                )
            }
            Text(
                text = headerTitle,
                modifier = Modifier.weight(1f),
                fontSize = P4dTypeScale.secondary,
                fontWeight = FontWeight.Medium,
                color = p4d.t2,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            if (totalDurationMs > 0L) {
                Text(
                    text = formatDurationShort(totalDurationMs),
                    fontSize = P4dTypeScale.secondary,
                    color = p4d.t3,
                    style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                )
            }
            Icon(
                imageVector = P4dIcons.ChevronDown,
                contentDescription = if (expanded) "收起步骤" else "展开步骤",
                modifier = Modifier
                    .size(16.dp)
                    .rotate(chevronAngle),
                tint = p4d.t3,
            )
        }

        AnimatedVisibility(
            visible = expanded,
            enter = expandVertically(tween(340)) + fadeIn(tween(200)),
            exit = shrinkVertically(tween(260)) + fadeOut(tween(150)),
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(start = 6.dp, end = 4.dp, top = 14.dp, bottom = 2.dp),
                verticalArrangement = Arrangement.spacedBy(14.dp),
            ) {
                records.forEachIndexed { idx, record ->
                    ProcessStepRow(
                        record = record,
                        isLast = idx == records.lastIndex,
                        onOpenTool = { onOpenTool(record) },
                    )
                }
            }
        }
    }
}

@Composable
private fun ProcessStepRow(
    record: ToolCallRecord,
    isLast: Boolean,
    onOpenTool: () -> Unit,
) {
    val p4d = p4dColors()
    val isError = record.status.equals("Failed", ignoreCase = true) || record.status.equals("Error", ignoreCase = true)
    val dotColor = when {
        isError -> p4d.red
        record.isThinking -> p4d.accent
        else -> p4d.green
    }
    val sub = record.summary.lineSequence().firstOrNull { it.isNotBlank() }?.trim() ?: when (val p = record.payload) {
        is ToolPayload.Command -> p.command
        is ToolPayload.ReadResult -> p.path
        is ToolPayload.Diff -> p.files.firstOrNull()?.path
        is ToolPayload.Text -> p.detail.lineSequence().firstOrNull()
    }.orEmpty()

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .drawBehind {
                val dotR = 3.5.dp.toPx()
                val cx = 6.5.dp.toPx()
                val cy = 10.dp.toPx()
                drawCircle(color = dotColor, radius = dotR, center = Offset(cx, cy))
                if (!isLast) {
                    drawLine(
                        color = p4d.sepStrong,
                        start = Offset(cx, cy + dotR + 6.dp.toPx()),
                        end = Offset(cx, size.height + 10.dp.toPx()),
                        strokeWidth = 1.dp.toPx(),
                    )
                }
            }
            .padding(start = 22.dp),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .clickable(role = Role.Button, onClick = onOpenTool),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Text(
                text = toolStepTitle(record),
                modifier = Modifier.weight(1f),
                fontSize = P4dTypeScale.secondary,
                fontWeight = FontWeight.Medium,
                color = if (isError) p4d.red else p4d.t1,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            record.durationMs?.takeIf { it > 0L }?.let { ms ->
                Text(
                    text = formatDurationShort(ms),
                    fontSize = P4dTypeScale.secondary,
                    color = p4d.t3,
                    style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                )
            }
        }
        val diffPayload = record.payload as? ToolPayload.Diff
        if (diffPayload != null && diffPayload.files.isNotEmpty()) {
            diffPayload.files.take(3).forEach { file ->
                CompactMobileDiffCard(file = file, onInspectFull = onOpenTool)
            }
        } else if (sub.isNotBlank()) {
            Text(
                text = sub,
                modifier = Modifier
                    .padding(top = 2.dp)
                    .clickable(role = Role.Button, onClick = onOpenTool),
                fontFamily = FontFamily.Monospace,
                fontSize = 12.5.sp,
                color = p4d.t3,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

/** Ultra-compact single-line resolved record shown in transcript once an approval/question is completed. */
@Composable
internal fun ResolvedInteractionPill(card: InteractionCard) {
    val p4d = p4dColors()
    val rejected = card.resolutionLabel?.contains("拒绝") == true || card.resolutionLabel?.contains("取消") == true
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp)
            .clip(RoundedCornerShape(12.dp))
            .background(p4d.fill)
            .padding(horizontal = 14.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Box(
            modifier = Modifier
                .size(24.dp)
                .clip(CircleShape)
                .background(if (rejected) p4d.redTint else p4d.green.copy(alpha = 0.16f)),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = if (rejected) P4dIcons.X else P4dIcons.Check,
                contentDescription = null,
                modifier = Modifier.size(14.dp),
                tint = if (rejected) p4d.red else p4d.green,
            )
        }
        Text(
            text = card.resolutionLabel ?: card.title,
            modifier = Modifier.weight(1f),
            fontSize = P4dTypeScale.secondary,
            fontWeight = FontWeight.Medium,
            color = p4d.t2,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
internal fun RunningStatusRow(actionSummary: String, startedAtMs: Long?) {
    val p4d = p4dColors()
    var now by remember { mutableLongStateOf(System.currentTimeMillis()) }
    LaunchedEffect(Unit) {
        while (true) {
            delay(1_000L)
            now = System.currentTimeMillis()
        }
    }
    val label = remember(actionSummary, startedAtMs, now) {
        val base = actionSummary.ifBlank { "执行中" }
        if (startedAtMs == null) base
        else "$base · ${formatDurationZh(maxOf(1_000L, now - startedAtMs))}"
    }
    var pulseAlpha by remember { mutableFloatStateOf(1f) }
    val moving = motionOn()
    LaunchedEffect(moving) {
        if (!moving) {
            pulseAlpha = 1f
            return@LaunchedEffect
        }
        while (true) {
            pulseAlpha = (0.58 + 0.42 * (0.5 + 0.5 * sin(System.nanoTime() / 1e9 * 2.6))).toFloat()
            delay(50L)
        }
    }

    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 20.dp, vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        P4dTypingDots(color = p4d.blue)
        Text(
            text = label,
            modifier = Modifier.graphicsLayer { alpha = pulseAlpha },
            fontSize = P4dTypeScale.secondary,
            color = p4d.blue,
            style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
        )
    }
}

@Composable
internal fun TurnChangesSummaryCard(
    fileCount: Int,
    additions: Int,
    deletions: Int,
    singleFileName: String? = null,
    onOpen: () -> Unit,
) {
    val p4d = p4dColors()
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp)
            .heightIn(min = 48.dp)
            .clip(RoundedCornerShape(12.dp))
            .background(p4d.fill)
            .clickable(role = Role.Button, onClick = onOpen)
            .padding(horizontal = 14.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Icon(P4dIcons.File, contentDescription = null, modifier = Modifier.size(18.dp), tint = p4d.t3)
        Text(
            text = singleFileName ?: "已变更 $fileCount 个文件",
            modifier = Modifier.weight(1f),
            fontSize = P4dTypeScale.secondary,
            fontWeight = FontWeight.Medium,
            color = p4d.t1,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
        FileChangeCounts(additions, deletions)
        Icon(P4dIcons.ChevronRight, contentDescription = null, modifier = Modifier.size(16.dp), tint = p4d.t3)
    }
}

@Composable
internal fun SystemNoticeRow(content: String) {
    Text(
        text = content,
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 20.dp, vertical = 4.dp),
        fontSize = 13.sp,
        fontWeight = FontWeight.Medium,
        color = p4dColors().t3,
        textAlign = TextAlign.Center,
    )
}

/**
 * Mobile 2.0 Opus event card replacing raw `[workbench thread watch]`, `[workbench child stall check]`,
 * and `[workbench timer wake]` protocol user bubbles (`WO-198`).
 */
@Composable
internal fun WorkbenchSystemNoticeCard(
    notice: WorkbenchSystemNotice,
    onOpenChild: (hostId: String?, threadId: String, title: String) -> Unit,
) {
    when (notice) {
        is WatchWakeNotice -> WatchWakeNoticeCard(notice = notice, onOpenChild = onOpenChild)
        is ChildStallCheckNotice -> ChildStallCheckCard(notice = notice, onOpenChild = onOpenChild)
        is TimerWakeNotice -> TimerWakeNoticeCard(notice = notice)
    }
}

@Composable
internal fun WatchWakeNoticeCard(
    notice: WatchWakeNotice,
    onOpenChild: (hostId: String?, threadId: String, title: String) -> Unit,
) {
    val p4d = p4dColors()
    val shape = RoundedCornerShape(12.dp)
    val headerDotColor = when {
        notice.hasError -> p4d.red
        notice.hasWarning -> p4d.accent
        notice.entries.all { it.outcome == WatchNoticeOutcome.CANCELLED } -> p4d.t3
        else -> p4d.green
    }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp)
            .clip(shape)
            .background(p4d.subBg)
            .border(P4dSpace.hairline, p4d.sep, shape),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .height(36.dp)
                .padding(horizontal = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Box(
                modifier = Modifier
                    .size(7.dp)
                    .clip(CircleShape)
                    .background(headerDotColor),
            )
            Text(
                text = notice.headline,
                fontSize = 13.sp,
                fontWeight = FontWeight.SemiBold,
                color = p4d.t2,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
            )
            notice.attentionSuffix?.let { suffix ->
                val pillBg = if (notice.hasError) p4d.redTint else p4d.accentTint
                val pillFg = if (notice.hasError) p4d.red else p4d.accent
                Box(
                    modifier = Modifier
                        .clip(RoundedCornerShape(6.dp))
                        .background(pillBg)
                        .padding(horizontal = 6.dp, vertical = 2.dp),
                ) {
                    Text(
                        text = suffix,
                        fontSize = 11.5.sp,
                        fontWeight = FontWeight.SemiBold,
                        color = pillFg,
                        maxLines = 1,
                    )
                }
            }
        }

        notice.entries.forEach { entry ->
            P4dHairline(color = p4d.sep)
            val iconVector = when (entry.outcome) {
                WatchNoticeOutcome.SUCCEEDED, WatchNoticeOutcome.COMPLETED -> P4dIcons.CheckCircle
                WatchNoticeOutcome.FAILED, WatchNoticeOutcome.DISCONNECTED -> P4dIcons.XCircle
                WatchNoticeOutcome.TIMED_OUT -> P4dIcons.Clock
                WatchNoticeOutcome.NEEDS_INPUT -> P4dIcons.Info
                WatchNoticeOutcome.CANCELLED -> P4dIcons.SlashCircle
            }
            val statusColor = when (entry.outcome) {
                WatchNoticeOutcome.SUCCEEDED, WatchNoticeOutcome.COMPLETED -> p4d.green
                WatchNoticeOutcome.FAILED, WatchNoticeOutcome.DISCONNECTED -> p4d.red
                WatchNoticeOutcome.TIMED_OUT, WatchNoticeOutcome.NEEDS_INPUT -> p4d.accent
                WatchNoticeOutcome.CANCELLED -> p4d.t3
            }
            val pillBg = when (entry.outcome) {
                WatchNoticeOutcome.SUCCEEDED, WatchNoticeOutcome.COMPLETED -> p4d.green.copy(alpha = 0.14f)
                WatchNoticeOutcome.FAILED, WatchNoticeOutcome.DISCONNECTED -> p4d.redTint
                WatchNoticeOutcome.TIMED_OUT, WatchNoticeOutcome.NEEDS_INPUT -> p4d.accentTint
                WatchNoticeOutcome.CANCELLED -> p4d.fill
            }
            val navigable = !entry.threadId.isNullOrBlank()

            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(min = 44.dp)
                    .clickable(enabled = navigable, role = Role.Button) {
                        entry.threadId?.let { tid ->
                            onOpenChild(entry.remoteHostId, tid, entry.displayTitle)
                        }
                    }
                    .padding(horizontal = 12.dp, vertical = 9.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(9.dp),
            ) {
                Icon(
                    imageVector = iconVector,
                    contentDescription = entry.outcome.label,
                    modifier = Modifier.size(17.dp),
                    tint = statusColor,
                )
                Column(
                    modifier = Modifier.weight(1f),
                    verticalArrangement = Arrangement.spacedBy(2.dp),
                ) {
                    Text(
                        text = entry.displayTitle,
                        fontSize = P4dTypeScale.secondary,
                        fontWeight = FontWeight.Medium,
                        color = p4d.t1,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    if (!entry.reason.isNullOrBlank()) {
                        Text(
                            text = entry.reason,
                            fontSize = 12.sp,
                            color = p4d.t3,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                }
                Box(
                    modifier = Modifier
                        .clip(RoundedCornerShape(6.dp))
                        .background(pillBg)
                        .padding(horizontal = 7.dp, vertical = 2.dp),
                ) {
                    Text(
                        text = entry.outcome.label,
                        fontSize = 11.5.sp,
                        fontWeight = FontWeight.SemiBold,
                        color = statusColor,
                        maxLines = 1,
                    )
                }
                if (navigable) {
                    Icon(
                        imageVector = P4dIcons.ChevronRight,
                        contentDescription = "查看子会话",
                        modifier = Modifier.size(15.dp),
                        tint = p4d.t3,
                    )
                }
            }
        }
    }
}

@Composable
internal fun ChildStallCheckCard(
    notice: ChildStallCheckNotice,
    onOpenChild: (hostId: String?, threadId: String, title: String) -> Unit,
) {
    val p4d = p4dColors()
    val shape = RoundedCornerShape(12.dp)

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp)
            .clip(shape)
            .background(p4d.subBg)
            .border(P4dSpace.hairline, p4d.sep, shape),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .height(36.dp)
                .padding(horizontal = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Box(
                modifier = Modifier
                    .size(7.dp)
                    .clip(CircleShape)
                    .background(p4d.accent),
            )
            Text(
                text = notice.headline,
                fontSize = 13.sp,
                fontWeight = FontWeight.SemiBold,
                color = p4d.t2,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }

        notice.entries.forEach { entry ->
            P4dHairline(color = p4d.sep)
            val navigable = !entry.threadId.isNullOrBlank()
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(min = 44.dp)
                    .clickable(enabled = navigable, role = Role.Button) {
                        entry.threadId?.let { tid ->
                            onOpenChild(entry.remoteHostId, tid, entry.displayTitle)
                        }
                    }
                    .padding(horizontal = 12.dp, vertical = 9.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(9.dp),
            ) {
                Icon(
                    imageVector = P4dIcons.Clock,
                    contentDescription = null,
                    modifier = Modifier.size(17.dp),
                    tint = p4d.accent,
                )
                Text(
                    text = entry.displayTitle,
                    modifier = Modifier.weight(1f),
                    fontSize = P4dTypeScale.secondary,
                    fontWeight = FontWeight.Medium,
                    color = p4d.t1,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                entry.stalledSeconds?.let { secs ->
                    Box(
                        modifier = Modifier
                            .clip(RoundedCornerShape(6.dp))
                            .background(p4d.accentTint)
                            .padding(horizontal = 7.dp, vertical = 2.dp),
                    ) {
                        Text(
                            text = "静默 ${secs}s",
                            fontSize = 11.5.sp,
                            fontWeight = FontWeight.SemiBold,
                            color = p4d.accent,
                            maxLines = 1,
                            style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                        )
                    }
                }
                if (navigable) {
                    Icon(
                        imageVector = P4dIcons.ChevronRight,
                        contentDescription = "查看子会话",
                        modifier = Modifier.size(15.dp),
                        tint = p4d.t3,
                    )
                }
            }
        }
    }
}

@Composable
internal fun TimerWakeNoticeCard(
    notice: TimerWakeNotice,
) {
    val p4d = p4dColors()
    val shape = RoundedCornerShape(12.dp)

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = 16.dp)
            .clip(shape)
            .background(p4d.subBg)
            .border(P4dSpace.hairline, p4d.sep, shape),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .height(36.dp)
                .padding(horizontal = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Box(
                modifier = Modifier
                    .size(7.dp)
                    .clip(CircleShape)
                    .background(p4d.teal),
            )
            Text(
                text = notice.headline,
                fontSize = 13.sp,
                fontWeight = FontWeight.SemiBold,
                color = p4d.t2,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }

        notice.entries.forEach { entry ->
            P4dHairline(color = p4d.sep)
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(min = 42.dp)
                    .padding(horizontal = 12.dp, vertical = 9.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(9.dp),
            ) {
                Icon(
                    imageVector = P4dIcons.Clock,
                    contentDescription = null,
                    modifier = Modifier.size(17.dp),
                    tint = p4d.teal,
                )
                Column(
                    modifier = Modifier.weight(1f),
                    verticalArrangement = Arrangement.spacedBy(2.dp),
                ) {
                    Text(
                        text = entry.message.ifBlank { "定时任务已触发" },
                        fontSize = P4dTypeScale.secondary,
                        fontWeight = FontWeight.Medium,
                        color = p4d.t1,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    if (!entry.scheduledFor.isNullOrBlank()) {
                        Text(
                            text = entry.scheduledFor,
                            fontSize = 12.sp,
                            color = p4d.t3,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                        )
                    }
                }
            }
        }
    }
}

@Composable
internal fun ToolDetailSheet(
    record: ToolCallRecord,
    canReadFiles: Boolean = true,
    onOpenFile: ((String) -> Unit)? = null,
    dismiss: () -> Unit,
) {
    val p4d = p4dColors()
    val payload = record.payload
    if (payload is ToolPayload.Diff && payload.files.isNotEmpty()) {
        MultiFileDiffSheet(
            files = payload.files,
            canReadFiles = canReadFiles,
            onOpenFile = onOpenFile,
            dismiss = dismiss,
        )
        return
    }
    P4dSheet(dismiss = dismiss, containerColor = p4d.elev) {
        SheetHeader(
            title = toolStepTitle(record),
            dismiss = dismiss,
            action = if (payload is ToolPayload.ReadResult && canReadFiles && onOpenFile != null && RemoteFileTransfer.validateRelativePath(payload.path) != null) {
                {
                    TextButton(onClick = { onOpenFile(payload.path) }) {
                        Text("查看原件", fontSize = P4dTypeScale.secondary, fontWeight = FontWeight.SemiBold, color = p4d.accent)
                    }
                }
            } else null,
        )
        when (val p = payload) {
            is ToolPayload.Diff -> Text("无差异内容", Modifier.padding(20.dp), color = p4d.t3)
            is ToolPayload.Command -> {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .verticalScroll(rememberScrollState())
                        .padding(horizontal = 16.dp, vertical = 12.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    MarkdownCodeBlock(p.command, language = p.cwd ?: "shell")
                    if (p.output.isNotBlank()) {
                        MarkdownCodeBlock(p.output, language = "output${p.exitCode?.let { " (exit $it)" } ?: ""}")
                    }
                }
            }
            is ToolPayload.ReadResult -> {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .verticalScroll(rememberScrollState())
                        .padding(horizontal = 16.dp, vertical = 12.dp),
                    verticalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Text(
                        text = buildString {
                            append(p.path)
                            if (!p.lineRange.isNullOrBlank()) append(" (${p.lineRange})")
                        },
                        fontSize = 13.sp,
                        fontFamily = FontFamily.Monospace,
                        color = p4d.t3,
                    )
                    MarkdownCodeBlock(p.preview, language = p.path.substringAfterLast('.', "text"))
                }
            }
            is ToolPayload.Text -> {
                SelectionContainer {
                    Text(
                        text = p.detail.ifBlank { record.summary },
                        modifier = Modifier
                            .fillMaxWidth()
                            .verticalScroll(rememberScrollState())
                            .padding(horizontal = 20.dp, vertical = 14.dp),
                        fontSize = P4dTypeScale.secondary,
                        lineHeight = 22.sp,
                        color = p4d.t1,
                    )
                }
            }
        }
    }
}

private fun toolActionLabel(record: ToolCallRecord): String {
    if (record.isThinking) return "思考"
    val name = record.toolName.lowercase(Locale.ROOT)
    return when {
        name.contains("bash") || name.contains("shell") || name.contains("exec") || name.contains("command") -> "运行命令"
        name.contains("edit") || name.contains("patch") -> "修改文件"
        name.contains("write") -> "写入文件"
        name.contains("read") || name.contains("view") -> "读取源码"
        name.contains("grep") || name.contains("search") -> "检索代码"
        name.contains("glob") || name.contains("find") -> "查找文件"
        else -> record.toolName.ifBlank { "调用工具" }
    }
}

private fun toolStepTitle(record: ToolCallRecord): String {
    if (record.isThinking) return "思考分析"
    return toolActionLabel(record)
}
