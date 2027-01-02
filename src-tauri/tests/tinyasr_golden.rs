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

use std::{
    collections::VecDeque,
    env, fs,
    path::PathBuf,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use tokio::sync::mpsc;
use whisperspree_lib::{
    asr::{
        model_manager::ModelManager,
        tinyasr::{RealBackend, TinyAsrEngine, TinyBackend, TinyFiles},
        AsrConfig, AsrEvent, FinalTranscript, SpeechRecognizer,
    },
    audio::vad::{ENDPOINT_SILENCE_MS, VAD_FRAME_MS, VAD_FRAME_SAMPLES},
    error::Error,
    pipeline::session_pump::{local_vad_gate, SessionPump},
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

// ---------------------------------------------------------------------------
// EC-1.1: a recognizer that takes over hears the retained utterance in one
// burst. The production pump and voice gate decide what is retained and where
// the pauses were; the real model must then find the words of the ungated run.
// ---------------------------------------------------------------------------

/// What the pump feeds while the cloud engine would be listening, then the
/// real engine for the replay.
enum Listener {
    Cloud { endpoints: usize },
    Tiny(TinyAsrEngine),
}

#[async_trait]
impl SpeechRecognizer for Listener {
    async fn start(&mut self, _: AsrConfig, _: mpsc::Sender<AsrEvent>) -> Result<(), Error> {
        Ok(())
    }
    fn feed(&mut self, samples: &[f32]) -> Result<(), Error> {
        match self {
            Self::Cloud { .. } => Ok(()),
            Self::Tiny(engine) => engine.feed(samples),
        }
    }
    fn endpoint_silence(&mut self, silence_ms: u32) -> Result<(), Error> {
        match self {
            Self::Cloud { endpoints } => {
                *endpoints += 1;
                Ok(())
            }
            Self::Tiny(engine) => engine.endpoint_silence(silence_ms),
        }
    }
    async fn finalize(&mut self) -> Result<FinalTranscript, Error> {
        match self {
            Self::Cloud { .. } => Err(Error::NetStream("lost".into())),
            Self::Tiny(engine) => engine.finalize().await,
        }
    }
    async fn abort(&mut self) {}
}

/// A dictation of three sentences with a pause after each: the fixtures in
/// `parts`, each followed by 1.2 s of silence. Returns it with its reference.
fn dictation(parts: &[&str]) -> (Vec<f32>, String) {
    let mut audio = Vec::new();
    let mut reference = Vec::new();
    for part in parts {
        audio.extend(read_pcm16_mono_16khz_wav(&fixture_path(part, "wav")));
        audio.resize(audio.len() + 16_000 * 12 / 10, 0.0);
        let text = fs::read_to_string(fixture_path(part, "txt"))
            .expect("fixture reference transcript must be committed");
        reference.push(text.trim().to_owned());
    }
    (audio, reference.join(" "))
}

#[tokio::test]
#[ignore = "requires WHISPERSPREE_TEST_TINYASR and WHISPERSPREE_TEST_SILERO"]
async fn tinyasr_golden_a_replayed_utterance_keeps_the_words_of_the_live_run() {
    let (audio, reference) = dictation(&["f1_short", "f2_long", "f1_short"]);
    let wer_of = |hypothesis: &str| word_error_rate(&reference, hypothesis);

    // The ungated run: every sample, in frames.
    let (mut engine, _events) = started("en").await;
    feed_in_frames(&mut engine, &audio);
    let ungated = finalized(&mut engine).await;

    // The pump gates the audio for a recognizer that is then lost.
    let mut pump = SessionPump::new(Listener::Cloud { endpoints: 0 }, local_vad_gate());
    let (tx, _rx) = mpsc::channel(16);
    pump.start(config("en"), tx).await.unwrap();
    pump.push_samples(&audio).unwrap();
    let Listener::Cloud { endpoints } = *pump.recognizer_mut() else {
        unreachable!("the cloud stand-in is still the recognizer");
    };
    let retained = pump.utterance_samples().len();

    // The replay: one burst, pauses in place.
    let (engine, _events) = started("en").await;
    *pump.recognizer_mut() = Listener::Tiny(engine);
    pump.replay_utterance().unwrap();
    let replayed = tokio::time::timeout(MODEL_WAIT, pump.recognizer_mut().finalize())
        .await
        .expect("finalize completes within two minutes")
        .expect("finalize succeeds");

    // For comparison only: the same retained speech without its pauses.
    let (mut engine, _events) = started("en").await;
    engine.feed(pump.utterance_samples()).unwrap();
    let butted = finalized(&mut engine).await;

    let (live, replay, without) = (
        wer_of(&ungated.text),
        wer_of(&replayed.text),
        wer_of(&butted.text),
    );
    assert!(
        endpoints >= 3,
        "the gate must drop the pause after every sentence, got {endpoints} endpoint(s)"
    );
    println!(
        "three sentences: {} samples, {retained} retained, {endpoints} endpoint(s); WER ungated {live:.3}, \
         replayed with pauses {replay:.3}, replayed without {without:.3}",
        audio.len()
    );
    assert!(
        replay <= 0.30,
        "replayed WER {replay:.3}\nungated:  {}\nreplayed: {}",
        ungated.text,
        replayed.text
    );
    assert!(
        replay - live <= 0.10,
        "the replay lost words: WER {replay:.3} against {live:.3} ungated\nungated:  {}\nreplayed: {}",
        ungated.text,
        replayed.text
    );
}

// ---------------------------------------------------------------------------
// The installed files are verified and loaded once, ahead of the first
// dictation. These print what that costs; run with `--nocapture`.
// ---------------------------------------------------------------------------

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

#[tokio::test]
#[ignore = "requires WHISPERSPREE_TEST_TINYASR and WHISPERSPREE_TEST_SILERO"]
async fn tinyasr_golden_the_warm_up_verifies_the_real_files_and_the_first_start_is_served_from_it()
{
    let files = model_files();

    // What the verification alone costs: read both files and hash them.
    let started_at = Instant::now();
    let (asr, vad) = (fs::read(&files.asr).unwrap(), fs::read(&files.vad).unwrap());
    let read = started_at.elapsed();
    let (asr_sha256, vad_sha256) = (sha256_hex(&asr), sha256_hex(&vad));
    let hashed = started_at.elapsed() - read;
    assert_eq!(
        Some(asr_sha256),
        files.asr_sha256,
        "the pack is the pinned one"
    );
    assert_eq!(
        Some(vad_sha256),
        files.vad_sha256,
        "the VAD is the pinned one"
    );

    let mut root = RealBackend::default();
    let started_at = Instant::now();
    root.warm(&files, THREADS).expect("the real files warm up");
    let warm = started_at.elapsed();

    let mut engine = TinyAsrEngine::new(root.sharing_models(), files.clone(), THREADS);
    let (tx, _events) = mpsc::channel(4_096);
    let started_at = Instant::now();
    tokio::time::timeout(MODEL_WAIT, engine.start(config("en"), tx))
        .await
        .expect("start answers")
        .expect("start succeeds");
    let first_start = started_at.elapsed();
    println!(
        "verify: read {} bytes in {read:?}, sha-256 in {hashed:?}; warm-up (read, verify, parse) \
         {warm:?}; first session start after it {first_start:?}",
        asr.len() + vad.len()
    );
    assert!(
        first_start < warm,
        "the start after a warm-up loads nothing: {first_start:?} against {warm:?}"
    );

    let audio = read_pcm16_mono_16khz_wav(&fixture_path("f1_short", "wav"));
    feed_in_frames(&mut engine, &audio);
    let transcript = finalized(&mut engine).await;
    assert_wer("f1_short", &transcript.text, 0.15);
}

/// A damaged download or a file cut short, with the checksum of exactly those
/// bytes so that the check passes and the model library has to refuse them.
#[tokio::test]
#[ignore = "requires WHISPERSPREE_TEST_TINYASR and WHISPERSPREE_TEST_SILERO"]
async fn tinyasr_golden_a_cut_or_damaged_real_pack_is_a_load_failure_and_never_a_panic() {
    let real = model_files();
    let (asr, vad) = (fs::read(&real.asr).unwrap(), fs::read(&real.vad).unwrap());
    let damaged_in_the_middle = |bytes: &[u8]| {
        let mut bytes = bytes.to_vec();
        let middle = bytes.len() / 2;
        for byte in &mut bytes[middle..middle + 4_096] {
            *byte = !*byte;
        }
        bytes
    };
    let damaged_header = |bytes: &[u8]| {
        let mut bytes = bytes.to_vec();
        for byte in &mut bytes[8..64] {
            *byte = 0xff;
        }
        bytes
    };
    let cases: Vec<(&str, Vec<u8>, Vec<u8>)> = vec![
        ("pack cut to 4 KiB", asr[..4_096].to_vec(), vad.clone()),
        ("pack cut to 64 KiB", asr[..65_536].to_vec(), vad.clone()),
        (
            "pack cut in half",
            asr[..asr.len() / 2].to_vec(),
            vad.clone(),
        ),
        (
            "pack without its last byte",
            asr[..asr.len() - 1].to_vec(),
            vad.clone(),
        ),
        (
            "pack with a damaged header",
            damaged_header(&asr),
            vad.clone(),
        ),
        ("VAD cut to 4 KiB", asr.clone(), vad[..4_096].to_vec()),
        (
            "VAD cut in half",
            asr.clone(),
            vad[..vad.len() / 2].to_vec(),
        ),
        (
            "VAD with a damaged header",
            asr.clone(),
            damaged_header(&vad),
        ),
        (
            "VAD that is the pack",
            asr.clone(),
            asr[..vad.len()].to_vec(),
        ),
    ];
    for (case, asr, vad) in &cases {
        let outcome = load_on_a_thread(asr, vad);
        println!("{case}: {outcome:?}");
        let error = outcome
            .unwrap_or_else(|| panic!("{case}: the model library panicked or hung"))
            .expect_err(case);
        assert_eq!(error.code(), "ASR-LOAD", "{case}: {error:?}");
    }

    // Damage inside the weights is not something the library can see: it is
    // the checksum that refuses such a file. Shown here, not asserted.
    let weights = load_on_a_thread(&damaged_in_the_middle(&asr), &vad);
    println!("pack with damaged weights and a matching checksum: {weights:?}");
    assert!(weights.is_some(), "the model library panicked or hung");
}

/// Loads `asr` and `vad` as installed files with matching checksums. `None`
/// when the loading thread panicked or did not answer in two minutes.
fn load_on_a_thread(asr: &[u8], vad: &[u8]) -> Option<Result<(), Error>> {
    let dir = tempfile::tempdir().unwrap();
    let files = TinyFiles {
        asr: dir.path().join("en-es-it-pt.tzf"),
        vad: dir.path().join("silero_vad.onnx"),
        asr_sha256: Some(sha256_hex(asr)),
        vad_sha256: Some(sha256_hex(vad)),
    };
    fs::write(&files.asr, asr).unwrap();
    fs::write(&files.vad, vad).unwrap();
    let (done, outcome) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut backend = RealBackend::default();
        let _ = done.send(backend.warm(&files, 1));
    });
    outcome.recv_timeout(MODEL_WAIT).ok()
}
