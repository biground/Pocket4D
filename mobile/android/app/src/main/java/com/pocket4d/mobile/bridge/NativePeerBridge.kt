package com.pocket4d.mobile.bridge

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
}
