//! Immediate target selection at selector finish + window recall before late insert.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use voxtype::config::{Config, FocusMethod, OutputConfig, OutputDriver};
use voxtype::error::OutputError;
use voxtype::output::click::{
    capture_focus_for_output, parse_kwin_capture_payload, parse_kwin_recall_payload,
    ActivateOutcome, CaptureOutcome, CapturedFocus, ClickInvoker, FocusTarget, RecallOutcome,
    WindowHandle, KWIN_CAPTURE_AND_ACTIVATE_SCRIPT, KWIN_RECALL_SCRIPT,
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

    // already_active=true skips the 250ms settle delay.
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
