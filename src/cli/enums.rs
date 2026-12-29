//! Typed `clap::ValueEnum` definitions for closed-set CLI arguments (`STR-01`).
//!
//! These live inside `src/cli/` rather than importing `crate::config` or
//! `crate::setup` because `build.rs` includes `src/cli/mod.rs` standalone via
//! `#[path]` for man-page generation.

use clap::ValueEnum;

/// CLI value for `--whisper-mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum WhisperModeArg {
    Local,
    Remote,
    Cli,
}

/// CLI value for `--file-mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum FileModeArg {
    Overwrite,
    Append,
}

/// CLI value for `--vad-backend`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum VadBackendArg {
    Auto,
    Energy,
    Whisper,
}

/// CLI value for `--click-to-focus-method`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum FocusMethodArg {
    Activate,
    Click,
}

/// CLI value for `voxtype setup --progress-format`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, ValueEnum)]
pub enum ProgressFormatArg {
    #[default]
    Human,
    Json,
}

impl ProgressFormatArg {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Json => "json",
        }
    }
}
