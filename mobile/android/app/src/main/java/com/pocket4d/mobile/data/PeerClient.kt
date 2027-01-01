package com.pocket4d.mobile.data

import android.content.Context
import android.net.Uri
import android.os.Build
import android.provider.OpenableColumns
import android.util.Base64
import com.pocket4d.mobile.bridge.NativePeerBridge
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.security.MessageDigest
import java.util.UUID
import java.util.concurrent.atomic.AtomicReference
import kotlin.coroutines.coroutineContext

/**
 * Thread-safe coroutine wrapper around [NativePeerBridge].
 *
 * Every JNI invocation runs strictly on [Dispatchers.IO] to satisfy the Rust bridge's
 * non-main-thread blocking contract.
 */
object PeerClient {
    const val UPLOAD_CHUNK_SIZE_BYTES = 192 * 1024 // 196,608 bytes
    private const val UPLOAD_TEMP_DIR_NAME = "peer-upload-tmp"
    private val initMutex = Mutex()
    private val cleanupScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    @Volatile
    private var initializedIdentity: MobileIdentityInfo? = null

    suspend fun ensureInitialized(context: Context): MobileIdentityInfo {
        initializedIdentity?.let { return it }
        return initMutex.withLock {
            initializedIdentity?.let { return it }
            val peerDir = File(context.applicationContext.filesDir, "peer").apply { mkdirs() }
            val identity = init(peerDir.absolutePath)
            initializedIdentity = identity
            identity
        }
    }

    private fun invokeBlocking(command: JSONObject): JSONObject {
        val rawResponse = NativePeerBridge.nativeInvoke(command.toString())
            ?: throw PeerBridgeException("jni_null", "NativePeerBridge.nativeInvoke returned null")
        val envelope = runCatching { JSONObject(rawResponse) }.getOrElse {
            throw PeerBridgeException("invalid_json", "Bridge returned malformed JSON: ${it.message}")
        }
        if (!envelope.optBoolean("ok", false)) {
            throw PeerBridgeException(
                code = envelope.optString("error_code", "unknown_error"),
                message = envelope.optString("error_message", "Unknown native bridge error"),
            )
        }
        return envelope.optJSONObject("data") ?: JSONObject()
    }

    private suspend fun invoke(command: JSONObject): JSONObject = withContext(Dispatchers.IO) {
        invokeBlocking(command)
    }

    fun unsubscribeThreadFireAndForget(
        hostId: String,
        subscriptionId: Long,
        connectionEpoch: Long? = null,
    ) {
        if (subscriptionId <= 0L) return
        cleanupScope.launch {
            runCatching {
                val cmd = JSONObject()
                    .put("cmd", "unsubscribe_thread")
                    .put("host_id", hostId)
                    .put("subscription_id", subscriptionId)
                if (connectionEpoch != null && connectionEpoch > 0L) {
                    cmd.put("connection_epoch", connectionEpoch)
                }
                invokeBlocking(cmd)
            }
        }
    }

    fun unsubscribeThreadIndexFireAndForget(
        hostId: String,
        subscriptionId: Long,
        connectionEpoch: Long? = null,
    ) {
        if (subscriptionId <= 0L) return
        cleanupScope.launch {
            runCatching {
                val cmd = JSONObject()
                    .put("cmd", "unsubscribe_thread_index")
                    .put("host_id", hostId)
                    .put("subscription_id", subscriptionId)
                if (connectionEpoch != null && connectionEpoch > 0L) {
                    cmd.put("connection_epoch", connectionEpoch)
                }
                invokeBlocking(cmd)
            }
        }
    }

    suspend fun init(dataDir: String): MobileIdentityInfo {
        val data = invoke(JSONObject().put("cmd", "init").put("data_dir", dataDir))
        return ModelParsers.parseIdentity(data)
    }

    suspend fun previewInvite(code: String): InvitePreview {
        val data = invoke(JSONObject().put("cmd", "preview_invite").put("code", code.trim()))
        return ModelParsers.parseInvitePreview(data)
    }

    suspend fun enrollInvite(
        code: String,
        deviceName: String = "${Build.MANUFACTURER} ${Build.MODEL}".trim().ifBlank { "Android" },
    ): PairedHostRecord {
        val data = invoke(
            JSONObject()
                .put("cmd", "enroll_invite")
                .put("code", code.trim())
                .put("device_name", deviceName)
        )
        return PairedHostRecord.fromJson(data)
    }

    suspend fun connectHost(host: PairedHostRecord): HostConnectionStatus {
        val data = invoke(
            JSONObject()
                .put("cmd", "connect_host")
                .put("host", host.toJson())
        )
        return ModelParsers.parseHostStatus(data)
    }

    suspend fun disconnectHost(hostId: String): HostConnectionStatus {
        val data = invoke(
            JSONObject()
                .put("cmd", "disconnect_host")
                .put("host_id", hostId)
        )
        return ModelParsers.parseHostStatus(data)
    }

    suspend fun hostConnectionStatus(hostId: String): HostConnectionStatus {
        val data = invoke(
            JSONObject()
                .put("cmd", "host_connection_status")
                .put("host_id", hostId)
        )
        return ModelParsers.parseHostStatus(data)
    }

    suspend fun listSharedWorkspaces(hostId: String): List<RemoteSharedWorkspaceInfo> {
        val data = invoke(
            JSONObject()
                .put("cmd", "list_shared_workspaces")
                .put("host_id", hostId)
        )
        return ModelParsers.parseWorkspaces(data)
    }

    suspend fun getCapabilities(
        hostId: String,
        sharedWorkspaceId: String? = null,
        refresh: Boolean = false,
    ): RemoteCapabilities {
        val cmd = JSONObject()
            .put("cmd", "get_capabilities")
            .put("host_id", hostId)
        if (!sharedWorkspaceId.isNullOrBlank()) {
            cmd.put("shared_workspace_id", sharedWorkspaceId)
        }
        if (refresh) {
            cmd.put("refresh", true)
        }
        return ModelParsers.parseCapabilities(invoke(cmd))
    }

    suspend fun listThreads(
        hostId: String,
        sharedWorkspaceId: String? = null,
        search: String? = null,
        cursor: String? = null,
        limit: Int? = 50,
        topLevelOnly: Boolean? = null,
    ): ListThreadsResult {
        val cmd = JSONObject()
            .put("cmd", "list_threads")
            .put("host_id", hostId)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        if (!search.isNullOrBlank()) cmd.put("search", search)
        if (!cursor.isNullOrBlank()) cmd.put("cursor", cursor)
        if (limit != null) cmd.put("limit", limit)
        if (topLevelOnly != null) cmd.put("top_level_only", topLevelOnly)
        return ModelParsers.parseListThreads(invoke(cmd))
    }

    suspend fun listThreadIndex(
        hostId: String,
        view: ThreadIndexView,
        sharedWorkspaceId: String? = null,
        parentThreadId: String? = null,
        search: String? = null,
        originGroup: ThreadOriginGroup? = null,
        status: ThreadStatusFilter? = null,
        harness: String? = null,
        cursor: String? = null,
        limit: Int? = 50,
        pendingCursor: String? = null,
    ): ListThreadIndexResult {
        val cmd = JSONObject()
            .put("cmd", "list_thread_index")
            .put("host_id", hostId)
            .put("view", view.wire)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        if (!parentThreadId.isNullOrBlank()) cmd.put("parent_thread_id", parentThreadId)
        if (!search.isNullOrBlank()) cmd.put("search", search)
        if (originGroup != null) cmd.put("origin_group", originGroup.wire)
        if (status != null) cmd.put("status", status.wire)
        if (!harness.isNullOrBlank()) cmd.put("harness", harness)
        if (!cursor.isNullOrBlank()) cmd.put("cursor", cursor)
        if (limit != null) cmd.put("limit", limit)
        if (!pendingCursor.isNullOrBlank()) cmd.put("pending_cursor", pendingCursor)
        return ModelParsers.parseListThreadIndex(invoke(cmd))
    }

    suspend fun getThreadPath(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String? = null,
    ): GetThreadPathResult {
        val cmd = JSONObject()
            .put("cmd", "get_thread_path")
            .put("host_id", hostId)
            .put("thread_id", threadId)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        return ModelParsers.parseThreadPath(invoke(cmd))
    }

    /**
     * Cancellable atomic-handoff index subscription (`P1-R3-03`):
     * Publishes the created subscription into [createdRef] on the IO thread BEFORE returning
     * across `withContext` so coroutine cancellation during or right after blocking JNI NEVER
     * leaks a registered index subscription.
     */
    suspend fun subscribeThreadIndex(
        hostId: String,
        createdRef: AtomicReference<SubscribeThreadIndexResult?>? = null,
    ): SubscribeThreadIndexResult = withContext(Dispatchers.IO) {
        val cmd = JSONObject()
            .put("cmd", "subscribe_thread_index")
            .put("host_id", hostId)
        val result = ModelParsers.parseSubscribeThreadIndex(invokeBlocking(cmd))
        if (!coroutineContext.isActive) {
            if (result.subscriptionId > 0L) {
                unsubscribeThreadIndexFireAndForget(hostId, result.subscriptionId, result.connectionEpoch)
            }
            throw CancellationException("subscribe_thread_index cancelled during JNI handoff")
        }
        createdRef?.set(result)
        if (!coroutineContext.isActive) {
            val orphan = createdRef?.getAndSet(null) ?: result
            if (orphan.subscriptionId > 0L) {
                unsubscribeThreadIndexFireAndForget(hostId, orphan.subscriptionId, orphan.connectionEpoch)
            }
            throw CancellationException("subscribe_thread_index cancelled during JNI handoff")
        }
        result
    }

    suspend fun unsubscribeThreadIndex(
        hostId: String,
        subscriptionId: Long,
        connectionEpoch: Long? = null,
    ): Boolean {
        val cmd = JSONObject()
            .put("cmd", "unsubscribe_thread_index")
            .put("host_id", hostId)
            .put("subscription_id", subscriptionId)
        if (connectionEpoch != null && connectionEpoch > 0L) {
            cmd.put("connection_epoch", connectionEpoch)
        }
        val data = invoke(cmd)
        return data.optBoolean("unsubscribed", false)
    }

    /**
     * Cancellable atomic-handoff thread subscription (`P1-R3-03`):
     * Guarantees every subscription created on the blocking JNI thread is either claimed via
     * [createdRef] by the active caller OR immediately unsubscribed via
     * [unsubscribeThreadFireAndForget] if the coroutine was cancelled mid-call.
     */
    suspend fun subscribeThread(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String? = null,
        afterSeq: Long? = null,
        tailLimit: Int? = 60,
        createdRef: AtomicReference<SubscribeThreadResult?>? = null,
    ): SubscribeThreadResult = withContext(Dispatchers.IO) {
        val cmd = JSONObject()
            .put("cmd", "subscribe_thread")
            .put("host_id", hostId)
            .put("thread_id", threadId)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        if (afterSeq != null) cmd.put("after_seq", afterSeq)
        if (tailLimit != null) cmd.put("tail_limit", tailLimit)
        val result = ModelParsers.parseSubscribeThread(invokeBlocking(cmd))
        if (!coroutineContext.isActive) {
            if (result.subscriptionId > 0L) {
                unsubscribeThreadFireAndForget(hostId, result.subscriptionId, result.connectionEpoch)
            }
            throw CancellationException("subscribe_thread cancelled during JNI handoff")
        }
        createdRef?.set(result)
        if (!coroutineContext.isActive) {
            val orphan = createdRef?.getAndSet(null) ?: result
            if (orphan.subscriptionId > 0L) {
                unsubscribeThreadFireAndForget(hostId, orphan.subscriptionId, orphan.connectionEpoch)
            }
            throw CancellationException("subscribe_thread cancelled during JNI handoff")
        }
        result
    }

    suspend fun unsubscribeThread(
        hostId: String,
        subscriptionId: Long,
        connectionEpoch: Long? = null,
    ): Boolean {
        val cmd = JSONObject()
            .put("cmd", "unsubscribe_thread")
            .put("host_id", hostId)
            .put("subscription_id", subscriptionId)
        if (connectionEpoch != null && connectionEpoch > 0L) {
            cmd.put("connection_epoch", connectionEpoch)
        }
        val data = invoke(cmd)
        return data.optBoolean("unsubscribed", false)
    }

    suspend fun loadTranscriptSnapshot(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String? = null,
        beforeSeq: Long? = null,
        afterSeq: Long? = null,
        limit: Int? = 40,
        ackSubscriptionId: Long? = null,
        connectionEpoch: Long? = null,
    ): TranscriptPage {
        val cmd = JSONObject()
            .put("cmd", "load_transcript_snapshot")
            .put("host_id", hostId)
            .put("thread_id", threadId)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        if (beforeSeq != null) cmd.put("before_seq", beforeSeq)
        if (afterSeq != null) cmd.put("after_seq", afterSeq)
        if (limit != null) cmd.put("limit", limit)
        if (ackSubscriptionId != null && ackSubscriptionId > 0L) {
            cmd.put("ack_subscription_id", ackSubscriptionId)
        }
        if (connectionEpoch != null && connectionEpoch > 0L) {
            cmd.put("connection_epoch", connectionEpoch)
        }
        return ModelParsers.parseTranscriptPage(invoke(cmd))
    }

    suspend fun sendMessage(
        hostId: String,
        threadId: String,
        message: String,
        sharedWorkspaceId: String? = null,
        steer: Boolean = false,
        imageAttachments: List<RemoteImageAttachment> = emptyList(),
        fileAttachments: List<RemoteFilePathAttachment> = emptyList(),
    ): JSONObject {
        val cmd = JSONObject()
            .put("cmd", "send_message")
            .put("host_id", hostId)
            .put("thread_id", threadId)
            .put("message", message)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        if (steer) cmd.put("steer", true)
        if (imageAttachments.isNotEmpty()) {
            val arr = JSONArray()
            imageAttachments.forEach { arr.put(it.toJson()) }
            cmd.put("image_attachments", arr)
        }
        if (fileAttachments.isNotEmpty()) {
            val arr = JSONArray()
            fileAttachments.forEach { arr.put(it.toJson()) }
            cmd.put("file_attachments", arr)
        }
        return invoke(cmd)
    }

    suspend fun steerMessage(
        hostId: String,
        threadId: String,
        message: String,
        sharedWorkspaceId: String? = null,
        imageAttachments: List<RemoteImageAttachment> = emptyList(),
        fileAttachments: List<RemoteFilePathAttachment> = emptyList(),
    ): JSONObject = sendMessage(
        hostId = hostId,
        threadId = threadId,
        message = message,
        sharedWorkspaceId = sharedWorkspaceId,
        steer = true,
        imageAttachments = imageAttachments,
        fileAttachments = fileAttachments,
    )

    suspend fun uploadAttachmentBegin(
        hostId: String,
        sharedWorkspaceId: String,
        purpose: RemoteUploadPurpose,
        fileName: String,
        mimeType: String? = null,
        totalBytes: Long,
    ): UploadAttachmentBeginResult {
        val cmd = JSONObject()
            .put("cmd", "upload_attachment_begin")
            .put("host_id", hostId)
            .put("shared_workspace_id", sharedWorkspaceId)
            .put("purpose", purpose.wire)
            .put("file_name", fileName)
            .put("total_bytes", totalBytes)
        if (!mimeType.isNullOrBlank()) cmd.put("mime_type", mimeType)
        return ModelParsers.parseUploadAttachmentBegin(invoke(cmd))
    }

    suspend fun uploadAttachmentChunk(
        hostId: String,
        sharedWorkspaceId: String,
        uploadId: String,
        offset: Long,
        dataBase64: String,
    ): UploadAttachmentChunkResult {
        val cmd = JSONObject()
            .put("cmd", "upload_attachment_chunk")
            .put("host_id", hostId)
            .put("shared_workspace_id", sharedWorkspaceId)
            .put("upload_id", uploadId)
            .put("offset", offset)
            .put("data_base64", dataBase64)
        return ModelParsers.parseUploadAttachmentChunk(invoke(cmd))
    }

    suspend fun uploadAttachmentCommit(
        hostId: String,
        sharedWorkspaceId: String,
        uploadId: String,
        expectedSha256: String,
    ): UploadAttachmentCommitResult {
        val cmd = JSONObject()
            .put("cmd", "upload_attachment_commit")
            .put("host_id", hostId)
            .put("shared_workspace_id", sharedWorkspaceId)
            .put("upload_id", uploadId)
            .put("expected_sha256", expectedSha256)
        return ModelParsers.parseUploadAttachmentCommit(invoke(cmd))
    }

    /**
     * Reads a local Android [Uri] via [android.content.ContentResolver] in bounded 192 KiB chunks,
     * validates the 8 MiB (image) / 16 MiB (file) cap upfront, streams chunks over Peer RPC,
     * computes SHA-256, and commits on the remote desktop host (`WO-195`).
     */
    suspend fun uploadAttachment(
        context: Context,
        hostId: String,
        sharedWorkspaceId: String,
        uri: Uri,
        purpose: RemoteUploadPurpose,
        onMetadata: (displayName: String, mimeType: String?, byteLen: Long) -> Unit = { _, _, _ -> },
        onProgress: (uploadedBytes: Long, totalBytes: Long) -> Unit = { _, _ -> },
    ): UploadAttachmentCommitResult = withContext(Dispatchers.IO) {
        val resolver = context.applicationContext.contentResolver
        var displayName: String? = null
        var queriedSize: Long? = null
        runCatching {
            resolver.query(
                uri,
                arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
                null,
                null,
                null,
            )?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val nameIdx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (nameIdx >= 0 && !cursor.isNull(nameIdx)) {
                        displayName = cursor.getString(nameIdx)?.trim()?.takeIf { it.isNotEmpty() }
                    }
                    val sizeIdx = cursor.getColumnIndex(OpenableColumns.SIZE)
                    if (sizeIdx >= 0 && !cursor.isNull(sizeIdx)) {
                        val sz = cursor.getLong(sizeIdx)
                        if (sz >= 0L) queriedSize = sz
                    }
                }
            }
        }
        val mimeType = runCatching { resolver.getType(uri) }.getOrNull()?.trim()?.takeIf { it.isNotEmpty() }
        val fallbackName = if (purpose == RemoteUploadPurpose.IMAGE) "image.jpg" else "upload.bin"
        val resolvedName = displayName
            ?: uri.lastPathSegment?.substringAfterLast('/')?.trim()?.takeIf { it.isNotEmpty() }
            ?: fallbackName

        if (queriedSize != null) {
            onMetadata(resolvedName, mimeType, queriedSize!!)
            validateUploadByteSize(purpose, queriedSize!!, resolvedName)?.let { errMsg ->
                throw PeerBridgeException(
                    if (queriedSize!! > purpose.maxBytes) "file_too_large" else "invalid_payload",
                    errMsg,
                )
            }
        } else {
            onMetadata(resolvedName, mimeType, 0L)
        }

        // Stage locally into a bounded temporary file so we never hold 16 MiB in JVM heap and
        // always know the exact stream byte count even when SAF providers omit OpenableColumns.SIZE.
        val tempDir = File(context.applicationContext.cacheDir, UPLOAD_TEMP_DIR_NAME).apply { mkdirs() }
        val stagedFile = File(tempDir, "${UUID.randomUUID()}.upload")
        try {
            var totalBytes = 0L
            val copyBuf = ByteArray(64 * 1024)
            val input = resolver.openInputStream(uri)
                ?: throw PeerBridgeException("io_error", "无法读取所选${purpose.label}「$resolvedName」")
            input.use { src ->
                FileOutputStream(stagedFile).use { dst ->
                    while (true) {
                        coroutineContext.ensureActive()
                        val read = src.read(copyBuf)
                        if (read < 0) break
                        if (read == 0) continue
                        totalBytes += read.toLong()
                        if (totalBytes > purpose.maxBytes) {
                            val capLabel = if (purpose == RemoteUploadPurpose.IMAGE) "8 MiB" else "16 MiB"
                            throw PeerBridgeException(
                                "file_too_large",
                                "${purpose.label}「$resolvedName」超过 $capLabel 上限",
                            )
                        }
                        dst.write(copyBuf, 0, read)
                    }
                    dst.flush()
                }
            }

            validateUploadByteSize(purpose, totalBytes, resolvedName)?.let { errMsg ->
                throw PeerBridgeException(
                    if (totalBytes > purpose.maxBytes) "file_too_large" else "invalid_payload",
                    errMsg,
                )
            }
            onMetadata(resolvedName, mimeType, totalBytes)
            onProgress(0L, totalBytes)

            coroutineContext.ensureActive()
            val begin = uploadAttachmentBegin(
                hostId = hostId,
                sharedWorkspaceId = sharedWorkspaceId,
                purpose = purpose,
                fileName = resolvedName,
                mimeType = mimeType,
                totalBytes = totalBytes,
            )

            val effectiveChunkSize = minOf(UPLOAD_CHUNK_SIZE_BYTES, begin.maxChunkBytes)
                .coerceIn(1, UPLOAD_CHUNK_SIZE_BYTES)
            val chunkBuf = ByteArray(effectiveChunkSize)
            val digest = MessageDigest.getInstance("SHA-256")
            var offset = 0L

            FileInputStream(stagedFile).use { fis ->
                while (offset < totalBytes) {
                    coroutineContext.ensureActive()
                    var filled = 0
                    while (filled < chunkBuf.size) {
                        val r = fis.read(chunkBuf, filled, chunkBuf.size - filled)
                        if (r <= 0) break
                        filled += r
                    }
                    if (filled <= 0) break
                    digest.update(chunkBuf, 0, filled)
                    val encoded = Base64.encodeToString(chunkBuf, 0, filled, Base64.NO_WRAP)
                    val chunkResp = uploadAttachmentChunk(
                        hostId = hostId,
                        sharedWorkspaceId = sharedWorkspaceId,
                        uploadId = begin.uploadId,
                        offset = offset,
                        dataBase64 = encoded,
                    )
                    coroutineContext.ensureActive()
                    offset += filled.toLong()
                    onProgress(chunkResp.receivedBytes.coerceAtMost(totalBytes), totalBytes)
                }
            }

            coroutineContext.ensureActive()
            val sha256Hex = digest.digest().joinToString("") { "%02x".format(it) }
            val committed = uploadAttachmentCommit(
                hostId = hostId,
                sharedWorkspaceId = sharedWorkspaceId,
                uploadId = begin.uploadId,
                expectedSha256 = sha256Hex,
            )
            onProgress(totalBytes, totalBytes)
            committed
        } finally {
            runCatching { stagedFile.delete() }
        }
    }

    suspend fun stopThread(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String? = null,
        reason: String? = "Stopped from Android",
    ): JSONObject {
        val cmd = JSONObject()
            .put("cmd", "stop_thread")
            .put("host_id", hostId)
            .put("thread_id", threadId)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        if (!reason.isNullOrBlank()) cmd.put("reason", reason)
        return invoke(cmd)
    }

    suspend fun createThread(
        hostId: String,
        sharedWorkspaceId: String,
        harness: String,
        firstPrompt: String,
        modelId: String? = null,
        thinkingLevel: String? = null,
        creationIntent: String? = null,
    ): RemoteCreateThreadResult {
        val cmd = JSONObject()
            .put("cmd", "create_thread")
            .put("host_id", hostId)
            .put("shared_workspace_id", sharedWorkspaceId)
            .put("harness", harness)
            .put("first_prompt", firstPrompt)
        if (!modelId.isNullOrBlank()) cmd.put("model_id", modelId)
        if (!thinkingLevel.isNullOrBlank()) cmd.put("thinking_level", thinkingLevel)
        if (!creationIntent.isNullOrBlank()) cmd.put("creation_intent", creationIntent)
        return ModelParsers.parseCreateThread(invoke(cmd))
    }

    suspend fun updateThreadConfig(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String? = null,
        modelId: String? = null,
        thinkingLevel: String? = null,
    ): RemoteUpdateThreadConfigResult {
        val cmd = JSONObject()
            .put("cmd", "update_thread_config")
            .put("host_id", hostId)
            .put("thread_id", threadId)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        if (!modelId.isNullOrBlank()) cmd.put("model_id", modelId)
        if (!thinkingLevel.isNullOrBlank()) cmd.put("thinking_level", thinkingLevel)
        return ModelParsers.parseUpdateThreadConfig(invoke(cmd))
    }

    suspend fun resolveApproval(
        hostId: String,
        threadId: String,
        interactionId: String,
        approved: Boolean,
        note: String? = null,
        sharedWorkspaceId: String? = null,
    ): RemoteResolveInteractionResult {
        val resolution = JSONObject()
            .put("kind", "approval")
            .put("approved", approved)
            .put("note", note ?: JSONObject.NULL)
        return resolveInteraction(hostId, threadId, interactionId, resolution, sharedWorkspaceId)
    }

    suspend fun resolveQuestion(
        hostId: String,
        threadId: String,
        interactionId: String,
        selectedOptions: List<String>,
        freeText: String? = null,
        cancel: Boolean = false,
        sharedWorkspaceId: String? = null,
    ): RemoteResolveInteractionResult {
        val resolution = JSONObject()
            .put("kind", "question")
            .put("selected_options", JSONArray(selectedOptions))
            .put("free_text", freeText?.takeIf { it.isNotBlank() } ?: JSONObject.NULL)
            .put("cancel", cancel)
        return resolveInteraction(hostId, threadId, interactionId, resolution, sharedWorkspaceId)
    }

    suspend fun resolveMultiQuestion(
        hostId: String,
        threadId: String,
        interactionId: String,
        answers: List<Triple<String, List<String>, String?>>,
        cancel: Boolean = false,
        sharedWorkspaceId: String? = null,
    ): RemoteResolveInteractionResult {
        val arr = JSONArray()
        answers.forEach { (promptId, opts, freeText) ->
            arr.put(
                JSONObject()
                    .put("prompt_id", promptId)
                    .put("selected_options", JSONArray(opts))
                    .put("free_text", freeText?.takeIf { it.isNotBlank() } ?: JSONObject.NULL)
            )
        }
        val resolution = JSONObject()
            .put("kind", "multi_question")
            .put("answers", arr)
            .put("cancel", cancel)
        return resolveInteraction(hostId, threadId, interactionId, resolution, sharedWorkspaceId)
    }

    suspend fun resolveInteraction(
        hostId: String,
        threadId: String,
        interactionId: String,
        resolutionJson: JSONObject,
        sharedWorkspaceId: String? = null,
    ): RemoteResolveInteractionResult {
        val cmd = JSONObject()
            .put("cmd", "resolve_interaction")
            .put("host_id", hostId)
            .put("thread_id", threadId)
            .put("interaction_id", interactionId)
            .put("resolution_json", resolutionJson)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        return ModelParsers.parseResolveInteraction(invoke(cmd))
    }

    suspend fun listContextProposals(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String? = null,
    ): RemoteListContextProposalsResult {
        val cmd = JSONObject()
            .put("cmd", "list_context_proposals")
            .put("host_id", hostId)
            .put("thread_id", threadId)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        return ModelParsers.parseListContextProposals(invoke(cmd))
    }

    suspend fun resolveContextProposal(
        hostId: String,
        threadId: String,
        proposalId: String,
        decisionJson: JSONObject,
        sharedWorkspaceId: String? = null,
    ): RemoteResolveContextProposalResult {
        val cmd = JSONObject()
            .put("cmd", "resolve_context_proposal")
            .put("host_id", hostId)
            .put("thread_id", threadId)
            .put("proposal_id", proposalId)
            .put("decision", decisionJson)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        return ModelParsers.parseResolveContextProposal(invoke(cmd))
    }

    suspend fun resolveContextProposalApproveFact(
        hostId: String,
        threadId: String,
        proposalId: String,
        scope: ContextFactScope,
        topicKey: String,
        factKind: ContextFactKind,
        content: String,
        sharedWorkspaceId: String? = null,
    ): RemoteResolveContextProposalResult {
        val decision = JSONObject()
            .put("kind", "approve_fact")
            .put("scope", scope.wire)
            .put("topic_key", topicKey)
            .put("fact_kind", factKind.wire)
            .put("content", content)
        return resolveContextProposal(hostId, threadId, proposalId, decision, sharedWorkspaceId)
    }

    suspend fun resolveContextProposalApproveCredentialGuide(
        hostId: String,
        threadId: String,
        proposalId: String,
        alias: String,
        purpose: String,
        allowedActions: List<String>,
        usageHint: String,
        requireApproval: Boolean,
        sharedWorkspaceId: String? = null,
    ): RemoteResolveContextProposalResult {
        val decision = JSONObject()
            .put("kind", "approve_credential_guide")
            .put("alias", alias)
            .put("purpose", purpose)
            .put("allowed_actions", JSONArray(allowedActions))
            .put("usage_hint", usageHint)
            .put("require_approval", requireApproval)
        return resolveContextProposal(hostId, threadId, proposalId, decision, sharedWorkspaceId)
    }

    suspend fun resolveContextProposalIgnore(
        hostId: String,
        threadId: String,
        proposalId: String,
        sharedWorkspaceId: String? = null,
    ): RemoteResolveContextProposalResult {
        val decision = JSONObject().put("kind", "ignore")
        return resolveContextProposal(hostId, threadId, proposalId, decision, sharedWorkspaceId)
    }

    suspend fun listPinnedOutputs(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String? = null,
    ): RemotePinnedOutputsResult {
        val cmd = JSONObject()
            .put("cmd", "list_pinned_outputs")
            .put("host_id", hostId)
            .put("thread_id", threadId)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        return ModelParsers.parsePinnedOutputsResult(invoke(cmd))
    }

    suspend fun setPinnedOutput(
        hostId: String,
        threadId: String,
        actionJson: JSONObject,
        sharedWorkspaceId: String? = null,
    ): RemotePinnedOutputsResult {
        val cmd = JSONObject()
            .put("cmd", "set_pinned_output")
            .put("host_id", hostId)
            .put("thread_id", threadId)
            .put("action", actionJson)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        return ModelParsers.parsePinnedOutputsResult(invoke(cmd))
    }

    suspend fun pinOutput(
        hostId: String,
        threadId: String,
        itemId: String,
        itemSeq: Long,
        previewText: String,
        sharedWorkspaceId: String? = null,
    ): RemotePinnedOutputsResult {
        val action = JSONObject()
            .put("kind", "pin")
            .put("item_id", itemId)
            .put("item_seq", itemSeq)
            .put("preview_text", previewText)
        return setPinnedOutput(hostId, threadId, action, sharedWorkspaceId)
    }

    suspend fun unpinOutput(
        hostId: String,
        threadId: String,
        itemId: String,
        sharedWorkspaceId: String? = null,
    ): RemotePinnedOutputsResult {
        val action = JSONObject()
            .put("kind", "unpin")
            .put("item_id", itemId)
        return setPinnedOutput(hostId, threadId, action, sharedWorkspaceId)
    }

    suspend fun clearPinnedOutputs(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String? = null,
    ): RemotePinnedOutputsResult {
        val action = JSONObject().put("kind", "clear")
        return setPinnedOutput(hostId, threadId, action, sharedWorkspaceId)
    }

    suspend fun listDir(
        hostId: String,
        sharedWorkspaceId: String,
        relPath: String? = null,
        limit: Int? = 200,
    ): RemoteListDirResult {
        val cmd = JSONObject()
            .put("cmd", "list_dir")
            .put("host_id", hostId)
            .put("shared_workspace_id", sharedWorkspaceId)
        if (!relPath.isNullOrBlank()) cmd.put("rel_path", relPath)
        if (limit != null) cmd.put("limit", limit)
        return ModelParsers.parseListDir(invoke(cmd))
    }

    suspend fun readFile(
        hostId: String,
        sharedWorkspaceId: String,
        relPath: String,
        maxBytes: Int? = 128 * 1024,
    ): RemoteReadFileResult {
        val cmd = JSONObject()
            .put("cmd", "read_file")
            .put("host_id", hostId)
            .put("shared_workspace_id", sharedWorkspaceId)
            .put("rel_path", relPath)
        if (maxBytes != null) cmd.put("max_bytes", maxBytes)
        return ModelParsers.parseReadFile(invoke(cmd))
    }

    suspend fun readFileBytes(
        hostId: String,
        sharedWorkspaceId: String,
        relPath: String,
        offset: Long,
        length: Int? = 192 * 1024,
        expectedRevision: String? = null,
    ): RemoteReadFileBytesChunk {
        val cmd = JSONObject()
            .put("cmd", "read_file_bytes")
            .put("host_id", hostId)
            .put("shared_workspace_id", sharedWorkspaceId)
            .put("rel_path", relPath)
            .put("offset", offset)
        if (length != null) cmd.put("length", length)
        if (!expectedRevision.isNullOrBlank()) cmd.put("expected_revision", expectedRevision)
        return ModelParsers.parseReadFileBytesChunk(invoke(cmd))
    }

    suspend fun listChanges(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String? = null,
    ): RemoteListChangesResult {
        val cmd = JSONObject()
            .put("cmd", "list_changes")
            .put("host_id", hostId)
            .put("thread_id", threadId)
        if (!sharedWorkspaceId.isNullOrBlank()) cmd.put("shared_workspace_id", sharedWorkspaceId)
        return ModelParsers.parseListChanges(invoke(cmd))
    }

    suspend fun pollEvents(timeoutMs: Long = 5_000L): List<MobileBridgeEvent> {
        val data = invoke(
            JSONObject()
                .put("cmd", "poll_events")
                .put("timeout_ms", timeoutMs)
        )
        return ModelParsers.parsePollEvents(data)
    }
}
