//! Whole-session tests of the runtime behind the hotkey: real speech through
//! the real VAD, model manager, settings store and engines. Only the
//! microphone, the Whisper model, the tinyasr model, the websocket and the
//! target app are doubles.
//!
//! # T3.19: tinyasr in engine selection, the session and the EC-1.1 fallback
//!
//! The seam these tests fix. `InstalledEngines` takes the tinyasr backend the
//! same way it takes the Whisper decoder, as its sixth constructor argument:
//!
//! ```ignore
//! pub struct InstalledEngines<D, S, B> { .. }
//! impl<D: LocalDecoder, S: SocketConnector + Clone, B: TinyBackend> InstalledEngines<D, S, B> {
//!     pub fn new(
//!         settings: Arc<Mutex<SettingsStore>>,
//!         models: ModelManager,
//!         keys: Arc<dyn KeyStore>,
//!         connector: S,
//!         load: impl FnMut(&Path) -> Result<D, Error> + Send + 'static,
//!         tiny_backend: impl FnMut() -> B + Send + 'static,
//!     ) -> Self;
//! }
//! ```
//!
//! `tiny_backend` is called once for every tinyasr engine the provider builds
//! (one per session that runs on tinyasr, also for an EC-1.1 fallback). The
//! provider wraps the backend in the real `TinyAsrEngine` with the installed
//! pack file, the installed VAD file and a thread count of at least one, so
//! production passes `RealBackend::sharing_models` of one root backend and
//! these tests pass an in-memory backend. How the two local engines share
//! `EngineProvider::Recognizer` (the brief suggests
//! `enum LocalEngine<W, T> { Whisper(W), Tiny(T) }`) is not named by any test.
//!
//! Behaviour:
//! * `asr.localEngine` picks the local engine; its wire value stays `"local"`.
//! * tinyasr serves one language per session: `asr.language`, lower-cased and
//!   without its region tag, `"auto"` as `"en"`. The pack is the manifest entry
//!   that lists the language and is installed together with its VAD file.
//! * When the configured local engine has nothing installed and the other one
//!   has, the other one is used and a warning is logged on the selecting
//!   thread. `ASR-NOMODEL` only when neither can serve the session.
//! * A language that no installed pack lists is never opened in another
//!   language: the pack is not opened at all, and without an installed Whisper
//!   model the start fails with `ASR-NOMODEL` before the microphone opens. The
//!   message of that error names the language when tinyasr is the configured
//!   engine.
//! * Whisper only ever loads a Whisper manifest entry, whatever
//!   `asr.localModel` names.
//!
//! Timing: nothing here relies on a short wait. Positive waits poll with a
//! 10 s deadline (`tick_until`); the final text is read after `stop`, which
//! returns only when the engine has finished.

use std::{
    collections::VecDeque,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
use whisperspree_lib::{
    asr::{
        deepgram::{DeepgramSocket, SocketConnector},
        engines::{asr_config, EngineProvider, InstalledEngines},
        local_whisper::{DecodedWindow, LocalDecoder},
        mode::EngineMode,
        model_manager::ModelManager,
        tinyasr::{TinyBackend, TinyEvent, TinyFiles, TinyLimits, TinyWord},
        AsrConfig, AsrEvent,
    },
    audio::{
        capture::{capture_queue, CaptureProducer},
        vad::VadSegmenter,
        CaptureProcessor,
    },
    error::Error,
    inject::{InjectContext, InjectMethod, Injector},
    pipeline::{
        session_pump::local_vad_gate,
        session_runtime::{SessionLoop, SessionMicrophone, SessionRuntime},
        AppContext, ContextDetector, DictationRuntime, Microphone, SessionEventSink, SessionState,
        SessionTaskEvent,
    },
    store::{
        keychain::{KeyStore, Provider},
        settings::{Settings, SettingsStore},
    },
    testutil::mocks::InMemoryKeyStore,
};

type Log = Arc<Mutex<Vec<String>>>;

/// Everything the doubles observe, in order, plus their scripts.
#[derive(Clone, Default)]
struct World {
    log: Log,
    producer: Arc<Mutex<Option<CaptureProducer>>>,
    stream_error: Arc<Mutex<bool>>,
    speech_observed: Arc<Mutex<usize>>,
    injected: Arc<Mutex<Vec<String>>>,
    /// Texts the Whisper double returns, one per decode; then "words".
    decodes: Arc<Mutex<VecDeque<&'static str>>>,
    decoded_samples: Arc<Mutex<Vec<usize>>>,
    languages: Arc<Mutex<Vec<Option<String>>>>,
    /// One entry per connection attempt; no entry means it fails.
    sockets: Arc<Mutex<VecDeque<Socket>>>,
    /// Whether the installed model file turns out to be unusable.
    load_fails: Arc<Mutex<bool>>,
    /// What the tinyasr double saw, and its scripts.
    tiny: Arc<Mutex<TinyState>>,
    /// Samples the cloud provider accepted, over all connections.
    cloud_samples: Arc<Mutex<usize>>,
    /// Spoken into the microphone while the websocket connects.
    said_while_connecting: Arc<Mutex<Option<Vec<f32>>>>,
    /// Holds the tinyasr double inside `finish`, as a hung model would.
    tiny_finish: Arc<(Mutex<FinishGate>, Condvar)>,
    /// The bounds the provider gives its tinyasr engines; none is production's.
    tiny_limits: Arc<Mutex<Option<TinyLimits>>>,
}

#[derive(Default)]
struct FinishGate {
    held: bool,
    entered: usize,
}

impl World {
    fn note(&self, entry: impl Into<String>) {
        self.log.lock().unwrap().push(entry.into());
    }
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
    fn count(&self, entry: &str) -> usize {
        self.log().iter().filter(|line| *line == entry).count()
    }
    fn position(&self, entry: &str) -> usize {
        let log = self.log();
        log.iter()
            .position(|line| line == entry)
            .unwrap_or_else(|| panic!("{entry} missing in {log:?}"))
    }
    fn injected(&self) -> Vec<String> {
        self.injected.lock().unwrap().clone()
    }
    fn speak(&self, samples: &[f32]) {
        let mut producer = self.producer.lock().unwrap();
        producer
            .as_mut()
            .expect("the microphone is open")
            .push_interleaved(samples, 1);
    }
    /// The script of the next tinyasr session that opens.
    fn script_tiny(&self, script: TinyScript) {
        self.tiny.lock().unwrap().scripts.push_back(script);
    }
    fn tiny_backends(&self) -> usize {
        self.tiny.lock().unwrap().backends
    }
    fn tiny_opens(&self) -> Vec<TinyOpen> {
        self.tiny.lock().unwrap().opens.clone()
    }
    /// The pushes of the tinyasr session opened as number `session`, from 0.
    fn tiny_pushes(&self, session: usize) -> Vec<TinyPush> {
        let state = self.tiny.lock().unwrap();
        state.pushes.get(session).cloned().unwrap_or_default()
    }
    /// Samples of real audio that session heard; endpoint silence is zeros.
    fn tiny_heard(&self, session: usize) -> usize {
        let pushes = self.tiny_pushes(session);
        let audio = pushes.iter().filter(|push| !push.all_zeros);
        audio.map(|push| push.samples).sum()
    }
    /// From now on the tinyasr double does not return from `finish`.
    fn hold_tiny_finish(&self) {
        self.tiny_finish.0.lock().unwrap().held = true;
    }
    fn release_tiny_finish(&self) {
        self.tiny_finish.0.lock().unwrap().held = false;
        self.tiny_finish.1.notify_all();
    }
    fn wait_for_tiny_finish(&self, entered: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut gate = self.tiny_finish.0.lock().unwrap();
        while gate.entered < entered {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the model was not asked to finish in 10 s");
            gate = self.tiny_finish.1.wait_timeout(gate, left).unwrap().0;
        }
    }
    fn tiny_warms(&self) -> Vec<(TinyFiles, usize)> {
        self.tiny.lock().unwrap().warms.clone()
    }
    /// Waits for the warm-up thread; it records the warm-up when it runs.
    fn wait_for_tiny_warms(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.tiny_warms().len() < count {
            assert!(Instant::now() < deadline, "no warm-up within 10 s");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    fn loaded_whisper_models(&self) -> Vec<String> {
        let mut log = self.log();
        log.retain(|line| line.starts_with("load "));
        log
    }
}

struct TestMicrophone {
    world: World,
    processor: Option<CaptureProcessor>,
}

impl Microphone for TestMicrophone {
    fn open(&mut self) -> Result<(), Error> {
        self.world.note("mic open");
        let (producer, consumer) = capture_queue(480_000);
        *self.world.producer.lock().unwrap() = Some(producer);
        self.processor = Some(CaptureProcessor::new(consumer, 16_000));
        Ok(())
    }
    fn close(&mut self) -> Result<(), Error> {
        if self.world.producer.lock().unwrap().take().is_some() {
            self.world.note("mic close");
        }
        Ok(())
    }
}

impl SessionMicrophone for TestMicrophone {
    fn select_device(&mut self, device: Option<String>) {
        if let Some(device) = device {
            self.world.note(format!("device {device}"));
        }
    }
    fn take_processor(&mut self) -> Option<CaptureProcessor> {
        self.processor.take()
    }
    fn has_stream_error(&self) -> bool {
        *self.world.stream_error.lock().unwrap()
    }
}

struct Editor;
impl ContextDetector for Editor {
    fn snapshot(&mut self) -> Result<AppContext, Error> {
        Ok(AppContext {
            bundle_id: "com.example.editor".into(),
            title: "Window".into(),
            secure_input: false,
        })
    }
}

impl Injector for World {
    fn inject(&self, text: &str, _: &InjectContext) -> Result<InjectMethod, Error> {
        self.injected.lock().unwrap().push(text.into());
        Ok(InjectMethod::Paste)
    }
}

impl SessionEventSink for World {
    fn emit_task(&self, _: &str, event: SessionTaskEvent) -> Result<(), Error> {
        self.note(match event {
            SessionTaskEvent::Asr(AsrEvent::Partial { text }) => format!("partial {text}"),
            SessionTaskEvent::Asr(AsrEvent::Segment { .. }) => "segment".into(),
            SessionTaskEvent::Asr(AsrEvent::LanguageDetected { .. }) => "language".into(),
            SessionTaskEvent::Asr(AsrEvent::Error { error }) => format!("notice {}", error.code()),
            SessionTaskEvent::Final(transcript) => format!("final {}", transcript.text),
            SessionTaskEvent::Cancelled => "cancelled".into(),
            SessionTaskEvent::SilenceOnly => "silence".into(),
            SessionTaskEvent::Failed(error) => format!("failed {}", error.code()),
        });
        Ok(())
    }
    fn speech_observed(&self) {
        *self.speech_observed.lock().unwrap() += 1;
    }
    fn emit_state(&self, _: &str, state: SessionState, engine: &str) -> Result<(), Error> {
        self.note(match state {
            SessionState::Listening => format!("Listening {engine}"),
            other => format!("{other:?}"),
        });
        Ok(())
    }
}

struct Whisper(World);
impl LocalDecoder for Whisper {
    fn configure(&mut self, config: &AsrConfig) -> Result<(), Error> {
        let language = config.language.clone();
        self.0.languages.lock().unwrap().push(language);
        Ok(())
    }
    fn decode(&mut self, samples: &[f32], _: &str) -> Result<DecodedWindow, Error> {
        self.0.decoded_samples.lock().unwrap().push(samples.len());
        let text = self.0.decodes.lock().unwrap().pop_front();
        Ok(DecodedWindow {
            text: text.unwrap_or("words").into(),
            tokens: vec![],
            language: None,
            language_confidence: None,
        })
    }
}

/// Manifest ids of the tinyasr pack and of the VAD file it requires.
const PACK: &str = "en-es-it-pt";
const VAD: &str = "silero-vad";
const PACK_FILE: &str = "en-es-it-pt.tzf";
const VAD_FILE: &str = "silero_vad.onnx";
const PACK_LANGUAGES: [&str; 4] = ["en", "es", "it", "pt"];
/// The log entry of the pack opened in English.
const TINY_OPEN_EN: &str = "tiny open en-es-it-pt.tzf silero_vad.onnx en";
/// 30 ms: the frame the session pump feeds while listening.
const FRAME: usize = 480;
/// Content of a pack file that the tinyasr double cannot load.
const CORRUPT: &[u8] = b"corrupt";

#[derive(Debug, Clone, PartialEq)]
struct TinyOpen {
    asr: PathBuf,
    vad: PathBuf,
    lang: String,
    threads: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct TinyPush {
    samples: usize,
    all_zeros: bool,
}

/// What the tinyasr double returns in one session.
#[derive(Default)]
struct TinyScript {
    /// (samples, events): returned by the push that brings the session to
    /// that many samples, however the engine slices the audio.
    on_samples: Vec<(usize, Vec<TinyEvent>)>,
    /// Returned by `finish`; without a script one commit of "tiny words".
    on_finish: Option<Vec<TinyEvent>>,
    /// The model dies in the push that brings the session to this many samples.
    push_fails_at: Option<usize>,
    /// The model dies in `finish`.
    finish_fails: bool,
}

#[derive(Default)]
struct TinyState {
    /// How often the provider asked for a backend.
    backends: usize,
    opens: Vec<TinyOpen>,
    /// What each of those opens was given, checksums included.
    opened_files: Vec<TinyFiles>,
    /// Every warm-up the provider asked for: the files and the thread count.
    warms: Vec<(TinyFiles, usize)>,
    /// Per opened session.
    pushes: Vec<Vec<TinyPush>>,
    /// One per opened session, in order; none is the default script.
    scripts: VecDeque<TinyScript>,
}

/// In-memory tinyasr model. Like the real one it refuses a missing file and a
/// language outside the pack with `AsrNoModel`.
struct Tiny {
    world: World,
    script: TinyScript,
    session: usize,
    samples: usize,
}

impl Tiny {
    fn new(world: World) -> Self {
        world.tiny.lock().unwrap().backends += 1;
        Self {
            world,
            script: TinyScript::default(),
            session: 0,
            samples: 0,
        }
    }
}

impl TinyBackend for Tiny {
    fn open(&mut self, files: &TinyFiles, lang: &str, threads: usize) -> Result<String, Error> {
        let (asr, vad) = (files.asr.as_path(), files.vad.as_path());
        let name = |path: &Path| path.file_name().unwrap().to_string_lossy().into_owned();
        self.world
            .note(format!("tiny open {} {} {lang}", name(asr), name(vad)));
        if !asr.is_file() || !vad.is_file() {
            return Err(Error::AsrNoModel("double: a model file is missing".into()));
        }
        if std::fs::read(asr).is_ok_and(|bytes| bytes == CORRUPT) {
            return Err(Error::AsrLoad("double: the model file is corrupt".into()));
        }
        if !PACK_LANGUAGES.contains(&lang) {
            return Err(Error::AsrNoModel("double: language not in the pack".into()));
        }
        let mut state = self.world.tiny.lock().unwrap();
        state.opens.push(TinyOpen {
            asr: asr.to_path_buf(),
            vad: vad.to_path_buf(),
            lang: lang.to_owned(),
            threads,
        });
        state.opened_files.push(files.clone());
        state.pushes.push(Vec::new());
        self.session = state.opens.len() - 1;
        self.script = state.scripts.pop_front().unwrap_or_default();
        self.samples = 0;
        Ok(lang.to_owned())
    }

    fn push(&mut self, pcm: &[f32]) -> Result<Vec<TinyEvent>, Error> {
        self.world.tiny.lock().unwrap().pushes[self.session].push(TinyPush {
            samples: pcm.len(),
            all_zeros: pcm.iter().all(|sample| *sample == 0.0),
        });
        self.samples += pcm.len();
        if self
            .script
            .push_fails_at
            .is_some_and(|at| at <= self.samples)
        {
            return Err(Error::AsrLoad("double: the model died".into()));
        }
        let mut events = Vec::new();
        let mut index = 0;
        while index < self.script.on_samples.len() {
            if self.script.on_samples[index].0 <= self.samples {
                events.extend(self.script.on_samples.remove(index).1);
            } else {
                index += 1;
            }
        }
        Ok(events)
    }

    fn finish(&mut self) -> Result<Vec<TinyEvent>, Error> {
        let (gate, changed) = &*self.world.tiny_finish;
        let mut gate = gate.lock().unwrap();
        gate.entered += 1;
        changed.notify_all();
        while gate.held {
            gate = changed.wait(gate).unwrap();
        }
        drop(gate);
        if self.script.finish_fails {
            return Err(Error::AsrLoad("double: the model died".into()));
        }
        let scripted = self.script.on_finish.take();
        Ok(scripted.unwrap_or_else(|| vec![commit("tiny words")]))
    }

    fn close(&mut self) {}

    /// Loads the models without a session; runs on a thread of its own.
    fn warm(&mut self, files: &TinyFiles, threads: usize) -> Result<(), Error> {
        let corrupt = std::fs::read(&files.asr).is_ok_and(|bytes| bytes == CORRUPT);
        let mut state = self.world.tiny.lock().unwrap();
        state.warms.push((files.clone(), threads));
        if corrupt {
            return Err(Error::AsrLoad("double: the model file is corrupt".into()));
        }
        Ok(())
    }
}

/// `text` as words a quarter of a second apart.
fn tiny_words(text: &str) -> Vec<TinyWord> {
    let words = text.split_whitespace().enumerate();
    words
        .map(|(index, word)| TinyWord {
            text: word.to_owned(),
            start_s: index as f32 * 0.25,
            end_s: index as f32 * 0.25 + 0.25,
            join: false,
        })
        .collect()
}

fn commit(text: &str) -> TinyEvent {
    TinyEvent::Commit(tiny_words(text))
}

/// A preview as the real model reports it: everything in `open`.
fn partial(text: &str) -> TinyEvent {
    TinyEvent::Partial {
        open: tiny_words(text),
        tail: Vec::new(),
    }
}

/// A provider that answers `CloseStream` with a transcript of all audio.
#[derive(Default)]
struct Socket {
    inbound: VecDeque<Result<String, Error>>,
    transcript: &'static str,
    fails_on_close: bool,
    /// Final results, each delivered once the audio up to its end (in seconds)
    /// was sent.
    finals: VecDeque<(f64, &'static str)>,
    finals_end: f64,
    /// The stream breaks once all `finals` were delivered.
    breaks_after_finals: bool,
    /// The number of samples after which sending fails.
    send_limit: Option<usize>,
    sent_samples: usize,
    /// Where every accepted sample is counted, set by the connector.
    accepted: Option<Arc<Mutex<usize>>>,
}

impl DeepgramSocket for Socket {
    fn send_binary(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if self
            .send_limit
            .is_some_and(|limit| self.sent_samples >= limit)
        {
            return Err(Error::NetStream("send queue is full".into()));
        }
        self.sent_samples += bytes.len() / 2;
        if let Some(accepted) = &self.accepted {
            *accepted.lock().unwrap() += bytes.len() / 2;
        }
        Ok(())
    }
    fn send_text(&mut self, text: &str) -> Result<(), Error> {
        if !text.contains("CloseStream") {
            return Ok(());
        }
        if self.fails_on_close {
            return Err(Error::NetStream("connection reset".into()));
        }
        let duration = self.sent_samples as f64 / 16_000.0;
        self.inbound.push_back(Ok(serde_json::json!({
            "type": "Results", "is_final": true, "start": 0.0, "duration": duration,
            "channel": {"alternatives": [{"transcript": self.transcript, "words": []}]},
        })
        .to_string()));
        Ok(())
    }
    fn try_receive(&mut self) -> Result<Option<String>, Error> {
        if let Some(&(end, text)) = self.finals.front() {
            if self.sent_samples as f64 >= end * 16_000.0 {
                self.finals.pop_front();
                let start = std::mem::replace(&mut self.finals_end, end);
                return Ok(Some(
                    serde_json::json!({
                        "type": "Results", "is_final": true, "start": start, "duration": end - start,
                        "channel": {"alternatives": [{"transcript": text, "words": []}]},
                    })
                    .to_string(),
                ));
            }
        } else if self.breaks_after_finals {
            return Err(Error::NetStream("connection reset".into()));
        }
        self.inbound.pop_front().transpose()
    }
}

impl SocketConnector for World {
    fn connect(&self, request: &str, _: &str) -> Result<Box<dyn DeepgramSocket>, Error> {
        self.note(format!("connect {request}"));
        if let Some(said) = self.said_while_connecting.lock().unwrap().take() {
            match self.producer.lock().unwrap().as_mut() {
                Some(producer) => {
                    producer.push_interleaved(&said, 1);
                }
                None => self.note("speech lost: the microphone is closed"),
            }
        }
        match self.sockets.lock().unwrap().pop_front() {
            Some(mut socket) => {
                socket.accepted = Some(Arc::clone(&self.cloud_samples));
                Ok(Box::new(socket))
            }
            None => Err(Error::NetStream("offline".into())),
        }
    }
}

type Engines = InstalledEngines<Whisper, World, Tiny>;
type TestLoop = SessionLoop<TestMicrophone, Editor, Engines, VadSegmenter>;

struct Fixture {
    world: World,
    settings: Arc<Mutex<SettingsStore>>,
    dir: tempfile::TempDir,
    keys: Arc<InMemoryKeyStore>,
}

impl Fixture {
    fn new(settings: serde_json::Value, installed: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for model in installed {
            let file = match *model {
                PACK => PACK_FILE.to_owned(),
                VAD => VAD_FILE.to_owned(),
                whisper => format!("ggml-{whisper}.bin"),
            };
            std::fs::write(dir.path().join(file), b"model").unwrap();
        }
        let store = SettingsStore::new(dir.path().to_path_buf());
        store.update(settings).unwrap();
        Self {
            world: World::default(),
            settings: Arc::new(Mutex::new(store)),
            dir,
            keys: Arc::new(InMemoryKeyStore::new()),
        }
    }

    fn cloud(settings: serde_json::Value, installed: &[&str], sockets: Vec<Socket>) -> Self {
        let fixture = Self::new(settings, installed);
        let account = Provider::Deepgram.account_name();
        fixture.keys.set(account, "test-key").unwrap();
        *fixture.world.sockets.lock().unwrap() = sockets.into();
        fixture
    }

    /// The provider a session of this fixture selects its recognizer from.
    fn engines(&self) -> Engines {
        let world = self.world.clone();
        let tiny_world = self.world.clone();
        let mut engines = InstalledEngines::new(
            Arc::clone(&self.settings),
            ModelManager::new(self.dir.path()).unwrap(),
            self.keys.clone(),
            world.clone(),
            move |path: &Path| {
                let file = path.file_name().unwrap().to_string_lossy();
                world.note(format!("load {file}"));
                if *world.load_fails.lock().unwrap() {
                    return Err(Error::AsrLoad("unreadable model".into()));
                }
                Ok(Whisper(world.clone()))
            },
            move || Tiny::new(tiny_world.clone()),
        );
        if let Some(limits) = *self.world.tiny_limits.lock().unwrap() {
            engines.set_tiny_limits(limits);
        }
        engines
    }

    fn settings(&self) -> Settings {
        self.settings.lock().unwrap().get().unwrap()
    }

    fn build(&self) -> TestLoop {
        let engines = self.engines();
        let microphone = TestMicrophone {
            world: self.world.clone(),
            processor: None,
        };
        let mut session = SessionLoop::new(
            microphone,
            Editor,
            engines,
            local_vad_gate as fn() -> VadSegmenter,
            Arc::clone(&self.settings),
            Arc::new(self.world.clone()),
        )
        .unwrap();
        session.set_event_sink(Arc::new(self.world.clone()));
        session
    }
}

fn speech(name: &str) -> Vec<f32> {
    let path = format!("{}/../fixtures/{name}.wav", env!("CARGO_MANIFEST_DIR"));
    let bytes = std::fs::read(path).unwrap();
    let data = bytes.windows(4).position(|id| id == b"data").unwrap() + 8;
    bytes[data..]
        .chunks_exact(2)
        .map(|sample| i16::from_le_bytes([sample[0], sample[1]]) as f32 / 32_768.0)
        .collect()
}

fn tick_until(session: &mut TestLoop, what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        session.tick();
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn fr_1_1_local_speech_is_decoded_while_listening_and_injected() {
    let fixture = Fixture::new(
        serde_json::json!({"mode": "local", "asr": {"language": "de"}}),
        &["small"],
    );
    let world = &fixture.world;
    let mut session = fixture.build();
    session.start().unwrap();
    world.speak(&speech("f2_long"));
    tick_until(&mut session, "a decode before the release", || {
        world.count("segment") > 0
    });
    session.stop().unwrap();

    assert_eq!(world.injected().len(), 1);
    assert!(world.injected()[0].starts_with("words words"));
    let languages = world.languages.lock().unwrap().clone();
    assert!(languages.iter().all(|code| code.as_deref() == Some("de")));
    assert_eq!(world.log().last().map(String::as_str), Some("Idle"));
}

#[test]
fn fr_1_1_the_model_loads_once_and_before_the_microphone_opens() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &["small"]);
    let world = &fixture.world;
    let mut session = fixture.build();
    for _ in 0..3 {
        session.start().unwrap();
        session.cancel().unwrap();
    }
    assert_eq!(world.count("load ggml-small.bin"), 1);
    assert!(world.position("load ggml-small.bin") < world.position("mic open"));
    assert_eq!((world.count("mic open"), world.count("mic close")), (3, 3));
}

#[test]
fn fr_1_1_a_downgrade_to_a_missing_model_falls_back_to_the_configured_one() {
    let asr = serde_json::json!({"localModel": "medium", "effectiveLocalModel": "small"});
    for (installed, loaded) in [
        (vec!["medium"], "load ggml-medium.bin"),
        (vec!["medium", "small"], "load ggml-small.bin"),
    ] {
        let fixture = Fixture::new(serde_json::json!({"mode": "local", "asr": asr}), &installed);
        fixture.build().start().unwrap();
        assert_eq!(fixture.world.count(loaded), 1, "{:?}", fixture.world.log());
    }
}

#[test]
fn fr_1_3_toggle_runs_one_complete_session_in_order() {
    let fixture = Fixture::new(
        serde_json::json!({"mode": "local", "audio": {"inputDeviceId": "usb-mic"}}),
        &["small"],
    );
    let world = &fixture.world;
    let mut session = fixture.build();
    session.toggle().unwrap();
    world.speak(&speech("f1_short"));
    session.toggle().unwrap();
    let mut log = world.log();
    log.retain(|line| line != "segment");
    assert_eq!(
        log,
        [
            "load ggml-small.bin",
            "device usb-mic",
            "mic open",
            "Listening local",
            "Finalizing",
            "mic close",
            "final words",
            "PostProcessing",
            "Injecting",
            "Idle"
        ]
    );
    assert_eq!(*world.speech_observed.lock().unwrap(), 1);
}

#[test]
fn asr_config_carries_the_chosen_language_and_leaves_auto_to_detection() {
    let mut settings = Settings::default();
    assert_eq!(asr_config(&settings, "small").language, None);
    settings.asr.language = "de".into();
    let config = asr_config(&settings, "small");
    assert_eq!(config.language.as_deref(), Some("de"));
    assert_eq!(config.local_model, "small");
}

#[test]
fn fr_1_1_a_missing_model_fails_the_start_without_opening_the_microphone() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[]);
    let mut session = fixture.build();
    assert_eq!(session.start().unwrap_err().code(), "ASR-NOMODEL");
    assert_eq!(
        fixture.world.log(),
        ["Error", "failed ASR-NOMODEL", "Idle"],
        "Idle re-arms the hotkey"
    );
    // The machine is usable again: the same request fails the same way.
    assert_eq!(session.start().unwrap_err().code(), "ASR-NOMODEL");
}

#[test]
fn fr_1_2_cloud_results_arrive_while_listening_and_the_final_text_is_injected() {
    let partial = serde_json::json!({
        "type": "Results", "is_final": false,
        "channel": {"alternatives": [{"transcript": "hel"}]},
    });
    let fixture = Fixture::cloud(
        serde_json::json!({"mode": "auto", "asr": {"language": "de"}}),
        &[],
        vec![Socket {
            inbound: VecDeque::from([Ok(partial.to_string())]),
            transcript: "hello world",
            ..Socket::default()
        }],
    );
    let world = &fixture.world;
    let mut session = fixture.build();
    session.start().unwrap();
    world.speak(&speech("f1_short"));
    tick_until(&mut session, "a partial result", || {
        world.count("partial hel") == 1
    });
    session.stop().unwrap();

    assert_eq!(world.injected(), ["hello world"]);
    assert_eq!(world.count("Listening cloud"), 1);
    assert!(world.log().iter().any(|line| line.contains("&language=de")));
}

#[test]
fn ec_1_1_a_stream_lost_while_listening_continues_on_the_local_engine() {
    let lost = || Err(Error::NetStream("connection reset".into()));
    let fixture = Fixture::cloud(
        serde_json::json!({"mode": "cloud"}),
        &["small"],
        vec![Socket {
            inbound: VecDeque::from([lost()]),
            ..Socket::default()
        }],
    );
    let world = &fixture.world;
    let mut session = fixture.build();
    let audio = speech("f2_long");
    let (before, after) = audio.split_at(audio.len() / 2);
    session.start().unwrap();
    world.speak(before);
    tick_until(&mut session, "the local engine", || {
        world.count("Listening local") == 1
    });
    world.speak(after);
    session.stop().unwrap();

    assert_eq!(world.injected().len(), 1);
    let heard: usize = world.decoded_samples.lock().unwrap().iter().sum();
    assert!(
        heard > audio.len() / 2,
        "the start must be replayed: {heard}"
    );
    assert_eq!((world.count("mic open"), world.count("mic close")), (1, 1));
    assert_eq!(world.count("notice NET-STREAM"), 1);
    assert_eq!(*world.speech_observed.lock().unwrap(), 1);
    assert_eq!(world.count("Error"), 0, "{:?}", world.log());
}

#[test]
fn ec_1_1_a_stream_lost_at_release_is_finished_by_the_local_engine() {
    let dying = || Socket {
        fails_on_close: true,
        ..Socket::default()
    };
    let fixture = Fixture::cloud(
        serde_json::json!({"mode": "cloud"}),
        &["small"],
        vec![dying(), dying()],
    );
    let world = &fixture.world;
    let mut session = fixture.build();
    session.start().unwrap();
    world.speak(&speech("f1_short"));
    session.stop().unwrap();

    assert_eq!(world.injected(), ["words"]);
    assert_eq!(world.count("failed NET-STREAM"), 0, "{:?}", world.log());
    assert_eq!(world.log().last().map(String::as_str), Some("Idle"));
}

#[test]
fn ec_1_1_without_a_local_model_a_lost_stream_ends_in_error_then_idle() {
    for release in [false, true] {
        let fixture = Fixture::cloud(
            serde_json::json!({"mode": "cloud"}),
            &[],
            vec![Socket {
                inbound: VecDeque::from([Err(Error::NetStream("reset".into()))]),
                ..Socket::default()
            }],
        );
        let world = &fixture.world;
        let mut session = fixture.build();
        session.start().unwrap();
        world.speak(&speech("f1_short"));
        if release {
            assert_eq!(session.stop().unwrap_err().code(), "NET-STREAM");
        } else {
            tick_until(&mut session, "the failure", || world.count("Idle") == 1);
        }
        let log = world.log();
        assert_eq!(
            log[log.len() - 3..],
            ["Error", "failed NET-STREAM", "Idle"],
            "{log:?}"
        );
        assert_eq!(world.count("mic close"), 1);
        assert!(world.injected().is_empty());
        world.sockets.lock().unwrap().push_back(Socket::default());
        session.start().expect("the next session starts normally");
    }
}

#[test]
fn fr_3_3_spoken_commands_edit_or_cancel_the_dictation() {
    let dictate = |enabled: bool, texts: &[&'static str]| {
        let fixture = Fixture::new(
            serde_json::json!({"mode": "local", "commands": {"enabled": enabled}}),
            &["small"],
        );
        let world = fixture.world.clone();
        *world.decodes.lock().unwrap() = texts.iter().copied().collect();
        let mut session = fixture.build();
        session.start().unwrap();
        // Two 4 s windows are decoded live, the rest at the release.
        let audio = speech("f2_long");
        for (index, part) in audio.chunks(audio.len() / 3 + 1).enumerate() {
            world.speak(part);
            tick_until(&mut session, "the next window", || {
                world.count("segment") >= index
            });
        }
        session.stop().unwrap();
        world
    };

    let world = dictate(true, &["Keep this.", "Remove this.", "Scratch that.", ""]);
    assert_eq!(world.injected(), ["Keep this."], "{:?}", world.log());

    let world = dictate(true, &["Never mind.", "Cancel dictation.", ""]);
    assert!(world.injected().is_empty());
    assert!(world.position("cancelled") < world.position("Idle"));

    let world = dictate(false, &["Never mind.", "Cancel dictation.", ""]);
    assert!(world.injected()[0].starts_with("Never mind. Cancel dictation."));
}

#[test]
fn ec_1_2_a_failed_microphone_ends_the_session_with_mic_dev() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &["small"]);
    let mut session = fixture.build();
    session.start().unwrap();
    *fixture.world.stream_error.lock().unwrap() = true;
    session.tick();
    assert_eq!(
        fixture.world.log()[2..],
        [
            "Listening local",
            "mic close",
            "Error",
            "failed MIC-DEV",
            "Idle"
        ]
    );
}

#[test]
fn fr_1_1_silence_and_accidental_taps_inject_nothing() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &["small"]);
    let world = &fixture.world;
    let mut session = fixture.build();
    session.toggle().unwrap();
    world.speak(&speech("silence_2s"));
    session.toggle().unwrap();
    assert_eq!(world.count("silence"), 1);

    session.start().unwrap();
    assert!(session.start().is_err(), "one session at a time");
    assert_eq!(world.count("Error"), 0, "the live session is untouched");
    session.cancel_silent().unwrap();
    session.cancel_silent().expect("nothing to cancel is fine");
    assert_eq!(world.count("cancelled"), 0);
    assert_eq!(world.count("Idle"), 2);
    assert!(world.injected().is_empty());
}

#[test]
fn sm_1_the_runtime_thread_serves_requests_and_polls_in_between() {
    let fixture = Arc::new(Fixture::new(
        serde_json::json!({"mode": "local"}),
        &["small"],
    ));
    let builder = Arc::clone(&fixture);
    let runtime = SessionRuntime::spawn(move || Ok(builder.build()));
    let world = &fixture.world;
    runtime.start_dictation().unwrap();
    world.speak(&speech("f2_long"));
    let deadline = Instant::now() + Duration::from_secs(10);
    while world.count("segment") == 0 {
        assert!(Instant::now() < deadline, "the thread must poll by itself");
        std::thread::sleep(Duration::from_millis(5));
    }
    runtime.stop_dictation().unwrap();
    assert_eq!(world.injected().len(), 1);
    runtime.toggle_dictation().unwrap();
    runtime.cancel_dictation().unwrap();
    runtime.cancel_silent_dictation().unwrap();
}

#[test]
fn sm_1_a_runtime_that_cannot_be_built_reports_why() {
    let runtime = SessionRuntime::spawn(|| {
        Err::<TestLoop, _>(Error::AsrNoModel("model manifest is invalid".into()))
    });
    assert_eq!(runtime.start_dictation().unwrap_err().code(), "ASR-NOMODEL");
}

/// Speaks `audio` in pieces that fit the decoder ring, as a microphone would.
fn dictate(session: &mut TestLoop, world: &World, audio: &[f32]) {
    for piece in audio.chunks(16_000) {
        world.speak(piece);
        session.tick();
    }
}

const FINALS: [(f64, &str); 3] = [
    (4.0, "First part."),
    (9.0, "Second part."),
    (14.0, "Third."),
];

#[test]
fn ec_1_1_text_finalized_before_a_lost_stream_is_kept_once_and_only_the_rest_is_decoded() {
    for at_release in [false, true] {
        let fixture = Fixture::cloud(
            serde_json::json!({"mode": "cloud"}),
            &["small"],
            vec![Socket {
                finals: FINALS.into(),
                breaks_after_finals: !at_release,
                fails_on_close: at_release,
                ..Socket::default()
            }],
        );
        let world = &fixture.world;
        let mut session = fixture.build();
        session.start().unwrap();
        // Longer than the 30 s replay buffer in total.
        let audio = speech("f2_long").repeat(4);
        assert!(audio.len() > 35 * 16_000, "{}", audio.len());
        if at_release {
            // All but the end is final; nothing breaks before the release.
            dictate(&mut session, world, &audio[..16 * 16_000]);
        } else {
            dictate(&mut session, world, &audio);
            // The loss reaches the runtime through the event forwarder, which
            // runs on another thread and may be a tick late.
            tick_until(&mut session, "the local engine", || {
                world.count("Listening local") == 1
            });
        }
        session.stop().unwrap();

        let injected = world.injected();
        assert_eq!(injected.len(), 1);
        let rest = injected[0]
            .strip_prefix("First part. Second part. Third. ")
            .unwrap_or_else(|| panic!("the cloud text is missing: {injected:?}"));
        assert!(
            !rest.is_empty() && rest.split(' ').all(|word| word == "words"),
            "only local text may follow, once: {rest:?}"
        );
        let shown = format!("final {}", injected[0]);
        assert_eq!(world.count(&shown), 1, "the HUD must show the same text");
        if at_release {
            let heard: usize = world.decoded_samples.lock().unwrap().iter().sum();
            assert!(heard < 5 * 16_000, "finalized audio was decoded: {heard}");
        }
    }
}

#[test]
fn ec_1_1_a_voice_command_after_the_fallback_addresses_one_cloud_segment() {
    let fixture = Fixture::cloud(
        serde_json::json!({"mode": "cloud"}),
        &["small"],
        vec![Socket {
            finals: [(2.0, "Keep this."), (4.0, "Remove this.")].into(),
            fails_on_close: true,
            ..Socket::default()
        }],
    );
    let world = &fixture.world;
    *world.decodes.lock().unwrap() = ["Scratch that."].into();
    let mut session = fixture.build();
    session.start().unwrap();
    dictate(&mut session, world, &speech("f2_long")[..6 * 16_000]);
    session.stop().unwrap();
    assert_eq!(world.injected(), ["Keep this."], "{:?}", world.log());
}

#[test]
fn ec_1_1_audio_refused_by_the_dying_stream_at_release_reaches_the_local_engine() {
    let fixture = Fixture::cloud(
        serde_json::json!({"mode": "cloud"}),
        &["small"],
        vec![
            Socket {
                inbound: [Err(Error::NetStream("reset".into()))].into(),
                ..Socket::default()
            },
            Socket {
                send_limit: Some(1),
                ..Socket::default()
            },
        ],
    );
    let world = &fixture.world;
    let mut session = fixture.build();
    session.start().unwrap();
    let audio = speech("f1_short");
    let (before, after) = audio.split_at(audio.len() / 2);
    world.speak(before);
    session.tick();
    session.tick();
    // The restored stream refuses the first frame of what is left.
    world.speak(after);
    session.stop().unwrap();
    assert_eq!(world.injected(), ["words"], "{:?}", world.log());
    let heard: usize = world.decoded_samples.lock().unwrap().iter().sum();
    assert!(
        heard + 16_000 / 2 > audio.len(),
        "{heard} of {} samples reached the local engine",
        audio.len()
    );
}

/// The hotkey accepts no new dictation until Idle was published.
#[test]
fn fr_1_3_every_cancel_and_every_failed_fallback_publishes_idle_once() {
    type End = fn(&mut TestLoop) -> Result<(), Error>;
    let ends: [End; 2] = [SessionLoop::cancel, SessionLoop::cancel_silent];
    for end in ends {
        // The stream is already dead, so there is nothing orderly to close.
        let fixture = Fixture::cloud(
            serde_json::json!({"mode": "cloud"}),
            &[],
            vec![Socket {
                send_limit: Some(0),
                fails_on_close: true,
                ..Socket::default()
            }],
        );
        let world = &fixture.world;
        let mut session = fixture.build();
        session.start().unwrap();
        world.speak(&speech("f1_short"));
        end(&mut session).unwrap();
        assert_eq!(world.count("Idle"), 1, "{:?}", world.log());
        assert_eq!(world.log().last().map(String::as_str), Some("Idle"));
    }
    for release in [false, true] {
        // The local model is installed but cannot be loaded.
        let fixture = Fixture::cloud(
            serde_json::json!({"mode": "cloud"}),
            &["small"],
            vec![Socket {
                breaks_after_finals: true,
                ..Socket::default()
            }],
        );
        let world = &fixture.world;
        *world.load_fails.lock().unwrap() = true;
        let mut session = fixture.build();
        session.start().unwrap();
        world.speak(&speech("f1_short"));
        if release {
            assert_eq!(session.stop().unwrap_err().code(), "NET-STREAM");
        } else {
            tick_until(&mut session, "the failure", || world.count("Idle") == 1);
        }
        assert_eq!(world.count("Idle"), 1, "{:?}", world.log());
        assert_eq!(world.log().last().map(String::as_str), Some("Idle"));
    }
}

// ---------------------------------------------------------------------------
// T3.19: tinyasr as a local engine. The contract is in the file header.
// ---------------------------------------------------------------------------

/// The session log without the recognizer's live results.
fn lifecycle(world: &World) -> Vec<String> {
    let mut log = world.log();
    log.retain(|line| line != "segment" && !line.starts_with("partial "));
    log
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

/// Everything `run` logs on this thread, at every level.
fn logged_during(run: impl FnOnce()) -> String {
    let capture = LogCapture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .finish();
    tracing::subscriber::with_default(subscriber, run);
    let logged = capture.0.lock().unwrap().clone();
    String::from_utf8(logged).unwrap()
}

#[test]
fn t3_19_local_dictation_runs_on_the_installed_tinyasr_pack_in_english() {
    let local = |settings: serde_json::Value| Fixture::new(settings, &[PACK, VAD, "small"]);
    let with_cloud_key = Fixture::cloud(
        serde_json::json!({"mode": "local"}),
        &[PACK, VAD, "small"],
        vec![],
    );
    let cases = [
        // tinyasr is the default local engine and "auto" is English.
        ("local mode", local(serde_json::json!({"mode": "local"}))),
        (
            "local mode, engine and language spelled out",
            local(serde_json::json!({
                "mode": "local", "asr": {"localEngine": "tinyasr", "language": "auto"},
            })),
        ),
        (
            "auto mode without a cloud key",
            local(serde_json::json!({"mode": "auto"})),
        ),
        ("local mode with a cloud key", with_cloud_key),
    ];
    for (case, fixture) in cases {
        let world = &fixture.world;
        let mut session = fixture.build();
        session.start().unwrap();
        assert_eq!(
            world.log(),
            [TINY_OPEN_EN, "mic open", "Listening local"],
            "{case}: the pack opens before the microphone and the engine is \"local\""
        );
        let opens = world.tiny_opens();
        assert_eq!(opens.len(), 1, "{case}");
        assert_eq!(opens[0].asr, fixture.dir.path().join(PACK_FILE), "{case}");
        assert_eq!(opens[0].vad, fixture.dir.path().join(VAD_FILE), "{case}");
        assert_eq!(opens[0].lang, "en", "{case}");
        assert!(
            opens[0].threads >= 1,
            "{case}: {} threads",
            opens[0].threads
        );

        world.speak(&speech("f1_short"));
        session.stop().unwrap();
        assert_eq!(
            lifecycle(world),
            [
                TINY_OPEN_EN,
                "mic open",
                "Listening local",
                "Finalizing",
                "mic close",
                "final tiny words",
                "PostProcessing",
                "Injecting",
                "Idle"
            ],
            "{case}"
        );
        assert_eq!(world.injected(), ["tiny words"], "{case}");
        assert!(world.tiny_heard(0) > 16_000, "{case}: the speech was fed");
        assert_eq!(*world.speech_observed.lock().unwrap(), 1, "{case}");
    }
}

#[test]
fn t3_19_the_dictation_language_selects_the_language_of_the_pack() {
    for (language, code) in [
        ("es", "es"),
        ("ES", "es"),
        ("es-MX", "es"),
        ("pt_BR", "pt"),
        ("it", "it"),
        ("en-US", "en"),
    ] {
        let fixture = Fixture::new(
            serde_json::json!({"mode": "local", "asr": {"language": language}}),
            &[PACK, VAD],
        );
        let world = &fixture.world;
        let mut session = fixture.build();
        session.start().unwrap();
        let opens = world.tiny_opens();
        assert_eq!(opens.len(), 1, "{language}: {:?}", world.log());
        assert_eq!(opens[0].lang, code, "asr.language = {language}");
        assert_eq!(opens[0].asr, fixture.dir.path().join(PACK_FILE));
        assert_eq!(opens[0].vad, fixture.dir.path().join(VAD_FILE));
        assert_eq!(world.count("Listening local"), 1);
        world.speak(&speech("f3_es"));
        session.stop().unwrap();
        assert_eq!(world.injected(), ["tiny words"], "{language}");
    }
}

#[test]
fn t3_19_a_language_without_an_installed_pack_fails_before_the_microphone_opens() {
    for engine in ["tinyasr", "whisper"] {
        // The pack is installed, but it has no French; there is no Whisper model.
        let fixture = Fixture::new(
            serde_json::json!({
                "mode": "local", "asr": {"localEngine": engine, "language": "fr"},
            }),
            &[PACK, VAD],
        );
        let world = &fixture.world;
        let mut session = fixture.build();
        let error = session.start().unwrap_err();
        assert_eq!(error.code(), "ASR-NOMODEL", "{engine}: {error}");
        assert_eq!(
            world.log(),
            ["Error", "failed ASR-NOMODEL", "Idle"],
            "{engine}: neither the microphone nor the pack may open; Idle re-arms the hotkey"
        );
        assert!(world.tiny_opens().is_empty(), "never another language");
        if engine == "tinyasr" {
            let message = error.to_string().to_lowercase();
            assert!(
                message
                    .split(|letter: char| !letter.is_ascii_alphanumeric())
                    .any(|token| token == "fr"),
                "the message must name the language: {message}"
            );
        }
        // The machine is usable again: the same request fails the same way.
        assert_eq!(session.start().unwrap_err().code(), "ASR-NOMODEL");
        assert!(world.tiny_opens().is_empty());
        assert_eq!(world.count("mic open"), 0);
    }
}

#[test]
fn t3_19_a_pack_that_cannot_be_loaded_fails_before_the_microphone_opens() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
    let pack = fixture.dir.path().join(PACK_FILE);
    std::fs::write(&pack, CORRUPT).unwrap();
    let world = &fixture.world;
    let mut session = fixture.build();
    assert_eq!(session.start().unwrap_err().code(), "ASR-LOAD");
    assert_eq!(
        world.log(),
        [TINY_OPEN_EN, "Error", "failed ASR-LOAD", "Idle"],
        "the model is loaded before the microphone opens; Idle re-arms the hotkey"
    );

    // Once the file is whole the next session starts normally.
    std::fs::write(&pack, b"model").unwrap();
    session.start().unwrap();
    let log = world.log();
    assert_eq!(
        log[log.len() - 3..],
        [TINY_OPEN_EN, "mic open", "Listening local"],
        "{log:?}"
    );
}

#[test]
fn t3_19_a_missing_configured_local_engine_falls_back_to_the_installed_one_with_a_warning() {
    const MARKER: &str = "zyzzyvaquokka";
    const WHISPER: &str = "load ggml-small.bin";
    // (configured engine, installed, the engine that runs, is it a fallback)
    let cases: [(&str, &[&str], &str, bool); 5] = [
        ("tinyasr", &["small"], WHISPER, true),
        // A pack without its VAD file is not installed.
        ("tinyasr", &[PACK, "small"], WHISPER, true),
        ("whisper", &[PACK, VAD], TINY_OPEN_EN, true),
        ("tinyasr", &[PACK, VAD, "small"], TINY_OPEN_EN, false),
        ("whisper", &[PACK, VAD, "small"], WHISPER, false),
    ];
    for (engine, installed, runs, fallback) in cases {
        let case = format!("localEngine {engine} with {installed:?} installed");
        let fixture = Fixture::new(
            serde_json::json!({"mode": "local", "asr": {"localEngine": engine}}),
            installed,
        );
        let world = &fixture.world;
        *world.decodes.lock().unwrap() = [MARKER; 8].into();
        world.script_tiny(TinyScript {
            on_finish: Some(vec![commit(MARKER)]),
            ..TinyScript::default()
        });
        let mut session = fixture.build();
        let mut while_starting = String::new();
        let while_dictating = logged_during(|| {
            while_starting = logged_during(|| session.start().unwrap());
            world.speak(&speech("f1_short"));
            session.stop().unwrap();
        });

        assert_eq!(
            world.log()[..3],
            [runs, "mic open", "Listening local"],
            "{case}"
        );
        let other = if runs == WHISPER {
            "tiny open"
        } else {
            "load "
        };
        assert!(
            !world.log().iter().any(|line| line.starts_with(other)),
            "{case}: only one local engine may load: {:?}",
            world.log()
        );
        assert_eq!(world.injected().len(), 1, "{case}");
        assert!(world.injected()[0].contains(MARKER), "{case}");

        let warned = while_starting.contains(" WARN ");
        assert_eq!(
            warned, fallback,
            "{case}: a warning exactly when the other engine is used:\n{while_starting}"
        );
        // §12 P-3: counts and codes only.
        for logged in [&while_starting, &while_dictating] {
            assert!(!logged.contains(MARKER), "{case}: text logged:\n{logged}");
        }
    }
}

#[test]
fn t3_19_without_any_usable_local_model_the_start_fails_for_either_local_engine() {
    let incomplete: [&[&str]; 3] = [&[], &[VAD], &[PACK]];
    for engine in ["tinyasr", "whisper"] {
        for installed in incomplete {
            let fixture = Fixture::new(
                serde_json::json!({"mode": "local", "asr": {"localEngine": engine}}),
                installed,
            );
            let mut session = fixture.build();
            assert_eq!(session.start().unwrap_err().code(), "ASR-NOMODEL");
            assert_eq!(
                fixture.world.log(),
                ["Error", "failed ASR-NOMODEL", "Idle"],
                "localEngine {engine} with {installed:?} installed"
            );
        }
    }
}

#[test]
fn fr_1_1_whisper_stays_the_local_engine_when_it_is_configured() {
    let asr = serde_json::json!({
        "localEngine": "whisper", "localModel": "medium", "effectiveLocalModel": "small",
        "language": "de",
    });
    let fixture = Fixture::new(
        serde_json::json!({"mode": "local", "asr": asr}),
        &[PACK, VAD, "small", "medium"],
    );
    let world = &fixture.world;
    let mut session = fixture.build();
    session.toggle().unwrap();
    world.speak(&speech("f1_short"));
    session.toggle().unwrap();
    assert_eq!(
        lifecycle(world),
        [
            "load ggml-small.bin",
            "mic open",
            "Listening local",
            "Finalizing",
            "mic close",
            "final words",
            "PostProcessing",
            "Injecting",
            "Idle"
        ],
        "the Whisper tier and its downgrade are untouched by the installed pack"
    );
    assert!(world.tiny_opens().is_empty());
    let languages = world.languages.lock().unwrap().clone();
    assert!(languages.iter().all(|code| code.as_deref() == Some("de")));
}

/// `asr.localModel` is a free string; the Whisper decoder must not be handed
/// a pack or the VAD file because of it.
#[test]
fn t3_19_whisper_never_loads_a_tinyasr_file_named_as_its_model() {
    let whisper = |model: &str| serde_json::json!({"localEngine": "whisper", "localModel": model});

    // The pack is installed: Whisper has no model, so tinyasr runs.
    let fixture = Fixture::new(
        serde_json::json!({"mode": "local", "asr": whisper(PACK)}),
        &[PACK, VAD],
    );
    fixture.build().start().unwrap();
    assert_eq!(
        fixture.world.log(),
        [TINY_OPEN_EN, "mic open", "Listening local"]
    );

    let fixture = Fixture::new(
        serde_json::json!({"mode": "local", "asr": whisper(VAD)}),
        &[VAD],
    );
    assert_eq!(fixture.build().start().unwrap_err().code(), "ASR-NOMODEL");
    assert_eq!(fixture.world.log(), ["Error", "failed ASR-NOMODEL", "Idle"]);
}

#[test]
fn fr_1_2_a_cloud_key_still_selects_the_cloud_engine_next_to_installed_local_models() {
    for mode in ["auto", "cloud"] {
        let fixture = Fixture::cloud(
            serde_json::json!({"mode": mode}),
            &[PACK, VAD, "small"],
            vec![Socket {
                transcript: "hello world",
                ..Socket::default()
            }],
        );
        let world = &fixture.world;
        let mut session = fixture.build();
        session.start().unwrap();
        world.speak(&speech("f1_short"));
        session.stop().unwrap();

        assert_eq!(world.injected(), ["hello world"], "mode {mode}");
        assert_eq!(world.count("Listening cloud"), 1, "mode {mode}");
        assert_eq!(world.count("Listening local"), 0, "mode {mode}");
        assert!(world.tiny_opens().is_empty(), "mode {mode}");
        assert!(world.loaded_whisper_models().is_empty(), "mode {mode}");
    }
}

#[test]
fn ec_1_1_a_stream_lost_while_listening_continues_on_tinyasr() {
    let lost = || Err(Error::NetStream("connection reset".into()));
    let fixture = Fixture::cloud(
        serde_json::json!({"mode": "cloud"}),
        &[PACK, VAD],
        vec![Socket {
            inbound: VecDeque::from([lost()]),
            ..Socket::default()
        }],
    );
    let world = &fixture.world;
    let mut session = fixture.build();
    let audio = speech("f2_long");
    let (before, after) = audio.split_at(audio.len() / 2);
    session.start().unwrap();
    assert!(
        world.tiny_opens().is_empty(),
        "the cloud session needs no pack"
    );
    world.speak(before);
    tick_until(&mut session, "the local engine", || {
        world.count("Listening local") == 1
    });
    assert!(world.position("mic open") < world.position(TINY_OPEN_EN));
    assert!(world.position(TINY_OPEN_EN) < world.position("Listening local"));
    world.speak(after);
    session.stop().unwrap();

    assert_eq!(world.injected(), ["tiny words"]);
    // The speech before the loss is replayed in one `feed`, which the engine
    // hands to the model in 320 ms slices; live audio arrives frame by frame.
    let pushes = world.tiny_pushes(0);
    let replayed: usize = pushes
        .iter()
        .take_while(|push| push.samples > FRAME)
        .map(|push| push.samples)
        .sum();
    assert!(
        replayed >= 16_000,
        "the start must be replayed at once: {replayed} of {} samples",
        before.len()
    );
    assert!(
        pushes.iter().any(|push| push.samples <= FRAME),
        "the audio after the loss is fed as it arrives"
    );
    assert_eq!((world.count("mic open"), world.count("mic close")), (1, 1));
    assert_eq!(world.count("notice NET-STREAM"), 1);
    assert_eq!(*world.speech_observed.lock().unwrap(), 1);
    assert_eq!(world.count("Error"), 0, "{:?}", world.log());
    assert_eq!(world.log().last().map(String::as_str), Some("Idle"));
}

#[test]
fn ec_1_1_text_finalized_by_the_cloud_is_kept_and_tinyasr_adds_only_the_rest() {
    const COVERED: usize = 2 * 16_000;
    for at_release in [false, true] {
        let fixture = Fixture::cloud(
            serde_json::json!({"mode": "cloud"}),
            &[PACK, VAD],
            vec![Socket {
                finals: [(1.0, "First part."), (2.0, "Second part.")].into(),
                breaks_after_finals: !at_release,
                fails_on_close: at_release,
                ..Socket::default()
            }],
        );
        let world = &fixture.world;
        world.script_tiny(TinyScript {
            on_samples: vec![(1, vec![commit("Local one.")])],
            on_finish: Some(vec![commit("Local two.")]),
            ..TinyScript::default()
        });
        let mut session = fixture.build();
        session.start().unwrap();
        dictate(&mut session, world, &speech("f2_long")[..8 * 16_000]);
        if at_release {
            assert!(world.tiny_opens().is_empty(), "nothing breaks yet");
        } else {
            // The loss reaches the runtime through the event forwarder, which
            // runs on another thread and may be a tick late.
            tick_until(&mut session, "the local engine", || {
                world.count("Listening local") == 1
            });
        }
        session.stop().unwrap();

        let text = "First part. Second part. Local one. Local two.";
        assert_eq!(world.injected(), [text], "at release: {at_release}");
        assert_eq!(
            world.count(&format!("final {text}")),
            1,
            "the HUD must show the same text"
        );
        assert_eq!(world.tiny_opens().len(), 1);
        assert_eq!(world.tiny_opens()[0].lang, "en");
        assert_eq!(world.count("failed NET-STREAM"), 0, "{:?}", world.log());
        assert_eq!(world.log().last().map(String::as_str), Some("Idle"));

        let heard = world.tiny_heard(0);
        assert!(
            world.tiny_pushes(0)[0].samples > FRAME,
            "the open speech is replayed in one feed"
        );
        if at_release {
            // The cloud accepted all the audio and finalized its first 2 s.
            let sent = *world.cloud_samples.lock().unwrap();
            assert!(sent > COVERED + 16_000, "{sent} samples sent");
            assert!(
                heard.abs_diff(sent - COVERED) <= 16_000 / 2,
                "only the audio the cloud left open is recognized again: \
                 {heard} heard, {sent} sent, {COVERED} finalized"
            );
        }
    }
}

#[test]
fn ec_1_1_a_lost_stream_in_a_language_without_a_pack_ends_in_error_then_idle() {
    let fixture = Fixture::cloud(
        serde_json::json!({"mode": "cloud", "asr": {"language": "fr"}}),
        &[PACK, VAD],
        vec![Socket {
            inbound: VecDeque::from([Err(Error::NetStream("reset".into()))]),
            ..Socket::default()
        }],
    );
    let world = &fixture.world;
    let mut session = fixture.build();
    session.start().unwrap();
    world.speak(&speech("f1_short"));
    tick_until(&mut session, "the failure", || world.count("Idle") == 1);
    let log = world.log();
    assert_eq!(
        log[log.len() - 3..],
        ["Error", "failed NET-STREAM", "Idle"],
        "{log:?}"
    );
    assert!(world.tiny_opens().is_empty(), "never another language");
    assert_eq!(world.count("mic close"), 1);
    assert!(world.injected().is_empty());
}

#[test]
fn fr_5_2_tinyasr_previews_reach_the_hud_while_listening() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
    let world = &fixture.world;
    world.script_tiny(TinyScript {
        on_samples: vec![
            (1, vec![partial("hel")]),
            (16_000, vec![partial("hello wor")]),
        ],
        on_finish: Some(vec![commit("hello world")]),
        ..TinyScript::default()
    });
    let mut session = fixture.build();
    session.start().unwrap();
    world.speak(&speech("f1_short"));
    tick_until(&mut session, "the second preview", || {
        world.count("partial hello wor") == 1
    });
    assert_eq!(world.count("partial hel"), 1);
    assert!(world.position("partial hel") < world.position("partial hello wor"));
    assert!(world.injected().is_empty(), "a preview is not typed");
    session.stop().unwrap();

    assert_eq!(world.injected(), ["hello world"]);
    assert!(world.position("partial hello wor") < world.position("final hello world"));
    assert_eq!(world.count("Listening local"), 1);
}

#[test]
fn fr_3_3_spoken_commands_edit_or_cancel_a_tinyasr_dictation() {
    let dictate = |enabled: bool, live: &[&str], last: &str| {
        let fixture = Fixture::new(
            serde_json::json!({"mode": "local", "commands": {"enabled": enabled}}),
            &[PACK, VAD],
        );
        let world = fixture.world.clone();
        world.script_tiny(TinyScript {
            // Every commit is one segment.
            on_samples: vec![(1, live.iter().map(|text| commit(text)).collect())],
            on_finish: Some(vec![commit(last)]),
            ..TinyScript::default()
        });
        let mut session = fixture.build();
        session.start().unwrap();
        world.speak(&speech("f1_short"));
        tick_until(&mut session, "the live segments", || {
            world.count("segment") == live.len()
        });
        session.stop().unwrap();
        world
    };

    let world = dictate(true, &["Keep this.", "Remove this."], "Scratch that.");
    assert_eq!(world.injected(), ["Keep this."], "{:?}", world.log());

    let world = dictate(true, &["Never mind."], "Cancel dictation.");
    assert!(world.injected().is_empty());
    assert!(world.position("cancelled") < world.position("Idle"));

    let world = dictate(false, &["Never mind."], "Cancel dictation.");
    assert_eq!(world.injected(), ["Never mind. Cancel dictation."]);
}

#[test]
fn fr_1_3_a_cancelled_tinyasr_session_ends_in_idle_and_the_next_one_starts_clean() {
    type End = fn(&mut TestLoop) -> Result<(), Error>;
    let ends: [(End, usize); 2] = [(SessionLoop::cancel, 1), (SessionLoop::cancel_silent, 0)];
    for (end, shown) in ends {
        let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
        let world = &fixture.world;
        world.script_tiny(TinyScript {
            on_samples: vec![(1, vec![partial("stale"), commit("Stale text.")])],
            on_finish: Some(vec![commit("Stale end.")]),
            ..TinyScript::default()
        });
        world.script_tiny(TinyScript {
            on_finish: Some(vec![commit("Fresh text.")]),
            ..TinyScript::default()
        });
        let mut session = fixture.build();
        session.start().unwrap();
        world.speak(&speech("f1_short"));
        tick_until(&mut session, "audio at the model", || {
            !world.tiny_pushes(0).is_empty()
        });
        end(&mut session).unwrap();

        assert_eq!(world.log().last().map(String::as_str), Some("Idle"));
        assert_eq!(world.count("Idle"), 1, "{:?}", world.log());
        assert_eq!(world.count("cancelled"), shown);
        assert_eq!((world.count("mic open"), world.count("mic close")), (1, 1));
        assert!(world.injected().is_empty());

        session.start().expect("the next session starts normally");
        assert_eq!(world.tiny_opens().len(), 2);
        assert_eq!(world.count("Listening local"), 2);
        world.speak(&speech("f1_short"));
        session.stop().unwrap();
        assert_eq!(
            world.injected(),
            ["Fresh text."],
            "nothing of the cancelled session may follow"
        );
        assert_eq!(world.count("final Fresh text."), 1);
    }
}

/// Production passes `RealBackend::sharing_models` here, so that every later
/// session reuses the models the first one loaded.
#[test]
fn t3_19_every_tinyasr_session_asks_for_a_backend_and_opens_the_same_files() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD, "small"]);
    let world = &fixture.world;
    let mut session = fixture.build();
    assert_eq!(
        world.tiny_backends(),
        0,
        "nothing is built before a session"
    );
    for started in 1..=3 {
        session.start().unwrap();
        assert_eq!(world.tiny_backends(), started);
        session.cancel().unwrap();
    }
    let opens = world.tiny_opens();
    assert_eq!(opens.len(), 3);
    assert!(opens.iter().all(|open| *open == opens[0]), "{opens:?}");
    assert_eq!(opens[0].asr, fixture.dir.path().join(PACK_FILE));
    assert_eq!(opens[0].vad, fixture.dir.path().join(VAD_FILE));
    assert_eq!((world.count("mic open"), world.count("mic close")), (3, 3));
    assert!(world.loaded_whisper_models().is_empty());
}

#[test]
fn t3_19_a_whisper_session_builds_no_tinyasr_backend() {
    let fixture = Fixture::new(
        serde_json::json!({"mode": "local", "asr": {"localEngine": "whisper"}}),
        &[PACK, VAD, "small"],
    );
    let mut session = fixture.build();
    for _ in 0..2 {
        session.start().unwrap();
        session.cancel().unwrap();
    }
    assert_eq!(fixture.world.tiny_backends(), 0);
    assert_eq!(fixture.world.count("load ggml-small.bin"), 1);
}

/// The voice gate drops silence; tinyasr needs it to end a sentence, so the
/// endpoint must reach the model as zero samples (brief, measured behaviour).
#[test]
fn t3_19_endpoint_silence_reaches_tinyasr_as_zero_samples() {
    const ENDPOINT: usize = 700 * 16;
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
    let world = &fixture.world;
    let mut session = fixture.build();
    session.start().unwrap();
    let mut audio = speech("f1_short");
    audio.extend(speech("silence_2s"));
    audio.extend(speech("f1_short"));
    world.speak(&audio);
    session.stop().unwrap();

    // Gated frames are at most 30 ms; the endpoint arrives as longer slices.
    let pushes = world.tiny_pushes(0);
    let silence: usize = pushes
        .iter()
        .filter(|push| push.all_zeros && push.samples > FRAME)
        .map(|push| push.samples)
        .sum();
    assert!(
        silence >= ENDPOINT && silence % ENDPOINT == 0,
        "700 ms of zeros per endpoint, got {silence} samples in {} pushes",
        pushes.len()
    );
    assert!(world.tiny_heard(0) > 2 * 16_000, "both sentences were fed");
    assert_eq!(world.injected(), ["tiny words"]);
}

// ---------------------------------------------------------------------------
// T3.19: engine-selection edge cases and the order in which a session opens
// its recognizer and the microphone.
// ---------------------------------------------------------------------------

/// Brief decision 3: tinyasr has no French, Whisper is installed, so Whisper
/// serves the session, in French, and the switch is logged as a warning.
#[test]
fn t3_19_a_language_outside_every_pack_is_served_by_installed_whisper_in_that_language() {
    let fixture = Fixture::new(
        serde_json::json!({
            "mode": "local", "asr": {"localEngine": "tinyasr", "language": "fr"},
        }),
        &[PACK, VAD, "small"],
    );
    let world = &fixture.world;
    let mut session = fixture.build();
    let while_starting = logged_during(|| session.start().unwrap());
    assert_eq!(
        world.log(),
        ["load ggml-small.bin", "mic open", "Listening local"],
        "Whisper serves the session and loads before the microphone opens"
    );
    assert!(
        while_starting.contains(" WARN "),
        "using the other local engine is a warning:\n{while_starting}"
    );
    world.speak(&speech("f1_short"));
    session.stop().unwrap();

    assert_eq!(world.injected(), ["words"]);
    assert!(world.tiny_opens().is_empty(), "never another language");
    assert_eq!(world.tiny_backends(), 0, "no tinyasr engine is built");
    let languages = world.languages.lock().unwrap().clone();
    assert!(!languages.is_empty(), "Whisper was configured");
    assert!(
        languages.iter().all(|code| code.as_deref() == Some("fr")),
        "Whisper must be told the configured language: {languages:?}"
    );
}

/// A pack that is installed but unreadable is a failure the user must see: it
/// is not papered over by the other local engine.
#[test]
fn t3_19_a_corrupt_pack_fails_with_asr_load_and_whisper_does_not_take_over() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD, "small"]);
    std::fs::write(fixture.dir.path().join(PACK_FILE), CORRUPT).unwrap();
    let world = &fixture.world;
    let mut session = fixture.build();
    for attempt in 1..=2 {
        assert_eq!(session.start().unwrap_err().code(), "ASR-LOAD");
        assert_eq!(world.count(TINY_OPEN_EN), attempt);
        let log = world.log();
        assert_eq!(
            log[log.len() - 4..],
            [TINY_OPEN_EN, "Error", "failed ASR-LOAD", "Idle"],
            "attempt {attempt}: {log:?}"
        );
    }
    assert!(
        world.loaded_whisper_models().is_empty(),
        "Whisper must not take over from a pack that cannot be loaded: {:?}",
        world.log()
    );
    assert_eq!(world.count("mic open"), 0, "nothing is recorded");
    assert!(world.injected().is_empty());
}

/// The same rule when the pack is needed as the EC-1.1 fallback.
#[test]
fn ec_1_1_a_corrupt_pack_ends_a_lost_stream_in_error_and_whisper_does_not_take_over() {
    let fixture = Fixture::cloud(
        serde_json::json!({"mode": "cloud"}),
        &[PACK, VAD, "small"],
        vec![Socket {
            inbound: VecDeque::from([Err(Error::NetStream("reset".into()))]),
            ..Socket::default()
        }],
    );
    std::fs::write(fixture.dir.path().join(PACK_FILE), CORRUPT).unwrap();
    let world = &fixture.world;
    let mut session = fixture.build();
    session.start().unwrap();
    world.speak(&speech("f1_short"));
    tick_until(&mut session, "the failure", || world.count("Idle") == 1);

    let log = world.log();
    assert_eq!(
        log[log.len() - 3..],
        ["Error", "failed NET-STREAM", "Idle"],
        "{log:?}"
    );
    assert_eq!(world.count(TINY_OPEN_EN), 1, "the pack was tried: {log:?}");
    assert!(world.loaded_whisper_models().is_empty(), "{log:?}");
    assert_eq!((world.count("mic open"), world.count("mic close")), (1, 1));
    assert!(world.injected().is_empty());
}

/// `asr.language` is a free string; an empty or blank one is "auto".
#[test]
fn t3_19_an_empty_language_setting_behaves_as_auto_for_every_engine() {
    for language in ["", "  "] {
        let asr = |engine: &str| serde_json::json!({"localEngine": engine, "language": language});

        // tinyasr: "auto" is English.
        let fixture = Fixture::new(
            serde_json::json!({"mode": "local", "asr": asr("tinyasr")}),
            &[PACK, VAD],
        );
        fixture.build().start().unwrap();
        assert_eq!(
            fixture.world.log(),
            [TINY_OPEN_EN, "mic open", "Listening local"],
            "tinyasr with language {language:?}"
        );

        // Whisper: the language is left to detection.
        let fixture = Fixture::new(
            serde_json::json!({"mode": "local", "asr": asr("whisper")}),
            &["small"],
        );
        let mut session = fixture.build();
        session.start().unwrap();
        fixture.world.speak(&speech("f1_short"));
        session.stop().unwrap();
        let languages = fixture.world.languages.lock().unwrap().clone();
        assert!(!languages.is_empty(), "Whisper was configured");
        assert!(
            languages.iter().all(Option::is_none),
            "Whisper with language {language:?} detects the language: {languages:?}"
        );

        // Cloud: detection is requested, no language is named.
        let fixture = Fixture::cloud(
            serde_json::json!({"mode": "cloud", "asr": asr("tinyasr")}),
            &[],
            vec![Socket::default()],
        );
        fixture.build().start().unwrap();
        let log = fixture.world.log();
        let request = log
            .iter()
            .find(|line| line.starts_with("connect "))
            .unwrap_or_else(|| panic!("no connection attempt in {log:?}"));
        assert!(
            request.contains("detect_language=true") && !request.contains("&language="),
            "cloud with language {language:?}: {request}"
        );
    }
}

/// What the provider hands to the recognizer's `start`.
#[test]
fn t3_19_a_tinyasr_session_is_configured_with_the_pack_id_and_its_one_language() {
    // (settings, installed, local model, language)
    let cases: [(serde_json::Value, &[&str], &str, Option<&str>); 5] = [
        (
            serde_json::json!({"mode": "local"}),
            &[PACK, VAD, "small"],
            PACK,
            Some("en"),
        ),
        (
            serde_json::json!({"mode": "local", "asr": {"language": "es-MX"}}),
            &[PACK, VAD, "small"],
            PACK,
            Some("es"),
        ),
        // The Whisper tier names itself and leaves "auto" to detection.
        (
            serde_json::json!({"mode": "local", "asr": {"localEngine": "whisper"}}),
            &[PACK, VAD, "small"],
            "small",
            None,
        ),
        // Whisper standing in for tinyasr is configured as Whisper.
        (
            serde_json::json!({"mode": "local", "asr": {"language": "fr"}}),
            &[PACK, VAD, "small"],
            "small",
            Some("fr"),
        ),
        // tinyasr standing in for Whisper is configured as tinyasr.
        (
            serde_json::json!({"mode": "local", "asr": {"localEngine": "whisper"}}),
            &[PACK, VAD],
            PACK,
            Some("en"),
        ),
    ];
    for (settings, installed, model, language) in cases {
        let case = format!("{settings} with {installed:?} installed");
        let fixture = Fixture::new(settings, installed);
        let selected = fixture
            .engines()
            .select(&fixture.settings())
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(selected.mode, EngineMode::Local, "{case}");
        assert_eq!(selected.config.local_model, model, "{case}");
        assert_eq!(selected.config.language.as_deref(), language, "{case}");
        assert!(!selected.config.translate_to_english, "{case}");
    }

    // The EC-1.1 fallback of a cloud session gets the same configuration.
    let fixture = Fixture::cloud(
        serde_json::json!({"mode": "cloud", "asr": {"language": "pt-BR"}}),
        &[PACK, VAD],
        vec![],
    );
    let mut engines = fixture.engines();
    let cloud = engines.select(&fixture.settings()).unwrap();
    assert_eq!(cloud.mode, EngineMode::Cloud);
    assert_eq!(cloud.config.language.as_deref(), Some("pt-BR"));
    let fallback = engines.local_fallback(&fixture.settings()).unwrap();
    assert_eq!(fallback.mode, EngineMode::Local);
    assert_eq!(fallback.config.local_model, PACK);
    assert_eq!(fallback.config.language.as_deref(), Some("pt"));
}

/// A local engine loads its model before anything is recorded, so a model
/// that cannot be loaded never opens the microphone. A cloud session opens
/// the microphone first: what is said while the websocket connects must wait
/// in the capture queue instead of being lost.
#[test]
fn t3_19_local_sessions_load_before_the_microphone_and_cloud_sessions_connect_after_it() {
    let installed = [PACK, VAD, "small"];
    for (engine, loads) in [
        ("tinyasr", TINY_OPEN_EN),
        ("whisper", "load ggml-small.bin"),
    ] {
        let fixture = Fixture::new(
            serde_json::json!({"mode": "local", "asr": {"localEngine": engine}}),
            &installed,
        );
        fixture.build().start().unwrap();
        assert_eq!(
            fixture.world.log(),
            [loads, "mic open", "Listening local"],
            "{engine}: the recognizer is ready before the microphone opens"
        );
    }

    let fixture = Fixture::cloud(
        serde_json::json!({"mode": "cloud"}),
        &installed,
        vec![Socket::default()],
    );
    fixture.build().start().unwrap();
    let log = fixture.world.log();
    assert_eq!(log.len(), 3, "{log:?}");
    assert_eq!(log[0], "mic open", "{log:?}");
    assert!(log[1].starts_with("connect "), "{log:?}");
    assert_eq!(log[2], "Listening cloud", "{log:?}");
}

#[test]
fn fr_1_2_speech_during_the_cloud_connect_is_recorded_and_reaches_the_provider() {
    let fixture = Fixture::cloud(
        serde_json::json!({"mode": "cloud"}),
        &[],
        vec![Socket {
            transcript: "hello world",
            ..Socket::default()
        }],
    );
    let world = &fixture.world;
    // The user starts talking while the websocket is still connecting, and
    // says nothing after it.
    *world.said_while_connecting.lock().unwrap() = Some(speech("f1_short"));
    let mut session = fixture.build();
    session.start().unwrap();
    session.stop().unwrap();

    assert_eq!(world.count("speech lost: the microphone is closed"), 0);
    let sent = *world.cloud_samples.lock().unwrap();
    assert!(
        sent > 16_000,
        "the speech during the connect must be sent, got {sent} samples"
    );
    assert_eq!(world.injected(), ["hello world"]);
    assert_eq!(*world.speech_observed.lock().unwrap(), 1);
}

/// The cost of that order, pinned as it is: a cloud session that cannot
/// connect has opened the microphone, and closes it again before it reports.
#[test]
fn fr_1_2_a_cloud_session_that_cannot_connect_closes_the_microphone_it_opened() {
    let fixture = Fixture::cloud(serde_json::json!({"mode": "cloud"}), &[], vec![]);
    let world = &fixture.world;
    let mut session = fixture.build();
    assert_eq!(session.start().unwrap_err().code(), "NET-STREAM");
    let log = world.log();
    assert_eq!(log[0], "mic open", "{log:?}");
    assert!(log[1].starts_with("connect "), "{log:?}");
    assert_eq!(
        log[2..],
        ["mic close", "Error", "failed NET-STREAM", "Idle"],
        "{log:?}"
    );
    assert!(world.injected().is_empty());
}

// ---------------------------------------------------------------------------
// T3.19 review: a tinyasr model that dies mid-session. The dictation must end
// in an error, never as silence or as text that stops where the model died.
// ---------------------------------------------------------------------------

#[test]
fn t3_19_a_tinyasr_model_that_dies_while_listening_ends_the_session_in_error_then_idle() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
    let world = &fixture.world;
    world.script_tiny(TinyScript {
        on_samples: vec![(1, vec![commit("Only the start.")])],
        push_fails_at: Some(8_000),
        ..TinyScript::default()
    });
    let mut session = fixture.build();
    session.start().unwrap();
    world.speak(&speech("f2_long"));
    // No release: the session loop notices by itself.
    tick_until(&mut session, "the failure", || world.count("Idle") == 1);

    let log = lifecycle(world);
    assert_eq!(
        &log[log.len() - 4..],
        ["mic close", "Error", "failed ASR-LOAD", "Idle"],
        "{log:?}"
    );
    assert_eq!(world.count("silence"), 0, "{log:?}");
    assert!(
        !log.iter().any(|line| line.starts_with("final ")),
        "{log:?}"
    );
    assert!(world.injected().is_empty(), "a cut-off dictation was typed");

    // The next dictation gets a new engine and works.
    session.start().expect("the next session starts");
    world.speak(&speech("f1_short"));
    session.stop().unwrap();
    assert_eq!(world.injected(), ["tiny words"]);
}

#[test]
fn t3_19_a_tinyasr_model_that_dies_at_the_release_fails_the_stop_and_types_nothing() {
    for (case, script) in [
        (
            "in the last pushes",
            TinyScript {
                on_samples: vec![(1, vec![commit("Only the start.")])],
                // More than a whole second of speech: reached during `stop`
                // at the latest, whatever was pushed while listening.
                push_fails_at: Some(16_000),
                ..TinyScript::default()
            },
        ),
        (
            "in finish",
            TinyScript {
                on_samples: vec![(1, vec![commit("Only the start.")])],
                finish_fails: true,
                ..TinyScript::default()
            },
        ),
    ] {
        let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
        let world = &fixture.world;
        world.script_tiny(script);
        let mut session = fixture.build();
        session.start().unwrap();
        world.speak(&speech("f2_long"));
        let stopped = session.stop();
        let log = lifecycle(world);
        assert_eq!(stopped.unwrap_err().code(), "ASR-LOAD", "{case}");
        assert_eq!(world.count("failed ASR-LOAD"), 1, "{case}: {log:?}");
        assert_eq!(
            &log[log.len() - 3..],
            ["Error", "failed ASR-LOAD", "Idle"],
            "{case}: {log:?}"
        );
        assert_eq!(world.count("silence"), 0, "{case}: {log:?}");
        assert!(
            !log.iter().any(|line| line.starts_with("final ")),
            "{case}: {log:?}"
        );
        assert!(world.injected().is_empty(), "{case}: text was typed");
        assert_eq!((world.count("mic open"), world.count("mic close")), (1, 1));
    }
}

/// The download checksum does not protect a file that is replaced later, so
/// the engine is handed what the manifest says the installed files must be.
#[test]
fn t3_19_a_tinyasr_session_is_opened_with_the_manifest_checksums_of_its_files() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
    let manager = ModelManager::new(fixture.dir.path()).unwrap();
    let unpacked = |id: &str| {
        let models = &manager.manifest().models;
        let entry = models.iter().find(|model| model.id == id).unwrap();
        entry.unpacked_sha256.clone()
    };
    let (pack, vad) = (unpacked(PACK), unpacked(VAD));
    assert!(pack.is_some() && vad.is_some() && pack != vad);

    let mut session = fixture.build();
    session.start().unwrap();
    session.cancel().unwrap();

    let opened = fixture.world.tiny.lock().unwrap().opened_files.clone();
    assert_eq!(
        opened,
        [TinyFiles {
            asr: fixture.dir.path().join(PACK_FILE),
            vad: fixture.dir.path().join(VAD_FILE),
            asr_sha256: pack,
            vad_sha256: vad,
        }]
    );
}

// ---------------------------------------------------------------------------
// T3.19 review: `finalize` is bounded and can be cancelled. The model double
// is held inside `finish` until the test lets it go, so no bound here races
// with a slow machine.
// ---------------------------------------------------------------------------

/// Releases the held model double when the test ends, also when it fails.
struct ReleaseTinyFinish<'a>(&'a World);

impl Drop for ReleaseTinyFinish<'_> {
    fn drop(&mut self) {
        self.0.release_tiny_finish();
    }
}

#[test]
fn t3_19_a_tinyasr_model_that_hangs_at_the_release_ends_in_asr_slow_then_idle() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
    let world = &fixture.world;
    // The next session of this test must finish within the same bound, so it
    // is not shorter than 3 s.
    *world.tiny_limits.lock().unwrap() = Some(TinyLimits {
        finalize_base: Duration::from_secs(3),
        ..TinyLimits::default()
    });
    let mut session = fixture.build();
    session.start().unwrap();
    world.speak(&speech("f1_short"));
    world.hold_tiny_finish();
    let release = ReleaseTinyFinish(world);

    let error = session.stop().expect_err("the model never finished");
    assert_eq!(error.code(), "ASR-SLOW");
    let log = lifecycle(world);
    assert_eq!(
        &log[log.len() - 5..],
        [
            "Finalizing",
            "mic close",
            "Error",
            "failed ASR-SLOW",
            "Idle"
        ],
        "{log:?}"
    );
    assert!(world.injected().is_empty());

    // The session thread is free again: the next dictation works, while the
    // old model call is still stuck and also after it returns.
    world.wait_for_tiny_finish(1);
    session.start().expect("the next session starts");
    world.speak(&speech("f1_short"));
    drop(release);
    session.stop().expect("the next session finishes");
    assert_eq!(world.injected(), ["tiny words"]);
    assert_eq!(world.count("failed ASR-SLOW"), 1);
}

/// Esc while "Finalizing": the request must not wait for the model.
#[test]
fn fr_1_3_cancel_ends_a_session_that_is_still_finalizing() {
    let fixture = Arc::new(Fixture::new(
        serde_json::json!({"mode": "local"}),
        &[PACK, VAD],
    ));
    let world = &fixture.world;
    // Far beyond every deadline of this test: only the cancel can end it.
    *world.tiny_limits.lock().unwrap() = Some(TinyLimits {
        finalize_base: Duration::from_secs(600),
        ..TinyLimits::default()
    });
    let builder = Arc::clone(&fixture);
    let runtime = Arc::new(SessionRuntime::spawn(move || Ok(builder.build())));
    runtime.start_dictation().unwrap();
    world.speak(&speech("f1_short"));
    world.hold_tiny_finish();
    let release = ReleaseTinyFinish(world);

    let (stopped_tx, stopped) = std::sync::mpsc::channel();
    let stopping = Arc::clone(&runtime);
    std::thread::spawn(move || stopped_tx.send(stopping.stop_dictation()));
    world.wait_for_tiny_finish(1);
    assert!(stopped.try_recv().is_err(), "the stop waits for the model");

    let (cancelled_tx, cancelled) = std::sync::mpsc::channel();
    let cancelling = Arc::clone(&runtime);
    std::thread::spawn(move || cancelled_tx.send(cancelling.cancel_dictation()));
    let wait = Duration::from_secs(10);
    cancelled
        .recv_timeout(wait)
        .expect("the cancel is served while the model still finalizes")
        .expect("the cancel succeeds");
    stopped
        .recv_timeout(wait)
        .expect("the stop returns once the session is cancelled")
        .expect("a cancelled stop is not a failure");

    let log = lifecycle(world);
    assert_eq!(
        &log[log.len() - 4..],
        ["Finalizing", "mic close", "cancelled", "Idle"],
        "{log:?}"
    );
    assert_eq!(world.count("Idle"), 1, "{log:?}");
    assert_eq!(world.count("Error"), 0, "{log:?}");
    assert!(world.injected().is_empty());

    // The next dictation is not affected by the cancel, by the model call
    // that is still stuck, or by its late return.
    runtime.start_dictation().expect("the next session starts");
    world.speak(&speech("f1_short"));
    drop(release);
    runtime.stop_dictation().expect("the next session finishes");
    assert_eq!(world.injected(), ["tiny words"]);
    // A second Esc with nothing to cancel behaves as before.
    runtime.toggle_dictation().unwrap();
    runtime.cancel_dictation().unwrap();
    assert_eq!(world.injected().len(), 1);
}

/// EC-1.1 onto tinyasr: the gate dropped the pause between two sentences, so
/// the replay must give it back to the model as zeros, between the sentences.
#[test]
fn ec_1_1_the_replay_onto_tinyasr_contains_the_pause_between_two_sentences() {
    const ENDPOINT: usize = 700 * 16;
    let fixture = Fixture::cloud(
        serde_json::json!({"mode": "cloud"}),
        &[PACK, VAD],
        vec![Socket {
            fails_on_close: true,
            ..Socket::default()
        }],
    );
    let world = &fixture.world;
    let mut session = fixture.build();
    session.start().unwrap();
    let mut audio = speech("f1_short");
    audio.extend(speech("silence_2s"));
    audio.extend(speech("f1_short"));
    world.speak(&audio);
    // The stream is lost at the release: everything tinyasr hears is replay.
    session.stop().unwrap();
    assert_eq!(world.injected(), ["tiny words"]);

    // Endpoint zeros arrive in slices longer than a frame.
    let pushes = world.tiny_pushes(0);
    let is_pause = |push: &TinyPush| push.all_zeros && push.samples > FRAME;
    let first_pause = pushes.iter().position(is_pause);
    let first_pause = first_pause.unwrap_or_else(|| panic!("no pause in the replay: {pushes:?}"));
    let speech_in = |pushes: &[TinyPush]| -> usize {
        let speech = pushes.iter().filter(|push| !push.all_zeros);
        speech.map(|push| push.samples).sum()
    };
    let pause: usize = pushes[first_pause..]
        .iter()
        .take_while(|push| is_pause(push))
        .map(|push| push.samples)
        .sum();
    assert_eq!(pause, ENDPOINT, "one pause of 700 ms: {pushes:?}");
    let before = speech_in(&pushes[..first_pause]);
    let after = speech_in(&pushes[first_pause..]);
    assert!(
        before > 16_000 && after > 16_000,
        "a sentence on each side of the pause, got {before} and {after} samples"
    );
}

// ---------------------------------------------------------------------------
// T3.19 review: the first local dictation after launch lost its opening
// words, because the pack was loaded at the key press, before the microphone
// opened. The runtime now asks the provider to load it ahead of time, on a
// thread of its own, when tinyasr is what a local session would run on.
//
// Absence is proved without waiting: the provider asks for a backend on the
// calling thread before it starts the warm-up thread, so "no backend was
// built" is final the moment `tick` returns.
// ---------------------------------------------------------------------------

/// Checks on every idle round, so no test waits for an interval.
const EVERY_ROUND: Duration = Duration::ZERO;
const NEVER_AGAIN: Duration = Duration::from_secs(3_600);

fn pack_files(fixture: &Fixture) -> TinyFiles {
    let manager = ModelManager::new(fixture.dir.path()).unwrap();
    let unpacked = |id: &str| {
        let models = &manager.manifest().models;
        let entry = models.iter().find(|model| model.id == id).unwrap();
        entry.unpacked_sha256.clone()
    };
    TinyFiles {
        asr: fixture.dir.path().join(PACK_FILE),
        vad: fixture.dir.path().join(VAD_FILE),
        asr_sha256: unpacked(PACK),
        vad_sha256: unpacked(VAD),
    }
}

fn idle_rounds(session: &mut TestLoop, rounds: usize) {
    for _ in 0..rounds {
        session.tick();
    }
}

#[test]
fn t3_19_the_idle_runtime_warms_the_installed_pack_once_and_records_nothing() {
    for (case, settings) in [
        ("local mode", serde_json::json!({"mode": "local"})),
        ("auto mode", serde_json::json!({"mode": "auto"})),
        (
            "whisper configured but not installed",
            serde_json::json!({"mode": "local", "asr": {"localEngine": "whisper"}}),
        ),
    ] {
        let fixture = Fixture::new(settings, &[PACK, VAD]);
        let world = &fixture.world;
        let mut session = fixture.build();
        session.enable_prewarm(EVERY_ROUND);
        assert_eq!(world.tiny_backends(), 0, "{case}: nothing before a round");
        idle_rounds(&mut session, 50);
        world.wait_for_tiny_warms(1);

        let warms = world.tiny_warms();
        assert_eq!(warms.len(), 1, "{case}");
        assert_eq!(warms[0].0, pack_files(&fixture), "{case}");
        assert!(warms[0].1 >= 1, "{case}: {} threads", warms[0].1);
        assert_eq!(world.tiny_backends(), 1, "{case}: one warm-up, once");
        assert!(
            world.tiny_opens().is_empty(),
            "{case}: no session is opened"
        );
        assert_eq!(
            world.log(),
            Vec::<String>::new(),
            "{case}: no microphone, no session state, no event"
        );

        // The session after it opens the same files with the same threads,
        // which is what makes the warmed models the ones it finds.
        session.start().unwrap();
        let opens = world.tiny_opens();
        assert_eq!(opens[0].threads, warms[0].1, "{case}");
        assert_eq!(
            world.tiny.lock().unwrap().opened_files[0],
            warms[0].0,
            "{case}"
        );
        session.cancel().unwrap();
        idle_rounds(&mut session, 50);
        assert_eq!(world.tiny_backends(), 2, "{case}: not warmed again");
    }
}

#[test]
fn t3_19_nothing_is_warmed_without_a_pack_or_when_whisper_serves_local_sessions() {
    for (case, settings, installed) in [
        (
            "nothing installed",
            serde_json::json!({"mode": "local"}),
            &[][..],
        ),
        (
            "only the pack, without its VAD file",
            serde_json::json!({"mode": "local"}),
            &[PACK][..],
        ),
        (
            "whisper configured and installed",
            serde_json::json!({"mode": "local", "asr": {"localEngine": "whisper"}}),
            &[PACK, VAD, "small"][..],
        ),
        (
            "a language outside the pack, served by whisper",
            serde_json::json!({"mode": "local", "asr": {"language": "fr"}}),
            &[PACK, VAD, "small"][..],
        ),
    ] {
        let fixture = Fixture::new(settings, installed);
        let world = &fixture.world;
        let mut session = fixture.build();
        session.enable_prewarm(EVERY_ROUND);
        idle_rounds(&mut session, 50);
        assert_eq!(world.tiny_backends(), 0, "{case}");
        assert_eq!(world.log(), Vec::<String>::new(), "{case}");
        assert!(world.loaded_whisper_models().is_empty(), "{case}");
    }
}

/// Warming is opt-in for the production runtime: a loop that was not asked
/// to never builds a backend outside a session.
#[test]
fn t3_19_a_runtime_that_was_not_asked_to_warm_loads_nothing_while_idle() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
    let mut session = fixture.build();
    idle_rounds(&mut session, 50);
    assert_eq!(fixture.world.tiny_backends(), 0);
}

#[test]
fn t3_19_a_failed_warm_up_is_only_logged_and_the_next_session_reports_for_itself() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
    let world = &fixture.world;
    let pack = fixture.dir.path().join(PACK_FILE);
    std::fs::write(&pack, CORRUPT).unwrap();
    let mut session = fixture.build();
    session.enable_prewarm(EVERY_ROUND);
    idle_rounds(&mut session, 50);
    world.wait_for_tiny_warms(1);
    idle_rounds(&mut session, 50);
    assert_eq!(world.tiny_backends(), 1, "a failed warm-up is not repeated");
    assert_eq!(world.log(), Vec::<String>::new(), "no error is shown");

    // Still corrupt: the session start is what reports it.
    assert_eq!(session.start().unwrap_err().code(), "ASR-LOAD");
    // Repaired: the failed warm-up left nothing behind that prevents it.
    std::fs::write(&pack, b"model").unwrap();
    session
        .start()
        .expect("the session starts once the pack loads");
    world.speak(&speech("f1_short"));
    session.stop().unwrap();
    assert_eq!(world.injected(), ["tiny words"]);
}

/// The first dictation after onboarding: the pack arrives while the app runs.
#[test]
fn t3_19_a_pack_installed_while_the_app_runs_is_warmed_at_the_next_check() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[]);
    let world = &fixture.world;
    let mut session = fixture.build();
    session.enable_prewarm(EVERY_ROUND);
    idle_rounds(&mut session, 50);
    assert_eq!(world.tiny_backends(), 0);

    for file in [PACK_FILE, VAD_FILE] {
        std::fs::write(fixture.dir.path().join(file), b"model").unwrap();
    }
    idle_rounds(&mut session, 50);
    world.wait_for_tiny_warms(1);
    assert_eq!(world.tiny_backends(), 1);
    assert_eq!(world.tiny_warms()[0].0, pack_files(&fixture));

    // With a long interval the check after the first one is not due yet.
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[]);
    let mut session = fixture.build();
    session.enable_prewarm(NEVER_AGAIN);
    idle_rounds(&mut session, 2);
    for file in [PACK_FILE, VAD_FILE] {
        std::fs::write(fixture.dir.path().join(file), b"model").unwrap();
    }
    idle_rounds(&mut session, 50);
    assert_eq!(fixture.world.tiny_backends(), 0);
}

/// Through the thread production runs: nobody calls `tick` here.
#[test]
fn t3_19_the_runtime_thread_warms_the_pack_by_itself_without_a_request() {
    let fixture = Arc::new(Fixture::new(
        serde_json::json!({"mode": "local"}),
        &[PACK, VAD],
    ));
    let builder = Arc::clone(&fixture);
    let runtime = SessionRuntime::spawn(move || {
        let mut session = builder.build();
        session.enable_prewarm(NEVER_AGAIN);
        Ok(session)
    });
    let world = &fixture.world;
    world.wait_for_tiny_warms(1);
    assert_eq!(world.tiny_warms()[0].0, pack_files(&fixture));
    assert_eq!(world.log(), Vec::<String>::new());

    runtime.start_dictation().unwrap();
    world.speak(&speech("f1_short"));
    runtime.stop_dictation().unwrap();
    assert_eq!(world.injected(), ["tiny words"]);
    assert_eq!(world.tiny_warms().len(), 1);
}

// ---------------------------------------------------------------------------
// T3.19 follow-up review.
// ---------------------------------------------------------------------------

const DOWNGRADE_IGNORED: &str = "ignoring the automatic model downgrade";

/// N2: `asr.effectiveLocalModel` names a Whisper model that is gone. A
/// session start says so; the idle recheck, which runs every few seconds for
/// as long as the app does, must not.
#[test]
fn t3_19_the_idle_recheck_logs_nothing_about_a_missing_whisper_downgrade() {
    let asr = |engine: &str| {
        serde_json::json!({
            "localEngine": engine, "localModel": "medium", "effectiveLocalModel": "small",
        })
    };
    for (case, engine, installed) in [
        ("whisper configured", "whisper", &["medium"][..]),
        ("whisper for a missing pack", "tinyasr", &["medium"][..]),
        (
            "whisper configured, the pack installed too",
            "whisper",
            &["medium", PACK, VAD][..],
        ),
    ] {
        let settings = serde_json::json!({"mode": "local", "asr": asr(engine)});
        let fixture = Fixture::new(settings, installed);
        let mut session = fixture.build();
        session.enable_prewarm(EVERY_ROUND);
        let idle = logged_during(|| idle_rounds(&mut session, 200));
        assert_eq!(idle, "", "{case}: 200 idle rechecks logged something");
        assert_eq!(fixture.world.tiny_backends(), 0, "{case}");

        let started = logged_during(|| session.start().unwrap());
        assert_eq!(
            started.matches(DOWNGRADE_IGNORED).count(),
            1,
            "{case}: the session start warns once, got: {started}"
        );
        assert_eq!(fixture.world.count("load ggml-medium.bin"), 1, "{case}");
    }
}

/// N2: the same recheck where tinyasr stands in for a Whisper engine that
/// has nothing installed, with the stale downgrade still stored.
#[test]
fn t3_19_the_idle_recheck_is_silent_when_tinyasr_stands_in_for_whisper() {
    let asr = serde_json::json!({"localEngine": "whisper", "effectiveLocalModel": "small"});
    let settings = serde_json::json!({"mode": "local", "asr": asr});
    let fixture = Fixture::new(settings, &[PACK, VAD]);
    let mut session = fixture.build();
    session.enable_prewarm(EVERY_ROUND);
    let idle = logged_during(|| idle_rounds(&mut session, 200));
    assert_eq!(idle, "", "200 idle rechecks logged something");
    fixture.world.wait_for_tiny_warms(1);
    assert_eq!(fixture.world.tiny_backends(), 1, "the pack is still warmed");
}

/// N7: a pack that failed to load is downloaded again. The new files have
/// the paths and the checksums of the old ones, so only the files on disk
/// tell that another warm-up is worthwhile.
#[test]
fn t3_19_a_failed_warm_up_is_tried_again_once_the_files_on_disk_change() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
    let world = &fixture.world;
    let pack = fixture.dir.path().join(PACK_FILE);
    std::fs::write(&pack, CORRUPT).unwrap();
    let mut session = fixture.build();
    session.enable_prewarm(EVERY_ROUND);
    idle_rounds(&mut session, 50);
    world.wait_for_tiny_warms(1);
    idle_rounds(&mut session, 50);
    assert_eq!(world.tiny_backends(), 1, "unchanged files are not retried");

    // Repaired: another size, so the change shows whatever the clock says.
    std::fs::write(&pack, b"model").unwrap();
    tick_until(&mut session, "a warm-up of the repaired pack", || {
        world.tiny_warms().len() == 2
    });
    assert_eq!(world.tiny_warms()[1].0, pack_files(&fixture));
    idle_rounds(&mut session, 200);
    assert_eq!(
        world.tiny_backends(),
        2,
        "a loaded pack is not warmed again"
    );
    assert_eq!(world.log(), Vec::<String>::new(), "nothing is shown");
}

/// A warm-up whose thread the system refused to start has not been tried:
/// the next check tries it again, though the files are the same.
#[test]
fn t3_19_a_warm_up_whose_thread_does_not_start_is_tried_again_at_the_next_check() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
    let world = &fixture.world;
    let mut engines = fixture.engines();
    let mut refusals = 2;
    engines.set_warm_up_spawner(move |warm_up| {
        if refusals > 0 {
            refusals -= 1;
            return Err(std::io::ErrorKind::WouldBlock.into());
        }
        warm_up();
        Ok(())
    });
    let settings = fixture.settings();
    for check in 1..=2 {
        let logged = logged_during(|| engines.prewarm(&settings));
        assert!(
            logged.contains("the tinyasr warm-up thread did not start"),
            "check {check}: {logged}"
        );
        assert!(world.tiny_warms().is_empty(), "check {check}");
    }

    engines.prewarm(&settings);
    assert_eq!(
        world.tiny_warms().len(),
        1,
        "the third check warms the pack"
    );
    assert_eq!(world.tiny_warms()[0].0, pack_files(&fixture));
    for _ in 0..50 {
        engines.prewarm(&settings);
    }
    assert_eq!(world.tiny_warms().len(), 1, "and no check after it");
}

/// N7: a pack that is still damaged after it changed costs one more attempt,
/// not one per recheck.
#[test]
fn t3_19_a_pack_that_stays_damaged_is_warmed_once_per_change_on_disk() {
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
    let world = &fixture.world;
    let vad = fixture.dir.path().join(VAD_FILE);
    std::fs::write(fixture.dir.path().join(PACK_FILE), CORRUPT).unwrap();
    let mut session = fixture.build();
    session.enable_prewarm(EVERY_ROUND);
    idle_rounds(&mut session, 50);
    world.wait_for_tiny_warms(1);

    // The other file of the pack changes; the pack itself stays corrupt.
    std::fs::write(&vad, b"another model").unwrap();
    tick_until(&mut session, "a second warm-up", || {
        world.tiny_warms().len() == 2
    });
    idle_rounds(&mut session, 200);
    assert_eq!(
        world.tiny_backends(),
        2,
        "one attempt per state of the files"
    );
}

fn wait_for_log(world: &World, entry: &str, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while world.count(entry) < count {
        let log = world.log();
        assert!(
            Instant::now() < deadline,
            "no {count}. \"{entry}\" in 10 s: {log:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// N1: the hotkey route. The key release and Esc arrive one after the other
/// on the bridge's single thread, so the bridge must hand the cancel on while
/// the stop of the key release is still waiting for the model.
#[test]
fn fr_1_3_escape_after_the_key_release_cancels_a_finalizing_session_through_the_hotkey_bridge() {
    use whisperspree_lib::hotkey::{spawn_action_bridge, HotkeyAction};
    let fixture = Arc::new(Fixture::new(
        serde_json::json!({"mode": "local"}),
        &[PACK, VAD],
    ));
    let world = &fixture.world;
    // Far beyond every deadline of this test: only the cancel can end it.
    *world.tiny_limits.lock().unwrap() = Some(TinyLimits {
        finalize_base: Duration::from_secs(600),
        ..TinyLimits::default()
    });
    let builder = Arc::clone(&fixture);
    let runtime = Arc::new(SessionRuntime::spawn(move || Ok(builder.build())));
    let (actions, receiver) = std::sync::mpsc::channel();
    let bridge = spawn_action_bridge(runtime, receiver);

    actions.send(HotkeyAction::Start).unwrap();
    wait_for_log(world, "Listening local", 1);
    world.speak(&speech("f1_short"));
    world.hold_tiny_finish();
    let release = ReleaseTinyFinish(world);
    actions.send(HotkeyAction::Stop).unwrap();
    world.wait_for_tiny_finish(1);
    actions.send(HotkeyAction::Cancel).unwrap();
    wait_for_log(world, "Idle", 1);

    let log = lifecycle(world);
    assert_eq!(
        &log[log.len() - 4..],
        ["Finalizing", "mic close", "cancelled", "Idle"],
        "{log:?}"
    );
    assert_eq!(world.count("Error"), 0, "{log:?}");
    assert!(world.injected().is_empty());

    // The next press and release dictate as usual.
    actions.send(HotkeyAction::Start).unwrap();
    wait_for_log(world, "Listening local", 2);
    world.speak(&speech("f1_short"));
    drop(release);
    actions.send(HotkeyAction::Stop).unwrap();
    drop(actions);
    bridge.join().unwrap();
    assert_eq!(world.injected(), ["tiny words"]);
    assert_eq!(world.count("Idle"), 2);
}

/// N1: a queued stop keeps its place: the requests made after it are served
/// after it, and its result is the one a waiting stop would have returned.
#[test]
fn fr_1_3_a_queued_stop_runs_before_the_requests_made_after_it() {
    let fixture = Arc::new(Fixture::new(
        serde_json::json!({"mode": "local"}),
        &[PACK, VAD],
    ));
    let world = &fixture.world;
    let builder = Arc::clone(&fixture);
    let runtime = SessionRuntime::spawn(move || Ok(builder.build()));
    runtime.start_dictation().unwrap();
    world.speak(&speech("f1_short"));
    let stopped = runtime.stop_dictation_queued();
    // Queued behind the stop: it starts the next session, not a second one.
    runtime
        .start_dictation()
        .expect("the start is served after the stop");
    stopped().expect("the stop finished the first session");
    assert_eq!(world.injected(), ["tiny words"]);
    let log = lifecycle(world);
    assert_eq!(log.last().map(String::as_str), Some("Listening local"));
    assert_eq!(world.count("Idle"), 1, "{log:?}");
    runtime.cancel_dictation().unwrap();

    // With nothing to stop the result is still the one of a waiting stop.
    let idle = runtime.stop_dictation_queued()();
    assert_eq!(
        idle.map_err(|error| error.code()),
        runtime.stop_dictation().map_err(|error| error.code())
    );
}

/// N4: Esc was pressed, then the recognizer finishes at once. The wait for
/// the recognizer looks at the cancel flag only every 20 ms, so a result that
/// arrives sooner must look at it once more before the text is typed.
#[test]
fn fr_1_3_a_cancel_raised_before_the_recognizer_finishes_at_once_types_nothing() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let fixture = Fixture::new(serde_json::json!({"mode": "local"}), &[PACK, VAD]);
    let world = &fixture.world;
    let mut session = fixture.build();
    let requested = Arc::new(AtomicBool::new(false));
    session.set_cancel_signal(Arc::clone(&requested));
    session.start().unwrap();
    world.speak(&speech("f1_short"));
    // The cancel request raises this and is itself queued behind the stop.
    requested.store(true, Ordering::SeqCst);
    session.stop().expect("a cancelled stop is not a failure");

    let log = lifecycle(world);
    assert_eq!(
        &log[log.len() - 4..],
        ["Finalizing", "mic close", "cancelled", "Idle"],
        "{log:?}"
    );
    assert!(
        !log.iter().any(|line| line.starts_with("final ")),
        "a cancelled dictation has no final transcript: {log:?}"
    );
    assert!(world.injected().is_empty(), "the text was typed");

    // The queued request arrives: its session has ended already.
    session.cancel().unwrap();
    assert!(!requested.load(Ordering::SeqCst));
    assert_eq!((world.count("cancelled"), world.count("Idle")), (1, 1));

    session.start().unwrap();
    world.speak(&speech("f1_short"));
    session.stop().unwrap();
    assert_eq!(world.injected(), ["tiny words"]);
}
