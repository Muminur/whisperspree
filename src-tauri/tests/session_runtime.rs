//! Whole-session tests of the runtime behind the hotkey: real speech through
//! the real VAD, model manager, settings store and engines. Only the
//! microphone, the Whisper model, the websocket and the target app are doubles.

use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use whisperspree_lib::{
    asr::{
        deepgram::{DeepgramSocket, SocketConnector},
        engines::{asr_config, InstalledEngines},
        local_whisper::{DecodedWindow, LocalDecoder},
        model_manager::ModelManager,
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
        match self.sockets.lock().unwrap().pop_front() {
            Some(socket) => Ok(Box::new(socket)),
            None => Err(Error::NetStream("offline".into())),
        }
    }
}

type Engines = InstalledEngines<Whisper, World>;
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
            std::fs::write(dir.path().join(format!("ggml-{model}.bin")), b"model").unwrap();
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

    fn build(&self) -> TestLoop {
        let world = self.world.clone();
        let engines = InstalledEngines::new(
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
        );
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
            assert_eq!(world.count("Listening local"), 1, "{:?}", world.log());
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
