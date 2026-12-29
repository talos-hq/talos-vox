//! Consolidated integration test binary for `voxtype` (RUST-037).
//!
//! Consolidating 14 standalone `tests/*.rs` targets into one binary eliminates
//! redundant relinking of `voxtype` + `whisper-rs` + `rusqlite` on every edit
//! while preserving every test case (`mcp_stdio` remains a separate
//! feature-gated binary requiring `--features mcp`).

mod chunked_eager_and_paste;
mod click_to_focus;
mod control_channel;
#[cfg(unix)]
mod daemon_single_instance;
#[cfg(feature = "parakeet")]
mod eager_accuracy;
mod focus_activate;
mod focus_recall;
mod history_cli;
#[cfg(target_os = "linux")]
mod kwin_script_id_reuse;
mod low_latency;
mod quickshell_module_manifest;
mod setup_config_override;
mod transcribe_cli;
mod vad_integration;
