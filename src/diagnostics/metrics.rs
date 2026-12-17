use serde::Serialize;
use std::time::{Duration, Instant};

/// Monotonic timestamps recorded across the 10-stage VCA execution pipeline.
#[derive(Debug, Clone)]
pub struct StageTimestamps {
    pub ptt_release_at: Option<Instant>,
    pub audio_finalized_at: Option<Instant>,
    pub transcription_done_at: Option<Instant>,
    pub intent_resolved_at: Instant,
    pub validation_done_at: Option<Instant>,
    pub tool_dispatched_at: Option<Instant>,
    pub native_api_returned_at: Option<Instant>,
    pub app_ready_at: Option<Instant>,
    pub completed_at: Option<Instant>,
}

impl StageTimestamps {
    /// Creates a new trace anchored at intent resolution (`Stage 4`).
    pub fn at_intent_resolved() -> Self {
        Self {
            ptt_release_at: None,
            audio_finalized_at: None,
            transcription_done_at: None,
            intent_resolved_at: Instant::now(),
            validation_done_at: None,
            tool_dispatched_at: None,
            native_api_returned_at: None,
            app_ready_at: None,
            completed_at: None,
        }
    }

    /// Computes clean millisecond breakdowns separating dispatch from app readiness.
    pub fn breakdown(&self) -> ActionLatencyBreakdown {
        let end = self.completed_at.unwrap_or(self.intent_resolved_at);
        ActionLatencyBreakdown {
            intent_to_validation_ms: delta_ms(self.intent_resolved_at, self.validation_done_at),
            validation_to_dispatch_ms: self
                .validation_done_at
                .and_then(|v| delta_ms(v, self.tool_dispatched_at)),
            dispatch_to_native_api_ms: self
                .tool_dispatched_at
                .and_then(|d| delta_ms(d, self.native_api_returned_at)),
            intent_to_native_dispatch_ms: delta_ms(
                self.intent_resolved_at,
                self.native_api_returned_at.or(self.tool_dispatched_at),
            ),
            app_readiness_ms: self
                .native_api_returned_at
                .or(self.tool_dispatched_at)
                .and_then(|s| delta_ms(s, self.app_ready_at)),
            end_to_end_ms: duration_to_ms(end.saturating_duration_since(self.intent_resolved_at)),
        }
    }
}

fn delta_ms(start: Instant, end: Option<Instant>) -> Option<f64> {
    end.map(|e| duration_to_ms(e.saturating_duration_since(start)))
}

fn duration_to_ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// Serializable per-action latency breakdown in milliseconds.
#[derive(Debug, Clone, Serialize, Default)]
pub struct ActionLatencyBreakdown {
    pub intent_to_validation_ms: Option<f64>,
    pub validation_to_dispatch_ms: Option<f64>,
    pub dispatch_to_native_api_ms: Option<f64>,
    /// Key 200-300 ms SLA metric: resolved intent through native OS dispatch call.
    pub intent_to_native_dispatch_ms: Option<f64>,
    pub app_readiness_ms: Option<f64>,
    pub end_to_end_ms: f64,
}

/// Complete end-to-end latency telemetry for a single push-to-talk voice turn.
#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct VoiceTurnTelemetry {
    pub ptt_to_audio_start_ms: Option<f64>,
    pub audio_drain_ms: f64,
    pub resample_ms: f64,
    pub vad_ms: f64,
    pub stt_inference_ms: f64,
    pub speech_end_to_transcript_ms: f64,
    pub transcript_to_action_ms: f64,
    pub speech_end_to_first_response_ms: f64,
    pub unresolved: bool,
}

impl VoiceTurnTelemetry {
    pub fn format_compact(&self) -> String {
        let ptt = self
            .ptt_to_audio_start_ms
            .map(|v| format!("{v:.1}ms"))
            .unwrap_or_else(|| "n/a".to_string());
        format!(
            "ptt->audio={} | speech_end->stt={:.1}ms (drain={:.1}ms, resamp={:.1}ms, vad={:.1}ms, stt={:.1}ms) | stt->action={:.1}ms | speech_end->resp={:.1}ms{}",
            ptt,
            self.speech_end_to_transcript_ms,
            self.audio_drain_ms,
            self.resample_ms,
            self.vad_ms,
            self.stt_inference_ms,
            self.transcript_to_action_ms,
            self.speech_end_to_first_response_ms,
            if self.unresolved { " [unresolved]" } else { "" },
        )
    }
}

/// Session-level voice interaction counters and most recent latency measurements.
#[derive(Debug, Clone, Serialize, PartialEq, Default)]
pub struct VoiceSessionTelemetry {
    pub turn_seq: u64,
    pub press_count: u64,
    pub executed_count: u64,
    pub unresolved_count: u64,
    pub no_speech_count: u64,
    pub missed_activation_count: u64,
    pub recognition_error_count: u64,
    pub cancelled_count: u64,
    pub last_press_to_audio_start_ms: Option<f64>,
    pub last_cancel_latency_ms: Option<f64>,
    pub last_turn: Option<VoiceTurnTelemetry>,
}

impl VoiceSessionTelemetry {
    pub fn record_turn(&mut self, turn: VoiceTurnTelemetry) {
        self.turn_seq = self.turn_seq.saturating_add(1);
        if turn.unresolved {
            self.unresolved_count = self.unresolved_count.saturating_add(1);
        } else {
            self.executed_count = self.executed_count.saturating_add(1);
        }
        self.last_turn = Some(turn);
    }
}

/// Summary distribution metrics (in milliseconds) for benchmark reporting.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct LatencyStats {
    pub count: usize,
    pub min_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub mean_ms: f64,
}

/// Computes `min`, `p50`, `p95`, `max`, and `mean` from raw millisecond samples.
pub fn compute_stats_ms(samples: &[f64]) -> Option<LatencyStats> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let count = sorted.len();
    let sum: f64 = sorted.iter().sum();

    Some(LatencyStats {
        count,
        min_ms: sorted[0],
        p50_ms: percentile(&sorted, 0.50),
        p95_ms: percentile(&sorted, 0.95),
        max_ms: sorted[count - 1],
        mean_ms: sum / (count as f64),
    })
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    let idx = ((sorted.len() - 1) as f64 * q).ceil() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Snapshot of VCA's own process memory usage.
#[derive(Debug, Clone, Serialize, Default)]
pub struct ProcessMemoryMetrics {
    pub working_set_mb: f64,
    pub private_bytes_mb: f64,
}

/// Queries current process memory via Win32 `GetProcessMemoryInfo`.
#[cfg(target_os = "windows")]
pub fn sample_process_memory() -> ProcessMemoryMetrics {
    use windows::Win32::System::Threading::GetCurrentProcess;
    sample_handle_memory(unsafe { GetCurrentProcess() })
}

/// Queries an arbitrary process's memory (`WorkingSetSize` + `PrivateUsage`) by PID.
#[cfg(target_os = "windows")]
pub fn sample_pid_memory(pid: u32) -> ProcessMemoryMetrics {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
    };

    let Ok(handle) =
        (unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid) })
    else {
        return ProcessMemoryMetrics::default();
    };
    let metrics = sample_handle_memory(handle);
    let _ = unsafe { CloseHandle(handle) };
    metrics
}

#[cfg(target_os = "windows")]
fn sample_handle_memory(handle: windows::Win32::Foundation::HANDLE) -> ProcessMemoryMetrics {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};

    let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
    let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let ok = unsafe { GetProcessMemoryInfo(handle, (&raw mut counters).cast(), cb) };
    if ok.is_ok() {
        const MB: f64 = 1024.0 * 1024.0;
        ProcessMemoryMetrics {
            working_set_mb: (counters.WorkingSetSize as f64) / MB,
            private_bytes_mb: (counters.PrivateUsage as f64) / MB,
        }
    } else {
        ProcessMemoryMetrics::default()
    }
}

#[cfg(not(target_os = "windows"))]
pub fn sample_process_memory() -> ProcessMemoryMetrics {
    ProcessMemoryMetrics::default()
}

#[cfg(not(target_os = "windows"))]
pub fn sample_pid_memory(_pid: u32) -> ProcessMemoryMetrics {
    ProcessMemoryMetrics::default()
}

/// Snapshot of VCA's own process CPU time usage in milliseconds.
#[derive(Debug, Clone, Serialize, Default)]
pub struct ProcessCpuMetrics {
    pub kernel_ms: f64,
    pub user_ms: f64,
    pub total_cpu_ms: f64,
}

#[cfg(target_os = "windows")]
fn filetime_to_ms(ft: windows::Win32::Foundation::FILETIME) -> f64 {
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    (ticks as f64) / 10_000.0
}

/// Queries current process CPU times via Win32 `GetProcessTimes`.
#[cfg(target_os = "windows")]
pub fn sample_process_cpu() -> ProcessCpuMetrics {
    use windows::Win32::System::Threading::GetCurrentProcess;
    sample_handle_cpu(unsafe { GetCurrentProcess() })
}

/// Queries an arbitrary process's CPU times by PID via Win32 `GetProcessTimes`.
#[cfg(target_os = "windows")]
pub fn sample_pid_cpu(pid: u32) -> ProcessCpuMetrics {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION};

    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_INFORMATION, false, pid) }) else {
        return ProcessCpuMetrics::default();
    };
    let metrics = sample_handle_cpu(handle);
    let _ = unsafe { CloseHandle(handle) };
    metrics
}

#[cfg(target_os = "windows")]
fn sample_handle_cpu(handle: windows::Win32::Foundation::HANDLE) -> ProcessCpuMetrics {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetProcessTimes;

    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();

    let ok = unsafe {
        GetProcessTimes(
            handle,
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };

    if ok.is_ok() {
        let kernel_ms = filetime_to_ms(kernel);
        let user_ms = filetime_to_ms(user);
        ProcessCpuMetrics {
            kernel_ms,
            user_ms,
            total_cpu_ms: kernel_ms + user_ms,
        }
    } else {
        ProcessCpuMetrics::default()
    }
}

#[cfg(not(target_os = "windows"))]
pub fn sample_process_cpu() -> ProcessCpuMetrics {
    ProcessCpuMetrics::default()
}

#[cfg(not(target_os = "windows"))]
pub fn sample_pid_cpu(_pid: u32) -> ProcessCpuMetrics {
    ProcessCpuMetrics::default()
}
