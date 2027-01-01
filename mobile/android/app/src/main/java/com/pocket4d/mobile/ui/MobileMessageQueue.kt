package com.pocket4d.mobile.ui

import com.pocket4d.mobile.data.PendingLocalAttachment
import com.pocket4d.mobile.data.RemoteFilePathAttachment
import com.pocket4d.mobile.data.RemoteImageAttachment
import com.pocket4d.mobile.data.RemoteUploadPurpose
import com.pocket4d.mobile.data.ThreadKey
import com.pocket4d.mobile.data.ThreadRunState
import java.util.UUID

/** One user message queued locally for FIFO delivery on a thread while a turn is running (`WO-198`). */
data class QueuedMobileMessage(
    val id: String,
    val text: String,
    val skills: List<String> = emptyList(),
    val attachments: List<PendingLocalAttachment> = emptyList(),
    val createdAtMs: Long = System.currentTimeMillis(),
) {
    val imageAttachments: List<RemoteImageAttachment>
        get() = attachments.mapNotNull { it.imageAttachment }

    val fileAttachments: List<RemoteFilePathAttachment>
        get() = attachments.mapNotNull { it.fileAttachment }

    val hasAttachments: Boolean
        get() = imageAttachments.isNotEmpty() || fileAttachments.isNotEmpty()

    /** Full composed payload sent over Peer RPC (`skills` prefix + trimmed body). */
    fun composedPayload(): String =
        listOf(skills.joinToString(" "), text.trim())
            .filter { it.isNotBlank() }
            .joinToString(" ")

    /** Compact single-line preview displayed inside the composer queue tray. */
    fun previewText(): String {
        val base = composedPayload()
            .replace('\r', ' ')
            .replace('\n', ' ')
            .replace(Regex("\\s+"), " ")
            .trim()
        if (attachments.isEmpty()) return base
        val imageCount = attachments.count { it.purpose == RemoteUploadPurpose.IMAGE }
        val fileCount = attachments.size - imageCount
        val summaryTag = when {
            imageCount > 0 && fileCount == 0 -> "${imageCount}张图片"
            fileCount > 0 && imageCount == 0 -> "${fileCount}个文件"
            else -> "${attachments.size}个附件"
        }
        if (base.isNotEmpty()) return "$base · $summaryTag"
        val first = attachments.first()
        val kindLabel = if (first.purpose == RemoteUploadPurpose.IMAGE) "图片" else "文件"
        return if (attachments.size == 1) {
            "[$kindLabel] ${first.displayName}"
        } else {
            "[$kindLabel] ${first.displayName} 等${attachments.size}项"
        }
    }
}

fun threadQueueKey(hostId: String, threadId: String): String = "$hostId:$threadId"

/**
 * Pure, immutable state machine for per-thread FIFO queues, immediate Steer, manual Stop
 * auto-dequeue pause, and `Running -> Completed/Idle` auto-dequeue (`WO-198`).
 */
data class MobileMessageQueueState(
    val queuedMessages: Map<String, List<QueuedMobileMessage>> = emptyMap(),
    val autoDequeuePausedThreads: Set<String> = emptySet(),
) {
    fun queueFor(threadKey: String): List<QueuedMobileMessage> = queuedMessages[threadKey].orEmpty()

    fun isAutoDequeuePaused(threadKey: String): Boolean = threadKey in autoDequeuePausedThreads

    fun enqueue(
        threadKey: String,
        text: String,
        skills: List<String> = emptyList(),
        attachments: List<PendingLocalAttachment> = emptyList(),
        id: String = UUID.randomUUID().toString(),
        createdAtMs: Long = System.currentTimeMillis(),
    ): MobileMessageQueueState {
        val cleanText = text.trim()
        val cleanSkills = skills.map { it.trim() }.filter { it.isNotEmpty() }.distinct()
        val readyAttachments = attachments.filter {
            it.isUploaded && (it.imageAttachment != null || it.fileAttachment != null)
        }
        if (cleanText.isEmpty() && cleanSkills.isEmpty() && readyAttachments.isEmpty()) return this
        val item = QueuedMobileMessage(
            id = id,
            text = cleanText,
            skills = cleanSkills,
            attachments = readyAttachments,
            createdAtMs = createdAtMs,
        )
        val updated = queueFor(threadKey) + item
        return copy(queuedMessages = queuedMessages + (threadKey to updated))
    }

    fun reinsert(
        threadKey: String,
        item: QueuedMobileMessage,
        index: Int = 0,
        pauseAutoDequeue: Boolean = false,
    ): MobileMessageQueueState {
        val existing = queueFor(threadKey).toMutableList()
        if (existing.none { it.id == item.id }) {
            val safeIdx = index.coerceIn(0, existing.size)
            existing.add(safeIdx, item)
        }
        val nextPaused = if (pauseAutoDequeue) {
            autoDequeuePausedThreads + threadKey
        } else {
            autoDequeuePausedThreads
        }
        return copy(
            queuedMessages = queuedMessages + (threadKey to existing.toList()),
            autoDequeuePausedThreads = nextPaused,
        )
    }

    fun remove(threadKey: String, messageId: String): QueuePopResult {
        val existing = queueFor(threadKey)
        val idx = existing.indexOfFirst { it.id == messageId }
        if (idx < 0) return QueuePopResult(this, null, -1)
        val removed = existing[idx]
        val remaining = existing.toMutableList().apply { removeAt(idx) }.toList()
        val nextMap = if (remaining.isEmpty()) {
            queuedMessages - threadKey
        } else {
            queuedMessages + (threadKey to remaining)
        }
        val nextPaused = if (remaining.isEmpty()) {
            autoDequeuePausedThreads - threadKey
        } else {
            autoDequeuePausedThreads
        }
        return QueuePopResult(
            state = copy(queuedMessages = nextMap, autoDequeuePausedThreads = nextPaused),
            popped = removed,
            originalIndex = idx,
        )
    }

    fun popForSteer(threadKey: String, messageId: String): QueuePopResult {
        val res = remove(threadKey, messageId)
        if (res.popped == null) return res
        return res.copy(
            state = res.state.copy(
                autoDequeuePausedThreads = res.state.autoDequeuePausedThreads - threadKey,
            ),
        )
    }

    fun pauseAutoDequeue(threadKey: String): MobileMessageQueueState =
        copy(autoDequeuePausedThreads = autoDequeuePausedThreads + threadKey)

    fun clearAutoDequeuePause(threadKey: String): MobileMessageQueueState =
        if (threadKey in autoDequeuePausedThreads) {
            copy(autoDequeuePausedThreads = autoDequeuePausedThreads - threadKey)
        } else {
            this
        }

    fun onThreadStateTransition(
        threadKey: String,
        previousState: ThreadRunState?,
        nextState: ThreadRunState,
    ): QueuePopResult {
        val wasRunning = previousState is ThreadRunState.Running
        val isNowTerminalIdle = nextState is ThreadRunState.Completed || nextState is ThreadRunState.Idle
        if (!wasRunning || !isNowTerminalIdle) {
            return QueuePopResult(this, null, -1)
        }
        if (threadKey in autoDequeuePausedThreads) {
            return QueuePopResult(this, null, -1)
        }
        val head = queueFor(threadKey).firstOrNull() ?: return QueuePopResult(this, null, -1)
        return remove(threadKey, head.id)
    }

    fun clearHost(hostId: String): MobileMessageQueueState {
        val prefix = "$hostId:"
        return copy(
            queuedMessages = queuedMessages.filterKeys { !it.startsWith(prefix) },
            autoDequeuePausedThreads = autoDequeuePausedThreads.filterNot { it.startsWith(prefix) }.toSet(),
        )
    }
}

data class QueuePopResult(
    val state: MobileMessageQueueState,
    val popped: QueuedMobileMessage?,
    val originalIndex: Int,
)

/**
 * Snapshot captured right before an optimistic composer clear on send (`WO-206`).
 */
data class OptimisticSendSnapshot(
    val draftText: String,
    val clearedDraftVersion: Long,
    val sentAttachments: List<PendingLocalAttachment>,
)

data class OptimisticClearResult(
    val draftsByThread: Map<ThreadKey, String>,
    val nextDraftVersion: Long,
    val pendingAttachmentsByThread: Map<ThreadKey, List<PendingLocalAttachment>>,
    val snapshot: OptimisticSendSnapshot,
)

data class OptimisticRestoreResult(
    val draftsByThread: Map<ThreadKey, String>,
    val nextDraftVersion: Long,
    val pendingAttachmentsByThread: Map<ThreadKey, List<PendingLocalAttachment>>,
    val restoredDraft: Boolean,
    val restoredAttachments: Boolean,
)

/**
 * Pure, unit-testable state transitions for optimistic instant composer clear on send
 * and safe failure rollback (`WO-206`).
 */
internal object OptimisticDraftSendLogic {
    fun applyOptimisticClear(
        key: ThreadKey,
        draftsByThread: Map<ThreadKey, String>,
        currentDraftVersion: Long,
        pendingAttachmentsByThread: Map<ThreadKey, List<PendingLocalAttachment>>,
        sentAttachments: List<PendingLocalAttachment>,
        fallbackDraftText: String = "",
    ): OptimisticClearResult {
        val snapshotDraft = draftsByThread[key]?.takeUnless { it.isBlank() } ?: fallbackDraftText
        val clearedVersion = currentDraftVersion + 1L
        val nextDrafts = draftsByThread - key
        val sentIds = sentAttachments.map { it.localId }.toSet()
        val nextAttachments = if (sentIds.isEmpty()) {
            pendingAttachmentsByThread
        } else {
            val list = pendingAttachmentsByThread[key]
            if (list == null) {
                pendingAttachmentsByThread
            } else {
                val remaining = list.filterNot { it.localId in sentIds }
                if (remaining.isEmpty()) {
                    pendingAttachmentsByThread - key
                } else {
                    pendingAttachmentsByThread + (key to remaining)
                }
            }
        }
        return OptimisticClearResult(
            draftsByThread = nextDrafts,
            nextDraftVersion = clearedVersion,
            pendingAttachmentsByThread = nextAttachments,
            snapshot = OptimisticSendSnapshot(
                draftText = snapshotDraft,
                clearedDraftVersion = clearedVersion,
                sentAttachments = sentAttachments,
            ),
        )
    }

    fun restoreOnSendFailure(
        key: ThreadKey,
        snapshot: OptimisticSendSnapshot,
        draftsByThread: Map<ThreadKey, String>,
        currentDraftVersion: Long,
        pendingAttachmentsByThread: Map<ThreadKey, List<PendingLocalAttachment>>,
    ): OptimisticRestoreResult {
        val draftUntouched = currentDraftVersion == snapshot.clearedDraftVersion &&
            draftsByThread[key].isNullOrBlank()
        if (!draftUntouched) {
            return OptimisticRestoreResult(
                draftsByThread = draftsByThread,
                nextDraftVersion = currentDraftVersion,
                pendingAttachmentsByThread = pendingAttachmentsByThread,
                restoredDraft = false,
                restoredAttachments = false,
            )
        }
        var nextVersion = currentDraftVersion
        val restoredDraft = snapshot.draftText.isNotBlank()
        val nextDrafts = if (restoredDraft) {
            nextVersion += 1L
            draftsByThread + (key to snapshot.draftText)
        } else {
            draftsByThread
        }
        var restoredAttachments = false
        val nextAttachments = if (snapshot.sentAttachments.isEmpty()) {
            pendingAttachmentsByThread
        } else {
            val existing = pendingAttachmentsByThread[key].orEmpty()
            val existingIds = existing.map { it.localId }.toSet()
            val missing = snapshot.sentAttachments.filterNot { it.localId in existingIds }
            if (missing.isEmpty()) {
                pendingAttachmentsByThread
            } else {
                restoredAttachments = true
                pendingAttachmentsByThread + (key to (missing + existing))
            }
        }
        return OptimisticRestoreResult(
            draftsByThread = nextDrafts,
            nextDraftVersion = nextVersion,
            pendingAttachmentsByThread = nextAttachments,
            restoredDraft = restoredDraft,
            restoredAttachments = restoredAttachments,
        )
    }
}
