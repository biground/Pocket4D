package com.pocket4d.mobile.ui

import com.pocket4d.mobile.data.PendingAttachmentUploadState
import com.pocket4d.mobile.data.PendingLocalAttachment
import com.pocket4d.mobile.data.RemoteFilePathAttachment
import com.pocket4d.mobile.data.RemoteImageAttachment
import com.pocket4d.mobile.data.RemoteUploadPurpose
import com.pocket4d.mobile.data.ThreadKey
import com.pocket4d.mobile.data.ThreadRunState
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class MobileMessageQueueTest {

    @Test
    fun `enqueue preserves FIFO order per thread and ignores blank inputs`() {
        val keyA = threadQueueKey("host-1", "thr-a")
        val keyB = threadQueueKey("host-1", "thr-b")

        var state = MobileMessageQueueState()
        state = state.enqueue(keyA, "   ", emptyList(), id = "blank-1")
        assertTrue(state.queueFor(keyA).isEmpty())

        state = state
            .enqueue(keyA, "先跑单元测试", listOf("/systematic-debugging"), id = "m1", createdAtMs = 100L)
            .enqueue(keyA, "再检查构建产物", emptyList(), id = "m2", createdAtMs = 200L)
            .enqueue(keyB, "另一个会话的消息", emptyList(), id = "m3", createdAtMs = 300L)

        assertEquals(listOf("m1", "m2"), state.queueFor(keyA).map { it.id })
        assertEquals(listOf("m3"), state.queueFor(keyB).map { it.id })
        assertEquals("/systematic-debugging 先跑单元测试", state.queueFor(keyA)[0].composedPayload())
        assertEquals("/systematic-debugging 先跑单元测试", state.queueFor(keyA)[0].previewText())
    }

    @Test
    fun `steer pops target item directly and clears auto-dequeue pause`() {
        val key = threadQueueKey("host-1", "thr-a")
        val initial = MobileMessageQueueState()
            .enqueue(key, "第一条", id = "m1")
            .enqueue(key, "插队优先执行", id = "m2")
            .enqueue(key, "第三条", id = "m3")
            .pauseAutoDequeue(key)

        assertTrue(initial.isAutoDequeuePaused(key))

        val steerRes = initial.popForSteer(key, "m2")
        assertNotNull(steerRes.popped)
        assertEquals("m2", steerRes.popped!!.id)
        assertEquals(1, steerRes.originalIndex)
        assertEquals(listOf("m1", "m3"), steerRes.state.queueFor(key).map { it.id })
        assertFalse(steerRes.state.isAutoDequeuePaused(key))

        // Failed steer re-inserts at the original slot without losing ordering.
        val restored = steerRes.state.reinsert(key, steerRes.popped!!, index = steerRes.originalIndex)
        assertEquals(listOf("m1", "m2", "m3"), restored.queueFor(key).map { it.id })
    }

    @Test
    fun `manual stop pauses auto-dequeue until next manual send or steer`() {
        val key = threadQueueKey("host-1", "thr-a")
        var state = MobileMessageQueueState()
            .enqueue(key, "排队消息 1", id = "m1")
            .enqueue(key, "排队消息 2", id = "m2")

        // User explicitly taps Stop -> auto-dequeue is paused.
        state = state.pauseAutoDequeue(key)
        assertTrue(state.isAutoDequeuePaused(key))

        // Running -> Completed after manual stop MUST NOT auto-dequeue!
        val blocked = state.onThreadStateTransition(
            threadKey = key,
            previousState = ThreadRunState.Running("生成中"),
            nextState = ThreadRunState.Completed,
        )
        assertNull(blocked.popped)
        assertEquals(listOf("m1", "m2"), blocked.state.queueFor(key).map { it.id })

        // Next manual send clears the pause -> subsequent Running -> Completed drains FIFO head.
        state = blocked.state.clearAutoDequeuePause(key)
        assertFalse(state.isAutoDequeuePaused(key))

        val dequeued = state.onThreadStateTransition(
            threadKey = key,
            previousState = ThreadRunState.Running("执行中"),
            nextState = ThreadRunState.Completed,
        )
        assertEquals("m1", dequeued.popped?.id)
        assertEquals(listOf("m2"), dequeued.state.queueFor(key).map { it.id })
    }

    @Test
    fun `completion auto-dequeues FIFO head only on Running to Completed or Idle transitions`() {
        val key = threadQueueKey("host-1", "thr-a")
        var state = MobileMessageQueueState()
            .enqueue(key, "第一条", id = "m1")
            .enqueue(key, "第二条", id = "m2")

        // Initial load (previousState == null) must NOT auto-dequeue.
        val initialLoad = state.onThreadStateTransition(key, previousState = null, nextState = ThreadRunState.Completed)
        assertNull(initialLoad.popped)

        // Running -> NeedsAttention must NOT auto-dequeue.
        val attention = state.onThreadStateTransition(
            key,
            previousState = ThreadRunState.Running("运行工具"),
            nextState = ThreadRunState.NeedsAttention,
        )
        assertNull(attention.popped)

        // Running -> Completed pops head "m1" first.
        val firstPop = state.onThreadStateTransition(
            key,
            previousState = ThreadRunState.Running("思考中"),
            nextState = ThreadRunState.Completed,
        )
        assertEquals("m1", firstPop.popped?.id)
        state = firstPop.state
        assertEquals(listOf("m2"), state.queueFor(key).map { it.id })

        // Next turn Running -> Idle pops "m2" and clears empty queue key.
        val secondPop = state.onThreadStateTransition(
            key,
            previousState = ThreadRunState.Running("收尾中"),
            nextState = ThreadRunState.Idle,
        )
        assertEquals("m2", secondPop.popped?.id)
        assertTrue(secondPop.state.queueFor(key).isEmpty())
        assertFalse(secondPop.state.queuedMessages.containsKey(key))
    }

    @Test
    fun `remove deletes item and clears pause when queue empties`() {
        val key = threadQueueKey("host-1", "thr-a")
        val paused = MobileMessageQueueState()
            .enqueue(key, "唯一排队项", id = "only")
            .pauseAutoDequeue(key)

        val removed = paused.remove(key, "only")
        assertEquals("only", removed.popped?.id)
        assertTrue(removed.state.queueFor(key).isEmpty())
        assertFalse(removed.state.isAutoDequeuePaused(key))
    }

    @Test
    fun `enqueue and steer preserve WO-195 uploaded attachments including attachment-only messages`() {
        val key = threadQueueKey("host-1", "thr-att")
        val uploadedImage = PendingLocalAttachment(
            localId = "att-img-1",
            purpose = RemoteUploadPurpose.IMAGE,
            displayName = "error.png",
            byteLen = 2048L,
            uploadedBytes = 2048L,
            state = PendingAttachmentUploadState.UPLOADED,
            imageAttachment = RemoteImageAttachment(
                id = "img-1",
                relPath = "img-1.png",
                mimeType = "image/png",
                byteLen = 2048L,
                width = 100,
                height = 100,
                sha256 = "a".repeat(64),
                fileName = "error.png",
            ),
        )
        val uploadedFile = PendingLocalAttachment(
            localId = "att-file-1",
            purpose = RemoteUploadPurpose.FILE,
            displayName = "crash.log",
            byteLen = 1024L,
            uploadedBytes = 1024L,
            state = PendingAttachmentUploadState.UPLOADED,
            fileAttachment = RemoteFilePathAttachment(
                path = "/host/attachments/remote-uploads/u1-crash.log",
                isDir = false,
            ),
        )
        val stillUploading = uploadedImage.copy(
            localId = "att-uploading",
            state = PendingAttachmentUploadState.UPLOADING,
        )

        var state = MobileMessageQueueState()
            .enqueue(key, "", emptyList(), attachments = listOf(stillUploading), id = "ignored")
        assertTrue(state.queueFor(key).isEmpty())

        state = state
            .enqueue(key, "", emptyList(), attachments = listOf(uploadedImage), id = "img-only")
            .enqueue(key, "请分析日志", emptyList(), attachments = listOf(uploadedImage, uploadedFile), id = "mixed")

        val queued = state.queueFor(key)
        assertEquals(listOf("img-only", "mixed"), queued.map { it.id })
        assertEquals("[图片] error.png", queued[0].previewText())
        assertEquals(1, queued[0].imageAttachments.size)
        assertTrue(queued[0].fileAttachments.isEmpty())
        assertEquals("请分析日志 · 2个附件", queued[1].previewText())
        assertEquals(1, queued[1].imageAttachments.size)
        assertEquals(1, queued[1].fileAttachments.size)

        val steerRes = state.popForSteer(key, "mixed")
        assertNotNull(steerRes.popped)
        assertEquals(2, steerRes.popped!!.attachments.size)
        val restored = steerRes.state.reinsert(key, steerRes.popped!!, index = steerRes.originalIndex)
        assertEquals(2, restored.queueFor(key)[1].attachments.size)
    }

    @Test
    fun `wo206 optimistic clear removes draft and sent attachments immediately and restores safely when untouched`() {
        val key = ThreadKey("host-1", "thr-1")
        val otherKey = ThreadKey("host-1", "thr-other")
        val uploadedImage = PendingLocalAttachment(
            localId = "att-img-1",
            purpose = RemoteUploadPurpose.IMAGE,
            displayName = "shot.png",
            byteLen = 1024L,
            uploadedBytes = 1024L,
            state = PendingAttachmentUploadState.UPLOADED,
            imageAttachment = RemoteImageAttachment(
                id = "img-1",
                relPath = "img-1.png",
                mimeType = "image/png",
                byteLen = 1024L,
                width = 64,
                height = 64,
                sha256 = "b".repeat(64),
                fileName = "shot.png",
            ),
        )
        val failedAttachment = uploadedImage.copy(
            localId = "att-failed-keep",
            state = PendingAttachmentUploadState.FAILED,
        )

        val cleared = OptimisticDraftSendLogic.applyOptimisticClear(
            key = key,
            draftsByThread = mapOf(key to "帮我检查移动端清空延迟", otherKey to "其他会话草稿"),
            currentDraftVersion = 4L,
            pendingAttachmentsByThread = mapOf(key to listOf(uploadedImage, failedAttachment)),
            sentAttachments = listOf(uploadedImage),
        )

        // Immediately clears target draft & sent attachment while preserving other threads and unsent attachments
        assertFalse(cleared.draftsByThread.containsKey(key))
        assertEquals("其他会话草稿", cleared.draftsByThread[otherKey])
        assertEquals(5L, cleared.nextDraftVersion)
        assertEquals(listOf("att-failed-keep"), cleared.pendingAttachmentsByThread[key]?.map { it.localId })
        assertEquals("帮我检查移动端清空延迟", cleared.snapshot.draftText)
        assertEquals(5L, cleared.snapshot.clearedDraftVersion)

        // On network failure while user has NOT typed a new draft -> restores both draft & sent attachment
        val restored = OptimisticDraftSendLogic.restoreOnSendFailure(
            key = key,
            snapshot = cleared.snapshot,
            draftsByThread = cleared.draftsByThread,
            currentDraftVersion = cleared.nextDraftVersion,
            pendingAttachmentsByThread = cleared.pendingAttachmentsByThread,
        )
        assertTrue(restored.restoredDraft)
        assertTrue(restored.restoredAttachments)
        assertEquals("帮我检查移动端清空延迟", restored.draftsByThread[key])
        assertEquals(6L, restored.nextDraftVersion)
        assertEquals(
            listOf("att-img-1", "att-failed-keep"),
            restored.pendingAttachmentsByThread[key]?.map { it.localId },
        )
    }

    @Test
    fun `wo206 send failure never overwrites a new draft typed by user while RPC was in flight`() {
        val key = ThreadKey("host-1", "thr-2")
        val uploadedFile = PendingLocalAttachment(
            localId = "att-file-2",
            purpose = RemoteUploadPurpose.FILE,
            displayName = "notes.txt",
            byteLen = 256L,
            uploadedBytes = 256L,
            state = PendingAttachmentUploadState.UPLOADED,
            fileAttachment = RemoteFilePathAttachment(path = "/tmp/notes.txt", isDir = false),
        )

        val cleared = OptimisticDraftSendLogic.applyOptimisticClear(
            key = key,
            draftsByThread = mapOf(key to "第一条发出的消息"),
            currentDraftVersion = 1L,
            pendingAttachmentsByThread = mapOf(key to listOf(uploadedFile)),
            sentAttachments = listOf(uploadedFile),
        )
        assertFalse(cleared.draftsByThread.containsKey(key))
        assertFalse(cleared.pendingAttachmentsByThread.containsKey(key))

        // Simulate user starting to type a brand-new message before the failed RPC returns
        val userNewDrafts = cleared.draftsByThread + (key to "我已经在打新消息了")
        val userNewVersion = cleared.nextDraftVersion + 1L

        val afterFailure = OptimisticDraftSendLogic.restoreOnSendFailure(
            key = key,
            snapshot = cleared.snapshot,
            draftsByThread = userNewDrafts,
            currentDraftVersion = userNewVersion,
            pendingAttachmentsByThread = cleared.pendingAttachmentsByThread,
        )
        assertFalse(afterFailure.restoredDraft)
        assertFalse(afterFailure.restoredAttachments)
        assertEquals("我已经在打新消息了", afterFailure.draftsByThread[key])
        assertEquals(userNewVersion, afterFailure.nextDraftVersion)
        assertTrue(afterFailure.pendingAttachmentsByThread[key].isNullOrEmpty())
    }
}
