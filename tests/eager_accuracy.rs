//! Eager-processing accuracy and latency harness (#54).
//!
//! Runs a directory of English clips through the real Parakeet model two
//! ways and reports word error rate (WER) and end-of-utterance decode time:
//!
//! - one-pass: the whole recording in one decode. The daemon's final text
//!   whenever that is expected to fit `eager_full_pass_budget_ms`.
//! - chunked: eager chunks cut while "recording" and decoded on their own,
//!   then the tail after key release. The daemon's fallback for recordings
//!   too long to decode in one pass within the budget.
//!
//! Chunks are cut with the daemon's own `eager` functions at 100 ms polls,
//! like the recording loop. "Final decode" is only the work left after key
//! release: the whole clip for one-pass, the tail for chunked.
//!
//! It needs a model and clips, so it is ignored by default:
//!
//! ```text
//! scripts/fetch-accuracy-clips.sh /tmp/voxtype-clips
//! VOXTYPE_ACCURACY_CLIPS=/tmp/voxtype-clips \
//!   soldr cargo test --release --features parakeet --test eager_accuracy -- --ignored --nocapture
//! ```
//!
//! `VOXTYPE_EAGER_CHUNK_SECS` sets the chunk length (default 5, the config
//! default). Each clip is `<name>.wav` (16 kHz mono 16-bit) with its
//! reference transcript in `<name>.txt`. The model is the configured
//! `parakeet-tdt-0.6b-v2` (download it with `voxtype setup`). The test fails
//! if one-pass is not at least as accurate as chunked, which would mean the
//! daemon's preference for one pass had stopped paying for itself.
#![cfg(feature = "parakeet")]

use std::path::Path;
use std::time::Instant;
use voxtype::config::{Config, TranscriptionEngine};
use voxtype::eager::{self, EagerConfig};
use voxtype::state::ChunkResult;

const SR: usize = 16_000;

fn read_wav(path: &Path) -> Vec<f32> {
    let mut reader = hound::WavReader::open(path).expect("open wav");
    let spec = reader.spec();
    assert_eq!(
        (spec.sample_rate, spec.channels, spec.bits_per_sample),
        (16_000, 1, 16),
        "{} must be 16 kHz mono 16-bit",
        path.display()
    );
    reader
        .samples::<i16>()
        .map(|s| s.expect("wav sample") as f32 / 32_768.0)
        .collect()
}

fn normalize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .replace('-', " ")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '\'' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

fn word_errors(reference: &[String], hypothesis: &[String]) -> usize {
    let mut row: Vec<usize> = (0..=hypothesis.len()).collect();
    for (i, r) in reference.iter().enumerate() {
        let mut diag = row[0];
        row[0] = i + 1;
        for (j, h) in hypothesis.iter().enumerate() {
            let next = (row[j + 1] + 1)
                .min(row[j] + 1)
                .min(diag + usize::from(r != h));
            diag = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[hypothesis.len()]
}

/// The recording's chunk spans, cut at 100 ms polls exactly as the daemon's
/// recording loop would, plus where the tail starts.
fn chunk_spans(audio: &[f32], config: &EagerConfig) -> (Vec<(usize, usize)>, usize) {
    let mut spans = Vec::new();
    let mut committed = 0;
    let mut end = 0;
    while end < audio.len() {
        end = (end + SR / 10).min(audio.len());
        while let Some(cut) = eager::next_chunk_cut(&audio[committed..end], config) {
            spans.push((committed, committed + cut));
            committed += cut;
        }
    }
    (spans, committed)
}

struct Mode {
    name: &'static str,
    errors: usize,
    final_secs: Vec<f32>,
}

impl Mode {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            errors: 0,
            final_secs: Vec::new(),
        }
    }

    fn wer(&self, words: usize) -> f32 {
        100.0 * self.errors as f32 / words as f32
    }
}

#[test]
#[ignore = "needs the Parakeet model and VOXTYPE_ACCURACY_CLIPS"]
fn eager_accuracy_and_latency() {
    // Show warnings such as a GPU falling back to CPU, which would skew
    // the timings.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .try_init();
    let Ok(dir) = std::env::var("VOXTYPE_ACCURACY_CLIPS") else {
        eprintln!("VOXTYPE_ACCURACY_CLIPS not set; skipping");
        return;
    };
    let mut clips: Vec<_> = std::fs::read_dir(&dir)
        .expect("read clip dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "wav"))
        .collect();
    clips.sort();
    assert!(!clips.is_empty(), "no .wav clips in {dir}");

    let mut config = Config {
        engine: TranscriptionEngine::Parakeet,
        ..Default::default()
    };
    config.set_model_for(TranscriptionEngine::Parakeet, "parakeet-tdt-0.6b-v2");
    config.whisper.eager_processing = true;
    if let Some(secs) = std::env::var("VOXTYPE_EAGER_CHUNK_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        config.whisper.eager_chunk_secs = secs;
    }
    let transcriber = voxtype::transcribe::create_transcriber(&config).expect("load Parakeet");
    let eager_config = EagerConfig::from_config(&config);

    let mut one_pass = Mode::new("one-pass");
    let mut chunked = Mode::new("chunked");
    let mut words = 0;
    let mut audio_secs = Vec::new();

    for clip in &clips {
        let audio = read_wav(clip);
        let reference = normalize(
            &std::fs::read_to_string(clip.with_extension("txt")).expect("reference .txt"),
        );
        words += reference.len();
        audio_secs.push(audio.len() as f32 / SR as f32);

        let start = Instant::now();
        let text = transcriber.transcribe(&audio).expect("one-pass decode");
        one_pass.final_secs.push(start.elapsed().as_secs_f32());
        one_pass.errors += word_errors(&reference, &normalize(&text));

        let (spans, tail) = chunk_spans(&audio, &eager_config);
        let mut results: Vec<ChunkResult> = spans
            .iter()
            .enumerate()
            .map(|(chunk_index, &(s, e))| ChunkResult {
                text: transcriber.transcribe(&audio[s..e]).expect("chunk decode"),
                chunk_index,
            })
            .collect();
        let start = Instant::now();
        if tail < audio.len() {
            results.push(ChunkResult {
                text: transcriber.transcribe(&audio[tail..]).expect("tail decode"),
                chunk_index: spans.len(),
            });
        }
        chunked.final_secs.push(start.elapsed().as_secs_f32());
        let text = eager::combine_chunk_results(results);
        chunked.errors += word_errors(&reference, &normalize(&text));
    }

    audio_secs.sort_by(f32::total_cmp);
    println!(
        "\n{} clips ({:.1}-{:.1} s), {} reference words, {:.1} s chunks",
        clips.len(),
        audio_secs[0],
        audio_secs[audio_secs.len() - 1],
        words,
        eager_config.chunk_secs
    );
    println!("| mode | WER | median final decode | worst final decode |");
    println!("|---|---|---|---|");
    for mode in [&one_pass, &chunked] {
        let mut times = mode.final_secs.clone();
        times.sort_by(f32::total_cmp);
        println!(
            "| {} | {:.2}% | {:.0} ms | {:.0} ms |",
            mode.name,
            mode.wer(words),
            1000.0 * times[times.len() / 2],
            1000.0 * times[times.len() - 1],
        );
    }

    assert!(
        one_pass.wer(words) <= chunked.wer(words),
        "one-pass ({:.2}%) should never be less accurate than chunks ({:.2}%)",
        one_pass.wer(words),
        chunked.wer(words)
    );
}
