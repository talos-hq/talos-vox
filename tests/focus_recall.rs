//! Immediate target selection at selector finish + window recall before late insert.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use voxtype::config::{Config, FocusMethod, OutputConfig, OutputDriver};
use voxtype::error::OutputError;
use voxtype::output::click::{
    capture_focus_for_output, parse_kwin_capture_payload, parse_kwin_confirm_payload,
    parse_kwin_recall_payload, ActivateOutcome, ActivationConfirmOutcome, CaptureOutcome,
    CapturedFocus, ClickInvoker, FocusTarget, RecallOutcome, WindowHandle,
    KWIN_CAPTURE_AND_ACTIVATE_SCRIPT, KWIN_CONFIRM_ACTIVATION_SCRIPT, KWIN_RECALL_SCRIPT,
};
use voxtype::output::{
    output_with_fallback_with_clicker, OutputOptions, StreamingSession, TextOutput,
};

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
            .push(format!("{}:{text}", self.name));
        Ok(())
    }
    async fn is_available(&self) -> bool {
        true
    }
    fn name(&self) -> &'static str {
        self.name
    }
}

struct MockFocusRecall {
    log: Arc<Mutex<Vec<String>>>,
    capture_result: Result<CaptureOutcome, String>,
    recall_results: Mutex<Vec<Result<RecallOutcome, String>>>,
}

impl MockFocusRecall {
    fn new(
        log: Arc<Mutex<Vec<String>>>,
        capture_result: Result<CaptureOutcome, String>,
        recall_results: Vec<Result<RecallOutcome, String>>,
    ) -> Self {
        Self {
            log,
            capture_result,
            recall_results: Mutex::new(recall_results),
        }
    }
}

#[async_trait::async_trait]
impl ClickInvoker for MockFocusRecall {
    async fn left_click(&self, _: Option<&[OutputDriver]>) -> Result<(), String> {
        self.log.lock().unwrap().push("left_click".to_string());
        Ok(())
    }

    async fn activate_hovered(&self) -> Result<ActivateOutcome, String> {
        self.log
            .lock()
            .unwrap()
            .push("activate_hovered".to_string());
        Ok(ActivateOutcome::Activated("mock"))
    }

    async fn capture_and_activate_hovered(&self) -> Result<CaptureOutcome, String> {
        self.log.lock().unwrap().push("capture".to_string());
        self.capture_result.clone()
    }

    async fn recall_target(&self, target: &FocusTarget) -> Result<RecallOutcome, String> {
        let id = target.id_string();
        self.log.lock().unwrap().push(format!("recall:{id}"));
        let mut queue = self.recall_results.lock().unwrap();
        if queue.len() > 1 {
            queue.remove(0)
        } else {
            queue
                .first()
                .cloned()
                .unwrap_or(Ok(RecallOutcome::Activated("mock")))
        }
    }

    async fn confirm_target_active(
        &self,
        target: &FocusTarget,
        _timeout: Duration,
    ) -> Result<ActivationConfirmOutcome, String> {
        let id = target.id_string();
        self.log.lock().unwrap().push(format!("confirm:{id}"));
        Ok(ActivationConfirmOutcome::Confirmed {
            backend: "mock",
            active_id: id,
        })
    }
}

fn sample_target(already_active: bool) -> FocusTarget {
    FocusTarget {
        handle: WindowHandle::Kwin {
            internal_id: "{11111111-2222-3333-4444-555555555555}".to_string(),
        },
        backend: "kwin",
        pid: Some(4242),
        resource_class: Some("kitty".to_string()),
        title: Some("dev: nixos".to_string()),
        rel_x: Some(0.25),
        rel_y: Some(0.75),
        already_active,
        subtarget: None,
    }
}

fn recall_opts<'a>(
    captured_focus: Option<&'a CapturedFocus>,
    focus_recall_command: Option<&'a str>,
    delay: Duration,
    fallback_to_clipboard: bool,
) -> OutputOptions<'a> {
    OutputOptions {
        pre_output_command: None,
        post_output_command: None,
        wait_for_modifier_release: false,
        modifier_release_timeout: Duration::ZERO,
        click_to_focus: true,
        click_to_focus_delay: delay,
        focus_method: FocusMethod::Activate,
        fallback_to_clipboard,
        driver_order: None,
        captured_focus,
        focus_recall_command,
    }
}

#[test]
fn focus_hook_config_parses_from_toml_and_defaults_none() {
    let default_cfg = OutputConfig::default();
    assert_eq!(default_cfg.focus_capture_command, None);
    assert_eq!(default_cfg.focus_recall_command, None);

    let cfg: Config = toml::from_str(
        r#"
[output]
focus_capture_command = "/bin/echo 99"
focus_recall_command = "/bin/true"
"#,
    )
    .unwrap();
    assert_eq!(
        cfg.output.focus_capture_command.as_deref(),
        Some("/bin/echo 99")
    );
    assert_eq!(
        cfg.output.focus_recall_command.as_deref(),
        Some("/bin/true")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn capture_activates_immediately_and_records_subtarget_from_hook() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mock = MockFocusRecall::new(
        Arc::clone(&log),
        Ok(CaptureOutcome::Captured(sample_target(true))),
        vec![],
    );

    let capture_cmd = "printf '%s|%s|%s|%s' \"$VOXTYPE_TARGET_CLASS\" \"$VOXTYPE_TARGET_PID\" \"$VOXTYPE_TARGET_REL_X\" \"$VOXTYPE_TARGET_TITLE\"";
    let start = Instant::now();
    let captured = capture_focus_for_output(
        &mock,
        FocusMethod::Activate,
        Duration::from_millis(250),
        Some(capture_cmd),
    )
    .await;

    // already_active=true skips both confirm_target_active and the 250ms settle delay.
    assert!(
        start.elapsed() < Duration::from_millis(200),
        "already_active should skip settle delay, took {:?}",
        start.elapsed()
    );
    assert_eq!(*log.lock().unwrap(), vec!["capture"]);

    let Some(CapturedFocus::Target(target)) = captured else {
        panic!("expected CapturedFocus::Target, got {captured:?}");
    };
    assert_eq!(
        target.subtarget.as_deref(),
        Some("kitty|4242|0.25|dev: nixos")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn late_transcript_recalls_captured_window_and_subtarget_without_requerying_cursor() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut target = sample_target(false);
    target.subtarget = Some("77".to_string());
    let captured = CapturedFocus::Target(target);

    let mock = MockFocusRecall::new(
        Arc::clone(&log),
        Ok(CaptureOutcome::Unsupported("unused".into())),
        vec![Ok(RecallOutcome::Activated("kwin"))],
    );
    let chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        name: "paste (clipboard + keystroke)",
        log: Arc::clone(&log),
    })];

    let tmp = tempfile::NamedTempFile::new().unwrap();
    let recall_cmd = format!(
        "printf '%s:%s:%s' \"$VOXTYPE_TARGET_CLASS\" \"$VOXTYPE_TARGET_PID\" \"$VOXTYPE_SUBTARGET\" > '{}'",
        tmp.path().display()
    );

    let res = output_with_fallback_with_clicker(
        &chain,
        "late transcript",
        recall_opts(Some(&captured), Some(&recall_cmd), Duration::ZERO, true),
        &mock,
        None,
        false,
    )
    .await;
    res.unwrap();

    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "recall:{11111111-2222-3333-4444-555555555555}",
            "paste (clipboard + keystroke):late transcript",
        ]
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path()).unwrap(),
        "kitty:4242:77"
    );
}

#[tokio::test]
async fn recall_already_active_skips_settle_delay() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let captured = CapturedFocus::Target(sample_target(true));
    let mock = MockFocusRecall::new(
        Arc::clone(&log),
        Ok(CaptureOutcome::Unsupported("unused".into())),
        vec![Ok(RecallOutcome::AlreadyActive("kwin"))],
    );
    let chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        name: "paste (clipboard + keystroke)",
        log: Arc::clone(&log),
    })];

    let start = Instant::now();
    output_with_fallback_with_clicker(
        &chain,
        "fast",
        recall_opts(Some(&captured), None, Duration::from_millis(250), false),
        &mock,
        None,
        false,
    )
    .await
    .unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(150),
        "AlreadyActive recall should not sleep 250ms, took {:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn target_gone_aborts_keystrokes_and_rescues_to_clipboard() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let captured = CapturedFocus::Target(sample_target(false));
    let mock = MockFocusRecall::new(
        Arc::clone(&log),
        Ok(CaptureOutcome::Unsupported("unused".into())),
        vec![Ok(RecallOutcome::TargetGone("window closed".into()))],
    );
    let chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        name: "paste (clipboard + keystroke)",
        log: Arc::clone(&log),
    })];
    let rescue = RecordingOutput {
        name: "clipboard",
        log: Arc::clone(&log),
    };

    let res = output_with_fallback_with_clicker(
        &chain,
        "do not leak",
        recall_opts(Some(&captured), None, Duration::ZERO, true),
        &mock,
        Some(&rescue),
        false,
    )
    .await;

    assert!(matches!(res, Err(OutputError::ClickToFocusFailed(_))));
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "recall:{11111111-2222-3333-4444-555555555555}",
            "clipboard:do not leak",
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn missing_subtarget_aborts_keystrokes_and_rescues_to_clipboard() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut target = sample_target(false);
    target.subtarget = Some("999".to_string());
    let captured = CapturedFocus::Target(target);

    let mock = MockFocusRecall::new(
        Arc::clone(&log),
        Ok(CaptureOutcome::Unsupported("unused".into())),
        vec![Ok(RecallOutcome::Activated("kwin"))],
    );
    let chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        name: "paste (clipboard + keystroke)",
        log: Arc::clone(&log),
    })];
    let rescue = RecordingOutput {
        name: "clipboard",
        log: Arc::clone(&log),
    };

    let res = output_with_fallback_with_clicker(
        &chain,
        "closed pane",
        recall_opts(Some(&captured), Some("exit 1"), Duration::ZERO, true),
        &mock,
        Some(&rescue),
        false,
    )
    .await;

    assert!(matches!(res, Err(OutputError::ClickToFocusFailed(_))));
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "recall:{11111111-2222-3333-4444-555555555555}",
            "clipboard:closed pane",
        ]
    );
}

#[tokio::test]
async fn streaming_session_recalls_captured_target_on_every_late_chunk() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let captured = CapturedFocus::Target(sample_target(false));
    let mock = MockFocusRecall::new(
        Arc::clone(&log),
        Ok(CaptureOutcome::Unsupported("unused".into())),
        vec![
            Ok(RecallOutcome::AlreadyActive("kwin")),
            Ok(RecallOutcome::Activated("kwin")),
        ],
    );
    let chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        name: "ydotool",
        log: Arc::clone(&log),
    })];

    let cfg = OutputConfig {
        click_to_focus: true,
        click_to_focus_delay_ms: 0,
        click_to_focus_method: FocusMethod::Activate,
        ..Default::default()
    };
    let mut session = StreamingSession::with_output_config(&cfg);
    session.set_captured_focus(Some(captured));

    session
        .type_partial_delta_with_clicker(&chain, "hello ".into(), None, None, &mock)
        .await
        .unwrap();
    session
        .commit_segment_with_clicker(&chain, "world", None, None, None, &mock)
        .await
        .unwrap();

    assert_eq!(
        *log.lock().unwrap(),
        vec![
            "recall:{11111111-2222-3333-4444-555555555555}",
            "ydotool:hello ",
            "recall:{11111111-2222-3333-4444-555555555555}",
            "ydotool:world",
        ]
    );
}

#[tokio::test]
async fn capture_failure_recorded_and_rescues_when_late_transcript_arrives() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mock = MockFocusRecall::new(
        Arc::clone(&log),
        Err("kwin: scripting offline".into()),
        vec![],
    );
    let captured =
        capture_focus_for_output(&mock, FocusMethod::Activate, Duration::ZERO, None).await;
    assert!(matches!(captured, Some(CapturedFocus::Failed(_))));

    let chain: Vec<Box<dyn TextOutput>> = vec![Box::new(RecordingOutput {
        name: "paste (clipboard + keystroke)",
        log: Arc::clone(&log),
    })];
    let rescue = RecordingOutput {
        name: "clipboard",
        log: Arc::clone(&log),
    };
    let res = output_with_fallback_with_clicker(
        &chain,
        "rescued text",
        recall_opts(captured.as_ref(), None, Duration::ZERO, true),
        &mock,
        Some(&rescue),
        false,
    )
    .await;
    assert!(matches!(res, Err(OutputError::ClickToFocusFailed(_))));
    assert_eq!(
        *log.lock().unwrap(),
        vec!["capture", "clipboard:rescued text"]
    );
}

#[test]
fn kwin_capture_and_recall_scripts_and_parsers() {
    assert!(KWIN_CAPTURE_AND_ACTIVATE_SCRIPT.contains("workspace.cursorPos"));
    assert!(KWIN_CAPTURE_AND_ACTIVATE_SCRIPT.contains("workspace.windowAt(pos, 1)"));
    assert!(KWIN_CAPTURE_AND_ACTIVATE_SCRIPT.contains("internalId"));
    assert!(KWIN_CAPTURE_AND_ACTIVATE_SCRIPT.contains("clientGeometry"));
    assert!(KWIN_RECALL_SCRIPT.contains("workspace.windowList()"));
    assert!(KWIN_RECALL_SCRIPT.contains("internalId"));

    let ok = parse_kwin_capture_payload(
        r#"{"status":"ok","id":"{abc}","pid":5173,"cls":"kitty","title":"shell","rel_x":0.4,"rel_y":0.6,"already_active":false}"#,
    )
    .unwrap();
    match ok {
        CaptureOutcome::Captured(t) => {
            assert_eq!(
                t.handle,
                WindowHandle::Kwin {
                    internal_id: "{abc}".into()
                }
            );
            assert_eq!(t.pid, Some(5173));
            assert_eq!(t.resource_class.as_deref(), Some("kitty"));
            assert_eq!(t.title.as_deref(), Some("shell"));
            assert_eq!(t.rel_x, Some(0.4));
            assert_eq!(t.rel_y, Some(0.6));
            assert!(!t.already_active);
        }
        other => panic!("unexpected capture outcome: {other:?}"),
    }

    assert_eq!(
        parse_kwin_capture_payload(r#"{"status":"none"}"#).unwrap(),
        CaptureOutcome::NoWindow("kwin")
    );
    assert_eq!(
        parse_kwin_recall_payload(r#"{"status":"already_active"}"#).unwrap(),
        RecallOutcome::AlreadyActive("kwin")
    );
    assert_eq!(
        parse_kwin_recall_payload(r#"{"status":"activated"}"#).unwrap(),
        RecallOutcome::Activated("kwin")
    );
    assert!(matches!(
        parse_kwin_recall_payload(r#"{"status":"gone"}"#).unwrap(),
        RecallOutcome::TargetGone(_)
    ));

    assert!(KWIN_CAPTURE_AND_ACTIVATE_SCRIPT.contains("catch (e)"));
    assert!(KWIN_RECALL_SCRIPT.contains("catch (e)"));
    let cap_err = parse_kwin_capture_payload(r#"{"status":"error","error":"boom"}"#).unwrap_err();
    assert!(cap_err.contains("boom"), "unexpected error: {cap_err}");
    let rec_err = parse_kwin_recall_payload(r#"{"status":"error","error":"oops"}"#).unwrap_err();
    assert!(rec_err.contains("oops"), "unexpected error: {rec_err}");
}

struct ConfirmingMockClicker {
    target: FocusTarget,
    confirm_delay: Duration,
    confirm_marker: Option<std::path::PathBuf>,
    confirm_result: Result<ActivationConfirmOutcome, String>,
}

#[async_trait::async_trait]
impl ClickInvoker for ConfirmingMockClicker {
    async fn left_click(&self, _: Option<&[OutputDriver]>) -> Result<(), String> {
        Ok(())
    }

    async fn capture_and_activate_hovered(&self) -> Result<CaptureOutcome, String> {
        Ok(CaptureOutcome::Captured(self.target.clone()))
    }

    async fn confirm_target_active(
        &self,
        _target: &FocusTarget,
        _timeout: Duration,
    ) -> Result<ActivationConfirmOutcome, String> {
        if !self.confirm_delay.is_zero() {
            tokio::time::sleep(self.confirm_delay).await;
        }
        if let Some(ref path) = self.confirm_marker {
            let _ = std::fs::write(path, "confirmed");
        }
        self.confirm_result.clone()
    }
}

/// #58: when KWin activation lags beyond `settle_delay`, `capture_focus_for_output`
/// must wait (bounded) for confirmation matching `target.id_string()` before
/// running `focus_capture_command`.
#[cfg(unix)]
#[tokio::test]
async fn capture_waits_for_lagging_kwin_activation_before_running_focus_capture_hook_issue_58() {
    let dir = tempfile::tempdir().unwrap();
    let confirm_marker = dir.path().join("kwin-confirmed");
    let target = sample_target(false);
    let mock = ConfirmingMockClicker {
        confirm_result: Ok(ActivationConfirmOutcome::Confirmed {
            backend: "kwin",
            active_id: target.id_string(),
        }),
        target,
        // Lag longer than the 20 ms settle_delay to simulate KWin under load.
        confirm_delay: Duration::from_millis(70),
        confirm_marker: Some(confirm_marker.clone()),
    };

    let hook_cmd = format!(
        "if [ -f '{}' ]; then printf 'pane-42'; else printf 'STALE'; fi",
        confirm_marker.display()
    );
    let captured = capture_focus_for_output(
        &mock,
        FocusMethod::Activate,
        Duration::from_millis(20),
        Some(&hook_cmd),
    )
    .await;

    let Some(CapturedFocus::Target(captured_target)) = captured else {
        panic!("expected CapturedFocus::Target, got {captured:?}");
    };
    assert_eq!(
        captured_target.subtarget.as_deref(),
        Some("pane-42"),
        "focus_capture_command must run only after KWin activation is confirmed"
    );
}

/// #58: if KWin reports a different active window than `target.id_string()`,
/// `capture_focus_for_output` must skip `focus_capture_command` and leave
/// `target.subtarget = None`.
#[cfg(unix)]
#[tokio::test]
async fn capture_skips_focus_capture_hook_when_kwin_reports_different_active_window_issue_58() {
    let dir = tempfile::tempdir().unwrap();
    let hook_marker = dir.path().join("hook-ran");
    let mock = ConfirmingMockClicker {
        target: sample_target(false),
        confirm_delay: Duration::ZERO,
        confirm_marker: None,
        confirm_result: Ok(ActivationConfirmOutcome::Confirmed {
            backend: "kwin",
            active_id: "{99999999-aaaa-bbbb-cccc-dddddddddddd}".to_string(),
        }),
    };

    let hook_cmd = format!(
        "echo ran > '{}' && printf 'stale-pane'",
        hook_marker.display()
    );
    let captured = capture_focus_for_output(
        &mock,
        FocusMethod::Activate,
        Duration::from_millis(10),
        Some(&hook_cmd),
    )
    .await;

    let Some(CapturedFocus::Target(captured_target)) = captured else {
        panic!("expected CapturedFocus::Target, got {captured:?}");
    };
    assert_eq!(
        captured_target.subtarget, None,
        "must omit subtarget when compositor active window does not match target"
    );
    assert!(
        !hook_marker.exists(),
        "must not run focus_capture_command against a stale window"
    );
}

/// #58: if KWin activation confirmation times out (or reports NotConfirmed /
/// hangs past the bound), `capture_focus_for_output` must finish within a
/// bounded wait, skip `focus_capture_command`, and leave `target.subtarget = None`.
#[cfg(unix)]
#[tokio::test]
async fn capture_skips_focus_capture_hook_when_activation_confirmation_times_out_issue_58() {
    let dir = tempfile::tempdir().unwrap();
    let hook_marker = dir.path().join("hook-ran-timeout");
    let hook_cmd = format!(
        "echo ran > '{}' && printf 'stale-pane'",
        hook_marker.display()
    );

    // Case 1: backend returns NotConfirmed
    let mock = ConfirmingMockClicker {
        target: sample_target(false),
        confirm_delay: Duration::ZERO,
        confirm_marker: None,
        confirm_result: Ok(ActivationConfirmOutcome::NotConfirmed(
            "timed out waiting for windowActivated".to_string(),
        )),
    };
    let captured = capture_focus_for_output(
        &mock,
        FocusMethod::Activate,
        Duration::from_millis(10),
        Some(&hook_cmd),
    )
    .await;
    let Some(CapturedFocus::Target(captured_target)) = captured else {
        panic!("expected CapturedFocus::Target, got {captured:?}");
    };
    assert_eq!(captured_target.subtarget, None);
    assert!(!hook_marker.exists());

    // Case 2: backend hangs longer than bound — outer timeout still bounds wait
    let hanging_mock = ConfirmingMockClicker {
        target: sample_target(false),
        confirm_delay: Duration::from_secs(5),
        confirm_marker: None,
        confirm_result: Ok(ActivationConfirmOutcome::Confirmed {
            backend: "kwin",
            active_id: sample_target(false).id_string(),
        }),
    };
    let start = Instant::now();
    let captured = capture_focus_for_output(
        &hanging_mock,
        FocusMethod::Activate,
        Duration::from_millis(10),
        Some(&hook_cmd),
    )
    .await;
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "confirmation wait must be bounded, took {:?}",
        start.elapsed()
    );
    let Some(CapturedFocus::Target(captured_target)) = captured else {
        panic!("expected CapturedFocus::Target, got {captured:?}");
    };
    assert_eq!(captured_target.subtarget, None);
    assert!(!hook_marker.exists());
}

/// #58: if KWin activation confirmation errors, fail closed on sub-target capture.
#[cfg(unix)]
#[tokio::test]
async fn capture_skips_focus_capture_hook_when_activation_confirmation_errors_issue_58() {
    let dir = tempfile::tempdir().unwrap();
    let hook_marker = dir.path().join("hook-ran-err");
    let hook_cmd = format!(
        "echo ran > '{}' && printf 'stale-pane'",
        hook_marker.display()
    );
    let mock = ConfirmingMockClicker {
        target: sample_target(false),
        confirm_delay: Duration::ZERO,
        confirm_marker: None,
        confirm_result: Err("kwin: scripting bus unavailable".to_string()),
    };

    let captured = capture_focus_for_output(
        &mock,
        FocusMethod::Activate,
        Duration::from_millis(10),
        Some(&hook_cmd),
    )
    .await;
    let Some(CapturedFocus::Target(captured_target)) = captured else {
        panic!("expected CapturedFocus::Target, got {captured:?}");
    };
    assert_eq!(captured_target.subtarget, None);
    assert!(!hook_marker.exists());
}

/// #58: backends that report `Unsupported` for activation confirmation fall
/// back to sleeping `settle_delay` and still run `focus_capture_command`.
#[cfg(unix)]
#[tokio::test]
async fn capture_falls_back_to_settle_delay_when_confirmation_unsupported_issue_58() {
    let mock = ConfirmingMockClicker {
        target: sample_target(false),
        confirm_delay: Duration::ZERO,
        confirm_marker: None,
        confirm_result: Ok(ActivationConfirmOutcome::Unsupported),
    };

    let start = Instant::now();
    let captured = capture_focus_for_output(
        &mock,
        FocusMethod::Activate,
        Duration::from_millis(30),
        Some("printf 'pane-fallback'"),
    )
    .await;

    assert!(
        start.elapsed() >= Duration::from_millis(25),
        "Unsupported fallback must honor settle_delay, took {:?}",
        start.elapsed()
    );
    let Some(CapturedFocus::Target(captured_target)) = captured else {
        panic!("expected CapturedFocus::Target, got {captured:?}");
    };
    assert_eq!(captured_target.subtarget.as_deref(), Some("pane-fallback"));
}

#[test]
fn kwin_confirm_activation_script_and_parser_issue_58() {
    assert!(KWIN_CONFIRM_ACTIVATION_SCRIPT.contains("workspace.activeWindow"));
    assert!(KWIN_CONFIRM_ACTIVATION_SCRIPT.contains("workspace.windowActivated"));
    assert!(KWIN_CONFIRM_ACTIVATION_SCRIPT.contains("catch (e)"));
    assert!(KWIN_CONFIRM_ACTIVATION_SCRIPT.contains("org.voxtype.FocusBridge"));

    assert_eq!(
        parse_kwin_confirm_payload(r#"{"status":"confirmed","active_id":"{abc}"}"#).unwrap(),
        ActivationConfirmOutcome::Confirmed {
            backend: "kwin",
            active_id: "{abc}".to_string(),
        }
    );
    assert!(matches!(
        parse_kwin_confirm_payload(r#"{"status":"mismatch","active_id":"{other}"}"#).unwrap(),
        ActivationConfirmOutcome::NotConfirmed(msg) if msg.contains("{other}")
    ));
    assert!(matches!(
        parse_kwin_confirm_payload(r#"{"status":"mismatch","active_id":""}"#).unwrap(),
        ActivationConfirmOutcome::NotConfirmed(_)
    ));
    assert!(parse_kwin_confirm_payload(r#"{"status":"confirmed","active_id":""}"#).is_err());
    let err = parse_kwin_confirm_payload(r#"{"status":"error","error":"boom"}"#).unwrap_err();
    assert!(err.contains("boom"), "unexpected error: {err}");
}
