//! Daemon module - main event loop orchestration
//!
//! Coordinates the hotkey listener, audio capture, transcription,
//! and text output components.

use crate::audio::feedback::{AudioFeedback, SoundEvent};
use crate::audio::{self, AudioCapture};
use crate::config::{ActivationMode, Config, FileMode, OutputMode};
use crate::eager::{self, EagerConfig};
use crate::error::Result;
#[cfg(target_os = "linux")]
use crate::hotkey::{self, HotkeyEvent};
#[cfg(target_os = "macos")]
use crate::hotkey_macos::{self as hotkey, HotkeyEvent};
#[cfg(windows)]
use crate::hotkey_windows::{self as hotkey, HotkeyEvent};
use crate::meeting::{self, MeetingDaemon, MeetingEvent, StorageConfig};
use crate::model_catalog;
use crate::model_catalog::override_config;
use crate::model_manager::ModelManager;
use crate::notification::{self, Lifetime};
use crate::output;
use crate::output::post_process::PostProcessor;
use crate::output::streaming::StreamingSession;
use crate::output::TextOutput;
use crate::state::{ChunkResult, State};
use crate::text::TextProcessor;
use crate::transcribe::{StreamHandle, StreamingEvent, Transcriber};
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
use host_stubs::HotkeyEvent;
#[cfg(not(unix))]
use host_stubs::Signal;
#[cfg(not(unix))]
use host_stubs::{signal, SignalKind};
use pidlock::Pidlock;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
#[cfg(unix)]
use tokio::signal::unix::{signal, Signal, SignalKind};

/// A start or stop trigger: the Unix signal, or the same request arriving
/// over the control channel. A closed channel never fires.
struct Trigger {
    signal: Signal,
    control: tokio::sync::mpsc::UnboundedReceiver<()>,
    control_open: bool,
}

impl Trigger {
    fn new(signal: Signal, control: tokio::sync::mpsc::UnboundedReceiver<()>) -> Self {
        Self {
            signal,
            control,
            control_open: true,
        }
    }

    async fn recv(&mut self) -> Option<()> {
        loop {
            tokio::select! {
                fired = self.signal.recv() => return fired,
                request = self.control.recv(), if self.control_open => match request {
                    Some(()) => return Some(()),
                    None => self.control_open = false,
                },
            }
        }
    }
}

/// Hosts without Unix control signals or a built-in hotkey backend.
///
/// With kernal-api, `signal` mirrors `tokio::signal::unix::signal` on top of
/// kernal-api's control signals (named events, console close/shutdown), so
/// `record start/stop` reaches the daemon by PID as it does on Unix.
/// Without it these sources never fire and the daemon is driven over the
/// control channel and stopped with Ctrl+C.
#[cfg(not(unix))]
mod host_stubs {
    #[cfg(feature = "kernal-api")]
    pub use control_signals::{signal, Signal, SignalKind};

    #[cfg(feature = "kernal-api")]
    mod control_signals {
        use kernal_api::control_signal::{ControlReceiver, ControlSignal};
        use std::sync::Mutex;
        use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

        pub struct SignalKind(ControlSignal);

        impl SignalKind {
            pub fn user_defined1() -> Self {
                Self(ControlSignal::User1)
            }
            pub fn user_defined2() -> Self {
                Self(ControlSignal::User2)
            }
            pub fn terminate() -> Self {
                Self(ControlSignal::Terminate)
            }
        }

        pub struct Signal(UnboundedReceiver<()>);

        impl Signal {
            pub async fn recv(&mut self) -> Option<()> {
                self.0.recv().await
            }
        }

        type Routes = Vec<(ControlSignal, UnboundedSender<()>)>;

        /// One process-wide receiver fans out to every `signal` subscriber.
        static ROUTES: Mutex<Option<Routes>> = Mutex::new(None);

        fn route(signal: ControlSignal) {
            let routes = ROUTES.lock().unwrap_or_else(|e| e.into_inner());
            for (kind, sender) in routes.iter().flatten() {
                if *kind == signal {
                    let _ = sender.send(());
                }
            }
        }

        /// Subscribe to `kind`; must run inside the Tokio runtime.
        pub fn signal(kind: SignalKind) -> std::io::Result<Signal> {
            let mut routes = ROUTES.lock().unwrap_or_else(|e| e.into_inner());
            if routes.is_none() {
                let mut receiver = ControlReceiver::listen()?;
                tokio::spawn(async move {
                    while let Some(signal) = receiver.recv().await {
                        route(signal);
                    }
                });
                *routes = Some(Vec::new());
            }
            let (sender, receiver) = unbounded_channel();
            routes.get_or_insert_with(Vec::new).push((kind.0, sender));
            Ok(Signal(receiver))
        }
    }

    #[cfg(not(feature = "kernal-api"))]
    pub struct SignalKind;

    #[cfg(not(feature = "kernal-api"))]
    impl SignalKind {
        pub fn user_defined1() -> Self {
            Self
        }
        pub fn user_defined2() -> Self {
            Self
        }
        pub fn terminate() -> Self {
            Self
        }
    }

    #[cfg(not(feature = "kernal-api"))]
    pub struct Signal;

    #[cfg(not(feature = "kernal-api"))]
    impl Signal {
        pub async fn recv(&mut self) -> Option<()> {
            std::future::pending().await
        }
    }

    #[cfg(not(feature = "kernal-api"))]
    pub fn signal(_kind: SignalKind) -> std::io::Result<Signal> {
        Ok(Signal)
    }

    /// Mirrors the Linux and macOS listener events so the daemon's match
    /// arms stay platform-agnostic. No listener exists to construct them.
    #[allow(dead_code)]
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum HotkeyEvent {
        Pressed {
            model_override: Option<String>,
            profile_override: Option<String>,
        },
        Released,
        Cancel,
    }
}

/// Send a desktop notification with optional engine icon
async fn send_notification(
    title: &str,
    body: &str,
    show_engine_icon: bool,
    engine: crate::config::TranscriptionEngine,
    urgency: &str,
) {
    send_notification_with_lifetime(
        title,
        body,
        show_engine_icon,
        engine,
        urgency,
        Lifetime::Millis(2000),
    )
    .await;
}

/// As `send_notification`, but the caller decides how long it stays on screen.
async fn send_notification_with_lifetime(
    title: &str,
    body: &str,
    show_engine_icon: bool,
    engine: crate::config::TranscriptionEngine,
    urgency: &str,
    lifetime: Lifetime,
) {
    // On Linux, add emoji to title. On macOS, use content image instead.
    #[cfg(target_os = "linux")]
    let title = if show_engine_icon {
        format!("{} {}", crate::output::engine_icon(engine), title)
    } else {
        title.to_string()
    };
    #[cfg(not(target_os = "linux"))]
    let title = title.to_string();

    #[cfg(target_os = "linux")]
    {
        // Through the notification module rather than straight to
        // notify-send: that module owns the --replace-id bookkeeping that
        // keeps every Voxtype notification in a single slot. Posting from
        // here directly is why status notifications carried on stacking on
        // KDE after #532, which only fixed the module.
        notification::send_status(&title, body, urgency, lifetime).await;
    }

    #[cfg(target_os = "macos")]
    {
        // terminal-notifier has no urgency or lifetime concept; ignore both.
        let _ = (urgency, lifetime);
        let engine_for_icon = if show_engine_icon { Some(engine) } else { None };
        notification::send_with_engine(&title, body, engine_for_icon).await;
    }

    #[cfg(windows)]
    {
        let _ = (show_engine_icon, engine, urgency, lifetime);
        notification::send(&title, body).await;
    }

    // No desktop notification backend on other hosts yet.
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let _ = (title, body, show_engine_icon, engine, urgency, lifetime);
}

/// Take down the recording banner now that the recording has ended.
///
/// With stop notifications enabled the stop message replaces the banner in
/// place, which is smoother than closing one and posting another. Without
/// them nothing else would ever take the banner down, so it is closed.
async fn end_recording_notification(
    title: &str,
    body: &str,
    notification_config: &crate::config::NotificationConfig,
    engine: crate::config::TranscriptionEngine,
) {
    if notification_config.on_recording_stop {
        send_notification(
            title,
            body,
            notification_config.show_engine_icon,
            engine,
            &notification_config.urgency,
        )
        .await;
    } else {
        notification::close_persistent().await;
    }
}

/// Fire-and-forget variant of [`end_recording_notification`] so spawning
/// `notify-send` never delays VAD or transcription start after recording stops.
fn spawn_end_recording_notification(
    title: impl Into<String>,
    body: impl Into<String>,
    notification_config: &crate::config::NotificationConfig,
    engine: crate::config::TranscriptionEngine,
) {
    let title = title.into();
    let body = body.into();
    let notification_config = notification_config.clone();
    tokio::spawn(async move {
        end_recording_notification(&title, &body, &notification_config, engine).await;
    });
}

/// Whether a transcription task's `JoinError` means the engine that ran it
/// is suspect. A `JoinError` has exactly two causes: the daemon aborted the
/// task (a cancel — our own doing, the engine is fine) or the task panicked
/// (the engine's internal state is whatever the panic left behind). Only the
/// panic warrants discarding cached engine instances (#643).
fn join_error_poisons_engine(e: &tokio::task::JoinError) -> bool {
    !e.is_cancelled()
}

/// Write state to file for external integrations (e.g., Waybar)
fn write_state_file(path: &PathBuf, state: &str) {
    // Ensure parent directory exists
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!("Failed to create state file directory: {}", e);
            return;
        }
    }

    if let Err(e) = std::fs::write(path, state) {
        tracing::warn!("Failed to write state file: {}", e);
    } else {
        tracing::trace!("State file updated: {}", state);
    }
}

/// Remove state file on shutdown
/// Path of the marker that tells OSD frontends to stay hidden for the
/// recording in flight. Written when a recording starts with `--no-osd`,
/// removed when the daemon returns to idle.
///
/// A marker file rather than a state-file value on purpose: the status JSON
/// contract went stable in 1.0.0, and Waybar, `status --follow`, and every
/// other consumer must keep seeing the real state. Only the OSD frontends
/// read this.
fn osd_suppressed_path() -> PathBuf {
    Config::runtime_dir().join("osd_suppressed")
}

fn set_osd_suppressed(suppressed: bool) {
    set_osd_suppressed_at(&osd_suppressed_path(), suppressed);
}

/// Path-taking half of `set_osd_suppressed`, so the marker lifecycle is
/// testable without mocking `Config::runtime_dir()`.
fn set_osd_suppressed_at(path: &Path, suppressed: bool) {
    if suppressed {
        if let Err(e) = std::fs::write(path, "1") {
            tracing::warn!("Failed to write OSD suppression marker: {}", e);
        }
    } else if path.exists() {
        if let Err(e) = std::fs::remove_file(path) {
            tracing::warn!("Failed to clear OSD suppression marker: {}", e);
        }
    }
}

fn cleanup_state_file(path: &PathBuf) {
    if path.exists() {
        if let Err(e) = std::fs::remove_file(path) {
            tracing::warn!("Failed to remove state file: {}", e);
        }
    }
}

/// Write PID file for external control via signals
fn write_pid_file() -> Option<PathBuf> {
    let pid_path = Config::runtime_dir().join("pid");

    // Ensure parent directory exists
    if let Some(parent) = pid_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!("Failed to create PID file directory: {}", e);
            return None;
        }
    }

    let pid = std::process::id();
    if let Err(e) = std::fs::write(&pid_path, pid.to_string()) {
        tracing::warn!("Failed to write PID file: {}", e);
        return None;
    }

    tracing::debug!("PID file written: {:?} (pid={})", pid_path, pid);
    Some(pid_path)
}

/// Check if lockfile is stale (PID no longer running) and remove it if so.
///
/// Liveness goes through `crate::daemon_status::is_running` so the daemon
/// agrees with every external caller (CLI, TUI) on what counts as a live
/// process. Previously this used a `kill(SIGCONT).is_ok() || kill(0).is_ok()`
/// pattern on Linux which delivered a real signal to whatever process held
/// the recycled PID; the unified helper uses signal 0 only.
#[cfg(unix)]
fn cleanup_stale_lockfile(lock_path: &std::path::Path) -> bool {
    if let Ok(contents) = std::fs::read_to_string(lock_path) {
        if let Ok(pid) = contents.trim().parse::<i32>() {
            // pid > 1 also rejects 0 (process-group), -1 (broadcast), and
            // init/systemd's PID 1 — none of which a user daemon could be.
            if pid > 1 && !crate::daemon_status::is_running(pid) {
                tracing::info!("Removing stale lockfile (PID {} is no longer running)", pid);
                if std::fs::remove_file(lock_path).is_ok() {
                    return true;
                }
            }
        }
    }
    false
}

/// Take the single-instance lock in `runtime_dir`, recovering a stale one
/// left by a daemon that crashed.
///
/// This must be the daemon's first shared-state action. Everything else it
/// touches at startup (PID file, OSD audio socket, cancel/override files,
/// meeting state) belongs to whichever instance is already running, so a
/// refused second instance has to leave before touching any of it.
fn acquire_instance_lock(runtime_dir: &std::path::Path) -> Result<Pidlock> {
    std::fs::create_dir_all(runtime_dir).map_err(|e| {
        crate::error::VoxtypeError::Config(format!(
            "Failed to create runtime directory {:?}: {}",
            runtime_dir, e
        ))
    })?;

    let lock_path = runtime_dir.join("voxtype.lock");
    let lock_path_str = lock_path.to_string_lossy().to_string();
    let mut pidlock = Pidlock::new(&lock_path_str);

    if pidlock.acquire().is_ok() {
        tracing::debug!("Acquired PID lock at {:?}", lock_path);
        return Ok(pidlock);
    }

    #[cfg(unix)]
    if cleanup_stale_lockfile(&lock_path) {
        pidlock = Pidlock::new(&lock_path_str);
        if let Err(e) = pidlock.acquire() {
            tracing::error!("Failed to acquire lock after stale cleanup: {:?}", e);
            return Err(crate::error::VoxtypeError::Config(format!(
                "Another voxtype instance is already running (lock error: {:?})",
                e
            )));
        }
        tracing::debug!("Acquired PID lock at {:?} (after stale cleanup)", lock_path);
        return Ok(pidlock);
    }

    tracing::error!("Failed to acquire lock: another voxtype instance is already running");
    Err(crate::error::VoxtypeError::Config(
        "Another voxtype instance is already running".to_string(),
    ))
}

/// Return heap memory freed by a model unload to the kernel.
///
/// glibc keeps freed heap memory for reuse rather than giving it back, so an
/// on-demand model left its full footprint resident after it was dropped.
/// Measured with on-demand Parakeet on a CPU build: 1976 MB resident after two
/// transcriptions, 52 MB after trimming. Memory a GPU runtime keeps for the
/// life of the process (ROCm/MIGraphX libraries and staging buffers) is not
/// heap and is unaffected; only a separate transcription process frees that,
/// which today is Whisper's `gpu_isolation`.
fn release_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only releases free heap pages; it has no
    // preconditions and does not touch live allocations.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Remove PID file on shutdown
fn cleanup_pid_file(path: &PathBuf) {
    if path.exists() {
        if let Err(e) = std::fs::remove_file(path) {
            tracing::warn!("Failed to remove PID file: {}", e);
        }
    }
}

/// Check if cancel has been requested (via file trigger)
fn check_cancel_requested() -> bool {
    let cancel_file = Config::runtime_dir().join("cancel");
    if cancel_file.exists() {
        // Remove the file to acknowledge the cancel
        let _ = std::fs::remove_file(&cancel_file);
        true
    } else {
        false
    }
}

/// Whether a pending `record cancel` has a session to act on. Idle and
/// outputting states are left alone: a trigger written while idle is
/// consumed when the next capture starts (#606), not by this path.
fn cancel_applies_to(state: &State) -> bool {
    state.is_recording() || matches!(state, State::Transcribing { .. })
}

/// Clean up any stale cancel file on startup
fn cleanup_cancel_file() {
    let cancel_file = Config::runtime_dir().join("cancel");
    if cancel_file.exists() {
        let _ = std::fs::remove_file(&cancel_file);
    }
}

/// Written by `voxtype record start` (and a toggle that starts) just before
/// it signals the daemon, stamped with [`trigger_stamp`].
pub const START_REQUEST_FILE: &str = "start_requested";

/// Wall-clock nanoseconds, the content of the `cancel` and
/// [`START_REQUEST_FILE`] triggers. Both are written by separate CLI
/// processes, so only the realtime clock orders them.
pub fn trigger_stamp() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .to_string()
}

fn read_trigger_stamp(path: &std::path::Path) -> Option<u128> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// The start-request marker for the signal being handled. It stays on disk
/// until this is dropped, after the start has run: while it exists a
/// `record cancel` knows a start is in flight even though the state file
/// does not say "recording" yet.
struct StartRequest {
    issued_at: Option<u128>,
}

impl StartRequest {
    fn read() -> Self {
        Self {
            issued_at: read_trigger_stamp(&Config::runtime_dir().join(START_REQUEST_FILE)),
        }
    }
}

impl Drop for StartRequest {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(Config::runtime_dir().join(START_REQUEST_FILE));
    }
}

/// Whether a cancel stamped `cancel_at` was issued for the start requested at
/// `start_at`. A cancel from before the request, or one carrying no stamp,
/// is a leftover from an idle `record cancel` and must not touch the new
/// recording (#606).
fn cancel_targets_start(start_at: Option<u128>, cancel_at: Option<u128>) -> bool {
    matches!((start_at, cancel_at), (Some(start), Some(cancel)) if cancel >= start)
}

/// Drop a leftover cancel trigger before a recording starts, keeping one
/// issued after this recording was requested. `record start; record cancel`
/// sent back to back can put the cancel on disk before the daemon has acted
/// on the start signal; the recording poll then applies it once capture is
/// live.
fn discard_stale_cancel(start_at: Option<u128>) {
    let cancel_file = Config::runtime_dir().join("cancel");
    if !cancel_file.exists() {
        return;
    }
    if cancel_targets_start(start_at, read_trigger_stamp(&cancel_file)) {
        tracing::debug!("Cancel was issued after this start request; applying it");
        return;
    }
    let _ = std::fs::remove_file(&cancel_file);
}

/// Read and consume the output mode override file
/// Returns the override mode if the file exists and is valid, None otherwise
/// Output mode override result, which may include a file path for file mode
#[derive(Debug, PartialEq)]
enum OutputOverride {
    Mode(OutputMode),
    FileWithPath(PathBuf),
}

/// Where this recording's transcript would land, without consuming anything.
///
/// The output override is only read once transcription succeeds, so the paths
/// that bail out earlier (too short, no speech) do not know the transcript
/// path and cannot report an outcome. This peeks the pending override so those
/// paths can still publish a completion sidecar, leaving the sentinel for the
/// normal consuming read.
fn peek_file_output_path(config: &Config) -> Option<PathBuf> {
    let override_file = Config::runtime_dir().join("output_mode_override");
    let pending = std::fs::read_to_string(&override_file).ok();
    match pending.as_deref().map(str::trim) {
        Some(value) => {
            if let Some(path) = value.strip_prefix("file:") {
                let path = path.trim();
                if !path.is_empty() {
                    return Some(PathBuf::from(path));
                }
                return config.output.file_path.clone();
            }
            // A non-file override wins over the configured mode.
            None
        }
        None => {
            if config.output.mode == OutputMode::File {
                config.output.file_path.clone()
            } else {
                None
            }
        }
    }
}

/// Read and consume the output mode override file
/// Format: "type", "clipboard", "paste", "file", or "file:/path/to/file.txt"
fn read_output_mode_override() -> Option<OutputOverride> {
    let override_file = Config::runtime_dir().join("output_mode_override");
    if !override_file.exists() {
        return None;
    }

    let content = match std::fs::read_to_string(&override_file) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("Failed to read output mode override file: {}", e);
            return None;
        }
    };

    // Consume the file (delete it after reading)
    if let Err(e) = std::fs::remove_file(&override_file) {
        tracing::warn!("Failed to remove output mode override file: {}", e);
    }

    let trimmed = content.trim();

    // Check for file mode with path: "file:/path/to/file.txt"
    if let Some(path) = trimmed.strip_prefix("file:") {
        let path = path.trim();
        if path.is_empty() {
            tracing::warn!("Output mode override 'file:' has empty path");
            return Some(OutputOverride::Mode(OutputMode::File));
        }
        tracing::info!("Using output mode override: file with path {:?}", path);
        return Some(OutputOverride::FileWithPath(PathBuf::from(path)));
    }

    match trimmed {
        "type" => {
            tracing::info!("Using output mode override: type");
            Some(OutputOverride::Mode(OutputMode::Type))
        }
        "clipboard" => {
            tracing::info!("Using output mode override: clipboard");
            Some(OutputOverride::Mode(OutputMode::Clipboard))
        }
        "paste" => {
            tracing::info!("Using output mode override: paste");
            Some(OutputOverride::Mode(OutputMode::Paste))
        }
        "file" => {
            tracing::info!("Using output mode override: file (using config path)");
            Some(OutputOverride::Mode(OutputMode::File))
        }
        other => {
            tracing::warn!("Invalid output mode override: {:?}", other);
            None
        }
    }
}

/// Remove every per-recording override (`voxtype record start --file`,
/// `--model`, `--profile`, `--auto-submit`, ...) when a recording is
/// discarded. A normal stop, including a max-duration timeout, must leave
/// them for the result handler, which reads them when it delivers the text.
fn discard_recording_overrides() {
    discard_recording_overrides_in(&Config::runtime_dir());
}

/// Every override file a single recording can carry, in the runtime dir.
const RECORDING_OVERRIDE_FILES: [&str; 6] = [
    "output_mode_override",
    "model_override",
    "profile_override",
    "auto_submit_override",
    "shift_enter_override",
    "smart_auto_submit_override",
];

fn discard_recording_overrides_in(runtime_dir: &std::path::Path) {
    for name in RECORDING_OVERRIDE_FILES {
        let _ = std::fs::remove_file(runtime_dir.join(name));
    }
}

/// Read and consume the profile override file
/// Returns the profile name if the file exists and is valid, None otherwise
fn read_profile_override() -> Option<String> {
    let profile_file = Config::runtime_dir().join("profile_override");
    if !profile_file.exists() {
        return None;
    }

    let content = match std::fs::read_to_string(&profile_file) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("Failed to read profile override file: {}", e);
            return None;
        }
    };

    // Consume the file (delete it after reading)
    if let Err(e) = std::fs::remove_file(&profile_file) {
        tracing::warn!("Failed to remove profile override file: {}", e);
    }

    let profile_name = content.trim().to_string();
    if profile_name.is_empty() {
        return None;
    }

    tracing::info!("Using profile override: {}", profile_name);
    Some(profile_name)
}

/// Remove the profile override file if it exists (for cleanup on cancel/error)
fn cleanup_profile_override() {
    let profile_file = Config::runtime_dir().join("profile_override");
    let _ = std::fs::remove_file(&profile_file);
}

/// Write a profile override file so the daemon uses the named profile for post-processing.
/// Same mechanism as `voxtype record start --profile <name>`.
fn write_profile_override(profile_name: &str) {
    let profile_file = Config::runtime_dir().join("profile_override");
    if let Err(e) = std::fs::write(&profile_file, profile_name) {
        tracing::warn!("Failed to write profile override: {}", e);
    } else {
        tracing::info!("Profile modifier activated: {}", profile_name);
    }
}

/// Read and consume a boolean override file from the runtime directory.
/// Returns Some(true) or Some(false) if the file exists and is valid, None otherwise.
fn read_bool_override(name: &str) -> Option<bool> {
    let override_file = Config::runtime_dir().join(format!("{}_override", name));
    if !override_file.exists() {
        return None;
    }

    let content = match std::fs::read_to_string(&override_file) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("Failed to read {} override file: {}", name, e);
            return None;
        }
    };

    if let Err(e) = std::fs::remove_file(&override_file) {
        tracing::warn!("Failed to remove {} override file: {}", name, e);
    }

    match content.trim() {
        "true" => {
            tracing::info!("Using {} override: true", name);
            Some(true)
        }
        "false" => {
            tracing::info!("Using {} override: false", name);
            Some(false)
        }
        other => {
            tracing::warn!("Invalid {} override value: {:?}", name, other);
            None
        }
    }
}

// === Meeting Mode IPC ===

/// A pending meeting-start trigger with optional title and diarization override.
struct MeetingStartTrigger {
    title: Option<String>,
    diarization: Option<String>,
}

/// Read a file and return its trimmed contents, or None if missing or empty.
///
/// Logs read failures so transient FS / permission errors aren't silent: a
/// trigger file existing but being unreadable previously looked identical to
/// "no file" and would then be consumed by the caller's remove_file.
fn read_trimmed_nonempty(path: &std::path::Path) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(contents) => {
            let trimmed = contents.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "Failed to read IPC trigger file");
            None
        }
    }
}

/// Allowed diarization backend override values from the CLI handler. Kept in
/// sync with the `value_parser` list on `MeetingAction::Start::diarization`.
const ALLOWED_DIARIZATION_OVERRIDES: &[&str] = &["simple", "ml"];

/// Validate a diarization backend override against the allowlist.
///
/// The CLI's clap `value_parser` already rejects bad values at parse time, but
/// the daemon reads the trigger from a runtime file written by an arbitrary
/// process and shouldn't propagate unknown values. Returns `None` and logs a
/// warning for anything outside the allowlist; defense-in-depth against stale
/// trigger files, partial writes from older voxtype versions, or a malicious
/// writer with access to the user's `$XDG_RUNTIME_DIR`.
fn validate_diarization_override(value: String) -> Option<String> {
    if ALLOWED_DIARIZATION_OVERRIDES.contains(&value.as_str()) {
        Some(value)
    } else {
        tracing::warn!(
            value = %value,
            "Ignoring unknown diarization override; expected one of {:?}",
            ALLOWED_DIARIZATION_OVERRIDES
        );
        None
    }
}

/// Check for meeting start command (via file trigger)
fn check_meeting_start() -> Option<MeetingStartTrigger> {
    let runtime_dir = Config::runtime_dir();
    let start_file = runtime_dir.join("meeting_start");
    if !start_file.exists() {
        return None;
    }

    let title = read_trimmed_nonempty(&start_file);

    // Diarization override is written by the CLI handler before the start
    // trigger. Re-validate against the allowlist (see
    // `validate_diarization_override` for the rationale).
    let diarization_file = runtime_dir.join("meeting_start_diarization");
    let diarization =
        read_trimmed_nonempty(&diarization_file).and_then(validate_diarization_override);
    let _ = std::fs::remove_file(&diarization_file);

    // The start trigger stays on disk until `ack_meeting_start`, once the
    // meeting is recording or refused. While it exists a second
    // `voxtype meeting start` sees a start in flight and refuses, which it
    // cannot tell from the state file until the meeting is up.
    Some(MeetingStartTrigger { title, diarization })
}

/// Acknowledge a meeting start trigger read by `check_meeting_start`.
fn ack_meeting_start() {
    let _ = std::fs::remove_file(Config::runtime_dir().join("meeting_start"));
}

/// Check for meeting stop command (via file trigger)
fn check_meeting_stop() -> bool {
    let stop_file = Config::runtime_dir().join("meeting_stop");
    if stop_file.exists() {
        let _ = std::fs::remove_file(&stop_file);
        true
    } else {
        false
    }
}

/// Check for meeting pause command (via file trigger)
fn check_meeting_pause() -> bool {
    let pause_file = Config::runtime_dir().join("meeting_pause");
    if pause_file.exists() {
        let _ = std::fs::remove_file(&pause_file);
        true
    } else {
        false
    }
}

/// Check for meeting resume command (via file trigger)
fn check_meeting_resume() -> bool {
    let resume_file = Config::runtime_dir().join("meeting_resume");
    if resume_file.exists() {
        let _ = std::fs::remove_file(&resume_file);
        true
    } else {
        false
    }
}

/// Clean up any stale meeting command files on startup
fn cleanup_meeting_files() {
    let runtime_dir = Config::runtime_dir();
    for name in &[
        "meeting_start",
        "meeting_start_diarization",
        "meeting_stop",
        "meeting_pause",
        "meeting_resume",
    ] {
        let file = runtime_dir.join(name);
        if file.exists() {
            let _ = std::fs::remove_file(&file);
        }
    }
}

/// Mark any active/paused meetings as completed on daemon startup.
/// This handles meetings orphaned by a crash or daemon restart.
fn cleanup_stale_meetings(config: &Config) {
    let storage_path = if config.meeting.storage_path == "auto" {
        Config::data_dir().join("meetings")
    } else {
        std::path::PathBuf::from(&config.meeting.storage_path)
    };

    let storage_config = StorageConfig {
        storage_path,
        retain_audio: config.meeting.retain_audio,
        max_meetings: 0,
    };

    match meeting::MeetingStorage::open(storage_config) {
        Ok(storage) => match storage.complete_stale_meetings() {
            Ok(count) if count > 0 => {
                tracing::info!("Marked {} orphaned meeting(s) as completed", count);
                // Reset meeting state file to idle
                let state_file = Config::runtime_dir().join("meeting_state");
                let _ = std::fs::write(&state_file, "idle");
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("Failed to clean up stale meetings: {}", e),
        },
        Err(e) => tracing::warn!("Failed to open meeting storage for cleanup: {}", e),
    }
}

/// Write meeting state file for external integrations
fn write_meeting_state_file(path: &PathBuf, state: &str, meeting_id: Option<&str>) {
    let content = if let Some(id) = meeting_id {
        format!("{}\n{}", state, id)
    } else {
        state.to_string()
    };

    if let Err(e) = std::fs::write(path, content) {
        tracing::warn!("Failed to write meeting state file: {}", e);
    }
}

/// Terminal outcome of a file-mode transcription, published beside the
/// transcript as `<transcript>.done`.
///
/// The daemon's control surface is fire-and-forget: a client that asked for
/// file output has no way to learn that the recording finished, so it has to
/// poll the transcript until its own deadline expires. When no speech is
/// detected nothing is ever written and that deadline is the only thing that
/// ends the wait, reported to the user as a timeout, which it is not. This
/// sidecar is the missing completion signal: exactly one is written per
/// file-mode recording, and `voxtype record stop --wait` blocks on it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TranscriptOutcome {
    /// `ok`, `empty`, or `error`.
    pub status: String,
    /// Characters written. Zero for `empty` and `error`.
    pub chars: usize,
    /// Present only for `error`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl TranscriptOutcome {
    pub fn ok(chars: usize) -> Self {
        Self {
            status: "ok".to_string(),
            chars,
            message: None,
        }
    }

    /// No speech survived voice-activity detection, so nothing was transcribed.
    pub fn empty() -> Self {
        Self {
            status: "empty".to_string(),
            chars: 0,
            message: None,
        }
    }

    pub fn error(message: &str) -> Self {
        Self {
            status: "error".to_string(),
            chars: 0,
            message: Some(message.to_string()),
        }
    }
}

/// Path of the completion sidecar for a transcript.
pub fn result_sidecar_path(transcript: &std::path::Path) -> std::path::PathBuf {
    let mut sidecar = transcript.as_os_str().to_os_string();
    sidecar.push(".done");
    std::path::PathBuf::from(sidecar)
}

/// Publish `outcome` beside `transcript`, atomically and last.
///
/// Written after the transcript itself so a client that sees the sidecar can
/// read a complete transcript. Failure to write it is logged and otherwise
/// ignored: the transcription already succeeded, and a client that misses the
/// signal falls back to its own timeout.
fn write_result_sidecar(transcript: &std::path::Path, outcome: &TranscriptOutcome) {
    let sidecar = result_sidecar_path(transcript);
    let body = match serde_json::to_string(outcome) {
        Ok(json) => json,
        Err(e) => {
            tracing::warn!("Failed to encode transcript outcome: {}", e);
            return;
        }
    };
    let staged = temp_sibling(&sidecar);
    if let Err(e) = std::fs::write(&staged, format!("{}\n", body)) {
        tracing::warn!("Failed to stage transcript outcome {:?}: {}", staged, e);
        return;
    }
    if let Err(e) = std::fs::rename(&staged, &sidecar) {
        tracing::warn!("Failed to publish transcript outcome {:?}: {}", sidecar, e);
        let _ = std::fs::remove_file(&staged);
    }
}

/// Sibling temporary path used to stage an atomic transcript write.
///
/// Kept in the same directory as the target so the rename stays within one
/// filesystem. The pid keeps two daemons from colliding on it.
fn temp_sibling(path: &std::path::Path) -> std::path::PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "transcription".to_string());
    let mut staged = path.to_path_buf();
    staged.set_file_name(format!(".{}.{}.tmp", name, std::process::id()));
    staged
}

/// Write transcription to a file, respecting file_mode (overwrite or append)
async fn write_transcription_to_file(
    path: &std::path::Path,
    text: &str,
    file_mode: &FileMode,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    // Create parent directories if needed
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await?;
        }
    }

    // An empty transcript (post-processing returned nothing with
    // fallback_on_empty off) writes nothing: overwrite still replaces the
    // previous transcript, with an empty file, so a reader can't take the old
    // text for this result, and append adds no blank line.
    let output_text = if text.is_empty() || text.ends_with('\n') {
        text.to_string()
    } else {
        format!("{}\n", text)
    };

    match file_mode {
        FileMode::Overwrite => {
            // Write through a sibling temporary file and rename, so a reader
            // polling for a non-empty transcript can never observe a partial
            // one. Programmatic consumers (OmaPilot, agent harnesses) return
            // the first non-empty read they get; a truncate-then-write would
            // hand them a half-written transcript.
            let temporary = temp_sibling(path);
            tokio::fs::write(&temporary, output_text).await?;
            if let Err(e) = tokio::fs::rename(&temporary, path).await {
                let _ = tokio::fs::remove_file(&temporary).await;
                return Err(e);
            }
        }
        FileMode::Append if output_text.is_empty() => {}
        FileMode::Append => {
            let mut file = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .await?;
            file.write_all(output_text.as_bytes()).await?;
            // tokio completes the write on a background thread; without the
            // flush a reader right after this returns can still see the old
            // file, and dropping the handle doesn't wait for it.
            file.flush().await?;
        }
    }

    Ok(())
}

/// Where a file-mode transcript ended up.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FileDelivery {
    Written,
    /// The write failed (error text) and the fallback chain took the text.
    FellBack(String),
    /// The write failed (error text) and nothing else could take the text.
    Lost(String),
}

/// Deliver a transcript to `path`, wrapped in the pre/post output hooks like
/// every other output mode, so a compositor submap entered for the recording
/// is always reset. When the write fails, `fallback` (the clipboard chain,
/// empty when `fallback_to_clipboard` is off) gets the text instead.
async fn deliver_to_file(
    path: &Path,
    text: &str,
    cfg: &crate::config::OutputConfig,
    fallback: &[Box<dyn TextOutput>],
) -> FileDelivery {
    if let Some(cmd) = &cfg.pre_output_command {
        if let Err(e) = output::run_hook(cmd, "pre_output").await {
            tracing::warn!("{}", e);
        }
    }

    let delivery = match write_transcription_to_file(path, text, &cfg.file_mode).await {
        Ok(()) => FileDelivery::Written,
        Err(e) => {
            let err = e.to_string();
            tracing::error!("Failed to write transcription to {:?}: {}", path, err);
            let rescued = !fallback.is_empty()
                && output::output_with_fallback(
                    fallback,
                    text,
                    output::OutputOptions {
                        pre_output_command: None,
                        post_output_command: None,
                        wait_for_modifier_release: false,
                        modifier_release_timeout: Duration::ZERO,
                        click_to_focus: false,
                        click_to_focus_delay: Duration::ZERO,
                        focus_method: crate::config::FocusMethod::default(),
                        fallback_to_clipboard: false,
                        driver_order: None,
                        captured_focus: None,
                        focus_recall_command: None,
                    },
                )
                .await
                .is_ok();
            if rescued {
                tracing::warn!(
                    "Transcription for {:?} copied to the clipboard instead",
                    path
                );
                FileDelivery::FellBack(err)
            } else {
                FileDelivery::Lost(err)
            }
        }
    };

    // Always, even when nothing was delivered, matching output_with_fallback.
    if let Some(cmd) = &cfg.post_output_command {
        if let Err(e) = output::run_hook(cmd, "post_output").await {
            tracing::warn!("{}", e);
        }
    }

    delivery
}

/// Read and consume the model override file
/// Returns the model name if the file exists, None otherwise
fn read_model_override() -> Option<String> {
    let override_file = Config::runtime_dir().join("model_override");
    if !override_file.exists() {
        return None;
    }

    let model_str = match std::fs::read_to_string(&override_file) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("Failed to read model override file: {}", e);
            return None;
        }
    };

    // Consume the file (delete it after reading)
    if let Err(e) = std::fs::remove_file(&override_file) {
        tracing::warn!("Failed to remove model override file: {}", e);
    }

    let model = model_str.trim().to_string();
    if model.is_empty() {
        None
    } else {
        tracing::info!("Model override requested: {}", model);
        Some(model)
    }
}

/// Result type for transcription task
type TranscriptionResult = std::result::Result<String, crate::error::TranscribeError>;

/// Decode timings for the primary engine, feeding the eager cost model.
///
/// A decode is only recorded when it had the engine to itself from start to
/// finish. Engines serialize decodes (Parakeet behind a Mutex), so a decode
/// that overlapped another one may have spent part of its time waiting, and
/// recording it would make one pass look slower than it is.
#[derive(Default)]
struct CostTracker {
    model: std::sync::Mutex<eager::DecodeCostModel>,
    active: std::sync::atomic::AtomicUsize,
}

impl CostTracker {
    fn model(&self) -> std::sync::MutexGuard<'_, eager::DecodeCostModel> {
        // The model holds only timings: a panic mid-update can't leave it
        // meaningfully inconsistent, so recover rather than propagate poison.
        self.model.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forget every timing, for when the engine instance is replaced.
    fn reset(&self) {
        *self.model() = eager::DecodeCostModel::default();
    }

    /// Run `decode` on `audio_secs` of audio and record how long it took,
    /// unless another decode overlapped it.
    fn timed<T, E>(
        &self,
        audio_secs: f32,
        decode: impl FnOnce() -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        use std::sync::atomic::Ordering;
        let alone_at_start = self.active.fetch_add(1, Ordering::SeqCst) == 0;
        let start = Instant::now();
        let result = decode();
        let elapsed = start.elapsed().as_secs_f32();
        let alone_at_end = self.active.fetch_sub(1, Ordering::SeqCst) == 1;
        if alone_at_start && alone_at_end && result.is_ok() {
            self.model().record(audio_secs, elapsed);
        }
        result
    }
}

/// Decode one eager span (a chunk, the tail, or the whole recording) on a
/// blocking thread, timing the decode for the cost model when `cost` is
/// given. A span with no speech is skipped rather than transcribed: engines
/// like Whisper invent text for silence, and Parakeet hallucinates on silent
/// tails.
fn decode_span(
    audio: &[f32],
    transcriber: &dyn Transcriber,
    vad: Option<&dyn crate::vad::VoiceActivityDetector>,
    cost: Option<&CostTracker>,
) -> TranscriptionResult {
    const SR: f32 = 16_000.0;
    if let Some(vad) = vad {
        match vad.detect(audio) {
            Ok(result) if !result.has_speech => {
                tracing::debug!(
                    "Eager span ({:.2}s) has no speech, skipping",
                    audio.len() as f32 / SR
                );
                return Ok(String::new());
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("VAD failed on eager span, decoding anyway: {}", e),
        }
    }
    match cost {
        Some(cost) => cost.timed(audio.len() as f32 / SR, || transcriber.transcribe(audio)),
        None => transcriber.transcribe(audio),
    }
}

/// Background construction of a transcriber.
type TranscriberLoadTask = tokio::task::JoinHandle<
    std::result::Result<Arc<dyn Transcriber>, crate::error::TranscribeError>,
>;

/// Per-recording overrides and locked focus target captured as soon as the
/// selector/recording finishes, so late transcripts recall the exact window
/// (and optional sub-target) and never collide with a subsequent dictation.
#[derive(Default)]
struct DeliveryContext {
    captured_focus: Option<output::click::CapturedFocus>,
    output_override: Option<OutputOverride>,
    profile_override: Option<String>,
    auto_submit_override: Option<bool>,
    shift_enter_override: Option<bool>,
    smart_auto_submit_cli: Option<bool>,
}

/// One in-flight transcription waiting to be delivered into its captured target.
struct PendingTranscription {
    task: tokio::task::JoinHandle<TranscriptionResult>,
    transcriber: Arc<dyn Transcriber>,
    delivery: DeliveryContext,
}

/// Minimum audio samples (500 ms at 16 kHz) required before a recording is
/// transcribed rather than discarded as an accidental press.
const MIN_RECORDING_SAMPLES: usize = 8_000;

/// Minimum wall-clock recording duration for overlapping `capture_hovered_focus`
/// with `capture.stop()` on the non-eager path. Shorter or borderline presses
/// wait for `capture.stop()`'s exact sample count before touching OS focus so
/// accidental taps and audio-startup-lagged short presses never steal focus (#58).
const FOCUS_OVERLAP_MIN_DURATION: Duration = Duration::from_millis(750);

/// Main daemon that orchestrates all components
pub struct Daemon {
    config: Config,
    /// Daemon state as reported over the control channel.
    control_state: crate::control::SharedState,
    /// When the `record start` being handled was issued, while that start
    /// runs. Lets a cancel racing the start signal survive the #606
    /// stale-cancel sweep.
    start_request: Option<u128>,
    config_path: Option<PathBuf>,
    state_file_path: Option<PathBuf>,
    pid_file_path: Option<PathBuf>,
    audio_feedback: Option<AudioFeedback>,
    text_processor: TextProcessor,
    post_processor: Option<PostProcessor>,
    /// Last post-processed text and when it was produced, for context in subsequent dictations
    last_dictation: Option<(String, Instant)>,
    /// Audio level broadcaster for the OSD (None when disabled or bind failed)
    level_hub: Option<audio::levels::LevelHub>,
    /// Active per-recording level emitter task; aborted when recording stops
    level_emitter_task: Option<tokio::task::JoinHandle<()>>,
    /// Tracks time-since-last-speech for the active recording, when
    /// silence-based auto-stop is armed (external-trigger sessions only —
    /// see `new_speech_tracker`). `None` when idle or not armed for this
    /// session. Read by the periodic silence check in the main loop.
    silence_tracker: Option<audio::levels::SpeechTracker>,
    /// Whether the currently-active recording was started via an external
    /// trigger (SIGUSR1 / `record start`) rather than the hotkey. Set in
    /// `start_recording_capture`/`start_streaming_capture`, read (and
    /// cleared) by `stop_active_recording` to decide whether to run
    /// `external_trigger_stop_command`.
    is_external_trigger: bool,
    /// Synthetic zero-level publisher that keeps the OSD visible while a
    /// streaming session is draining server-side after the mic stopped.
    /// Aborted in `end_streaming`.
    streaming_drain_pump: Option<tokio::task::JoinHandle<()>>,
    /// OSD child supervisor task. Holds the JoinHandle so dropping it (on
    /// daemon shutdown) kill_on_drop's the spawned voxtype-osd process.
    osd_supervisor_task: Option<tokio::task::JoinHandle<()>>,
    // Model manager for multi-model support
    model_manager: Option<ModelManager>,
    // Background task for loading model on-demand
    model_load_task: Option<
        tokio::task::JoinHandle<
            std::result::Result<Arc<dyn Transcriber>, crate::error::TranscribeError>,
        >,
    >,
    // Transcriber for the most recent `--model` override the active engine
    // can't serve (see `model_catalog::OverrideRoute::Separate`), keyed by
    // the override name. One slot: the default model stays loaded separately.
    override_cache: Option<(String, Arc<dyn Transcriber>)>,
    // Load of an override transcriber started when its recording began.
    override_load_task: Option<(String, TranscriberLoadTask)>,
    // Background task that spawns and prepares the gpu_isolation subprocess
    // worker. Awaited before transcription so audio capture can start
    // immediately while the worker loads its model in parallel.
    whisper_prepare_task: Option<tokio::task::JoinHandle<()>>,
    // FIFO queue of in-flight transcriptions, each paired with the focus target
    // captured immediately when its recording finished so late transcripts
    // recall the right window/sub-target without blocking new dictations.
    pending_transcriptions: std::collections::VecDeque<PendingTranscription>,
    // Engine instance preloaded at startup when on_demand_loading is off.
    // Whisper draws its transcriber from model_manager instead; every other
    // engine clones from here. A field rather than a `run()` local so the
    // panic recovery in handle_transcription_result can discard a poisoned
    // instance (#643) — get_transcriber_for_recording re-creates it on the
    // next recording when it finds this empty.
    transcriber_preloaded: Option<Arc<dyn Transcriber>>,
    // Background tasks for eager chunk transcriptions (chunk_index, task)
    eager_chunk_tasks: Vec<(
        usize,
        tokio::task::JoinHandle<std::result::Result<String, crate::error::TranscribeError>>,
    )>,
    // How long the active engine takes to decode a clip of a given length,
    // learned from timed decodes. Decides between a one-pass final decode
    // and eager chunks (#54).
    decode_cost: Arc<CostTracker>,
    // Voice Activity Detection (filters silence-only recordings)
    vad: Option<Arc<dyn crate::vad::VoiceActivityDetector>>,
    // Meeting mode daemon (optional, created when meeting starts)
    meeting_daemon: Option<MeetingDaemon>,
    // Meeting state file path
    meeting_state_file_path: Option<PathBuf>,
    // Audio capture for meeting mode (dual: mic + loopback)
    meeting_audio_capture: Option<audio::DualCapture>,
    // Chunk buffers for meeting mode (separate mic and loopback)
    meeting_mic_buffer: Vec<f32>,
    meeting_loopback_buffer: Vec<f32>,
    // Meeting event receiver
    meeting_event_rx: Option<tokio::sync::mpsc::Receiver<MeetingEvent>>,
    // GTCRN speech enhancer for mic echo cancellation
    #[cfg(feature = "onnx-common")]
    speech_enhancer: Option<std::sync::Arc<audio::enhance::GtcrnEnhancer>>,
    // Media players that were paused when recording started (for resume on stop)
    paused_media_players: Vec<String>,
    // Audio streams that were ducked when recording started (for restore on recording stop)
    ducked_media_streams: Vec<audio::media::DuckedMediaStream>,
    // In-flight media volume fade, down at recording start or up at stop. Held
    // so the next duck/restore can serialize against it; see
    // `duck_media_streams` for why capturing originals mid-fade is unsafe.
    media_fade_task: Option<tokio::task::JoinHandle<()>>,
    // OS click / window-activation backend used by `capture_hovered_focus`.
    // Swappable in unit tests without hitting KWin/D-Bus.
    click_invoker: Arc<dyn output::click::ClickInvoker>,
}

impl Daemon {
    /// Create a new daemon with the given configuration
    pub fn new(config: Config, config_path: Option<PathBuf>) -> Self {
        let state_file_path = config.resolve_state_file();

        // Initialize audio feedback if enabled
        let audio_feedback = if config.audio.feedback.enabled {
            match AudioFeedback::new(&config.audio.feedback) {
                Ok(feedback) => {
                    tracing::info!(
                        "Audio feedback enabled (theme: {}, volume: {:.0}%)",
                        config.audio.feedback.theme,
                        config.audio.feedback.volume * 100.0
                    );
                    Some(feedback)
                }
                Err(e) => {
                    tracing::warn!("Failed to initialize audio feedback: {}", e);
                    None
                }
            }
        } else {
            None
        };

        // Initialize text processor
        // Pass the active engine's language so filler filtering can skip
        // words that are ordinary vocabulary there rather than disfluencies
        // (#566).
        let text_processor =
            TextProcessor::new_for_language(&config.text, config.active_language());
        if config.text.spoken_punctuation {
            tracing::info!("Spoken punctuation enabled");
        }
        if !config.text.replacements.is_empty() {
            tracing::info!(
                "Word replacements configured: {} rules",
                config.text.replacements.len()
            );
        }

        // Initialize post-processor if configured
        let post_processor = config.output.active_post_process().map(|cfg| {
            tracing::info!(
                "Post-processing enabled: command={:?}, timeout={}ms",
                cfg.command,
                cfg.timeout_ms
            );
            PostProcessor::new(cfg)
        });

        // Initialize Voice Activity Detection if enabled
        let vad = match crate::vad::create_vad(&config) {
            Ok(Some(vad)) => {
                tracing::info!(
                    "Voice Activity Detection enabled (backend: {:?}, threshold: {:.2}, min_speech: {}ms)",
                    config.vad.backend,
                    config.vad.threshold,
                    config.vad.min_speech_duration_ms
                );
                Some(Arc::from(vad))
            }
            Ok(None) => None,
            Err(e) => {
                tracing::warn!("Failed to initialize VAD, continuing without: {}", e);
                None
            }
        };

        // Meeting state file path (separate from push-to-talk state)
        let meeting_state_file_path = if state_file_path.is_some() {
            Some(Config::runtime_dir().join("meeting_state"))
        } else {
            None
        };

        Self {
            start_request: None,
            config,
            config_path,
            state_file_path,
            control_state: std::sync::Arc::new(std::sync::Mutex::new("idle".to_string())),
            pid_file_path: None,
            audio_feedback,
            text_processor,
            post_processor,
            last_dictation: None,
            level_hub: None,
            level_emitter_task: None,
            silence_tracker: None,
            is_external_trigger: false,
            streaming_drain_pump: None,
            osd_supervisor_task: None,
            model_manager: None,
            model_load_task: None,
            override_cache: None,
            override_load_task: None,
            whisper_prepare_task: None,
            pending_transcriptions: std::collections::VecDeque::new(),
            transcriber_preloaded: None,
            eager_chunk_tasks: Vec::new(),
            decode_cost: Arc::default(),
            vad,
            meeting_daemon: None,
            meeting_state_file_path,
            meeting_audio_capture: None,
            meeting_mic_buffer: Vec::new(),
            meeting_loopback_buffer: Vec::new(),
            meeting_event_rx: None,
            #[cfg(feature = "onnx-common")]
            speech_enhancer: None,
            paused_media_players: Vec::new(),
            ducked_media_streams: Vec::new(),
            media_fade_task: None,
            click_invoker: Arc::new(output::click::SystemClickInvoker),
        }
    }

    /// Play audio feedback sound if enabled
    fn play_feedback(&self, event: SoundEvent) {
        if let Some(ref feedback) = self.audio_feedback {
            feedback.play(event);
        }
    }

    /// Pause MPRIS media players if configured, storing which ones were paused
    async fn pause_media_players(&mut self) {
        if self.config.audio.pause_media {
            self.paused_media_players =
                audio::media::pause_playing_players(&self.config.audio.pause_media_ignored_players)
                    .await;
        }
    }

    /// Duck active audio streams if configured, storing original volumes
    async fn duck_media_streams(&mut self) {
        if self.config.audio.duck_media {
            // Wait out any restore still fading up. Its final write is what
            // puts the streams back at their true original volumes, and
            // enumerating before that lands would capture intermediate values
            // as the new originals — every fast toggle cycle would then store
            // a quieter baseline and media would drift down permanently.
            // Normally already finished, so this costs nothing.
            if let Some(task) = self.media_fade_task.take() {
                let _ = task.await;
            }
            let (streams, fade) = audio::media::duck_playing_audio(
                self.config.audio.duck_media_volume_percent,
                self.config.audio.duck_media_fade_ms,
            )
            .await;
            self.ducked_media_streams = streams;
            self.media_fade_task = fade;
        }
    }

    /// Restore any audio streams that were ducked at recording start
    fn restore_ducked_media_streams(&mut self) {
        if !self.ducked_media_streams.is_empty() {
            // Abort rather than await a fade still on its way down: this path
            // is synchronous, and the restore we are about to spawn ends by
            // writing the stored originals, so an interrupted duck ramp is
            // corrected either way.
            if let Some(task) = self.media_fade_task.take() {
                task.abort();
            }
            let streams = std::mem::take(&mut self.ducked_media_streams);
            self.media_fade_task = Some(tokio::spawn(audio::media::restore_ducked_audio(
                streams,
                self.config.audio.duck_media_volume_percent,
                self.config.audio.duck_media_fade_ms,
            )));
        }
    }

    /// Resume any MPRIS media players that were paused at recording start
    fn resume_media_players(&mut self) {
        if !self.paused_media_players.is_empty() {
            let players = std::mem::take(&mut self.paused_media_players);
            tokio::spawn(audio::media::resume_players(players));
        }
    }

    /// Suppress media before opening the microphone so playback cannot leak
    /// into the beginning of a recording.
    async fn suppress_recording_media(&mut self) {
        self.pause_media_players().await;
        self.duck_media_streams().await;
    }

    /// Restore media as soon as microphone capture has stopped. Transcription
    /// and text output may continue after this point without keeping playback
    /// paused or ducked.
    fn restore_recording_media(&mut self) {
        self.restore_ducked_media_streams();
        self.resume_media_players();
    }

    /// Update the state file if configured
    fn update_state(&self, state_name: &str) {
        if let Ok(mut state) = self.control_state.lock() {
            *state = state_name.to_string();
        }
        if let Some(ref path) = self.state_file_path {
            write_state_file(path, state_name);
        }

        // OSD suppression marker lifecycle. Consuming the sentinel here rather
        // than at output time is deliberate: the OSD appears when recording
        // starts, so the decision has to be made before the surface is drawn.
        // The marker survives the transcribing state and is cleared on the way
        // back to idle.
        match state_name {
            "recording" | "streaming" if read_bool_override("no_osd").unwrap_or(false) => {
                set_osd_suppressed(true);
            }
            "idle" | "stopped" => set_osd_suppressed(false),
            _ => {}
        }
    }

    /// Build a `SpeechTracker` for silence-based auto-stop, if `armed` and
    /// the feature is configured. `armed` should be `true` only for
    /// external-trigger (wake-word) sessions — see the doc comment on
    /// `silence_tracker` — never for hotkey-driven push-to-talk/toggle
    /// recordings, which already have an explicit user-driven stop.
    fn new_speech_tracker(&self, armed: bool) -> Option<audio::levels::SpeechTracker> {
        if !armed {
            return None;
        }
        self.config
            .audio
            .external_trigger_silence_timeout_secs
            .map(|timeout| {
                tracing::info!(
                    "Silence auto-stop armed for this session (timeout={:.1}s, threshold={:.1}dBFS)",
                    timeout,
                    self.config.audio.external_trigger_speech_threshold_dbfs,
                );
                audio::levels::SpeechTracker::new(
                    self.config.audio.external_trigger_speech_threshold_dbfs,
                )
            })
    }

    /// Start a batch (non-streaming) audio capture. `track_silence` arms
    /// silence-based auto-stop when the session is external-trigger and the
    /// feature is configured (see `new_speech_tracker`) — pass `false` for
    /// hotkey-driven recordings.
    async fn start_recording_capture(
        &mut self,
        track_silence: bool,
    ) -> std::result::Result<Box<dyn AudioCapture>, ()> {
        // A `record cancel` issued while idle leaves its trigger file behind,
        // and the idle-time sweep that was meant to consume it never runs:
        // its 500ms timer sits in a select! loop whose unconditional 100ms
        // poll arm recreates every timer each iteration, so the 500ms sleep
        // restarts forever. A stale trigger then kills this recording (and
        // each one after it) ~100-400ms in. Consume it here, at the single
        // point every recording path passes through, so a cancel can only
        // ever apply to a recording that was live, or already requested,
        // when it was issued (#606).
        discard_stale_cancel(self.start_request);
        crate::context::capture_at_record_start();
        // Publish preparation before the synchronous ducking hook. Capture is
        // still closed, so neither the cue nor its acoustic tail enters audio.
        self.update_state("preparing");
        if let Some(cmd) = &self.config.output.pre_recording_command {
            if let Err(e) = output::run_hook(cmd, "pre_recording").await {
                tracing::error!("Pre-recording preparation failed: {}", e);
                self.update_state("idle");
                return Err(());
            }
        }
        if let Some(ref feedback) = self.audio_feedback {
            if self.config.audio.feedback.wait_for_start_cue {
                if let Err(e) = feedback.play_start_and_wait() {
                    tracing::warn!("Start cue failed: {}", e);
                }
                let tail_ms = self.config.audio.feedback.start_cue_tail_ms;
                if tail_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(tail_ms as u64)).await;
                }
            } else {
                feedback.play(SoundEvent::RecordingStart);
            }
        }
        tracing::info!("Start cue finished; opening microphone");
        match audio::create_capture(&self.config.audio) {
            Ok(mut capture) => match capture.start().await {
                Ok(chunk_rx) => {
                    self.is_external_trigger = track_silence;
                    let speech_tracker = self.new_speech_tracker(track_silence);
                    self.silence_tracker = speech_tracker.clone();

                    // Cancel any prior emitter (defensive; should be idle).
                    if let Some(handle) = self.level_emitter_task.take() {
                        handle.abort();
                    }
                    let handle = if let Some(hub) = &self.level_hub {
                        Some(audio::levels::spawn_emitter_with_streaming_tap(
                            chunk_rx,
                            hub.frame_sink(),
                            None,
                            speech_tracker,
                        ))
                    } else {
                        // No OSD sink. If silence tracking is armed it still
                        // needs a consumer for chunk_rx — otherwise it'd
                        // just be dropped, matching the pre-tracking
                        // behaviour when tracking isn't armed either.
                        speech_tracker
                            .map(|tracker| audio::levels::spawn_silence_tracker(chunk_rx, tracker))
                    };
                    if let Some(handle) = handle {
                        self.level_emitter_task = Some(handle);
                    }
                    Ok(capture)
                }
                Err(e) => {
                    self.update_state("idle");
                    tracing::error!("Failed to start audio: {}", e);
                    self.play_feedback(SoundEvent::Error);
                    Err(())
                }
            },
            Err(e) => {
                self.update_state("idle");
                tracing::error!("Failed to create audio capture: {}", e);
                self.play_feedback(SoundEvent::Error);
                Err(())
            }
        }
    }

    /// Stop the level emitter task (if running). The capture's chunk
    /// receiver will close when the capture itself is dropped, which would
    /// also end the emitter naturally — this just tightens the loop on
    /// state transitions.
    fn stop_level_emitter(&mut self) {
        if let Some(handle) = self.level_emitter_task.take() {
            handle.abort();
        }
    }

    /// File-mode delivery with the daemon's clipboard fallback. Tells the
    /// user when the transcript didn't land at the path they asked for.
    async fn deliver_file_output(&self, path: &Path, text: &str) -> FileDelivery {
        let cfg = &self.config.output;
        let fallback = if cfg.fallback_to_clipboard {
            let mut clipboard = cfg.clone();
            clipboard.mode = OutputMode::Clipboard;
            output::create_output_chain(&clipboard)
        } else {
            Vec::new()
        };
        let delivery = deliver_to_file(path, text, cfg, &fallback).await;
        match &delivery {
            FileDelivery::Written => {}
            FileDelivery::FellBack(err) => {
                notification::send(
                    "Voxtype",
                    &format!(
                        "Could not write {}: {}. Transcription copied to the clipboard instead.",
                        path.display(),
                        err
                    ),
                )
                .await
            }
            FileDelivery::Lost(err) => {
                notification::send(
                    "Voxtype",
                    &format!(
                        "Could not write {}: {}. The transcription was not saved.",
                        path.display(),
                        err
                    ),
                )
                .await
            }
        }
        delivery
    }

    /// Resolve the file-output target path for a recording, if any.
    ///
    /// Priority: 1. CLI `--file=path`, 2. CLI `--file` (config's
    /// `file_path`), 3. profile `output_mode = "file"`, 4. config
    /// `mode = "file"`. Shared by the classic (batch) transcription path
    /// and the streaming path so a `--file=` override behaves the same
    /// regardless of which one `[whisper] streaming` selects — before
    /// this was factored out, only the classic path consulted it, so a
    /// streaming session silently ignored `--file=` and typed at the
    /// cursor instead.
    fn resolve_file_output_path(
        &self,
        output_override: &Option<OutputOverride>,
        profile_output_mode: Option<OutputMode>,
    ) -> Option<PathBuf> {
        match output_override {
            // CLI --file=path.txt
            Some(OutputOverride::FileWithPath(path)) => Some(path.clone()),
            // CLI --file (no path) - use config's file_path
            Some(OutputOverride::Mode(OutputMode::File)) => self.config.output.file_path.clone(),
            // Profile specifies file mode
            None if profile_output_mode == Some(OutputMode::File) => {
                self.config.output.file_path.clone()
            }
            // Config mode = "file" (no CLI override)
            None if self.config.output.mode == OutputMode::File => {
                self.config.output.file_path.clone()
            }
            _ => None,
        }
    }

    /// Attempt to start a streaming transcription session.
    ///
    /// Returns `true` and populates the streaming locals on success. Returns
    /// `false` (and does nothing) when:
    /// - the preloaded transcriber is `None` (e.g., on_demand_loading without
    ///   a successful background load yet);
    /// - the preloaded transcriber's `as_streaming()` returns `None`;
    /// - audio capture or `start_stream` fail.
    ///
    /// On `false`, callers should fall through to the existing batch
    /// recording path.
    #[allow(clippy::too_many_arguments)]
    async fn try_start_streaming(
        &mut self,
        state: &mut State,
        audio_capture: &mut Option<Box<dyn AudioCapture>>,
        streaming_handle: &mut Option<StreamHandle>,
        streaming_session: &mut Option<StreamingSession>,
        streaming_chain: &mut Option<Vec<Box<dyn TextOutput>>>,
        model_override: Option<String>,
        track_silence: bool,
    ) -> bool {
        // Same stale-trigger hazard as start_recording_capture: Streaming is
        // an is_recording() state, so a leftover cancel file would kill the
        // session moments after it starts. See #606.
        discard_stale_cancel(self.start_request);
        // An override model has its own transcriber, which records in batch
        // mode; streaming would run the default model instead.
        if let Some(name) = model_override.as_deref() {
            if matches!(
                model_catalog::override_route(&self.config, name),
                Ok(model_catalog::OverrideRoute::Separate { .. })
            ) {
                return false;
            }
        }
        // Clone out of the field so the borrow doesn't overlap the
        // `&mut self` capture start below.
        let Some(transcriber) = self.transcriber_preloaded.clone() else {
            return false;
        };
        if transcriber.as_streaming().is_none() {
            return false;
        }

        let (capture, samples_rx) = match self.start_streaming_capture(track_silence).await {
            Ok(v) => v,
            Err(()) => return false,
        };

        let streaming = transcriber.as_streaming().expect("checked above");
        let handle = match streaming.start_stream(samples_rx) {
            Ok(h) => h,
            Err(e) => {
                tracing::error!("Failed to start streaming session: {}", e);
                self.play_feedback(SoundEvent::Error);
                // Drop the capture cleanly; ignore final samples.
                let mut c = capture;
                let _ = c.stop().await;
                return false;
            }
        };

        // A `--file=path` (or config/`mode = "file"`) override means this
        // session accumulates into `finalized_text` instead of typing —
        // see the Partial/Final/Replace arms in the event pump, gated on
        // `file_output_path`. The chain is still built normally; it's
        // simply unused for a file-output session.
        let output_override = read_output_mode_override();
        let file_output_path = self.resolve_file_output_path(&output_override, None);

        *audio_capture = Some(capture);
        *streaming_handle = Some(handle);
        let mut session = StreamingSession::with_output_config(&self.config.output);
        if file_output_path.is_none() && self.should_capture_focus_for(&output_override, None) {
            session.set_captured_focus(self.capture_hovered_focus().await);
        }
        *streaming_session = Some(session);
        *streaming_chain = Some(output::create_output_chain(&self.config.output));
        *state = State::Streaming {
            started_at: std::time::Instant::now(),
            model_override,
            partial_buffer: String::new(),
            finalized_text: String::new(),
            typed_chars: 0,
            file_output_path,
        };
        self.update_state("streaming");
        self.play_feedback(SoundEvent::RecordingStart);

        if let Some(cmd) = &self.config.output.pre_recording_command {
            if let Err(e) = output::run_hook(cmd, "pre_recording").await {
                tracing::warn!("{}", e);
            }
        }

        if self.config.output.notification.on_recording_start {
            send_notification(
                "Streaming Active",
                "Listening...",
                self.config.output.notification.show_engine_icon,
                self.config.engine,
                &self.config.output.notification.urgency,
            )
            .await;
        }

        true
    }

    /// End an external-trigger (SIGUSR1 / `record start`) session that is
    /// being stopped on *any* path — the caller's own `record stop`, the
    /// silence timeout, the hard `max_duration_secs` cap, or a cancel — so
    /// the integration that started the recording is told it ended (it may
    /// not be the one that decided to stop it). Disarms the silence tracker
    /// and clears `is_external_trigger` unconditionally.
    ///
    /// `was_recording` gates whether the hook fires: pass `state.is_recording()`
    /// captured *before* mutating state. A stale `is_external_trigger` from an
    /// already-ended session (e.g. one cancelled outside
    /// `stop_active_recording`) must not fire the hook for an unrelated later
    /// SIGUSR2 that arrives while idle.
    async fn end_external_session(&mut self, was_recording: bool) {
        self.silence_tracker = None;
        let was_external = self.is_external_trigger && was_recording;
        self.is_external_trigger = false;
        if was_external {
            if let Some(cmd) = self.config.audio.external_trigger_stop_command.clone() {
                if let Err(e) = output::run_hook(&cmd, "external_trigger_stop").await {
                    tracing::warn!("{}", e);
                }
            }
        }
    }

    /// Stop whatever recording is currently active — streaming, batch
    /// (`State::Recording`), or eager — and hand it off to transcription.
    /// Shared by the SIGUSR2 handler (explicit `record stop` / compositor
    /// keybinding) and the silence-timeout auto-stop, which need identical
    /// per-state-variant stop behavior; the only difference between them is
    /// *why* the stop fired, not what happens next.
    async fn stop_active_recording(
        &mut self,
        state: &mut State,
        audio_capture: &mut Option<Box<dyn AudioCapture>>,
        streaming_session: &mut Option<StreamingSession>,
        streaming_chain: &mut Option<Vec<Box<dyn TextOutput>>>,
        eager_transcriber: &mut Option<Arc<dyn Transcriber>>,
    ) {
        // Notify an external-trigger caller that this session is ending,
        // regardless of why (stop, silence timeout, hard timeout) — it may
        // not be the one that decided to stop it — and disarm silence
        // tracking for the next session. Gated on the recording actually
        // being active: SIGUSR2 can arrive while idle, and a stale
        // `is_external_trigger` from an earlier session must not fire the
        // hook for an unrelated later signal.
        self.end_external_session(state.is_recording()).await;

        if state.is_streaming() {
            // File-output sessions (`--file=path`) have nowhere to leak
            // into — they accumulate text instead of typing it (see the
            // event pump) — so the disown-on-stop protection below
            // doesn't apply; disowning here would just silently drop
            // whatever the backend was still draining, and end_streaming
            // would then write an empty file. Let it drain normally so
            // end_streaming can write the real text.
            let file_output = matches!(
                &*state,
                State::Streaming {
                    file_output_path: Some(_),
                    ..
                }
            );
            if file_output {
                tracing::info!("Stopping streaming session (file output); closing capture");
                self.stop_streaming_capture(audio_capture).await;
            } else {
                // Capture/lock the hovered target right as the selector finishes
                // so late trailing finals drain into the recalled window instead
                // of being dropped or leaking into an unrelated window.
                let mut locked = streaming_session
                    .as_ref()
                    .is_some_and(|s| s.has_captured_focus());
                if !locked && self.should_capture_focus_for(&None, None) {
                    let captured = self.capture_hovered_focus().await;
                    locked = captured.is_some();
                    if let Some(s) = streaming_session.as_mut() {
                        s.set_captured_focus(captured);
                    }
                }
                self.stop_streaming_capture(audio_capture).await;
                if locked {
                    tracing::info!(
                        "Stopping streaming session; draining late finals into recalled target"
                    );
                } else {
                    tracing::info!(
                        "Stopping streaming session; closing capture and disowning session"
                    );
                    *streaming_session = None;
                    *streaming_chain = None;
                }
            }
        } else if let State::Recording { model_override, .. } = &*state {
            let model_override = model_override.clone();

            self.start_transcription_task(state, audio_capture, model_override)
                .await;
        } else if state.is_eager_recording() {
            self.start_eager_finalization_task(state, audio_capture, eager_transcriber)
                .await;
        }
    }

    /// End a streaming session gracefully (called when the backend emits
    /// `Ended`, or as a teardown after an error). Stops audio capture, awaits
    /// the backend task, and drops the session locals.
    /// Start the OSD "draining" pump that publishes silent frames at
    /// ~30 Hz to keep the visualizer on screen while the streaming
    /// backend is flushing pending finals after the mic has stopped.
    /// No-op if the pump is already running or the OSD level hub is
    /// disabled.
    fn start_streaming_drain_pump(&mut self) {
        if self.streaming_drain_pump.is_some() {
            return;
        }
        if let Some(hub) = &self.level_hub {
            self.streaming_drain_pump = Some(audio::levels::spawn_silence_pump(hub.frame_sink()));
        }
    }

    /// Cut audio flow to the streaming backend immediately. Aborts the
    /// chunk-rx → streaming_tx pump so any samples still in the audio
    /// capture's buffer never reach the backend — without this, the
    /// ~50–100ms of residual samples between the user's stop press and
    /// the actual mic shutdown leak in as low-level noise and cause
    /// hallucinated trailing tokens.
    fn cut_streaming_audio(&mut self) {
        if let Some(handle) = self.level_emitter_task.take() {
            handle.abort();
        }
    }

    /// Abort the OSD draining pump (if running) so the visualizer can
    /// fade out on its idle timer once the session is fully closed.
    fn stop_streaming_drain_pump(&mut self) {
        if let Some(h) = self.streaming_drain_pump.take() {
            h.abort();
        }
    }

    /// Early-stop the streaming capture: cut audio flow to the backend,
    /// start the OSD silence pump so the visualizer stays alive during
    /// drain, and stop the mic. Leaves `streaming_session`/`_chain` for
    /// the caller to disown (or keep, to receive trailing finals).
    async fn stop_streaming_capture(&mut self, audio_capture: &mut Option<Box<dyn AudioCapture>>) {
        self.cut_streaming_audio();
        self.start_streaming_drain_pump();
        if let Some(mut c) = audio_capture.take() {
            let _ = c.stop().await;
        }
        self.restore_recording_media();
    }

    async fn end_streaming(
        &mut self,
        state: &mut State,
        audio_capture: &mut Option<Box<dyn AudioCapture>>,
        streaming_handle: &mut Option<StreamHandle>,
        streaming_session: &mut Option<StreamingSession>,
        streaming_chain: &mut Option<Vec<Box<dyn TextOutput>>>,
    ) {
        if let Some(mut c) = audio_capture.take() {
            let _ = c.stop().await;
        }
        self.restore_recording_media();
        if let Some(h) = streaming_handle.take() {
            // Don't error on join failure; the task may have already
            // completed. We drop events implicitly here.
            let _ = h.task.await;
        }
        self.stop_streaming_drain_pump();

        // File-output sessions (`--file=path`) never typed anything as
        // they went — see the event pump's `file_output` branch — so the
        // accumulated text only exists in the session. Write it out now,
        // before the session is dropped below. Mirrors the classic
        // (non-streaming) path's file handling: the output hooks wrap the
        // write and a failed write falls back to the clipboard.
        let file_output_path = match &state {
            State::Streaming {
                file_output_path, ..
            } => file_output_path.clone(),
            _ => None,
        };
        if let Some(output_path) = file_output_path {
            // Fold any leftover `partial` in first: the sliding-window
            // engine can confirm a whole short utterance as a single
            // Partial mid-session and leave nothing for `final_flush` to
            // send as Final, which would otherwise strand that text in
            // `partial` and write an empty file despite a correct
            // transcription. See `finalize_pending_partial`.
            if let Some(s) = streaming_session.as_mut() {
                s.finalize_pending_partial();
            }
            let final_text = streaming_session
                .as_ref()
                .map(|s| s.finalized_text().to_string())
                .unwrap_or_default();
            *streaming_session = None;
            *streaming_chain = None;

            // The session accumulated raw engine output (the event pump's
            // file_output branches deliberately skip per-segment
            // processing), so this is where the transcript becomes final:
            // apply replacements and spoken punctuation over the whole
            // text, same as the batch path does before writing (#669).
            let final_text = self.text_processor.process(&final_text);

            match self.deliver_file_output(&output_path, &final_text).await {
                FileDelivery::Written => {
                    let mode_str = match self.config.output.file_mode {
                        FileMode::Overwrite => "wrote",
                        FileMode::Append => "appended",
                    };
                    tracing::info!("{} streamed transcription to {:?}", mode_str, output_path);
                    self.play_feedback(SoundEvent::TranscriptionComplete);
                }
                FileDelivery::FellBack(_) => self.play_feedback(SoundEvent::TranscriptionComplete),
                FileDelivery::Lost(_) => self.play_feedback(SoundEvent::Error),
            }

            *state = State::Idle;
            self.update_state("idle");
            return;
        }

        *streaming_session = None;
        *streaming_chain = None;

        self.play_feedback(SoundEvent::TranscriptionComplete);

        if let Some(cmd) = &self.config.output.post_output_command {
            if let Err(e) = output::run_hook(cmd, "post_output").await {
                tracing::warn!("{}", e);
            }
        }

        *state = State::Idle;
        self.update_state("idle");
    }

    /// Carry out a `voxtype record cancel` trigger against whatever session is
    /// live: discard a recording (batch, eager, or streaming) or abort a
    /// transcription. The caller has already consumed the trigger file.
    #[allow(clippy::too_many_arguments)]
    async fn cancel_requested_session(
        &mut self,
        state: &mut State,
        audio_capture: &mut Option<Box<dyn AudioCapture>>,
        streaming_handle: &mut Option<StreamHandle>,
        streaming_session: &mut Option<StreamingSession>,
        streaming_chain: &mut Option<Vec<Box<dyn TextOutput>>>,
        eager_transcriber: &mut Option<Arc<dyn Transcriber>>,
    ) {
        if state.is_streaming() {
            tracing::info!("Recording cancelled");
            self.end_external_session(true).await;
            self.cancel_streaming_to_idle(
                state,
                audio_capture,
                streaming_handle,
                streaming_session,
                streaming_chain,
                "Recording discarded",
            )
            .await;
            return;
        }

        if state.is_recording() {
            tracing::info!("Recording cancelled");

            // Stop recording and discard audio
            if let Some(mut capture) = audio_capture.take() {
                let _ = capture.stop().await;
            }
            self.restore_recording_media();

            // Cancel any pending model load task
            if let Some(task) = self.model_load_task.take() {
                task.abort();
            }

            // Cancel any pending eager chunk tasks
            for (_, task) in self.eager_chunk_tasks.drain(..) {
                task.abort();
            }

            if let State::EagerRecording {
                accumulated_audio,
                chunk_results,
                chunks_sent,
                tasks_in_flight,
                ..
            } = state
            {
                accumulated_audio.clear();
                chunk_results.clear();
                *chunks_sent = 0;
                *tasks_in_flight = 0;
            }

            discard_recording_overrides();
            // A cancelled external-trigger session is still an ended
            // session — tell the caller and disarm tracking.
            self.end_external_session(true).await;
            *state = State::Idle;
            *eager_transcriber = None;
            self.update_state("idle");
            self.play_feedback(SoundEvent::Cancelled);

            // Run post_output_command to reset compositor submap
            if let Some(cmd) = &self.config.output.post_output_command {
                if let Err(e) = output::run_hook(cmd, "post_output").await {
                    tracing::warn!("{}", e);
                }
            }

            end_recording_notification(
                "Cancelled",
                "Recording discarded",
                &self.config.output.notification,
                self.config.engine,
            )
            .await;
            return;
        }

        if matches!(state, State::Transcribing { .. }) || !self.pending_transcriptions.is_empty() {
            tracing::info!("Transcription cancelled");

            // Abort all in-flight transcription tasks and discard their recall targets.
            self.abort_pending_transcriptions();

            discard_recording_overrides();
            *state = State::Idle;
            self.update_state("idle");
            self.play_feedback(SoundEvent::Cancelled);

            // Run post_output_command to reset compositor submap
            if let Some(cmd) = &self.config.output.post_output_command {
                if let Err(e) = output::run_hook(cmd, "post_output").await {
                    tracing::warn!("{}", e);
                }
            }

            end_recording_notification(
                "Cancelled",
                "Transcription aborted",
                &self.config.output.notification,
                self.config.engine,
            )
            .await;
        }
    }

    /// Cancel an active streaming session: signal the backend, drop capture,
    /// rewind any typed text, and reset to idle (with cancel feedback +
    /// notification).
    #[allow(clippy::too_many_arguments)]
    async fn cancel_streaming_to_idle(
        &mut self,
        state: &mut State,
        audio_capture: &mut Option<Box<dyn AudioCapture>>,
        streaming_handle: &mut Option<StreamHandle>,
        streaming_session: &mut Option<StreamingSession>,
        streaming_chain: &mut Option<Vec<Box<dyn TextOutput>>>,
        notification_body: &str,
    ) {
        let backend_task = streaming_handle.take().map(|h| {
            let _ = h.cancel.send(());
            h.task
        });
        self.cut_streaming_audio();
        if let Some(mut c) = audio_capture.take() {
            let _ = c.stop().await;
        }
        self.restore_recording_media();
        if let Some(task) = backend_task {
            let _ = task.await;
        }
        if let Some(s) = streaming_session.as_mut() {
            if let Err(e) = s.rewind().await {
                tracing::warn!("Streaming rewind failed: {}", e);
            }
        }
        self.stop_streaming_drain_pump();
        *streaming_session = None;
        *streaming_chain = None;

        discard_recording_overrides();
        *state = State::Idle;
        self.update_state("idle");
        self.play_feedback(SoundEvent::Cancelled);

        if let Some(cmd) = &self.config.output.post_output_command {
            if let Err(e) = output::run_hook(cmd, "post_output").await {
                tracing::warn!("{}", e);
            }
        }

        if self.config.output.notification.on_recording_stop {
            send_notification(
                "Cancelled",
                notification_body,
                self.config.output.notification.show_engine_icon,
                self.config.engine,
                &self.config.output.notification.urgency,
            )
            .await;
        }
    }

    /// Start a streaming-mode audio capture.
    ///
    /// Like [`start_recording_capture`] but additionally returns a receiver
    /// of audio chunks for the streaming transcription backend to consume.
    /// The OSD level emitter still runs and gets the same chunk stream
    /// (when `level_hub` is configured), so streaming and the audio-level
    /// OSD coexist without contention on the capture's mpsc.
    ///
    /// Returns `(capture, streaming_samples_rx)` on success.
    async fn start_streaming_capture(
        &mut self,
        track_silence: bool,
    ) -> std::result::Result<(Box<dyn AudioCapture>, tokio::sync::mpsc::Receiver<Vec<f32>>), ()>
    {
        match audio::create_capture(&self.config.audio) {
            Ok(mut capture) => match capture.start().await {
                Ok(chunk_rx) => {
                    // Bounded; backed-up streaming backend drops chunks
                    // rather than back-pressuring the capture.
                    let (streaming_tx, streaming_rx) = tokio::sync::mpsc::channel::<Vec<f32>>(64);

                    if let Some(handle) = self.level_emitter_task.take() {
                        handle.abort();
                    }
                    self.is_external_trigger = track_silence;
                    let speech_tracker = self.new_speech_tracker(track_silence);
                    self.silence_tracker = speech_tracker.clone();
                    let handle = if let Some(hub) = &self.level_hub {
                        audio::levels::spawn_emitter_with_streaming_tap(
                            chunk_rx,
                            hub.frame_sink(),
                            Some(streaming_tx),
                            speech_tracker,
                        )
                    } else {
                        // No OSD: still need to drive chunk_rx → streaming_tx,
                        // and optionally bucket for silence tracking too.
                        tokio::spawn(async move {
                            let mut rx = chunk_rx;
                            let mut bucketer = audio::levels::LevelBucketer::new();
                            let mut out = Vec::with_capacity(8);
                            while let Some(chunk) = rx.recv().await {
                                if let Some(tracker) = &speech_tracker {
                                    out.clear();
                                    bucketer.push(&chunk, &mut out);
                                    for frame in out.drain(..) {
                                        tracker.observe(frame.peak_dbfs).await;
                                    }
                                }
                                if let Err(e) = streaming_tx.try_send(chunk) {
                                    // Backend slow or gone; drop and keep going.
                                    tracing::trace!("streaming sample tap try_send failed: {}", e);
                                }
                            }
                        })
                    };
                    self.level_emitter_task = Some(handle);
                    Ok((capture, streaming_rx))
                }
                Err(e) => {
                    tracing::error!("Failed to start audio: {}", e);
                    self.play_feedback(SoundEvent::Error);
                    Err(())
                }
            },
            Err(e) => {
                tracing::error!("Failed to create audio capture: {}", e);
                self.play_feedback(SoundEvent::Error);
                Err(())
            }
        }
    }

    /// Get the model ready while the user speaks: start an on-demand load,
    /// or warm the preloaded transcriber (spawning the gpu_isolation worker).
    /// An override the active transcriber can't serve loads its own instead.
    fn prepare_for_recording(&mut self, model_override: Option<&str>) {
        if let Some(name) = model_override {
            if let Ok(model_catalog::OverrideRoute::Separate { engine, model }) =
                model_catalog::override_route(&self.config, name)
            {
                self.start_override_load(name, engine, &model);
                return;
            }
        }

        if self.config.on_demand_loading() {
            // Start model loading in background
            match self.config.engine {
                crate::config::TranscriptionEngine::Whisper => {
                    let config = self.config.whisper.clone();
                    let config_path = self.config_path.clone();
                    let model_to_load = model_override.map(str::to_string);
                    self.model_load_task = Some(tokio::task::spawn_blocking(move || {
                        let mut temp_manager = ModelManager::new(&config, config_path);
                        temp_manager.get_transcriber(model_to_load.as_deref())
                    }));
                }
                crate::config::TranscriptionEngine::Parakeet
                | crate::config::TranscriptionEngine::Moonshine
                | crate::config::TranscriptionEngine::SenseVoice
                | crate::config::TranscriptionEngine::Paraformer
                | crate::config::TranscriptionEngine::Dolphin
                | crate::config::TranscriptionEngine::Omnilingual
                | crate::config::TranscriptionEngine::Cohere
                | crate::config::TranscriptionEngine::OpenVino
                | crate::config::TranscriptionEngine::Soniox => {
                    let config = self.config.clone();
                    self.model_load_task = Some(tokio::task::spawn_blocking(move || {
                        crate::transcribe::create_transcriber(&config).map(Arc::from)
                    }));
                }
            }
            tracing::debug!("Started background model loading");
        } else {
            // Prepare model (spawns subprocess for gpu_isolation mode)
            match self.config.engine {
                crate::config::TranscriptionEngine::Whisper => {
                    if let Some(ref mut mm) = self.model_manager {
                        match mm.prepare_model(model_override) {
                            Ok(handle) => {
                                self.whisper_prepare_task = handle;
                            }
                            Err(e) => {
                                tracing::warn!("Failed to prepare model: {}", e);
                            }
                        }
                    }
                }
                crate::config::TranscriptionEngine::Parakeet
                | crate::config::TranscriptionEngine::Moonshine
                | crate::config::TranscriptionEngine::SenseVoice
                | crate::config::TranscriptionEngine::Paraformer
                | crate::config::TranscriptionEngine::Dolphin
                | crate::config::TranscriptionEngine::Omnilingual
                | crate::config::TranscriptionEngine::Cohere
                | crate::config::TranscriptionEngine::OpenVino
                | crate::config::TranscriptionEngine::Soniox => {
                    if let Some(ref t) = self.transcriber_preloaded {
                        let transcriber = t.clone();
                        tokio::task::spawn_blocking(move || {
                            transcriber.prepare();
                        });
                    }
                }
            }
        }
    }

    /// Reject an unusable `--model` override before recording starts, so the
    /// user hears the error now rather than after speaking.
    async fn accept_model_override(&self, model_override: Option<&str>) -> bool {
        let Some(name) = model_override else {
            return true;
        };
        match model_catalog::override_route(&self.config, name) {
            Ok(_) => true,
            Err(problem) => {
                self.report_override_problem(&problem).await;
                false
            }
        }
    }

    /// Tell the user a recording was discarded because VAD heard no speech.
    /// Logged at info and notified (unless `on_no_speech` is off): at debug
    /// it read as a hang, since nothing else happens after the stop.
    async fn report_no_speech(&self, result: &crate::vad::VadResult) {
        tracing::info!(
            "No speech detected ({:.2}s above threshold, {:.1}% of the recording, avg rms {:.4}); \
             discarding the recording",
            result.speech_duration_secs,
            result.speech_ratio * 100.0,
            result.rms_energy
        );
        self.play_feedback(SoundEvent::Cancelled);
        if self.config.output.notification.on_no_speech {
            send_notification(
                "Voxtype: No speech detected",
                "Nothing was transcribed. If you were speaking, your microphone level may be too low.",
                self.config.output.notification.show_engine_icon,
                self.config.engine,
                &self.config.output.notification.urgency,
            )
            .await;
        }
    }

    async fn report_override_problem(&self, problem: &str) {
        tracing::error!("Model override failed: {}", problem);
        self.play_feedback(SoundEvent::Error);
        send_notification(
            "Voxtype: Model Override Failed",
            problem,
            self.config.output.notification.show_engine_icon,
            self.config.engine,
            &self.config.output.notification.urgency,
        )
        .await;
    }

    /// Start building the override's transcriber in the background so it's
    /// ready by the time the recording stops.
    fn start_override_load(
        &mut self,
        name: &str,
        engine: crate::config::TranscriptionEngine,
        model: &str,
    ) {
        if let Some((cached, transcriber)) = &self.override_cache {
            if cached == name {
                let transcriber = transcriber.clone();
                tokio::task::spawn_blocking(move || transcriber.prepare());
                return;
            }
        }
        if matches!(&self.override_load_task, Some((pending, _)) if pending == name) {
            return;
        }
        tracing::info!("Loading {:?} model '{}' for this recording", engine, model);
        let config = override_config(&self.config, engine, model);
        self.override_load_task = Some((
            name.to_string(),
            tokio::task::spawn_blocking(move || {
                let transcriber: Arc<dyn Transcriber> =
                    Arc::from(crate::transcribe::create_transcriber(&config)?);
                transcriber.prepare();
                Ok(transcriber)
            }),
        ));
    }

    /// The override transcriber once it's loaded, without waiting for it.
    /// Eager chunking polls this during recording.
    async fn ready_override(&mut self, name: &str) -> Option<Arc<dyn Transcriber>> {
        if let Some((cached, transcriber)) = &self.override_cache {
            if cached == name {
                return Some(transcriber.clone());
            }
        }
        let finished = matches!(
            &self.override_load_task,
            Some((pending, task)) if pending == name && task.is_finished()
        );
        if !finished {
            return None;
        }
        let (_, task) = self.override_load_task.take()?;
        match task.await {
            Ok(Ok(transcriber)) => {
                self.override_cache = Some((name.to_string(), transcriber.clone()));
                Some(transcriber)
            }
            // Recording stop retries the load and reports the failure once.
            Ok(Err(e)) => {
                tracing::debug!("Override model '{}' failed to load: {}", name, e);
                None
            }
            Err(e) => {
                tracing::debug!("Override model '{}' load task panicked: {}", name, e);
                None
            }
        }
    }

    /// The transcriber for an override the active engine can't serve: the
    /// cached one, the load started at recording start, or a fresh build.
    async fn override_transcriber(
        &mut self,
        name: &str,
        engine: crate::config::TranscriptionEngine,
        model: &str,
    ) -> std::result::Result<Arc<dyn Transcriber>, ()> {
        let on_demand = self.config.on_demand_loading();
        if matches!(&self.override_cache, Some((cached, _)) if cached == name) {
            let (key, transcriber) = self.override_cache.take().expect("matched above");
            if !on_demand {
                self.override_cache = Some((key, transcriber.clone()));
            }
            return Ok(transcriber);
        }
        let task = match self.override_load_task.take() {
            Some((pending, task)) if pending == name => task,
            _ => {
                let config = override_config(&self.config, engine, model);
                tokio::task::spawn_blocking(move || {
                    crate::transcribe::create_transcriber(&config).map(Arc::from)
                })
            }
        };
        match task.await {
            Ok(Ok(transcriber)) => {
                // On-demand loading frees models after use; honor that here.
                if !on_demand {
                    self.override_cache = Some((name.to_string(), transcriber.clone()));
                }
                Ok(transcriber)
            }
            Ok(Err(e)) => {
                self.report_override_problem(&format!("Could not load model '{name}': {e}"))
                    .await;
                Err(())
            }
            Err(e) => {
                self.report_override_problem(&format!("Loading model '{name}' panicked: {e}"))
                    .await;
                Err(())
            }
        }
    }

    /// Get the transcriber for the current recording session
    ///
    /// For on-demand loading: waits for the background model load task to complete
    /// For preloaded models: returns the preloaded transcriber (Parakeet) or gets from model manager (Whisper)
    /// A `--model` override the active transcriber can't serve gets its own.
    ///
    /// Returns Ok(transcriber) on success, Err(()) if an error occurred and caller should skip to next iteration
    async fn get_transcriber_for_recording(
        &mut self,
        model_override: Option<&str>,
    ) -> std::result::Result<Arc<dyn Transcriber>, ()> {
        if let Some(name) = model_override {
            match model_catalog::override_route(&self.config, name) {
                Ok(model_catalog::OverrideRoute::Separate { engine, model }) => {
                    let transcriber = self.override_transcriber(name, engine, &model).await?;
                    tracing::info!(
                        "Transcribing with override model '{}' ({:?} engine)",
                        name,
                        engine
                    );
                    return Ok(transcriber);
                }
                Ok(_) => {}
                Err(problem) => {
                    self.report_override_problem(&problem).await;
                    return Err(());
                }
            }
        }
        if self.config.on_demand_loading() {
            // Wait for background model load task
            if let Some(task) = self.model_load_task.take() {
                match task.await {
                    Ok(Ok(transcriber)) => {
                        tracing::info!("Model loaded successfully");
                        Ok(transcriber)
                    }
                    Ok(Err(e)) => {
                        tracing::error!("Model loading failed: {}", e);
                        self.play_feedback(SoundEvent::Error);
                        Err(())
                    }
                    Err(e) => {
                        tracing::error!("Model loading task panicked: {}", e);
                        self.play_feedback(SoundEvent::Error);
                        Err(())
                    }
                }
            } else {
                tracing::error!("No model loading task found");
                self.play_feedback(SoundEvent::Error);
                Err(())
            }
        } else {
            // Use preloaded transcriber based on engine type
            match self.config.engine {
                crate::config::TranscriptionEngine::Parakeet
                | crate::config::TranscriptionEngine::Moonshine
                | crate::config::TranscriptionEngine::SenseVoice
                | crate::config::TranscriptionEngine::Paraformer
                | crate::config::TranscriptionEngine::Dolphin
                | crate::config::TranscriptionEngine::Omnilingual
                | crate::config::TranscriptionEngine::Cohere
                | crate::config::TranscriptionEngine::OpenVino
                | crate::config::TranscriptionEngine::Soniox => {
                    if let Some(t) = self.transcriber_preloaded.clone() {
                        Ok(t)
                    } else {
                        // Empty on the non-on-demand path means the panic
                        // recovery discarded a poisoned instance (#643).
                        // Re-create rather than error so one bad recording
                        // doesn't disable every one after it.
                        tracing::info!("Transcriber not loaded; creating a fresh instance");
                        let config = self.config.clone();
                        let created = tokio::task::spawn_blocking(move || {
                            crate::transcribe::create_transcriber(&config)
                        })
                        .await;
                        match created {
                            Ok(Ok(t)) => {
                                let t: Arc<dyn Transcriber> = Arc::from(t);
                                self.transcriber_preloaded = Some(t.clone());
                                self.decode_cost.reset();
                                self.spawn_decode_calibration();
                                Ok(t)
                            }
                            Ok(Err(e)) => {
                                tracing::error!("Failed to re-create transcriber: {}", e);
                                self.play_feedback(SoundEvent::Error);
                                Err(())
                            }
                            Err(e) => {
                                tracing::error!("Transcriber creation task panicked: {}", e);
                                self.play_feedback(SoundEvent::Error);
                                Err(())
                            }
                        }
                    }
                }
                crate::config::TranscriptionEngine::Whisper => {
                    // Wait for the gpu_isolation worker to finish preparing
                    // (model load) before we hand the transcriber to the
                    // recording stop path. Otherwise transcribe() would race
                    // with the in-flight prepare and spawn a second worker.
                    if let Some(task) = self.whisper_prepare_task.take() {
                        if let Err(e) = task.await {
                            tracing::warn!("Whisper prepare task failed: {}", e);
                        }
                    }
                    if let Some(ref mut mm) = self.model_manager {
                        match mm.get_prepared_transcriber(model_override) {
                            Ok(t) => Ok(t),
                            Err(e) => {
                                tracing::error!("Failed to get transcriber: {}", e);
                                self.play_feedback(SoundEvent::Error);
                                Err(())
                            }
                        }
                    } else {
                        tracing::error!("Model manager not initialized");
                        self.play_feedback(SoundEvent::Error);
                        Err(())
                    }
                }
            }
        }
    }

    /// Update the meeting state file if configured
    fn update_meeting_state(&self, state_name: &str, meeting_id: Option<&str>) {
        if let Some(ref path) = self.meeting_state_file_path {
            write_meeting_state_file(path, state_name, meeting_id);
        }
    }

    /// Start a new meeting
    async fn start_meeting(
        &mut self,
        title: Option<String>,
        diarization_override: Option<String>,
    ) -> Result<()> {
        if self.meeting_daemon.is_some() {
            tracing::warn!("Meeting already in progress");
            return Ok(());
        }

        // CLI override (validated against ["simple", "ml"] by clap) wins over config.
        let backend = diarization_override
            .clone()
            .unwrap_or_else(|| self.config.meeting.diarization.backend.clone());

        // Create meeting config from main config
        tracing::debug!(
            "Diarization config: enabled={}, backend={} (override={:?})",
            self.config.meeting.diarization.enabled,
            backend,
            diarization_override
        );
        let diarization_config = if self.config.meeting.diarization.enabled {
            Some(meeting::diarization::DiarizationConfig {
                enabled: true,
                backend,
                max_speakers: self.config.meeting.diarization.max_speakers,
                min_segment_ms: self.config.meeting.diarization.min_segment_ms,
                model_path: self.config.meeting.diarization.model_path.clone(),
                similarity_threshold: self.config.meeting.diarization.similarity_threshold,
                vad_window_secs: self.config.meeting.diarization.vad_window_secs,
                vad_hop_secs: self.config.meeting.diarization.vad_hop_secs,
                vad_rms_floor: self.config.meeting.diarization.vad_rms_floor,
            })
        } else {
            None
        };

        let meeting_config = meeting::MeetingConfig {
            enabled: self.config.meeting.enabled,
            chunk_duration_secs: self.config.meeting.chunk_duration_secs,
            storage: StorageConfig {
                storage_path: if self.config.meeting.storage_path == "auto" {
                    Config::data_dir().join("meetings")
                } else {
                    PathBuf::from(&self.config.meeting.storage_path)
                },
                retain_audio: self.config.meeting.retain_audio,
                max_meetings: 0,
            },
            retain_audio: self.config.meeting.retain_audio,
            max_duration_mins: self.config.meeting.max_duration_mins,
            vad_threshold: self.config.meeting.audio.vad_threshold,
            diarization: diarization_config,
        };

        // Create event channel
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        self.meeting_event_rx = Some(rx);

        // Create meeting daemon
        match MeetingDaemon::new(meeting_config, &self.config, tx) {
            Ok(mut daemon) => {
                match daemon.start(title).await {
                    Ok(meeting_id) => {
                        let id_str = meeting_id.to_string();
                        self.update_meeting_state("recording", Some(&id_str));
                        tracing::info!("Meeting started: {}", meeting_id);

                        // Start dual audio capture for meeting (mic + loopback)
                        let loopback_device =
                            match self.config.meeting.audio.loopback_device.as_str() {
                                "disabled" | "" => None,
                                other => Some(other),
                            };
                        let mut meeting_audio_config = self.config.audio.clone();
                        let meeting_mic_device = self.config.meeting.audio.mic_device.as_str();
                        if !matches!(meeting_mic_device, "default" | "") {
                            tracing::info!(
                                "Meeting mic override: {} (dictation uses {})",
                                meeting_mic_device,
                                self.config.audio.device
                            );
                            meeting_audio_config.device =
                                self.config.meeting.audio.mic_device.clone();
                        }
                        match audio::DualCapture::new(&meeting_audio_config, loopback_device) {
                            Ok(mut capture) => {
                                if let Err(e) = capture.start().await {
                                    tracing::error!("Failed to start meeting audio: {}", e);
                                    let _ = daemon.stop().await;
                                    return Err(crate::error::VoxtypeError::Audio(e));
                                }
                                if capture.has_loopback() {
                                    tracing::info!("Dual audio capture: mic + loopback");
                                } else {
                                    tracing::info!("Single audio capture: mic only");
                                }
                                self.meeting_audio_capture = Some(capture);
                            }
                            Err(e) => {
                                tracing::error!("Failed to create meeting audio capture: {}", e);
                                let _ = daemon.stop().await;
                                return Err(crate::error::VoxtypeError::Audio(e));
                            }
                        }

                        // Load GTCRN speech enhancer for echo cancellation
                        #[cfg(feature = "onnx-common")]
                        if self.speech_enhancer.is_none()
                            && self.config.meeting.audio.echo_cancel != "disabled"
                        {
                            let model_path = Config::models_dir().join("gtcrn_simple.onnx");
                            if model_path.exists() {
                                match audio::enhance::GtcrnEnhancer::load(&model_path) {
                                    Ok(enhancer) => {
                                        self.speech_enhancer = Some(std::sync::Arc::new(enhancer));
                                        tracing::info!("GTCRN speech enhancer loaded for meeting echo cancellation");
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            "Failed to load GTCRN enhancer, continuing without: {}",
                                            e
                                        );
                                    }
                                }
                            } else {
                                tracing::debug!(
                                    "GTCRN model not found at {:?}, skipping speech enhancement",
                                    model_path
                                );
                            }
                        }

                        self.meeting_daemon = Some(daemon);
                        self.meeting_mic_buffer.clear();
                        self.meeting_loopback_buffer.clear();

                        // Play feedback
                        self.play_feedback(SoundEvent::RecordingStart);

                        // Notification
                        if self.config.output.notification.on_recording_start {
                            send_notification(
                                "Meeting Started",
                                &format!("ID: {}", meeting_id),
                                false,
                                self.config.engine,
                                &self.config.output.notification.urgency,
                            )
                            .await;
                        }
                    }
                    Err(e) => {
                        tracing::error!("Failed to start meeting: {}", e);
                        return Err(e);
                    }
                }
            }
            Err(e) => {
                tracing::error!("Failed to create meeting daemon: {}", e);
                return Err(e);
            }
        }

        Ok(())
    }

    /// Stop the current meeting
    async fn stop_meeting(&mut self) -> Result<()> {
        if self.meeting_daemon.is_some() {
            // Stop audio capture and keep any samples that arrived since the last poll.
            if let Some(mut capture) = self.meeting_audio_capture.take() {
                match capture.stop().await {
                    Ok(dual_samples) => {
                        self.meeting_mic_buffer.extend(dual_samples.mic);
                        self.meeting_loopback_buffer.extend(dual_samples.loopback);
                    }
                    Err(e) => {
                        tracing::warn!("Failed to stop meeting audio cleanly: {}", e);
                    }
                }
            }

            // Flush the final partial chunk so speech near stop is not dropped.
            self.process_buffered_meeting_audio(true).await;

            let mut daemon = self.meeting_daemon.take().expect("checked above");
            match daemon.stop().await {
                Ok(meeting_id) => {
                    self.update_meeting_state("idle", None);
                    tracing::info!("Meeting stopped: {}", meeting_id);

                    self.play_feedback(SoundEvent::RecordingStop);

                    if self.config.output.notification.on_recording_stop {
                        send_notification(
                            "Meeting Ended",
                            &format!("ID: {}", meeting_id),
                            false,
                            self.config.engine,
                            &self.config.output.notification.urgency,
                        )
                        .await;
                    }
                }
                Err(e) => {
                    tracing::error!("Error stopping meeting: {}", e);
                }
            }

            self.meeting_mic_buffer.clear();
            self.meeting_loopback_buffer.clear();
            self.meeting_event_rx = None;
        }

        Ok(())
    }

    /// Pause the current meeting
    async fn pause_meeting(&mut self) -> Result<()> {
        if let Some(ref mut daemon) = self.meeting_daemon {
            daemon.pause().await?;
            let meeting_id = daemon.current_meeting_id().map(|id| id.to_string());
            self.update_meeting_state("paused", meeting_id.as_deref());
            tracing::info!("Meeting paused");

            if self.config.output.notification.on_recording_stop {
                send_notification(
                    "Meeting Paused",
                    "Recording paused",
                    false,
                    self.config.engine,
                    &self.config.output.notification.urgency,
                )
                .await;
            }
        }
        Ok(())
    }

    /// Resume the current meeting
    async fn resume_meeting(&mut self) -> Result<()> {
        if let Some(ref mut daemon) = self.meeting_daemon {
            daemon.resume().await?;
            let meeting_id = daemon.current_meeting_id().map(|id| id.to_string());
            self.update_meeting_state("recording", meeting_id.as_deref());
            tracing::info!("Meeting resumed");

            if self.config.output.notification.on_recording_start {
                send_notification(
                    "Meeting Resumed",
                    "Recording resumed",
                    false,
                    self.config.engine,
                    &self.config.output.notification.urgency,
                )
                .await;
            }
        }
        Ok(())
    }

    /// Act on pending meeting file triggers. Returns whether the meeting
    /// changed state, so the audio branch can skip this tick's samples.
    ///
    /// Every trigger is consumed whether or not it applies, so a request the
    /// daemon refused cannot fire later against a different meeting.
    async fn handle_meeting_triggers(&mut self) -> bool {
        let mut changed = false;

        if let Some(trigger) = check_meeting_start() {
            if !self.config.meeting.enabled {
                tracing::warn!("Meeting mode is disabled in config");
            } else if self.meeting_daemon.is_some() {
                tracing::warn!("Meeting already in progress; ignoring start request");
            } else {
                tracing::debug!("Meeting start requested via file trigger");
                if let Err(e) = self.start_meeting(trigger.title, trigger.diarization).await {
                    tracing::error!("Failed to start meeting: {}", e);
                }
                changed = true;
            }
            ack_meeting_start();
        }

        if check_meeting_stop() && self.meeting_daemon.is_some() {
            tracing::debug!("Meeting stop requested via file trigger");
            if let Err(e) = self.stop_meeting().await {
                tracing::error!("Failed to stop meeting: {}", e);
            }
            changed = true;
        }

        if check_meeting_pause() && self.meeting_active() {
            tracing::debug!("Meeting pause requested via file trigger");
            if let Err(e) = self.pause_meeting().await {
                tracing::error!("Failed to pause meeting: {}", e);
            }
            changed = true;
        }

        if check_meeting_resume()
            && self
                .meeting_daemon
                .as_ref()
                .is_some_and(|d| d.state().is_paused())
        {
            tracing::debug!("Meeting resume requested via file trigger");
            if let Err(e) = self.resume_meeting().await {
                tracing::error!("Failed to resume meeting: {}", e);
            }
            changed = true;
        }

        changed
    }

    /// Check if a meeting is in progress
    fn meeting_active(&self) -> bool {
        self.meeting_daemon
            .as_ref()
            .is_some_and(|d| d.state().is_active())
    }

    /// Get the chunk duration for meeting mode
    fn meeting_chunk_samples(&self) -> usize {
        // 16kHz sample rate * chunk duration in seconds
        16000 * self.config.meeting.chunk_duration_secs as usize
    }

    async fn process_meeting_audio_pair(&mut self, mic_chunk: Vec<f32>, loopback_chunk: Vec<f32>) {
        #[cfg_attr(not(feature = "onnx-common"), allow(unused_mut))]
        let mut mic_chunk = mic_chunk;

        // Enhance mic audio with GTCRN if available (removes echo/noise)
        #[cfg(feature = "onnx-common")]
        {
            if !mic_chunk.is_empty() {
                if let Some(ref enhancer) = self.speech_enhancer {
                    match enhancer.enhance(&mic_chunk) {
                        Ok(enhanced) => {
                            tracing::debug!(
                                "GTCRN enhanced mic chunk ({} samples)",
                                enhanced.len()
                            );
                            mic_chunk = enhanced;
                        }
                        Err(e) => {
                            tracing::warn!("GTCRN enhancement failed, using raw mic: {}", e);
                        }
                    }
                }
            }
        }

        if let Some(ref mut daemon) = self.meeting_daemon {
            let mut had_loopback = false;

            if !mic_chunk.is_empty() {
                match daemon
                    .process_chunk_with_source(mic_chunk, meeting::data::AudioSource::Microphone)
                    .await
                {
                    Ok(Some(segments)) => {
                        tracing::debug!("Processed mic chunk with {} segments", segments.len());
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::error!("Error processing mic chunk: {}", e);
                    }
                }
            }

            if !loopback_chunk.is_empty() {
                match daemon
                    .process_chunk_with_source(loopback_chunk, meeting::data::AudioSource::Loopback)
                    .await
                {
                    Ok(Some(segments)) => {
                        tracing::debug!(
                            "Processed loopback chunk with {} segments",
                            segments.len()
                        );
                        if !segments.is_empty() {
                            had_loopback = true;
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::error!("Error processing loopback chunk: {}", e);
                    }
                }
            }

            // Reconcile per-source offsets so any source that received a short
            // or skipped chunk this iteration catches up to wall-clock before
            // the next one. Added in PR #330 to fix dual-source timestamp
            // inflation in meeting mode.
            daemon.sync_source_offsets();

            // Dedup bleed-through: strip echoed phrases from mic segments
            if had_loopback {
                if let Some(ref mut meeting) = daemon.current_meeting_mut() {
                    let removed = meeting.transcript.dedup_bleed_through();
                    if removed > 0 {
                        tracing::info!("Removed {} bleed-through word(s) via dedup", removed);
                    }
                }
            }
        }
    }

    async fn process_buffered_meeting_audio(&mut self, include_tail: bool) {
        let chunk_samples = self.meeting_chunk_samples();

        while self.meeting_mic_buffer.len() >= chunk_samples {
            let mic_chunk: Vec<f32> = self.meeting_mic_buffer.drain(..chunk_samples).collect();
            let loopback_len = self.meeting_loopback_buffer.len().min(chunk_samples);
            let loopback_chunk: Vec<f32> =
                self.meeting_loopback_buffer.drain(..loopback_len).collect();
            self.process_meeting_audio_pair(mic_chunk, loopback_chunk)
                .await;
        }

        if include_tail {
            let mic_tail = std::mem::take(&mut self.meeting_mic_buffer);
            let loopback_tail = std::mem::take(&mut self.meeting_loopback_buffer);
            if !mic_tail.is_empty() || !loopback_tail.is_empty() {
                tracing::debug!(
                    mic_samples = mic_tail.len(),
                    loopback_samples = loopback_tail.len(),
                    "Processing final meeting audio tail"
                );
                self.process_meeting_audio_pair(mic_tail, loopback_tail)
                    .await;
            }
        }
    }

    /// Whether this recording will deliver via keystroke/paste output with
    /// `click_to_focus` activation enabled (excludes file and clipboard modes).
    fn should_capture_focus_for(
        &self,
        output_override: &Option<OutputOverride>,
        profile_override: Option<&str>,
    ) -> bool {
        if !self.config.output.click_to_focus
            || self.config.output.click_to_focus_method != crate::config::FocusMethod::Activate
        {
            return false;
        }
        let effective_mode = match output_override {
            Some(OutputOverride::FileWithPath(_)) => OutputMode::File,
            Some(OutputOverride::Mode(m)) => m.clone(),
            None => profile_override
                .and_then(|name| self.config.get_profile(name))
                .and_then(|p| p.output_mode.clone())
                .unwrap_or_else(|| self.config.output.mode.clone()),
        };
        matches!(effective_mode, OutputMode::Type | OutputMode::Paste)
    }

    /// Capture and immediately activate the hovered window (plus optional
    /// sub-target hook) so selection finishes as soon as recording stops.
    async fn capture_hovered_focus(&self) -> Option<output::click::CapturedFocus> {
        output::click::capture_focus_for_output(
            self.click_invoker.as_ref(),
            self.config.output.click_to_focus_method,
            Duration::from_millis(self.config.output.click_to_focus_delay_ms as u64),
            self.config.output.focus_capture_command.as_deref(),
        )
        .await
    }

    /// Consume all per-recording override files at recording stop time so
    /// back-to-back recordings each keep their own overrides.
    fn consume_delivery_overrides(&self) -> DeliveryContext {
        DeliveryContext {
            captured_focus: None,
            output_override: read_output_mode_override(),
            profile_override: read_profile_override()
                .or_else(|| crate::modes::profile_for(&self.config)),
            auto_submit_override: read_bool_override("auto_submit"),
            shift_enter_override: read_bool_override("shift_enter"),
            smart_auto_submit_cli: read_bool_override("smart_auto_submit"),
        }
    }

    /// Reflect whether any background transcriptions remain in flight when
    /// the recorder itself is idle. Keeps `record stop --wait` and Waybar
    /// accurate while allowing new recordings to start immediately.
    fn sync_idle_or_transcribing_state(&self) {
        if self.pending_transcriptions.is_empty() {
            self.update_state("idle");
        } else {
            self.update_state("transcribing");
        }
    }

    /// Abort all queued background transcription tasks.
    fn abort_pending_transcriptions(&mut self) -> usize {
        let count = self.pending_transcriptions.len();
        while let Some(pending) = self.pending_transcriptions.pop_front() {
            pending.task.abort();
        }
        count
    }

    /// Tell a waiting file-mode client that this recording produced nothing.
    ///
    /// Only fires when the transcript would have gone to a file; interactive
    /// output modes have the OSD and sounds to say the same thing.
    fn publish_empty_outcome(&self) {
        if let Some(path) = peek_file_output_path(&self.config) {
            write_result_sidecar(&path, &TranscriptOutcome::empty());
        }
    }

    /// File-mode empty-outcome helper when overrides were already consumed.
    fn publish_empty_outcome_for(&self, delivery: &DeliveryContext) {
        let profile_output_mode = delivery
            .profile_override
            .as_deref()
            .and_then(|name| self.config.get_profile(name))
            .and_then(|p| p.output_mode.clone());
        if let Some(path) =
            self.resolve_file_output_path(&delivery.output_override, profile_output_mode)
        {
            write_result_sidecar(&path, &TranscriptOutcome::empty());
        } else {
            self.publish_empty_outcome();
        }
    }

    /// Reset state to idle and run post_output_command to reset compositor submap
    /// Call this when exiting from recording/transcribing without normal output flow
    async fn reset_to_idle(&mut self, state: &mut State) {
        if !state.is_recording() {
            discard_recording_overrides();
            self.restore_recording_media();
            *state = State::Idle;
            self.sync_idle_or_transcribing_state();
        }

        // Run post_output_command to reset compositor submap
        if let Some(cmd) = &self.config.output.post_output_command {
            if let Err(e) = output::run_hook(cmd, "post_output").await {
                tracing::warn!("{}", e);
            }
        }
    }

    /// Spawn a transcription task for a single chunk (eager processing)
    fn spawn_chunk_transcription(
        &mut self,
        chunk_index: usize,
        chunk_audio: Vec<f32>,
        transcriber: Arc<dyn Transcriber>,
    ) {
        tracing::debug!(
            "Spawning eager transcription for chunk {} ({:.1}s)",
            chunk_index,
            chunk_audio.len() as f32 / 16000.0
        );

        let vad = self.vad.clone();
        let cost = self.cost_for(&transcriber);
        let task = tokio::task::spawn_blocking(move || {
            decode_span(
                &chunk_audio,
                transcriber.as_ref(),
                vad.as_deref(),
                cost.as_deref(),
            )
        });

        self.eager_chunk_tasks.push((chunk_index, task));
    }

    /// Time the preloaded engine on two silent clips of different lengths,
    /// in the background, so the eager cost model can tell fixed overhead
    /// from per-second cost before the first dictation (#54). Without it the
    /// first long recording could not know whether one pass fits the budget.
    fn spawn_decode_calibration(&self) {
        // Soniox is a cloud API: calibrating it would send billable requests
        // and mostly time the network.
        if !self.config.whisper.eager_processing
            || self.config.whisper.eager_full_pass_budget_ms == 0
            || self.config.engine == crate::config::TranscriptionEngine::Soniox
        {
            return;
        }
        let Some(transcriber) = self.transcriber_preloaded.clone() else {
            return;
        };
        let cost = self.decode_cost.clone();
        tokio::task::spawn_blocking(move || {
            for secs in [1.0_f32, 6.0] {
                // Faint deterministic noise rather than digital zeros, so no
                // engine can take a shortcut on an all-zero input.
                let audio: Vec<f32> = (0..(secs * 16_000.0) as usize)
                    .map(|i| 1e-3 * ((i.wrapping_mul(2_654_435_761) % 1_000) as f32 / 500.0 - 1.0))
                    .collect();
                if let Err(e) = cost.timed(secs, || transcriber.transcribe(&audio)) {
                    tracing::debug!("Eager decode calibration skipped: {}", e);
                    return;
                }
            }
            tracing::debug!(
                "Eager decode calibration done: 30 s estimated at {:?}",
                cost.model().estimate(30.0)
            );
        });
    }

    /// The cost tracker to time decodes by `transcriber` with: the shared one
    /// for the primary engine, none for a per-recording model override,
    /// whose speed says nothing about the primary engine's.
    fn cost_for(&self, transcriber: &Arc<dyn Transcriber>) -> Option<Arc<CostTracker>> {
        let primary = match &self.transcriber_preloaded {
            Some(preloaded) => std::ptr::addr_eq(Arc::as_ptr(preloaded), Arc::as_ptr(transcriber)),
            // Whisper draws from model_manager and has no preloaded instance.
            None => self.config.engine == crate::config::TranscriptionEngine::Whisper,
        };
        primary.then(|| self.decode_cost.clone())
    }

    /// Resolve the transcriber to use for background eager chunk dispatch
    /// across both Whisper (via `model_manager`) and preloaded non-Whisper
    /// engines (Parakeet, Moonshine, etc.).
    fn resolve_eager_transcriber(
        &mut self,
        model_override: Option<&str>,
    ) -> Option<Arc<dyn Transcriber>> {
        if self.config.engine == crate::config::TranscriptionEngine::Whisper {
            if let Some(ref mut mm) = self.model_manager {
                match mm.get_prepared_transcriber(model_override) {
                    Ok(t) => {
                        tracing::debug!("Created eager transcriber for chunk dispatch");
                        return Some(t);
                    }
                    Err(e) => {
                        tracing::warn!("Failed to create eager transcriber: {}", e);
                    }
                }
            }
            None
        } else if let Some(ref preloaded) = self.transcriber_preloaded {
            tracing::debug!("Using preloaded transcriber for eager chunk dispatch");
            Some(preloaded.clone())
        } else {
            None
        }
    }

    /// Check for any ready chunks in uncommitted audio and spawn transcription tasks.
    /// Returns the number of new chunks spawned.
    ///
    /// Chunks are only decoded once the recording is long enough that the
    /// final one-pass decode would not fit the latency budget (#54). Until
    /// then the final text comes from one pass over everything, and chunk
    /// work would only compete with it for the engine.
    fn process_eager_chunks(
        &mut self,
        accumulated_audio: &[f32],
        committed_samples: &mut usize,
        chunks_sent: &mut usize,
        tasks_in_flight: &mut usize,
        transcriber: &Arc<dyn Transcriber>,
    ) -> usize {
        let eager_config = EagerConfig::from_config(&self.config);
        let total = accumulated_audio.len();
        let audio_secs = total as f32 / eager_config.sample_rate as f32;
        let dispatch = {
            let cost = self.decode_cost.model();
            eager::should_dispatch_chunks(&cost, audio_secs, &eager_config)
        };
        if !dispatch {
            return 0;
        }

        let mut spawned = 0;

        while *committed_samples < total {
            let uncommitted = &accumulated_audio[*committed_samples..];
            let Some(rel_cut) = eager::next_chunk_cut(uncommitted, &eager_config) else {
                break;
            };
            let end = *committed_samples + rel_cut;
            let chunk_audio = accumulated_audio[*committed_samples..end].to_vec();
            self.spawn_chunk_transcription(*chunks_sent, chunk_audio, transcriber.clone());
            *committed_samples = end;
            *chunks_sent += 1;
            *tasks_in_flight += 1;
            spawned += 1;
        }

        spawned
    }

    /// Poll for completed chunk transcription tasks and collect results
    /// Returns any completed results
    async fn poll_chunk_tasks(&mut self) -> Vec<ChunkResult> {
        let mut completed = Vec::new();
        let mut remaining_tasks = Vec::new();

        for (chunk_index, task) in self.eager_chunk_tasks.drain(..) {
            if task.is_finished() {
                // Task is finished, await will complete immediately
                match task.await {
                    Ok(Ok(text)) => {
                        tracing::debug!("Chunk {} completed: {:?}", chunk_index, text);
                        completed.push(ChunkResult { text, chunk_index });
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("Chunk {} transcription failed: {}", chunk_index, e);
                        // Add empty result to maintain ordering
                        completed.push(ChunkResult {
                            text: String::new(),
                            chunk_index,
                        });
                    }
                    Err(e) => {
                        tracing::warn!("Chunk {} task panicked: {}", chunk_index, e);
                        completed.push(ChunkResult {
                            text: String::new(),
                            chunk_index,
                        });
                    }
                }
            } else {
                remaining_tasks.push((chunk_index, task));
            }
        }

        self.eager_chunk_tasks = remaining_tasks;
        completed
    }

    /// Stop an `EagerRecording`, capture focus immediately, and queue a
    /// non-blocking finalization task into `pending_transcriptions` so the
    /// daemon returns to `Idle` at once while already-decoded chunks combine
    /// with any remaining spoken tail.
    async fn start_eager_finalization_task(
        &mut self,
        state: &mut State,
        audio_capture: &mut Option<Box<dyn AudioCapture>>,
        eager_transcriber: &mut Option<Arc<dyn Transcriber>>,
    ) -> bool {
        let (model_override, chunks_sent, pre_stop_samples) = match &*state {
            State::EagerRecording {
                model_override,
                chunks_sent,
                accumulated_audio,
                ..
            } => (
                model_override.clone(),
                *chunks_sent,
                accumulated_audio.len(),
            ),
            _ => return false,
        };

        let duration = state.recording_duration().unwrap_or_default();
        tracing::info!("Eager recording stopped ({:.1}s)", duration.as_secs_f32());

        // Tear down the OSD audio-frame emitter for this session.
        self.stop_level_emitter();

        let mut delivery = self.consume_delivery_overrides();
        let should_focus = self.should_capture_focus_for(
            &delivery.output_override,
            delivery.profile_override.as_deref(),
        );
        // Only overlap focus activation with `capture.stop()` when we already
        // know the recording will not be discarded (< 500 ms / < 8,000 samples
        // with 0 chunks). Short or borderline presses wait for `capture.stop()`
        // first so accidental taps never steal focus (#58).
        let can_overlap_focus =
            should_focus && (chunks_sent > 0 || pre_stop_samples >= MIN_RECORDING_SAMPLES);
        let capture_opt = audio_capture.take();
        let (stop_result, mut captured_focus) = if can_overlap_focus {
            tokio::join!(
                async move {
                    match capture_opt {
                        Some(mut c) => Some(c.stop().await),
                        None => None,
                    }
                },
                self.capture_hovered_focus()
            )
        } else {
            let stop_res = match capture_opt {
                Some(mut c) => Some(c.stop().await),
                None => None,
            };
            (stop_res, None)
        };

        if let Some(Ok(final_samples)) = stop_result {
            if let State::EagerRecording {
                accumulated_audio, ..
            } = state
            {
                accumulated_audio.extend(final_samples);
            }
        }

        let total_samples = match &*state {
            State::EagerRecording {
                accumulated_audio, ..
            } => accumulated_audio.len(),
            _ => 0,
        };
        if chunks_sent == 0 && total_samples < MIN_RECORDING_SAMPLES {
            let audio_duration = total_samples as f32 / 16000.0;
            tracing::info!(
                "Discarding eager recording shorter than 500 ms ({:.2}s)",
                audio_duration
            );
            self.restore_recording_media();
            self.publish_empty_outcome_for(&delivery);
            for (_, task) in self.eager_chunk_tasks.drain(..) {
                task.abort();
            }
            *eager_transcriber = None;
            *state = State::Idle;
            self.reset_to_idle(state).await;
            return false;
        }

        if should_focus && !can_overlap_focus {
            captured_focus = self.capture_hovered_focus().await;
        }
        delivery.captured_focus = captured_focus;
        self.restore_recording_media();

        self.play_feedback(SoundEvent::RecordingStop);

        spawn_end_recording_notification(
            "Recording Stopped",
            "Transcribing...",
            &self.config.output.notification,
            self.config.engine,
        );

        let transcriber = match self
            .get_transcriber_for_recording(model_override.as_deref())
            .await
        {
            Ok(t) => t,
            Err(()) => {
                for (_, task) in self.eager_chunk_tasks.drain(..) {
                    task.abort();
                }
                *eager_transcriber = None;
                *state = State::Idle;
                self.sync_idle_or_transcribing_state();
                return false;
            }
        };
        *eager_transcriber = None;

        self.queue_eager_finalization(state, transcriber, delivery)
    }

    /// Extract eager state + in-flight chunk tasks and enqueue a non-blocking
    /// finalization task onto `pending_transcriptions`.
    fn queue_eager_finalization(
        &mut self,
        state: &mut State,
        transcriber: Arc<dyn Transcriber>,
        delivery: DeliveryContext,
    ) -> bool {
        let prev = std::mem::replace(state, State::Idle);
        let (accumulated_audio, committed_samples, chunks_sent, mut chunk_results) = match prev {
            State::EagerRecording {
                accumulated_audio,
                committed_samples,
                chunks_sent,
                chunk_results,
                ..
            } => (
                accumulated_audio,
                committed_samples,
                chunks_sent,
                chunk_results,
            ),
            other => {
                *state = other;
                return false;
            }
        };

        let in_flight = std::mem::take(&mut self.eager_chunk_tasks);
        let vad = self.vad.clone();
        let cost = self.cost_for(&transcriber);
        let eager_config = EagerConfig::from_config(&self.config);
        let audio_duration = accumulated_audio.len() as f32 / 16000.0;
        let full_pass = eager::use_full_pass(
            &self.decode_cost.model(),
            audio_duration,
            eager_config.full_pass_budget_ms,
            chunks_sent,
        );
        tracing::info!(
            "Finishing eager recording: {:.1}s of audio, {} chunk(s) completed, {} in flight, {:.2}s tail, {}",
            audio_duration,
            chunk_results.len(),
            in_flight.len(),
            accumulated_audio.len().saturating_sub(committed_samples) as f32 / 16000.0,
            if full_pass { "one-pass final decode" } else { "combining chunks" },
        );
        if full_pass {
            // The one-pass result replaces every chunk. Aborting stops chunk
            // decodes that haven't started; one already running still holds
            // the engine until it finishes, and the one pass waits for it.
            for (_, handle) in &in_flight {
                handle.abort();
            }
        }

        let task_transcriber = transcriber.clone();
        let task = tokio::spawn(async move {
            // Skip tiny accidental presses when no chunks were ever dispatched.
            if chunks_sent == 0 && accumulated_audio.len() < MIN_RECORDING_SAMPLES {
                tracing::info!(
                    "Discarding eager recording shorter than 500 ms ({:.2}s)",
                    audio_duration
                );
                return Ok(String::new());
            }

            if full_pass {
                let text = tokio::task::spawn_blocking(move || {
                    decode_span(
                        &accumulated_audio,
                        task_transcriber.as_ref(),
                        vad.as_deref(),
                        cost.as_deref(),
                    )
                })
                .await
                .map_err(|e| {
                    crate::error::TranscribeError::InferenceFailed(format!(
                        "one-pass decode task failed: {}",
                        e
                    ))
                })??;
                tracing::info!("One-pass eager transcription: {:?}", text);
                return Ok(text);
            }

            let tail_start = committed_samples.min(accumulated_audio.len());
            let tail_len = accumulated_audio.len() - tail_start;
            let min_tail_samples = if chunks_sent == 0 { 8_000 } else { 4_800 };

            // VAD-gate the remaining tail (inside decode_span) so silent
            // post-pause audio never triggers an unnecessary inference or
            // Parakeet silence hallucination.
            let tail_task = if tail_len >= min_tail_samples {
                let tail_audio = accumulated_audio[tail_start..].to_vec();
                let tail_vad = vad.clone();
                let tail_transcriber = task_transcriber.clone();
                let tail_cost = cost.clone();
                Some(tokio::task::spawn_blocking(move || {
                    tracing::debug!(
                        "Transcribing eager tail audio: {:.2}s (from sample {})",
                        tail_len as f32 / 16000.0,
                        tail_start
                    );
                    decode_span(
                        &tail_audio,
                        tail_transcriber.as_ref(),
                        tail_vad.as_deref(),
                        tail_cost.as_deref(),
                    )
                }))
            } else {
                None
            };

            // Collect any still-in-flight background chunks.
            for (chunk_index, handle) in in_flight {
                match handle.await {
                    Ok(Ok(text)) => {
                        tracing::debug!("Chunk {} completed (waited): {:?}", chunk_index, text);
                        chunk_results.push(ChunkResult { text, chunk_index });
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("Chunk {} transcription failed: {}", chunk_index, e);
                        chunk_results.push(ChunkResult {
                            text: String::new(),
                            chunk_index,
                        });
                    }
                    Err(e) => {
                        if e.is_cancelled() {
                            tracing::debug!("Chunk {} task was cancelled", chunk_index);
                        } else {
                            tracing::warn!("Chunk {} task panicked: {}", chunk_index, e);
                        }
                        chunk_results.push(ChunkResult {
                            text: String::new(),
                            chunk_index,
                        });
                    }
                }
            }

            if let Some(tail_handle) = tail_task {
                match tail_handle.await {
                    Ok(Ok(text)) => {
                        if !text.is_empty() {
                            tracing::debug!("Tail transcription: {:?}", text);
                            chunk_results.push(ChunkResult {
                                text,
                                chunk_index: chunks_sent,
                            });
                        }
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("Tail transcription failed: {}", e);
                    }
                    Err(e) => {
                        tracing::warn!("Tail transcription task panicked: {}", e);
                    }
                }
            }

            let combined = eager::combine_chunk_results(chunk_results);
            tracing::info!("Combined eager transcription: {:?}", combined);
            Ok(combined)
        });

        self.pending_transcriptions.push_back(PendingTranscription {
            task,
            transcriber,
            delivery,
        });
        self.sync_idle_or_transcribing_state();
        true
    }

    /// Start transcription task (non-blocking, queues into `pending_transcriptions`)
    /// Returns true if transcription was started, false if skipped (too short)
    async fn start_transcription_task(
        &mut self,
        state: &mut State,
        audio_capture: &mut Option<Box<dyn AudioCapture>>,
        model_override: Option<String>,
    ) -> bool {
        let duration = state.recording_duration().unwrap_or_default();
        tracing::info!("Recording stopped ({:.1}s)", duration.as_secs_f32());

        // Tear down the OSD audio-frame emitter for this session.
        self.stop_level_emitter();

        // Capture per-recording overrides right as the selector/recording
        // finishes, and activate/capture the hovered window (+ sub-target)
        // concurrently with stopping audio capture so selection happens at
        // T=0ms without waiting on audio teardown, notifications, or STT.
        let mut delivery = self.consume_delivery_overrides();
        let should_focus = self.should_capture_focus_for(
            &delivery.output_override,
            delivery.profile_override.as_deref(),
        );

        // Stop recording before waiting on model loading or doing any
        // transcription work, then restore media immediately.
        if let Some(mut capture) = audio_capture.take() {
            // Only overlap focus activation with `capture.stop()` once the
            // recording is clearly past the 500 ms discard boundary. Short or
            // borderline presses wait for `capture.stop()`'s exact sample count
            // first so accidental taps never steal focus (#58).
            let (stop_result, captured_focus) =
                if should_focus && duration >= FOCUS_OVERLAP_MIN_DURATION {
                    tokio::join!(capture.stop(), self.capture_hovered_focus())
                } else {
                    let stop_res = capture.stop().await;
                    let focus = match &stop_res {
                        Ok(samples) if should_focus && samples.len() >= MIN_RECORDING_SAMPLES => {
                            self.capture_hovered_focus().await
                        }
                        _ => None,
                    };
                    (stop_res, focus)
                };
            delivery.captured_focus = captured_focus;
            self.restore_recording_media();

            self.play_feedback(SoundEvent::RecordingStop);

            spawn_end_recording_notification(
                "Recording Stopped",
                "Transcribing...",
                &self.config.output.notification,
                self.config.engine,
            );

            match stop_result {
                Ok(samples) => {
                    let audio_duration = samples.len() as f32 / 16000.0;

                    // Skip if too short (likely accidental press)
                    if samples.len() < MIN_RECORDING_SAMPLES {
                        tracing::info!(
                            "Discarding recording shorter than 500 ms ({:.2}s)",
                            audio_duration
                        );
                        self.publish_empty_outcome_for(&delivery);
                        *state = State::Idle;
                        self.reset_to_idle(state).await;
                        return false;
                    }

                    // Voice Activity Detection: skip if no speech detected
                    if let Some(ref vad) = self.vad {
                        match vad.detect(&samples) {
                            Ok(result) if !result.has_speech => {
                                self.report_no_speech(&result).await;
                                self.publish_empty_outcome_for(&delivery);
                                *state = State::Idle;
                                self.reset_to_idle(state).await;
                                return false;
                            }
                            Ok(result) => {
                                tracing::debug!(
                                    "Speech detected: {:.2}s ({:.1}%)",
                                    result.speech_duration_secs,
                                    result.speech_ratio * 100.0
                                );
                            }
                            Err(e) => {
                                // VAD failed, proceed with transcription anyway
                                tracing::warn!("VAD failed, proceeding anyway: {}", e);
                            }
                        }
                    }

                    tracing::info!("Transcribing {:.1}s of audio...", audio_duration);
                    self.update_state("transcribing");

                    let transcriber = match self
                        .get_transcriber_for_recording(model_override.as_deref())
                        .await
                    {
                        Ok(transcriber) => transcriber,
                        Err(()) => {
                            *state = State::Idle;
                            self.reset_to_idle(state).await;
                            return false;
                        }
                    };

                    // Spawn transcription task (non-blocking) and immediately
                    // return the recorder to Idle so the user can start another
                    // dictation while a late transcript finishes and recalls
                    // its own captured window/sub-target.
                    let task_transcriber = transcriber.clone();
                    let task =
                        tokio::task::spawn_blocking(move || task_transcriber.transcribe(&samples));
                    self.pending_transcriptions.push_back(PendingTranscription {
                        task,
                        transcriber,
                        delivery,
                    });
                    *state = State::Idle;
                    self.sync_idle_or_transcribing_state();
                    true
                }
                Err(e) => {
                    tracing::warn!("Recording error: {}", e);
                    *state = State::Idle;
                    self.reset_to_idle(state).await;
                    false
                }
            }
        } else {
            self.restore_recording_media();
            *state = State::Idle;
            self.reset_to_idle(state).await;
            false
        }
    }

    /// Handle transcription completion (called when a pending transcription completes)
    async fn handle_transcription_result(
        &mut self,
        state: &mut State,
        result: std::result::Result<TranscriptionResult, tokio::task::JoinError>,
        active_transcriber: Option<Arc<dyn Transcriber>>,
        delivery: DeliveryContext,
    ) {
        self.handle_transcription_result_inner(state, result, active_transcriber, delivery)
            .await;
        // The inner handler owns the last reference to an on-demand
        // transcriber, so by here the model has been dropped.
        if self.config.on_demand_loading() && self.pending_transcriptions.is_empty() {
            release_freed_memory();
        }
    }

    async fn handle_transcription_result_inner(
        &mut self,
        state: &mut State,
        result: std::result::Result<TranscriptionResult, tokio::task::JoinError>,
        active_transcriber: Option<Arc<dyn Transcriber>>,
        delivery: DeliveryContext,
    ) {
        match result {
            Ok(Ok(text)) => {
                if text.is_empty() {
                    tracing::debug!("Transcription was empty");
                    self.publish_empty_outcome_for(&delivery);
                    self.reset_to_idle(state).await;
                } else {
                    tracing::info!("Transcribed: {:?}", text);

                    // Apply text processing (replacements, punctuation)
                    let processed_text = self.text_processor.process(&text);
                    if processed_text != text {
                        tracing::debug!("After text processing: {:?}", processed_text);
                    }

                    // Smart auto-submit: detect "submit" trigger word at end
                    // CLI override (--smart-auto-submit / --no-smart-auto-submit) takes priority
                    let smart_auto_submit_cli = delivery.smart_auto_submit_cli;
                    let (processed_text, smart_submit) = self
                        .text_processor
                        .detect_submit(&processed_text, smart_auto_submit_cli);
                    if smart_submit {
                        tracing::debug!(
                            "Smart auto-submit triggered, stripped text: {:?}",
                            processed_text
                        );
                    }

                    // Check for profile override captured at recording stop
                    let profile_override = delivery.profile_override;
                    let active_profile = profile_override
                        .as_ref()
                        .and_then(|name| self.config.get_profile(name));

                    if let Some(profile_name) = &profile_override {
                        if active_profile.is_none() {
                            tracing::warn!(
                                "Profile '{}' not found in config, using default settings",
                                profile_name
                            );
                        }
                    }

                    let processed_text =
                        crate::modes::apply_profile_replacements(active_profile, processed_text);

                    // Get context from last dictation if within 60 seconds
                    let recent_context = self.last_dictation.as_ref().and_then(|(text, when)| {
                        if when.elapsed() < Duration::from_secs(60) {
                            Some(text.clone())
                        } else {
                            None
                        }
                    });
                    // Apply post-processing command (profile overrides default)
                    let final_text = if let Some(profile) = active_profile {
                        if let Some(ref cmd) = profile.post_process_command {
                            let timeout_ms = profile.post_process_timeout_ms.unwrap_or(30000);
                            let profile_config = crate::config::PostProcessConfig {
                                command: cmd.clone(),
                                timeout_ms,
                                trim: true,
                                fallback_on_empty: true,
                            };
                            let profile_processor = PostProcessor::new(&profile_config);
                            tracing::info!(
                                "Post-processing with profile: {:?}, has_context: {}",
                                profile_override.as_ref().unwrap(),
                                recent_context.is_some()
                            );
                            tracing::debug!("Post-processing context: {:?}", recent_context);
                            let result = profile_processor
                                .process_with_context(&processed_text, recent_context.as_deref())
                                .await;
                            tracing::info!("Post-processed: changed: {}", result != processed_text);
                            tracing::debug!("Post-processed result: {:?}", result);
                            result
                        } else {
                            // Profile exists but has no post_process_command, use default
                            if let Some(ref post_processor) = self.post_processor {
                                tracing::info!(
                                    "Post-processing, has_context: {}",
                                    recent_context.is_some()
                                );
                                tracing::debug!(
                                    "Post-processing input: {:?}, context: {:?}",
                                    processed_text,
                                    recent_context
                                );
                                let result = post_processor
                                    .process_with_context(
                                        &processed_text,
                                        recent_context.as_deref(),
                                    )
                                    .await;
                                tracing::info!(
                                    "Post-processed: changed: {}",
                                    result != processed_text
                                );
                                tracing::debug!("Post-processed result: {:?}", result);
                                result
                            } else {
                                processed_text
                            }
                        }
                    } else if let Some(ref post_processor) = self.post_processor {
                        tracing::info!(
                            "Post-processing, has_context: {}",
                            recent_context.is_some()
                        );
                        tracing::debug!(
                            "Post-processing input: {:?}, context: {:?}",
                            processed_text,
                            recent_context
                        );
                        let result = post_processor
                            .process_with_context(&processed_text, recent_context.as_deref())
                            .await;
                        tracing::info!("Post-processed: changed: {}", result != processed_text);
                        tracing::debug!("Post-processed result: {:?}", result);
                        result
                    } else {
                        processed_text
                    };

                    // Track last dictation for context in subsequent post-processing
                    self.last_dictation = Some((final_text.clone(), Instant::now()));
                    crate::history::record_dictation(&self.config, &final_text);

                    if smart_submit {
                        tracing::debug!(
                            "Smart auto-submit: final text after post-processing: {:?}",
                            final_text
                        );
                    }

                    // Output mode override captured at recording stop
                    let output_override = delivery.output_override;

                    // Check if profile specifies output mode override
                    let profile_output_mode = active_profile.and_then(|p| p.output_mode.clone());

                    // Determine file output path (if file mode)
                    let file_output_path = self
                        .resolve_file_output_path(&output_override, profile_output_mode.clone());

                    let auto_submit_override = delivery.auto_submit_override;
                    let shift_enter_override = delivery.shift_enter_override;

                    if let Some(output_path) = file_output_path {
                        if !state.is_recording() {
                            *state = State::Outputting {
                                text: final_text.clone(),
                            };
                        }

                        match self.deliver_file_output(&output_path, &final_text).await {
                            FileDelivery::Written => {
                                let mode_str = match self.config.output.file_mode {
                                    FileMode::Overwrite => "wrote",
                                    FileMode::Append => "appended",
                                };
                                tracing::info!("{} transcription to {:?}", mode_str, output_path);
                                let outcome = if final_text.is_empty() {
                                    TranscriptOutcome::empty()
                                } else {
                                    TranscriptOutcome::ok(final_text.chars().count())
                                };
                                write_result_sidecar(&output_path, &outcome);
                                self.play_feedback(SoundEvent::TranscriptionComplete);
                            }
                            FileDelivery::FellBack(err) => {
                                write_result_sidecar(
                                    &output_path,
                                    &TranscriptOutcome::error(&format!(
                                        "{err}; copied to the clipboard instead"
                                    )),
                                );
                                self.play_feedback(SoundEvent::TranscriptionComplete);
                            }
                            FileDelivery::Lost(err) => {
                                write_result_sidecar(&output_path, &TranscriptOutcome::error(&err));
                                self.play_feedback(SoundEvent::Error);
                            }
                        }

                        if !state.is_recording() {
                            *state = State::Idle;
                            self.sync_idle_or_transcribing_state();
                        }
                        return;
                    }

                    // Create output chain with potential mode override (for non-file modes)
                    // Priority: 1. CLI override, 2. profile output_mode, 3. config default
                    let mut output_config = match output_override {
                        Some(OutputOverride::Mode(mode)) => {
                            let mut config = self.config.output.clone();
                            config.mode = mode;
                            config
                        }
                        _ => {
                            if let Some(mode) = profile_output_mode {
                                let mut config = self.config.output.clone();
                                config.mode = mode;
                                config
                            } else {
                                self.config.output.clone()
                            }
                        }
                    };

                    // Apply per-recording boolean overrides
                    if let Some(auto_submit) = auto_submit_override {
                        output_config.auto_submit = auto_submit;
                    }
                    if let Some(shift_enter) = shift_enter_override {
                        output_config.shift_enter_newlines = shift_enter;
                    }

                    // If smart auto-submit triggered, enable auto_submit for this cycle
                    if smart_submit {
                        output_config.auto_submit = true;
                    }

                    // Inject keyboard layout/variant hints derived from the
                    // transcriber's detected language (issue #180). Skipped
                    // per field when the user has already set explicit
                    // `eitype_xkb_*` / `dotool_xkb_*` values, so static
                    // configuration wins over auto-detection.
                    if let Some(ref transcriber) = active_transcriber {
                        if let Some(lang) = transcriber.last_detected_language() {
                            let applied = output_config.apply_language_xkb_hint(&lang);
                            if applied.is_empty() {
                                tracing::debug!(
                                    "No XKB mapping for detected language '{}'; \
                                     not setting a layout or variant hint",
                                    lang
                                );
                            } else {
                                if applied.eitype_layout_applied {
                                    if let Some(ref layout) = applied.layout {
                                        tracing::debug!(
                                            "Auto layout for eitype: language='{}' -> layout='{}'",
                                            lang,
                                            layout
                                        );
                                    }
                                }
                                if applied.dotool_layout_applied {
                                    if let Some(ref layout) = applied.layout {
                                        tracing::debug!(
                                            "Auto layout for dotool: language='{}' -> layout='{}'",
                                            lang,
                                            layout
                                        );
                                    }
                                }
                                if applied.eitype_variant_applied {
                                    if let Some(ref variant) = applied.variant {
                                        tracing::debug!(
                                            "Auto variant for eitype: language='{}' -> variant='{}'",
                                            lang,
                                            variant
                                        );
                                    }
                                }
                                if applied.dotool_variant_applied {
                                    if let Some(ref variant) = applied.variant {
                                        tracing::debug!(
                                            "Auto variant for dotool: language='{}' -> variant='{}'",
                                            lang,
                                            variant
                                        );
                                    }
                                }
                            }
                        }
                    }

                    let output_chain = output::create_output_chain(&output_config);

                    // Output the text (recalling the window + sub-target captured
                    // when the selector finished, then inserting).
                    if !state.is_recording() {
                        *state = State::Outputting {
                            text: final_text.clone(),
                        };
                    }

                    // Surface the arrived transcript immediately to the popup
                    // without blocking recall or insertion.
                    if self.config.output.notification.on_transcription {
                        let notify_text = final_text.clone();
                        let show_engine_icon = self.config.output.notification.show_engine_icon;
                        let engine = self.config.engine;
                        let urgency = self.config.output.notification.urgency.clone();
                        tokio::spawn(async move {
                            output::send_transcription_notification(
                                &notify_text,
                                show_engine_icon,
                                engine,
                                &urgency,
                            )
                            .await;
                        });
                    }

                    let output_options = output::OutputOptions {
                        pre_output_command: output_config.pre_output_command.as_deref(),
                        post_output_command: output_config.post_output_command.as_deref(),
                        wait_for_modifier_release: output_config.wait_for_modifier_release,
                        modifier_release_timeout: std::time::Duration::from_millis(
                            output_config.modifier_release_timeout_ms,
                        ),
                        click_to_focus: output_config.click_to_focus,
                        click_to_focus_delay: std::time::Duration::from_millis(
                            output_config.click_to_focus_delay_ms as u64,
                        ),
                        focus_method: output_config.click_to_focus_method,
                        fallback_to_clipboard: output_config.fallback_to_clipboard,
                        driver_order: output_config.driver_order.as_deref(),
                        captured_focus: delivery.captured_focus.as_ref(),
                        focus_recall_command: output_config.focus_recall_command.as_deref(),
                    };

                    if let Err(e) =
                        output::output_with_fallback(&output_chain, &final_text, output_options)
                            .await
                    {
                        tracing::error!("Output failed: {}", e);
                    } else {
                        self.play_feedback(SoundEvent::TranscriptionComplete);
                    }

                    if !state.is_recording() {
                        *state = State::Idle;
                        self.sync_idle_or_transcribing_state();
                    }
                }
            }
            Ok(Err(e)) => {
                tracing::error!("Transcription failed: {}", e);
                self.reset_to_idle(state).await;
            }
            Err(e) => {
                // JoinError - task was cancelled or panicked
                if !join_error_poisons_engine(&e) {
                    tracing::debug!("Transcription task was cancelled");
                } else {
                    tracing::error!("Transcription task panicked: {}", e);

                    // spawn_blocking already kept the panic from reaching the
                    // daemon, so this is not about survival. It is about not
                    // reusing an engine whose internal state is whatever the
                    // panic left behind: drop the cached model so the next
                    // recording loads a clean one (#643).
                    //
                    // Only on a real panic. A cancellation is our own doing
                    // and leaves the engine perfectly usable.
                    if let Some(ref mut mm) = self.model_manager {
                        let dropped = mm.drop_loaded_models();
                        if dropped > 0 {
                            tracing::warn!(
                                "Dropped {} cached model(s) after the panic; \
                                 the next recording will reload",
                                dropped
                            );
                        }
                    }
                    // model_manager only covers Whisper. Every other engine
                    // clones from transcriber_preloaded, so a poisoned
                    // instance there has to be discarded the same way;
                    // get_transcriber_for_recording re-creates it on the
                    // next recording.
                    if self.transcriber_preloaded.take().is_some() {
                        tracing::warn!(
                            "Dropped the preloaded transcriber after the panic; \
                             the next recording will re-create it"
                        );
                    }
                }
                self.reset_to_idle(state).await;
            }
        }
    }

    /// Fire a desktop notification when the running binary can't service
    /// the configured engine (e.g. `engine = "parakeet"` but the wrapper
    /// dispatches to a CPU Whisper variant — the Ryan case from #450).
    /// Logged at WARN regardless, so journalctl users see it too.
    fn warn_on_variant_mismatch(&self) {
        let inventory = crate::setup::binary::inventory();
        let Some(mismatch) = crate::setup::variant_check::detect_mismatch(&self.config, &inventory)
        else {
            return;
        };

        let active = mismatch
            .active_variant_name
            .as_deref()
            .unwrap_or("the running binary");
        let title = format!("Voxtype: {} unavailable", mismatch.configured_engine);
        let body = match &mismatch.remediation {
            crate::setup::variant_check::Remediation::SwitchToVariant { target } => format!(
                "{} was built without --features {}. \
                 Run `sudo voxtype setup onnx --enable` (or open `voxtype configure` and press F2) \
                 to switch to {}.",
                active,
                mismatch.required_feature,
                target.binary_name(),
            ),
            crate::setup::variant_check::Remediation::Rebuild { feature } => format!(
                "This source build was compiled without --features {}. \
                 Rebuild voxtype with that feature to enable the {} engine.",
                feature, mismatch.configured_engine,
            ),
        };

        tracing::warn!(
            engine = mismatch.configured_engine,
            feature = mismatch.required_feature,
            active = active,
            "Variant mismatch at daemon startup: {}",
            body
        );
        crate::notification::send_sync(&title, &body);
    }

    /// Run the daemon main loop
    pub async fn run(&mut self) -> Result<()> {
        tracing::info!("Starting voxtype daemon");

        // Single-instance lock before anything else. Pidlock has no Drop
        // impl, so holding the binding for run()'s lifetime keeps it; a
        // crashed daemon's leftover lockfile is recovered as stale on the
        // next start.
        let _instance_lock = acquire_instance_lock(&Config::runtime_dir())?;

        // Engine-vs-binary mismatch check at startup so users see a desktop
        // notification before the first transcription attempt would fail.
        // create_transcriber() below will surface the same error in logs,
        // but logs go to journald and most users never see them. A
        // notify-send pops up where the user is actually looking. See
        // #450 — the silent v0.6.x to v0.7.0 wrapper-flip incident.
        self.warn_on_variant_mismatch();

        // Streaming dictation types characters at the cursor while the user is
        // still holding the PTT key. On Wayland compositors backed by libinput
        // (Hyprland, Sway, River) those synthetic key events clobber the held-
        // key state tracker, so the physical key release never fires bindrd and
        // the daemon gets stuck in streaming. Force toggle activation when
        // streaming is enabled. The user's config file is left untouched; this
        // override only applies to the running daemon.
        if self.config.streaming_active()
            && self.config.hotkey.mode == crate::config::ActivationMode::PushToTalk
        {
            tracing::warn!(
                "Streaming transcription requires toggle activation, not push-to-talk. \
                 Auto-promoting [hotkey] mode from push_to_talk to toggle for this session. \
                 Streaming output types characters at the cursor while you dictate; if your \
                 PTT key is held during typing, libinput-based compositors (Hyprland, Sway, \
                 River) lose track of the held-key state and the release event never fires. \
                 Update your config to set [hotkey] mode = \"toggle\" to silence this warning."
            );
            self.config.hotkey.mode = crate::config::ActivationMode::Toggle;
        }

        // Clean up any stale cancel and profile override files from previous runs
        cleanup_cancel_file();
        let _ = std::fs::remove_file(Config::runtime_dir().join(START_REQUEST_FILE));
        cleanup_profile_override();

        // Clean up any stale meeting command files
        cleanup_meeting_files();

        // Mark any orphaned active meetings as completed
        cleanup_stale_meetings(&self.config);

        // Write PID file for external control via signals
        self.pid_file_path = write_pid_file();

        // Set up signal handlers for external control
        let sigusr1 = signal(SignalKind::user_defined1()).map_err(|e| {
            crate::error::VoxtypeError::Config(format!("Failed to set up SIGUSR1 handler: {}", e))
        })?;
        let sigusr2 = signal(SignalKind::user_defined2()).map_err(|e| {
            crate::error::VoxtypeError::Config(format!("Failed to set up SIGUSR2 handler: {}", e))
        })?;
        let mut sigterm = signal(SignalKind::terminate()).map_err(|e| {
            crate::error::VoxtypeError::Config(format!("Failed to set up SIGTERM handler: {}", e))
        })?;

        crate::history::prune_on_start(&self.config);

        // The control channel feeds the same start/stop arms as the signals.
        let (start_tx, start_rx) = tokio::sync::mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = tokio::sync::mpsc::unbounded_channel();
        match crate::control::serve(&crate::control::socket_path(), self.control_state.clone()) {
            Ok(mut commands) => {
                tokio::spawn(async move {
                    while let Some(command) = commands.recv().await {
                        let routed = match command {
                            crate::control::Command::Start => start_tx.send(()),
                            crate::control::Command::Stop => stop_tx.send(()),
                        };
                        if routed.is_err() {
                            break;
                        }
                    }
                });
            }
            Err(e) => tracing::warn!("Control socket unavailable: {}", e),
        }
        let mut sigusr1 = Trigger::new(sigusr1, start_rx);
        let mut sigusr2 = Trigger::new(sigusr2, stop_rx);

        // Ensure required directories exist
        Config::ensure_directories().map_err(|e| {
            crate::error::VoxtypeError::Config(format!("Failed to create directories: {}", e))
        })?;

        // Start the audio-level broadcaster for the OSD. Failure to bind
        // the socket is not fatal: the daemon still runs without an OSD
        // feed, and downstream code treats `level_hub == None` as "no OSD".
        let level_socket = audio::levels::default_socket_path();
        match audio::levels::LevelHub::start(level_socket.clone()).await {
            Ok(hub) => {
                tracing::info!("OSD audio level socket: {:?}", hub.socket_path());
                self.level_hub = Some(hub);
            }
            Err(e) => {
                tracing::warn!(
                    "Could not start OSD audio level socket at {:?}: {}",
                    level_socket,
                    e
                );
            }
        }

        // Spawn the OSD child if enabled and the level socket bound. Without
        // the socket the frontend has nothing to render, so skip the spawn
        // rather than burning a slot in the launcher's restart logic.
        if self.config.osd.enabled && self.level_hub.is_some() {
            self.osd_supervisor_task = Some(crate::osd::supervisor::spawn());
        }

        crate::daemon_status::publish_version();

        tracing::info!("Output mode: {:?}", self.config.output.mode);

        // Log state file if configured
        if let Some(ref path) = self.state_file_path {
            tracing::info!("State file: {:?}", path);
        }

        // Warn about profile modifiers that reference undefined profiles. Runs
        // before either platform's hotkey listener is created so the warning
        // surfaces regardless of evdev/rdev backend.
        if self.config.hotkey.enabled {
            for (key_name, profile_name) in &self.config.hotkey.profile_modifiers {
                if self.config.get_profile(profile_name).is_none() {
                    tracing::warn!(
                        "Profile modifier {} references undefined profile '{}' — \
                         add a [profiles.{}] section to your config",
                        key_name,
                        profile_name,
                        profile_name
                    );
                }
            }
        }

        // Initialize hotkey listener (Linux: evdev, macOS: rdev, Windows: WH_KEYBOARD_LL)
        #[cfg(target_os = "linux")]
        let mut hotkey_listener: Option<Box<dyn hotkey::HotkeyListener>> =
            if self.config.hotkey.enabled {
                tracing::info!("Hotkey: {}", self.config.hotkey.key);
                let secondary_model = self.config.whisper.secondary_model.clone();
                Some(hotkey::create_listener(
                    &self.config.hotkey,
                    secondary_model,
                )?)
            } else {
                tracing::info!(
                "Built-in hotkey disabled, use 'voxtype record' commands or compositor keybindings"
            );
                None
            };

        #[cfg(any(target_os = "macos", windows))]
        let mut hotkey_listener: Option<Box<dyn hotkey::HotkeyListener>> = if self
            .config
            .hotkey
            .enabled
        {
            tracing::info!("Hotkey: {}", self.config.hotkey.key);
            let secondary_model = self.config.whisper.secondary_model.clone();
            match hotkey::create_listener(&self.config.hotkey, secondary_model) {
                Ok(listener) => Some(listener),
                Err(e) => {
                    tracing::warn!("Failed to create hotkey listener: {}. Use 'voxtype record' commands instead.", e);
                    None
                }
            }
        } else {
            tracing::info!(
                "Built-in hotkey disabled, use 'voxtype record' commands or compositor keybindings"
            );
            None
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let hotkey_listener: Option<()> = {
            if self.config.hotkey.enabled {
                tracing::warn!(
                    "Built-in hotkey not supported on this platform, use 'voxtype record' commands"
                );
            }
            None
        };

        // Log default output chain (chain is created dynamically per-transcription to support overrides)
        let default_chain = output::create_output_chain(&self.config.output);
        tracing::debug!(
            "Default output chain: {}",
            default_chain
                .iter()
                .map(|o| o.name())
                .collect::<Vec<_>>()
                .join(" -> ")
        );
        drop(default_chain); // Not used; chain is created per-transcription

        // Initialize model manager for multi-model support (Whisper only)
        let mut model_manager = ModelManager::new(&self.config.whisper, self.config_path.clone());

        // Pre-load transcription model if on_demand_loading is disabled
        if !self.config.on_demand_loading() {
            tracing::info!("Loading transcription model: {}", self.config.model_name());
            match self.config.engine {
                crate::config::TranscriptionEngine::Whisper => {
                    if self.config.whisper.streaming {
                        // Streaming needs the transcriber in `transcriber_preloaded`
                        // so try_start_streaming can find it. The factory returns
                        // the sliding-window wrapper when [whisper] streaming = true.
                        if self.config.whisper.on_demand_loading {
                            tracing::warn!(
                                "[whisper] streaming requires on_demand_loading = false; \
                                 streaming will be unavailable"
                            );
                        }
                        self.transcriber_preloaded = Some(Arc::from(
                            crate::transcribe::create_transcriber(&self.config)?,
                        ));
                    } else {
                        // Use model manager for Whisper
                        if let Err(e) = model_manager.preload_primary() {
                            tracing::error!("Failed to preload model: {}", e);
                            return Err(crate::error::VoxtypeError::Transcribe(e));
                        }
                    }
                }
                crate::config::TranscriptionEngine::Parakeet
                | crate::config::TranscriptionEngine::Moonshine
                | crate::config::TranscriptionEngine::SenseVoice
                | crate::config::TranscriptionEngine::Paraformer
                | crate::config::TranscriptionEngine::Dolphin
                | crate::config::TranscriptionEngine::Omnilingual
                | crate::config::TranscriptionEngine::Cohere
                | crate::config::TranscriptionEngine::OpenVino
                | crate::config::TranscriptionEngine::Soniox => {
                    // Non-Whisper engines do their own setup; Soniox just validates
                    // API key + endpoint at construction (no model to download).
                    self.transcriber_preloaded = Some(Arc::from(
                        crate::transcribe::create_transcriber(&self.config)?,
                    ));
                    self.spawn_decode_calibration();
                }
            }
            tracing::info!("Model loaded, ready for voice input");
        } else {
            tracing::info!("On-demand loading enabled, model will be loaded when recording starts");
        }

        // Log secondary model if configured
        if let Some(ref secondary) = self.config.whisper.secondary_model {
            tracing::info!("Secondary model configured: {}", secondary);
            if let Some(ref modifier) = self.config.hotkey.model_modifier {
                tracing::info!("Model modifier key: {}", modifier);
            }
        }

        self.model_manager = Some(model_manager);

        // Start hotkey listener (if enabled)
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let mut hotkey_rx = if let Some(ref mut listener) = hotkey_listener {
            match listener.start() {
                Ok(rx) => Some(rx),
                Err(e) => {
                    tracing::warn!("Failed to start hotkey listener: {}. Use 'voxtype record' commands instead.", e);
                    None
                }
            }
        } else {
            None
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let mut hotkey_rx: Option<tokio::sync::mpsc::Receiver<HotkeyEvent>> = None;

        // Current state
        let mut state = State::Idle;

        // Audio capture (created fresh for each recording)
        let mut audio_capture: Option<Box<dyn AudioCapture>> = None;

        // Recording timeout
        let max_duration = Duration::from_secs(self.config.audio.max_duration_secs as u64);

        let activation_mode = self.config.hotkey.mode;
        if self.config.hotkey.enabled {
            let mode_desc = match activation_mode {
                ActivationMode::PushToTalk => "hold to record, release to transcribe",
                ActivationMode::Toggle => "press to start/stop recording",
            };
            tracing::info!(
                "Listening for hotkey: {} ({})",
                self.config.hotkey.key,
                mode_desc
            );
        }

        // Write initial state
        self.update_state("idle");

        // Main event loop
        // Cached transcriber for eager chunk processing during recording
        let mut eager_transcriber: Option<Arc<dyn Transcriber>> = None;

        // Streaming session locals (Some only while State::Streaming).
        let mut streaming_handle: Option<StreamHandle> = None;
        let mut streaming_session: Option<StreamingSession> = None;
        let mut streaming_chain: Option<Vec<Box<dyn TextOutput>>> = None;

        // Persistent poll timers for the recording and transcribing arms. A
        // `sleep()` arm is rebuilt every loop iteration, so it competes with
        // the unconditional 100ms poll below: both are due on the same tick,
        // select! picks one at random, and the loser starts over. That turned
        // the cancel check into a coin flip every 100ms (observed 0.1-0.5s
        // before a `record cancel` took effect). An Interval keeps its
        // deadline across iterations, so a missed tick fires on the next one.
        let mut recording_poll = tokio::time::interval(Duration::from_millis(100));
        recording_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut transcribing_poll = tokio::time::interval(Duration::from_millis(100));
        transcribing_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                // Handle hotkey events (only if hotkey listener is enabled)
                Some(hotkey_event) = async {
                    match &mut hotkey_rx {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match (hotkey_event, activation_mode) {
                        // === PUSH-TO-TALK MODE ===
                        (HotkeyEvent::Pressed { model_override, profile_override }, ActivationMode::PushToTalk) => {
                            tracing::debug!("Received HotkeyEvent::Pressed (push-to-talk), state.is_idle() = {}, model_override = {:?}, profile_override = {:?}",
                                state.is_idle(), model_override, profile_override);
                            if state.is_idle() {
                                if !self.accept_model_override(model_override.as_deref()).await {
                                    continue;
                                }
                                // Write profile override file if a profile modifier was held
                                if let Some(ref profile_name) = profile_override {
                                    write_profile_override(profile_name);
                                }

                                tracing::info!("Recording started");

                                // Send notification if enabled
                                if self.config.output.notification.on_recording_start {
                                    send_notification_with_lifetime("Push to Talk Active", "Recording...", self.config.output.notification.show_engine_icon, self.config.engine, &self.config.output.notification.urgency, Lifetime::UntilClosed).await;
                                }

                                // Prepare model for transcription
                                self.prepare_for_recording(model_override.as_deref());

                                // Pause or duck playback before either capture path opens
                                // the microphone.
                                self.suppress_recording_media().await;

                                // Try streaming first; fall through to batch if the engine
                                // doesn't support streaming or setup fails.
                                if self.try_start_streaming(
                                    &mut state,
                                    &mut audio_capture,
                                    &mut streaming_handle,
                                    &mut streaming_session,
                                    &mut streaming_chain,
                                    model_override.clone(),
                                    false,
                                ).await {
                                    tracing::info!("Streaming session started (push-to-talk)");
                                } else {
                                    // Create and start audio capture
                                    tracing::debug!("Creating audio capture with device: {}", self.config.audio.device);
                                    match self.start_recording_capture(false).await {
                                        Ok(capture) => {
                                            tracing::debug!("Audio capture started successfully");
                                            audio_capture = Some(capture);

                                            // Use EagerRecording state if eager_processing is enabled
                                            if self.config.whisper.eager_processing {
                                                tracing::info!("Using eager input processing");
                                                state = State::EagerRecording {
                                                    started_at: std::time::Instant::now(),
                                                    model_override: model_override.clone(),
                                                    accumulated_audio: Vec::new(),
                                                    committed_samples: 0,
                                                    chunks_sent: 0,
                                                    chunk_results: Vec::new(),
                                                    tasks_in_flight: 0,
                                                };
                                            } else {
                                                state = State::Recording {
                                                    started_at: std::time::Instant::now(),
                                                    model_override: model_override.clone(),
                                                };
                                            }
                                            self.update_state("recording");
                                        }
                                        Err(()) => {
                                            // Helper already logged and played the error sound.
                                            self.restore_recording_media();
                                            cleanup_profile_override();
                                        }
                                    }
                                }
                            }
                        }

                        (HotkeyEvent::Released, ActivationMode::PushToTalk) => {
                            tracing::debug!("Received HotkeyEvent::Released (push-to-talk), state.is_recording() = {}", state.is_recording());
                            if state.is_streaming() {
                                let mut locked = streaming_session
                                    .as_ref()
                                    .is_some_and(|s| s.has_captured_focus());
                                if !locked && self.should_capture_focus_for(&None, None) {
                                    let captured = self.capture_hovered_focus().await;
                                    locked = captured.is_some();
                                    if let Some(s) = streaming_session.as_mut() {
                                        s.set_captured_focus(captured);
                                    }
                                }
                                self.stop_streaming_capture(&mut audio_capture).await;
                                if locked {
                                    tracing::debug!("Streaming push-to-talk released; draining late finals into recalled target");
                                } else {
                                    tracing::debug!("Streaming push-to-talk released; closing audio capture and disowning session");
                                    streaming_session = None;
                                    streaming_chain = None;
                                }
                            } else if let State::Recording { model_override, .. } = &state {
                                let model_override = model_override.clone();

                                self.start_transcription_task(
                                    &mut state,
                                    &mut audio_capture,
                                    model_override,
                                ).await;
                            } else if state.is_eager_recording() {
                                self.start_eager_finalization_task(
                                    &mut state,
                                    &mut audio_capture,
                                    &mut eager_transcriber,
                                ).await;
                            }
                        }

                        // === TOGGLE MODE ===
                        (HotkeyEvent::Pressed { model_override, profile_override }, ActivationMode::Toggle) => {
                            tracing::debug!("Received HotkeyEvent::Pressed (toggle), state.is_idle() = {}, state.is_recording() = {}, model_override = {:?}, profile_override = {:?}",
                                state.is_idle(), state.is_recording(), model_override, profile_override);

                            if state.is_idle() {
                                if !self.accept_model_override(model_override.as_deref()).await {
                                    continue;
                                }
                                // Write profile override file if a profile modifier was held
                                if let Some(ref profile_name) = profile_override {
                                    write_profile_override(profile_name);
                                }

                                // Start recording
                                tracing::info!("Recording started (toggle mode)");

                                if self.config.output.notification.on_recording_start {
                                    send_notification_with_lifetime("Recording Started", "Press hotkey again to stop", self.config.output.notification.show_engine_icon, self.config.engine, &self.config.output.notification.urgency, Lifetime::UntilClosed).await;
                                }

                                // Prepare model for transcription
                                self.prepare_for_recording(model_override.as_deref());

                                self.suppress_recording_media().await;

                                if self.try_start_streaming(
                                    &mut state,
                                    &mut audio_capture,
                                    &mut streaming_handle,
                                    &mut streaming_session,
                                    &mut streaming_chain,
                                    model_override.clone(),
                                    false,
                                ).await {
                                    tracing::info!("Streaming session started (toggle)");
                                } else {
                                    match self.start_recording_capture(false).await {
                                        Ok(capture) => {
                                            audio_capture = Some(capture);

                                            // Use EagerRecording state if eager_processing is enabled
                                            if self.config.whisper.eager_processing {
                                                tracing::info!("Using eager input processing");
                                                state = State::EagerRecording {
                                                    started_at: std::time::Instant::now(),
                                                    model_override: model_override.clone(),
                                                    accumulated_audio: Vec::new(),
                                                    committed_samples: 0,
                                                    chunks_sent: 0,
                                                    chunk_results: Vec::new(),
                                                    tasks_in_flight: 0,
                                                };
                                            } else {
                                                state = State::Recording {
                                                    started_at: std::time::Instant::now(),
                                                    model_override: model_override.clone(),
                                                };
                                            }
                                            self.update_state("recording");
                                        }
                                        Err(()) => {
                                            // Helper already logged and played the error sound.
                                            self.restore_recording_media();
                                            cleanup_profile_override();
                                        }
                                    }
                                }
                            } else if state.is_streaming() {
                                tracing::info!("Toggle stop while streaming; closing capture");
                                if streaming_session
                                    .as_ref()
                                    .is_some_and(|s| !s.has_captured_focus())
                                    && self.should_capture_focus_for(&None, None)
                                {
                                    let captured = self.capture_hovered_focus().await;
                                    if let Some(s) = streaming_session.as_mut() {
                                        s.set_captured_focus(captured);
                                    }
                                }
                                self.stop_streaming_capture(&mut audio_capture).await;
                            } else if let State::Recording { model_override: current_model_override, .. } = &state {
                                let model_override = current_model_override.clone();

                                // Stop recording and start transcription
                                self.start_transcription_task(
                                    &mut state,
                                    &mut audio_capture,
                                    model_override,
                                ).await;
                            } else if state.is_eager_recording() {
                                self.start_eager_finalization_task(
                                    &mut state,
                                    &mut audio_capture,
                                    &mut eager_transcriber,
                                ).await;
                            }
                        }

                        (HotkeyEvent::Released, ActivationMode::Toggle) => {
                            // In toggle mode, we ignore key release events
                            tracing::trace!("Ignoring HotkeyEvent::Released in toggle mode");
                        }

                        // === CANCEL KEY (works in both modes) ===
                        (HotkeyEvent::Cancel, _) => {
                            tracing::debug!("Received HotkeyEvent::Cancel");

                            if state.is_streaming() {
                                tracing::info!("Streaming cancelled via hotkey");
                                self.cancel_streaming_to_idle(
                                    &mut state,
                                    &mut audio_capture,
                                    &mut streaming_handle,
                                    &mut streaming_session,
                                    &mut streaming_chain,
                                    "Recording discarded",
                                ).await;
                            } else if state.is_recording() {
                                tracing::info!("Recording cancelled via hotkey");

                                // A cancelled external-trigger session is
                                // still an ended session — tell the caller
                                // and disarm tracking.
                                self.end_external_session(state.is_recording()).await;

                                // Stop recording and discard audio
                                if let Some(mut capture) = audio_capture.take() {
                                    let _ = capture.stop().await;
                                }
                                self.restore_recording_media();

                                // Cancel any pending model load task
                                if let Some(task) = self.model_load_task.take() {
                                    task.abort();
                                }

                                // Cancel any pending eager chunk tasks
                                for (_, task) in self.eager_chunk_tasks.drain(..) {
                                    task.abort();
                                }

                                discard_recording_overrides();
                                state = State::Idle;
                                self.update_state("idle");
                                self.play_feedback(SoundEvent::Cancelled);

                                // Run post_output_command to reset compositor submap
                                if let Some(cmd) = &self.config.output.post_output_command {
                                    if let Err(e) = output::run_hook(cmd, "post_output").await {
                                        tracing::warn!("{}", e);
                                    }
                                }

                                end_recording_notification("Cancelled", "Recording discarded", &self.config.output.notification, self.config.engine).await;
                            } else if matches!(state, State::Transcribing { .. }) || !self.pending_transcriptions.is_empty() {
                                tracing::info!("Transcription cancelled via hotkey");

                                // Abort all in-flight transcription tasks and discard recall targets.
                                self.abort_pending_transcriptions();

                                discard_recording_overrides();
                                state = State::Idle;
                                self.update_state("idle");
                                self.play_feedback(SoundEvent::Cancelled);

                                // Run post_output_command to reset compositor submap
                                if let Some(cmd) = &self.config.output.post_output_command {
                                    if let Err(e) = output::run_hook(cmd, "post_output").await {
                                        tracing::warn!("{}", e);
                                    }
                                }

                                end_recording_notification("Cancelled", "Transcription aborted", &self.config.output.notification, self.config.engine).await;
                            } else {
                                tracing::trace!("Cancel ignored - not recording or transcribing");
                            }
                        }
                    }
                }

                // Check for recording timeout and cancel requests
                _ = recording_poll.tick(), if state.is_recording() => {
                    // Check for cancel request first
                    if check_cancel_requested() {
                        self.cancel_requested_session(
                            &mut state,
                            &mut audio_capture,
                            &mut streaming_handle,
                            &mut streaming_session,
                            &mut streaming_chain,
                            &mut eager_transcriber,
                        ).await;
                        continue;
                    }

                    // Populate eager transcriber cache on first poll
                    if eager_transcriber.is_none() && state.is_eager_recording() {
                        let model_override = match &state {
                            State::EagerRecording { model_override, .. } => model_override.clone(),
                            _ => None,
                        };
                        let separate_override = model_override.as_deref().is_some_and(|name| {
                            matches!(
                                model_catalog::override_route(&self.config, name),
                                Ok(model_catalog::OverrideRoute::Separate { .. })
                            )
                        });
                        let model_override = model_override.as_deref();
                        if separate_override {
                            // Chunks wait until the override model has loaded;
                            // whatever is left over is transcribed at stop.
                            if let Some(name) = model_override {
                                eager_transcriber = self.ready_override(name).await;
                            }
                        } else {
                            eager_transcriber = self.transcriber_preloaded.clone();
                        }
                        if !separate_override && eager_transcriber.is_none() {
                            eager_transcriber = self.resolve_eager_transcriber(model_override);
                        }
                    }

                    if let State::EagerRecording {
                        accumulated_audio,
                        committed_samples,
                        chunks_sent,
                        chunk_results,
                        tasks_in_flight,
                        ..
                    } = &mut state
                    {
                        if let Some(ref mut capture) = audio_capture {
                            let new_samples = capture.get_samples().await;
                            if !new_samples.is_empty() {
                                accumulated_audio.extend(new_samples);
                            }
                        }

                        if let Some(ref transcriber) = eager_transcriber {
                            let transcriber = transcriber.clone();
                            self.process_eager_chunks(
                                accumulated_audio,
                                committed_samples,
                                chunks_sent,
                                tasks_in_flight,
                                &transcriber,
                            );
                        }

                        let completed = self.poll_chunk_tasks().await;
                        if !completed.is_empty() {
                            *tasks_in_flight = tasks_in_flight.saturating_sub(completed.len());
                            chunk_results.extend(completed);
                        }
                    }

                    // Silence-based auto-stop for external-trigger
                    // (wake-word) sessions. Checked from this tick rather
                    // than a standalone sleep arm: `loop { select! }` rebuilds
                    // every arm future each iteration, so a 300 ms sleep arm
                    // here was permanently starved by this same 100 ms tick
                    // and never fired. 100 ms granularity is plenty for a
                    // multi-second threshold.
                    if self.is_external_trigger && state.is_recording() {
                        if let Some(tracker) = &self.silence_tracker {
                            if let Some(timeout_secs) =
                                self.config.audio.external_trigger_silence_timeout_secs
                            {
                                let elapsed = tracker.silence_elapsed().await;
                                if elapsed.as_secs_f32() >= timeout_secs {
                                    tracing::info!(
                                        "Silence timeout ({:.1}s >= {:.1}s), auto-stopping",
                                        elapsed.as_secs_f32(),
                                        timeout_secs
                                    );
                                    self.stop_active_recording(
                                        &mut state,
                                        &mut audio_capture,
                                        &mut streaming_session,
                                        &mut streaming_chain,
                                        &mut eager_transcriber,
                                    )
                                    .await;
                                    continue;
                                }
                            }
                        }
                    }

                    // Check for recording timeout. Skip when audio_capture is
                    // already gone so we don't re-fire cleanup on every 100ms
                    // tick while the streaming session drains server-side
                    // (state stays Streaming until Ended arrives).
                    let timeout_fired = audio_capture.is_some()
                        && state.recording_duration().is_some_and(|d| d > max_duration);
                    if timeout_fired {
                        // A hard-capped session is ending on voxtype's own
                        // initiative (not the caller's `record stop`) — end
                        // it as an external-trigger session so the caller is
                        // told, and the silence tracker is disarmed.
                        self.end_external_session(state.is_recording()).await;

                        // Streaming has its own clean stop path: skip the
                        // batch_transcribe branch below to avoid opening a
                        // second WS session for audio already being processed
                        // by the active streaming one.
                        if state.is_streaming() {
                            tracing::warn!(
                                "Recording timeout ({:.0}s limit) while streaming; closing capture",
                                max_duration.as_secs_f32()
                            );
                            self.stop_streaming_capture(&mut audio_capture).await;
                            continue;
                        }

                        tracing::warn!(
                            "Recording timeout ({:.0}s limit), transcribing captured audio",
                            max_duration.as_secs_f32()
                        );


                        let model_override = match &state {
                            State::Recording { model_override, .. } => model_override.clone(),
                            State::EagerRecording { model_override, .. } => model_override.clone(),
                            _ => None,
                        };

                        if state.is_eager_recording() {
                            self.start_eager_finalization_task(
                                &mut state,
                                &mut audio_capture,
                                &mut eager_transcriber,
                            ).await;
                        } else {
                            for (_, task) in self.eager_chunk_tasks.drain(..) {
                                task.abort();
                            }

                            self.start_transcription_task(
                                &mut state,
                                &mut audio_capture,
                                model_override,
                            ).await;
                        }
                    }
                }

                // Handle SIGUSR1 - start recording (for compositor keybindings)
                _ = sigusr1.recv() => {
                    tracing::debug!("Received SIGUSR1 (start recording)");
                    let start_request = StartRequest::read();
                    // A `record cancel` sent just before this start is still
                    // waiting for its poll tick. Apply it first so commands
                    // take effect in the order they were issued; otherwise
                    // this start lands on the still-live session and is lost.
                    if (cancel_applies_to(&state) || !self.pending_transcriptions.is_empty())
                        && check_cancel_requested()
                    {
                        self.cancel_requested_session(
                            &mut state,
                            &mut audio_capture,
                            &mut streaming_handle,
                            &mut streaming_session,
                            &mut streaming_chain,
                            &mut eager_transcriber,
                        ).await;
                    }
                    if !state.is_idle() {
                        tracing::info!(
                            "Ignoring start request: daemon is {} (stop or cancel it first)",
                            state
                        );
                    } else {
                        // Read model override from file (set by `voxtype record start --model X`)
                        let model_override = read_model_override();
                        if !self.accept_model_override(model_override.as_deref()).await {
                            continue;
                        }
                        tracing::info!("Recording started (external trigger), model_override = {:?}", model_override);

                        if self.config.output.notification.on_recording_start {
                            send_notification_with_lifetime("Recording Started", "External trigger", self.config.output.notification.show_engine_icon, self.config.engine, &self.config.output.notification.urgency, Lifetime::UntilClosed).await;
                        }

                        // Prepare model for transcription
                        self.prepare_for_recording(model_override.as_deref());

                        self.suppress_recording_media().await;

                        // A start request scopes the stale-cancel check to
                        // this start; hotkey starts carry none.
                        self.start_request = start_request.issued_at;
                        if self.try_start_streaming(
                            &mut state,
                            &mut audio_capture,
                            &mut streaming_handle,
                            &mut streaming_session,
                            &mut streaming_chain,
                            model_override.clone(),
                            true,
                        ).await {
                            tracing::info!("Streaming session started (SIGUSR1)");
                        } else {
                            match self.start_recording_capture(true).await {
                                Ok(capture) => {
                                    audio_capture = Some(capture);

                                    // Use EagerRecording state if eager_processing is enabled
                                    if self.config.whisper.eager_processing {
                                        tracing::info!("Using eager input processing");
                                        state = State::EagerRecording {
                                            started_at: std::time::Instant::now(),
                                            model_override,
                                            accumulated_audio: Vec::new(),
                                            committed_samples: 0,
                                            chunks_sent: 0,
                                            chunk_results: Vec::new(),
                                            tasks_in_flight: 0,
                                        };
                                    } else {
                                        state = State::Recording {
                                            started_at: std::time::Instant::now(),
                                            model_override,
                                        };
                                    }
                                    self.update_state("recording");
                                }
                                Err(()) => {
                                    // Helper already logged and played the error sound.
                                    self.restore_recording_media();
                                }
                            }
                        }
                        self.start_request = None;
                    }
                }

                // Handle SIGUSR2 - stop recording (for compositor keybindings)
                _ = sigusr2.recv() => {
                    tracing::debug!("Received SIGUSR2 (stop recording)");
                    // Same ordering rule as SIGUSR1: a cancel issued before
                    // this stop discards the recording instead of the stop
                    // transcribing it.
                    if (cancel_applies_to(&state) || !self.pending_transcriptions.is_empty())
                        && check_cancel_requested()
                    {
                        self.cancel_requested_session(
                            &mut state,
                            &mut audio_capture,
                            &mut streaming_handle,
                            &mut streaming_session,
                            &mut streaming_chain,
                            &mut eager_transcriber,
                        ).await;
                    }
                    self.stop_active_recording(
                        &mut state,
                        &mut audio_capture,
                        &mut streaming_session,
                        &mut streaming_chain,
                        &mut eager_transcriber,
                    ).await;
                }

                // Handle transcription task completion (FIFO order, each with
                // its own locked FocusTarget captured at selector finish).
                result = async {
                    match self.pending_transcriptions.front_mut() {
                        Some(pending) => (&mut pending.task).await,
                        None => std::future::pending().await,
                    }
                }, if !self.pending_transcriptions.is_empty() => {
                    if let Some(pending) = self.pending_transcriptions.pop_front() {
                        self.handle_transcription_result(
                            &mut state,
                            result,
                            Some(pending.transcriber),
                            pending.delivery,
                        )
                        .await;
                    }
                }

                // Streaming event pump (active only while State::Streaming).
                event = async {
                    match streaming_handle.as_mut() {
                        Some(h) => h.events.recv().await,
                        None => std::future::pending().await,
                    }
                }, if state.is_streaming() && streaming_handle.is_some() => {
                    // File-output sessions (`--file=path`) accumulate into
                    // finalized_text via the `_silent` session methods
                    // instead of typing through `chain` — there's no
                    // cursor/focused window to type into, and doing so
                    // anyway is exactly the leak this branch exists to
                    // avoid (see the SIGUSR2 handler below).
                    let file_output = matches!(
                        &state,
                        State::Streaming { file_output_path: Some(_), .. }
                    );
                    match event {
                        Some(StreamingEvent::Partial { text, .. }) => {
                            if let Some(s) = streaming_session.as_mut() {
                                if file_output {
                                    s.observe_partial_delta(&text);
                                } else if let Some(chain) = streaming_chain.as_ref() {
                                    if let Err(e) = s.type_partial_delta(
                                        chain,
                                        text,
                                        self.config.output.pre_output_command.as_deref(),
                                        self.config.output.post_output_command.as_deref(),
                                    ).await {
                                        tracing::warn!("Streaming partial delta type failed: {}", e);
                                    }
                                }
                                if let State::Streaming { typed_chars, .. } = &mut state {
                                    *typed_chars = s.typed_chars();
                                }
                            }
                        }
                        Some(StreamingEvent::Final { text, .. }) => {
                            if let Some(s) = streaming_session.as_mut() {
                                if file_output {
                                    // Raw on purpose: file-mode text is
                                    // processed once, whole, at write time
                                    // in end_streaming — that also catches
                                    // matches spanning segment boundaries.
                                    s.commit_segment_silent(&text);
                                } else if let Some(chain) = streaming_chain.as_ref() {
                                    if let Err(e) = s.commit_segment(
                                        chain,
                                        &text,
                                        Some(&self.text_processor),
                                        self.config.output.pre_output_command.as_deref(),
                                        self.config.output.post_output_command.as_deref(),
                                    ).await {
                                        tracing::error!("Streaming commit_segment failed: {}", e);
                                    }
                                }
                                // Mirror typed_chars onto the state for cancel-rewind.
                                if let State::Streaming { typed_chars, finalized_text, .. } = &mut state {
                                    *typed_chars = s.typed_chars();
                                    finalized_text.clear();
                                    finalized_text.push_str(s.finalized_text());
                                }
                            }
                        }
                        Some(StreamingEvent::Replace { backspace, text, .. }) => {
                            if let Some(s) = streaming_session.as_mut() {
                                if file_output {
                                    // Raw on purpose — see the Final arm.
                                    s.replace_and_commit_silent(backspace, &text);
                                } else if let Some(chain) = streaming_chain.as_ref() {
                                    if let Err(e) = s.replace_and_commit(
                                        chain,
                                        backspace,
                                        &text,
                                        Some(&self.text_processor),
                                        self.config.output.pre_output_command.as_deref(),
                                        self.config.output.post_output_command.as_deref(),
                                    ).await {
                                        tracing::error!("Streaming replace_and_commit failed: {}", e);
                                    }
                                }
                                if let State::Streaming { typed_chars, finalized_text, .. } = &mut state {
                                    *typed_chars = s.typed_chars();
                                    finalized_text.clear();
                                    finalized_text.push_str(s.finalized_text());
                                }
                            }
                        }
                        Some(StreamingEvent::Error(err)) => {
                            tracing::error!("Streaming backend error: {}", err);
                            send_notification(
                                "Streaming Error",
                                &err.to_string(),
                                self.config.output.notification.show_engine_icon,
                                self.config.engine,
                                "critical",
                            ).await;
                            self.end_streaming(
                                &mut state,
                                &mut audio_capture,
                                &mut streaming_handle,
                                &mut streaming_session,
                                &mut streaming_chain,
                            ).await;
                        }
                        Some(StreamingEvent::Ended) | None => {
                            self.end_streaming(
                                &mut state,
                                &mut audio_capture,
                                &mut streaming_handle,
                                &mut streaming_session,
                                &mut streaming_chain,
                            ).await;
                        }
                    }
                }

                // Check for cancel during transcription
                _ = transcribing_poll.tick(), if matches!(state, State::Transcribing { .. }) || !self.pending_transcriptions.is_empty() => {
                    if check_cancel_requested() {
                        self.cancel_requested_session(
                            &mut state,
                            &mut audio_capture,
                            &mut streaming_handle,
                            &mut streaming_session,
                            &mut streaming_chain,
                            &mut eager_transcriber,
                        ).await;
                    }
                }

                // Clean up stale cancel file when idle and evict idle models
                _ = tokio::time::sleep(Duration::from_millis(500)), if matches!(state, State::Idle) && self.pending_transcriptions.is_empty() => {
                    // Silently consume any stale cancel request, unless it
                    // may belong to a start signal that has not landed yet.
                    if !Config::runtime_dir().join(START_REQUEST_FILE).exists() {
                        let _ = check_cancel_requested();
                    }

                }

                // === MEETING MODE HANDLERS ===

                // Poll for meeting commands (file-based IPC), and carry the
                // idle model eviction that used to live on the 500ms idle arm.
                //
                // That arm never ran: select! drops and recreates its
                // un-completed timer futures each iteration, so this
                // unconditional 100ms sleep restarted the 500ms sleep before
                // it could fire. #606 fixed the cancel-trigger half of that
                // starvation; eviction was the other half, and it meant a
                // daemon that loaded a model on demand never released it
                // (#644).
                _ = tokio::time::sleep(Duration::from_millis(100)) => {
                    // Evict roughly every 60s, and only while idle — unloading
                    // a model out from under a recording would be worse than
                    // holding it.
                    static EVICTION_COUNTER: std::sync::atomic::AtomicU32 =
                        std::sync::atomic::AtomicU32::new(0);
                    let count =
                        EVICTION_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if count.is_multiple_of(600) && matches!(state, State::Idle) {
                        if let Some(ref mut mm) = self.model_manager {
                            mm.evict_idle_models();
                        }
                    }

                    self.handle_meeting_triggers().await;
                }

                // Process meeting audio chunks
                _ = tokio::time::sleep(Duration::from_millis(50)), if self.meeting_active() => {
                    // The 100ms polling branch is starved by this faster one
                    // while a meeting records, so every meeting trigger is
                    // handled here too. A start that went unread here used to
                    // sit on disk and begin a second meeting the moment this
                    // one stopped.
                    if self.handle_meeting_triggers().await {
                        continue;
                    }

                    // Get samples from dual audio capture
                    if let Some(ref mut capture) = self.meeting_audio_capture {
                        let dual_samples = capture.get_samples().await;
                        self.meeting_mic_buffer.extend(dual_samples.mic);
                        self.meeting_loopback_buffer.extend(dual_samples.loopback);

                        self.process_buffered_meeting_audio(false).await;
                    }

                    // Check meeting timeout
                    if self.config.meeting.max_duration_mins > 0 {
                        if let Some(ref daemon) = self.meeting_daemon {
                            if let Some(duration) = daemon.state().elapsed() {
                                let max_duration = Duration::from_secs(
                                    self.config.meeting.max_duration_mins as u64 * 60
                                );
                                if duration > max_duration {
                                    tracing::warn!("Meeting timeout ({} min limit), stopping",
                                        self.config.meeting.max_duration_mins);
                                    if let Err(e) = self.stop_meeting().await {
                                        tracing::error!("Failed to stop meeting after timeout: {}", e);
                                    }
                                }
                            }
                        }
                    }
                }

                // Handle meeting events
                event = async {
                    match self.meeting_event_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                }, if self.meeting_event_rx.is_some() => {
                    match event {
                        Some(MeetingEvent::Started { meeting_id }) => {
                            tracing::info!("Meeting event: started {}", meeting_id);
                        }
                        Some(MeetingEvent::ChunkProcessed { chunk_id, segments }) => {
                            tracing::debug!("Meeting event: chunk {} processed with {} segments",
                                chunk_id, segments.len());
                        }
                        Some(MeetingEvent::Paused) => {
                            tracing::info!("Meeting event: paused");
                        }
                        Some(MeetingEvent::Resumed) => {
                            tracing::info!("Meeting event: resumed");
                        }
                        Some(MeetingEvent::Stopped { meeting_id }) => {
                            tracing::info!("Meeting event: stopped {}", meeting_id);
                        }
                        Some(MeetingEvent::Error(msg)) => {
                            tracing::error!("Meeting error: {}", msg);
                        }
                        None => {
                            // Channel closed
                            tracing::debug!("Meeting event channel closed");
                            self.meeting_event_rx = None;
                        }
                    }
                }

                // Handle graceful shutdown (SIGINT from Ctrl+C)
                _ = tokio::signal::ctrl_c() => {
                    tracing::info!("Received SIGINT, shutting down...");
                    break;
                }

                // Handle graceful shutdown (SIGTERM from systemctl stop)
                _ = sigterm.recv() => {
                    tracing::info!("Received SIGTERM, shutting down...");
                    break;
                }
            }
        }

        // Stop any active dictation capture before shutting down and always
        // restore media that this daemon suppressed for the session.
        let streaming_task = streaming_handle.take().map(|handle| {
            let _ = handle.cancel.send(());
            handle.task
        });
        self.cut_streaming_audio();
        if let Some(mut capture) = audio_capture.take() {
            let _ = capture.stop().await;
        }
        self.restore_recording_media();
        notification::close_persistent().await;
        if let Some(task) = streaming_task {
            let _ = task.await;
        }

        // Cleanup hotkey listener
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        if let Some(mut listener) = hotkey_listener {
            let _ = listener.stop(); // Best effort cleanup
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let _ = hotkey_listener; // Silence unused variable warning

        // Abort any pending transcription tasks
        self.abort_pending_transcriptions();

        // Abort any pending eager chunk tasks
        for (_, task) in self.eager_chunk_tasks.drain(..) {
            task.abort();
        }

        // Stop any active meeting
        if self.meeting_daemon.is_some() {
            tracing::info!("Stopping active meeting on shutdown");
            let _ = self.stop_meeting().await;
        }

        // Remove override files on shutdown
        cleanup_profile_override();

        // Remove state file on shutdown
        if let Some(ref path) = self.state_file_path {
            cleanup_state_file(path);
        }

        // Remove meeting state file on shutdown
        if let Some(ref path) = self.meeting_state_file_path {
            cleanup_state_file(path);
        }

        // Remove PID file on shutdown
        if let Some(ref path) = self.pid_file_path {
            cleanup_pid_file(path);
        }

        // Remove the OSD audio level socket so a stale path doesn't
        // confuse the next daemon start.
        if let Some(ref hub) = self.level_hub {
            hub.cleanup();
        }

        tracing::info!("Daemon stopped");

        // Exit without unwinding. Everything this daemon owns is already
        // released above: profile override, state file, meeting state file,
        // PID file and the OSD level socket. What remains between here and
        // `main` returning is tokio teardown plus `_dl_fini` running the
        // static destructors of ONNX Runtime, ROCm/MIGraphX and PipeWire, and
        // that stretch is actively hostile:
        //
        //   * The ORT/MIGraphX stack releases a shared_ptr it has already
        //     freed, decrementing a refcount inside a chunk parked in glibc's
        //     448-byte bin. Nothing faults at the time. glibc aborts on the
        //     next free landing in that size class, which at exit is
        //     PipeWire's `pw_log_topic_unregister`. PipeWire is the detector,
        //     not the cause; any 448-class free would do it. Each abort costs
        //     a ~1.9 GB core dump, a desktop crash notification, and a unit
        //     recorded as `Failed with result 'core-dump'`.
        //   * ROCm's AsyncEventsLoop threads park indefinitely in KFD ioctls
        //     and MIGraphX's embedded LLVM thread pool never joins, so the
        //     same teardown can hang instead of aborting.
        //
        // ANY CLEANUP THIS DAEMON NEEDS MUST GO ABOVE THIS LINE. Code added
        // below it will never run.
        //
        // `_exit` skips stdio flushing. Rust's stderr is unbuffered so the
        // tracing output above is already out; anything that starts buffering
        // daemon output has to flush before reaching here.
        unsafe { libc::_exit(0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{TranscriptionEngine, WhisperMode};
    use std::fs;
    use tempfile::TempDir;

    /// Fallback output that records what it was handed.
    struct RecordingOutput {
        got: Arc<std::sync::Mutex<Option<String>>>,
        succeed: bool,
    }

    #[async_trait::async_trait]
    impl TextOutput for RecordingOutput {
        async fn output(&self, text: &str) -> std::result::Result<(), crate::error::OutputError> {
            *self.got.lock().unwrap() = Some(text.to_string());
            if self.succeed {
                Ok(())
            } else {
                Err(crate::error::OutputError::AllMethodsFailed)
            }
        }
        async fn is_available(&self) -> bool {
            true
        }
        fn name(&self) -> &'static str {
            "recording"
        }
    }

    /// Output config whose hooks log to `log`, noting whether `target`
    /// existed when each ran, so tests can see order relative to the write.
    fn hooked_output_config(log: &Path, target: &Path) -> crate::config::OutputConfig {
        let hook = |name: &str| {
            format!(
                "if [ -e '{t}' ]; then echo {name}:file >> '{l}'; else echo {name}:nofile >> '{l}'; fi",
                t = target.display(),
                l = log.display()
            )
        };
        crate::config::OutputConfig {
            pre_output_command: Some(hook("pre")),
            post_output_command: Some(hook("post")),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn file_output_runs_the_hooks_around_the_write() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("out.txt");
        let log = dir.path().join("hooks.log");
        let cfg = hooked_output_config(&log, &target);

        let delivery = deliver_to_file(&target, "hello", &cfg, &[]).await;

        assert_eq!(delivery, FileDelivery::Written);
        assert_eq!(fs::read_to_string(&target).unwrap(), "hello\n");
        // pre ran before the file existed, post after it was written.
        assert_eq!(fs::read_to_string(&log).unwrap(), "pre:nofile\npost:file\n");
    }

    #[tokio::test]
    async fn failed_file_write_falls_back_and_still_resets_the_submap() {
        let dir = TempDir::new().unwrap();
        // A parent that is a regular file fails even for root, unlike a
        // read-only directory.
        let blocker = dir.path().join("not-a-dir");
        fs::write(&blocker, "").unwrap();
        let target = blocker.join("out.txt");
        let log = dir.path().join("hooks.log");
        let cfg = hooked_output_config(&log, &target);
        let got = Arc::new(std::sync::Mutex::new(None));
        let fallback: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
            got: got.clone(),
            succeed: true,
        })];

        let delivery = deliver_to_file(&target, "rescue me", &cfg, &fallback).await;

        assert!(
            matches!(delivery, FileDelivery::FellBack(_)),
            "{delivery:?}"
        );
        assert_eq!(got.lock().unwrap().as_deref(), Some("rescue me"));
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "pre:nofile\npost:nofile\n"
        );
    }

    #[tokio::test]
    async fn failed_file_write_without_fallback_reports_the_loss() {
        let dir = TempDir::new().unwrap();
        let blocker = dir.path().join("not-a-dir");
        fs::write(&blocker, "").unwrap();
        let target = blocker.join("out.txt");
        let log = dir.path().join("hooks.log");
        let cfg = hooked_output_config(&log, &target);

        let delivery = deliver_to_file(&target, "gone", &cfg, &[]).await;

        assert!(matches!(delivery, FileDelivery::Lost(_)), "{delivery:?}");
        // The post hook runs even when nothing was delivered.
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "pre:nofile\npost:nofile\n"
        );
    }

    #[tokio::test]
    async fn failed_file_write_with_failing_fallback_reports_the_loss() {
        let dir = TempDir::new().unwrap();
        let blocker = dir.path().join("not-a-dir");
        fs::write(&blocker, "").unwrap();
        let target = blocker.join("out.txt");
        let cfg = crate::config::OutputConfig::default();
        let got = Arc::new(std::sync::Mutex::new(None));
        let fallback: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
            got: got.clone(),
            succeed: false,
        })];

        let delivery = deliver_to_file(&target, "gone", &cfg, &fallback).await;

        assert!(matches!(delivery, FileDelivery::Lost(_)), "{delivery:?}");
        assert_eq!(got.lock().unwrap().as_deref(), Some("gone"));
    }

    /// A cancel issued before a start/stop signal is applied first when the
    /// daemon has a live session, so `record cancel; record start` records
    /// again instead of the start landing on the session being cancelled.
    #[test]
    fn pending_cancel_applies_to_live_sessions_only() {
        let now = std::time::Instant::now();
        let live = [
            State::Recording {
                started_at: now,
                model_override: None,
            },
            State::EagerRecording {
                started_at: now,
                model_override: None,
                accumulated_audio: Vec::new(),
                committed_samples: 0,
                chunks_sent: 0,
                chunk_results: Vec::new(),
                tasks_in_flight: 0,
            },
            State::Streaming {
                started_at: now,
                model_override: None,
                partial_buffer: String::new(),
                finalized_text: String::new(),
                typed_chars: 0,
                file_output_path: None,
            },
            State::Transcribing { audio: Vec::new() },
        ];
        for state in &live {
            assert!(cancel_applies_to(state), "{state}");
        }

        // Idle triggers are consumed at the next capture start (#606);
        // output is already on its way and has no cancel path.
        assert!(!cancel_applies_to(&State::Idle));
        assert!(!cancel_applies_to(&State::Outputting {
            text: String::new()
        }));
    }

    struct FixedTranscriber(&'static str);

    impl Transcriber for FixedTranscriber {
        fn transcribe(&self, _samples: &[f32]) -> TranscriptionResult {
            Ok(self.0.to_string())
        }
    }

    fn parakeet_daemon(on_demand: bool) -> Daemon {
        let mut config = Config::default();
        config.audio.feedback.enabled = false;
        config.set_model_for(TranscriptionEngine::Parakeet, "parakeet-tdt-0.6b-v2");
        config.parakeet.as_mut().unwrap().on_demand_loading = on_demand;
        Daemon::new(config, None)
    }

    #[test]
    fn override_config_swaps_the_engine_and_turns_off_streaming() {
        let mut base = Config::default();
        base.set_model_for(TranscriptionEngine::Parakeet, "parakeet-tdt-0.6b-v2");
        base.parakeet.as_mut().unwrap().streaming = true;
        base.whisper.streaming = true;

        let whisper = override_config(&base, TranscriptionEngine::Whisper, "base.en");
        assert_eq!(whisper.engine, TranscriptionEngine::Whisper);
        assert_eq!(whisper.whisper.model, "base.en");
        assert!(!whisper.whisper.streaming);
        assert_eq!(whisper.whisper.remote_model, None);

        let parakeet =
            override_config(&base, TranscriptionEngine::Parakeet, "parakeet-tdt-0.6b-v3");
        let section = parakeet.parakeet.unwrap();
        assert_eq!(section.model, "parakeet-tdt-0.6b-v3");
        assert!(!section.streaming);

        // The daemon's own config is untouched.
        assert_eq!(base.engine, TranscriptionEngine::Parakeet);
        assert!(base.whisper.streaming);
    }

    #[test]
    fn remote_whisper_override_names_the_remote_model() {
        let mut base = Config::default();
        base.set_model_for(TranscriptionEngine::Parakeet, "parakeet-tdt-0.6b-v2");
        base.whisper.mode = Some(WhisperMode::Remote);
        let config = override_config(&base, TranscriptionEngine::Whisper, "large-v3");
        assert_eq!(config.whisper.remote_model.as_deref(), Some("large-v3"));
    }

    #[tokio::test]
    async fn override_transcriber_reuses_the_cached_instance() {
        let mut daemon = parakeet_daemon(false);
        let cached: Arc<dyn Transcriber> = Arc::new(FixedTranscriber("cached"));
        daemon.override_cache = Some(("base.en".to_string(), cached.clone()));

        let got = daemon
            .override_transcriber("base.en", TranscriptionEngine::Whisper, "base.en")
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&got, &cached));
        assert!(
            daemon.override_cache.is_some(),
            "kept loaded for the next override"
        );

        // Starting another recording with the same override doesn't reload.
        daemon.start_override_load("base.en", TranscriptionEngine::Whisper, "base.en");
        assert!(daemon.override_load_task.is_none());
    }

    #[tokio::test]
    async fn on_demand_override_is_released_after_use() {
        let mut daemon = parakeet_daemon(true);
        let cached: Arc<dyn Transcriber> = Arc::new(FixedTranscriber("cached"));
        daemon.override_cache = Some(("base.en".to_string(), cached.clone()));

        let got = daemon
            .override_transcriber("base.en", TranscriptionEngine::Whisper, "base.en")
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&got, &cached));
        assert!(daemon.override_cache.is_none());
    }

    #[tokio::test]
    async fn eager_chunks_pick_up_a_finished_override_load() {
        let mut daemon = parakeet_daemon(false);
        let task: TranscriberLoadTask = tokio::task::spawn_blocking(|| {
            Ok(Arc::new(FixedTranscriber("loaded")) as Arc<dyn Transcriber>)
        });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        daemon.override_load_task = Some(("base.en".to_string(), task));

        // A different override's load isn't touched.
        assert!(daemon.ready_override("small.en").await.is_none());
        assert!(daemon.override_load_task.is_some());

        let ready = daemon.ready_override("base.en").await.unwrap();
        assert_eq!(ready.transcribe(&[]).unwrap(), "loaded");
        assert!(daemon.override_load_task.is_none());
        assert!(matches!(&daemon.override_cache, Some((name, _)) if name == "base.en"));
    }

    /// Reports how many samples each call saw, so a test can tell one
    /// whole-utterance decode from stitched chunk decodes.
    struct LengthTranscriber;
    impl Transcriber for LengthTranscriber {
        fn transcribe(&self, samples: &[f32]) -> TranscriptionResult {
            Ok(format!("n{}", samples.len()))
        }
    }

    fn speech_like(samples: usize) -> Vec<f32> {
        (0..samples)
            .map(|i| 0.25 * (i as f32 * 0.08).sin())
            .collect()
    }

    fn no_delivery() -> DeliveryContext {
        DeliveryContext {
            output_override: None,
            profile_override: None,
            auto_submit_override: None,
            shift_enter_override: None,
            smart_auto_submit_cli: None,
            captured_focus: None,
        }
    }

    /// #54: when a whole-utterance decode fits the latency budget, the final
    /// text must come from one pass over all the audio, not from chunks
    /// decoded without context (which tripled Parakeet's word error rate).
    #[tokio::test]
    async fn eager_final_text_is_one_pass_when_it_fits_the_budget() {
        let transcriber: Arc<dyn Transcriber> = Arc::new(LengthTranscriber);
        let mut daemon = parakeet_daemon(false);
        daemon.config.whisper.eager_processing = true;
        daemon.config.whisper.eager_chunk_secs = 3.0;
        daemon.transcriber_preloaded = Some(transcriber.clone());

        let audio = speech_like(6 * 16_000);
        let mut committed = 0usize;
        let mut chunks_sent = 0usize;
        let mut tasks_in_flight = 0usize;
        daemon.process_eager_chunks(
            &audio,
            &mut committed,
            &mut chunks_sent,
            &mut tasks_in_flight,
            &transcriber,
        );

        let mut state = State::EagerRecording {
            started_at: Instant::now(),
            model_override: None,
            accumulated_audio: audio,
            committed_samples: committed,
            chunks_sent,
            chunk_results: Vec::new(),
            tasks_in_flight,
        };
        assert!(daemon.queue_eager_finalization(&mut state, transcriber, no_delivery()));
        let pending = daemon.pending_transcriptions.pop_front().unwrap();
        let text = pending.task.await.unwrap().unwrap();
        assert_eq!(text, "n96000", "final text must be one pass over all 6 s");
    }

    /// A decode that overlapped another may have waited on the engine, so
    /// only decodes that ran alone feed the cost model.
    #[test]
    fn cost_tracker_records_only_decodes_that_ran_alone() {
        let tracker = Arc::new(CostTracker::default());
        let ok: std::result::Result<(), ()> = tracker.timed(2.0, || Ok(()));
        assert!(ok.is_ok());
        assert!(tracker.model().estimate(2.0).is_some());

        tracker.reset();
        assert!(tracker.model().estimate(2.0).is_none());

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let outer = {
            let tracker = tracker.clone();
            std::thread::spawn(move || {
                tracker.timed(3.0, || {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok::<(), ()>(())
                })
            })
        };
        started_rx.recv().unwrap();
        tracker.timed(1.0, || Ok::<(), ()>(())).unwrap();
        release_tx.send(()).unwrap();
        outer.join().unwrap().unwrap();
        // The outer decode held the engine throughout, so its time is real;
        // the inner one started while the outer ran and may have waited.
        assert_eq!(
            tracker.model().recorded(),
            1,
            "only the decode that never overlapped another is recorded"
        );

        let failed: std::result::Result<(), ()> = tracker.timed(1.0, || Err(()));
        assert!(failed.is_err());
        assert_eq!(
            tracker.model().recorded(),
            1,
            "failed decodes are not timings"
        );
    }

    /// #54: once decodes have been timed, a recording whose one-pass decode
    /// would blow the budget falls back to chunks instead.
    #[tokio::test]
    async fn eager_final_text_uses_chunks_when_one_pass_is_too_slow() {
        let transcriber: Arc<dyn Transcriber> = Arc::new(LengthTranscriber);
        let mut daemon = parakeet_daemon(false);
        daemon.config.whisper.eager_processing = true;
        daemon.config.whisper.eager_chunk_secs = 3.0;
        daemon.transcriber_preloaded = Some(transcriber.clone());
        {
            // A slow CPU: 0.1 s per second of audio.
            let mut cost = daemon.decode_cost.model();
            cost.record(1.0, 0.1);
            cost.record(8.0, 0.8);
        }

        let audio = speech_like(6 * 16_000);
        let mut committed = 0usize;
        let mut chunks_sent = 0usize;
        let mut tasks_in_flight = 0usize;
        daemon.process_eager_chunks(
            &audio,
            &mut committed,
            &mut chunks_sent,
            &mut tasks_in_flight,
            &transcriber,
        );
        assert!(chunks_sent >= 1, "a slow engine must start chunking early");

        let mut state = State::EagerRecording {
            started_at: Instant::now(),
            model_override: None,
            accumulated_audio: audio,
            committed_samples: committed,
            chunks_sent,
            chunk_results: Vec::new(),
            tasks_in_flight,
        };
        assert!(daemon.queue_eager_finalization(&mut state, transcriber, no_delivery()));
        let pending = daemon.pending_transcriptions.pop_front().unwrap();
        let text = pending.task.await.unwrap().unwrap();
        assert_ne!(text, "n96000");
        let decoded: usize = text
            .split_whitespace()
            .map(|t| t[1..].parse::<usize>().unwrap())
            .sum();
        assert_eq!(decoded, 96_000, "chunks plus tail cover the recording once");
    }

    #[tokio::test]
    async fn eager_recording_uses_preloaded_parakeet_and_skips_silent_tail() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingTranscriber {
            calls: Arc<AtomicUsize>,
        }
        impl Transcriber for CountingTranscriber {
            fn transcribe(&self, _samples: &[f32]) -> TranscriptionResult {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(format!("chunk-{n}"))
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let transcriber: Arc<dyn Transcriber> = Arc::new(CountingTranscriber {
            calls: calls.clone(),
        });
        let mut daemon = parakeet_daemon(false);
        daemon.config.whisper.eager_processing = true;
        daemon.config.whisper.eager_chunk_secs = 3.0;
        daemon.config.whisper.eager_pause_flush_ms = 300;
        // This test covers the chunk path: a 0 budget never takes one pass.
        daemon.config.whisper.eager_full_pass_budget_ms = 0;
        daemon.config.vad.enabled = true;
        daemon.vad = Some(Arc::new(crate::vad::EnergyVad::new(&daemon.config.vad)));
        daemon.transcriber_preloaded = Some(transcriber.clone());

        // Preloaded Parakeet must resolve as an eager transcriber.
        let resolved = daemon
            .resolve_eager_transcriber(None)
            .expect("preloaded Parakeet must be returned for eager chunking");
        assert!(Arc::ptr_eq(&resolved, &transcriber));

        // 800ms of speech + 350ms of trailing silence should trigger an eager
        // pause-flush chunk while recording is still active.
        let mut audio: Vec<f32> = (0..12_800)
            .map(|i| 0.25 * (i as f32 * 0.08).sin())
            .collect();
        audio.extend(vec![0.0f32; 5_600]);

        let mut committed = 0usize;
        let mut chunks_sent = 0usize;
        let mut tasks_in_flight = 0usize;
        let spawned = daemon.process_eager_chunks(
            &audio,
            &mut committed,
            &mut chunks_sent,
            &mut tasks_in_flight,
            &resolved,
        );
        assert_eq!(spawned, 1);
        assert_eq!(chunks_sent, 1);
        assert!(committed >= 12_800 && committed < audio.len());

        // Append another 400ms of pure silence before release: finalization
        // must queue onto pending_transcriptions, return to Idle immediately,
        // skip transcribing the silent tail, and yield only chunk-0.
        audio.extend(vec![0.0f32; 6_400]);
        let mut state = State::EagerRecording {
            started_at: Instant::now(),
            model_override: None,
            accumulated_audio: audio,
            committed_samples: committed,
            chunks_sent,
            chunk_results: Vec::new(),
            tasks_in_flight,
        };
        let queued = daemon.queue_eager_finalization(
            &mut state,
            resolved,
            DeliveryContext {
                output_override: None,
                profile_override: None,
                auto_submit_override: None,
                shift_enter_override: None,
                smart_auto_submit_cli: None,
                captured_focus: None,
            },
        );
        assert!(queued);
        assert!(state.is_idle(), "finalization must be non-blocking");
        assert_eq!(daemon.pending_transcriptions.len(), 1);

        let pending = daemon.pending_transcriptions.pop_front().unwrap();
        let combined = pending.task.await.unwrap().unwrap();
        assert_eq!(combined, "chunk-0");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "silent tail must not invoke transcriber a second time"
        );
    }

    /// #643: the panic-recovery arm in handle_transcription_result must fire
    /// only for a real panic. Both JoinError flavors are constructed for real
    /// here — a task that panics and a task that gets aborted — because the
    /// two are indistinguishable by type and only differ in what
    /// `is_cancelled`/`is_panic` report.
    #[tokio::test]
    async fn join_error_distinguishes_panic_from_abort() {
        // Keep the spawned panic from printing a backtrace into test output.
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let panic_err = tokio::spawn(async { panic!("engine blew up") })
            .await
            .expect_err("a panicking task must yield a JoinError");
        std::panic::set_hook(prev_hook);
        assert!(panic_err.is_panic());
        assert!(join_error_poisons_engine(&panic_err));

        let aborted = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        });
        aborted.abort();
        let abort_err = aborted
            .await
            .expect_err("an aborted task must yield a JoinError");
        assert!(abort_err.is_cancelled());
        assert!(!join_error_poisons_engine(&abort_err));
    }

    // Helper to create a test runtime directory and set it up
    fn with_test_runtime_dir<F, R>(f: F) -> R
    where
        F: FnOnce(&std::path::Path) -> R,
    {
        let temp_dir = TempDir::new().unwrap();
        let runtime_dir = temp_dir.path();

        // We can't easily mock Config::runtime_dir(), so we test the file operations
        // directly using the same logic as the functions under test
        f(runtime_dir)
    }

    #[test]
    fn discarding_a_recording_clears_every_override_it_can_carry() {
        // The cancel paths used to clear four of these and leave
        // auto_submit/shift_enter behind for the next recording.
        let dir = TempDir::new().unwrap();
        for name in RECORDING_OVERRIDE_FILES {
            fs::write(dir.path().join(name), "x").unwrap();
        }
        fs::write(dir.path().join("unrelated"), "keep").unwrap();
        discard_recording_overrides_in(dir.path());
        for name in RECORDING_OVERRIDE_FILES {
            assert!(!dir.path().join(name).exists(), "{name} survived");
        }
        assert!(dir.path().join("unrelated").exists());
    }

    #[test]
    fn override_file_list_matches_the_readers() {
        // Every per-recording override the daemon reads must be discarded.
        for name in [
            "output_mode",
            "model",
            "profile",
            "auto_submit",
            "shift_enter",
            "smart_auto_submit",
        ] {
            assert!(
                RECORDING_OVERRIDE_FILES.contains(&format!("{name}_override").as_str()),
                "{name}"
            );
        }
    }

    #[test]
    fn an_empty_transcript_leaves_no_newline_behind() {
        let dir = TempDir::new().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();

        // Overwrite still replaces the previous transcript, with nothing.
        let overwrite = dir.path().join("overwrite.txt");
        fs::write(&overwrite, "previous transcript\n").unwrap();
        runtime
            .block_on(write_transcription_to_file(
                &overwrite,
                "",
                &FileMode::Overwrite,
            ))
            .unwrap();
        assert_eq!(fs::read_to_string(&overwrite).unwrap(), "");

        // Append adds nothing and doesn't create a missing file.
        let append = dir.path().join("append.txt");
        fs::write(&append, "first\n").unwrap();
        runtime
            .block_on(write_transcription_to_file(&append, "", &FileMode::Append))
            .unwrap();
        assert_eq!(fs::read_to_string(&append).unwrap(), "first\n");
        let missing = dir.path().join("missing.txt");
        runtime
            .block_on(write_transcription_to_file(&missing, "", &FileMode::Append))
            .unwrap();
        assert!(!missing.exists());

        // Non-empty text keeps its trailing newline.
        runtime
            .block_on(write_transcription_to_file(
                &append,
                "second",
                &FileMode::Append,
            ))
            .unwrap();
        assert_eq!(fs::read_to_string(&append).unwrap(), "first\nsecond\n");
    }

    #[test]
    fn overwrite_is_atomic_from_a_readers_point_of_view() {
        // A reader that polls for a non-empty transcript must never observe a
        // partial one, so the staged file must not be the target path and the
        // target must appear complete in one step.
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("dictation.txt");
        let staged = temp_sibling(&target);
        assert_ne!(staged, target);
        assert_eq!(staged.parent(), target.parent());

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime
            .block_on(write_transcription_to_file(
                &target,
                "the quick brown fox",
                &FileMode::Overwrite,
            ))
            .unwrap();

        assert_eq!(
            fs::read_to_string(&target).unwrap().trim_end(),
            "the quick brown fox"
        );
        assert!(!staged.exists(), "staging file must not survive the write");
    }

    #[test]
    fn overwrite_replaces_previous_transcript() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("dictation.txt");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for text in ["first pass", "second"] {
            runtime
                .block_on(write_transcription_to_file(
                    &target,
                    text,
                    &FileMode::Overwrite,
                ))
                .unwrap();
        }
        assert_eq!(fs::read_to_string(&target).unwrap().trim_end(), "second");
    }

    #[test]
    fn sidecar_sits_beside_the_transcript() {
        assert_eq!(
            result_sidecar_path(std::path::Path::new("/run/user/1000/x/dictation.txt")),
            std::path::PathBuf::from("/run/user/1000/x/dictation.txt.done")
        );
    }

    #[test]
    fn sidecar_reports_a_terminal_outcome() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("dictation.txt");

        write_result_sidecar(&target, &TranscriptOutcome::ok(19));
        let body = fs::read_to_string(result_sidecar_path(&target)).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(body.trim()).unwrap();
        assert_eq!(parsed["status"], "ok");
        assert_eq!(parsed["chars"], 19);
        assert!(parsed.get("message").is_none(), "ok carries no message");

        write_result_sidecar(&target, &TranscriptOutcome::empty());
        let body = fs::read_to_string(result_sidecar_path(&target)).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(body.trim()).unwrap();
        assert_eq!(parsed["status"], "empty");
        assert_eq!(parsed["chars"], 0);

        write_result_sidecar(&target, &TranscriptOutcome::error("disk went away"));
        let body = fs::read_to_string(result_sidecar_path(&target)).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(body.trim()).unwrap();
        assert_eq!(parsed["status"], "error");
        assert_eq!(parsed["message"], "disk went away");
    }

    #[test]
    fn test_validate_diarization_override_accepts_allowlist() {
        assert_eq!(
            validate_diarization_override("simple".to_string()),
            Some("simple".to_string())
        );
        assert_eq!(
            validate_diarization_override("ml".to_string()),
            Some("ml".to_string())
        );
    }

    #[test]
    fn test_validate_diarization_override_rejects_unknown() {
        // Random unknown value the daemon should never propagate.
        assert_eq!(validate_diarization_override("bogus".to_string()), None);

        // Path-traversal flavor — `ALLOWED_DIARIZATION_OVERRIDES` is an exact
        // string match so traversal can't sneak through, but the test pins
        // the contract.
        assert_eq!(
            validate_diarization_override("../../etc/passwd".to_string()),
            None
        );

        // Empty string (already filtered by `read_trimmed_nonempty` before
        // this function is reached, but defense-in-depth).
        assert_eq!(validate_diarization_override(String::new()), None);

        // Common case variations that look like the right thing but aren't:
        // case-sensitive match prevents these.
        assert_eq!(validate_diarization_override("ML".to_string()), None);
        assert_eq!(validate_diarization_override("Simple".to_string()), None);

        // Whitespace-padded values shouldn't slip through if the trim step
        // upstream somehow didn't fire.
        assert_eq!(validate_diarization_override(" ml".to_string()), None);
        assert_eq!(validate_diarization_override("ml ".to_string()), None);
    }

    #[test]
    fn test_validate_diarization_override_const_in_sync() {
        // Pin the allowlist contents so a future expansion of the CLI's
        // `value_parser` requires touching this test, keeping the daemon
        // and CLI surfaces in sync.
        assert_eq!(ALLOWED_DIARIZATION_OVERRIDES, &["simple", "ml"]);
    }

    /// #636: the OSD suppression marker is created and removed, never
    /// rewritten, because both OSD frontends treat "file exists" as the
    /// signal. Absent is the overwhelmingly common case and must be cheap.
    #[test]
    fn test_osd_suppression_marker_lifecycle() {
        with_test_runtime_dir(|dir| {
            let marker = dir.join("osd_suppressed");
            assert!(!marker.exists(), "marker must start absent");

            set_osd_suppressed_at(&marker, true);
            assert!(marker.exists(), "marker not written");

            // Idempotent: setting it twice is not an error and leaves one file.
            set_osd_suppressed_at(&marker, true);
            assert!(marker.exists());

            set_osd_suppressed_at(&marker, false);
            assert!(!marker.exists(), "marker not cleared");

            // Clearing an already-absent marker must not panic or error.
            set_osd_suppressed_at(&marker, false);
            assert!(!marker.exists());
        });
    }

    #[test]
    fn cancel_issued_after_a_start_request_targets_it() {
        // `record start; record cancel` back to back.
        assert!(cancel_targets_start(Some(100), Some(150)));
        assert!(cancel_targets_start(Some(100), Some(100)));
    }

    #[test]
    fn leftover_cancels_never_target_a_start() {
        // An idle `record cancel`, then a start: #606's stale trigger.
        assert!(!cancel_targets_start(Some(200), Some(150)));
        // Hotkey starts carry no request.
        assert!(!cancel_targets_start(None, Some(150)));
        // Cancels from an older CLI carry no stamp.
        assert!(!cancel_targets_start(Some(100), None));
        assert!(!cancel_targets_start(None, None));
    }

    #[test]
    fn trigger_stamps_round_trip_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cancel");
        let first = trigger_stamp();
        std::fs::write(&path, &first).unwrap();
        assert_eq!(read_trigger_stamp(&path), first.parse().ok());
        assert!(trigger_stamp().parse::<u128>().unwrap() >= first.parse::<u128>().unwrap());

        std::fs::write(&path, "cancel").unwrap();
        assert_eq!(read_trigger_stamp(&path), None);
        assert_eq!(read_trigger_stamp(&dir.path().join("missing")), None);
    }

    #[test]
    fn test_cancel_file_detection() {
        with_test_runtime_dir(|dir| {
            let cancel_file = dir.join("cancel");

            // File doesn't exist - should return false
            assert!(!cancel_file.exists());

            // Create the cancel file
            fs::write(&cancel_file, "").unwrap();
            assert!(cancel_file.exists());

            // After checking, file should be removed (simulating check_cancel_requested behavior)
            if cancel_file.exists() {
                let _ = fs::remove_file(&cancel_file);
            }
            assert!(!cancel_file.exists());
        });
    }

    #[test]
    fn test_cancel_file_cleanup() {
        with_test_runtime_dir(|dir| {
            let cancel_file = dir.join("cancel");

            // Create a stale cancel file
            fs::write(&cancel_file, "").unwrap();
            assert!(cancel_file.exists());

            // Cleanup should remove it (simulating cleanup_cancel_file behavior)
            if cancel_file.exists() {
                let _ = fs::remove_file(&cancel_file);
            }
            assert!(!cancel_file.exists());

            // Cleanup on non-existent file should not error
            if cancel_file.exists() {
                let _ = fs::remove_file(&cancel_file);
            }
            // Should not panic
        });
    }

    #[test]
    fn test_output_mode_override_type() {
        with_test_runtime_dir(|dir| {
            let override_file = dir.join("output_mode_override");

            fs::write(&override_file, "type").unwrap();
            let content = fs::read_to_string(&override_file).unwrap();
            assert_eq!(content.trim(), "type");
        });
    }

    #[test]
    fn test_output_mode_override_clipboard() {
        with_test_runtime_dir(|dir| {
            let override_file = dir.join("output_mode_override");

            fs::write(&override_file, "clipboard").unwrap();
            let content = fs::read_to_string(&override_file).unwrap();
            assert_eq!(content.trim(), "clipboard");
        });
    }

    #[test]
    fn test_output_mode_override_paste() {
        with_test_runtime_dir(|dir| {
            let override_file = dir.join("output_mode_override");

            fs::write(&override_file, "paste").unwrap();
            let content = fs::read_to_string(&override_file).unwrap();
            assert_eq!(content.trim(), "paste");
        });
    }

    #[test]
    fn test_output_mode_override_invalid_returns_none_equivalent() {
        with_test_runtime_dir(|dir| {
            let override_file = dir.join("output_mode_override");

            fs::write(&override_file, "invalid_mode").unwrap();
            let content = fs::read_to_string(&override_file).unwrap();

            // Simulating the match logic from read_output_mode_override
            let result = match content.trim() {
                "type" => Some(OutputMode::Type),
                "clipboard" => Some(OutputMode::Clipboard),
                "paste" => Some(OutputMode::Paste),
                _ => None,
            };
            assert!(result.is_none());
        });
    }

    #[test]
    fn test_output_mode_override_file_with_path() {
        with_test_runtime_dir(|dir| {
            let override_file = dir.join("output_mode_override");

            // Test "file:/path/to/file.txt" format
            fs::write(&override_file, "file:/tmp/output.txt").unwrap();
            let content = fs::read_to_string(&override_file).unwrap();
            let trimmed = content.trim();

            assert!(trimmed.starts_with("file:"));
            let path = trimmed.strip_prefix("file:").unwrap();
            assert_eq!(path, "/tmp/output.txt");
        });
    }

    #[test]
    fn test_output_mode_override_file_consumed_after_read() {
        with_test_runtime_dir(|dir| {
            let override_file = dir.join("output_mode_override");

            fs::write(&override_file, "type").unwrap();
            assert!(override_file.exists());

            // Read and consume (simulating read_output_mode_override behavior)
            let _ = fs::read_to_string(&override_file).unwrap();
            let _ = fs::remove_file(&override_file);

            assert!(!override_file.exists());
        });
    }

    #[test]
    fn test_output_mode_override_whitespace_trimmed() {
        with_test_runtime_dir(|dir| {
            let override_file = dir.join("output_mode_override");

            fs::write(&override_file, "  clipboard  \n").unwrap();
            let content = fs::read_to_string(&override_file).unwrap();

            let result = match content.trim() {
                "type" => Some(OutputMode::Type),
                "clipboard" => Some(OutputMode::Clipboard),
                "paste" => Some(OutputMode::Paste),
                "file" => Some(OutputMode::File),
                _ => None,
            };
            assert_eq!(result, Some(OutputMode::Clipboard));
        });
    }

    #[test]
    fn test_cleanup_output_mode_override() {
        with_test_runtime_dir(|dir| {
            let override_file = dir.join("output_mode_override");

            // Create the file
            fs::write(&override_file, "type").unwrap();
            assert!(override_file.exists());

            // Cleanup (simulating cleanup_output_mode_override behavior)
            let _ = fs::remove_file(&override_file);
            assert!(!override_file.exists());

            // Cleanup on non-existent file should not error
            let _ = fs::remove_file(&override_file);
            // Should not panic
        });
    }

    #[test]
    fn test_pidlock_acquisition_succeeds() {
        with_test_runtime_dir(|dir| {
            let lock_path = dir.join("voxtype.lock");
            let lock_path_str = lock_path.to_string_lossy().to_string();

            let mut pidlock = Pidlock::new(&lock_path_str);
            let result = pidlock.acquire();

            assert!(result.is_ok(), "Lock acquisition should succeed");
            assert!(lock_path.exists(), "Lock file should be created");
        });
    }

    #[test]
    fn test_pidlock_blocks_second_instance() {
        with_test_runtime_dir(|dir| {
            let lock_path = dir.join("voxtype.lock");
            let lock_path_str = lock_path.to_string_lossy().to_string();

            // First lock acquisition
            let mut pidlock1 = Pidlock::new(&lock_path_str);
            pidlock1.acquire().expect("First lock should succeed");

            // Second lock acquisition should fail
            let mut pidlock2 = Pidlock::new(&lock_path_str);
            let result = pidlock2.acquire();

            assert!(result.is_err(), "Second lock acquisition should fail");
        });
    }

    #[test]
    fn test_pidlock_released_on_drop() {
        with_test_runtime_dir(|dir| {
            let lock_path = dir.join("voxtype.lock");
            let lock_path_str = lock_path.to_string_lossy().to_string();

            // Acquire and explicitly release lock in inner scope
            {
                let mut pidlock = Pidlock::new(&lock_path_str);
                pidlock.acquire().expect("Lock should succeed");
                // Explicitly release before drop
                let _ = pidlock.release();
            }

            // New lock acquisition should succeed after previous lock was released
            let mut pidlock2 = Pidlock::new(&lock_path_str);
            let result = pidlock2.acquire();

            assert!(
                result.is_ok(),
                "Lock acquisition should succeed after previous lock released: {:?}",
                result.err()
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn test_stale_lockfile_cleanup() {
        with_test_runtime_dir(|dir| {
            let lock_path = dir.join("voxtype.lock");

            // Write a stale lockfile with a PID that doesn't exist
            // PID 99999999 is very unlikely to exist
            std::fs::write(&lock_path, "99999999").expect("Failed to write stale lockfile");
            assert!(lock_path.exists(), "Stale lockfile should exist");

            // cleanup_stale_lockfile should detect and remove it
            let cleaned = cleanup_stale_lockfile(&lock_path);
            assert!(cleaned, "Stale lockfile should be cleaned up");
            assert!(!lock_path.exists(), "Stale lockfile should be removed");
        });
    }

    #[cfg(unix)]
    #[test]
    fn test_stale_lockfile_not_cleaned_if_pid_running() {
        with_test_runtime_dir(|dir| {
            let lock_path = dir.join("voxtype.lock");

            // Write a lockfile with our own PID (which is running)
            let our_pid = std::process::id();
            std::fs::write(&lock_path, our_pid.to_string()).expect("Failed to write lockfile");

            // cleanup_stale_lockfile should NOT remove it (PID is running)
            let cleaned = cleanup_stale_lockfile(&lock_path);
            assert!(!cleaned, "Lockfile with running PID should not be cleaned");
            assert!(lock_path.exists(), "Lockfile should still exist");
        });
    }

    #[test]
    fn instance_lock_creates_a_missing_runtime_dir() {
        with_test_runtime_dir(|dir| {
            let runtime = dir.join("voxtype");
            assert!(acquire_instance_lock(&runtime).is_ok());
            assert!(runtime.join("voxtype.lock").exists());
        });
    }

    #[test]
    fn instance_lock_refuses_a_live_holder_and_leaves_its_lockfile() {
        with_test_runtime_dir(|dir| {
            let lock_path = dir.join("voxtype.lock");
            let live = std::process::id().to_string();
            std::fs::write(&lock_path, &live).unwrap();

            assert!(acquire_instance_lock(dir).is_err());
            assert_eq!(std::fs::read_to_string(&lock_path).unwrap(), live);
        });
    }

    #[test]
    fn instance_lock_recovers_a_stale_lockfile() {
        with_test_runtime_dir(|dir| {
            std::fs::write(dir.join("voxtype.lock"), "99999999").unwrap();
            assert!(acquire_instance_lock(dir).is_ok());
            let holder = std::fs::read_to_string(dir.join("voxtype.lock")).unwrap();
            assert_eq!(holder.trim(), std::process::id().to_string());
        });
    }

    struct MockAudioCapture {
        samples: Vec<f32>,
    }

    #[async_trait::async_trait]
    impl AudioCapture for MockAudioCapture {
        async fn start(
            &mut self,
        ) -> std::result::Result<tokio::sync::mpsc::Receiver<Vec<f32>>, crate::error::AudioError>
        {
            let (_tx, rx) = tokio::sync::mpsc::channel(1);
            Ok(rx)
        }

        async fn stop(&mut self) -> std::result::Result<Vec<f32>, crate::error::AudioError> {
            Ok(std::mem::take(&mut self.samples))
        }

        async fn get_samples(&mut self) -> Vec<f32> {
            Vec::new()
        }
    }

    struct CountingClickInvoker {
        capture_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl output::click::ClickInvoker for CountingClickInvoker {
        async fn left_click(
            &self,
            _driver_order: Option<&[crate::config::OutputDriver]>,
        ) -> std::result::Result<(), String> {
            Ok(())
        }

        async fn capture_and_activate_hovered(
            &self,
        ) -> std::result::Result<output::click::CaptureOutcome, String> {
            self.capture_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(output::click::CaptureOutcome::Captured(
                output::click::FocusTarget {
                    handle: output::click::WindowHandle::Kwin {
                        internal_id: "{test-window-58}".to_string(),
                    },
                    backend: "kwin",
                    pid: Some(1234),
                    resource_class: Some("kitty".to_string()),
                    title: Some("shell".to_string()),
                    rel_x: Some(0.5),
                    rel_y: Some(0.5),
                    already_active: true,
                    subtarget: None,
                },
            ))
        }
    }

    fn focus_test_daemon(
        eager: bool,
        hook_cmd: Option<String>,
    ) -> (Daemon, Arc<std::sync::atomic::AtomicUsize>) {
        let capture_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut daemon = parakeet_daemon(false);
        daemon.config.whisper.eager_processing = eager;
        daemon.config.output.mode = OutputMode::Paste;
        daemon.config.output.click_to_focus = true;
        daemon.config.output.click_to_focus_method = crate::config::FocusMethod::Activate;
        daemon.config.output.click_to_focus_delay_ms = 0;
        daemon.config.output.focus_capture_command = hook_cmd;
        daemon.config.output.notification.on_recording_stop = false;
        daemon.config.output.notification.on_transcription = false;
        daemon.transcriber_preloaded = Some(Arc::new(FixedTranscriber("hello")));
        daemon.click_invoker = Arc::new(CountingClickInvoker {
            capture_calls: Arc::clone(&capture_calls),
        });
        (daemon, capture_calls)
    }

    fn test_hook_cmd(marker: &std::path::Path, output: &str) -> String {
        #[cfg(windows)]
        {
            format!("echo {output}> \"{}\" && echo {output}", marker.display())
        }
        #[cfg(not(windows))]
        {
            format!("echo {output} > '{}' && echo {output}", marker.display())
        }
    }

    /// #58: short discarded presses (< 500 ms / < 8,000 samples) on the
    /// non-eager path must never call `capture_and_activate_hovered` or run
    /// `focus_capture_command`.
    #[tokio::test]
    async fn short_non_eager_press_skips_focus_capture_and_hook_issue_58() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("hook-ran");
        let hook_cmd = test_hook_cmd(&marker, "pane-1");
        let (mut daemon, capture_calls) = focus_test_daemon(false, Some(hook_cmd));

        let mut state = State::Recording {
            started_at: Instant::now() - Duration::from_millis(120),
            model_override: None,
        };
        let mut audio_capture: Option<Box<dyn AudioCapture>> = Some(Box::new(MockAudioCapture {
            samples: vec![0.1; 1_920],
        }));

        let started = daemon
            .start_transcription_task(&mut state, &mut audio_capture, None)
            .await;

        assert!(!started, "short press must be discarded");
        assert!(state.is_idle());
        assert_eq!(
            capture_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "short non-eager press must not invoke capture_and_activate_hovered"
        );
        assert!(
            !marker.exists(),
            "short non-eager press must not run focus_capture_command"
        );
    }

    /// #58: short discarded presses (< 500 ms / < 8,000 samples with 0 chunks)
    /// on the eager path must never call `capture_and_activate_hovered` or run
    /// `focus_capture_command`.
    #[tokio::test]
    async fn short_eager_press_skips_focus_capture_and_hook_issue_58() {
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("hook-ran-eager");
        let hook_cmd = test_hook_cmd(&marker, "pane-1");
        let (mut daemon, capture_calls) = focus_test_daemon(true, Some(hook_cmd));

        let mut state = State::EagerRecording {
            started_at: Instant::now() - Duration::from_millis(200),
            model_override: None,
            accumulated_audio: vec![0.1; 1_600],
            committed_samples: 0,
            chunks_sent: 0,
            chunk_results: Vec::new(),
            tasks_in_flight: 0,
        };
        let mut audio_capture: Option<Box<dyn AudioCapture>> = Some(Box::new(MockAudioCapture {
            samples: vec![0.1; 1_600],
        }));
        let mut eager_transcriber = daemon.transcriber_preloaded.clone();

        let started = daemon
            .start_eager_finalization_task(&mut state, &mut audio_capture, &mut eager_transcriber)
            .await;

        assert!(!started, "short eager press must be discarded");
        assert!(state.is_idle());
        assert!(daemon.pending_transcriptions.is_empty());
        assert_eq!(
            capture_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "short eager press must not invoke capture_and_activate_hovered"
        );
        assert!(
            !marker.exists(),
            "short eager press must not run focus_capture_command"
        );
    }

    /// #58: a borderline press (wall-clock slightly >= 500 ms) that actually
    /// captured < 8,000 samples due to audio startup lag must still skip focus
    /// activation and discard without stealing focus.
    #[tokio::test]
    async fn borderline_duration_press_with_short_samples_skips_focus_capture_issue_58() {
        // Non-eager borderline path
        let (mut daemon, capture_calls) = focus_test_daemon(false, None);
        let mut state = State::Recording {
            started_at: Instant::now() - Duration::from_millis(550),
            model_override: None,
        };
        let mut audio_capture: Option<Box<dyn AudioCapture>> = Some(Box::new(MockAudioCapture {
            samples: vec![0.1; 6_400],
        }));
        let started = daemon
            .start_transcription_task(&mut state, &mut audio_capture, None)
            .await;
        assert!(!started);
        assert_eq!(
            capture_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "borderline non-eager press with < 8000 samples must not capture focus"
        );

        // Eager borderline path
        let (mut daemon, capture_calls) = focus_test_daemon(true, None);
        let mut state = State::EagerRecording {
            started_at: Instant::now() - Duration::from_millis(550),
            model_override: None,
            accumulated_audio: vec![0.1; 4_000],
            committed_samples: 0,
            chunks_sent: 0,
            chunk_results: Vec::new(),
            tasks_in_flight: 0,
        };
        let mut audio_capture: Option<Box<dyn AudioCapture>> = Some(Box::new(MockAudioCapture {
            samples: vec![0.1; 2_400],
        }));
        let mut eager_transcriber = daemon.transcriber_preloaded.clone();
        let started = daemon
            .start_eager_finalization_task(&mut state, &mut audio_capture, &mut eager_transcriber)
            .await;
        assert!(!started);
        assert_eq!(
            capture_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "borderline eager press with < 8000 samples must not capture focus"
        );
    }

    /// #58: valid recordings (>= 8,000 samples) still capture focus and run
    /// `focus_capture_command` across both eager and non-eager paths (including
    /// borderline-duration recordings that do meet the sample threshold).
    #[tokio::test]
    async fn valid_press_captures_focus_and_runs_hook_issue_58() {
        // Non-eager long press (>= 750 ms overlap path)
        let dir = TempDir::new().unwrap();
        let marker = dir.path().join("hook-valid");
        let hook_cmd = test_hook_cmd(&marker, "pane-9");
        let (mut daemon, capture_calls) = focus_test_daemon(false, Some(hook_cmd));

        let mut state = State::Recording {
            started_at: Instant::now() - Duration::from_millis(900),
            model_override: None,
        };
        let mut audio_capture: Option<Box<dyn AudioCapture>> = Some(Box::new(MockAudioCapture {
            samples: speech_like(14_400),
        }));
        let started = daemon
            .start_transcription_task(&mut state, &mut audio_capture, None)
            .await;
        assert!(started);
        assert_eq!(capture_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(marker.exists());
        let pending = daemon.pending_transcriptions.pop_front().unwrap();
        assert!(matches!(
            pending.delivery.captured_focus,
            Some(output::click::CapturedFocus::Target(ref t)) if t.subtarget.as_deref() == Some("pane-9")
        ));
        pending.task.abort();

        // Non-eager borderline duration (550 ms) with >= 8,000 samples
        let (mut daemon, capture_calls) = focus_test_daemon(false, None);
        let mut state = State::Recording {
            started_at: Instant::now() - Duration::from_millis(550),
            model_override: None,
        };
        let mut audio_capture: Option<Box<dyn AudioCapture>> = Some(Box::new(MockAudioCapture {
            samples: speech_like(8_800),
        }));
        let started = daemon
            .start_transcription_task(&mut state, &mut audio_capture, None)
            .await;
        assert!(started);
        assert_eq!(capture_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let pending = daemon.pending_transcriptions.pop_front().unwrap();
        assert!(matches!(
            pending.delivery.captured_focus,
            Some(output::click::CapturedFocus::Target(_))
        ));
        pending.task.abort();

        // Eager borderline pre-stop (4,000) + final (5,000) = 9,000 samples
        let (mut daemon, capture_calls) = focus_test_daemon(true, None);
        let mut state = State::EagerRecording {
            started_at: Instant::now() - Duration::from_millis(550),
            model_override: None,
            accumulated_audio: speech_like(4_000),
            committed_samples: 0,
            chunks_sent: 0,
            chunk_results: Vec::new(),
            tasks_in_flight: 0,
        };
        let mut audio_capture: Option<Box<dyn AudioCapture>> = Some(Box::new(MockAudioCapture {
            samples: speech_like(5_000),
        }));
        let mut eager_transcriber = daemon.transcriber_preloaded.clone();
        let started = daemon
            .start_eager_finalization_task(&mut state, &mut audio_capture, &mut eager_transcriber)
            .await;
        assert!(started);
        assert_eq!(capture_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let pending = daemon.pending_transcriptions.pop_front().unwrap();
        assert!(matches!(
            pending.delivery.captured_focus,
            Some(output::click::CapturedFocus::Target(_))
        ));
        pending.task.abort();
    }
}
