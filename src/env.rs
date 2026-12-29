//! Typed environment variable access and canonical boolean env-flag parsing
//! (`ENV-01..06`, `talos-hq/clud#3613`).
//!
//! Every key declared here is registered in `docs/env.json`. Boolean switches
//! share one canonical parser ([`parse_flag_str`] / [`env_flag`] /
//! [`is_on_value`] / [`is_off_value`]) so every module agrees on truthy and
//! falsy spellings (`1`/`true`/`yes`/`on` vs `""`/`0`/`false`/`no`/`off`).

use std::ffi::{OsStr, OsString};
use std::process::Command;

/// Registered environment variables read or passed by `voxtype`.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum EnvKey {
    Appimage,
    CudaVisibleDevices,
    Display,
    DotoolPipe,
    DotoolXkbLayout,
    DotoolXkbVariant,
    GdkDisable,
    GdkWaylandDisable,
    Home,
    HyprlandInstanceSignature,
    Path,
    SonioxApiKey,
    VkLoaderDriversSelect,
    VoxtypeAppendText,
    VoxtypeAppId,
    VoxtypeAppTitle,
    VoxtypeAudioBridgeBinary,
    VoxtypeAudioDevice,
    VoxtypeAudioFeedback,
    VoxtypeAutoSubmit,
    VoxtypeCancelKey,
    VoxtypeClickToFocus,
    VoxtypeClickToFocusDelayMs,
    VoxtypeClickToFocusMethod,
    VoxtypeCohereModelDir,
    VoxtypeConfig,
    VoxtypeContext,
    VoxtypeDotoolXkbLayout,
    VoxtypeDotoolXkbVariant,
    VoxtypeDuckMedia,
    VoxtypeDuckMediaFadeMs,
    VoxtypeDuckMediaVolumePercent,
    VoxtypeEitypeXkbLayout,
    VoxtypeEitypeXkbVariant,
    VoxtypeEngine,
    VoxtypeFallbackToClipboard,
    VoxtypeFilterFillers,
    VoxtypeFlashAttention,
    VoxtypeFocusCaptureCommand,
    VoxtypeFocusRecallCommand,
    VoxtypeGpuDevice,
    VoxtypeGpuIsolation,
    VoxtypeHotkey,
    VoxtypeHotkeyEnabled,
    VoxtypeLanguage,
    VoxtypeMaxDurationSecs,
    VoxtypeModel,
    VoxtypeOnDemandLoading,
    VoxtypeOpenvinoDevice,
    VoxtypeOpenvinoDir,
    VoxtypeOpenvinoModel,
    VoxtypeOsdFrontend,
    VoxtypeOsdQmlPath,
    VoxtypeOsdStyle,
    VoxtypeOsdStyleFile,
    VoxtypeOsdSupervised,
    VoxtypeOutputMode,
    VoxtypeParakeetThreads,
    VoxtypePasteKeys,
    VoxtypePauseMedia,
    VoxtypePreTypeDelay,
    VoxtypeProgressFormat,
    VoxtypeQuickshellSourceDir,
    VoxtypeRemoteEndpoint,
    VoxtypeRestoreClipboard,
    VoxtypeRestoreClipboardDelayMs,
    VoxtypeShiftEnterNewlines,
    VoxtypeSmartAutoSubmit,
    VoxtypeSpokenPunctuation,
    VoxtypeSubtarget,
    VoxtypeTargetClass,
    VoxtypeTargetId,
    VoxtypeTargetPid,
    VoxtypeTargetRelX,
    VoxtypeTargetRelY,
    VoxtypeTargetTitle,
    VoxtypeThreads,
    VoxtypeToastBody,
    VoxtypeToastTitle,
    VoxtypeTranslate,
    VoxtypeTypeDelay,
    VoxtypeVulkanDevice,
    VoxtypeWhisperApiKey,
    VoxtypeWtypeShiftPrefix,
    WaylandDisplay,
    XdgBinHome,
    XdgConfigHome,
    XdgCurrentDesktop,
    XdgDataHome,
    XdgRuntimeDir,
    XdgSessionType,
    XkbDefaultLayout,
    XkbDefaultVariant,
    YdotoolSocket,
}

impl EnvKey {
    /// Every registered Rust `EnvKey` variant, verified against `docs/env.json`.
    pub const ALL: &'static [Self] = &[
        Self::Appimage,
        Self::CudaVisibleDevices,
        Self::Display,
        Self::DotoolPipe,
        Self::DotoolXkbLayout,
        Self::DotoolXkbVariant,
        Self::GdkDisable,
        Self::GdkWaylandDisable,
        Self::Home,
        Self::HyprlandInstanceSignature,
        Self::Path,
        Self::SonioxApiKey,
        Self::VkLoaderDriversSelect,
        Self::VoxtypeAppendText,
        Self::VoxtypeAppId,
        Self::VoxtypeAppTitle,
        Self::VoxtypeAudioBridgeBinary,
        Self::VoxtypeAudioDevice,
        Self::VoxtypeAudioFeedback,
        Self::VoxtypeAutoSubmit,
        Self::VoxtypeCancelKey,
        Self::VoxtypeClickToFocus,
        Self::VoxtypeClickToFocusDelayMs,
        Self::VoxtypeClickToFocusMethod,
        Self::VoxtypeCohereModelDir,
        Self::VoxtypeConfig,
        Self::VoxtypeContext,
        Self::VoxtypeDotoolXkbLayout,
        Self::VoxtypeDotoolXkbVariant,
        Self::VoxtypeDuckMedia,
        Self::VoxtypeDuckMediaFadeMs,
        Self::VoxtypeDuckMediaVolumePercent,
        Self::VoxtypeEitypeXkbLayout,
        Self::VoxtypeEitypeXkbVariant,
        Self::VoxtypeEngine,
        Self::VoxtypeFallbackToClipboard,
        Self::VoxtypeFilterFillers,
        Self::VoxtypeFlashAttention,
        Self::VoxtypeFocusCaptureCommand,
        Self::VoxtypeFocusRecallCommand,
        Self::VoxtypeGpuDevice,
        Self::VoxtypeGpuIsolation,
        Self::VoxtypeHotkey,
        Self::VoxtypeHotkeyEnabled,
        Self::VoxtypeLanguage,
        Self::VoxtypeMaxDurationSecs,
        Self::VoxtypeModel,
        Self::VoxtypeOnDemandLoading,
        Self::VoxtypeOpenvinoDevice,
        Self::VoxtypeOpenvinoDir,
        Self::VoxtypeOpenvinoModel,
        Self::VoxtypeOsdFrontend,
        Self::VoxtypeOsdQmlPath,
        Self::VoxtypeOsdStyle,
        Self::VoxtypeOsdStyleFile,
        Self::VoxtypeOsdSupervised,
        Self::VoxtypeOutputMode,
        Self::VoxtypeParakeetThreads,
        Self::VoxtypePasteKeys,
        Self::VoxtypePauseMedia,
        Self::VoxtypePreTypeDelay,
        Self::VoxtypeProgressFormat,
        Self::VoxtypeQuickshellSourceDir,
        Self::VoxtypeRemoteEndpoint,
        Self::VoxtypeRestoreClipboard,
        Self::VoxtypeRestoreClipboardDelayMs,
        Self::VoxtypeShiftEnterNewlines,
        Self::VoxtypeSmartAutoSubmit,
        Self::VoxtypeSpokenPunctuation,
        Self::VoxtypeSubtarget,
        Self::VoxtypeTargetClass,
        Self::VoxtypeTargetId,
        Self::VoxtypeTargetPid,
        Self::VoxtypeTargetRelX,
        Self::VoxtypeTargetRelY,
        Self::VoxtypeTargetTitle,
        Self::VoxtypeThreads,
        Self::VoxtypeToastBody,
        Self::VoxtypeToastTitle,
        Self::VoxtypeTranslate,
        Self::VoxtypeTypeDelay,
        Self::VoxtypeVulkanDevice,
        Self::VoxtypeWhisperApiKey,
        Self::VoxtypeWtypeShiftPrefix,
        Self::WaylandDisplay,
        Self::XdgBinHome,
        Self::XdgConfigHome,
        Self::XdgCurrentDesktop,
        Self::XdgDataHome,
        Self::XdgRuntimeDir,
        Self::XdgSessionType,
        Self::XkbDefaultLayout,
        Self::XkbDefaultVariant,
        Self::YdotoolSocket,
    ];

    /// Wire name of the environment variable as registered in `docs/env.json`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Appimage => "APPIMAGE",
            Self::CudaVisibleDevices => "CUDA_VISIBLE_DEVICES",
            Self::Display => "DISPLAY",
            Self::DotoolPipe => "DOTOOL_PIPE",
            Self::DotoolXkbLayout => "DOTOOL_XKB_LAYOUT",
            Self::DotoolXkbVariant => "DOTOOL_XKB_VARIANT",
            Self::GdkDisable => "GDK_DISABLE",
            Self::GdkWaylandDisable => "GDK_WAYLAND_DISABLE",
            Self::Home => "HOME",
            Self::HyprlandInstanceSignature => "HYPRLAND_INSTANCE_SIGNATURE",
            Self::Path => "PATH",
            Self::SonioxApiKey => "SONIOX_API_KEY",
            Self::VkLoaderDriversSelect => "VK_LOADER_DRIVERS_SELECT",
            Self::VoxtypeAppendText => "VOXTYPE_APPEND_TEXT",
            Self::VoxtypeAppId => "VOXTYPE_APP_ID",
            Self::VoxtypeAppTitle => "VOXTYPE_APP_TITLE",
            Self::VoxtypeAudioBridgeBinary => "VOXTYPE_AUDIO_BRIDGE_BINARY",
            Self::VoxtypeAudioDevice => "VOXTYPE_AUDIO_DEVICE",
            Self::VoxtypeAudioFeedback => "VOXTYPE_AUDIO_FEEDBACK",
            Self::VoxtypeAutoSubmit => "VOXTYPE_AUTO_SUBMIT",
            Self::VoxtypeCancelKey => "VOXTYPE_CANCEL_KEY",
            Self::VoxtypeClickToFocus => "VOXTYPE_CLICK_TO_FOCUS",
            Self::VoxtypeClickToFocusDelayMs => "VOXTYPE_CLICK_TO_FOCUS_DELAY_MS",
            Self::VoxtypeClickToFocusMethod => "VOXTYPE_CLICK_TO_FOCUS_METHOD",
            Self::VoxtypeCohereModelDir => "VOXTYPE_COHERE_MODEL_DIR",
            Self::VoxtypeConfig => "VOXTYPE_CONFIG",
            Self::VoxtypeContext => "VOXTYPE_CONTEXT",
            Self::VoxtypeDotoolXkbLayout => "VOXTYPE_DOTOOL_XKB_LAYOUT",
            Self::VoxtypeDotoolXkbVariant => "VOXTYPE_DOTOOL_XKB_VARIANT",
            Self::VoxtypeDuckMedia => "VOXTYPE_DUCK_MEDIA",
            Self::VoxtypeDuckMediaFadeMs => "VOXTYPE_DUCK_MEDIA_FADE_MS",
            Self::VoxtypeDuckMediaVolumePercent => "VOXTYPE_DUCK_MEDIA_VOLUME_PERCENT",
            Self::VoxtypeEitypeXkbLayout => "VOXTYPE_EITYPE_XKB_LAYOUT",
            Self::VoxtypeEitypeXkbVariant => "VOXTYPE_EITYPE_XKB_VARIANT",
            Self::VoxtypeEngine => "VOXTYPE_ENGINE",
            Self::VoxtypeFallbackToClipboard => "VOXTYPE_FALLBACK_TO_CLIPBOARD",
            Self::VoxtypeFilterFillers => "VOXTYPE_FILTER_FILLERS",
            Self::VoxtypeFlashAttention => "VOXTYPE_FLASH_ATTENTION",
            Self::VoxtypeFocusCaptureCommand => "VOXTYPE_FOCUS_CAPTURE_COMMAND",
            Self::VoxtypeFocusRecallCommand => "VOXTYPE_FOCUS_RECALL_COMMAND",
            Self::VoxtypeGpuDevice => "VOXTYPE_GPU_DEVICE",
            Self::VoxtypeGpuIsolation => "VOXTYPE_GPU_ISOLATION",
            Self::VoxtypeHotkey => "VOXTYPE_HOTKEY",
            Self::VoxtypeHotkeyEnabled => "VOXTYPE_HOTKEY_ENABLED",
            Self::VoxtypeLanguage => "VOXTYPE_LANGUAGE",
            Self::VoxtypeMaxDurationSecs => "VOXTYPE_MAX_DURATION_SECS",
            Self::VoxtypeModel => "VOXTYPE_MODEL",
            Self::VoxtypeOnDemandLoading => "VOXTYPE_ON_DEMAND_LOADING",
            Self::VoxtypeOpenvinoDevice => "VOXTYPE_OPENVINO_DEVICE",
            Self::VoxtypeOpenvinoDir => "VOXTYPE_OPENVINO_DIR",
            Self::VoxtypeOpenvinoModel => "VOXTYPE_OPENVINO_MODEL",
            Self::VoxtypeOsdFrontend => "VOXTYPE_OSD_FRONTEND",
            Self::VoxtypeOsdQmlPath => "VOXTYPE_OSD_QML_PATH",
            Self::VoxtypeOsdStyle => "VOXTYPE_OSD_STYLE",
            Self::VoxtypeOsdStyleFile => "VOXTYPE_OSD_STYLE_FILE",
            Self::VoxtypeOsdSupervised => "VOXTYPE_OSD_SUPERVISED",
            Self::VoxtypeOutputMode => "VOXTYPE_OUTPUT_MODE",
            Self::VoxtypeParakeetThreads => "VOXTYPE_PARAKEET_THREADS",
            Self::VoxtypePasteKeys => "VOXTYPE_PASTE_KEYS",
            Self::VoxtypePauseMedia => "VOXTYPE_PAUSE_MEDIA",
            Self::VoxtypePreTypeDelay => "VOXTYPE_PRE_TYPE_DELAY",
            Self::VoxtypeProgressFormat => "VOXTYPE_PROGRESS_FORMAT",
            Self::VoxtypeQuickshellSourceDir => "VOXTYPE_QUICKSHELL_SOURCE_DIR",
            Self::VoxtypeRemoteEndpoint => "VOXTYPE_REMOTE_ENDPOINT",
            Self::VoxtypeRestoreClipboard => "VOXTYPE_RESTORE_CLIPBOARD",
            Self::VoxtypeRestoreClipboardDelayMs => "VOXTYPE_RESTORE_CLIPBOARD_DELAY_MS",
            Self::VoxtypeShiftEnterNewlines => "VOXTYPE_SHIFT_ENTER_NEWLINES",
            Self::VoxtypeSmartAutoSubmit => "VOXTYPE_SMART_AUTO_SUBMIT",
            Self::VoxtypeSpokenPunctuation => "VOXTYPE_SPOKEN_PUNCTUATION",
            Self::VoxtypeSubtarget => "VOXTYPE_SUBTARGET",
            Self::VoxtypeTargetClass => "VOXTYPE_TARGET_CLASS",
            Self::VoxtypeTargetId => "VOXTYPE_TARGET_ID",
            Self::VoxtypeTargetPid => "VOXTYPE_TARGET_PID",
            Self::VoxtypeTargetRelX => "VOXTYPE_TARGET_REL_X",
            Self::VoxtypeTargetRelY => "VOXTYPE_TARGET_REL_Y",
            Self::VoxtypeTargetTitle => "VOXTYPE_TARGET_TITLE",
            Self::VoxtypeThreads => "VOXTYPE_THREADS",
            Self::VoxtypeToastBody => "VOXTYPE_TOAST_BODY",
            Self::VoxtypeToastTitle => "VOXTYPE_TOAST_TITLE",
            Self::VoxtypeTranslate => "VOXTYPE_TRANSLATE",
            Self::VoxtypeTypeDelay => "VOXTYPE_TYPE_DELAY",
            Self::VoxtypeVulkanDevice => "VOXTYPE_VULKAN_DEVICE",
            Self::VoxtypeWhisperApiKey => "VOXTYPE_WHISPER_API_KEY",
            Self::VoxtypeWtypeShiftPrefix => "VOXTYPE_WTYPE_SHIFT_PREFIX",
            Self::WaylandDisplay => "WAYLAND_DISPLAY",
            Self::XdgBinHome => "XDG_BIN_HOME",
            Self::XdgConfigHome => "XDG_CONFIG_HOME",
            Self::XdgCurrentDesktop => "XDG_CURRENT_DESKTOP",
            Self::XdgDataHome => "XDG_DATA_HOME",
            Self::XdgRuntimeDir => "XDG_RUNTIME_DIR",
            Self::XdgSessionType => "XDG_SESSION_TYPE",
            Self::XkbDefaultLayout => "XKB_DEFAULT_LAYOUT",
            Self::XkbDefaultVariant => "XKB_DEFAULT_VARIANT",
            Self::YdotoolSocket => "YDOTOOL_SOCKET",
        }
    }

    /// Read this variable as an `OsString` if set.
    pub fn get_os(self) -> Option<OsString> {
        std::env::var_os(self.as_str())
    }

    /// Read this variable as UTF-8 if set and valid Unicode.
    pub fn get_string(self) -> Option<String> {
        std::env::var(self.as_str()).ok()
    }

    /// Return `true` when this boolean switch is explicitly enabled (`1`,
    /// `true`, `yes`, `on`, case-insensitive, trimmed).
    pub fn flag(self) -> bool {
        env_flag(self)
    }

    /// Return `true` when this variable is present in the environment.
    pub fn is_set(self) -> bool {
        self.get_os().is_some()
    }

    /// Set this variable in the current process environment.
    pub fn set_var<V: AsRef<OsStr>>(self, value: V) {
        std::env::set_var(self.as_str(), value);
    }

    /// Remove this variable from the current process environment.
    pub fn remove_var(self) {
        std::env::remove_var(self.as_str());
    }
}

/// Read an arbitrary caller-supplied environment variable name as UTF-8.
pub fn get_named_string(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Read an arbitrary caller-supplied environment variable name as `OsString`.
pub fn get_named_os(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// Canonical boolean env-flag parser.
///
/// - `"1" | "true" | "yes" | "on"` (trimmed, ASCII case-insensitive) => `Some(true)`
/// - `"" | "0" | "false" | "no" | "off"` (trimmed, ASCII case-insensitive) => `Some(false)`
/// - anything else => `None`
pub fn parse_flag_str(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "" | "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Whether `value` spells a canonical truthy flag.
pub fn is_on_value(value: &str) -> bool {
    parse_flag_str(value) == Some(true)
}

/// Whether `value` spells a canonical falsy flag.
pub fn is_off_value(value: &str) -> bool {
    parse_flag_str(value) == Some(false)
}

/// Evaluate an optional `OsStr` environment value as a default-off boolean flag.
pub fn flag_from_os(value: Option<&OsStr>) -> bool {
    value.and_then(OsStr::to_str).is_some_and(is_on_value)
}

/// Evaluate a registered [`EnvKey`] as a default-off boolean flag.
pub fn env_flag(key: EnvKey) -> bool {
    flag_from_os(key.get_os().as_deref())
}

/// Typed child-process environment builder helpers for [`std::process::Command`]
/// and [`tokio::process::Command`].
pub trait CommandEnvExt {
    fn env_key<V: AsRef<OsStr>>(&mut self, key: EnvKey, value: V) -> &mut Self;
    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self;
}

impl CommandEnvExt for Command {
    fn env_key<V: AsRef<OsStr>>(&mut self, key: EnvKey, value: V) -> &mut Self {
        self.env(key.as_str(), value)
    }

    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self {
        self.env_remove(key.as_str())
    }
}

impl CommandEnvExt for tokio::process::Command {
    fn env_key<V: AsRef<OsStr>>(&mut self, key: EnvKey, value: V) -> &mut Self {
        self.env(key.as_str(), value)
    }

    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self {
        self.env_remove(key.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::Path;

    #[derive(serde::Deserialize)]
    struct EnvRegistry {
        keys: Vec<EnvRegistryEntry>,
    }

    #[derive(serde::Deserialize)]
    struct EnvRegistryEntry {
        name: String,
    }

    #[test]
    fn canonical_on_and_off_spellings_agree() {
        for on in ["1", "true", "TRUE", "yes", "Yes", "on", " ON ", "\t1\n"] {
            assert_eq!(parse_flag_str(on), Some(true), "expected on for {on:?}");
            assert!(is_on_value(on));
            assert!(!is_off_value(on));
            assert!(flag_from_os(Some(OsStr::new(on))));
        }
        for off in ["", "   ", "0", "false", "FALSE", "no", "No", "off", " OFF "] {
            assert_eq!(parse_flag_str(off), Some(false), "expected off for {off:?}");
            assert!(!is_on_value(off));
            assert!(is_off_value(off));
            assert!(!flag_from_os(Some(OsStr::new(off))));
        }
        for other in ["2", "512", "auto", "always", "maybe"] {
            assert_eq!(parse_flag_str(other), None, "expected None for {other:?}");
            assert!(!is_on_value(other));
            assert!(!is_off_value(other));
            assert!(!flag_from_os(Some(OsStr::new(other))));
        }
        assert!(!flag_from_os(None));
    }

    #[test]
    fn every_env_key_is_registered_in_docs_env_json() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/env.json");
        let raw = std::fs::read_to_string(&path).expect("docs/env.json must exist");
        let registry: EnvRegistry =
            serde_json::from_str(&raw).expect("docs/env.json must be valid JSON");
        let registered: HashSet<&str> = registry.keys.iter().map(|k| k.name.as_str()).collect();

        let mut seen = HashSet::new();
        for &key in EnvKey::ALL {
            let name = key.as_str();
            assert!(seen.insert(name), "duplicate EnvKey wire name: {name}");
            assert!(
                registered.contains(name),
                "EnvKey::{key:?} ({name}) is missing from docs/env.json"
            );
        }
    }
}
