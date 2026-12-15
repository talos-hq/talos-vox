//! Integration tests for click-to-focus (talos-hq/talos-vox#45).

use clap::Parser;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use voxtype::config::{Config, FocusMethod, OutputConfig, OutputDriver, OutputMode};
use voxtype::error::OutputError;
use voxtype::output::click::{resolve_linux_click_order, ClickBackend, ClickInvoker};
use voxtype::output::session::DisplaySession;
use voxtype::output::{
    output_with_fallback_with_clicker, OutputOptions, StreamingSession, TextOutput,
};
use voxtype::Cli;

struct RecordingOutput {
    name: &'static str,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl TextOutput for RecordingOutput {
    async fn output(&self, text: &str) -> Result<(), OutputError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("output:{}:{text}", self.name));
        Ok(())
    }

    async fn is_available(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        self.name
    }
}

struct MockClicker {
    log: Arc<Mutex<Vec<String>>>,
    result: Result<(), String>,
}

#[async_trait::async_trait]
impl ClickInvoker for MockClicker {
    async fn left_click(&self, _driver_order: Option<&[OutputDriver]>) -> Result<(), String> {
        self.log.lock().unwrap().push("click".to_string());
        self.result.clone()
    }
}

#[test]
fn config_defaults_and_toml_deserialization() {
    let default_cfg = OutputConfig::default();
    assert!(!default_cfg.click_to_focus);
    assert_eq!(default_cfg.click_to_focus_delay_ms, 50);

    let parsed: Config = toml::from_str(
        r#"
        [output]
        mode = "paste"
        click_to_focus = true
        click_to_focus_delay_ms = 75
        "#,
    )
    .expect("valid toml");
    assert!(parsed.output.click_to_focus);
    assert_eq!(parsed.output.click_to_focus_delay_ms, 75);
}

#[test]
fn linux_click_order_honors_driver_order_and_gates_xdotool_to_x11() {
    assert_eq!(
        resolve_linux_click_order(None, DisplaySession::Wayland),
        vec![ClickBackend::Ydotool, ClickBackend::Dotool]
    );
    assert_eq!(
        resolve_linux_click_order(None, DisplaySession::X11),
        vec![
            ClickBackend::Ydotool,
            ClickBackend::Dotool,
            ClickBackend::Xdotool
        ]
    );
    assert_eq!(
        resolve_linux_click_order(
            Some(&[OutputDriver::Dotool, OutputDriver::Ydotool]),
            DisplaySession::Wayland
        ),
        vec![ClickBackend::Dotool, ClickBackend::Ydotool]
    );
    assert_eq!(
        resolve_linux_click_order(
            Some(&[OutputDriver::Ydotool, OutputDriver::Clipboard]),
            DisplaySession::Wayland
        ),
        vec![ClickBackend::Ydotool, ClickBackend::Dotool]
    );
}

#[tokio::test]
async fn clicks_before_keystroke_output_when_enabled() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        name: "paste (clipboard + keystroke)",
        log: Arc::clone(&log),
    })];
    let clicker = MockClicker {
        log: Arc::clone(&log),
        result: Ok(()),
    };
    let opts = OutputOptions {
        pre_output_command: None,
        post_output_command: None,
        wait_for_modifier_release: false,
        modifier_release_timeout: Duration::ZERO,
        click_to_focus: true,
        click_to_focus_delay: Duration::ZERO,
        focus_method: FocusMethod::Click,
        fallback_to_clipboard: true,
        driver_order: None,
        captured_focus: None,
        focus_recall_command: None,
    };

    output_with_fallback_with_clicker(&chain, "hello world", opts, &clicker, None, false)
        .await
        .expect("should succeed");

    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "click".to_string(),
            "output:paste (clipboard + keystroke):hello world".to_string()
        ]
    );
}

#[tokio::test]
async fn skips_click_for_clipboard_only_chain_and_empty_text() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let clicker = MockClicker {
        log: Arc::clone(&log),
        result: Ok(()),
    };

    // Clipboard-only chain should not click.
    let clipboard_chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        name: "clipboard (wl-copy)",
        log: Arc::clone(&log),
    })];
    let opts = OutputOptions {
        pre_output_command: None,
        post_output_command: None,
        wait_for_modifier_release: false,
        modifier_release_timeout: Duration::ZERO,
        click_to_focus: true,
        click_to_focus_delay: Duration::ZERO,
        focus_method: FocusMethod::Click,
        fallback_to_clipboard: true,
        driver_order: None,
        captured_focus: None,
        focus_recall_command: None,
    };
    output_with_fallback_with_clicker(&clipboard_chain, "hello", opts, &clicker, None, false)
        .await
        .expect("clipboard output should succeed");
    assert_eq!(
        *log.lock().unwrap(),
        vec!["output:clipboard (wl-copy):hello".to_string()]
    );

    // Empty text on a keystroke chain should not click either.
    log.lock().unwrap().clear();
    let paste_chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        name: "paste (clipboard + keystroke)",
        log: Arc::clone(&log),
    })];
    let opts2 = OutputOptions {
        pre_output_command: None,
        post_output_command: None,
        wait_for_modifier_release: false,
        modifier_release_timeout: Duration::ZERO,
        click_to_focus: true,
        click_to_focus_delay: Duration::ZERO,
        focus_method: FocusMethod::Click,
        fallback_to_clipboard: true,
        driver_order: None,
        captured_focus: None,
        focus_recall_command: None,
    };
    output_with_fallback_with_clicker(&paste_chain, "", opts2, &clicker, None, false)
        .await
        .expect("empty text is a no-op");
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn click_failure_aborts_keystrokes_and_rescues_to_clipboard() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let paste_chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        name: "paste (clipboard + keystroke)",
        log: Arc::clone(&log),
    })];
    let rescue = RecordingOutput {
        name: "clipboard (wl-copy)",
        log: Arc::clone(&log),
    };
    let clicker = MockClicker {
        log: Arc::clone(&log),
        result: Err("ydotoold not running".to_string()),
    };
    let opts = OutputOptions {
        pre_output_command: None,
        post_output_command: None,
        wait_for_modifier_release: false,
        modifier_release_timeout: Duration::ZERO,
        click_to_focus: true,
        click_to_focus_delay: Duration::ZERO,
        focus_method: FocusMethod::Click,
        fallback_to_clipboard: true,
        driver_order: None,
        captured_focus: None,
        focus_recall_command: None,
    };

    let err = output_with_fallback_with_clicker(
        &paste_chain,
        "important message",
        opts,
        &clicker,
        Some(&rescue),
        false,
    )
    .await
    .expect_err("click failure must return Err");

    assert!(
        matches!(err, OutputError::ClickToFocusFailed(ref msg) if msg.contains("ydotoold not running")),
        "unexpected error: {err:?}"
    );
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "click".to_string(),
            "output:clipboard (wl-copy):important message".to_string()
        ]
    );
}

#[tokio::test]
async fn streaming_session_clicks_only_once_across_multiple_chunks() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        name: "ydotool",
        log: Arc::clone(&log),
    })];
    let clicker = MockClicker {
        log: Arc::clone(&log),
        result: Ok(()),
    };
    let mut cfg = OutputConfig {
        mode: OutputMode::Type,
        click_to_focus: true,
        click_to_focus_delay_ms: 0,
        click_to_focus_method: FocusMethod::Click,
        ..Default::default()
    };
    cfg.fallback_to_clipboard = true;

    let mut session = StreamingSession::with_output_config(&cfg);
    session
        .type_partial_delta_with_clicker(&chain, "hello ".to_string(), None, None, &clicker)
        .await
        .unwrap();
    session
        .commit_segment_with_clicker(&chain, "world", None, None, None, &clicker)
        .await
        .unwrap();

    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "click".to_string(),
            "output:ydotool:hello ".to_string(),
            "output:ydotool:world".to_string(),
        ]
    );
}

#[tokio::test]
async fn disabled_click_to_focus_does_not_click() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        name: "paste (clipboard + keystroke)",
        log: Arc::clone(&log),
    })];
    let clicker = MockClicker {
        log: Arc::clone(&log),
        result: Ok(()),
    };
    let opts = OutputOptions {
        pre_output_command: None,
        post_output_command: None,
        wait_for_modifier_release: false,
        modifier_release_timeout: Duration::ZERO,
        click_to_focus: false,
        click_to_focus_delay: Duration::ZERO,
        focus_method: FocusMethod::Click,
        fallback_to_clipboard: true,
        driver_order: None,
        captured_focus: None,
        focus_recall_command: None,
    };

    output_with_fallback_with_clicker(&chain, "plain text", opts, &clicker, None, false)
        .await
        .expect("should succeed");

    assert_eq!(
        *log.lock().unwrap(),
        vec!["output:paste (clipboard + keystroke):plain text".to_string()]
    );
}

#[tokio::test]
async fn click_failure_without_clipboard_fallback_skips_rescue_and_hooks() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("hook_ran");
    let hook_cmd = format!("touch {}", marker.display());

    let log = Arc::new(Mutex::new(Vec::new()));
    let paste_chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        name: "paste (clipboard + keystroke)",
        log: Arc::clone(&log),
    })];
    let rescue = RecordingOutput {
        name: "clipboard (wl-copy)",
        log: Arc::clone(&log),
    };
    let clicker = MockClicker {
        log: Arc::clone(&log),
        result: Err("no click backend".to_string()),
    };
    let opts = OutputOptions {
        pre_output_command: Some(&hook_cmd),
        post_output_command: Some(&hook_cmd),
        wait_for_modifier_release: false,
        modifier_release_timeout: Duration::ZERO,
        click_to_focus: true,
        click_to_focus_delay: Duration::ZERO,
        focus_method: FocusMethod::Click,
        fallback_to_clipboard: false,
        driver_order: None,
        captured_focus: None,
        focus_recall_command: None,
    };

    let err = output_with_fallback_with_clicker(
        &paste_chain,
        "secret",
        opts,
        &clicker,
        Some(&rescue),
        false,
    )
    .await
    .expect_err("click failure must return Err");

    assert!(matches!(err, OutputError::ClickToFocusFailed(_)));
    assert_eq!(*log.lock().unwrap(), vec!["click".to_string()]);
    assert!(
        !marker.exists(),
        "pre/post output hooks must not run on click failure"
    );
}

#[test]
fn cli_flags_parse_click_to_focus_options() {
    let enabled = Cli::try_parse_from([
        "voxtype",
        "--click-to-focus",
        "--click-to-focus-delay-ms",
        "80",
    ])
    .expect("valid flags");
    assert!(enabled.click_to_focus);
    assert!(!enabled.no_click_to_focus);
    assert_eq!(enabled.click_to_focus_delay_ms, Some(80));

    let disabled = Cli::try_parse_from(["voxtype", "--no-click-to-focus"]).expect("valid flag");
    assert!(!disabled.click_to_focus);
    assert!(disabled.no_click_to_focus);

    assert!(
        Cli::try_parse_from(["voxtype", "--click-to-focus", "--no-click-to-focus"]).is_err(),
        "conflicting flags must be rejected"
    );
}
