use async_trait::async_trait;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use voxtype::config::{Config, FocusMethod, ParakeetConfig};
use voxtype::eager::{next_chunk_cut, EagerConfig};
use voxtype::error::OutputError;
use voxtype::output::click::{
    CapturedFocus, ClickInvoker, FocusTarget, RecallOutcome, WindowHandle,
};
use voxtype::output::paste::{
    effective_ydotool_paste_delay_ms, ClipboardContent, ClipboardRestoreCoordinator,
};
use voxtype::output::{output_with_fallback_with_clicker, OutputOptions, TextOutput};

const SR: usize = 16_000;

fn tone_samples(ms: usize, amp: f32) -> Vec<f32> {
    let n = ms * SR / 1000;
    (0..n).map(|i| amp * (i as f32 * 0.08).sin()).collect()
}

#[test]
fn next_chunk_cut_flushes_on_trailing_pause_and_ignores_pure_silence() {
    let cfg = EagerConfig {
        chunk_secs: 3.0,
        sample_rate: 16_000,
        pause_flush_ms: 300,
        speech_energy_threshold: 0.002,
        full_pass_budget_ms: 0,
    };

    // Pure silence must never flush.
    let silence = vec![0.0f32; SR * 2];
    assert_eq!(next_chunk_cut(&silence, &cfg), None);

    // 700ms speech + 120ms silence (< 300ms pause_flush_ms): wait for longer pause.
    let mut short_pause = tone_samples(700, 0.2);
    short_pause.extend(vec![0.0f32; 120 * SR / 1000]);
    assert_eq!(next_chunk_cut(&short_pause, &cfg), None);

    // 700ms speech + 340ms silence (>= 300ms pause_flush_ms): flush inside the quiet tail.
    let mut ready_pause = tone_samples(700, 0.2);
    ready_pause.extend(vec![0.0f32; 340 * SR / 1000]);
    let cut = next_chunk_cut(&ready_pause, &cfg).expect("expected pause-triggered flush");
    assert!(
        cut >= 700 * SR / 1000 && cut <= ready_pause.len(),
        "cut {cut} should land in the trailing pause ({}..={})",
        700 * SR / 1000,
        ready_pause.len()
    );

    // Continuous speech reaching chunk_secs still cuts via nominal quietest-point search.
    let continuous = tone_samples(3100, 0.2);
    let cut = next_chunk_cut(&continuous, &cfg).expect("expected nominal chunk cut");
    assert!((1500 * SR / 1000..=3000 * SR / 1000).contains(&cut));
}

#[test]
fn effective_ydotool_paste_delay_avoids_slow_default() {
    assert_eq!(effective_ydotool_paste_delay_ms(0), 1);
    assert_eq!(effective_ydotool_paste_delay_ms(1), 1);
    assert_eq!(effective_ydotool_paste_delay_ms(5), 5);
}

#[tokio::test]
async fn background_clipboard_restore_returns_immediately_and_coalesces_back_to_back() {
    let coordinator = Arc::new(ClipboardRestoreCoordinator::new());
    let restored: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let read_calls = Arc::new(AtomicUsize::new(0));

    // First paste reads original clipboard "orig-1" and schedules restore in 120ms.
    let orig1 = coordinator
        .take_pending_or_read(|| {
            let read_calls = read_calls.clone();
            async move {
                read_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(ClipboardContent {
                    data: b"orig-1".to_vec(),
                    mime_type: "text/plain".to_string(),
                }))
            }
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(orig1.data, b"orig-1");
    assert_eq!(read_calls.load(Ordering::SeqCst), 1);

    let t0 = Instant::now();
    {
        let restored = restored.clone();
        coordinator.schedule_restore(orig1, Duration::from_millis(120), move |content| {
            let restored = restored.clone();
            async move {
                restored.lock().unwrap().push(content.data);
            }
        });
    }
    assert!(
        t0.elapsed() < Duration::from_millis(40),
        "schedule_restore must not block the caller"
    );

    // Second paste arrives 30ms later: cancels first timer and reuses "orig-1"
    // without calling read_clipboard again.
    tokio::time::sleep(Duration::from_millis(30)).await;
    let orig2 = coordinator
        .take_pending_or_read(|| {
            let read_calls = read_calls.clone();
            async move {
                read_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(ClipboardContent {
                    data: b"wrong-dictation-1".to_vec(),
                    mime_type: "text/plain".to_string(),
                }))
            }
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(orig2.data, b"orig-1");
    assert_eq!(
        read_calls.load(Ordering::SeqCst),
        1,
        "back-to-back paste must inherit pending original without re-reading clipboard"
    );

    {
        let restored = restored.clone();
        coordinator.schedule_restore(orig2, Duration::from_millis(80), move |content| {
            let restored = restored.clone();
            async move {
                restored.lock().unwrap().push(content.data);
            }
        });
    }

    tokio::time::sleep(Duration::from_millis(160)).await;
    let calls = restored.lock().unwrap().clone();
    assert_eq!(calls, vec![b"orig-1".to_vec()]);
}

struct DelayedClicker {
    delay: Duration,
    outcome: RecallOutcome,
}

#[async_trait]
impl ClickInvoker for DelayedClicker {
    async fn left_click(
        &self,
        _driver_order: Option<&[voxtype::config::OutputDriver]>,
    ) -> Result<(), String> {
        Ok(())
    }

    async fn recall_target(&self, _target: &FocusTarget) -> Result<RecallOutcome, String> {
        tokio::time::sleep(self.delay).await;
        Ok(self.outcome.clone())
    }
}

struct PipelinedMockOutput {
    prepare_delay: Duration,
    prepared: Arc<Mutex<Vec<(String, bool)>>>,
    outputted: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl TextOutput for PipelinedMockOutput {
    async fn prepare_before_focus(&self, text: &str, allow_pre_copy: bool) {
        tokio::time::sleep(self.prepare_delay).await;
        self.prepared
            .lock()
            .unwrap()
            .push((text.to_string(), allow_pre_copy));
    }

    async fn output(&self, text: &str) -> Result<(), OutputError> {
        self.outputted.lock().unwrap().push(text.to_string());
        Ok(())
    }

    async fn is_available(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "paste (clipboard + keystroke)"
    }
}

#[tokio::test]
async fn pipelined_prepare_before_focus_overlaps_focus_recall() {
    let prepared = Arc::new(Mutex::new(Vec::new()));
    let outputted = Arc::new(Mutex::new(Vec::new()));
    let chain: Vec<Box<dyn TextOutput>> = vec![Box::new(PipelinedMockOutput {
        prepare_delay: Duration::from_millis(60),
        prepared: prepared.clone(),
        outputted: outputted.clone(),
    })];
    let target = FocusTarget {
        handle: WindowHandle::Kwin {
            internal_id: "{test}".to_string(),
        },
        backend: "kwin",
        pid: Some(1234),
        resource_class: Some("kitty".to_string()),
        title: Some("shell".to_string()),
        rel_x: Some(0.5),
        rel_y: Some(0.5),
        already_active: true,
        subtarget: None,
    };
    let captured = CapturedFocus::Target(target);
    let clicker = DelayedClicker {
        delay: Duration::from_millis(60),
        outcome: RecallOutcome::AlreadyActive("kwin"),
    };

    let t0 = Instant::now();
    output_with_fallback_with_clicker(
        &chain,
        "hello fast paste",
        OutputOptions {
            pre_output_command: None,
            post_output_command: None,
            wait_for_modifier_release: false,
            modifier_release_timeout: Duration::ZERO,
            click_to_focus: true,
            click_to_focus_delay: Duration::ZERO,
            focus_method: FocusMethod::Activate,
            fallback_to_clipboard: true,
            driver_order: None,
            captured_focus: Some(&captured),
            focus_recall_command: None,
        },
        &clicker,
        None,
        false,
    )
    .await
    .unwrap();
    let elapsed = t0.elapsed();

    assert_eq!(
        *prepared.lock().unwrap(),
        vec![("hello fast paste".to_string(), true)]
    );
    assert_eq!(
        *outputted.lock().unwrap(),
        vec!["hello fast paste".to_string()]
    );
    assert!(
        elapsed < Duration::from_millis(105),
        "expected prepare_before_focus (60ms) and recall_target (60ms) to overlap, took {:?}",
        elapsed
    );
}

#[test]
fn audio_feedback_start_cue_and_eager_pause_flush_config_round_trip() {
    let defaults = Config::default();
    assert!(defaults.audio.feedback.wait_for_start_cue);
    assert_eq!(defaults.audio.feedback.start_cue_tail_ms, 75);
    // #54: pause flushing is off by default (short pauses split sentences),
    // and the final text comes from one pass when that fits in 250 ms.
    assert_eq!(defaults.whisper.eager_pause_flush_ms, 0);
    assert_eq!(defaults.whisper.eager_full_pass_budget_ms, 250);

    let cfg: Config = toml::from_str(
        r#"
        [audio.feedback]
        enabled = true
        theme = "subtle"
        wait_for_start_cue = false
        start_cue_tail_ms = 15

        [whisper]
        eager_processing = true
        eager_chunk_secs = 3.0
        eager_pause_flush_ms = 250
        eager_full_pass_budget_ms = 400
        "#,
    )
    .unwrap();
    assert!(!cfg.audio.feedback.wait_for_start_cue);
    assert_eq!(cfg.audio.feedback.start_cue_tail_ms, 15);
    assert_eq!(cfg.whisper.eager_pause_flush_ms, 250);
    assert_eq!(cfg.whisper.eager_full_pass_budget_ms, 400);

    for key in [
        "audio.feedback.wait_for_start_cue",
        "audio.feedback.start_cue_tail_ms",
        "whisper.eager_pause_flush_ms",
        "whisper.eager_full_pass_budget_ms",
    ] {
        assert!(
            voxtype::config::schema::find_key(key).is_some(),
            "missing schema entry for {key}"
        );
    }
}

#[test]
fn parakeet_default_streaming_windows_are_subsampling_aligned() {
    let cfg = ParakeetConfig::default();
    for (name, secs) in [
        ("streaming_chunk_secs", cfg.streaming_chunk_secs),
        (
            "streaming_left_context_secs",
            cfg.streaming_left_context_secs,
        ),
        (
            "streaming_right_context_secs",
            cfg.streaming_right_context_secs,
        ),
    ] {
        let frames = ((secs * 16_000.0) / 160.0).round() as usize;
        assert!(frames > 0, "{name} must be > 0 frames");
        assert_eq!(
            frames % 8,
            0,
            "{name}={secs} maps to {frames} mel frames, which is not divisible by 8"
        );
    }
}
