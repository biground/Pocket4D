package com.pocket4d.mobile.bridge

import org.json.JSONObject

/**
 * Direct JNI entry point to Rust `mobile/peer-client` (`libp4d_mobile_peer_client.so`).
 *
 * Package, class, and method signature must match:
 * `Java_com_pocket4d_mobile_bridge_NativePeerBridge_nativeInvoke`
 *
 * All tagged `BridgeCommand` JSON envelopes (including `upload_attachment_begin`,
 * `upload_attachment_chunk`, `upload_attachment_commit`, and attachment-aware `send_message`)
 * flow through [nativeInvoke] so the JNI ABI remains strictly backward-compatible.
 */
object NativePeerBridge {
    init {
        System.loadLibrary("p4d_mobile_peer_client")
    }

    external fun nativeInvoke(commandJson: String): String?

    fun steerMessage(
        hostId: String,
        threadId: String,
        message: String,
        sharedWorkspaceId: String? = null,
    ): String? {
        val cmd = JSONObject()
            .put("cmd", "send_message")
            .put("host_id", hostId)
            .put("thread_id", threadId)
            .put("message", message)
            .put("steer", true)
        if (!sharedWorkspaceId.isNullOrBlank()) {
            cmd.put("shared_workspace_id", sharedWorkspaceId)
        }
        return nativeInvoke(cmd.toString())
    }

    fun listContextProposals(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String? = null,
    ): String? {
        val cmd = JSONObject()
            .put("cmd", "list_context_proposals")
            .put("host_id", hostId)
            .put("thread_id", threadId)
        if (!sharedWorkspaceId.isNullOrBlank()) {
            cmd.put("shared_workspace_id", sharedWorkspaceId)
        }
        return nativeInvoke(cmd.toString())
    }

    fun resolveContextProposal(
        hostId: String,
        threadId: String,
        proposalId: String,
        decision: JSONObject,
        sharedWorkspaceId: String? = null,
    ): String? {
        val cmd = JSONObject()
            .put("cmd", "resolve_context_proposal")
            .put("host_id", hostId)
            .put("thread_id", threadId)
            .put("proposal_id", proposalId)
            .put("decision", decision)
        if (!sharedWorkspaceId.isNullOrBlank()) {
            cmd.put("shared_workspace_id", sharedWorkspaceId)
        }
        return nativeInvoke(cmd.toString())
    }

    fun listPinnedOutputs(
        hostId: String,
        threadId: String,
        sharedWorkspaceId: String? = null,
    ): String? {
        val cmd = JSONObject()
            .put("cmd", "list_pinned_outputs")
            .put("host_id", hostId)
            .put("thread_id", threadId)
        if (!sharedWorkspaceId.isNullOrBlank()) {
            cmd.put("shared_workspace_id", sharedWorkspaceId)
        }
        return nativeInvoke(cmd.toString())
    }

    fun setPinnedOutput(
        hostId: String,
        threadId: String,
        action: JSONObject,
        sharedWorkspaceId: String? = null,
    ): String? {
        val cmd = JSONObject()
            .put("cmd", "set_pinned_output")
            .put("host_id", hostId)
            .put("thread_id", threadId)
            .put("action", action)
        if (!sharedWorkspaceId.isNullOrBlank()) {
            cmd.put("shared_workspace_id", sharedWorkspaceId)
        }
        return nativeInvoke(cmd.toString())
    }
}
