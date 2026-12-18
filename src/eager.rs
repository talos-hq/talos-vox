//! Eager input processing module
//!
//! Handles chunking audio during recording and processing chunks in parallel
//! with continued recording. This reduces perceived latency on slower machines.
//!
//! The basic approach:
//! 1. During recording, cut the audio into consecutive, non-overlapping chunks.
//!    Each cut lands on the quietest point near the nominal chunk length, so
//!    it falls between words rather than through one.
//! 2. As each chunk is ready, spawn a transcription task for it
//! 3. Continue recording while transcription runs in parallel
//! 4. At the end, transcribe the tail and join the chunk texts in order
//!
//! Chunks used to overlap and the joined text was deduplicated at each
//! boundary by matching words. That both missed duplicates (punctuation made
//! "dictation." and "dictation" differ) and could not tell a duplicate from a
//! word the speaker really said twice. Disjoint chunks need no deduplication.

use crate::state::ChunkResult;

/// Length of the energy frames used to find a quiet cut point (20ms at 16kHz).
const FRAME_SAMPLES: usize = 320;

/// Longest stretch before the nominal boundary searched for a quiet cut.
const MAX_SEARCH_SECS: f32 = 1.5;

/// Minimum speech duration before a trailing pause triggers an early chunk flush.
const MIN_PAUSE_FLUSH_PHRASE_MS: usize = 500;

/// Minimum speech frames required in the prefix before a trailing pause flush.
const MIN_PAUSE_FLUSH_SPEECH_FRAMES: usize = 5;

/// Minimum consecutive loud frames (60ms) to count as speech rather than a click.
const MIN_PAUSE_FLUSH_RUN_FRAMES: usize = 3;

/// Configuration for eager processing
#[derive(Debug, Clone)]
pub struct EagerConfig {
    /// Nominal duration of each chunk in seconds. Actual chunks end at the
    /// quietest point within the search window before this length.
    pub chunk_secs: f32,
    /// Sample rate (assumed 16kHz for whisper/parakeet)
    pub sample_rate: u32,
    /// Trailing-pause duration in milliseconds that triggers an early chunk
    /// dispatch after speech (0 disables pause-triggered flushing).
    pub pause_flush_ms: u32,
    /// Configured upper-bound RMS energy threshold for speech detection.
    pub speech_energy_threshold: f32,
    /// Largest expected one-pass decode time (ms) for which the final text
    /// comes from one decode of the whole recording. 0 always uses chunks.
    pub full_pass_budget_ms: u32,
}

impl EagerConfig {
    /// Create config from full daemon configuration (works across all batch engines).
    pub fn from_config(config: &crate::config::Config) -> Self {
        let t = config.vad.threshold.clamp(0.0, 1.0);
        Self {
            chunk_secs: config.whisper.eager_chunk_secs,
            sample_rate: 16000,
            pause_flush_ms: config.whisper.eager_pause_flush_ms,
            speech_energy_threshold: 0.001 * (100.0_f32).powf(t),
            full_pass_budget_ms: config.whisper.eager_full_pass_budget_ms,
        }
    }

    /// Create config from whisper config settings
    pub fn from_whisper_config(config: &crate::config::WhisperConfig) -> Self {
        Self {
            chunk_secs: config.eager_chunk_secs,
            sample_rate: 16000, // Whisper expects 16kHz
            pause_flush_ms: config.eager_pause_flush_ms,
            speech_energy_threshold: 0.01,
            full_pass_budget_ms: config.eager_full_pass_budget_ms,
        }
    }

    /// Get nominal chunk size in samples
    pub fn chunk_samples(&self) -> usize {
        ((self.chunk_secs * self.sample_rate as f32) as usize).max(FRAME_SAMPLES)
    }

    /// Samples before the nominal boundary searched for the quietest cut:
    /// up to 1.5s, never more than half a chunk.
    pub fn search_samples(&self) -> usize {
        let max = (MAX_SEARCH_SECS * self.sample_rate as f32) as usize;
        max.min(self.chunk_samples() / 2)
    }
}

/// Mean energy of each `FRAME_SAMPLES` frame in `audio[lo..hi]`, as
/// `(frame_start, mean_square)`. A trailing partial frame is ignored.
fn frame_energies(audio: &[f32], lo: usize, hi: usize) -> impl Iterator<Item = (usize, f32)> + '_ {
    (lo..hi.saturating_sub(FRAME_SAMPLES - 1))
        .step_by(FRAME_SAMPLES)
        .map(move |start| {
            let frame = &audio[start..start + FRAME_SAMPLES];
            let energy = frame.iter().map(|s| s * s).sum::<f32>() / FRAME_SAMPLES as f32;
            (start, energy)
        })
}

/// Frames in the quiet stretch a cut must sit in (120ms). A single quiet
/// frame is not enough: the closure of a stop consonant ("dicta|tion") is
/// near-silent for 30-80ms, and cutting there splits the word. A pause
/// between words lasts longer.
const QUIET_SPAN_FRAMES: usize = 6;

/// The cut point inside `audio[lo..hi]`: the middle of its quietest
/// `QUIET_SPAN_FRAMES`-frame stretch (fewer if the window is shorter). Ties
/// go to the latest stretch so chunks stay as close to nominal length as the
/// audio allows. Falls back to `hi` when the window holds no full frame.
fn quietest_cut(audio: &[f32], lo: usize, hi: usize) -> usize {
    let frames: Vec<(usize, f32)> = frame_energies(audio, lo, hi).collect();
    if frames.is_empty() {
        return hi;
    }
    let span = QUIET_SPAN_FRAMES.min(frames.len());
    // At most ~75 frames in a 1.5s window, so summing each stretch directly
    // is cheap and avoids running-sum drift deciding ties.
    let mut best = (0, f32::INFINITY);
    for i in 0..=frames.len() - span {
        let sum: f32 = frames[i..i + span].iter().map(|(_, e)| e).sum();
        if sum <= best.1 {
            best = (i, sum);
        }
    }
    let first = frames[best.0].0;
    let last = frames[best.0 + span - 1].0 + FRAME_SAMPLES;
    (first + last) / 2
}

/// Decide whether the uncommitted audio slice is ready to cut and dispatch
/// as the next eager chunk. Returns the cut offset (in samples from the start
/// of `uncommitted`) when ready, or `None` to keep accumulating.
///
/// Two triggers:
/// 1. Nominal max chunk length reached (`uncommitted.len() >= chunk_samples`):
///    cuts at the quietest 120 ms stretch inside the search window before
///    `chunk_samples`.
/// 2. Trailing pause flush (`pause_flush_ms > 0`): once at least 500 ms of
///    audio precedes `pause_flush_ms` of trailing quiet, and that prefix
///    actually contains speech (not just room noise or clicks), cuts at the
///    midpoint of the trailing quiet stretch so transcription finishes in the
///    background before the user even releases push-to-talk.
pub fn next_chunk_cut(uncommitted: &[f32], config: &EagerConfig) -> Option<usize> {
    let chunk = config.chunk_samples();
    let search = config.search_samples();
    if uncommitted.len() >= chunk {
        return Some(quietest_cut(uncommitted, chunk - search, chunk));
    }

    if config.pause_flush_ms == 0 {
        return None;
    }

    let sr = config.sample_rate as usize;
    let pause_samples = (config.pause_flush_ms as usize * sr) / 1000;
    let min_phrase_samples = (MIN_PAUSE_FLUSH_PHRASE_MS * sr) / 1000;
    if pause_samples < FRAME_SAMPLES || uncommitted.len() < min_phrase_samples + pause_samples {
        return None;
    }

    let frame_rms: Vec<f32> = frame_energies(uncommitted, 0, uncommitted.len())
        .map(|(_, energy)| energy.sqrt())
        .collect();
    let pause_frames = pause_samples / FRAME_SAMPLES;
    if frame_rms.len() <= pause_frames {
        return None;
    }

    // Adaptive speech bar matching EnergyVad: lower for quiet mics down to
    // 3x the slice's 10th-percentile floor, bounded below by 0.001 and above
    // by the configured speech_energy_threshold.
    let mut sorted = frame_rms.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let floor = sorted[((sorted.len() - 1) as f32 * 0.10) as usize];
    let configured = config.speech_energy_threshold.max(0.001);
    let bar = (floor * 3.0)
        .max(configured / 10.0)
        .max(0.001)
        .min(configured);

    let trailing_quiet = frame_rms.iter().rev().take_while(|&&rms| rms < bar).count();
    if trailing_quiet < pause_frames {
        return None;
    }

    // Confirm the prefix before the trailing quiet stretch actually contains
    // sustained speech (not room noise or isolated keyboard clicks).
    let prefix_end = frame_rms.len() - trailing_quiet;
    let mut speech_frames = 0usize;
    let mut run = 0usize;
    for &rms in &frame_rms[..prefix_end] {
        if rms >= bar {
            run += 1;
        } else {
            if run >= MIN_PAUSE_FLUSH_RUN_FRAMES {
                speech_frames += run;
            }
            run = 0;
        }
    }
    if run >= MIN_PAUSE_FLUSH_RUN_FRAMES {
        speech_frames += run;
    }
    if speech_frames < MIN_PAUSE_FLUSH_SPEECH_FRAMES {
        return None;
    }

    let cut = uncommitted
        .len()
        .saturating_sub(pause_samples / 2)
        .max(FRAME_SAMPLES);
    Some(cut)
}

/// End positions of every complete chunk in `audio`. Chunk `k` covers
/// `boundaries[k-1]..boundaries[k]` (chunk 0 starts at 0), so chunks are
/// contiguous and never overlap.
///
/// A boundary depends only on the audio before it, so the result for a
/// shorter prefix of the same recording is always a prefix of the result for
/// the longer one. That lets the daemon recompute boundaries on every poll
/// and trust that chunks it already sent keep the same bounds.
pub fn chunk_boundaries(audio: &[f32], config: &EagerConfig) -> Vec<usize> {
    let chunk = config.chunk_samples();
    let search = config.search_samples();
    let mut boundaries = Vec::new();
    let mut start = 0;
    while start + chunk <= audio.len() {
        let nominal = start + chunk;
        let cut = quietest_cut(audio, nominal - search, nominal);
        boundaries.push(cut);
        start = cut;
    }
    boundaries
}

/// Sample range of chunk `index`, or None if that chunk isn't complete yet.
pub fn chunk_range(boundaries: &[usize], index: usize) -> Option<(usize, usize)> {
    let end = *boundaries.get(index)?;
    let start = if index == 0 { 0 } else { boundaries[index - 1] };
    Some((start, end))
}

/// Where the tail begins once `chunks_sent` chunks have been transcribed.
pub fn tail_start(boundaries: &[usize], chunks_sent: usize) -> usize {
    match chunks_sent {
        0 => 0,
        n => boundaries.get(n - 1).copied().unwrap_or(0),
    }
}

/// Join transcription results from multiple chunks in chunk order.
///
/// Chunks are disjoint, so every word belongs to exactly one chunk and the
/// texts are concatenated, with punctuation the engine added only because of
/// the cut smoothed away (see `smooth_boundary`). Empty chunks (silence,
/// failures) are skipped without leaving a double space.
///
/// # Arguments
/// * `results` - Vector of chunk results (may be in any order)
///
/// # Returns
/// Combined transcription text
pub fn combine_chunk_results(mut results: Vec<ChunkResult>) -> String {
    results.sort_by_key(|r| r.chunk_index);
    let mut texts: Vec<String> = results
        .iter()
        .map(|r| r.text.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    for i in 1..texts.len() {
        let (before, after) = texts.split_at_mut(i);
        smooth_boundary(&mut before[i - 1], &mut after[0]);
    }
    texts.join(" ")
}

/// Common words an engine capitalizes only because it saw them at the start
/// of a chunk. Proper nouns and acronyms can't be told apart from these by
/// casing, so anything not listed is left alone.
const SENTENCE_START_WORDS: &[&str] = &[
    "The", "A", "An", "And", "But", "Or", "So", "To", "Of", "In", "On", "At", "For", "With", "As",
    "It", "Is", "Was", "Are", "Be", "That", "This", "Then", "There", "We", "You", "They", "He",
    "She", "If", "Not", "What", "Which", "Who", "When", "Where", "How",
];

/// Abbreviations whose trailing period is part of the word.
const ABBREVIATIONS: &[&str] = &[
    "Mr.", "Mrs.", "Ms.", "Dr.", "St.", "Jr.", "Sr.", "vs.", "etc.",
];

/// Undo punctuation an engine added only because a chunk was cut mid-sentence.
///
/// Each chunk is transcribed on its own, so the engine may end it with a
/// period ("the chunk.") or open the next with sentence casing ("The next")
/// even though the speaker never paused. Conservative on purpose: a period
/// goes only when the next chunk continues in lowercase, a capital goes only
/// on a listed function word after an unpunctuated end, and "?", "!",
/// ellipses, abbreviations, "I", acronyms and proper nouns are never touched.
fn smooth_boundary(prev: &mut String, next: &mut String) {
    let Some(first_word) = next.split_whitespace().next() else {
        return;
    };
    let Some(last_word) = prev.split_whitespace().last() else {
        return;
    };
    let next_starts_lowercase = first_word.chars().next().is_some_and(|c| c.is_lowercase());

    // "the chunk." + "boundaries are..." -> "the chunk boundaries are..."
    let stray_period = last_word.ends_with('.')
        && !last_word.ends_with("..")
        // e.g. / U.S.: an internal period means the word owns its period.
        && !last_word[..last_word.len() - 1].contains('.')
        && !ABBREVIATIONS.contains(&last_word);
    if stray_period && next_starts_lowercase {
        prev.pop();
        return;
    }

    // "we moved to" + "The new office" -> "we moved to the new office"
    let prev_unpunctuated = prev.chars().last().is_some_and(|c| c.is_alphanumeric());
    let bare_first = first_word.trim_end_matches(|c: char| !c.is_alphanumeric());
    if prev_unpunctuated && SENTENCE_START_WORDS.contains(&bare_first) {
        let mut chars = next.chars();
        if let Some(c) = chars.next() {
            *next = c.to_lowercase().chain(chars).collect();
        }
    }
}

/// Utterances up to this long get a one-pass final decode even before any
/// decode has been timed: accuracy first, and nothing this short is slow.
const UNMEASURED_FULL_PASS_SECS: f32 = 10.0;

/// Decodes remembered for the cost model.
const COST_HISTORY: usize = 32;

/// Audio-length spread the remembered decodes need before a straight-line
/// fit is trusted to separate fixed overhead from per-second cost.
const MIN_FIT_SPREAD_SECS: f32 = 2.0;

/// Learns how long the active engine takes to decode a clip of a given
/// length, from decodes it has already timed.
///
/// A decode costs a fixed overhead plus a per-second rate. On a GPU the
/// overhead dominates (Parakeet: ~0.07 s for 3 s, ~0.18 s for 29 s), so a
/// plain seconds-per-second ratio taken from short chunks would wildly
/// overstate long clips. With decodes of varied length on record the model
/// fits `elapsed = overhead + rate * audio`; until then it scales the worst
/// observed ratio, which can only overstate the cost.
#[derive(Debug, Default, Clone)]
pub struct DecodeCostModel {
    history: std::collections::VecDeque<(f32, f32)>,
}

impl DecodeCostModel {
    /// Record that decoding `audio_secs` of audio took `elapsed_secs`.
    pub fn record(&mut self, audio_secs: f32, elapsed_secs: f32) {
        if !(audio_secs > 0.0 && elapsed_secs.is_finite() && elapsed_secs >= 0.0) {
            return;
        }
        if self.history.len() == COST_HISTORY {
            self.history.pop_front();
        }
        self.history.push_back((audio_secs, elapsed_secs));
    }

    /// Number of decodes on record.
    #[cfg(test)]
    pub(crate) fn recorded(&self) -> usize {
        self.history.len()
    }

    /// Estimated seconds to decode `audio_secs` of audio, or `None` before
    /// any decode has been timed.
    pub fn estimate(&self, audio_secs: f32) -> Option<f32> {
        if self.history.is_empty() {
            return None;
        }
        let (min_len, max_len) = self
            .history
            .iter()
            .fold((f32::INFINITY, 0.0_f32), |(lo, hi), &(a, _)| {
                (lo.min(a), hi.max(a))
            });
        if max_len - min_len >= MIN_FIT_SPREAD_SECS {
            let n = self.history.len() as f32;
            let mean_a = self.history.iter().map(|&(a, _)| a).sum::<f32>() / n;
            let mean_e = self.history.iter().map(|&(_, e)| e).sum::<f32>() / n;
            let (mut cov, mut var) = (0.0_f32, 0.0_f32);
            for &(a, e) in &self.history {
                cov += (a - mean_a) * (e - mean_e);
                var += (a - mean_a) * (a - mean_a);
            }
            let rate = (cov / var).max(0.0);
            let overhead = (mean_e - rate * mean_a).max(0.0);
            return Some(overhead + rate * audio_secs);
        }
        let worst_ratio = self
            .history
            .iter()
            .map(|&(a, e)| e / a)
            .fold(0.0_f32, f32::max);
        Some(worst_ratio * audio_secs)
    }

    /// Whether a one-pass decode of `audio_secs` is expected within
    /// `budget_ms`. Unmeasured engines get the benefit of the doubt for
    /// short clips only.
    pub fn fits(&self, audio_secs: f32, budget_ms: u32) -> bool {
        if budget_ms == 0 {
            return false;
        }
        match self.estimate(audio_secs) {
            Some(secs) => secs * 1000.0 <= budget_ms as f32,
            None => audio_secs <= UNMEASURED_FULL_PASS_SECS,
        }
    }
}

/// Whether the final text should come from one decode of the whole
/// recording rather than from the eager chunks plus a tail.
///
/// With no chunks dispatched the whole recording is the tail, so one pass
/// costs the same as the chunked path and is always taken.
pub fn use_full_pass(
    cost: &DecodeCostModel,
    audio_secs: f32,
    budget_ms: u32,
    chunks_sent: usize,
) -> bool {
    chunks_sent == 0 || cost.fits(audio_secs, budget_ms)
}

/// Whether to start (or keep) decoding chunks while recording continues.
///
/// Chunks only pay off when the final one-pass decode will not fit the
/// budget. If the recording can still grow by another chunk and be decoded
/// in one pass within budget, chunk work now would be wasted and would
/// compete with the final decode for the engine.
pub fn should_dispatch_chunks(
    cost: &DecodeCostModel,
    audio_secs: f32,
    config: &EagerConfig,
) -> bool {
    !cost.fits(audio_secs + config.chunk_secs, config.full_pass_budget_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cost_model_separates_gpu_overhead_from_per_second_cost() {
        // Measured on an RTX 2080 Ti: overhead dominates.
        let mut cost = DecodeCostModel::default();
        cost.record(3.0, 0.07);
        cost.record(6.0, 0.08);
        cost.record(12.0, 0.09);
        cost.record(29.0, 0.18);
        let est = cost.estimate(30.0).unwrap();
        assert!((0.15..0.25).contains(&est), "30 s estimate {est}");
        assert!(cost.fits(30.0, 250));
        assert!(!cost.fits(30.0, 100));
    }

    #[test]
    fn cost_model_scales_the_worst_ratio_until_lengths_vary() {
        let mut cost = DecodeCostModel::default();
        assert_eq!(cost.estimate(5.0), None);
        cost.record(3.0, 0.15);
        cost.record(3.2, 0.32);
        // Both near 3 s: no fit, so the worse 0.1 s/s ratio is used.
        assert!((cost.estimate(10.0).unwrap() - 1.0).abs() < 1e-3);
        // Garbage timings are ignored.
        cost.record(0.0, 1.0);
        cost.record(2.0, f32::NAN);
        assert_eq!(cost.history.len(), 2);
    }

    #[test]
    fn cost_model_forgets_old_decodes() {
        let mut cost = DecodeCostModel::default();
        cost.record(1.0, 10.0);
        for _ in 0..COST_HISTORY {
            cost.record(4.0, 0.04);
        }
        assert!((cost.estimate(4.0).unwrap() - 0.04).abs() < 1e-4);
    }

    #[test]
    fn unmeasured_engines_get_one_pass_only_for_short_clips() {
        let cost = DecodeCostModel::default();
        assert!(cost.fits(8.0, 250));
        assert!(!cost.fits(15.0, 250));
        assert!(!cost.fits(1.0, 0), "a 0 budget never fits");
    }

    #[test]
    fn full_pass_is_forced_when_no_chunk_was_sent() {
        let mut cost = DecodeCostModel::default();
        cost.record(1.0, 1.0);
        cost.record(8.0, 8.0);
        assert!(use_full_pass(&cost, 30.0, 250, 0));
        assert!(!use_full_pass(&cost, 30.0, 250, 2));
        assert!(!use_full_pass(&cost, 30.0, 0, 2));
    }

    #[test]
    fn chunks_start_only_once_one_pass_could_overrun() {
        let mut config = test_config();
        config.chunk_secs = 3.0;
        config.full_pass_budget_ms = 250;
        let mut cost = DecodeCostModel::default();
        cost.record(1.0, 0.05);
        cost.record(8.0, 0.4); // 0.05 s per second of audio
        assert!(!should_dispatch_chunks(&cost, 1.0, &config)); // 4 s -> 0.2 s
        assert!(should_dispatch_chunks(&cost, 3.0, &config)); // 6 s -> 0.3 s
    }

    const SR: usize = 16000;

    fn test_config() -> EagerConfig {
        EagerConfig {
            chunk_secs: 5.0,
            sample_rate: 16000,
            pause_flush_ms: 0,
            speech_energy_threshold: 0.01,
            full_pass_budget_ms: 0,
        }
    }

    /// Continuous "speech" (a loud tone) with silent gaps at the given
    /// second offsets, each gap `gap_ms` long.
    fn speech_with_gaps(total_secs: f32, gaps_at: &[f32], gap_ms: usize) -> Vec<f32> {
        let len = (total_secs * SR as f32) as usize;
        let mut audio: Vec<f32> = (0..len).map(|i| 0.5 * (i as f32 * 0.07).sin()).collect();
        for &at in gaps_at {
            let start = (at * SR as f32) as usize;
            let end = (start + gap_ms * SR / 1000).min(len);
            audio[start..end].iter_mut().for_each(|s| *s = 0.0);
        }
        audio
    }

    fn result(text: &str, chunk_index: usize) -> ChunkResult {
        ChunkResult {
            text: text.to_string(),
            chunk_index,
        }
    }

    #[test]
    fn search_window_is_capped_at_half_a_chunk() {
        assert_eq!(test_config().search_samples(), 24000); // 1.5s
        let short = EagerConfig {
            chunk_secs: 2.0,
            sample_rate: 16000,
            pause_flush_ms: 0,
            speech_energy_threshold: 0.01,
            full_pass_budget_ms: 0,
        };
        assert_eq!(short.search_samples(), 16000); // half of 2s
    }

    #[test]
    fn no_boundaries_before_a_full_chunk() {
        let config = test_config();
        assert!(chunk_boundaries(&[], &config).is_empty());
        assert!(chunk_boundaries(&vec![0.1; 4 * SR], &config).is_empty());
    }

    #[test]
    fn cut_lands_in_the_silent_gap_before_the_nominal_boundary() {
        // Gap at 4.2s-4.4s: inside the 3.5s-5.0s search window.
        let audio = speech_with_gaps(7.0, &[4.2], 200);
        let boundaries = chunk_boundaries(&audio, &test_config());
        assert_eq!(boundaries.len(), 1);
        let cut = boundaries[0] as f32 / SR as f32;
        assert!(
            (4.2..4.4).contains(&cut),
            "cut at {cut}s, expected in the gap"
        );
    }

    #[test]
    fn a_short_stop_closure_loses_to_a_real_pause() {
        // A 40ms near-silent dip (the closure inside "dicta|tion") later in
        // the window than a 200ms pause between words: the cut must take the
        // pause, or it splits the word.
        let mut audio = speech_with_gaps(7.0, &[3.8], 200);
        let dip = (4.7 * SR as f32) as usize;
        audio[dip..dip + 40 * SR / 1000]
            .iter_mut()
            .for_each(|s| *s = 0.0);
        let cut = chunk_boundaries(&audio, &test_config())[0] as f32 / SR as f32;
        assert!(
            (3.8..4.0).contains(&cut),
            "cut at {cut}s, expected in the pause"
        );
    }

    #[test]
    fn a_gap_outside_the_window_is_not_used() {
        // Gap at 2.0s is before the search window (3.5s-5.0s).
        let audio = speech_with_gaps(7.0, &[2.0], 200);
        let cut = chunk_boundaries(&audio, &test_config())[0] as f32 / SR as f32;
        assert!((3.5..=5.0).contains(&cut), "cut at {cut}s");
    }

    #[test]
    fn chunks_are_contiguous_and_cover_the_audio_once() {
        let audio = speech_with_gaps(23.0, &[4.6, 9.1, 13.7, 18.0], 150);
        let boundaries = chunk_boundaries(&audio, &test_config());
        assert!(boundaries.len() >= 3);
        let mut expected_start = 0;
        for i in 0..boundaries.len() {
            let (start, end) = chunk_range(&boundaries, i).unwrap();
            assert_eq!(
                start,
                expected_start,
                "chunk {i} starts where {} ended",
                i.saturating_sub(1)
            );
            assert!(end > start);
            expected_start = end;
        }
        assert_eq!(tail_start(&boundaries, boundaries.len()), expected_start);
        assert!(chunk_range(&boundaries, boundaries.len()).is_none());
    }

    #[test]
    fn boundaries_are_stable_as_audio_grows() {
        // The daemon recomputes boundaries every poll; chunks already sent
        // must keep their bounds when more audio arrives.
        let audio = speech_with_gaps(30.0, &[4.3, 8.8, 12.1, 17.5, 21.9], 120);
        let config = test_config();
        let full = chunk_boundaries(&audio, &config);
        for len in (5 * SR..audio.len()).step_by(SR / 3) {
            let prefix = chunk_boundaries(&audio[..len], &config);
            assert_eq!(
                &full[..prefix.len()],
                &prefix[..],
                "prefix of {len} samples"
            );
        }
    }

    #[test]
    fn continuous_speech_still_cuts_inside_the_window() {
        let audio = speech_with_gaps(11.0, &[], 0);
        let boundaries = chunk_boundaries(&audio, &test_config());
        assert_eq!(boundaries.len(), 2);
        assert!((3 * SR + SR / 2..=5 * SR).contains(&boundaries[0]));
    }

    #[test]
    fn tail_starts_at_zero_without_chunks() {
        assert_eq!(tail_start(&[], 0), 0);
        assert_eq!(tail_start(&[70000, 150000], 1), 70000);
        assert_eq!(tail_start(&[70000, 150000], 2), 150000);
    }

    #[test]
    fn test_combine_chunk_results_empty() {
        assert_eq!(combine_chunk_results(vec![]), "");
    }

    #[test]
    fn test_combine_chunk_results_single() {
        assert_eq!(
            combine_chunk_results(vec![result("hello world", 0)]),
            "hello world"
        );
    }

    #[test]
    fn combine_joins_disjoint_chunks_in_order() {
        let results = vec![
            result("foo bar", 1),
            result("hello world", 0),
            result("baz", 2),
        ];
        assert_eq!(combine_chunk_results(results), "hello world foo bar baz");
    }

    #[test]
    fn combine_keeps_words_the_speaker_really_repeated() {
        // A word said twice across a boundary is two words, not a duplicate.
        let results = vec![result("I think that", 0), result("that is fine", 1)];
        assert_eq!(combine_chunk_results(results), "I think that that is fine");
        let results = vec![result("dictation.", 0), result("Dictation works.", 1)];
        assert_eq!(
            combine_chunk_results(results),
            "dictation. Dictation works."
        );
    }

    #[test]
    fn combine_skips_empty_chunks_without_double_spaces() {
        let results = vec![
            result(" one ", 0),
            result("", 1),
            result("  ", 2),
            result("two", 3),
        ];
        assert_eq!(combine_chunk_results(results), "one two");
    }

    fn joined(a: &str, b: &str) -> String {
        combine_chunk_results(vec![result(a, 0), result(b, 1)])
    }

    #[test]
    fn a_period_added_at_a_mid_sentence_cut_is_dropped() {
        // Seen in the rc2 smoke run: "chunk. boundaries".
        assert_eq!(
            joined("left no artifacts at the chunk.", "boundaries this time"),
            "left no artifacts at the chunk boundaries this time"
        );
    }

    #[test]
    fn sentence_casing_on_a_function_word_after_a_cut_is_lowered() {
        assert_eq!(
            joined("we moved everything to", "The new office"),
            "we moved everything to the new office"
        );
    }

    #[test]
    fn real_boundaries_and_names_are_left_alone() {
        let untouched = [
            ("It works.", "The next part starts here"),
            ("Did it work?", "yes it did"),
            ("Wow!", "that was fast"),
            ("Wait...", "no, go back"),
            ("I spoke to Mr.", "smith about it"),
            ("try something, e.g.", "this one"),
            ("and then", "I said no"),
            ("we flew to", "Paris on Monday"),
            ("paste the", "API key here"),
            ("I think that", "that is fine"),
        ];
        for (a, b) in untouched {
            assert_eq!(joined(a, b), format!("{a} {b}"), "{a:?} + {b:?}");
        }
    }
}
