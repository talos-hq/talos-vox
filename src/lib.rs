//! Voxtype: Push-to-talk voice-to-text for Linux
//!
//! This library provides the core functionality for:
//! - Detecting hotkey presses via evdev (kernel-level, works on all compositors)
//! - Capturing audio via cpal (supports PipeWire, PulseAudio, ALSA)
//! - Transcribing speech using whisper.cpp (fast, local, offline)
//! - Processing text (punctuation, replacements, optional LLM post-processing)
//! - Outputting text via wtype/dotool/ydotool/clipboard fallback chain
//!
//! # Architecture
//!
//! ```text
//!                            ┌─────────────────────────────────────┐
//!                            │              Daemon                 │
//!                            └─────────────────────────────────────┘
//!                                            │
//!                   ┌────────────────────────┼────────────────────────┐
//!                   │                        │                        │
//!                   ▼                        ▼                        ▼
//!          ┌──────────────┐         ┌──────────────┐         ┌──────────────┐
//!          │    Hotkey    │         │    Audio     │         │    State     │
//!          │   (evdev)    │         │    (cpal)    │         │   Manager    │
//!          └──────────────┘         └──────────────┘         └──────────────┘
//!                   │                        │
//!                   │  key press             │ audio samples
//!                   │  key release           │
//!                   ▼                        ▼
//!          ┌─────────────────────────────────────────────────────────────────┐
//!          │                        Recording Flow                           │
//!          │  [Press] ──▶ Start Recording ──▶ [Release] ──▶ Stop & Process   │
//!          └─────────────────────────────────────────────────────────────────┘
//!                                            │
//!                                            ▼
//!                                   ┌──────────────┐
//!                                   │   Whisper    │
//!                                   │ (whisper-rs) │
//!                                   └──────────────┘
//!                                            │
//!                                            ▼ raw text
//!                                   ┌──────────────┐
//!                                   │     Text     │
//!                                   │  Processing  │
//!                                   └──────────────┘
//!                                            │
//!                                            ▼ processed text
//!                                   ┌──────────────┐
//!                                   │ Post-Process │ (optional: LLM cleanup)
//!                                   │   Command    │
//!                                   └──────────────┘
//!                                            │
//!                                            ▼ final text
//!                                   ┌──────────────┐
//!                                   │  Pre-Output  │ (optional: compositor hook)
//!                                   │    Hook      │
//!                                   └──────────────┘
//!                                            │
//!                                            ▼
//!                                   ┌──────────────┐
//!                                   │    Output    │
//!                                   │wtype/dotool/ │
//!                                   │ydotool/clip  │
//!                                   └──────────────┘
//!                                            │
//!                                            ▼
//!                                   ┌──────────────┐
//!                                   │ Post-Output  │ (optional: compositor hook)
//!                                   │    Hook      │
//!                                   └──────────────┘
//! ```

pub mod audio;
pub mod cli;
pub mod config;
pub mod config_set;
pub mod context;
pub mod control;
pub mod cpu;
pub mod daemon;
pub mod daemon_status;
pub mod eager;
pub mod env;
pub mod error;
pub mod history;
#[cfg(target_os = "linux")]
pub mod hotkey;
#[cfg(target_os = "macos")]
pub mod hotkey_macos;
#[cfg(any(windows, test))]
pub mod hotkey_windows;
pub mod local_ipc;

/// Bound the Tokio runtime worker pool so high-core workstations (e.g. 64–128
/// hardware threads) do not spawn dozens of idle runtime workers for an
/// event-driven dictation daemon.
pub fn daemon_worker_threads(available: usize) -> usize {
    available.clamp(2, 8)
}
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod meeting;
#[cfg(target_os = "macos")]
pub mod menubar;
pub mod model_catalog;
pub mod model_manager;
pub mod modes;
pub mod notification;
pub mod osd;
pub mod output;
pub mod setup;
pub mod state;
pub mod status_json;
pub mod text;
pub mod transcribe;
pub mod tui;
pub mod vad;

pub use cli::{
    Cli, Commands, CompositorType, ConfigAction, FileModeArg, FocusMethodArg, HistoryAction,
    InfoAction, MeetingAction, OutputModeOverride, ProgressFormatArg, RecordAction, SetupAction,
    VadBackendArg, WhisperModeArg,
};
pub use config::Config;
pub use daemon::Daemon;
pub use error::{Result, VoxtypeError};
