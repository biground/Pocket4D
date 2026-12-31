@file:OptIn(androidx.compose.foundation.layout.ExperimentalLayoutApi::class)

package com.pocket4d.mobile.ui

import androidx.activity.compose.BackHandler
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.CubicBezierEasing
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.animation.core.tween
import androidx.compose.animation.expandVertically
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.shrinkVertically
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.defaultMinSize
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.union
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.Icon
import androidx.compose.material3.LocalTextStyle
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.pocket4d.mobile.data.PendingLocalAttachment
import com.pocket4d.mobile.data.RemoteUploadPurpose
import com.pocket4d.mobile.data.formatUploadByteSize
import com.pocket4d.mobile.ui.theme.P4dSpace
import com.pocket4d.mobile.ui.theme.P4dTypeScale
import com.pocket4d.mobile.ui.theme.p4dColors

private val WriterEase = CubicBezierEasing(0.32f, 0.72f, 0f, 1f)

internal data class ComposerSendState(
    val hasContent: Boolean,
    val hasUploadingAttachments: Boolean,
    val canSend: Boolean,
    val showStop: Boolean,
)

internal fun computeComposerSendState(
    text: String,
    attachedSkills: List<String>,
    pendingAttachments: List<PendingLocalAttachment>,
    enabled: Boolean,
    canStop: Boolean,
    isRunning: Boolean,
    isSending: Boolean,
): ComposerSendState {
    val hasUploading = pendingAttachments.any { it.isUploading }
    val hasReadyAttachments = pendingAttachments.any { it.isUploaded }
    val hasContent = text.isNotBlank() || attachedSkills.isNotEmpty() || hasReadyAttachments
    val canSend = hasContent && !hasUploading && enabled && (isRunning || !isSending)
    val showStop = isRunning && canStop && !hasContent && !hasUploading
    return ComposerSendState(
        hasContent = hasContent,
        hasUploadingAttachments = hasUploading,
        canSend = canSend,
        showStop = showStop,
    )
}

/**
 * 1:1 with `.dock` + `.composer` + `.attach-menu` in `wo188-mobile-redesign-opus.html`:
 * - Translucent frosted bottom dock with 0.5dp `p4d.sep` top line
 * - Collapsible `PendingInteractionDockStrip` (literally 0dp when pending == 0!)
 * - Attached `/skill` teal chips row
 * - Rotating `+` attach popover (`插入 Skill`, `工作区文件`, `会话控制`)
 * - Rounded 20dp input pill with restrained right-side expand button (`P4dIcons.ExpandWrite`)
 * - 40dp circular Send / Stop button
 */
@Composable
internal fun OpusComposerDock(
    text: String,
    attachedSkills: List<String>,
    pendingAttachments: List<PendingLocalAttachment> = emptyList(),
    attachmentError: String? = null,
    pendingStripState: PendingStripState,
    queuedMessages: List<QueuedMobileMessage> = emptyList(),
    autoDequeuePaused: Boolean = false,
    enabled: Boolean,
    canSteer: Boolean = false,
    canStop: Boolean,
    canReadFiles: Boolean,
    isRunning: Boolean,
    isSending: Boolean,
    placeholder: String,
    onTextChange: (String) -> Unit,
    onAddSkill: (String) -> Unit,
    onRemoveSkill: (String) -> Unit,
    onSteerQueued: (String) -> Unit = {},
    onRemoveQueued: (String) -> Unit = {},
    onEditQueued: (String) -> Unit = {},
    onPickImage: () -> Unit = {},
    onPickFile: () -> Unit = {},
    onRemoveAttachment: (String) -> Unit = {},
    onDismissAttachmentError: () -> Unit = {},
    onOpenPendingSheet: () -> Unit,
    onOpenFiles: () -> Unit,
    onOpenControls: () -> Unit,
    onOpenExpandedWriter: () -> Unit,
    onSend: () -> Unit,
    onStop: () -> Unit,
) {
    val p4d = p4dColors()
    var attachMenuOpen by remember { mutableStateOf(false) }
    val plusAngle by animateFloatAsState(if (attachMenuOpen) 45f else 0f, tween(280, easing = WriterEase), label = "plus-rot")
    val sendState = computeComposerSendState(
        text = text,
        attachedSkills = attachedSkills,
        pendingAttachments = pendingAttachments,
        enabled = enabled,
        canStop = canStop,
        isRunning = isRunning,
        isSending = isSending,
    )
    val canSend = sendState.canSend
    val showStop = sendState.showStop
    val steerBlockedByPending = pendingStripState.visible

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .background(p4d.bar)
            .windowInsetsPadding(WindowInsets.navigationBars.union(WindowInsets.ime)),
    ) {
        P4dHairline(color = p4d.sep)

        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(start = 12.dp, end = 12.dp, top = 8.dp, bottom = 10.dp),
        ) {
            // Pending strip: STRICTLY 0dp when totalPendingCount == 0!
            PendingInteractionDockStrip(
                stripState = pendingStripState,
                onExpand = onOpenPendingSheet,
            )

            // Queued messages FIFO tray directly above composer input pill (`WO-198`): 0dp when empty!
            AnimatedVisibility(
                visible = queuedMessages.isNotEmpty(),
                enter = expandVertically(tween(240, easing = WriterEase)) + fadeIn(tween(180)),
                exit = shrinkVertically(tween(200, easing = WriterEase)) + fadeOut(tween(140)),
            ) {
                QueuedMessagesTray(
                    queuedMessages = queuedMessages,
                    isRunning = isRunning,
                    autoDequeuePaused = autoDequeuePaused,
                    canSend = enabled && !isSending && !steerBlockedByPending,
                    canSteer = canSteer,
                    onSteer = onSteerQueued,
                    onRemove = onRemoveQueued,
                    onEdit = onEditQueued,
                    modifier = Modifier.padding(bottom = 8.dp),
                )
            }

            // Inline attachment upload / size-cap error banner
            if (!attachmentError.isNullOrBlank()) {
                ComposerAttachmentErrorBanner(
                    message = attachmentError,
                    onDismiss = onDismissAttachmentError,
                    modifier = Modifier.padding(bottom = 8.dp),
                )
            }

            // Attached /skill teal chips row
            if (attachedSkills.isNotEmpty()) {
                SkillChipsRow(
                    skills = attachedSkills,
                    onRemove = onRemoveSkill,
                    modifier = Modifier.padding(start = 48.dp, bottom = 8.dp),
                )
            }

            // Pending local image/file attachment chips row
            if (pendingAttachments.isNotEmpty()) {
                PendingAttachmentChipsRow(
                    attachments = pendingAttachments,
                    onRemove = onRemoveAttachment,
                    modifier = Modifier.padding(start = 48.dp, bottom = 8.dp),
                )
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.Bottom,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                // Leading `+` attach menu trigger (40dp circle)
                Box {
                    Box(
                        modifier = Modifier
                            .size(40.dp)
                            .clip(CircleShape)
                            .clickable(enabled = enabled, role = Role.Button) {
                                attachMenuOpen = !attachMenuOpen
                            },
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            imageVector = P4dIcons.Plus,
                            contentDescription = "添加附件或 Skill",
                            modifier = Modifier
                                .size(24.dp)
                                .rotate(plusAngle),
                            tint = if (attachMenuOpen) p4d.accent else p4d.t2,
                        )
                    }

                    DropdownMenu(
                        expanded = attachMenuOpen,
                        onDismissRequest = { attachMenuOpen = false },
                        containerColor = p4d.elev,
                        shape = RoundedCornerShape(14.dp),
                    ) {
                        AttachPopoverItem(
                            icon = P4dIcons.Image,
                            label = "上传图片",
                            iconTint = p4d.accent,
                            onClick = {
                                attachMenuOpen = false
                                onPickImage()
                            },
                        )
                        P4dHairline(modifier = Modifier.padding(start = 48.dp), color = p4d.sep)
                        AttachPopoverItem(
                            icon = P4dIcons.File,
                            label = "上传本地文件",
                            iconTint = p4d.t2,
                            onClick = {
                                attachMenuOpen = false
                                onPickFile()
                            },
                        )
                        P4dHairline(modifier = Modifier.padding(start = 48.dp), color = p4d.sep)
                        AttachPopoverItem(
                            icon = P4dIcons.Slash,
                            label = "插入 Skill",
                            iconTint = p4d.teal,
                            onClick = {
                                attachMenuOpen = false
                                onAddSkill("/systematic-debugging")
                            },
                        )
                        if (canReadFiles) {
                            P4dHairline(modifier = Modifier.padding(start = 48.dp), color = p4d.sep)
                            AttachPopoverItem(
                                icon = P4dIcons.Clip,
                                label = "工作区文件",
                                iconTint = p4d.t2,
                                onClick = {
                                    attachMenuOpen = false
                                    onOpenFiles()
                                },
                            )
                        }
                        P4dHairline(modifier = Modifier.padding(start = 48.dp), color = p4d.sep)
                        AttachPopoverItem(
                            icon = P4dIcons.Sliders,
                            label = "会话操作",
                            iconTint = p4d.t2,
                            onClick = {
                                attachMenuOpen = false
                                onOpenControls()
                            },
                        )
                    }
                }

                // Input pill (`minHeight 40dp`, `20dp` radius, focus border brighten, restrained expand button)
                val pillShape = RoundedCornerShape(20.dp)
                var inputFocused by remember { mutableStateOf(false) }
                Box(
                    modifier = Modifier
                        .weight(1f)
                        .heightIn(min = 40.dp)
                        .clip(pillShape)
                        .background(p4d.field)
                        .border(P4dSpace.hairline, if (inputFocused) p4d.sepStrong else p4d.sep, pillShape),
                ) {
                    BasicTextField(
                        value = text,
                        onValueChange = onTextChange,
                        modifier = Modifier
                            .fillMaxWidth()
                            .onFocusChanged { inputFocused = it.isFocused }
                            .padding(start = 14.dp, end = 42.dp, top = 9.dp, bottom = 9.dp),
                        textStyle = TextStyle(
                            fontSize = P4dTypeScale.primary,
                            lineHeight = 22.sp,
                            color = p4d.t1,
                        ),
                        cursorBrush = SolidColor(p4d.accent),
                        maxLines = 5,
                        enabled = enabled && (isRunning || !isSending),
                        keyboardOptions = KeyboardOptions(imeAction = ImeAction.Default),
                        decorationBox = { inner ->
                            Box {
                                if (text.isEmpty()) {
                                    Text(
                                        text = placeholder,
                                        fontSize = P4dTypeScale.primary,
                                        lineHeight = 22.sp,
                                        color = p4d.t3,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                                inner()
                            }
                        },
                    )

                    // Restrained expand icon (`P4dIcons.ExpandWrite`, 40dp hit target) launching fullscreen writer
                    Box(
                        modifier = Modifier
                            .align(Alignment.TopEnd)
                            .size(40.dp)
                            .clip(CircleShape)
                            .clickable(enabled = enabled, role = Role.Button, onClick = onOpenExpandedWriter),
                        contentAlignment = Alignment.Center,
                    ) {
                        Icon(
                            imageVector = P4dIcons.ExpandWrite,
                            contentDescription = "展开全屏撰写",
                            modifier = Modifier.size(16.dp),
                            tint = p4d.t3,
                        )
                    }
                }

                // Trailing Send / Stop 40dp circle button
                val btnBg = when {
                    showStop -> p4d.t1
                    canSend -> p4d.accent
                    else -> p4d.fill2
                }
                val btnFg = when {
                    showStop -> p4d.bg
                    canSend -> p4d.onAccent
                    else -> p4d.t3
                }
                Box(
                    modifier = Modifier
                        .size(40.dp)
                        .clip(CircleShape)
                        .background(btnBg)
                        .clickable(
                            enabled = showStop || canSend,
                            role = Role.Button,
                            onClick = { if (showStop) onStop() else onSend() },
                        ),
                    contentAlignment = Alignment.Center,
                ) {
                    when {
                        isSending && !isRunning -> DeliveryLoadingMark(18, p4d.onAccent)
                        showStop -> Icon(P4dIcons.Stop, contentDescription = "停止生成", modifier = Modifier.size(20.dp), tint = btnFg)
                        else -> Icon(
                            P4dIcons.ArrowUp,
                            contentDescription = if (isRunning) "加入排队" else "发送",
                            modifier = Modifier.size(22.dp),
                            tint = btnFg,
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun QueuedMessagesTray(
    queuedMessages: List<QueuedMobileMessage>,
    isRunning: Boolean,
    autoDequeuePaused: Boolean,
    canSend: Boolean,
    canSteer: Boolean,
    onSteer: (String) -> Unit,
    onRemove: (String) -> Unit,
    onEdit: (String) -> Unit,
    modifier: Modifier = Modifier,
) {
    val p4d = p4dColors()
    var expanded by remember { mutableStateOf(true) }
    val chevronAngle by animateFloatAsState(
        targetValue = if (expanded) 180f else 0f,
        animationSpec = tween(220, easing = WriterEase),
        label = "queue-tray-chev",
    )
    val shape = RoundedCornerShape(12.dp)
    val canAction = if (isRunning) canSend && canSteer else canSend
    val actionLabel = if (isRunning) "插队" else "发送"

    Column(
        modifier = modifier
            .fillMaxWidth()
            .clip(shape)
            .background(p4d.elev)
            .border(P4dSpace.hairline, p4d.sep, shape),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .height(34.dp)
                .clickable(role = Role.Button) { expanded = !expanded }
                .padding(start = 12.dp, end = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(7.dp),
        ) {
            Box(
                modifier = Modifier
                    .size(6.dp)
                    .clip(CircleShape)
                    .background(if (autoDequeuePaused) p4d.t3 else p4d.accent),
            )
            Text(
                text = "排队中（${queuedMessages.size}）",
                fontSize = 12.5.sp,
                fontWeight = FontWeight.SemiBold,
                color = p4d.t2,
                style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
            )
            if (autoDequeuePaused) {
                Text(
                    text = "已暂停自动发送",
                    fontSize = 11.5.sp,
                    color = p4d.t3,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Spacer(Modifier.weight(1f))
            Icon(
                imageVector = P4dIcons.ChevronDown,
                contentDescription = if (expanded) "收起排队列表" else "展开排队列表",
                modifier = Modifier
                    .size(16.dp)
                    .rotate(chevronAngle),
                tint = p4d.t3,
            )
        }

        AnimatedVisibility(
            visible = expanded,
            enter = expandVertically(tween(200, easing = WriterEase)) + fadeIn(tween(150)),
            exit = shrinkVertically(tween(180, easing = WriterEase)) + fadeOut(tween(120)),
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(max = 152.dp)
                    .verticalScroll(rememberScrollState()),
            ) {
                queuedMessages.forEachIndexed { idx, msg ->
                    P4dHairline(color = p4d.sep)
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 40.dp)
                            .padding(start = 12.dp, end = 6.dp, top = 5.dp, bottom = 5.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(
                            text = "${idx + 1}",
                            fontFamily = FontFamily.Monospace,
                            fontSize = 11.5.sp,
                            fontWeight = FontWeight.Medium,
                            color = p4d.t3,
                        )
                        Text(
                            text = msg.previewText(),
                            modifier = Modifier
                                .weight(1f)
                                .clip(RoundedCornerShape(6.dp))
                                .clickable(role = Role.Button) { onEdit(msg.id) }
                                .padding(vertical = 4.dp, horizontal = 2.dp),
                            fontSize = 13.5.sp,
                            color = p4d.t1,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                        Row(
                            modifier = Modifier
                                .height(28.dp)
                                .clip(RoundedCornerShape(14.dp))
                                .background(if (canAction) p4d.accentTint else p4d.fill)
                                .clickable(
                                    enabled = canAction,
                                    role = Role.Button,
                                    onClick = { onSteer(msg.id) },
                                )
                                .padding(horizontal = 9.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(3.dp),
                        ) {
                            Icon(
                                imageVector = P4dIcons.ArrowUp,
                                contentDescription = actionLabel,
                                modifier = Modifier.size(13.dp),
                                tint = if (canAction) p4d.accent else p4d.t3,
                            )
                            Text(
                                text = actionLabel,
                                fontSize = 12.sp,
                                fontWeight = FontWeight.SemiBold,
                                color = if (canAction) p4d.accent else p4d.t3,
                                maxLines = 1,
                            )
                        }
                        Box(
                            modifier = Modifier
                                .size(30.dp)
                                .clip(CircleShape)
                                .clickable(role = Role.Button) { onRemove(msg.id) },
                            contentAlignment = Alignment.Center,
                        ) {
                            Icon(
                                imageVector = P4dIcons.X,
                                contentDescription = "删除排队消息",
                                modifier = Modifier.size(14.dp),
                                tint = p4d.t3,
                            )
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun AttachPopoverItem(
    icon: androidx.compose.ui.graphics.vector.ImageVector,
    label: String,
    iconTint: Color,
    onClick: () -> Unit,
) {
    val p4d = p4dColors()
    Row(
        modifier = Modifier
            .width(216.dp)
            .height(44.dp)
            .clickable(role = Role.Button, onClick = onClick)
            .padding(horizontal = 16.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Icon(icon, contentDescription = null, modifier = Modifier.size(22.dp), tint = iconTint)
        Text(text = label, fontSize = P4dTypeScale.primary, color = p4d.t1, maxLines = 1)
    }
}

@Composable
internal fun SkillChipsRow(
    skills: List<String>,
    onRemove: (String) -> Unit,
    modifier: Modifier = Modifier,
) {
    val p4d = p4dColors()
    FlowRow(
        modifier = modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        skills.forEach { skill ->
            Row(
                modifier = Modifier
                    .height(28.dp)
                    .clip(RoundedCornerShape(8.dp))
                    .background(p4d.tealTint)
                    .padding(start = 10.dp, end = 2.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(2.dp),
            ) {
                Text(
                    text = skill,
                    fontFamily = FontFamily.Monospace,
                    fontSize = 13.sp,
                    fontWeight = FontWeight.Medium,
                    color = p4d.teal,
                    maxLines = 1,
                )
                Box(
                    modifier = Modifier
                        .size(26.dp)
                        .clip(CircleShape)
                        .clickable(role = Role.Button) { onRemove(skill) },
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(P4dIcons.X, contentDescription = "移除 $skill", modifier = Modifier.size(14.dp), tint = p4d.teal.copy(alpha = 0.75f))
                }
            }
        }
    }
}

@Composable
internal fun ComposerAttachmentErrorBanner(
    message: String,
    onDismiss: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val p4d = p4dColors()
    Row(
        modifier = modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(10.dp))
            .background(p4d.redTint)
            .padding(start = 10.dp, end = 4.dp, top = 6.dp, bottom = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Icon(
            imageVector = P4dIcons.Info,
            contentDescription = null,
            modifier = Modifier.size(16.dp),
            tint = p4d.red,
        )
        Text(
            text = message,
            modifier = Modifier.weight(1f),
            fontSize = 13.sp,
            lineHeight = 18.sp,
            color = p4d.red,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
        )
        Box(
            modifier = Modifier
                .size(28.dp)
                .clip(CircleShape)
                .clickable(role = Role.Button, onClick = onDismiss),
            contentAlignment = Alignment.Center,
        ) {
            Icon(
                imageVector = P4dIcons.X,
                contentDescription = "关闭错误提示",
                modifier = Modifier.size(14.dp),
                tint = p4d.red.copy(alpha = 0.8f),
            )
        }
    }
}

@Composable
internal fun PendingAttachmentChipsRow(
    attachments: List<PendingLocalAttachment>,
    onRemove: (String) -> Unit,
    modifier: Modifier = Modifier,
) {
    val p4d = p4dColors()
    FlowRow(
        modifier = modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        attachments.forEach { att ->
            val chipShape = RoundedCornerShape(10.dp)
            val isImage = att.purpose == RemoteUploadPurpose.IMAGE
            val badgeBg = when {
                att.isFailed -> p4d.redTint
                isImage -> p4d.accentTint
                else -> p4d.fill2
            }
            val badgeFg = when {
                att.isFailed -> p4d.red
                isImage -> p4d.accent
                else -> p4d.t2
            }
            val sizeLabel = when {
                att.isUploading && att.byteLen > 0L -> {
                    val pct = ((att.uploadedBytes * 100L) / att.byteLen).coerceIn(0L, 100L)
                    "$pct% · ${formatUploadByteSize(att.byteLen)}"
                }
                att.isUploading -> "上传中…"
                att.byteLen > 0L -> formatUploadByteSize(att.byteLen)
                else -> att.purpose.badge
            }

            Row(
                modifier = Modifier
                    .height(32.dp)
                    .clip(chipShape)
                    .background(if (att.isFailed) p4d.redTint else p4d.fill)
                    .border(P4dSpace.hairline, if (att.isFailed) p4d.red.copy(alpha = 0.45f) else p4d.sep, chipShape)
                    .padding(start = 8.dp, end = 2.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                when {
                    att.isUploading -> DeliveryLoadingMark(14, p4d.accent)
                    att.isFailed -> Icon(
                        imageVector = P4dIcons.Info,
                        contentDescription = null,
                        modifier = Modifier.size(15.dp),
                        tint = p4d.red,
                    )
                    else -> Icon(
                        imageVector = if (isImage) P4dIcons.Image else P4dIcons.File,
                        contentDescription = null,
                        modifier = Modifier.size(15.dp),
                        tint = if (isImage) p4d.accent else p4d.t2,
                    )
                }

                Box(
                    modifier = Modifier
                        .clip(RoundedCornerShape(4.dp))
                        .background(badgeBg)
                        .padding(horizontal = 4.dp, vertical = 1.dp),
                ) {
                    Text(
                        text = att.purpose.badge,
                        fontFamily = FontFamily.Monospace,
                        fontSize = 10.sp,
                        fontWeight = FontWeight.SemiBold,
                        color = badgeFg,
                        maxLines = 1,
                    )
                }

                Text(
                    text = att.displayName,
                    modifier = Modifier.widthIn(max = 132.dp),
                    fontSize = 13.sp,
                    fontWeight = FontWeight.Medium,
                    color = if (att.isFailed) p4d.red else p4d.t1,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )

                Text(
                    text = sizeLabel,
                    fontSize = 11.sp,
                    color = if (att.isFailed) p4d.red else p4d.t3,
                    maxLines = 1,
                    style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                )

                Box(
                    modifier = Modifier
                        .size(26.dp)
                        .clip(CircleShape)
                        .clickable(role = Role.Button) { onRemove(att.localId) },
                    contentAlignment = Alignment.Center,
                ) {
                    Icon(
                        imageVector = P4dIcons.X,
                        contentDescription = "移除 ${att.displayName}",
                        modifier = Modifier.size(14.dp),
                        tint = p4d.t3,
                    )
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Fullscreen Markdown Writer Overlay (1:1 with `#writerLayer`)
// ---------------------------------------------------------------------------

/**
 * 1:1 with `#writerLayer` in `wo188-mobile-redesign-opus.html`:
 * - Top bar: Collapse (`P4dIcons.ChevronDown`) | sliding `撰写` / `预览` segmented control | `"发送"` pill
 * - Zero-loss two-way sync of draft text & attached `/skill` chips with the compact composer
 * - Comfortable 17sp (1.6 lineHeight) Markdown editor + live `MarkdownContent` preview
 * - Above-keyboard footer with Model capsule (opens 3-tier Model Picker), char count,
 *   and horizontally scrollable Markdown quick-symbol toolbar (`#`, `##`, `**`, `` ` ``, ```` ``` ````, `- `, `> `, `[]`, `/skill`).
 */
@Composable
internal fun FullscreenMarkdownWriterOverlay(
    visible: Boolean,
    draftText: String,
    attachedSkills: List<String>,
    pendingAttachments: List<PendingLocalAttachment> = emptyList(),
    harness: String,
    modelDisplayLabel: String,
    isRunning: Boolean = false,
    canSend: Boolean,
    onDraftChange: (String) -> Unit,
    onAddSkill: (String) -> Unit,
    onRemoveSkill: (String) -> Unit,
    onRemoveAttachment: (String) -> Unit = {},
    onOpenModelPicker: () -> Unit,
    onSend: () -> Unit,
    onCollapse: () -> Unit,
) {
    val p4d = p4dColors()
    BackHandler(enabled = visible, onBack = onCollapse)

    AnimatedVisibility(
        visible = visible,
        enter = slideInVertically(tween(380, easing = WriterEase)) { it } + fadeIn(tween(180)),
        exit = slideOutVertically(tween(320, easing = WriterEase)) { it } + fadeOut(tween(160)),
    ) {
        var writerTab by remember { mutableIntStateOf(0) } // 0 = 撰写, 1 = 预览
        var fieldValue by remember {
            mutableStateOf(TextFieldValue(draftText, TextRange(draftText.length)))
        }
        val focusRequester = remember { FocusRequester() }

        LaunchedEffect(draftText) {
            if (draftText != fieldValue.text) {
                val safeEnd = draftText.length
                fieldValue = TextFieldValue(draftText, TextRange(safeEnd))
            }
        }
        LaunchedEffect(visible, writerTab) {
            if (visible && writerTab == 0) {
                runCatching { focusRequester.requestFocus() }
            }
        }

        val charCount = remember(fieldValue.text) { fieldValue.text.count { !it.isWhitespace() } }
        val writerSendState = computeComposerSendState(
            text = fieldValue.text,
            attachedSkills = attachedSkills,
            pendingAttachments = pendingAttachments,
            enabled = canSend,
            canStop = false,
            isRunning = false,
            isSending = false,
        )
        val sendEnabled = writerSendState.canSend

        Surface(
            modifier = Modifier.fillMaxSize(),
            color = p4d.bg,
        ) {
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .statusBarsPadding(),
            ) {
                // Top bar (`52dp`): Collapse | 撰写/预览 segmented | 发送
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(52.dp)
                        .padding(start = 4.dp, end = 12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    P4dIconButton(
                        icon = P4dIcons.ChevronDown,
                        contentDescription = "收起写稿器",
                        iconSize = 24.dp,
                        onClick = onCollapse,
                    )

                    P4dSegmentedControl(
                        count = 2,
                        selectedIndex = writerTab,
                        onSelect = { writerTab = it },
                        modifier = Modifier.width(136.dp),
                        itemHeight = 32.dp,
                    ) { idx, selected ->
                        Text(
                            text = if (idx == 0) "撰写" else "预览",
                            fontSize = P4dTypeScale.secondary,
                            fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                            color = if (selected) p4d.t1 else p4d.t2,
                        )
                    }

                    Box(
                        modifier = Modifier
                            .height(34.dp)
                            .clip(RoundedCornerShape(17.dp))
                            .background(if (sendEnabled) p4d.accent else p4d.fill2)
                            .clickable(enabled = sendEnabled, role = Role.Button) {
                                onSend()
                                onCollapse()
                            }
                            .padding(horizontal = 16.dp),
                        contentAlignment = Alignment.Center,
                    ) {
                        Text(
                            text = if (isRunning) "加入排队" else "发送",
                            fontSize = 15.sp,
                            fontWeight = FontWeight.SemiBold,
                            color = if (sendEnabled) p4d.onAccent else p4d.t3,
                        )
                    }
                }

                // Attached /skill chips synced with compact composer
                if (attachedSkills.isNotEmpty()) {
                    SkillChipsRow(
                        skills = attachedSkills,
                        onRemove = onRemoveSkill,
                        modifier = Modifier.padding(horizontal = 20.dp, vertical = 6.dp),
                    )
                }

                if (pendingAttachments.isNotEmpty()) {
                    PendingAttachmentChipsRow(
                        attachments = pendingAttachments,
                        onRemove = onRemoveAttachment,
                        modifier = Modifier.padding(horizontal = 20.dp, vertical = 4.dp),
                    )
                }

                // Main editor / Markdown preview area
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .weight(1f),
                ) {
                    if (writerTab == 0) {
                        BasicTextField(
                            value = fieldValue,
                            onValueChange = { next ->
                                fieldValue = next
                                onDraftChange(next.text)
                            },
                            modifier = Modifier
                                .fillMaxSize()
                                .focusRequester(focusRequester)
                                .verticalScroll(rememberScrollState())
                                .padding(horizontal = 20.dp, vertical = 10.dp),
                            textStyle = TextStyle(
                                fontSize = 17.sp,
                                lineHeight = 27.2.sp,
                                color = p4d.t1,
                            ),
                            cursorBrush = SolidColor(p4d.accent),
                            decorationBox = { inner ->
                                Box {
                                    if (fieldValue.text.isEmpty()) {
                                        Text(
                                            text = "写下完整的任务说明，支持 Markdown",
                                            fontSize = 17.sp,
                                            lineHeight = 27.2.sp,
                                            color = p4d.t3,
                                        )
                                    }
                                    inner()
                                }
                            },
                        )
                    } else {
                        Column(
                            modifier = Modifier
                                .fillMaxSize()
                                .verticalScroll(rememberScrollState())
                                .padding(horizontal = 20.dp, vertical = 10.dp),
                        ) {
                            if (fieldValue.text.isBlank()) {
                                Text("还没有内容", fontSize = P4dTypeScale.primary, color = p4d.t3)
                            } else {
                                MarkdownContent(text = fieldValue.text, selectable = false)
                            }
                        }
                    }
                }

                // Footer above keyboard: model capsule + char count + scrollable Markdown quick-symbol toolbar
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .background(p4d.bar)
                        .navigationBarsPadding()
                        .imePadding(),
                ) {
                    P4dHairline(color = p4d.sep)

                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Row(
                            modifier = Modifier
                                .height(30.dp)
                                .clip(RoundedCornerShape(15.dp))
                                .background(p4d.fill)
                                .clickable(role = Role.Button, onClick = onOpenModelPicker)
                                .padding(start = 4.dp, end = 10.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                        ) {
                            HarnessAvatar(harness = harness, size = 22.dp, ringColor = p4d.bg)
                            Text(
                                text = modelDisplayLabel,
                                fontSize = 13.sp,
                                fontWeight = FontWeight.Medium,
                                color = p4d.t1,
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                        Spacer(Modifier.weight(1f))
                        Text(
                            text = "$charCount 字",
                            fontSize = 13.sp,
                            color = p4d.t3,
                            style = LocalTextStyle.current.copy(fontFeatureSettings = "tnum"),
                        )
                    }

                    // Horizontally scrollable Markdown Quick-Symbol bar
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .horizontalScroll(rememberScrollState())
                            .padding(start = 16.dp, end = 16.dp, bottom = 10.dp),
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        WriterQuickSymbol.entries.forEach { sym ->
                            Box(
                                modifier = Modifier
                                    .defaultMinSize(minWidth = 44.dp)
                                    .height(40.dp)
                                    .clip(RoundedCornerShape(10.dp))
                                    .background(p4d.fill)
                                    .clickable(role = Role.Button) {
                                        if (sym.isSkill) {
                                            onAddSkill("/systematic-debugging")
                                        } else {
                                            if (writerTab != 0) writerTab = 0
                                            val res = applyMarkdownQuickSymbol(
                                                text = fieldValue.text,
                                                selectionStart = fieldValue.selection.min,
                                                selectionEnd = fieldValue.selection.max,
                                                symbol = sym,
                                            )
                                            fieldValue = TextFieldValue(
                                                text = res.text,
                                                selection = TextRange(res.selectionStart, res.selectionEnd),
                                            )
                                            onDraftChange(res.text)
                                        }
                                    }
                                    .padding(horizontal = 12.dp),
                                contentAlignment = Alignment.Center,
                            ) {
                                Text(
                                    text = sym.label.trim(),
                                    fontFamily = FontFamily.Monospace,
                                    fontSize = 15.sp,
                                    fontWeight = FontWeight.Medium,
                                    color = if (sym.isSkill) p4d.teal else p4d.t1,
                                    maxLines = 1,
                                )
                            }
                        }
                    }
                }
            }
        }
    }
}
