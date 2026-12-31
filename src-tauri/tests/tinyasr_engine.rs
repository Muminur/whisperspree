//! T3.19 red tests for the tinyasr engine adapter (§9.3 recognizer boundary).
//!
//! Contract the implementation must satisfy, in `whisperspree_lib::asr::tinyasr`:
//!
//! ```ignore
//! pub trait TinyBackend: Send + 'static {
//!     /// Loads the model files and opens one session; returns the language code in use.
//!     fn open(&mut self, files: &TinyFiles, lang: &str, threads: usize) -> Result<String, Error>;
//!     fn push(&mut self, pcm: &[f32]) -> Result<Vec<TinyEvent>, Error>;
//!     fn finish(&mut self) -> Result<Vec<TinyEvent>, Error>;
//!     fn close(&mut self);
//! }
//! pub enum TinyEvent {
//!     Commit(Vec<TinyWord>),
//!     Replace(Vec<TinyWord>),
//!     Partial { open: Vec<TinyWord>, tail: Vec<TinyWord> },
//! }
//! pub struct TinyWord { pub text: String, pub start_s: f32, pub end_s: f32, pub join: bool }
//! pub struct TinyFiles {
//!     pub asr: PathBuf,
//!     pub vad: PathBuf,
//!     /// SHA-256 the installed files must have; the real backend refuses to
//!     /// load a file without one.
//!     pub asr_sha256: Option<String>,
//!     pub vad_sha256: Option<String>,
//! }
//! pub struct TinyAsrEngine { .. } // not generic over the backend
//! impl TinyAsrEngine {
//!     pub fn new(backend: impl TinyBackend, files: TinyFiles, threads: usize) -> Self;
//! }
//! impl SpeechRecognizer for TinyAsrEngine { .. }
//! ```
//!
//! `new` neither loads a model nor needs a Tokio runtime; `start` does the load
//! through `TinyBackend::open`. The backend is only ever called from the
//! engine's worker thread. No test here needs `TinyEvent`/`TinyWord` to derive
//! anything.
//!
//! Timing discipline: the suite runs on a slow shared runner under coverage.
//! Every positive wait uses a 10 s deadline, nothing depends on a short wait,
//! and absence is proved after a synchronisation point instead of by sleeping.

use std::{
    future::Future,
    io::Write,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use tokio::sync::mpsc;
use whisperspree_lib::{
    asr::{
        tinyasr::{
            RealBackend, TinyAsrEngine, TinyBackend, TinyEvent, TinyFiles, TinyLimits, TinyWord,
        },
        AsrConfig, AsrEvent, SpeechRecognizer,
    },
    error::Error,
    ipc::events::WordTiming,
};

const WAIT: Duration = Duration::from_secs(10);
const SAMPLES_PER_MS: usize = 16;
/// 30 ms: the frame size the session pump feeds.
const FRAME: usize = 30 * SAMPLES_PER_MS;
/// 320 ms: the largest slice the worker may hand to the backend.
const MAX_SLICE: usize = 320 * SAMPLES_PER_MS;
const PACK_LANGUAGES: [&str; 4] = ["en", "es", "it", "pt"];
const CORRUPT: &[u8] = b"corrupt";
const THREADS: usize = 3;

#[derive(Debug, Clone, PartialEq)]
enum Call {
    Open {
        asr: PathBuf,
        vad: PathBuf,
        lang: String,
        threads: usize,
    },
    Push {
        len: usize,
        all_zeros: bool,
    },
    Finish,
    Close,
}

/// Events the fake returns. Push events are keyed by the number of samples the
/// session has received, so the tests do not depend on how the worker slices
/// or coalesces audio.
#[derive(Default)]
struct Script {
    /// Sessions opened so far; the current session is this number.
    session: usize,
    session_samples: usize,
    /// (session, samples received, events).
    on_samples: Vec<(usize, usize, Vec<TinyEvent>)>,
    /// (session, events) returned by `finish`.
    on_finish: Vec<(usize, Vec<TinyEvent>)>,
}

#[derive(Default)]
struct Shared {
    calls: Mutex<Vec<Call>>,
    /// What every `open` was given, checksums included.
    opened_files: Mutex<Vec<TinyFiles>>,
    pushed: Mutex<Vec<f32>>,
    script: Mutex<Script>,
    /// The code `open` reports; `None` echoes the requested language.
    reported_language: Mutex<Option<String>>,
    /// While true every `push` waits before returning.
    hold_pushes: Mutex<bool>,
    hold_changed: Condvar,
    pushes_entered: Mutex<usize>,
    push_entered: Condvar,
    /// While true every `finish` waits before returning.
    hold_finishes: Mutex<bool>,
    finish_hold_changed: Condvar,
    finishes_entered: Mutex<usize>,
    finish_entered: Condvar,
    /// The backend call that panics, as a broken model library would.
    panics_in: Mutex<Option<&'static str>>,
    /// The backend call that returns an error instead of events.
    fails_in: Mutex<Option<&'static str>>,
}

/// In-memory `TinyBackend` that behaves like the real one at its edges: a
/// missing file or a language outside the pack is `AsrNoModel`, an unreadable
/// model is `AsrLoad`.
#[derive(Clone, Default)]
struct Fake(Arc<Shared>);

impl Fake {
    fn calls(&self) -> Vec<Call> {
        self.0.calls.lock().unwrap().clone()
    }

    fn pushed(&self) -> Vec<f32> {
        self.0.pushed.lock().unwrap().clone()
    }

    /// Lengths of the slices pushed, per opened session.
    fn pushes_by_session(&self) -> Vec<Vec<usize>> {
        let mut sessions: Vec<Vec<usize>> = Vec::new();
        for call in self.calls() {
            match call {
                Call::Open { .. } => sessions.push(Vec::new()),
                Call::Push { len, .. } => sessions
                    .last_mut()
                    .expect("audio reached the backend before any open")
                    .push(len),
                Call::Finish | Call::Close => {}
            }
        }
        sessions
    }

    fn opened_languages(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Open { lang, .. } => Some(lang),
                _ => None,
            })
            .collect()
    }

    /// Once `session` has received `samples` samples, `push` returns `events`.
    fn after_samples(&self, session: usize, samples: usize, events: Vec<TinyEvent>) {
        let mut script = self.0.script.lock().unwrap();
        script.on_samples.push((session, samples, events));
    }

    fn on_finish(&self, session: usize, events: Vec<TinyEvent>) {
        let mut script = self.0.script.lock().unwrap();
        script.on_finish.push((session, events));
    }

    fn report_language(&self, code: &str) {
        *self.0.reported_language.lock().unwrap() = Some(code.to_owned());
    }

    /// Makes every `push` wait until the returned guard is dropped or released.
    fn hold_pushes(&self) -> Hold {
        *self.0.hold_pushes.lock().unwrap() = true;
        Hold(self.clone())
    }

    fn release_pushes(&self) {
        *self.0.hold_pushes.lock().unwrap() = false;
        self.0.hold_changed.notify_all();
        *self.0.hold_finishes.lock().unwrap() = false;
        self.0.finish_hold_changed.notify_all();
    }

    /// Makes every `finish` wait until the returned guard is dropped or released.
    fn hold_finishes(&self) -> Hold {
        *self.0.hold_finishes.lock().unwrap() = true;
        Hold(self.clone())
    }

    fn wait_for_finishes_entered(&self, count: usize) {
        let deadline = Instant::now() + WAIT;
        let mut entered = self.0.finishes_entered.lock().unwrap();
        while *entered < count {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "the worker called finish {} time(s) in 10 s, expected {count}",
                *entered
            );
            entered = self.0.finish_entered.wait_timeout(entered, left).unwrap().0;
        }
    }

    /// From now on the named backend call (`open`, `push` or `finish`) panics.
    fn panic_in(&self, call: &'static str) {
        *self.0.panics_in.lock().unwrap() = Some(call);
    }

    /// From now on the named backend call (`push` or `finish`) reports that the
    /// model is gone, as the real backend does when its model thread died.
    fn fail_in(&self, call: &'static str) {
        *self.0.fails_in.lock().unwrap() = Some(call);
    }

    fn stop_failing(&self) {
        *self.0.fails_in.lock().unwrap() = None;
    }

    fn fail_if_scripted(&self, call: &'static str) -> Result<(), Error> {
        let scripted = *self.0.fails_in.lock().unwrap();
        if scripted == Some(call) {
            return Err(Error::AsrLoad(format!("fake: the model died in {call}")));
        }
        Ok(())
    }

    /// Panics without holding a lock, so the test's own view stays readable.
    fn panic_if_scripted(&self, call: &'static str) {
        let scripted = *self.0.panics_in.lock().unwrap();
        if scripted == Some(call) {
            panic!("fake: the model library panicked in {call}");
        }
    }

    /// True once the worker thread has dropped its backend, which it does
    /// only when it ends: `handles` is how many clones the test itself holds.
    fn worker_ended(&self, handles: usize) -> bool {
        Arc::strong_count(&self.0) == handles
    }

    fn wait_for_pushes_entered(&self, count: usize) {
        let deadline = Instant::now() + WAIT;
        let mut entered = self.0.pushes_entered.lock().unwrap();
        while *entered < count {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "the worker called push {} time(s) in 10 s, expected {count}",
                *entered
            );
            entered = self.0.push_entered.wait_timeout(entered, left).unwrap().0;
        }
    }
}

/// Releases held pushes when a test ends, also when it fails, so a worker
/// thread is never left waiting.
struct Hold(Fake);

impl Hold {
    fn release(self) {}
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.release_pushes();
    }
}

impl TinyBackend for Fake {
    fn open(&mut self, files: &TinyFiles, lang: &str, threads: usize) -> Result<String, Error> {
        let (asr, vad) = (files.asr.as_path(), files.vad.as_path());
        self.0.opened_files.lock().unwrap().push(files.clone());
        self.0.calls.lock().unwrap().push(Call::Open {
            asr: asr.to_path_buf(),
            vad: vad.to_path_buf(),
            lang: lang.to_owned(),
            threads,
        });
        self.panic_if_scripted("open");
        let (Ok(asr_bytes), Ok(_vad_bytes)) = (std::fs::read(asr), std::fs::read(vad)) else {
            return Err(Error::AsrNoModel("fake: model file is missing".into()));
        };
        if asr_bytes == CORRUPT {
            return Err(Error::AsrLoad("fake: model file is corrupt".into()));
        }
        if !PACK_LANGUAGES.contains(&lang) {
            return Err(Error::AsrNoModel(
                "fake: language is not in the pack".into(),
            ));
        }
        let mut script = self.0.script.lock().unwrap();
        script.session += 1;
        script.session_samples = 0;
        let reported = self.0.reported_language.lock().unwrap().clone();
        Ok(reported.unwrap_or_else(|| lang.to_owned()))
    }

    fn push(&mut self, pcm: &[f32]) -> Result<Vec<TinyEvent>, Error> {
        self.0.calls.lock().unwrap().push(Call::Push {
            len: pcm.len(),
            all_zeros: pcm.iter().all(|sample| *sample == 0.0),
        });
        self.0.pushed.lock().unwrap().extend_from_slice(pcm);
        *self.0.pushes_entered.lock().unwrap() += 1;
        self.0.push_entered.notify_all();
        self.panic_if_scripted("push");
        self.fail_if_scripted("push")?;

        let mut held = self.0.hold_pushes.lock().unwrap();
        while *held {
            held = self.0.hold_changed.wait(held).unwrap();
        }
        drop(held);

        let mut script = self.0.script.lock().unwrap();
        script.session_samples += pcm.len();
        let (session, received) = (script.session, script.session_samples);
        let mut events = Vec::new();
        let mut index = 0;
        while index < script.on_samples.len() {
            let (for_session, at, _) = &script.on_samples[index];
            if *for_session == session && *at <= received {
                events.extend(script.on_samples.remove(index).2);
            } else {
                index += 1;
            }
        }
        Ok(events)
    }

    fn finish(&mut self) -> Result<Vec<TinyEvent>, Error> {
        self.0.calls.lock().unwrap().push(Call::Finish);
        *self.0.finishes_entered.lock().unwrap() += 1;
        self.0.finish_entered.notify_all();
        self.panic_if_scripted("finish");
        self.fail_if_scripted("finish")?;
        let mut held = self.0.hold_finishes.lock().unwrap();
        while *held {
            held = self.0.finish_hold_changed.wait(held).unwrap();
        }
        drop(held);

        let mut script = self.0.script.lock().unwrap();
        let session = script.session;
        let mut events = Vec::new();
        let mut index = 0;
        while index < script.on_finish.len() {
            if script.on_finish[index].0 == session {
                events.extend(script.on_finish.remove(index).1);
            } else {
                index += 1;
            }
        }
        Ok(events)
    }

    fn close(&mut self) {
        self.0.calls.lock().unwrap().push(Call::Close);
    }
}

fn word(text: &str, start_s: f32, end_s: f32) -> TinyWord {
    TinyWord {
        text: text.to_owned(),
        start_s,
        end_s,
        join: false,
    }
}

fn joined(text: &str, start_s: f32, end_s: f32) -> TinyWord {
    TinyWord {
        join: true,
        ..word(text, start_s, end_s)
    }
}

/// Words spaced 250 ms apart starting at `first_s`.
fn words(texts: &[&str], first_s: f32) -> Vec<TinyWord> {
    texts
        .iter()
        .enumerate()
        .map(|(index, text)| {
            let start = first_s + index as f32 * 0.25;
            word(text, start, start + 0.25)
        })
        .collect()
}

fn timing(w: &str, s: u32, e: u32) -> WordTiming {
    WordTiming {
        w: w.to_owned(),
        s,
        e,
    }
}

fn audio(samples: usize, value: f32) -> Vec<f32> {
    vec![value; samples]
}

fn config(language: Option<&str>) -> AsrConfig {
    let mut cfg = AsrConfig::local("en-es-it-pt");
    cfg.language = language.map(str::to_owned);
    cfg
}

/// Real files in a tempdir: the engine or the backend may check that they exist.
struct Installed {
    dir: tempfile::TempDir,
}

impl Installed {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("en-es-it-pt.tzf"), b"fake pack").unwrap();
        std::fs::write(dir.path().join("silero_vad.onnx"), b"fake vad").unwrap();
        Self { dir }
    }

    fn files(&self) -> TinyFiles {
        TinyFiles {
            asr: self.dir.path().join("en-es-it-pt.tzf"),
            vad: self.dir.path().join("silero_vad.onnx"),
            asr_sha256: Some("the pack's checksum".into()),
            vad_sha256: Some("the VAD's checksum".into()),
        }
    }
}

async fn within<F: Future>(what: &str, future: F) -> F::Output {
    tokio::time::timeout(WAIT, future)
        .await
        .unwrap_or_else(|_| panic!("{what} did not complete within 10 s"))
}

/// A started English session over a fresh fake.
async fn started() -> (TinyAsrEngine, Fake, mpsc::Receiver<AsrEvent>, Installed) {
    let installed = Installed::new();
    let fake = Fake::default();
    let mut engine = TinyAsrEngine::new(fake.clone(), installed.files(), THREADS);
    let (tx, rx) = mpsc::channel(256);
    within("start", engine.start(config(Some("en")), tx))
        .await
        .expect("start over installed files");
    (engine, fake, rx, installed)
}

/// `P:<text>` for a partial and `S:<text>` for a segment. An empty partial only
/// clears the preview and is not part of the contract, so it is skipped.
fn label(event: AsrEvent) -> Option<String> {
    match event {
        AsrEvent::Partial { text } if text.is_empty() => None,
        AsrEvent::Partial { text } => Some(format!("P:{text}")),
        AsrEvent::Segment { text, .. } => Some(format!("S:{text}")),
        AsrEvent::LanguageDetected { .. } => None,
        AsrEvent::Error { error } => panic!("unexpected recognizer error: {error:?}"),
    }
}

/// Receives until `count` labelled events arrived.
async fn labels(rx: &mut mpsc::Receiver<AsrEvent>, count: usize) -> Vec<String> {
    let mut seen = Vec::new();
    while seen.len() < count {
        let event = within("the next recognizer event", rx.recv())
            .await
            .unwrap_or_else(|| panic!("event channel closed after {seen:?}"));
        seen.extend(label(event));
    }
    seen
}

/// Receives until `count` segments arrived and returns them with their words.
async fn segments(
    rx: &mut mpsc::Receiver<AsrEvent>,
    count: usize,
) -> Vec<(String, Vec<WordTiming>)> {
    let mut seen = Vec::new();
    while seen.len() < count {
        let event = within("the next segment", rx.recv())
            .await
            .expect("event channel stays open during a session");
        if let AsrEvent::Segment { text, words } = event {
            seen.push((text, words));
        }
    }
    seen
}

/// Everything already delivered, without waiting.
fn delivered(rx: &mut mpsc::Receiver<AsrEvent>) -> Vec<String> {
    let mut seen = Vec::new();
    while let Ok(event) = rx.try_recv() {
        seen.extend(label(event));
    }
    seen
}

#[tokio::test]
async fn partials_carry_only_uncommitted_text() {
    let (mut engine, fake, mut rx, _installed) = started().await;
    fake.after_samples(
        1,
        FRAME,
        vec![TinyEvent::Partial {
            open: words(&["hello"], 0.0),
            tail: words(&["there"], 0.25),
        }],
    );
    fake.after_samples(
        1,
        2 * FRAME,
        vec![TinyEvent::Commit(words(&["hello", "there"], 0.0))],
    );
    fake.after_samples(
        1,
        3 * FRAME,
        vec![TinyEvent::Partial {
            open: words(&["general"], 0.5),
            tail: Vec::new(),
        }],
    );

    for _ in 0..3 {
        engine.feed(&audio(FRAME, 0.25)).unwrap();
    }

    assert_eq!(
        labels(&mut rx, 3).await,
        ["P:hello there", "S:hello there", "P:general"],
        "a partial is the open and tail words only, never the committed ones"
    );
    within("finalize", engine.finalize()).await.unwrap();
}

#[tokio::test]
async fn commits_become_segments_and_the_final_text_is_their_join() {
    let installed = Installed::new();
    let fake = Fake::default();
    // Not the default for "auto": the final language must be what `open` reported.
    fake.report_language("it");
    fake.after_samples(
        1,
        FRAME,
        vec![TinyEvent::Commit(words(&["alpha", "beta"], 0.25))],
    );
    fake.on_finish(1, vec![TinyEvent::Commit(words(&["gamma"], 1.5))]);
    let mut engine = TinyAsrEngine::new(fake.clone(), installed.files(), THREADS);
    let (tx, mut rx) = mpsc::channel(256);
    within("start", engine.start(config(None), tx))
        .await
        .unwrap();

    engine.feed(&audio(FRAME, 0.25)).unwrap();
    let transcript = within("finalize", engine.finalize()).await.unwrap();

    let first = vec![timing("alpha", 250, 500), timing("beta", 500, 750)];
    let last = vec![timing("gamma", 1_500, 1_750)];
    assert_eq!(
        segments(&mut rx, 2).await,
        [
            ("alpha beta".to_owned(), first.clone()),
            ("gamma".to_owned(), last.clone())
        ],
        "each commit is one segment with word timings in milliseconds"
    );
    assert_eq!(transcript.text, "alpha beta gamma");
    assert_eq!(transcript.words, [first, last].concat());
    assert_eq!(transcript.language.as_deref(), Some("it"));
}

#[tokio::test]
async fn joined_words_get_no_space() {
    let (mut engine, fake, mut rx, _installed) = started().await;
    fake.after_samples(
        1,
        FRAME,
        vec![TinyEvent::Partial {
            open: vec![word("don", 0.0, 0.25), joined("'t", 0.25, 0.5)],
            tail: vec![word("stop", 0.5, 0.75), joined(",", 0.75, 0.75)],
        }],
    );
    fake.after_samples(
        1,
        2 * FRAME,
        vec![TinyEvent::Commit(vec![
            word("don", 0.0, 0.25),
            joined("'t", 0.25, 0.5),
            word("stop", 0.5, 0.75),
            joined(",", 0.75, 0.75),
            word("please", 1.0, 1.25),
            joined(".", 1.25, 1.25),
        ])],
    );

    engine.feed(&audio(FRAME, 0.25)).unwrap();
    engine.feed(&audio(FRAME, 0.25)).unwrap();

    assert_eq!(
        labels(&mut rx, 2).await,
        ["P:don't stop,", "S:don't stop, please."]
    );
    let transcript = within("finalize", engine.finalize()).await.unwrap();
    assert_eq!(transcript.text, "don't stop, please.");
}

#[tokio::test]
async fn replace_swaps_the_committed_text() {
    let (mut engine, fake, _rx, _installed) = started().await;
    fake.after_samples(
        1,
        FRAME,
        vec![TinyEvent::Commit(words(&["one", "two"], 0.0))],
    );
    fake.after_samples(
        1,
        2 * FRAME,
        vec![TinyEvent::Replace(words(&["uno", "dos", "tres"], 0.0))],
    );
    fake.on_finish(1, vec![TinyEvent::Commit(words(&["four"], 1.0))]);

    engine.feed(&audio(FRAME, 0.25)).unwrap();
    engine.feed(&audio(FRAME, 0.25)).unwrap();
    let transcript = within("finalize", engine.finalize()).await.unwrap();

    assert_eq!(transcript.text, "uno dos tres four");
    assert_eq!(
        transcript.words,
        [
            timing("uno", 0, 250),
            timing("dos", 250, 500),
            timing("tres", 500, 750),
            timing("four", 1_000, 1_250),
        ]
    );
}

#[tokio::test]
async fn endpoint_silence_pushes_zeros() {
    let (mut engine, fake, _rx, _installed) = started().await;

    engine.feed(&audio(FRAME, 0.25)).unwrap();
    engine.endpoint_silence(700).unwrap();
    engine.feed(&audio(FRAME, 0.5)).unwrap();
    within("finalize", engine.finalize()).await.unwrap();

    let expected = [
        audio(FRAME, 0.25),
        audio(700 * SAMPLES_PER_MS, 0.0),
        audio(FRAME, 0.5),
    ]
    .concat();
    assert_eq!(
        fake.pushed(),
        expected,
        "700 ms of endpoint silence is 11 200 zero samples, between the audio around it"
    );
    let calls = fake.calls();
    let zero_samples: usize = calls
        .iter()
        .filter_map(|call| match call {
            Call::Push {
                len,
                all_zeros: true,
            } => Some(*len),
            _ => None,
        })
        .sum();
    assert_eq!(zero_samples, 700 * SAMPLES_PER_MS);
    let finish = calls.iter().position(|call| *call == Call::Finish);
    let last_push = calls
        .iter()
        .rposition(|call| matches!(call, Call::Push { .. }));
    assert!(
        finish > last_push,
        "finish comes after every push: {calls:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn feed_never_blocks_on_a_slow_backend() {
    let (mut engine, fake, _rx, _installed) = started().await;
    let hold = fake.hold_pushes();
    engine.feed(&audio(FRAME, 0.25)).unwrap();
    fake.wait_for_pushes_entered(1);

    // The backend is now stuck inside `push`. A session thread keeps feeding.
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut results = Vec::new();
        for _ in 0..100 {
            results.push(engine.feed(&audio(FRAME, 0.25)));
        }
        results.push(engine.endpoint_silence(700));
        let _ = done_tx.send((engine, results));
    });
    let (mut engine, results) = done_rx
        .recv_timeout(WAIT)
        .expect("feed and endpoint_silence return while the backend is busy");
    assert!(
        results.iter().all(Result::is_ok),
        "feeding a busy backend is not an error: {results:?}"
    );
    assert_eq!(
        fake.pushes_by_session(),
        [vec![FRAME]],
        "the backend is still inside its first push"
    );

    hold.release();
    within("finalize", engine.finalize()).await.unwrap();
    assert_eq!(
        fake.pushed().len(),
        101 * FRAME + 700 * SAMPLES_PER_MS,
        "audio fed while the backend was busy is queued, not dropped"
    );
}

#[tokio::test]
async fn a_long_replay_is_pushed_in_slices() {
    let (mut engine, fake, _rx, _installed) = started().await;
    // EC-1.1: a recognizer switch replays up to 30 s in one `feed`.
    let replay: Vec<f32> = (1..=30 * 16_000).map(|index| index as f32).collect();

    engine.feed(&replay).unwrap();
    within("finalize", engine.finalize()).await.unwrap();

    let slices = fake.pushes_by_session().remove(0);
    assert!(
        slices.iter().all(|len| (1..=MAX_SLICE).contains(len)),
        "every slice is at most 320 ms (5120 samples): {slices:?}"
    );
    assert!(
        fake.pushed() == replay,
        "all {} samples reach the backend once, in order (got {})",
        replay.len(),
        fake.pushed().len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_drops_late_events_and_the_next_start_is_clean() {
    let (mut engine, fake, mut old_rx, _installed) = started().await;
    fake.after_samples(1, FRAME, vec![TinyEvent::Commit(words(&["first"], 0.0))]);
    engine.feed(&audio(FRAME, 0.25)).unwrap();
    assert_eq!(labels(&mut old_rx, 1).await, ["S:first"]);

    // The backend sticks in the first slice of a 30 s replay; whatever that
    // push returns is produced after the abort.
    fake.after_samples(
        1,
        FRAME + 1,
        vec![
            TinyEvent::Commit(words(&["stale"], 1.0)),
            TinyEvent::Partial {
                open: words(&["stale"], 2.0),
                tail: Vec::new(),
            },
        ],
    );
    fake.on_finish(1, vec![TinyEvent::Commit(words(&["stale"], 3.0))]);
    let hold = fake.hold_pushes();
    engine.feed(&audio(30 * 16_000, 0.25)).unwrap();
    fake.wait_for_pushes_entered(2);

    let aborting = tokio::spawn(async move {
        engine.abort().await;
        engine
    });
    let mut engine = within("abort with the backend stuck in push", aborting)
        .await
        .unwrap();
    hold.release();

    fake.after_samples(2, FRAME, vec![TinyEvent::Commit(words(&["fresh"], 0.0))]);
    let (tx, mut new_rx) = mpsc::channel(256);
    within("the next start", engine.start(config(Some("en")), tx))
        .await
        .expect("start after abort");
    engine.feed(&audio(FRAME, 0.5)).unwrap();
    let transcript = within("finalize", engine.finalize()).await.unwrap();

    assert_eq!(transcript.text, "fresh");
    assert_eq!(transcript.words, [timing("fresh", 0, 250)]);
    assert_eq!(segments(&mut new_rx, 1).await[0].0, "fresh");
    assert_eq!(delivered(&mut new_rx), Vec::<String>::new());
    // The new session finalized, so the worker is past everything of the old one.
    assert_eq!(
        delivered(&mut old_rx),
        Vec::<String>::new(),
        "nothing produced after abort reaches the aborted session's channel"
    );
    let pushes = fake.pushes_by_session();
    assert_eq!(pushes.len(), 2, "one open per started session");
    assert!(
        pushes[0].iter().sum::<usize>() <= FRAME + MAX_SLICE,
        "the worker stops between slices once aborted, pushed {:?}",
        pushes[0]
    );
    assert_eq!(pushes[1].iter().sum::<usize>(), FRAME);
}

#[tokio::test]
async fn start_reports_load_failures_before_any_audio() {
    let installed = Installed::new();

    let corrupt = installed.files();
    std::fs::write(&corrupt.asr, CORRUPT).unwrap();
    let missing = TinyFiles {
        asr: installed.dir.path().join("absent.tzf"),
        ..installed.files()
    };
    let intact = Installed::new();
    let cases = [
        (corrupt, Some("en"), "ASR-LOAD"),
        (missing, Some("en"), "ASR-NOMODEL"),
        (intact.files(), Some("fr"), "ASR-NOMODEL"),
    ];

    for (files, language, code) in cases {
        let fake = Fake::default();
        let mut engine = TinyAsrEngine::new(fake.clone(), files, THREADS);
        let (tx, mut rx) = mpsc::channel(256);

        let error = within("a failing start", engine.start(config(language), tx))
            .await
            .expect_err("start must fail before the microphone opens");

        assert_eq!(error.code(), code, "{error:?}");
        assert!(
            !fake
                .calls()
                .iter()
                .any(|call| matches!(call, Call::Push { .. } | Call::Finish)),
            "no audio reaches a backend that failed to open: {:?}",
            fake.calls()
        );
        assert!(
            !matches!(
                rx.try_recv(),
                Ok(AsrEvent::Partial { .. } | AsrEvent::Segment { .. })
            ),
            "a failed start produces no transcript events"
        );
    }
}

#[tokio::test]
async fn start_opens_the_configured_files_with_one_bare_language_code() {
    // Brief decision 4: one language per session, "auto" is English, region
    // tags are stripped and the code is lower-cased before the model sees it.
    let cases = [
        (None, "en"),
        (Some("en-US"), "en"),
        (Some("EN_us"), "en"),
        (Some("es"), "es"),
        (Some("pt-BR"), "pt"),
    ];
    for (language, expected) in cases {
        let installed = Installed::new();
        let fake = Fake::default();
        let mut engine = TinyAsrEngine::new(fake.clone(), installed.files(), THREADS);
        let (tx, _rx) = mpsc::channel(256);

        within("start", engine.start(config(language), tx))
            .await
            .unwrap_or_else(|error| panic!("{language:?} must start: {error:?}"));

        assert_eq!(fake.opened_languages(), [expected], "{language:?}");
        assert_eq!(
            fake.calls()[0],
            Call::Open {
                asr: installed.files().asr,
                vad: installed.files().vad,
                lang: expected.to_owned(),
                threads: THREADS,
            }
        );
        let transcript = within("finalize", engine.finalize()).await.unwrap();
        assert_eq!(transcript.language.as_deref(), Some(expected));
    }
}

#[tokio::test]
async fn an_empty_session_finalizes_to_empty_text() {
    let (mut engine, fake, mut rx, _installed) = started().await;

    engine.feed(&audio(FRAME, 0.0)).unwrap();
    let transcript = within("finalize", engine.finalize()).await.unwrap();

    // The pipeline turns an empty final text into SilenceOnly.
    assert_eq!(transcript.text, "");
    assert_eq!(transcript.words, Vec::<WordTiming>::new());
    assert_eq!(delivered(&mut rx), Vec::<String>::new());
    assert!(fake.calls().contains(&Call::Finish));
}

#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl Write for LogCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
    type Writer = LogCapture;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// §12 P-3: transcript text never reaches the log, at any level. The worker is
/// its own thread, so the capture is the process-wide subscriber of this test
/// binary (this is the only test that installs one).
#[tokio::test]
async fn no_transcript_text_is_logged() {
    const MARKER: &str = "zyzzyvaquokka";
    let capture = LogCapture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    tracing::subscriber::set_global_default(subscriber)
        .expect("only this test installs a global subscriber");
    std::thread::spawn(|| tracing::info!("capture-probe"))
        .join()
        .unwrap();

    let (mut engine, fake, mut rx, _installed) = started().await;
    fake.after_samples(
        1,
        FRAME,
        vec![TinyEvent::Partial {
            open: words(&[MARKER], 0.0),
            tail: words(&[MARKER], 0.25),
        }],
    );
    fake.after_samples(1, 2 * FRAME, vec![TinyEvent::Commit(words(&[MARKER], 0.0))]);
    fake.after_samples(
        1,
        3 * FRAME,
        vec![TinyEvent::Replace(words(&[MARKER], 0.0))],
    );
    fake.on_finish(1, vec![TinyEvent::Commit(words(&[MARKER], 1.0))]);
    for _ in 0..3 {
        engine.feed(&audio(FRAME, 0.25)).unwrap();
    }
    engine.endpoint_silence(700).unwrap();
    let transcript = within("finalize", engine.finalize()).await.unwrap();
    assert!(transcript.text.contains(MARKER));
    assert!(!labels(&mut rx, 2).await.is_empty());
    engine.abort().await;

    let logged = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert!(
        logged.contains("capture-probe"),
        "the capture must see events from other threads"
    );
    assert!(
        !logged.contains(MARKER),
        "transcript text was logged: {logged}"
    );
}

// ---------------------------------------------------------------------------
// Edges of the worker that the tests above do not reach: calls without a
// session, a backend that panics, an event channel nobody drains, and the end
// of the session and of the worker thread.
// ---------------------------------------------------------------------------

/// A fresh fake and an engine over installed files; nothing is started.
fn idle() -> (TinyAsrEngine, Fake, Installed) {
    let installed = Installed::new();
    let fake = Fake::default();
    let engine = TinyAsrEngine::new(fake.clone(), installed.files(), THREADS);
    (engine, fake, installed)
}

/// Every labelled event up to the moment the engine closes the channel.
async fn until_closed(rx: &mut mpsc::Receiver<AsrEvent>) -> Vec<String> {
    let mut seen = Vec::new();
    while let Some(event) = within("the event channel to close", rx.recv()).await {
        seen.extend(label(event));
    }
    seen
}

/// Polls `done` with a 10 s deadline.
async fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// Starts and finalizes one more session: once it returns, the worker is past
/// every command sent before it.
async fn run_one_more_session(engine: &mut TinyAsrEngine) -> mpsc::Receiver<AsrEvent> {
    let (tx, rx) = mpsc::channel(256);
    within("the next start", engine.start(config(Some("en")), tx))
        .await
        .expect("the next session starts");
    within("the next finalize", engine.finalize())
        .await
        .expect("the next session finalizes");
    rx
}

#[tokio::test]
async fn finalize_without_a_started_session_is_asr_load_and_never_reaches_the_backend() {
    let (mut engine, fake, _installed) = idle();

    // Audio and silence without a session are accepted and go nowhere.
    engine.feed(&audio(FRAME, 0.25)).unwrap();
    engine.endpoint_silence(700).unwrap();
    let error = within("finalize without start", engine.finalize())
        .await
        .expect_err("there is no session to finalize");

    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
    // The reply to that finalize came after the audio in the queue.
    assert_eq!(fake.calls(), Vec::<Call>::new());
}

#[tokio::test]
async fn a_second_finalize_is_asr_load_and_the_session_is_finished_and_closed_once() {
    let (mut engine, fake, mut rx, installed) = started().await;
    fake.on_finish(1, vec![TinyEvent::Commit(words(&["done"], 0.0))]);

    let transcript = within("finalize", engine.finalize()).await.unwrap();
    assert_eq!(transcript.text, "done");
    let error = within("the second finalize", engine.finalize())
        .await
        .expect_err("a finished session cannot be finalized again");
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");

    assert_eq!(
        fake.calls(),
        [
            Call::Open {
                asr: installed.files().asr,
                vad: installed.files().vad,
                lang: "en".into(),
                threads: THREADS,
            },
            Call::Finish,
            Call::Close,
        ],
        "finalize finishes and closes the model session exactly once"
    );
    // The engine lets go of the event channel when the session is finalized.
    assert_eq!(until_closed(&mut rx).await, ["S:done"]);
}

#[tokio::test]
async fn a_failed_start_leaves_no_session_and_the_engine_can_start_again() {
    let installed = Installed::new();
    let files = installed.files();
    std::fs::write(&files.asr, CORRUPT).unwrap();
    let fake = Fake::default();
    let mut engine = TinyAsrEngine::new(fake.clone(), files.clone(), THREADS);
    let (tx, mut rx) = mpsc::channel(256);
    let error = within("a failing start", engine.start(config(Some("en")), tx))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "ASR-LOAD");

    engine.feed(&audio(FRAME, 0.25)).unwrap();
    engine.endpoint_silence(700).unwrap();
    let error = within("finalize after a failed start", engine.finalize())
        .await
        .expect_err("a session that did not open cannot be finalized");
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
    assert!(
        fake.calls()
            .iter()
            .all(|call| matches!(call, Call::Open { .. })),
        "nothing but the failed open reached the backend: {:?}",
        fake.calls()
    );
    assert_eq!(
        until_closed(&mut rx).await,
        Vec::<String>::new(),
        "the event channel of a failed start is closed, with nothing in it"
    );

    // Once the file is whole the same engine serves a session.
    std::fs::write(&files.asr, b"fake pack").unwrap();
    fake.on_finish(1, vec![TinyEvent::Commit(words(&["works"], 0.0))]);
    let (tx, _rx) = mpsc::channel(256);
    within("start", engine.start(config(Some("en")), tx))
        .await
        .expect("start once the pack is readable");
    engine.feed(&audio(FRAME, 0.25)).unwrap();
    let transcript = within("finalize", engine.finalize()).await.unwrap();
    assert_eq!(transcript.text, "works");
    assert_eq!(fake.pushed().len(), FRAME, "only the new session's audio");
}

/// A panic in the model library ends the worker thread. Nothing may hang or
/// panic on the session thread: every call reports ASR-LOAD from then on.
#[tokio::test]
async fn a_backend_panic_in_push_ends_the_session_and_every_later_call_is_asr_load() {
    let (mut engine, fake, mut rx, _installed) = started().await;
    fake.panic_in("push");

    engine
        .feed(&audio(FRAME, 0.25))
        .expect("the panic happens later, on the worker");
    let error = within("finalize after the panic", engine.finalize())
        .await
        .expect_err("the session died with the worker");
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
    assert_eq!(
        until_closed(&mut rx).await,
        Vec::<String>::new(),
        "the event channel closes instead of staying open forever"
    );

    eventually("the worker thread to end", || fake.worker_ended(1)).await;
    for (call, result) in [
        ("feed", engine.feed(&audio(FRAME, 0.25))),
        ("endpoint_silence", engine.endpoint_silence(700)),
    ] {
        let error = result.expect_err("the worker is gone");
        assert_eq!(error.code(), "ASR-LOAD", "{call}: {error:?}");
    }
    let (tx, _rx) = mpsc::channel(256);
    let error = within(
        "start after the panic",
        engine.start(config(Some("en")), tx),
    )
    .await
    .expect_err("a dead worker cannot open a session");
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
    let error = within("finalize on a dead worker", engine.finalize())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
    within("abort on a dead worker", engine.abort()).await;
}

#[tokio::test]
async fn a_backend_panic_in_open_or_finish_is_reported_as_asr_load() {
    let (mut engine, fake, _installed) = idle();
    fake.panic_in("open");
    let (tx, mut rx) = mpsc::channel(256);
    let error = within("start", engine.start(config(Some("en")), tx))
        .await
        .expect_err("the model library panicked while loading");
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
    assert_eq!(until_closed(&mut rx).await, Vec::<String>::new());

    let (mut engine, fake, mut rx, _installed) = started().await;
    fake.after_samples(1, FRAME, vec![TinyEvent::Commit(words(&["kept"], 0.0))]);
    fake.panic_in("finish");
    engine.feed(&audio(FRAME, 0.25)).unwrap();
    let error = within("finalize", engine.finalize())
        .await
        .expect_err("the model library panicked while finishing");
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
    assert_eq!(
        until_closed(&mut rx).await,
        ["S:kept"],
        "what was committed before the panic was still delivered"
    );
}

#[tokio::test]
async fn an_empty_replace_clears_the_committed_text_and_replace_sends_no_event() {
    let (mut engine, fake, mut rx, _installed) = started().await;
    fake.after_samples(
        1,
        FRAME,
        vec![TinyEvent::Commit(words(&["one", "two"], 0.0))],
    );
    fake.after_samples(1, 2 * FRAME, vec![TinyEvent::Replace(Vec::new())]);
    fake.after_samples(1, 3 * FRAME, vec![TinyEvent::Replace(words(&["uno"], 0.0))]);
    fake.on_finish(1, vec![TinyEvent::Commit(words(&["three"], 1.0))]);

    for _ in 0..3 {
        engine.feed(&audio(FRAME, 0.25)).unwrap();
    }
    let transcript = within("finalize", engine.finalize()).await.unwrap();

    assert_eq!(transcript.text, "uno three");
    assert_eq!(
        transcript.words,
        [timing("uno", 0, 250), timing("three", 1_000, 1_250)]
    );
    // Current behaviour: the segments already sent are not corrected.
    assert_eq!(until_closed(&mut rx).await, ["S:one two", "S:three"]);
}

#[tokio::test]
async fn an_empty_commit_is_not_a_segment() {
    let (mut engine, fake, mut rx, _installed) = started().await;
    fake.after_samples(1, FRAME, vec![TinyEvent::Commit(Vec::new())]);
    fake.on_finish(
        1,
        vec![
            TinyEvent::Commit(Vec::new()),
            TinyEvent::Commit(words(&["only"], 0.0)),
        ],
    );

    engine.feed(&audio(FRAME, 0.25)).unwrap();
    let transcript = within("finalize", engine.finalize()).await.unwrap();

    assert_eq!(transcript.text, "only");
    assert_eq!(transcript.words, [timing("only", 0, 250)]);
    assert_eq!(until_closed(&mut rx).await, ["S:only"]);
}

/// A preview is replaced by the next one, so the model never waits for a
/// reader: with no room in the channel the preview is dropped.
#[tokio::test]
async fn partials_are_dropped_when_the_event_channel_is_full_and_never_stall_the_model() {
    let (mut engine, fake, _installed) = idle();
    for (index, text) in ["one", "two", "three"].into_iter().enumerate() {
        fake.after_samples(
            1,
            (index + 1) * FRAME,
            vec![TinyEvent::Partial {
                open: words(&[text], 0.0),
                tail: Vec::new(),
            }],
        );
    }
    let (tx, mut rx) = mpsc::channel(1);
    within("start", engine.start(config(Some("en")), tx))
        .await
        .unwrap();

    for _ in 0..3 {
        engine.feed(&audio(FRAME, 0.25)).unwrap();
    }
    // Nobody reads the channel until the session is over.
    let transcript = within("finalize with a full event channel", engine.finalize())
        .await
        .unwrap();

    assert_eq!(transcript.text, "");
    assert_eq!(fake.pushed().len(), 3 * FRAME, "all the audio was decoded");
    assert_eq!(
        until_closed(&mut rx).await,
        ["P:one"],
        "only the preview that found room is delivered"
    );
}

/// Final text is never dropped: a commit waits for room in the channel.
#[tokio::test]
async fn a_commit_waits_for_room_in_a_full_event_channel_and_is_delivered() {
    let (mut engine, fake, _installed) = idle();
    fake.after_samples(
        1,
        FRAME,
        vec![TinyEvent::Partial {
            open: words(&["preview"], 0.0),
            tail: Vec::new(),
        }],
    );
    fake.after_samples(
        1,
        2 * FRAME,
        vec![
            TinyEvent::Commit(words(&["first"], 0.0)),
            TinyEvent::Commit(words(&["second"], 0.5)),
        ],
    );
    fake.on_finish(1, vec![TinyEvent::Commit(words(&["third"], 1.0))]);
    let (tx, mut rx) = mpsc::channel(1);
    within("start", engine.start(config(Some("en")), tx))
        .await
        .unwrap();
    engine.feed(&audio(FRAME, 0.25)).unwrap();
    engine.feed(&audio(FRAME, 0.25)).unwrap();

    // The session task reads events on its own task while the stop waits.
    let finalizing = tokio::spawn(async move { engine.finalize().await });
    assert_eq!(
        until_closed(&mut rx).await,
        ["P:preview", "S:first", "S:second", "S:third"]
    );
    let transcript = within("finalize", finalizing).await.unwrap().unwrap();
    assert_eq!(transcript.text, "first second third");
}

#[tokio::test]
async fn the_final_text_is_complete_when_the_event_receiver_is_gone() {
    let (mut engine, fake, rx, _installed) = started().await;
    drop(rx);
    fake.after_samples(
        1,
        FRAME,
        vec![
            TinyEvent::Partial {
                open: words(&["he"], 0.0),
                tail: Vec::new(),
            },
            TinyEvent::Commit(words(&["hello"], 0.0)),
        ],
    );
    fake.on_finish(1, vec![TinyEvent::Commit(words(&["world"], 0.5))]);

    engine.feed(&audio(FRAME, 0.25)).unwrap();
    let transcript = within("finalize without a reader", engine.finalize())
        .await
        .unwrap();

    assert_eq!(transcript.text, "hello world");
    assert_eq!(
        transcript.words,
        [timing("hello", 0, 250), timing("world", 500, 750)]
    );
}

#[tokio::test]
async fn dropping_the_engine_closes_the_open_session_and_ends_the_worker_thread() {
    let (mut engine, fake, mut rx, _installed) = started().await;
    engine.feed(&audio(FRAME, 0.25)).unwrap();
    engine.feed(&audio(FRAME, 0.5)).unwrap();

    drop(engine);

    eventually("the worker thread to end", || fake.worker_ended(1)).await;
    let calls = fake.calls();
    assert!(matches!(calls[0], Call::Open { .. }), "{calls:?}");
    assert_eq!(
        calls.last(),
        Some(&Call::Close),
        "the model session is closed on the worker thread: {calls:?}"
    );
    assert_eq!(calls.iter().filter(|call| **call == Call::Close).count(), 1);
    assert!(
        !calls.contains(&Call::Finish),
        "a dropped session is not finalized: {calls:?}"
    );
    assert_eq!(until_closed(&mut rx).await, Vec::<String>::new());
}

#[tokio::test]
async fn dropping_an_engine_that_never_started_ends_the_worker_without_a_backend_call() {
    let (engine, fake, _installed) = idle();
    assert!(!fake.worker_ended(1), "the worker owns the backend");

    drop(engine);

    eventually("the worker thread to end", || fake.worker_ended(1)).await;
    assert_eq!(fake.calls(), Vec::<Call>::new());
}

#[tokio::test]
async fn an_aborted_session_is_closed_without_waiting_for_the_next_start() {
    let (mut engine, fake, mut rx, _installed) = started().await;
    engine.feed(&audio(FRAME, 0.25)).unwrap();

    within("abort", engine.abort()).await;

    eventually("the aborted session to be closed", || {
        fake.calls().contains(&Call::Close)
    })
    .await;
    assert!(!fake.calls().contains(&Call::Finish));
    assert_eq!(
        until_closed(&mut rx).await,
        Vec::<String>::new(),
        "the aborted session's event channel is closed"
    );
    assert!(!fake.worker_ended(1), "the worker stays for the next start");
}

#[tokio::test]
async fn starting_again_without_finalizing_closes_the_previous_session_first() {
    let (mut engine, fake, mut old_rx, _installed) = started().await;
    fake.after_samples(1, FRAME, vec![TinyEvent::Commit(words(&["old"], 0.0))]);
    fake.on_finish(2, vec![TinyEvent::Commit(words(&["new"], 0.0))]);
    engine.feed(&audio(FRAME, 0.25)).unwrap();

    let (tx, _new_rx) = mpsc::channel(256);
    within("the second start", engine.start(config(Some("es")), tx))
        .await
        .expect("a start replaces the open session");
    let transcript = within("finalize", engine.finalize()).await.unwrap();

    assert_eq!(transcript.text, "new", "nothing of the replaced session");
    assert_eq!(transcript.language.as_deref(), Some("es"));
    let calls: Vec<Call> = fake
        .calls()
        .into_iter()
        .filter(|call| !matches!(call, Call::Push { .. }))
        .collect();
    assert!(
        matches!(
            calls.as_slice(),
            [
                Call::Open { .. },
                Call::Close,
                Call::Open { .. },
                Call::Finish,
                Call::Close
            ]
        ),
        "the first session is closed before the second opens: {calls:?}"
    );
    // The replaced session's channel is closed; a segment it produced before
    // the restart may or may not have made it.
    let old = until_closed(&mut old_rx).await;
    assert!(old.iter().all(|event| event == "S:old"), "{old:?}");
}

#[tokio::test]
async fn audio_and_silence_after_an_abort_reach_no_session() {
    let (mut engine, fake, _rx, _installed) = started().await;
    within("abort", engine.abort()).await;

    engine.feed(&audio(FRAME, 0.25)).unwrap();
    engine.endpoint_silence(700).unwrap();
    let error = within("finalize after abort", engine.finalize())
        .await
        .expect_err("an aborted session cannot be finalized");
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");

    let _rx = run_one_more_session(&mut engine).await;
    assert_eq!(
        fake.pushes_by_session(),
        [Vec::<usize>::new(), Vec::new()],
        "neither the aborted nor the next session heard that audio"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_abort_during_a_long_endpoint_silence_stops_between_slices() {
    let (mut engine, fake, _rx, _installed) = started().await;
    let hold = fake.hold_pushes();
    engine.endpoint_silence(30_000).unwrap();
    fake.wait_for_pushes_entered(1);

    within("abort with the backend stuck in push", engine.abort()).await;
    hold.release();

    let _rx = run_one_more_session(&mut engine).await;
    let pushes = fake.pushes_by_session();
    assert_eq!(
        pushes[0],
        [MAX_SLICE],
        "30 s of silence is pushed in 320 ms slices and stops once aborted"
    );
    assert!(fake.pushed().iter().all(|sample| *sample == 0.0));
}

/// The stop was abandoned (its future dropped) while the model was still in
/// `finish`, and the session was then aborted: what `finish` returns is late.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finish_that_returns_after_an_abort_delivers_nothing() {
    let (mut engine, fake, mut old_rx, _installed) = started().await;
    fake.on_finish(1, vec![TinyEvent::Commit(words(&["stale"], 0.0))]);
    let hold = fake.hold_finishes();
    {
        let entered = {
            let fake = fake.clone();
            tokio::task::spawn_blocking(move || fake.wait_for_finishes_entered(1))
        };
        tokio::select! {
            biased;
            result = engine.finalize() => panic!("finish is held, got {result:?}"),
            entered = entered => entered.expect("the worker reached finish"),
        }
    }
    within("abort with the backend stuck in finish", engine.abort()).await;
    hold.release();

    let mut new_rx = run_one_more_session(&mut engine).await;
    assert_eq!(
        until_closed(&mut old_rx).await,
        Vec::<String>::new(),
        "a segment produced after the abort must not be delivered"
    );
    assert_eq!(until_closed(&mut new_rx).await, Vec::<String>::new());
    let calls = fake.calls();
    assert_eq!(
        calls.iter().filter(|call| **call == Call::Finish).count(),
        2,
        "{calls:?}"
    );
    assert_eq!(
        calls.iter().filter(|call| **call == Call::Close).count(),
        2,
        "the aborted session is closed too: {calls:?}"
    );
}

#[tokio::test]
async fn word_times_never_go_backwards_or_negative_and_a_leading_join_starts_a_word() {
    let (mut engine, fake, mut rx, _installed) = started().await;
    fake.on_finish(
        1,
        vec![TinyEvent::Commit(vec![
            // No word before it to attach to.
            joined("'s", 0.0, 0.1),
            // A negative or NaN time is 0.
            word("a", -1.0, f32::NAN),
            // An end before the start is the start.
            word("b", 0.5, 0.25),
            // A joined word extends the word before it, never shortens it.
            word("c", 1.0, 1.2),
            joined("d", 1.2, 1.1),
            joined("e", 1.2, 1.5),
        ])],
    );

    let transcript = within("finalize", engine.finalize()).await.unwrap();

    assert_eq!(transcript.text, "'s a b cde");
    let expected = [
        timing("'s", 0, 100),
        timing("a", 0, 0),
        timing("b", 500, 500),
        timing("cde", 1_000, 1_500),
    ];
    assert_eq!(transcript.words, expected);
    assert_eq!(
        segments(&mut rx, 1).await,
        [("'s a b cde".to_owned(), expected.to_vec())]
    );
}

#[tokio::test]
async fn a_blank_or_auto_language_opens_english_and_spaces_around_a_code_are_ignored() {
    let cases = [
        (Some(""), "en"),
        (Some("   "), "en"),
        (Some("auto"), "en"),
        (Some("AUTO"), "en"),
        (Some(" Auto "), "en"),
        (Some(" es-419 "), "es"),
        (Some("IT"), "it"),
    ];
    for (language, expected) in cases {
        let (mut engine, fake, _installed) = idle();
        let (tx, _rx) = mpsc::channel(256);
        within("start", engine.start(config(language), tx))
            .await
            .unwrap_or_else(|error| panic!("{language:?} must start: {error:?}"));
        assert_eq!(fake.opened_languages(), [expected], "{language:?}");
    }
}

// ---------------------------------------------------------------------------
// A model that dies without a panic on the worker: the backend reports an
// error from `push` or `finish` (the real backend does when its model thread
// is gone). The session must fail; it may never end as silence or as a
// transcript that stops where the model died.
// ---------------------------------------------------------------------------

/// Waits until `service` reports the failed session.
async fn service_failure(engine: &mut TinyAsrEngine) -> Error {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Err(error) = engine.service().await {
            return error;
        }
        assert!(
            Instant::now() < deadline,
            "service did not report the dead model within 10 s"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

#[tokio::test]
async fn a_backend_error_in_push_fails_the_session_instead_of_cutting_the_transcript() {
    let (mut engine, fake, mut rx, _installed) = started().await;
    fake.after_samples(1, FRAME, vec![TinyEvent::Commit(words(&["kept"], 0.0))]);
    fake.on_finish(1, vec![TinyEvent::Commit(words(&["never"], 1.0))]);
    engine.feed(&audio(FRAME, 0.25)).unwrap();
    assert_eq!(labels(&mut rx, 1).await, ["S:kept"]);
    within("service of a healthy session", engine.service())
        .await
        .expect("nothing failed yet");

    fake.fail_in("push");
    engine
        .feed(&audio(FRAME, 0.25))
        .expect("the failure happens later, on the worker");
    // While listening the session loop learns of it from `service`.
    let error = service_failure(&mut engine).await;
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
    for (call, result) in [
        ("feed", engine.feed(&audio(FRAME, 0.25))),
        ("endpoint_silence", engine.endpoint_silence(700)),
    ] {
        let error = result.expect_err("the session has failed");
        assert_eq!(error.code(), "ASR-LOAD", "{call}: {error:?}");
    }
    let error = within("finalize of the failed session", engine.finalize())
        .await
        .expect_err("what was committed before the failure is not a complete transcript");
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");

    assert_eq!(
        until_closed(&mut rx).await,
        Vec::<String>::new(),
        "nothing more is delivered and the event channel closes"
    );
    let calls = fake.calls();
    assert!(!calls.contains(&Call::Finish), "{calls:?}");
    assert_eq!(calls.last(), Some(&Call::Close), "{calls:?}");
    assert_eq!(
        fake.pushed().len(),
        2 * FRAME,
        "audio after the failure never reaches the model"
    );

    // The worker survives: the same engine serves the next session.
    fake.stop_failing();
    fake.on_finish(2, vec![TinyEvent::Commit(words(&["fresh"], 0.0))]);
    let (tx, mut rx) = mpsc::channel(256);
    within("the next start", engine.start(config(Some("en")), tx))
        .await
        .expect("the next session starts");
    within("service of the next session", engine.service())
        .await
        .expect("the failure belongs to the session before");
    engine.feed(&audio(FRAME, 0.25)).unwrap();
    let transcript = within("the next finalize", engine.finalize())
        .await
        .unwrap();
    assert_eq!(transcript.text, "fresh");
    assert_eq!(until_closed(&mut rx).await, ["S:fresh"]);
}

#[tokio::test]
async fn a_backend_error_in_an_endpoint_silence_fails_the_session() {
    let (mut engine, fake, mut rx, _installed) = started().await;
    fake.fail_in("push");
    engine.endpoint_silence(700).unwrap();
    let error = within("finalize", engine.finalize())
        .await
        .expect_err("the model died while it heard the pause");
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
    assert_eq!(until_closed(&mut rx).await, Vec::<String>::new());
    let pushes = fake.pushes_by_session();
    assert_eq!(pushes[0].len(), 1, "no slice follows the failed one");
}

#[tokio::test]
async fn a_backend_error_in_finish_fails_the_session_instead_of_finalizing_it() {
    let (mut engine, fake, mut rx, _installed) = started().await;
    fake.after_samples(1, FRAME, vec![TinyEvent::Commit(words(&["kept"], 0.0))]);
    fake.fail_in("finish");
    engine.feed(&audio(FRAME, 0.25)).unwrap();

    let error = within("finalize", engine.finalize())
        .await
        .expect_err("the committed start is not the whole dictation");
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
    assert_eq!(until_closed(&mut rx).await, ["S:kept"]);
    let calls = fake.calls();
    assert_eq!(
        &calls[calls.len() - 2..],
        [Call::Finish, Call::Close],
        "the failed session is closed"
    );
    let error = within("service after the failure", engine.service())
        .await
        .expect_err("the session has failed");
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");

    fake.stop_failing();
    let mut rx = run_one_more_session(&mut engine).await;
    assert_eq!(until_closed(&mut rx).await, Vec::<String>::new());
}

// ---------------------------------------------------------------------------
// The installed files are verified again when they are loaded: the download
// checksum does not protect a file that is replaced afterwards.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_expected_checksums_reach_the_backend_with_the_files() {
    let (_engine, fake, _rx, installed) = started().await;
    let opened = fake.0.opened_files.lock().unwrap().clone();
    assert_eq!(opened, [installed.files()]);
    assert_eq!(opened[0].asr_sha256.as_deref(), Some("the pack's checksum"));
    assert_eq!(opened[0].vad_sha256.as_deref(), Some("the VAD's checksum"));
}

// ---------------------------------------------------------------------------
// The production backend, without model files: everything up to the point
// where the model library would start to recognize speech.
// ---------------------------------------------------------------------------

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

/// Model files with the given content, and the checksums that content has.
fn real_files(dir: &tempfile::TempDir, asr: Option<&[u8]>, vad: Option<&[u8]>) -> TinyFiles {
    let files = TinyFiles {
        asr: dir.path().join("en-es-it-pt.tzf"),
        vad: dir.path().join("silero_vad.onnx"),
        asr_sha256: Some(sha256_hex(asr.unwrap_or_default())),
        vad_sha256: Some(sha256_hex(vad.unwrap_or_default())),
    };
    if let Some(bytes) = asr {
        std::fs::write(&files.asr, bytes).unwrap();
    }
    if let Some(bytes) = vad {
        std::fs::write(&files.vad, bytes).unwrap();
    }
    files
}

/// Runs `open` on a thread of its own, as the engine's worker does, so that a
/// model library that hangs or panics fails the test instead of the run.
fn open_real(backend: RealBackend, files: &TinyFiles) -> (RealBackend, Result<String, Error>) {
    let files = files.clone();
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut backend = backend;
        let opened = backend.open(&files, "en", 1);
        let _ = done.send((backend, opened));
    });
    result
        .recv_timeout(WAIT)
        .expect("open returns within 10 s and does not panic")
}

/// Never a path: the message is shown to the user and logged.
fn assert_names_no_path(error: &Error, files: &TinyFiles) {
    let message = error.to_string();
    for path in [&files.asr, &files.vad] {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let dir = path.parent().unwrap().to_string_lossy().into_owned();
        assert!(
            !message.contains(&name) && !message.contains(&dir),
            "{message}"
        );
    }
}

#[test]
fn the_real_backend_reports_a_missing_file_as_no_model() {
    let dir = tempfile::tempdir().unwrap();
    for (case, asr, vad) in [
        ("no pack file", None, Some(&b"vad"[..])),
        ("no VAD file", Some(&b"pack"[..]), None),
        ("neither", None, None),
    ] {
        let files = real_files(&dir, asr, vad);
        let (_, opened) = open_real(RealBackend::default(), &files);
        let error = opened.expect_err(case);
        assert_eq!(error.code(), "ASR-NOMODEL", "{case}: {error:?}");
        assert_names_no_path(&error, &files);
        let _ = std::fs::remove_file(&files.asr);
        let _ = std::fs::remove_file(&files.vad);
    }
}

/// 4 KiB that no two bytes of which look alike, without a random source.
fn noise(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_u32;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        })
        .collect()
}

/// Files whose checksums are right but which are no models: the library must
/// refuse them with an error. A panic or a wild allocation here would take
/// the model thread down on a damaged download.
#[test]
fn the_real_backend_reports_garbage_with_the_right_checksum_as_a_load_failure() {
    let length_prefixed = {
        // Plausible little-endian counts and lengths that point far past the end.
        let mut bytes = Vec::new();
        for value in [1_u32, 0xffff_fff0, 0x7fff_ffff, 64, 0x4000_0000, 3] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&noise(256));
        bytes
    };
    let shapes: [(&str, Vec<u8>); 6] = [
        ("empty", Vec::new()),
        ("one byte", vec![0]),
        ("16 bytes", noise(16)),
        ("4 KiB of noise", noise(4_096)),
        ("4 KiB of zeros", vec![0; 4_096]),
        ("huge length fields", length_prefixed),
    ];
    for (shape, bytes) in &shapes {
        let dir = tempfile::tempdir().unwrap();
        let files = real_files(&dir, Some(bytes), Some(bytes));
        let (_, opened) = open_real(RealBackend::default(), &files);
        let error = opened.expect_err(shape);
        assert_eq!(error.code(), "ASR-LOAD", "{shape}: {error:?}");
        assert_names_no_path(&error, &files);
    }
}

#[test]
fn the_real_backend_refuses_a_file_that_does_not_match_its_checksum() {
    let wrong = sha256_hex(b"what was downloaded");
    for (case, kind) in [("pack", "language pack"), ("VAD", "voice-activity model")] {
        let dir = tempfile::tempdir().unwrap();
        let mut files = real_files(&dir, Some(b"replaced"), Some(b"replaced too"));
        match case {
            "pack" => files.asr_sha256 = Some(wrong.clone()),
            _ => files.vad_sha256 = Some(wrong.clone()),
        }
        let (_, opened) = open_real(RealBackend::default(), &files);
        let error = opened.expect_err(case);
        assert_eq!(error.code(), "ASR-LOAD", "{case}: {error:?}");
        let message = error.to_string();
        // Refused by the check, before the library saw a byte.
        assert!(message.contains("checksum"), "{case}: {message}");
        assert!(message.contains(kind), "{case}: {message}");
        assert_names_no_path(&error, &files);
    }
}

/// Upper and lower case name the same checksum.
#[test]
fn the_real_backend_compares_checksums_without_regard_to_case() {
    let dir = tempfile::tempdir().unwrap();
    let mut files = real_files(&dir, Some(b"garbage"), Some(b"garbage"));
    files.asr_sha256 = files.asr_sha256.map(|sha| sha.to_uppercase());
    let (_, opened) = open_real(RealBackend::default(), &files);
    let message = opened.unwrap_err().to_string();
    assert!(
        !message.contains("checksum"),
        "the check passed and the library refused the bytes: {message}"
    );
}

/// The production path always supplies the manifest checksums. A file nobody
/// vouches for is not parsed.
#[test]
fn the_real_backend_never_loads_a_file_without_an_expected_checksum() {
    for missing in ["pack", "VAD"] {
        let dir = tempfile::tempdir().unwrap();
        let mut files = real_files(&dir, Some(b"pack"), Some(b"vad"));
        match missing {
            "pack" => files.asr_sha256 = None,
            _ => files.vad_sha256 = None,
        }
        let (_, opened) = open_real(RealBackend::default(), &files);
        let error = opened.expect_err(missing);
        assert_eq!(error.code(), "ASR-LOAD", "{missing}: {error:?}");
        assert!(error.to_string().contains("checksum"), "{error}");
    }
}

#[test]
fn the_real_backend_without_an_open_session_reports_errors_and_can_be_dropped() {
    // Dropped without a single call: there is no thread to end.
    drop(RealBackend::default());

    let mut backend = RealBackend::default();
    for _ in 0..2 {
        let error = backend.push(&[0.0; FRAME]).expect_err("no session");
        assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
        let error = backend.finish().expect_err("no session");
        assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
        backend.close();
    }

    // A failed open leaves the backend usable: the next open is answered too.
    let dir = tempfile::tempdir().unwrap();
    let files = real_files(&dir, None, None);
    let (backend, first) = open_real(backend, &files);
    assert_eq!(first.unwrap_err().code(), "ASR-NOMODEL");
    let (mut backend, second) = open_real(backend, &files);
    assert_eq!(second.unwrap_err().code(), "ASR-NOMODEL");
    assert_eq!(backend.push(&[0.0; FRAME]).unwrap_err().code(), "ASR-LOAD");

    // A backend that shares the model cache behaves the same.
    let (shared, opened) = open_real(backend.sharing_models(), &files);
    assert_eq!(opened.unwrap_err().code(), "ASR-NOMODEL");
    drop(backend);
    drop(shared);
}

/// The whole path a session takes in production, up to the load failure.
#[tokio::test]
async fn an_engine_on_the_real_backend_reports_a_bad_pack_at_start_and_starts_no_session() {
    let dir = tempfile::tempdir().unwrap();
    let files = real_files(&dir, Some(&noise(4_096)), Some(&noise(64)));
    let mut engine = TinyAsrEngine::new(RealBackend::default(), files, THREADS);
    for _ in 0..2 {
        let (tx, mut rx) = mpsc::channel(256);
        let error = within("start", engine.start(config(Some("en")), tx))
            .await
            .expect_err("garbage is not a model");
        assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
        assert_eq!(until_closed(&mut rx).await, Vec::<String>::new());
        let error = within("finalize", engine.finalize()).await.unwrap_err();
        assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
    }
}

// ---------------------------------------------------------------------------
// Time and memory bounds. A model that hangs must not keep the session thread
// in `finalize` for good, and audio the model cannot keep up with must not
// pile up without limit.
//
// Timing: the model double is held until the test lets it go, so a bound that
// expires is never a race. The same engines also run sessions that must
// finish in time, so no bound here is shorter than 3 s; the queue tests keep
// production's 5 s. Every wait has the usual 10 s deadline.
// ---------------------------------------------------------------------------

/// `finalize` gives up after 3 s plus twice the queued audio.
const GIVES_UP_AFTER_3_S: TinyLimits = TinyLimits {
    finalize_base: Duration::from_secs(3),
    finalize_audio_factor: 2,
    max_queued_audio: Duration::from_secs(60),
};
/// The queue takes one second of audio; `finalize` waits as in production.
const QUEUES_ONE_SECOND: TinyLimits = TinyLimits {
    finalize_base: Duration::from_secs(5),
    finalize_audio_factor: 2,
    max_queued_audio: Duration::from_secs(1),
};

/// A started session with other bounds than production's.
async fn started_with(
    limits: TinyLimits,
) -> (TinyAsrEngine, Fake, mpsc::Receiver<AsrEvent>, Installed) {
    let installed = Installed::new();
    let fake = Fake::default();
    let mut engine = TinyAsrEngine::with_limits(fake.clone(), installed.files(), THREADS, limits);
    let (tx, rx) = mpsc::channel(256);
    within("start", engine.start(config(Some("en")), tx))
        .await
        .expect("start over installed files");
    (engine, fake, rx, installed)
}

/// The numbers production runs with. The model decodes at 0.3 to 0.5 times
/// real time on a desktop CPU and `finish` takes up to 1.3 s there, so twice
/// the queued audio plus 5 s leaves a fourfold margin before a slow machine
/// is mistaken for a hung model.
#[test]
fn the_default_finalize_bound_is_five_seconds_plus_twice_the_queued_audio() {
    let limits = TinyLimits::default();
    assert_eq!(limits.finalize_base, Duration::from_secs(5));
    assert_eq!(limits.finalize_audio_factor, 2);
    assert_eq!(limits.max_queued_audio, Duration::from_secs(60));

    let seconds = |audio_s: u64| limits.finalize_bound(audio_s * 16_000).as_secs_f64();
    assert_eq!(seconds(0), 5.0);
    assert_eq!(seconds(1), 7.0);
    // A whole EC-1.1 replay.
    assert_eq!(seconds(30), 65.0);
    // The queue never holds more than its limit, so this is the ceiling.
    assert_eq!(seconds(60), 125.0);
    assert_eq!(limits.finalize_bound(8_000), Duration::from_secs(6));
}

#[tokio::test]
async fn finalize_gives_up_on_a_model_that_never_returns_from_finish() {
    let (mut engine, fake, mut rx, _installed) = started_with(GIVES_UP_AFTER_3_S).await;
    fake.after_samples(1, FRAME, vec![TinyEvent::Commit(words(&["kept"], 0.0))]);
    fake.on_finish(1, vec![TinyEvent::Commit(words(&["late"], 1.0))]);
    engine.feed(&audio(FRAME, 0.25)).unwrap();
    assert_eq!(labels(&mut rx, 1).await, ["S:kept"]);

    let hold = fake.hold_finishes();
    let error = within("finalize on a hung model", engine.finalize())
        .await
        .expect_err("the model never answered");
    assert_eq!(error.code(), "ASR-SLOW", "{error:?}");
    fake.wait_for_finishes_entered(1);
    // The session is over for the engine: aborted, and failed for the caller.
    let error = within("service", engine.service()).await.unwrap_err();
    assert_eq!(error.code(), "ASR-SLOW", "{error:?}");
    assert_eq!(
        engine.feed(&audio(FRAME, 0.25)).unwrap_err().code(),
        "ASR-SLOW"
    );

    // The model answers after all: nothing of it is delivered.
    hold.release();
    assert_eq!(
        until_closed(&mut rx).await,
        Vec::<String>::new(),
        "the late result of an abandoned session is dropped"
    );
    eventually("the abandoned session to be closed", || {
        fake.calls().last() == Some(&Call::Close)
    })
    .await;

    // The next session starts clean on the same engine.
    fake.on_finish(2, vec![TinyEvent::Commit(words(&["fresh"], 0.0))]);
    let (tx, mut rx) = mpsc::channel(256);
    within("the next start", engine.start(config(Some("en")), tx))
        .await
        .expect("the next session starts");
    within("service of the next session", engine.service())
        .await
        .expect("the timeout belongs to the session before");
    engine.feed(&audio(FRAME, 0.25)).unwrap();
    let transcript = within("the next finalize", engine.finalize())
        .await
        .unwrap();
    assert_eq!(transcript.text, "fresh");
    assert_eq!(until_closed(&mut rx).await, ["S:fresh"]);
}

#[tokio::test]
async fn finalize_gives_up_on_a_model_that_never_returns_from_push() {
    let (mut engine, fake, mut rx, _installed) = started_with(GIVES_UP_AFTER_3_S).await;
    fake.after_samples(1, FRAME, vec![TinyEvent::Commit(words(&["late"], 0.0))]);
    let hold = fake.hold_pushes();
    engine.feed(&audio(FRAME, 0.25)).unwrap();
    fake.wait_for_pushes_entered(1);

    let error = within("finalize behind a hung push", engine.finalize())
        .await
        .expect_err("the model never answered");
    assert_eq!(error.code(), "ASR-SLOW", "{error:?}");
    // A second finalize does not wait again.
    let error = within("the second finalize", engine.finalize())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "ASR-SLOW", "{error:?}");

    hold.release();
    assert_eq!(until_closed(&mut rx).await, Vec::<String>::new());
    eventually("the abandoned session to be closed", || {
        fake.calls().last() == Some(&Call::Close)
    })
    .await;
    assert!(
        !fake.calls().contains(&Call::Finish),
        "an abandoned session is closed, not finished: {:?}",
        fake.calls()
    );
    let mut rx = run_one_more_session(&mut engine).await;
    assert_eq!(until_closed(&mut rx).await, Vec::<String>::new());
}

/// The limit is on audio the model has not processed yet, not on the length
/// of a dictation.
#[tokio::test]
async fn audio_the_model_has_processed_does_not_count_against_the_queue_limit() {
    let (mut engine, fake, _rx, _installed) = started_with(QUEUES_ONE_SECOND).await;
    for round in 1..=4 {
        // 900 ms each, 3.6 s in all, against a limit of one second.
        engine.feed(&audio(900 * SAMPLES_PER_MS, 0.25)).unwrap();
        eventually("the model to take the audio", || {
            fake.pushed().len() == round * 900 * SAMPLES_PER_MS
        })
        .await;
        eventually("the queue to be counted as empty", || {
            engine.queued_audio() == Duration::ZERO
        })
        .await;
    }
    let transcript = within("finalize", engine.finalize()).await.unwrap();
    assert_eq!(transcript.text, "");
}

#[tokio::test]
async fn more_queued_audio_than_the_limit_fails_the_session_instead_of_growing_the_queue() {
    for silence in [false, true] {
        let (mut engine, fake, mut rx, _installed) = started_with(QUEUES_ONE_SECOND).await;
        let hold = fake.hold_pushes();
        // Exactly the limit is still accepted: half a second, twice.
        if silence {
            engine.endpoint_silence(500).unwrap();
            engine.endpoint_silence(500).unwrap();
        } else {
            engine.feed(&audio(500 * SAMPLES_PER_MS, 0.25)).unwrap();
            engine.feed(&audio(500 * SAMPLES_PER_MS, 0.25)).unwrap();
        }
        assert_eq!(engine.queued_audio(), Duration::from_secs(1));
        fake.wait_for_pushes_entered(1);

        let refused = if silence {
            engine.endpoint_silence(30)
        } else {
            engine.feed(&audio(FRAME, 0.25))
        };
        let error = refused.expect_err("the queue is full");
        assert_eq!(error.code(), "ASR-SLOW", "silence {silence}: {error:?}");
        assert_eq!(
            engine.queued_audio(),
            Duration::from_secs(1),
            "what is refused is not queued"
        );
        // The session has failed as a whole, not just this frame.
        for (call, result) in [
            ("feed", engine.feed(&audio(FRAME, 0.25))),
            ("endpoint_silence", engine.endpoint_silence(700)),
        ] {
            assert_eq!(result.unwrap_err().code(), "ASR-SLOW", "{call}");
        }
        let error = within("service", engine.service()).await.unwrap_err();
        assert_eq!(error.code(), "ASR-SLOW", "{error:?}");
        let error = within("finalize", engine.finalize()).await.unwrap_err();
        assert_eq!(error.code(), "ASR-SLOW", "{error:?}");

        hold.release();
        assert_eq!(until_closed(&mut rx).await, Vec::<String>::new());
        let mut rx = run_one_more_session(&mut engine).await;
        assert_eq!(until_closed(&mut rx).await, Vec::<String>::new());
        assert!(
            fake.pushed().len() <= MAX_SLICE,
            "the queued second is dropped with the session: {} samples reached the model",
            fake.pushed().len()
        );

        // The next session starts with an empty queue.
        let (tx, _rx) = mpsc::channel(256);
        within("start", engine.start(config(Some("en")), tx))
            .await
            .unwrap();
        assert_eq!(engine.queued_audio(), Duration::ZERO);
        engine.feed(&audio(900 * SAMPLES_PER_MS, 0.25)).unwrap();
        within("finalize", engine.finalize()).await.unwrap();
    }
}

/// The warm-up loads through the same checks as a session start.
#[test]
fn the_real_backend_warms_through_the_same_checks_as_an_open() {
    let dir = tempfile::tempdir().unwrap();
    let mut backend = RealBackend::default();

    let missing = real_files(&dir, None, None);
    assert_eq!(backend.warm(&missing, 1).unwrap_err().code(), "ASR-NOMODEL");

    let garbage = real_files(&dir, Some(&noise(4_096)), Some(&noise(64)));
    let error = backend.warm(&garbage, 1).unwrap_err();
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
    assert!(!error.to_string().contains("checksum"), "{error}");

    let mut replaced = garbage.clone();
    replaced.vad_sha256 = Some(sha256_hex(b"what was downloaded"));
    let error = backend.warm(&replaced, 1).unwrap_err();
    assert_eq!(error.code(), "ASR-LOAD", "{error:?}");
    assert!(error.to_string().contains("checksum"), "{error}");
    assert_names_no_path(&error, &replaced);

    // A failed warm-up leaves nothing in the cache a session could be served
    // from: the backends that share it fail the same way.
    let (_, opened) = open_real(backend.sharing_models(), &garbage);
    assert_eq!(opened.unwrap_err().code(), "ASR-LOAD");
}

/// A backend without a model cache has nothing to warm.
#[test]
fn warming_is_optional_for_a_backend() {
    struct Plain;
    impl TinyBackend for Plain {
        fn open(&mut self, _: &TinyFiles, lang: &str, _: usize) -> Result<String, Error> {
            Ok(lang.to_owned())
        }
        fn push(&mut self, _: &[f32]) -> Result<Vec<TinyEvent>, Error> {
            Ok(Vec::new())
        }
        fn finish(&mut self) -> Result<Vec<TinyEvent>, Error> {
            Ok(Vec::new())
        }
        fn close(&mut self) {}
    }
    let installed = Installed::new();
    let mut backend = Plain;
    backend.warm(&installed.files(), THREADS).unwrap();
    assert_eq!(backend.open(&installed.files(), "en", 1).unwrap(), "en");
    assert!(backend.push(&[0.0]).unwrap().is_empty());
    assert!(backend.finish().unwrap().is_empty());
    backend.close();
}
