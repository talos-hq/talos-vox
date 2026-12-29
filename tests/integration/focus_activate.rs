//! Click-to-focus `activate` method (#47): focus the hovered window without a
//! pointer click, so the target app keeps its own text cursor.

use std::sync::{Arc, Mutex};
use std::time::Duration;
use voxtype::config::{Config, FocusMethod, OutputConfig, OutputDriver};
use voxtype::error::OutputError;
use voxtype::output::click::{
    hyprland_window_at, parse_xdotool_window, ActivateOutcome, ClickInvoker, HyprClient,
    KWIN_ACTIVATE_SCRIPT,
};
use voxtype::output::{output_with_fallback_with_clicker, OutputOptions, TextOutput};

struct RecordingOutput {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl TextOutput for RecordingOutput {
    async fn output(&self, text: &str) -> Result<(), OutputError> {
        self.log.lock().unwrap().push(format!("output:{text}"));
        Ok(())
    }
    async fn is_available(&self) -> bool {
        true
    }
    fn name(&self) -> &'static str {
        "paste (clipboard + keystroke)"
    }
}

struct MockFocus {
    log: Arc<Mutex<Vec<String>>>,
    activate: Result<ActivateOutcome, String>,
}

#[async_trait::async_trait]
impl ClickInvoker for MockFocus {
    async fn left_click(&self, _: Option<&[OutputDriver]>) -> Result<(), String> {
        self.log.lock().unwrap().push("click".to_string());
        Ok(())
    }
    async fn activate_hovered(&self) -> Result<ActivateOutcome, String> {
        self.log.lock().unwrap().push("activate".to_string());
        self.activate.clone()
    }
}

fn opts(method: FocusMethod) -> OutputOptions<'static> {
    OutputOptions {
        pre_output_command: None,
        post_output_command: None,
        wait_for_modifier_release: false,
        modifier_release_timeout: Duration::ZERO,
        click_to_focus: true,
        click_to_focus_delay: Duration::ZERO,
        focus_method: method,
        fallback_to_clipboard: false,
        driver_order: None,
        captured_focus: None,
        focus_recall_command: None,
    }
}

async fn run(
    method: FocusMethod,
    activate: Result<ActivateOutcome, String>,
) -> (Result<(), OutputError>, Vec<String>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        log: Arc::clone(&log),
    })];
    let focus = MockFocus {
        log: Arc::clone(&log),
        activate,
    };
    let res =
        output_with_fallback_with_clicker(&chain, "hi", opts(method), &focus, None, false).await;
    let got = log.lock().unwrap().clone();
    (res, got)
}

#[test]
fn default_method_is_activate_and_parses_from_toml() {
    assert_eq!(
        OutputConfig::default().click_to_focus_method,
        FocusMethod::Activate
    );
    let cfg: Config = toml::from_str("[output]\nclick_to_focus_method = \"click\"\n").unwrap();
    assert_eq!(cfg.output.click_to_focus_method, FocusMethod::Click);
    assert_eq!("ACTIVATE".parse::<FocusMethod>(), Ok(FocusMethod::Activate));
    assert!("tap".parse::<FocusMethod>().is_err());
}

#[tokio::test]
async fn activate_never_clicks() {
    let (res, log) = run(
        FocusMethod::Activate,
        Ok(ActivateOutcome::Activated("mock")),
    )
    .await;
    res.unwrap();
    assert_eq!(log, vec!["activate", "output:hi"]);
}

#[tokio::test]
async fn click_method_still_clicks() {
    let (res, log) = run(FocusMethod::Click, Ok(ActivateOutcome::Activated("mock"))).await;
    res.unwrap();
    assert_eq!(log, vec!["click", "output:hi"]);
}

#[tokio::test]
async fn unsupported_desktop_types_without_clicking() {
    let (res, log) = run(
        FocusMethod::Activate,
        Ok(ActivateOutcome::Unsupported("sway".into())),
    )
    .await;
    res.unwrap();
    assert_eq!(log, vec!["activate", "output:hi"]);
}

#[tokio::test]
async fn activation_failure_aborts_output() {
    let (res, log) = run(FocusMethod::Activate, Err("kwin: boom".into())).await;
    assert!(matches!(res, Err(OutputError::ClickToFocusFailed(_))));
    assert_eq!(log, vec!["activate"]);
}

fn client(
    addr: &str,
    at: [i64; 2],
    size: [i64; 2],
    ws: i64,
    floating: bool,
    hist: i64,
) -> HyprClient {
    serde_json::from_value(serde_json::json!({
        "address": addr, "at": at, "size": size, "workspace": {"id": ws},
        "mapped": true, "hidden": false, "floating": floating, "focusHistoryID": hist
    }))
    .unwrap()
}

#[test]
fn hyprland_hit_test_prefers_floating_then_recent_on_visible_workspaces() {
    let clients = vec![
        client("0xa", [0, 0], [1000, 1000], 1, false, 2),
        client("0xb", [100, 100], [200, 200], 1, true, 5),
        client("0xc", [0, 0], [1000, 1000], 2, false, 0),
    ];
    assert_eq!(
        hyprland_window_at(&clients, &[1], 150, 150).as_deref(),
        Some("0xb")
    );
    assert_eq!(
        hyprland_window_at(&clients, &[1], 50, 50).as_deref(),
        Some("0xa")
    );
    assert_eq!(
        hyprland_window_at(&clients, &[2], 50, 50).as_deref(),
        Some("0xc")
    );
    assert_eq!(hyprland_window_at(&clients, &[1], 5000, 5000), None);
}

#[test]
fn xdotool_window_parse() {
    let shell = "X=10\nY=20\nSCREEN=0\nWINDOW=41943047\n";
    assert_eq!(parse_xdotool_window(shell), Some(41943047));
    assert_eq!(parse_xdotool_window("X=1\nWINDOW=0\n"), None);
}

#[test]
fn kwin_script_activates_without_pointer_events() {
    assert!(KWIN_ACTIVATE_SCRIPT.contains("workspace.windowAt(workspace.cursorPos"));
    assert!(KWIN_ACTIVATE_SCRIPT.contains("workspace.activeWindow = w"));
}
