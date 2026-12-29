use super::parse::parse_config_salvaging;
use super::{
    Config, LanguageConfig, OpenVinoConfig, OutputMode, SonioxConfig, TranscriptionEngine,
};
use crate::env::{env_flag, is_on_value, EnvKey};
use crate::error::VoxtypeError;
use std::path::{Path, PathBuf};

/// Top-level tables that voxtype only reads nested elsewhere, as
/// `(name, where it belongs)`. Serde ignores them silently, which is how a
/// `[post_process]` meant for `[output.post_process]` never ran.
fn misplaced_sections(contents: &str) -> Vec<(String, String)> {
    let Ok(table) = contents.parse::<toml::Table>() else {
        return Vec::new();
    };
    table
        .iter()
        .filter(|(_, value)| value.is_table())
        .filter_map(|(name, _)| {
            super::schema::misplaced_section_home(name).map(|home| (name.clone(), home))
        })
        .collect()
}

pub fn load_config(path: Option<&Path>) -> Result<Config, VoxtypeError> {
    // Start with defaults
    let mut config = Config::default();

    // Determine config file path. If --config wasn't passed, walk the
    // documented lookup chain: user config -> /etc/voxtype/config.toml.
    let config_path = match path {
        Some(p) => Some(PathBuf::from(p)),
        None => Config::resolve_existing_path(),
    };

    // Load from file if it exists. Layer the user's TOML over a default-rendered
    // Config so partial sections inherit defaults for fields the user didn't set.
    // Without this, a user config containing only `[hotkey]` or `[audio.feedback]`
    // would fail with "missing field 'audio'" / "missing field 'device'", because
    // serde's per-field defaults only fill in what the user omitted at the *field*
    // level, not what they omitted at a parent-section level (#421).
    if let Some(ref path) = config_path {
        if path.exists() {
            tracing::debug!("Loading config from {:?}", path);
            let contents = std::fs::read_to_string(path)
                .map_err(|e| VoxtypeError::Config(format!("Failed to read config: {}", e)))?;

            // Salvage per section rather than refusing to start: one bad
            // value used to cost the user every other setting they had
            // (#646). A TOML syntax error is still fatal, because there is
            // nothing to salvage from a file we cannot parse at all.
            let (parsed, rejected) = parse_config_salvaging(&contents)
                .map_err(|e| VoxtypeError::Config(format!("Invalid config: {}", e)))?;
            config = parsed;

            for key in &rejected {
                // Names only. These sections hold API keys for the remote and
                // Soniox backends, so the values must never reach the log.
                tracing::warn!(
                    "Config section '{}' could not be read and is using defaults. \
                     Check it against `voxtype config schema`.",
                    key
                );
            }
            if !rejected.is_empty() {
                tracing::warn!(
                    "{} config section(s) were skipped: {}",
                    rejected.len(),
                    rejected.join(", ")
                );
            }
            for (name, home) in misplaced_sections(&contents) {
                tracing::warn!(
                    "Config section [{}] is ignored at the top level. \
                     Voxtype reads it as {}; move it there.",
                    name,
                    home
                );
            }
        } else {
            tracing::debug!("Config file not found at {:?}, using defaults", path);
        }
    } else {
        tracing::debug!("No config file found at user or system path, using built-in defaults");
    }

    // Override from environment variables
    // Hotkey
    if let Some(key) = EnvKey::VoxtypeHotkey.get_string() {
        config.hotkey.key = key;
    }
    if let Some(val) = EnvKey::VoxtypeHotkeyEnabled.get_string() {
        config.hotkey.enabled = is_on_value(&val);
    }
    if let Some(key) = EnvKey::VoxtypeCancelKey.get_string() {
        config.hotkey.cancel_key = Some(key);
    }

    // Whisper / engine
    if let Some(model) = EnvKey::VoxtypeModel.get_string() {
        config.whisper.model = model;
    }
    if let Some(engine) = EnvKey::VoxtypeEngine.get_string() {
        match engine.parse::<TranscriptionEngine>() {
            Ok(e) => config.engine = e,
            Err(_) => tracing::warn!("Unknown VOXTYPE_ENGINE value: {}", engine),
        }
    }
    if let Some(lang) = EnvKey::VoxtypeLanguage.get_string() {
        config.whisper.language = LanguageConfig::from_comma_separated(&lang);
    }
    if let Some(val) = EnvKey::VoxtypeTranslate.get_string() {
        config.whisper.translate = is_on_value(&val);
    }
    if let Some(val) = EnvKey::VoxtypeThreads.get_string() {
        if let Ok(n) = val.parse::<usize>() {
            config.whisper.threads = Some(n);
        }
    }
    if let Some(val) = EnvKey::VoxtypeGpuIsolation.get_string() {
        config.whisper.gpu_isolation = is_on_value(&val);
    }
    if let Some(val) = EnvKey::VoxtypeGpuDevice.get_string() {
        if let Ok(n) = val.parse::<i32>() {
            config.whisper.gpu_device = Some(n);
        }
    }
    if let Some(val) = EnvKey::VoxtypeFlashAttention.get_string() {
        config.whisper.flash_attention = is_on_value(&val);
    }
    if let Some(val) = EnvKey::VoxtypeOnDemandLoading.get_string() {
        config.whisper.on_demand_loading = is_on_value(&val);
    }
    if let Some(dir) = EnvKey::VoxtypeOpenvinoDir.get_string() {
        config
            .openvino
            .get_or_insert_with(OpenVinoConfig::default)
            .openvino_dir = Some(dir);
    }

    // Audio
    if let Some(device) = EnvKey::VoxtypeAudioDevice.get_string() {
        config.audio.device = device;
    }
    if let Some(val) = EnvKey::VoxtypeMaxDurationSecs.get_string() {
        if let Ok(n) = val.parse::<u32>() {
            config.audio.max_duration_secs = n;
        }
    }
    if let Some(val) = EnvKey::VoxtypeAudioFeedback.get_string() {
        config.audio.feedback.enabled = is_on_value(&val);
    }
    if let Some(val) = EnvKey::VoxtypePauseMedia.get_string() {
        config.audio.pause_media = is_on_value(&val);
    }
    if let Some(val) = EnvKey::VoxtypeDuckMedia.get_string() {
        config.audio.duck_media = is_on_value(&val);
    }
    if let Some(val) = EnvKey::VoxtypeDuckMediaVolumePercent.get_string() {
        if let Ok(n) = val.parse::<u8>() {
            config.audio.duck_media_volume_percent = n.min(150);
        }
    }
    if let Some(val) = EnvKey::VoxtypeDuckMediaFadeMs.get_string() {
        if let Ok(n) = val.parse::<u32>() {
            config.audio.duck_media_fade_ms = n;
        }
    }

    // Output
    if let Some(mode) = EnvKey::VoxtypeOutputMode.get_string() {
        config.output.mode = match mode.to_lowercase().as_str() {
            "clipboard" => OutputMode::Clipboard,
            "paste" => OutputMode::Paste,
            "file" => OutputMode::File,
            _ => OutputMode::Type,
        };
    }
    if let Some(append_text) = EnvKey::VoxtypeAppendText.get_string() {
        config.output.append_text = Some(append_text);
    }
    if env_flag(EnvKey::VoxtypeWtypeShiftPrefix) {
        config.output.wtype_shift_prefix = true;
    }
    if let Some(val) = EnvKey::VoxtypeAutoSubmit.get_string() {
        config.output.auto_submit = is_on_value(&val);
    }
    if let Some(val) = EnvKey::VoxtypeShiftEnterNewlines.get_string() {
        config.output.shift_enter_newlines = is_on_value(&val);
    }
    if let Some(val) = EnvKey::VoxtypePreTypeDelay.get_string() {
        if let Ok(n) = val.parse::<u32>() {
            config.output.pre_type_delay_ms = n;
        }
    }
    if let Some(val) = EnvKey::VoxtypeTypeDelay.get_string() {
        if let Ok(n) = val.parse::<u32>() {
            config.output.type_delay_ms = n;
        }
    }
    if let Some(val) = EnvKey::VoxtypeFallbackToClipboard.get_string() {
        config.output.fallback_to_clipboard = is_on_value(&val);
    }
    if let Some(val) = EnvKey::VoxtypeSpokenPunctuation.get_string() {
        config.text.spoken_punctuation = is_on_value(&val);
    }
    if let Some(keys) = EnvKey::VoxtypePasteKeys.get_string() {
        config.output.paste_keys = Some(keys);
    }
    if let Some(layout) = EnvKey::VoxtypeDotoolXkbLayout.get_string() {
        config.output.dotool_xkb_layout = Some(layout);
    }
    if let Some(variant) = EnvKey::VoxtypeDotoolXkbVariant.get_string() {
        config.output.dotool_xkb_variant = Some(variant);
    }
    if let Some(layout) = EnvKey::VoxtypeEitypeXkbLayout.get_string() {
        config.output.eitype_xkb_layout = Some(layout);
    }
    if let Some(variant) = EnvKey::VoxtypeEitypeXkbVariant.get_string() {
        config.output.eitype_xkb_variant = Some(variant);
    }

    // Remote whisper
    if let Some(endpoint) = EnvKey::VoxtypeRemoteEndpoint.get_string() {
        config.whisper.remote_endpoint = Some(endpoint);
    }
    if let Some(key) = EnvKey::VoxtypeWhisperApiKey.get_string() {
        config.whisper.remote_api_key = Some(key);
    }

    // Soniox
    if let Some(key) = EnvKey::SonioxApiKey.get_string() {
        config
            .soniox
            .get_or_insert_with(SonioxConfig::default)
            .api_key = Some(key);
    }
    if let Some(val) = EnvKey::VoxtypeRestoreClipboard.get_string() {
        config.output.restore_clipboard = is_on_value(&val);
    }
    if let Some(val) = EnvKey::VoxtypeRestoreClipboardDelayMs.get_string() {
        if let Ok(ms) = val.parse::<u32>() {
            config.output.restore_clipboard_delay_ms = ms;
        }
    }
    if let Some(val) = EnvKey::VoxtypeClickToFocus.get_string() {
        config.output.click_to_focus = is_on_value(&val);
    }
    if let Some(val) = EnvKey::VoxtypeClickToFocusMethod.get_string() {
        match val.parse::<super::FocusMethod>() {
            Ok(m) => config.output.click_to_focus_method = m,
            Err(e) => tracing::warn!("Ignoring VOXTYPE_CLICK_TO_FOCUS_METHOD: {e}"),
        }
    }
    if let Some(val) = EnvKey::VoxtypeClickToFocusDelayMs.get_string() {
        if let Ok(ms) = val.parse::<u32>() {
            config.output.click_to_focus_delay_ms = ms;
        }
    }
    if let Some(val) = EnvKey::VoxtypeFocusCaptureCommand.get_string() {
        config.output.focus_capture_command = if val.is_empty() { None } else { Some(val) };
    }
    if let Some(val) = EnvKey::VoxtypeFocusRecallCommand.get_string() {
        config.output.focus_recall_command = if val.is_empty() { None } else { Some(val) };
    }
    if let Some(val) = EnvKey::VoxtypeSmartAutoSubmit.get_string() {
        config.text.smart_auto_submit = is_on_value(&val);
    }
    if let Some(val) = EnvKey::VoxtypeFilterFillers.get_string() {
        config.text.filter_filler_words = is_on_value(&val);
    }
    if let Some(val) = EnvKey::VoxtypeParakeetThreads.get_string() {
        if let Ok(threads) = val.parse::<usize>() {
            if threads > 0 {
                config.parakeet.get_or_insert_with(Default::default).threads = Some(threads);
            }
        }
    }

    Ok(config)
}

/// Save configuration to file
#[allow(dead_code)]
pub fn save_config(config: &Config, path: &Path) -> Result<(), VoxtypeError> {
    // Ensure parent directory exists
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| VoxtypeError::Config(format!("Failed to create config dir: {}", e)))?;
    }

    let contents = toml::to_string_pretty(config)
        .map_err(|e| VoxtypeError::Config(format!("Failed to serialize config: {}", e)))?;

    std::fs::write(path, contents)
        .map_err(|e| VoxtypeError::Config(format!("Failed to write config: {}", e)))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_level_post_process_is_flagged_with_its_real_home() {
        let config = "[output]\nmode = \"type\"\n\n[post_process]\ncommand = \"sed 's/uh, //g'\"\n";
        assert_eq!(
            misplaced_sections(config),
            vec![(
                "post_process".to_string(),
                "[output.post_process]".to_string()
            )]
        );
    }

    #[test]
    fn real_and_unknown_sections_are_not_flagged() {
        // [audio] is a real top-level section even though [meeting.audio]
        // also exists; an unknown section stays silently ignored as before.
        let config = "[audio]\ndevice = \"default\"\n\n[output.post_process]\ncommand = \"cat\"\n\n[meeting.audio]\nloopback_device = \"auto\"\n\n[some_removed_section]\nx = 1\n";
        assert!(misplaced_sections(config).is_empty());
    }

    #[test]
    fn misplaced_nested_sections_name_their_parent() {
        assert_eq!(
            super::super::schema::misplaced_section_home("notification").as_deref(),
            Some("[output.notification]")
        );
        assert_eq!(
            super::super::schema::misplaced_section_home("whisper"),
            None
        );
    }

    #[test]
    fn test_load_config_explicit_path() {
        // Explicit --config should always be used regardless of fallback.
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
                [hotkey]
                key = "F12"

                [audio]
                device = "default"
                sample_rate = 16000
                max_duration_secs = 30

                [whisper]
                model = "tiny.en"
                language = "en"

                [output]
                mode = "clipboard"
            "#,
        )
        .unwrap();

        let config = load_config(Some(&config_path)).unwrap();
        assert_eq!(config.hotkey.key, "F12");
        assert_eq!(config.whisper.model, "tiny.en");
        assert_eq!(config.output.mode, OutputMode::Clipboard);
    }

    /// #646's user-facing contract: a config file with one broken section
    /// still loads. Before the salvage path, `load_config` returned Err here
    /// and the daemon refused to start, costing the user every setting they
    /// had over one bad value.
    #[test]
    fn load_config_warns_but_succeeds_on_a_partially_bad_file() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            r#"
                [hotkey]
                key = "F13"

                [audio]
                max_duration_secs = "not a number"
            "#,
        )
        .unwrap();

        let config = load_config(Some(&config_path))
            .expect("a partially bad config must load, not refuse to start (#646)");
        assert_eq!(config.hotkey.key, "F13", "the good section must survive");
        assert_eq!(
            config.audio.max_duration_secs,
            Config::default().audio.max_duration_secs,
            "the bad section falls back to its default"
        );
    }
}
