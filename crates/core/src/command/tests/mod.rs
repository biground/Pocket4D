use super::*;

mod agy;
mod codex;
mod context_phase2;
mod context_phase3;
mod delegation;
mod handoff;
mod peer;
mod pi;
mod prediction;
mod runtime;
mod stall_check;
mod v3_19_fork;
mod wo162_p4dpair2;
mod wo164_context_proposals;
mod wo175_agy_rules_isolation;
mod wo181_remote_parity;
mod wo192_async_schedule_wake;
mod wo195_remote_upload;
mod wo197_watch_notify;
mod wo202_remote_streaming;
mod wo206_live_catalog_refresh;
mod wo207_context_proposals_rpc;
mod wo208_thread_attachments_rpc;
mod wo209_pinned_outputs_rpc;
mod wo210_remote_thread_references;
mod wo211a_desktop_remote_p0_parity;
mod wo211b_desktop_remote_p1_parity;

fn wait_event(handle: &CoreHandle, guard: &mut EventSeqGuard) -> SequencedEvent {
    let ev = handle
        .recv_event_timeout(Duration::from_secs(3))
        .expect("expected sequenced event before timeout");
    guard
        .accept(ev)
        .expect("core runtime must emit strictly monotonic seq numbers")
}
