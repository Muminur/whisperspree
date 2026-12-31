use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use async_trait::async_trait;
use tokio::sync::mpsc;
use whisperspree_lib::{
    asr::{AsrConfig, AsrEvent, FinalTranscript, FinalizedSpeech, SpeechRecognizer},
    audio::{
        capture::{capture_queue, CaptureProcessor},
        vad::VadDecision,
    },
    error::Error,
    ipc::events::WordTiming,
    pipeline::{
        session_pump::{CapturePoller, FrameGate},
        session_task::{LiveCaptureSession, SessionTask, SessionTaskEvent},
    },
};

struct Gate(Vec<VadDecision>);
impl FrameGate for Gate {
    fn classify(&mut self, _: &[f32]) -> Result<VadDecision, Error> {
        Ok(self.0.remove(0))
    }
}

struct SilenceGate;
impl FrameGate for SilenceGate {
    fn classify(&mut self, _: &[f32]) -> Result<VadDecision, Error> {
        Ok(VadDecision::Suppress)
    }
    fn is_silence_only(&self) -> bool {
        true
    }
}

struct Rec {
    fed_samples: Arc<AtomicUsize>,
    aborted: bool,
}

struct SegmentOnFinalize {
    events: Option<mpsc::Sender<AsrEvent>>,
}

#[async_trait]
impl SpeechRecognizer for SegmentOnFinalize {
    async fn start(&mut self, _: AsrConfig, tx: mpsc::Sender<AsrEvent>) -> Result<(), Error> {
        self.events = Some(tx);
        Ok(())
    }

    fn feed(&mut self, _: &[f32]) -> Result<(), Error> {
        Ok(())
    }

    async fn finalize(&mut self) -> Result<FinalTranscript, Error> {
        self.events
            .take()
            .expect("start stores the ASR event sender")
            .send(AsrEvent::Segment {
                text: "last".into(),
                words: vec![WordTiming {
                    w: "last".into(),
                    s: 0,
                    e: 10,
                }],
            })
            .await
            .expect("session pump retains the ASR receiver during finalize");
        Ok(FinalTranscript {
            text: "last".into(),
            words: vec![WordTiming {
                w: "last".into(),
                s: 0,
                e: 10,
            }],
            language: None,
        })
    }

    async fn abort(&mut self) {}
}
#[async_trait]
impl SpeechRecognizer for Rec {
    async fn start(&mut self, _: AsrConfig, _: mpsc::Sender<AsrEvent>) -> Result<(), Error> {
        Ok(())
    }
    fn feed(&mut self, samples: &[f32]) -> Result<(), Error> {
        self.fed_samples.fetch_add(samples.len(), Ordering::Relaxed);
        Ok(())
    }
    async fn finalize(&mut self) -> Result<FinalTranscript, Error> {
        Ok(FinalTranscript {
            text: "ok".into(),
            words: vec![WordTiming {
                w: "ok".into(),
                s: 0,
                e: 10,
            }],
            language: None,
        })
    }
    async fn abort(&mut self) {
        self.aborted = true;
    }
}

#[tokio::test]
async fn fr_1_1_session_task_forwards_final_and_bounds_release_tail() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let fed_samples = Arc::new(AtomicUsize::new(0));
    let mut task = SessionTask::new(
        Rec {
            fed_samples: Arc::clone(&fed_samples),
            aborted: false,
        },
        Gate(vec![VadDecision::SpeechStarted { buffered_frames: 0 }]),
        tx,
    );
    task.start(AsrConfig::local("small")).await.unwrap();
    task.push_samples(&vec![1.0; 480]).unwrap();
    let final_result = task.stop(&vec![0.5; 9_000]).await.unwrap();
    assert_eq!(final_result.text, "ok");
    // One gated frame, then 300 ms of the 9 000-sample tail and no more.
    assert_eq!(fed_samples.load(Ordering::Relaxed), 480 + 4_800);
    assert!(matches!(rx.recv().await, Some(SessionTaskEvent::Final(_))));
}

#[tokio::test]
async fn fr_1_3_vad_speech_is_reported_before_short_release() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let observed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed_for_task = std::sync::Arc::clone(&observed);
    let mut task = SessionTask::new(
        Rec {
            fed_samples: Arc::default(),
            aborted: false,
        },
        Gate(vec![VadDecision::SpeechStarted { buffered_frames: 0 }]),
        tx,
    );
    task.set_speech_observer(std::sync::Arc::new(move || {
        observed_for_task.store(true, std::sync::atomic::Ordering::Release);
    }));
    task.start(AsrConfig::local("small")).await.unwrap();
    task.push_samples(&vec![1.0; 480]).unwrap();
    assert!(observed.load(std::sync::atomic::Ordering::Acquire));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn fr_1_1_session_task_cancel_emits_cancelled_without_final() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut task = SessionTask::new(
        Rec {
            fed_samples: Arc::default(),
            aborted: false,
        },
        Gate(vec![]),
        tx,
    );
    task.start(AsrConfig::local("small")).await.unwrap();
    task.cancel().await.unwrap();
    assert!(matches!(rx.recv().await, Some(SessionTaskEvent::Cancelled)));
}

#[tokio::test]
async fn fr_1_1_silence_only_session_emits_distinct_notice_outcome() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut task = SessionTask::new(
        Rec {
            fed_samples: Arc::default(),
            aborted: false,
        },
        SilenceGate,
        tx,
    );
    task.start(AsrConfig::local("small")).await.unwrap();
    let result = task.stop(&[]).await.unwrap();
    assert!(result.text.is_empty());
    assert!(matches!(
        rx.recv().await,
        Some(SessionTaskEvent::SilenceOnly)
    ));
}

#[tokio::test]
async fn fr_1_1_finalize_forwards_last_asr_segment_before_final_event() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut task = SessionTask::new(SegmentOnFinalize { events: None }, Gate(vec![]), tx);
    task.start(AsrConfig::local("small")).await.unwrap();
    task.stop(&[]).await.unwrap();
    assert!(matches!(
        rx.recv().await,
        Some(SessionTaskEvent::Asr(AsrEvent::Segment { text, .. })) if text == "last"
    ));
    assert!(matches!(rx.recv().await, Some(SessionTaskEvent::Final(_))));
}

#[tokio::test]
async fn fr_1_1_live_capture_session_drains_capture_into_vad_and_asr() {
    let (mut producer, consumer) = capture_queue(2_000);
    let capture = CapturePoller::new(CaptureProcessor::new(consumer, 16_000), 4_000);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut session = LiveCaptureSession::new(
        capture,
        SessionTask::new(
            Rec {
                fed_samples: Arc::default(),
                aborted: false,
            },
            Gate(vec![
                VadDecision::SpeechStarted { buffered_frames: 0 },
                VadDecision::Feed,
            ]),
            tx,
        ),
    );
    session.start(AsrConfig::local("small")).await.unwrap();
    producer.push_interleaved(&vec![0.5_f32; 960], 1);
    session.poll(std::time::Instant::now()).unwrap();
    let result = session.stop().await.unwrap();
    assert_eq!(result.text, "ok");
    assert!(matches!(rx.recv().await, Some(SessionTaskEvent::Final(_))));
}

/// Records exactly which samples reached the recognizer.
#[derive(Clone, Default)]
struct Heard {
    samples: std::sync::Arc<std::sync::Mutex<Vec<f32>>>,
    text: &'static str,
    fail_finalize: bool,
    finalized: FinalizedSpeech,
    events_on_finalize: usize,
    events: Option<mpsc::Sender<AsrEvent>>,
}

impl Heard {
    fn count(&self, value: f32) -> usize {
        let samples = self.samples.lock().unwrap();
        samples.iter().filter(|sample| **sample == value).count()
    }
}

#[async_trait]
impl SpeechRecognizer for Heard {
    async fn start(&mut self, _: AsrConfig, tx: mpsc::Sender<AsrEvent>) -> Result<(), Error> {
        self.events = Some(tx);
        Ok(())
    }
    fn feed(&mut self, samples: &[f32]) -> Result<(), Error> {
        self.samples.lock().unwrap().extend_from_slice(samples);
        Ok(())
    }
    async fn finalize(&mut self) -> Result<FinalTranscript, Error> {
        if let Some(events) = &self.events {
            for _ in 0..self.events_on_finalize {
                let text = String::new();
                events.send(AsrEvent::Partial { text }).await.unwrap();
            }
        }
        if self.fail_finalize {
            return Err(Error::NetStream("stream lost".into()));
        }
        Ok(FinalTranscript {
            text: self.text.into(),
            words: vec![word(self.text, 0, 10)],
            language: None,
        })
    }
    fn finalized(&self) -> FinalizedSpeech {
        self.finalized.clone()
    }
    async fn abort(&mut self) {}
}

fn word(text: &str, s: u32, e: u32) -> WordTiming {
    let w = text.into();
    WordTiming { w, s, e }
}

struct AlwaysSpeech;
impl FrameGate for AlwaysSpeech {
    fn classify(&mut self, _: &[f32]) -> Result<VadDecision, Error> {
        Ok(VadDecision::Feed)
    }
}

#[tokio::test]
async fn sm_4_release_tail_is_limited_to_300_ms() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let heard = Heard::default();
    let mut task = SessionTask::new(heard.clone(), AlwaysSpeech, tx);
    task.start(AsrConfig::local("small")).await.unwrap();
    task.push_samples(&vec![0.1; 480]).unwrap();
    task.stop(&vec![0.5; 9_000]).await.unwrap();
    assert_eq!((heard.count(0.1), heard.count(0.5)), (480, 4_800));
}

#[tokio::test]
async fn sm_4_audio_captured_just_before_release_reaches_the_recognizer() {
    let (mut producer, consumer) = capture_queue(20_000);
    let capture = CapturePoller::new(CaptureProcessor::new(consumer, 16_000), 20_000);
    let (tx, _rx) = mpsc::unbounded_channel();
    let heard = Heard::default();
    let mut session =
        LiveCaptureSession::new(capture, SessionTask::new(heard.clone(), AlwaysSpeech, tx));
    session.start(AsrConfig::local("small")).await.unwrap();
    producer.push_interleaved(&vec![0.1_f32; 480], 1);
    session.poll(std::time::Instant::now()).unwrap();
    producer.push_interleaved(&vec![0.2_f32; 480], 1);
    session.begin_release(std::time::Instant::now()).unwrap();
    producer.push_interleaved(&vec![0.3_f32; 4_000], 1);
    session.poll(std::time::Instant::now()).unwrap();
    producer.push_interleaved(&vec![0.4_f32; 1_000], 1);
    session.poll(std::time::Instant::now()).unwrap();
    session.stop().await.unwrap();
    assert_eq!(heard.count(0.2), 480, "speech before the release was lost");
    assert_eq!(
        (heard.count(0.3), heard.count(0.4)),
        (4_000, 800),
        "the tail is the first 300 ms after the release"
    );
}

#[tokio::test]
async fn fr_1_1_a_burst_of_recognizer_events_never_blocks_the_stop() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let recognizer = Heard {
        events_on_finalize: 100,
        text: "ok",
        ..Heard::default()
    };
    let mut task = SessionTask::new(recognizer, AlwaysSpeech, tx);
    task.start(AsrConfig::local("small")).await.unwrap();
    // The session thread reads events only after `stop` returned.
    tokio::time::timeout(std::time::Duration::from_secs(10), task.stop(&[]))
        .await
        .expect("stop must not wait for its own event reader")
        .unwrap();
}

#[tokio::test]
async fn fr_1_1_a_blank_transcript_is_reported_as_silence() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let recognizer = Heard {
        text: " \n",
        ..Heard::default()
    };
    let mut task = SessionTask::new(recognizer, AlwaysSpeech, tx);
    task.start(AsrConfig::local("small")).await.unwrap();
    task.stop(&[]).await.unwrap();
    assert!(matches!(
        rx.recv().await,
        Some(SessionTaskEvent::SilenceOnly)
    ));
}

#[tokio::test]
async fn ec_1_1_a_replacement_hears_only_what_was_not_finalized_even_within_the_tail() {
    // 480 samples of speech, then a tail of 1 600: the dead recognizer covered
    // the speech and 800 samples of the tail.
    for (rest, expected) in [("rest", "Kept text. rest"), ("", "Kept text.")] {
        let (mut producer, consumer) = capture_queue(20_000);
        let capture = CapturePoller::new(CaptureProcessor::new(consumer, 16_000), 20_000);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let dying = Heard {
            fail_finalize: true,
            finalized: FinalizedSpeech {
                segments: vec![" Kept text. ".into(), String::new()],
                words: vec![word("Kept", 5, 25)],
                samples: 480 + 800,
            },
            ..Heard::default()
        };
        let mut session =
            LiveCaptureSession::new(capture, SessionTask::new(dying, AlwaysSpeech, tx));
        session.start(AsrConfig::local("small")).await.unwrap();
        producer.push_interleaved(&vec![0.1_f32; 480], 1);
        session.begin_release(std::time::Instant::now()).unwrap();
        producer.push_interleaved(&vec![0.2_f32; 800], 1);
        producer.push_interleaved(&vec![0.3_f32; 800], 1);
        session.poll(std::time::Instant::now()).unwrap();
        assert!(session.stop().await.is_err());

        let local = Heard {
            text: rest,
            ..Heard::default()
        };
        assert_eq!(session.retire_recognizer().await, ["Kept text."]);
        session
            .switch_recognizer(local.clone(), AsrConfig::local("small"))
            .await
            .unwrap();
        let transcript = session.stop().await.unwrap();

        assert_eq!(transcript.text, expected);
        // The replacement started 80 ms into the utterance.
        let words = [word("Kept", 5, 25), word(rest, 80, 90)];
        assert_eq!(transcript.words, words);
        let heard = (local.count(0.1), local.count(0.2), local.count(0.3));
        assert_eq!(heard, (0, 0, 800));
        while let Ok(event) = rx.try_recv() {
            assert!(!matches!(event, SessionTaskEvent::SilenceOnly));
        }
    }
}

/// Closes its event channel when it finishes, as tinyasr does: the forwarder
/// then ends by itself, on the runtime's worker thread, at the moment the
/// stopping thread asks it to flush. `linger` spins that long between closing
/// the channel and returning, so the flush request lands on every phase of
/// the forwarder's exit.
struct ClosesEventsOnFinalize {
    events: Option<mpsc::Sender<AsrEvent>>,
    linger: std::time::Duration,
}

#[async_trait]
impl SpeechRecognizer for ClosesEventsOnFinalize {
    async fn start(&mut self, _: AsrConfig, tx: mpsc::Sender<AsrEvent>) -> Result<(), Error> {
        self.events = Some(tx);
        Ok(())
    }
    fn feed(&mut self, _: &[f32]) -> Result<(), Error> {
        Ok(())
    }
    async fn finalize(&mut self) -> Result<FinalTranscript, Error> {
        self.close_events();
        Ok(FinalTranscript {
            text: "ok".into(),
            words: vec![word("ok", 0, 10)],
            language: None,
        })
    }
    async fn abort(&mut self) {
        self.close_events();
    }
}

impl ClosesEventsOnFinalize {
    fn close_events(&mut self) {
        drop(self.events.take());
        let closed = std::time::Instant::now();
        while closed.elapsed() < self.linger {
            std::hint::spin_loop();
        }
    }
}

/// The session runtime's executor: the session thread blocks on the stop
/// while one worker thread runs the forwarder.
fn session_executor() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

/// Regression: `flush_forwarder` awaited the acknowledgement while it still
/// held the request sender. A request queued just as the forwarder dropped
/// its receiver was then never released, and the session thread hung in
/// `stop` forever.
#[test]
fn fr_1_1_stop_returns_when_the_recognizer_closes_its_events_as_the_flush_is_requested() {
    const ROUNDS: u32 = 30_000;
    let executor = session_executor();
    for round in 0..ROUNDS {
        // 0 to 24.9 µs in 100 ns steps, 120 times over.
        let linger = std::time::Duration::from_nanos(u64::from(round % 250) * 100);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let recognizer = ClosesEventsOnFinalize {
            events: None,
            linger,
        };
        let mut task = SessionTask::new(recognizer, AlwaysSpeech, tx);
        let stopped = executor.block_on(async {
            task.start(AsrConfig::local("small")).await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), task.stop(&[])).await
        });
        let transcript = stopped
            .unwrap_or_else(|_| {
                panic!(
                    "round {round} (linger {linger:?}): stop waited 10 s for a forwarder \
                     that had already ended"
                )
            })
            .unwrap();
        assert_eq!(transcript.text, "ok");
        assert!(matches!(rx.try_recv(), Ok(SessionTaskEvent::Final(_))));
    }
}

/// The same hand-over on the other three paths that flush the forwarder.
#[test]
fn fr_1_1_cancel_fail_and_retire_return_when_the_recognizer_closes_its_events() {
    const ROUNDS: u32 = 30_000;
    let executor = session_executor();
    for round in 0..ROUNDS {
        let linger = std::time::Duration::from_nanos(u64::from(round % 250) * 100);
        let (tx, _rx) = mpsc::unbounded_channel();
        let recognizer = ClosesEventsOnFinalize {
            events: None,
            linger,
        };
        let mut task = SessionTask::new(recognizer, AlwaysSpeech, tx);
        let ended = executor.block_on(async {
            task.start(AsrConfig::local("small")).await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                match round % 3 {
                    0 => task.cancel().await.unwrap(),
                    1 => task.fail(Error::MicDev("input stream failed".into())).await,
                    _ => drop(task.retire_recognizer().await),
                }
            })
            .await
        });
        assert!(
            ended.is_ok(),
            "round {round}: path {} waited 10 s for a forwarder that had already ended",
            ["cancel", "fail", "retire_recognizer"][(round % 3) as usize]
        );
    }
}

// ---------------------------------------------------------------------------
// EC-1.1: the recognizer that takes over hears the pauses of the utterance.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Call {
    /// Consecutive feeds, joined; the values tell the phrases apart.
    Audio(Vec<f32>),
    Silence(u32),
}

/// Records audio and endpoint silences in the order they arrive.
#[derive(Clone, Default)]
struct Ordered {
    calls: std::sync::Arc<std::sync::Mutex<Vec<Call>>>,
}

impl Ordered {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl SpeechRecognizer for Ordered {
    async fn start(&mut self, _: AsrConfig, _: mpsc::Sender<AsrEvent>) -> Result<(), Error> {
        Ok(())
    }
    fn feed(&mut self, samples: &[f32]) -> Result<(), Error> {
        let mut calls = self.calls.lock().unwrap();
        match calls.last_mut() {
            Some(Call::Audio(audio)) => audio.extend_from_slice(samples),
            _ => calls.push(Call::Audio(samples.to_vec())),
        }
        Ok(())
    }
    fn endpoint_silence(&mut self, silence_ms: u32) -> Result<(), Error> {
        self.calls.lock().unwrap().push(Call::Silence(silence_ms));
        Ok(())
    }
    async fn finalize(&mut self) -> Result<FinalTranscript, Error> {
        Ok(FinalTranscript {
            text: "ok".into(),
            words: vec![],
            language: None,
        })
    }
    async fn abort(&mut self) {}
}

const FRAME: usize = 480;

fn phrase(value: f32, frames: usize) -> Vec<f32> {
    vec![value; frames * FRAME]
}

fn spoken(frames: usize) -> Vec<VadDecision> {
    let mut decisions = vec![VadDecision::SpeechStarted { buffered_frames: 1 }];
    decisions.extend(std::iter::repeat_n(VadDecision::Feed, frames - 1));
    decisions
}

/// Speech A, a 700 ms pause, speech B: the replacement hears feed(A),
/// endpoint_silence(700), feed(B), not A and B butted together.
#[tokio::test]
async fn ec_1_1_a_replacement_hears_the_utterance_with_its_pause() {
    let mut decisions = spoken(5);
    decisions.push(VadDecision::Endpoint);
    decisions.extend(spoken(4));
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut task = SessionTask::new(Ordered::default(), Gate(decisions), tx);
    task.start(AsrConfig::local("small")).await.unwrap();
    task.push_samples(&phrase(0.1, 5)).unwrap();
    task.push_samples(&phrase(0.0, 1)).unwrap();
    task.push_samples(&phrase(0.2, 4)).unwrap();

    task.retire_recognizer().await;
    let local = Ordered::default();
    task.switch_recognizer(local.clone(), AsrConfig::local("small"))
        .await
        .unwrap();

    assert_eq!(
        local.calls(),
        [
            Call::Audio(phrase(0.1, 5)),
            Call::Silence(700),
            Call::Audio(phrase(0.2, 4)),
        ]
    );
}

/// The stream is lost during a pause. The pause is replayed once; when the
/// user speaks on, the live audio follows it without a second silence, and a
/// later pause arrives once, live.
#[tokio::test]
async fn ec_1_1_no_silence_is_replayed_twice_when_live_audio_resumes() {
    let mut decisions = spoken(5);
    decisions.push(VadDecision::Endpoint);
    // After the switch: two quiet frames, speech B, the next endpoint, speech C.
    decisions.extend([VadDecision::Suppress, VadDecision::Suppress]);
    decisions.extend(spoken(4));
    decisions.push(VadDecision::Endpoint);
    decisions.extend(spoken(3));
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut task = SessionTask::new(Ordered::default(), Gate(decisions), tx);
    task.start(AsrConfig::local("small")).await.unwrap();
    task.push_samples(&phrase(0.1, 5)).unwrap();
    task.push_samples(&phrase(0.0, 1)).unwrap();

    task.retire_recognizer().await;
    let local = Ordered::default();
    task.switch_recognizer(local.clone(), AsrConfig::local("small"))
        .await
        .unwrap();
    let replay = [Call::Audio(phrase(0.1, 5)), Call::Silence(700)];
    assert_eq!(local.calls(), replay, "the replay ends with the pause");

    task.push_samples(&phrase(0.0, 2)).unwrap();
    assert_eq!(local.calls(), replay, "quiet frames add no silence");
    task.push_samples(&phrase(0.2, 4)).unwrap();
    task.push_samples(&phrase(0.0, 1)).unwrap();
    task.push_samples(&phrase(0.3, 3)).unwrap();
    assert_eq!(
        local.calls(),
        [
            Call::Audio(phrase(0.1, 5)),
            Call::Silence(700),
            Call::Audio(phrase(0.2, 4)),
            Call::Silence(700),
            Call::Audio(phrase(0.3, 3)),
        ]
    );

    // A second hand-over replays every pause once again, each in its place.
    task.retire_recognizer().await;
    let second = Ordered::default();
    task.switch_recognizer(second.clone(), AsrConfig::local("small"))
        .await
        .unwrap();
    assert_eq!(second.calls(), local.calls());
}
