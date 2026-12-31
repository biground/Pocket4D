package com.pocket4d.mobile.ui

import com.pocket4d.mobile.data.PendingAttachmentUploadState
import com.pocket4d.mobile.data.PendingLocalAttachment
import com.pocket4d.mobile.data.RemoteCapabilities
import com.pocket4d.mobile.data.RemoteFilePathAttachment
import com.pocket4d.mobile.data.RemoteImageAttachment
import com.pocket4d.mobile.data.RemoteUploadPurpose
import com.pocket4d.mobile.data.formatUploadByteSize
import com.pocket4d.mobile.data.validateUploadByteSize
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class AttachmentUploadLogicTest {

    @Test
    fun `validateUploadByteSize enforces 8 MiB image and 16 MiB file caps`() {
        val eightMiB = 8L * 1024L * 1024L
        val sixteenMiB = 16L * 1024L * 1024L

        assertNull(validateUploadByteSize(RemoteUploadPurpose.IMAGE, eightMiB, "shot.png"))
        assertNotNull(validateUploadByteSize(RemoteUploadPurpose.IMAGE, eightMiB + 1, "shot.png"))
        assertNotNull(validateUploadByteSize(RemoteUploadPurpose.IMAGE, 0L, "empty.png"))

        assertNull(validateUploadByteSize(RemoteUploadPurpose.FILE, sixteenMiB, "archive.bin"))
        assertNull(validateUploadByteSize(RemoteUploadPurpose.FILE, 0L, "empty.txt"))
        val fileErr = validateUploadByteSize(RemoteUploadPurpose.FILE, sixteenMiB + 1, "huge.bin")
        assertNotNull(fileErr)
        assertTrue(fileErr!!.contains("16 MiB"))
    }

    @Test
    fun `formatUploadByteSize formats bytes, KiB, and MiB cleanly`() {
        assertEquals("0 B", formatUploadByteSize(0L))
        assertEquals("512 B", formatUploadByteSize(512L))
        assertEquals("1.5 KiB", formatUploadByteSize(1536L))
        assertEquals("2.0 MiB", formatUploadByteSize(2L * 1024L * 1024L))
    }

    @Test
    fun `composer send state permits attachment-only sends and blocks while uploading`() {
        val uploading = PendingLocalAttachment(
            localId = "att-1",
            purpose = RemoteUploadPurpose.IMAGE,
            displayName = "photo.jpg",
            byteLen = 1024L,
            uploadedBytes = 512L,
            state = PendingAttachmentUploadState.UPLOADING,
        )
        val uploaded = uploading.copy(
            uploadedBytes = 1024L,
            state = PendingAttachmentUploadState.UPLOADED,
            imageAttachment = RemoteImageAttachment(
                id = "img-1",
                relPath = "img-abcd.jpg",
                mimeType = "image/jpeg",
                byteLen = 1024L,
                width = 64,
                height = 64,
                sha256 = "a".repeat(64),
                fileName = "photo.jpg",
            ),
        )

        val emptyState = computeComposerSendState(
            text = "   ",
            attachedSkills = emptyList(),
            pendingAttachments = emptyList(),
            enabled = true,
            canStop = true,
            isRunning = true,
            isSending = false,
        )
        assertFalse(emptyState.canSend)
        assertTrue(emptyState.showStop)

        val uploadingState = computeComposerSendState(
            text = "hello",
            attachedSkills = emptyList(),
            pendingAttachments = listOf(uploading),
            enabled = true,
            canStop = true,
            isRunning = false,
            isSending = false,
        )
        assertTrue(uploadingState.hasUploadingAttachments)
        assertFalse(uploadingState.canSend)

        val attachmentOnlyState = computeComposerSendState(
            text = "",
            attachedSkills = emptyList(),
            pendingAttachments = listOf(uploaded),
            enabled = true,
            canStop = true,
            isRunning = true,
            isSending = false,
        )
        assertTrue(attachmentOnlyState.hasContent)
        assertTrue(attachmentOnlyState.canSend)
        assertFalse(attachmentOnlyState.showStop)
    }

    @Test
    fun `attachment models resolve display names, wire purposes, and capability flags`() {
        val namedImg = RemoteImageAttachment(
            id = "img-42",
            relPath = "img-1234.png",
            mimeType = "image/png",
            byteLen = 4096L,
            width = 320,
            height = 240,
            sha256 = "b".repeat(64),
            fileName = "screen.png",
        )
        assertEquals("screen.png", namedImg.displayName)
        assertEquals("img-1234.png", namedImg.copy(fileName = null).displayName)

        val winFile = RemoteFilePathAttachment(
            path = """C:\host\attachments\remote-uploads\upl-1-spec.pdf""",
            isDir = false,
        )
        assertEquals("upl-1-spec.pdf", winFile.displayName)

        val unixFile = RemoteFilePathAttachment(
            path = "/host/attachments/remote-uploads/upl-2-log.txt",
            isDir = false,
        )
        assertEquals("upl-2-log.txt", unixFile.displayName)

        assertEquals(RemoteUploadPurpose.IMAGE, RemoteUploadPurpose.fromWire("image"))
        assertEquals(RemoteUploadPurpose.FILE, RemoteUploadPurpose.fromWire("file"))
        assertEquals(RemoteUploadPurpose.FILE, RemoteUploadPurpose.fromWire("unknown"))

        val capsWithUpload = RemoteCapabilities(
            hostId = "wb-1",
            sharedWorkspaceId = "sws-1",
            harnesses = listOf("Codex"),
            modelsByHarness = emptyMap(),
            canSendMessage = true,
            features = setOf(RemoteCapabilities.FEATURE_ATTACHMENT_UPLOAD_V1),
        )
        assertTrue(capsWithUpload.supportsAttachmentUpload)
        assertFalse(capsWithUpload.copy(features = emptySet()).supportsAttachmentUpload)
    }
}
