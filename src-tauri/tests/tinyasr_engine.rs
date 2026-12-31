//! T3.19 red tests for the tinyasr engine adapter (§9.3 recognizer boundary).
//!
//! Contract the implementation must satisfy, in `whisperspree_lib::asr::tinyasr`:
//!
//! ```ignore
//! pub trait TinyBackend: Send + 'static {
//!     /// Loads the model files and opens one session; returns the language code in use.
//!     fn open(&mut self, asr: &Path, vad: &Path, lang: &str, threads: usize) -> Result<String, Error>;
//!     fn push(&mut self, pcm: &[f32]) -> Vec<TinyEvent>;
//!     fn finish(&mut self) -> Vec<TinyEvent>;
//!     fn close(&mut self);
//! }
//! pub enum TinyEvent {
//!     Commit(Vec<TinyWord>),
//!     Replace(Vec<TinyWord>),
//!     Partial { open: Vec<TinyWord>, tail: Vec<TinyWord> },
//! }
//! pub struct TinyWord { pub text: String, pub start_s: f32, pub end_s: f32, pub join: bool }
//! pub struct TinyFiles { pub asr: PathBuf, pub vad: PathBuf }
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
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use tokio::sync::mpsc;
use whisperspree_lib::{
    asr::{
        tinyasr::{TinyAsrEngine, TinyBackend, TinyEvent, TinyFiles, TinyWord},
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
    pushed: Mutex<Vec<f32>>,
    script: Mutex<Script>,
    /// The code `open` reports; `None` echoes the requested language.
    reported_language: Mutex<Option<String>>,
    /// While true every `push` waits before returning.
    hold_pushes: Mutex<bool>,
    hold_changed: Condvar,
    pushes_entered: Mutex<usize>,
    push_entered: Condvar,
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
    fn open(
        &mut self,
        asr: &Path,
        vad: &Path,
        lang: &str,
        threads: usize,
    ) -> Result<String, Error> {
        self.0.calls.lock().unwrap().push(Call::Open {
            asr: asr.to_path_buf(),
            vad: vad.to_path_buf(),
            lang: lang.to_owned(),
            threads,
        });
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

    fn push(&mut self, pcm: &[f32]) -> Vec<TinyEvent> {
        self.0.calls.lock().unwrap().push(Call::Push {
            len: pcm.len(),
            all_zeros: pcm.iter().all(|sample| *sample == 0.0),
        });
        self.0.pushed.lock().unwrap().extend_from_slice(pcm);
        *self.0.pushes_entered.lock().unwrap() += 1;
        self.0.push_entered.notify_all();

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
        events
    }

    fn finish(&mut self) -> Vec<TinyEvent> {
        self.0.calls.lock().unwrap().push(Call::Finish);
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
        events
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
        vad: installed.files().vad,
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
