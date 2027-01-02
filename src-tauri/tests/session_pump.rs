use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use tokio::sync::mpsc;
use whisperspree_lib::{
    asr::{
        engines::{ActiveEngine, LocalEngine},
        local_whisper::{DecodedWindow, LocalDecoder, LocalWhisperEngine},
        tinyasr::{TinyAsrEngine, TinyBackend, TinyEvent, TinyFiles, TinyLimits},
        AsrConfig, AsrEvent, FinalTranscript, SpeechRecognizer,
    },
    audio::vad::{
        VadDecision, VadSegmenter, ENDPOINT_SILENCE_FRAMES, ENDPOINT_SILENCE_MS, VAD_FRAME_SAMPLES,
    },
    audio::{capture_queue, CaptureProcessor, QueueCapacity, CAPTURE_QUEUE_HEADROOM},
    error::Error,
    pipeline::{
        session_pump::{CapturePoller, FrameGate, SessionPump},
        session_task::{LiveCaptureSession, SessionTask},
    },
};

#[derive(Clone)]
struct RecordingRecognizer {
    started: Arc<Mutex<bool>>,
    fed: Arc<Mutex<Vec<Vec<f32>>>>,
    endpoints: Arc<Mutex<Vec<u32>>>,
    finalized: Arc<Mutex<bool>>,
    aborted: Arc<Mutex<bool>>,
}

#[async_trait]
impl SpeechRecognizer for RecordingRecognizer {
    async fn start(&mut self, _cfg: AsrConfig, _tx: mpsc::Sender<AsrEvent>) -> Result<(), Error> {
        *self.started.lock().unwrap() = true;
        Ok(())
    }

    fn feed(&mut self, samples: &[f32]) -> Result<(), Error> {
        self.fed.lock().unwrap().push(samples.to_vec());
        Ok(())
    }

    fn endpoint_silence(&mut self, silence_ms: u32) -> Result<(), Error> {
        self.endpoints.lock().unwrap().push(silence_ms);
        Ok(())
    }

    async fn finalize(&mut self) -> Result<FinalTranscript, Error> {
        *self.finalized.lock().unwrap() = true;
        Ok(FinalTranscript {
            text: "hello".into(),
            words: vec![],
            language: Some("en".into()),
        })
    }

    async fn abort(&mut self) {
        *self.aborted.lock().unwrap() = true;
    }
}

struct ScriptedGate {
    decisions: Vec<VadDecision>,
}

struct SilenceGate;

impl FrameGate for SilenceGate {
    fn classify(&mut self, _frame: &[f32]) -> Result<VadDecision, Error> {
        Ok(VadDecision::Suppress)
    }

    fn is_silence_only(&self) -> bool {
        true
    }
}

impl FrameGate for ScriptedGate {
    fn classify(&mut self, _frame: &[f32]) -> Result<VadDecision, Error> {
        self.decisions
            .is_empty()
            .then_some(VadDecision::Suppress)
            .or_else(|| Some(self.decisions.remove(0)))
            .ok_or_else(|| Error::AsrLoad("missing scripted VAD decision".into()))
    }
}

fn recognizer() -> RecordingRecognizer {
    RecordingRecognizer {
        started: Arc::new(Mutex::new(false)),
        fed: Arc::new(Mutex::new(Vec::new())),
        endpoints: Arc::new(Mutex::new(Vec::new())),
        finalized: Arc::new(Mutex::new(false)),
        aborted: Arc::new(Mutex::new(false)),
    }
}

#[tokio::test]
async fn fr_1_1_session_pump_starts_recognizer_and_flushes_vad_start_gate() {
    let recognizer = recognizer();
    let fed = Arc::clone(&recognizer.fed);
    let started = Arc::clone(&recognizer.started);
    let mut pump = SessionPump::new(
        recognizer,
        ScriptedGate {
            decisions: vec![
                VadDecision::Suppress,
                VadDecision::Suppress,
                VadDecision::SpeechStarted { buffered_frames: 3 },
                VadDecision::Feed,
            ],
        },
    );
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();
    assert!(*started.lock().unwrap());

    pump.push_samples(&vec![0.1; VAD_FRAME_SAMPLES * 4])
        .unwrap();
    assert_eq!(fed.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn fr_1_1_start_gate_drops_stale_non_speech_frame_before_asr() {
    let recognizer = recognizer();
    let fed = Arc::clone(&recognizer.fed);
    let mut pump = SessionPump::new(
        recognizer,
        ScriptedGate {
            decisions: vec![
                VadDecision::Suppress,
                VadDecision::Suppress,
                VadDecision::Suppress,
                VadDecision::SpeechStarted { buffered_frames: 3 },
            ],
        },
    );
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();
    let mut samples = Vec::new();
    for value in [0.1, 0.2, 0.3, 0.4] {
        samples.extend(std::iter::repeat_n(value, VAD_FRAME_SAMPLES));
    }
    pump.push_samples(&samples).unwrap();

    let fed = fed.lock().unwrap();
    assert_eq!(fed.len(), 3);
    assert!(fed.iter().all(|frame| frame[0] >= 0.2));
}

#[tokio::test]
async fn fr_1_1_session_pump_release_retains_at_most_300ms_tail_then_finalizes() {
    let recognizer = recognizer();
    let fed = Arc::clone(&recognizer.fed);
    let finalized = Arc::clone(&recognizer.finalized);
    let mut pump = SessionPump::new(
        recognizer,
        ScriptedGate {
            decisions: vec![VadDecision::SpeechStarted { buffered_frames: 1 }],
        },
    );
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();
    pump.push_samples(&vec![0.1; VAD_FRAME_SAMPLES]).unwrap();
    let result = pump
        .finalize_with_tail(&vec![0.2; VAD_FRAME_SAMPLES * 20])
        .await
        .unwrap();

    assert_eq!(result.text, "hello");
    assert!(*finalized.lock().unwrap());
    let fed_samples: usize = fed.lock().unwrap().iter().map(Vec::len).sum();
    assert_eq!(fed_samples, VAD_FRAME_SAMPLES + 4_800);
}

#[tokio::test]
async fn fr_1_1_session_pump_abort_calls_recognizer_abort() {
    let recognizer = recognizer();
    let aborted = Arc::clone(&recognizer.aborted);
    let mut pump = SessionPump::new(recognizer, ScriptedGate { decisions: vec![] });
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();
    pump.abort().await;
    assert!(*aborted.lock().unwrap());
}

#[tokio::test]
async fn fr_1_1_silence_only_session_aborts_without_normal_transcript() {
    let recognizer = recognizer();
    let finalized = Arc::clone(&recognizer.finalized);
    let aborted = Arc::clone(&recognizer.aborted);
    let mut pump = SessionPump::new(recognizer, SilenceGate);
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();
    pump.push_samples(&vec![0.0; VAD_FRAME_SAMPLES]).unwrap();

    let result = pump.finalize_with_tail(&[]).await.unwrap();
    assert!(result.text.is_empty());
    assert!(!*finalized.lock().unwrap());
    assert!(*aborted.lock().unwrap());
}

#[tokio::test]
async fn ec_1_1_gated_utterance_samples_are_retained_bounded_for_cloud_local_fallback() {
    let recognizer = recognizer();
    let fed = Arc::clone(&recognizer.fed);
    let mut pump = SessionPump::new(
        recognizer,
        ScriptedGate {
            decisions: {
                let mut d = vec![
                    VadDecision::Suppress,
                    VadDecision::SpeechStarted { buffered_frames: 1 },
                ];
                d.extend(std::iter::repeat_n(VadDecision::Feed, 1_200));
                d
            },
        },
    );
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();

    pump.push_samples(&vec![0.25; VAD_FRAME_SAMPLES * 3])
        .unwrap();

    // Exactly the frames the recognizer saw are retained, so a mid-session
    // cloud->local swap can replay the identical audio.
    let fed_frames = fed.lock().unwrap().len();
    assert_eq!(
        pump.utterance_samples().len(),
        fed_frames * VAD_FRAME_SAMPLES
    );

    // Bounded: a runaway utterance (33 s here) keeps exactly the newest 30 s.
    let audio = numbered_frames(1_100);
    pump.push_samples(&audio).unwrap();
    assert_eq!(pump.utterance_samples().len(), 480_000);
    assert!(pump.utterance_samples() == &audio[audio.len() - 480_000..]);
}

/// Runs scripted speech/non-speech verdicts through the production start and
/// endpoint state machine.
struct SegmenterGate {
    verdicts: VecDeque<bool>,
    segmenter: VadSegmenter,
}

impl SegmenterGate {
    fn new(verdicts: impl IntoIterator<Item = bool>) -> Self {
        Self {
            verdicts: verdicts.into_iter().collect(),
            segmenter: VadSegmenter::new(),
        }
    }
}

impl FrameGate for SegmenterGate {
    fn classify(&mut self, _frame: &[f32]) -> Result<VadDecision, Error> {
        let is_speech = self.verdicts.pop_front().unwrap_or(false);
        Ok(self.segmenter.process_speech_decision(is_speech))
    }
}

/// `count` VAD frames, each filled with its own 1-based index so that order and
/// gaps are visible in what reaches the recognizer.
fn numbered_frames(count: usize) -> Vec<f32> {
    (1..=count)
        .flat_map(|index| std::iter::repeat_n(index as f32 / 1_000.0, VAD_FRAME_SAMPLES))
        .collect()
}

#[tokio::test]
async fn fr_1_1_c_non_speech_inside_an_utterance_reaches_the_recognizer_in_order() {
    let recognizer = recognizer();
    let fed = Arc::clone(&recognizer.fed);
    let mut pump = SessionPump::new(
        recognizer,
        SegmenterGate::new([true, true, true, true, false, true]),
    );
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();

    let audio = numbered_frames(6);
    pump.push_samples(&audio).unwrap();

    assert_eq!(fed.lock().unwrap().concat(), audio);
    assert_eq!(pump.utterance_samples(), audio.as_slice());
}

#[tokio::test]
async fn fr_1_1_c_silence_up_to_the_endpoint_is_never_fed() {
    let recognizer = recognizer();
    let fed = Arc::clone(&recognizer.fed);
    let endpoints = Arc::clone(&recognizer.endpoints);
    let mut verdicts = vec![true; 3];
    verdicts.extend([false; ENDPOINT_SILENCE_FRAMES as usize]);
    verdicts.extend([true; 3]);
    let total = verdicts.len();
    let mut pump = SessionPump::new(recognizer, SegmenterGate::new(verdicts));
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();

    let audio = numbered_frames(total);
    pump.push_samples(&audio).unwrap();

    // Both utterances, and nothing of the pause between them.
    let mut expected = audio[..3 * VAD_FRAME_SAMPLES].to_vec();
    expected.extend_from_slice(&audio[(total - 3) * VAD_FRAME_SAMPLES..]);
    assert_eq!(fed.lock().unwrap().concat(), expected);
    assert_eq!(*endpoints.lock().unwrap(), vec![ENDPOINT_SILENCE_MS]);
}

#[tokio::test]
async fn fr_1_1_release_during_a_pause_feeds_the_whole_utterance_before_the_tail() {
    let recognizer = recognizer();
    let fed = Arc::clone(&recognizer.fed);
    let mut pump = SessionPump::new(
        recognizer,
        ScriptedGate {
            decisions: vec![
                VadDecision::SpeechStarted { buffered_frames: 1 },
                VadDecision::Suppress,
            ],
        },
    );
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();

    // One speech frame, one quiet frame and 100 samples short of a third.
    let mut audio = numbered_frames(2);
    audio.extend([0.5; 100]);
    pump.push_samples(&audio).unwrap();
    let tail = vec![0.75; VAD_FRAME_SAMPLES];
    pump.finalize_with_tail(&tail).await.unwrap();

    audio.extend_from_slice(&tail);
    assert_eq!(fed.lock().unwrap().concat(), audio);
}

#[tokio::test]
async fn fr_1_1_a_word_begun_just_before_the_release_is_not_cut_at_the_tail() {
    let recognizer = recognizer();
    let fed = Arc::clone(&recognizer.fed);
    let mut pump = SessionPump::new(
        recognizer,
        ScriptedGate {
            decisions: vec![
                VadDecision::SpeechStarted { buffered_frames: 1 },
                VadDecision::Endpoint,
                VadDecision::Suppress,
            ],
        },
    );
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();

    // After a pause, one frame and a part of the next: too little for the VAD
    // to call it speech, but the tail continues right there.
    let mut audio = numbered_frames(3);
    audio.extend([0.5; 100]);
    pump.push_samples(&audio).unwrap();
    let tail = vec![0.75; VAD_FRAME_SAMPLES];
    pump.finalize_with_tail(&tail).await.unwrap();

    audio.drain(VAD_FRAME_SAMPLES..2 * VAD_FRAME_SAMPLES);
    audio.extend_from_slice(&tail);
    assert_eq!(fed.lock().unwrap().concat(), audio);
}

#[tokio::test]
async fn fr_1_1_audio_held_by_an_aborted_utterance_never_leaks_into_the_next() {
    let recognizer = recognizer();
    let fed = Arc::clone(&recognizer.fed);
    let mut pump = SessionPump::new(
        recognizer,
        ScriptedGate {
            decisions: vec![
                VadDecision::SpeechStarted { buffered_frames: 1 },
                VadDecision::Suppress,
                VadDecision::Feed,
            ],
        },
    );
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx.clone())
        .await
        .unwrap();
    pump.push_samples(&numbered_frames(2)).unwrap();
    pump.abort().await;
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();
    fed.lock().unwrap().clear();

    let next = vec![0.25; VAD_FRAME_SAMPLES];
    pump.push_samples(&next).unwrap();

    assert_eq!(fed.lock().unwrap().concat(), next);
}

/// Nothing polls the queue while a cloud stream reconnects or the local model
/// of a fallback loads.
#[test]
fn fr_1_1_audio_captured_while_polling_pauses_reaches_the_next_poll() {
    // Five seconds of 48 kHz callbacks arrive before anything polls.
    let capacity = QueueCapacity::from(CAPTURE_QUEUE_HEADROOM).frames(48_000);
    let (mut producer, consumer) = capture_queue(capacity);
    for _ in 0..500 {
        producer.push_interleaved(&[0.25_f32; 480], 1);
    }

    let mut poller = CapturePoller::new(CaptureProcessor::new(consumer, 48_000), 160_000);
    let samples = poller.poll(Instant::now()).expect("captured backlog");

    // 5 s at 16 kHz, short only by the resampler's filter delay and last chunk.
    assert!(
        (79_700..=80_000).contains(&samples.len()),
        "{} samples",
        samples.len()
    );
    // The real microphone needs a device, so its wiring is checked in the source.
    let runtime = include_str!("../src/pipeline/session_runtime.rs");
    assert!(runtime.contains("CpalMicrophone::new(None, CAPTURE_QUEUE_HEADROOM)"));
    assert!(
        !runtime.contains("CAPTURE_QUEUE_FRAMES"),
        "a fixed frame count is a different duration on every device"
    );
}

#[tokio::test]
async fn fr_1_1_stop_delivers_the_audio_still_inside_the_resampler() {
    let recognizer = recognizer();
    let fed = Arc::clone(&recognizer.fed);
    let (events, _events) = mpsc::unbounded_channel();
    let (mut producer, consumer) = capture_queue(8_192);
    let mut session = LiveCaptureSession::new(
        CapturePoller::new(CaptureProcessor::new(consumer, 48_000), 160_000),
        SessionTask::new(recognizer, ScriptedGate { decisions: vec![] }, events),
    );
    session.start(AsrConfig::local("tiny")).await.unwrap();

    // The last 100 ms captured before the session stops.
    session.begin_release(Instant::now()).unwrap();
    producer.push_interleaved(&[0.25_f32; 4_800], 1);
    session.poll(Instant::now()).unwrap();
    session.stop().await.unwrap();

    let fed_samples: usize = fed.lock().unwrap().iter().map(Vec::len).sum();
    assert_eq!(fed_samples, 1_600);
}

/// Counts the allocations of the current thread, so a test can bound its own
/// without interference from the tests running beside it.
struct CountingAllocator;

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn count_allocation() {
    // Unavailable only while a thread is being torn down.
    let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
}

fn allocations() -> usize {
    ALLOCATIONS.with(Cell::get)
}

// SAFETY: every request is forwarded unchanged to the system allocator.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_allocation();
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        System.dealloc(pointer, layout);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_allocation();
        System.realloc(pointer, layout, new_size)
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Keeps nothing, so that only the pump's own allocations are counted.
struct DiscardingRecognizer;

#[async_trait]
impl SpeechRecognizer for DiscardingRecognizer {
    async fn start(&mut self, _cfg: AsrConfig, _tx: mpsc::Sender<AsrEvent>) -> Result<(), Error> {
        Ok(())
    }

    fn feed(&mut self, _samples: &[f32]) -> Result<(), Error> {
        Ok(())
    }

    async fn finalize(&mut self) -> Result<FinalTranscript, Error> {
        Ok(FinalTranscript {
            text: String::new(),
            words: vec![],
            language: None,
        })
    }

    async fn abort(&mut self) {}
}

struct AlwaysSpeech;

impl FrameGate for AlwaysSpeech {
    fn classify(&mut self, _frame: &[f32]) -> Result<VadDecision, Error> {
        Ok(VadDecision::Feed)
    }
}

#[tokio::test]
async fn fr_1_1_a_long_backlog_is_pumped_without_an_allocation_per_frame() {
    let mut pump = SessionPump::new(DiscardingRecognizer, AlwaysSpeech);
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();
    // The size of an EC-1.1 replay.
    let backlog = vec![0.1; VAD_FRAME_SAMPLES * 1_000];

    let before = allocations();
    pump.push_samples(&backlog).unwrap();
    let made = allocations() - before;

    // The buffers growing, not one allocation for each of the 1000 frames.
    assert!(made < 50, "{made} allocations");
}

#[test]
fn fr_1_1_vad_classifies_frames_without_allocating() {
    let mut segmenter = VadSegmenter::new();
    let frame = vec![0.0; VAD_FRAME_SAMPLES];

    let before = allocations();
    for _ in 0..100 {
        segmenter.process_frame(&frame).unwrap();
    }

    assert_eq!(allocations() - before, 0);
}

#[tokio::test]
async fn fr_1_1_frames_split_across_polls_reach_the_recognizer_in_order() {
    let recognizer = recognizer();
    let fed = Arc::clone(&recognizer.fed);
    let mut pump = SessionPump::new(recognizer, AlwaysSpeech);
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();

    let audio = numbered_frames(20);
    for piece in audio.chunks(700) {
        pump.push_samples(piece).unwrap();
    }

    assert_eq!(fed.lock().unwrap().concat(), audio);
    assert_eq!(pump.utterance_samples(), audio.as_slice());
}

// ---------------------------------------------------------------------------
// EC-1.1 replay. The voice gate drops the silence of a pause and tells the
// recognizer about it with `endpoint_silence`. A recognizer that takes over
// must hear the retained speech with those pauses where they were: tinyasr
// loses most of the text when phrases are butted together.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Heard {
    /// Consecutive feeds, joined.
    Audio(Vec<f32>),
    Silence(u32),
}

/// Records audio and endpoint silences in the order they arrive.
#[derive(Clone, Default)]
struct OrderedRecognizer {
    heard: Arc<Mutex<Vec<Heard>>>,
    replay_silence_limit_ms: Option<u32>,
}

impl OrderedRecognizer {
    fn heard(&self) -> Vec<Heard> {
        self.heard.lock().unwrap().clone()
    }
}

#[async_trait]
impl SpeechRecognizer for OrderedRecognizer {
    async fn start(&mut self, _cfg: AsrConfig, _tx: mpsc::Sender<AsrEvent>) -> Result<(), Error> {
        Ok(())
    }

    fn feed(&mut self, samples: &[f32]) -> Result<(), Error> {
        let mut heard = self.heard.lock().unwrap();
        match heard.last_mut() {
            Some(Heard::Audio(audio)) => audio.extend_from_slice(samples),
            _ => heard.push(Heard::Audio(samples.to_vec())),
        }
        Ok(())
    }

    fn endpoint_silence(&mut self, silence_ms: u32) -> Result<(), Error> {
        self.heard.lock().unwrap().push(Heard::Silence(silence_ms));
        Ok(())
    }

    fn replay_silence_limit_ms(&self) -> Option<u32> {
        self.replay_silence_limit_ms
    }

    async fn finalize(&mut self) -> Result<FinalTranscript, Error> {
        Ok(FinalTranscript {
            text: String::new(),
            words: vec![],
            language: None,
        })
    }

    async fn abort(&mut self) {}
}

/// Gate verdicts for `frames` frames of speech that start an utterance.
fn spoken(frames: usize) -> Vec<VadDecision> {
    let mut decisions = vec![VadDecision::SpeechStarted { buffered_frames: 1 }];
    decisions.extend(std::iter::repeat_n(VadDecision::Feed, frames - 1));
    decisions
}

/// A pump that heard `phrases` (frame counts), with one endpoint after each
/// but the last, or after each when `ends_in_a_pause`. Returns the audio of
/// each phrase; the frame of every endpoint is silence the gate dropped.
async fn pump_after(
    phrases: &[usize],
    ends_in_a_pause: bool,
) -> (SessionPump<OrderedRecognizer, ScriptedGate>, Vec<Vec<f32>>) {
    let mut decisions = Vec::new();
    for (index, frames) in phrases.iter().enumerate() {
        decisions.extend(spoken(*frames));
        if ends_in_a_pause || index + 1 < phrases.len() {
            decisions.push(VadDecision::Endpoint);
        }
    }
    let audio = numbered_frames(decisions.len());
    let mut spoken_audio = Vec::new();
    let mut frame = 0;
    for frames in phrases {
        let (from, to) = (
            frame * VAD_FRAME_SAMPLES,
            (frame + frames) * VAD_FRAME_SAMPLES,
        );
        spoken_audio.push(audio[from..to.min(audio.len())].to_vec());
        frame += frames + 1;
    }
    let mut pump = SessionPump::new(OrderedRecognizer::default(), ScriptedGate { decisions });
    let (tx, _rx) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();
    pump.push_samples(&audio).unwrap();
    (pump, spoken_audio)
}

/// What a recognizer that takes over now hears in the replay.
fn replayed(pump: &mut SessionPump<OrderedRecognizer, ScriptedGate>) -> Vec<Heard> {
    replayed_within(pump, None)
}

/// The same for a recognizer that limits the silence of a replay.
fn replayed_within(
    pump: &mut SessionPump<OrderedRecognizer, ScriptedGate>,
    replay_silence_limit_ms: Option<u32>,
) -> Vec<Heard> {
    let successor = OrderedRecognizer {
        replay_silence_limit_ms,
        ..OrderedRecognizer::default()
    };
    *pump.recognizer_mut() = successor.clone();
    pump.replay_utterance().unwrap();
    successor.heard()
}

#[tokio::test]
async fn ec_1_1_the_replay_puts_each_dropped_pause_back_between_the_phrases() {
    let (mut pump, phrases) = pump_after(&[5, 4], false).await;
    let live = pump.recognizer_mut().heard();
    let expected = [
        Heard::Audio(phrases[0].clone()),
        Heard::Silence(ENDPOINT_SILENCE_MS),
        Heard::Audio(phrases[1].clone()),
    ];
    assert_eq!(live, expected, "what the first recognizer heard live");
    assert_eq!(
        replayed(&mut pump),
        expected,
        "the replay is the live sequence: speech, 700 ms pause, speech"
    );
    // The replay consumes nothing: a second hand-over hears the same.
    assert_eq!(replayed(&mut pump), expected);
}

#[tokio::test]
async fn ec_1_1_a_pause_at_the_end_of_the_retained_speech_is_replayed_once() {
    let (mut pump, phrases) = pump_after(&[5, 4], true).await;
    assert_eq!(
        replayed(&mut pump),
        [
            Heard::Audio(phrases[0].clone()),
            Heard::Silence(ENDPOINT_SILENCE_MS),
            Heard::Audio(phrases[1].clone()),
            Heard::Silence(ENDPOINT_SILENCE_MS),
        ]
    );
}

#[tokio::test]
async fn ec_1_1_nothing_is_replayed_before_any_speech() {
    let (mut pump, _) = pump_after(&[], false).await;
    assert_eq!(replayed(&mut pump), []);
}

/// 12 s, 24 s and 3 s of speech: the buffer keeps the newest 30 s, which
/// starts inside the first phrase. The pauses stay where they were.
#[tokio::test]
async fn ec_1_1_trimming_the_replay_buffer_keeps_the_pauses_in_place() {
    let (mut pump, phrases) = pump_after(&[400, 800, 100], false).await;
    assert_eq!(pump.utterance_samples().len(), 480_000);
    let kept_of_first = 480_000 - (800 + 100) * VAD_FRAME_SAMPLES;
    let first = &phrases[0];
    assert_eq!(
        replayed(&mut pump),
        [
            Heard::Audio(first[first.len() - kept_of_first..].to_vec()),
            Heard::Silence(ENDPOINT_SILENCE_MS),
            Heard::Audio(phrases[1].clone()),
            Heard::Silence(ENDPOINT_SILENCE_MS),
            Heard::Audio(phrases[2].clone()),
        ]
    );
}

/// A pause that fell out of the buffer with the speech before it is gone,
/// also when the buffer now starts exactly behind it.
#[tokio::test]
async fn ec_1_1_a_pause_before_the_retained_speech_is_not_replayed() {
    // 3 s, then 36 s: only the newest 30 s of the second phrase is kept.
    let (mut pump, phrases) = pump_after(&[100, 1_200], false).await;
    let second = &phrases[1];
    assert_eq!(
        replayed(&mut pump),
        [Heard::Audio(second[second.len() - 480_000..].to_vec())]
    );

    // 3 s, then exactly 30 s: the buffer starts where the pause was.
    let (mut pump, phrases) = pump_after(&[100, 1_000], false).await;
    assert_eq!(replayed(&mut pump), [Heard::Audio(phrases[1].clone())]);
}

/// The predecessor had finalized part of the utterance: the successor hears
/// the rest, with the pauses that lie in the rest.
#[tokio::test]
async fn ec_1_1_a_hand_over_keeps_the_pauses_of_the_speech_that_is_replayed() {
    let frames = |count: usize| (count * VAD_FRAME_SAMPLES) as u64;

    // Covered: the first phrase and two frames of the second.
    let (mut pump, phrases) = pump_after(&[5, 4, 3], false).await;
    pump.hand_over(frames(7));
    let expected = [
        Heard::Audio(phrases[1][2 * VAD_FRAME_SAMPLES..].to_vec()),
        Heard::Silence(ENDPOINT_SILENCE_MS),
        Heard::Audio(phrases[2].clone()),
    ];
    assert_eq!(replayed(&mut pump), expected);
    // Positions were moved with the buffer, not left behind.
    pump.hand_over(0);
    assert_eq!(replayed(&mut pump), expected);

    // Covered: exactly the first phrase. Its pause is behind the successor.
    let (mut pump, phrases) = pump_after(&[5, 4, 3], false).await;
    pump.hand_over(frames(5));
    assert_eq!(
        replayed(&mut pump),
        [
            Heard::Audio(phrases[1].clone()),
            Heard::Silence(ENDPOINT_SILENCE_MS),
            Heard::Audio(phrases[2].clone()),
        ]
    );

    // Covered: everything. Nothing is left to replay, no pause either.
    let (mut pump, _) = pump_after(&[5, 4], true).await;
    pump.hand_over(frames(9));
    assert_eq!(replayed(&mut pump), []);
}

// ---------------------------------------------------------------------------
// N5: many short phrases. Every replayed pause is 700 ms of zeros for a
// streaming recognizer, and tinyasr gives a session up (`ASR-SLOW`) when more
// than 60 s of audio wait for the model. 30 s of retained speech with more
// than 43 pauses was more than that before the model had heard anything.
// ---------------------------------------------------------------------------

/// Sixty phrases of 480 ms (28.8 s of speech), a pause after each.
const SHORT_PHRASES: [usize; 60] = [16; 60];

#[tokio::test]
async fn ec_1_1_the_pauses_of_many_short_phrases_are_replayed_shorter_but_all_of_them() {
    let (mut pump, phrases) = pump_after(&SHORT_PHRASES, true).await;
    let live = pump.recognizer_mut().heard();
    let live_silence: u32 = live.iter().map(silence_of).sum();
    assert_eq!(
        live_silence,
        60 * ENDPOINT_SILENCE_MS,
        "live: 42 s of pauses"
    );

    let heard = replayed_within(&mut pump, Some(15_000));
    assert_eq!(heard.len(), 120, "60 phrases, a pause behind each");
    for (index, pair) in heard.chunks(2).enumerate() {
        assert_eq!(pair[0], Heard::Audio(phrases[index].clone()), "{index}");
        assert_eq!(pair[1], Heard::Silence(250), "pause {index}");
    }
    // 28.8 s of speech and 15 s of silence: well inside what tinyasr queues.
    assert_eq!(heard.iter().map(silence_of).sum::<u32>(), 15_000);

    // Up to 21 pauses fit as they are (21 x 700 ms is less than 15 s).
    let (mut pump, _) = pump_after(&[16; 21], true).await;
    let heard = replayed_within(&mut pump, Some(15_000));
    let pauses: Vec<u32> = heard.iter().map(silence_of).filter(|ms| *ms > 0).collect();
    assert_eq!(pauses, [ENDPOINT_SILENCE_MS; 21]);
}

fn silence_of(heard: &Heard) -> u32 {
    match heard {
        Heard::Silence(silence_ms) => *silence_ms,
        Heard::Audio(_) => 0,
    }
}

/// What the tinyasr model double was pushed: (samples, all zeros).
type Pushes = Arc<Mutex<Vec<(usize, bool)>>>;

/// A tinyasr model that processes nothing while it is held: everything the
/// engine is fed stays queued, as with a model that is busy or slow.
#[derive(Clone, Default)]
struct StalledModel {
    held: Arc<(Mutex<bool>, Condvar)>,
    pushes: Pushes,
}

impl StalledModel {
    fn set_held(&self, held: bool) {
        *self.held.0.lock().unwrap() = held;
        self.held.1.notify_all();
    }
}

/// Lets the model go when the test ends, also when it fails.
struct Unstall(StalledModel);

impl Drop for Unstall {
    fn drop(&mut self) {
        self.0.set_held(false);
    }
}

impl TinyBackend for StalledModel {
    fn open(&mut self, _: &TinyFiles, lang: &str, _: usize) -> Result<String, Error> {
        Ok(lang.to_owned())
    }
    fn push(&mut self, pcm: &[f32]) -> Result<Vec<TinyEvent>, Error> {
        let mut held = self.held.0.lock().unwrap();
        while *held {
            held = self.held.1.wait(held).unwrap();
        }
        drop(held);
        let zeros = pcm.iter().all(|sample| *sample == 0.0);
        self.pushes.lock().unwrap().push((pcm.len(), zeros));
        Ok(Vec::new())
    }
    fn finish(&mut self) -> Result<Vec<TinyEvent>, Error> {
        Ok(Vec::new())
    }
    fn close(&mut self) {}
}

fn tiny_engine(model: StalledModel, limits: TinyLimits) -> TinyAsrEngine {
    let files = TinyFiles {
        asr: "pack.tzf".into(),
        vad: "vad.onnx".into(),
        asr_sha256: None,
        vad_sha256: None,
    };
    TinyAsrEngine::with_limits(model, files, 1, limits)
}

/// The same utterance replayed onto the real tinyasr engine with its
/// production bounds, while the model has not processed a single sample.
#[tokio::test]
async fn ec_1_1_a_replay_with_sixty_pauses_does_not_fail_tinyasr_as_too_slow() {
    let mut decisions = Vec::new();
    for frames in SHORT_PHRASES {
        decisions.extend(spoken(frames));
        decisions.push(VadDecision::Endpoint);
    }
    let audio = vec![0.5_f32; decisions.len() * VAD_FRAME_SAMPLES];
    // The live recognizer is not what this test is about: it may queue all.
    let roomy = TinyLimits {
        max_queued_audio: Duration::from_secs(3_600),
        ..TinyLimits::default()
    };
    let live = tiny_engine(StalledModel::default(), roomy);
    let mut pump = SessionPump::new(live, ScriptedGate { decisions });
    let (tx, _live_events) = mpsc::channel(4);
    pump.start(AsrConfig::local("tiny"), tx).await.unwrap();
    pump.push_samples(&audio).unwrap();

    let model = StalledModel::default();
    model.set_held(true);
    let unstall = Unstall(model.clone());
    let (tx, _events) = mpsc::channel(4);
    let mut successor = tiny_engine(model.clone(), TinyLimits::default());
    successor.start(AsrConfig::local("tiny"), tx).await.unwrap();
    *pump.recognizer_mut() = successor;

    let replayed = pump.replay_utterance();
    assert_eq!(
        replayed.as_ref().map_err(Error::code),
        Ok(&()),
        "{replayed:?}"
    );
    let queued = pump.recognizer_mut().queued_audio();
    assert!(
        queued <= Duration::from_secs(45),
        "{queued:?} queued: no room is left for what is said next"
    );
    // 15 s said after the hand-over still fit while the model is stalled.
    for _ in 0..500 {
        pump.recognizer_mut()
            .feed(&[0.5; VAD_FRAME_SAMPLES])
            .expect("speech after the replay is accepted");
    }

    drop(unstall);
    let finalized = pump.finalize_with_tail(&[]);
    let finalized = tokio::time::timeout(Duration::from_secs(10), finalized).await;
    finalized
        .expect("the model works through the replay within 10 s")
        .expect("the session finalizes");

    // Between two phrases the model still hears zeros.
    let pushes = model.pushes.lock().unwrap().clone();
    let mut runs: Vec<(bool, usize)> = Vec::new();
    for (samples, zeros) in pushes {
        match runs.last_mut() {
            Some((kind, total)) if *kind == zeros => *total += samples,
            _ => runs.push((zeros, samples)),
        }
    }
    let pauses: Vec<usize> = runs.iter().filter(|run| run.0).map(|run| run.1).collect();
    assert_eq!(pauses, [250 * 16; 60], "sixty pauses of 250 ms");
    let phrases: Vec<usize> = runs.iter().filter(|run| !run.0).map(|run| run.1).collect();
    assert_eq!(phrases[..59], [16 * VAD_FRAME_SAMPLES; 59]);
}

/// Only a recognizer that names a limit gets shorter pauses; any other one
/// hears each pause as the live recognizer did, however many there are.
#[tokio::test]
async fn ec_1_1_without_a_limit_of_the_recognizer_every_pause_is_replayed_at_full_length() {
    let (mut pump, _) = pump_after(&SHORT_PHRASES, true).await;
    let live = pump.recognizer_mut().heard();
    let heard = replayed(&mut pump);
    let pauses: Vec<u32> = heard.iter().map(silence_of).filter(|ms| *ms > 0).collect();
    assert_eq!(pauses, [ENDPOINT_SILENCE_MS; 60]);
    assert_eq!(heard, live, "the replay is the live sequence");
}

/// Records how many samples each window handed to the Whisper model has.
#[derive(Clone, Default)]
struct WindowRecorder(Arc<Mutex<Vec<usize>>>);

impl LocalDecoder for WindowRecorder {
    fn decode(&mut self, samples: &[f32], _: &str) -> Result<DecodedWindow, Error> {
        self.0.lock().unwrap().push(samples.len());
        Ok(DecodedWindow {
            text: "words".into(),
            tokens: vec![],
            language: None,
            language_confidence: None,
        })
    }
}

/// The engines a session runs on, as the provider builds them.
type SessionEngine =
    ActiveEngine<LocalEngine<LocalWhisperEngine<WindowRecorder>, TinyAsrEngine>, TinyAsrEngine>;

/// The pump asks the engine the provider built, which has to pass the
/// question on: the default answer would bring tinyasr the full pauses.
#[tokio::test]
async fn ec_1_1_only_tinyasr_limits_the_silence_of_a_replay() {
    let tiny = || tiny_engine(StalledModel::default(), TinyLimits::default());
    let whisper = LocalWhisperEngine::new(WindowRecorder::default());
    let engines: [(SessionEngine, Option<u32>); 3] = [
        (ActiveEngine::Local(LocalEngine::Tiny(tiny())), Some(15_000)),
        (ActiveEngine::Local(LocalEngine::Whisper(whisper)), None),
        // The cloud side is asked as well; tinyasr stands in for it here.
        (ActiveEngine::Cloud(tiny()), Some(15_000)),
    ];
    for (index, (engine, limit)) in engines.iter().enumerate() {
        assert_eq!(engine.replay_silence_limit_ms(), *limit, "engine {index}");
    }
}

/// Whisper ends a window at a pause of 700 ms and ignores a shorter one: it
/// then cuts every 4 s, in the middle of a word.
#[tokio::test]
async fn ec_1_1_a_replay_with_many_pauses_is_cut_by_whisper_between_phrases_only() {
    // Forty phrases of 720 ms, long enough for a window of their own.
    const PHRASE_FRAMES: usize = 24;
    let mut decisions = Vec::new();
    for _ in 0..40 {
        decisions.extend(spoken(PHRASE_FRAMES));
        decisions.push(VadDecision::Endpoint);
    }
    let audio = vec![0.5_f32; decisions.len() * VAD_FRAME_SAMPLES];
    let whisper = |decoder: &WindowRecorder| -> SessionEngine {
        let engine = LocalWhisperEngine::new(decoder.clone());
        ActiveEngine::Local(LocalEngine::Whisper(engine))
    };
    let live = whisper(&WindowRecorder::default());
    let mut pump = SessionPump::new(live, ScriptedGate { decisions });
    let (tx, _live_events) = mpsc::channel(64);
    pump.start(AsrConfig::local("small"), tx).await.unwrap();
    pump.push_samples(&audio).unwrap();

    let decoder = WindowRecorder::default();
    let mut successor = whisper(&decoder);
    let (tx, _events) = mpsc::channel(64);
    successor
        .start(AsrConfig::local("small"), tx)
        .await
        .unwrap();
    *pump.recognizer_mut() = successor;
    pump.replay_utterance().unwrap();
    pump.finalize_with_tail(&[]).await.unwrap();

    let windows = decoder.0.lock().unwrap().clone();
    let phrase = PHRASE_FRAMES * VAD_FRAME_SAMPLES;
    assert!(windows.len() > 1, "the replay is cut: {windows:?}");
    assert!(
        windows.iter().all(|samples| samples % phrase == 0),
        "a window ends inside a phrase of {phrase} samples: {windows:?}"
    );
    assert_eq!(windows.iter().sum::<usize>(), 40 * phrase);
}
