//! Native OS process telemetry, Windows Job Object managed process trees, and
//! local Harness binary discovery (M0-12 & M1-03).

pub mod discovery;
pub mod job;
pub mod lifecycle;
pub mod memory;

pub use discovery::{
    AcpBinarySource, AgyBinarySource, CodexBinarySource, DiscoveredAcpBinary, DiscoveredAgyBinary,
    DiscoveredCodexBinary, DiscoveredOpenCodeBinary, DiscoveredPiBinary, OpenCodeBinarySource,
    PiBinarySource, discover_acp_binary_for_harness, discover_acp_binary_for_harness_detailed,
    discover_agy_binary, discover_agy_binary_detailed, discover_cline_binary,
    discover_cline_binary_detailed, discover_codex_binary, discover_codex_binary_detailed,
    discover_kilo_binary, discover_kilo_binary_detailed, discover_omp_binary,
    discover_omp_binary_detailed, discover_opencode_binary, discover_opencode_binary_detailed,
    discover_pi_binary, discover_pi_binary_detailed, discover_qwen_binary,
    discover_qwen_binary_detailed,
};
pub use job::{JobError, ManagedProcessTree, ProcessJob};
pub use lifecycle::{
    BidirectionalProcessLink, CloseDecision, CloseRequest, ENV_P4D_PARENT_PID, ENV_SB_PARENT_PID,
    ENV_WORKBENCH_PARENT_PID, LifecycleError, LifecycleMode, ParentExitWatchdog, ParentWatchTarget,
    ProcessKernelHandle, WindowClosePolicy, arm_parent_exit_watchdog_from_env, is_process_alive,
    spawn_cancellable_process_watchdog, spawn_parent_exit_watchdog, terminate_process_by_pid,
    wait_pids_exited,
};
pub use memory::{
    MemorySampleError, ProcessMemorySample, ProcessTreeSampler, ProcessTreeTelemetry,
    sample_current_process_memory, sample_process_memory,
};
