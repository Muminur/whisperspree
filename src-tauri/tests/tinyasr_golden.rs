//! Opt-in real-model goldens for the tinyasr engine (PRD §§17.1, 17.3).
//!
//! Ignored by default: CI never downloads or owns a model. Run with
//! `WHISPERSPREE_TEST_TINYASR=/path/to/en-es-it-pt.tzf
//! WHISPERSPREE_TEST_SILERO=/path/to/silero_vad.onnx cargo test --manifest-path
//! src-tauri/Cargo.toml -j 4 --test tinyasr_golden -- --ignored`.
//!
//! Contract on top of the one in `tests/tinyasr_engine.rs`: the production
//! backend is `whisperspree_lib::asr::tinyasr::RealBackend`, it implements
//! `TinyBackend` and `Default`, and `RealBackend::default()` loads nothing
//! until `open`.
//!
//! Model output is not deterministic across runs, so every assertion is a
//! word-error-rate threshold, never an exact string.

use std::{collections::VecDeque, env, fs, path::PathBuf, time::Duration};

use tokio::sync::mpsc;
use whisperspree_lib::{
    asr::{
        model_manager::ModelManager,
        tinyasr::{RealBackend, TinyAsrEngine, TinyFiles},
        AsrConfig, AsrEvent, FinalTranscript, SpeechRecognizer,
    },
    audio::vad::{ENDPOINT_SILENCE_MS, VAD_FRAME_MS, VAD_FRAME_SAMPLES},
    testutil::wer::{alignment_diff, word_error_rate},
};

const FIXTURES_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures");
const THREADS: usize = 4;
/// Generous: a cold model load plus `finish` on a busy machine.
const MODEL_WAIT: Duration = Duration::from_secs(120);
/// Frames quieter than this count as silence for the simulated voice gate.
const SILENCE_RMS: f32 = 0.005;

/// The checksum the embedded manifest pins for the installed file of `id`.
fn manifest_sha256(id: &str) -> Option<String> {
    let dir = tempfile::tempdir().expect("a model directory");
    let manager = ModelManager::new(dir.path()).expect("the embedded manifest loads");
    let models = &manager.manifest().models;
    let entry = models.iter().find(|model| model.id == id);
    entry.and_then(|model| model.unpacked_sha256.clone())
}

/// The files named by the environment, verified like an installed pack: with
/// the checksums of the embedded manifest, not ones written down here.
fn model_files() -> TinyFiles {
    TinyFiles {
        asr_sha256: manifest_sha256("en-es-it-pt"),
        vad_sha256: manifest_sha256("silero-vad"),
        asr: PathBuf::from(
            env::var("WHISPERSPREE_TEST_TINYASR")
                .expect("set WHISPERSPREE_TEST_TINYASR to a local en-es-it-pt.tzf path"),
        ),
        vad: PathBuf::from(
            env::var("WHISPERSPREE_TEST_SILERO")
                .expect("set WHISPERSPREE_TEST_SILERO to a local silero_vad.onnx path"),
        ),
    }
}

fn config(language: &str) -> AsrConfig {
    let mut cfg = AsrConfig::local("en-es-it-pt");
    cfg.language = Some(language.to_owned());
    cfg
}

async fn started(language: &str) -> (TinyAsrEngine, mpsc::Receiver<AsrEvent>) {
    let mut engine = TinyAsrEngine::new(RealBackend::default(), model_files(), THREADS);
    let (tx, rx) = mpsc::channel(4_096);
    tokio::time::timeout(MODEL_WAIT, engine.start(config(language), tx))
        .await
        .expect("the model loads within two minutes")
        .expect("the supplied model files must load");
    (engine, rx)
}

async fn finalized(engine: &mut TinyAsrEngine) -> FinalTranscript {
    tokio::time::timeout(MODEL_WAIT, engine.finalize())
        .await
        .expect("finalize completes within two minutes")
        .expect("finalize succeeds")
}

/// Feeds 30 ms frames the way the session pump does.
fn feed_in_frames(engine: &mut TinyAsrEngine, samples: &[f32]) {
    for frame in samples.chunks(VAD_FRAME_SAMPLES) {
        engine.feed(frame).expect("feed accepts a frame");
    }
}

/// What the session pump does with a voice gate in front of the recognizer:
/// silence before speech is dropped except the three frames before the onset,
/// short pauses are fed, and a pause of the endpoint length is replaced by one
/// `endpoint_silence` call. Returns how many endpoints were reported.
fn feed_through_gate(engine: &mut TinyAsrEngine, samples: &[f32]) -> usize {
    let endpoint_frames = ENDPOINT_SILENCE_MS.div_ceil(VAD_FRAME_MS) as usize;
    let mut endpoints = 0;
    let mut in_speech = false;
    let mut pre_speech: VecDeque<&[f32]> = VecDeque::new();
    let mut held: Vec<&[f32]> = Vec::new();
    for frame in samples.chunks(VAD_FRAME_SAMPLES) {
        let energy = frame.iter().map(|sample| sample * sample).sum::<f32>() / frame.len() as f32;
        let silent = energy.sqrt() < SILENCE_RMS;
        match (in_speech, silent) {
            (false, true) => {
                if pre_speech.len() == 3 {
                    pre_speech.pop_front();
                }
                pre_speech.push_back(frame);
            }
            (false, false) => {
                for buffered in pre_speech.drain(..) {
                    engine.feed(buffered).expect("feed accepts a frame");
                }
                engine.feed(frame).expect("feed accepts a frame");
                in_speech = true;
            }
            (true, false) => {
                for buffered in held.drain(..) {
                    engine.feed(buffered).expect("feed accepts a frame");
                }
                engine.feed(frame).expect("feed accepts a frame");
            }
            (true, true) => {
                held.push(frame);
                if held.len() >= endpoint_frames {
                    held.clear();
                    engine
                        .endpoint_silence(ENDPOINT_SILENCE_MS)
                        .expect("endpoint silence is accepted");
                    endpoints += 1;
                    in_speech = false;
                }
            }
        }
    }
    endpoints
}

fn assert_wer(fixture: &str, hypothesis: &str, threshold: f64) {
    let reference = fs::read_to_string(fixture_path(fixture, "txt"))
        .expect("fixture reference transcript must be committed");
    let wer = word_error_rate(&reference, hypothesis);
    assert!(
        wer <= threshold,
        "{fixture}: WER {wer:.3} exceeds {threshold:.3}\nreference: {reference}\nhypothesis: {hypothesis}\nalignment:\n{}",
        alignment_diff(&reference, hypothesis),
    );
}

#[tokio::test]
#[ignore = "requires WHISPERSPREE_TEST_TINYASR and WHISPERSPREE_TEST_SILERO"]
async fn tinyasr_golden_english_streams_partials_and_meets_the_wer_threshold() {
    let audio = read_pcm16_mono_16khz_wav(&fixture_path("f1_short", "wav"));
    let (mut engine, mut events) = started("en").await;

    feed_in_frames(&mut engine, &audio);
    // Before finalize is even asked for: the preview streams while audio flows.
    let partial = tokio::time::timeout(MODEL_WAIT, async {
        loop {
            match events.recv().await {
                Some(AsrEvent::Partial { text }) if !text.trim().is_empty() => break text,
                Some(_) => {}
                None => panic!("the event channel closed before any partial"),
            }
        }
    })
    .await
    .expect("at least one partial arrives before the final transcript");
    let transcript = finalized(&mut engine).await;

    assert!(!partial.trim().is_empty());
    assert_wer("f1_short", &transcript.text, 0.15);
    assert_eq!(transcript.language.as_deref(), Some("en"));
    assert!(
        !transcript.words.is_empty(),
        "the final transcript carries word timings"
    );
}

#[tokio::test]
#[ignore = "requires WHISPERSPREE_TEST_TINYASR and WHISPERSPREE_TEST_SILERO"]
async fn tinyasr_golden_spanish_meets_the_wer_threshold() {
    let audio = read_pcm16_mono_16khz_wav(&fixture_path("f3_es", "wav"));
    let (mut engine, _events) = started("es").await;

    feed_in_frames(&mut engine, &audio);
    let transcript = finalized(&mut engine).await;

    assert_wer("f3_es", &transcript.text, 0.25);
    assert_eq!(transcript.language.as_deref(), Some("es"));
}

#[tokio::test]
#[ignore = "requires WHISPERSPREE_TEST_TINYASR and WHISPERSPREE_TEST_SILERO"]
async fn tinyasr_golden_voice_gated_audio_keeps_its_words() {
    // The microphone stays open after the last word; the gate drops that
    // silence and reports an endpoint instead of feeding it.
    let mut audio = read_pcm16_mono_16khz_wav(&fixture_path("f1_short", "wav"));
    audio.resize(audio.len() + 2 * 16_000, 0.0);
    let (mut engine, _events) = started("en").await;

    let endpoints = feed_through_gate(&mut engine, &audio);
    let transcript = finalized(&mut engine).await;

    assert!(
        endpoints >= 1,
        "the simulated gate must replace at least one silence"
    );
    assert_wer("f1_short", &transcript.text, 0.15);
}

#[tokio::test]
#[ignore = "requires WHISPERSPREE_TEST_TINYASR and WHISPERSPREE_TEST_SILERO"]
async fn tinyasr_golden_language_outside_the_pack_fails_at_start() {
    let mut engine = TinyAsrEngine::new(RealBackend::default(), model_files(), THREADS);
    let (tx, _events) = mpsc::channel(16);

    let error = tokio::time::timeout(MODEL_WAIT, engine.start(config("fr"), tx))
        .await
        .expect("start answers within two minutes")
        .expect_err("French is not in the en-es-it-pt pack");

    assert_eq!(error.code(), "ASR-NOMODEL", "{error:?}");
}

fn fixture_path(name: &str, extension: &str) -> String {
    format!("{FIXTURES_DIR}/{name}.{extension}")
}

/// Reads PCM16 mono 16 kHz and skips chunks it does not know (`FLLR`, `LIST`).
fn read_pcm16_mono_16khz_wav(path: &str) -> Vec<f32> {
    let bytes = fs::read(path).expect("fixture WAV must be committed");
    assert!(bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE");

    let mut cursor = 12;
    let mut format = None;
    let mut data = None;
    while cursor + 8 <= bytes.len() {
        let id = &bytes[cursor..cursor + 4];
        let length = u32::from_le_bytes(bytes[cursor + 4..cursor + 8].try_into().unwrap()) as usize;
        cursor += 8;
        let end = cursor + length;
        assert!(end <= bytes.len(), "fixture WAV contains a truncated chunk");
        match id {
            b"fmt " => format = Some(&bytes[cursor..end]),
            b"data" => data = Some(&bytes[cursor..end]),
            _ => {}
        }
        cursor = end + length % 2;
    }

    let format = format.expect("fixture WAV must include a fmt chunk");
    assert!(format.len() >= 16, "fixture WAV fmt chunk is too short");
    let field = |at: usize| u16::from_le_bytes(format[at..at + 2].try_into().unwrap());
    assert_eq!(field(0), 1, "fixture WAV must be PCM");
    assert_eq!(field(2), 1, "fixture WAV must be mono");
    assert_eq!(
        u32::from_le_bytes(format[4..8].try_into().unwrap()),
        16_000,
        "fixture WAV must be 16 kHz"
    );
    assert_eq!(field(14), 16, "fixture WAV must be 16-bit");

    data.expect("fixture WAV must include a data chunk")
        .chunks_exact(2)
        .map(|sample| i16::from_le_bytes(sample.try_into().unwrap()) as f32 / i16::MAX as f32)
        .collect()
}
