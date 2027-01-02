//! tinyasr streaming recognizer behind the §9.3 boundary.
//!
//! A `push` of 30 ms of audio can take hundreds of milliseconds and `finish`
//! over a second, so one dedicated thread owns the [`TinyBackend`]. The engine
//! only enqueues: `feed` never waits, and `start`/`finalize` await a reply
//! without blocking the async executor. Tests drive the engine through an
//! in-memory backend; [`RealBackend`] is the glue over the vendored library.

use super::{AsrConfig, AsrEvent, FinalTranscript, SpeechRecognizer};
use crate::{error::Error, ipc::events::WordTiming};
use async_trait::async_trait;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc as std_mpsc, Arc, Mutex, MutexGuard, PoisonError,
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

const SAMPLES_PER_MS: usize = 16;
/// 320 ms, the model's streaming chunk. A longer `feed` (EC-1.1 replays up to
/// 30 s at once) is cut into slices so an abort is noticed between them.
const MAX_SLICE_SAMPLES: usize = 320 * SAMPLES_PER_MS;
/// With the 30 s of speech an EC-1.1 replay holds at most, a replay is then
/// at most 45 s of audio. That leaves room in [`TinyLimits::max_queued_audio`]
/// for what is said while the model catches up.
const MAX_REPLAY_SILENCE_MS: u32 = 15_000;
/// One language per session; "auto" is English in this version.
const DEFAULT_LANGUAGE: &str = "en";

/// A recognized word. `join` means it is written without a space before it.
#[derive(Debug, Clone, PartialEq)]
pub struct TinyWord {
    pub text: String,
    pub start_s: f32,
    pub end_s: f32,
    pub join: bool,
}

/// What the model reports, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum TinyEvent {
    /// Final words, after all earlier ones.
    Commit(Vec<TinyWord>),
    /// Replaces every committed word of the session.
    Replace(Vec<TinyWord>),
    /// The words that are not final yet, replacing the previous partial.
    Partial {
        open: Vec<TinyWord>,
        tail: Vec<TinyWord>,
    },
}

/// The installed model files of one language pack, with the SHA-256 each must
/// have. The download checksum does not protect a file that is replaced
/// afterwards, so [`RealBackend`] checks the bytes again before it parses
/// them and refuses a file without an expected checksum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TinyFiles {
    pub asr: PathBuf,
    pub vad: PathBuf,
    pub asr_sha256: Option<String>,
    pub vad_sha256: Option<String>,
}

/// The model-owning boundary. It is created on the caller's thread and from
/// then on only called from the engine's worker thread. No implementation may
/// initiate a network request: models are installed by `ModelManager`.
pub trait TinyBackend: Send + 'static {
    /// Loads the model files and opens one session; returns the language code in use.
    fn open(&mut self, files: &TinyFiles, lang: &str, threads: usize) -> Result<String, Error>;
    /// An error means the model is gone: the session then fails as a whole.
    fn push(&mut self, pcm: &[f32]) -> Result<Vec<TinyEvent>, Error>;
    fn finish(&mut self) -> Result<Vec<TinyEvent>, Error>;
    fn close(&mut self);
    /// Loads the models ahead of a session, so that the first `open` finds
    /// them. Unlike the other calls this runs on a thread of its own, on a
    /// backend that never serves a session. A backend that keeps nothing
    /// between sessions has nothing to do.
    fn warm(&mut self, _files: &TinyFiles, _threads: usize) -> Result<(), Error> {
        Ok(())
    }
}

/// How long the engine waits for the model and how much audio it holds for
/// it. Production uses [`TinyLimits::default`]; tests shorten the bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TinyLimits {
    /// `finalize` gives up after this long plus `finalize_audio_factor` times
    /// the audio the model has not processed yet.
    pub finalize_base: Duration,
    pub finalize_audio_factor: u32,
    /// More unprocessed audio than this fails the session: the model does
    /// not keep up, and the queue must not grow without limit.
    pub max_queued_audio: Duration,
}

impl Default for TinyLimits {
    /// The model decodes at 0.3 to 0.5 times real time on a desktop CPU and
    /// `finish` takes up to 1.3 s there. Twice the queued audio plus 5 s
    /// leaves a slow machine a fourfold margin before it is taken for a hung
    /// model. The queue holds a whole EC-1.1 replay (30 s) plus what is said
    /// while a model at real-time speed works through it (another 30 s), so
    /// `finalize` never waits longer than 125 s.
    fn default() -> Self {
        Self {
            finalize_base: Duration::from_secs(5),
            finalize_audio_factor: 2,
            max_queued_audio: Duration::from_secs(60),
        }
    }
}

impl TinyLimits {
    /// How long `finalize` may take with `queued_samples` still unprocessed.
    pub fn finalize_bound(&self, queued_samples: u64) -> Duration {
        self.finalize_base + audio_duration(queued_samples) * self.finalize_audio_factor
    }
}

fn audio_duration(samples: u64) -> Duration {
    Duration::from_micros(samples * 1_000 / SAMPLES_PER_MS as u64)
}

enum Command {
    Start {
        generation: u64,
        files: TinyFiles,
        language: String,
        threads: usize,
        events: mpsc::Sender<AsrEvent>,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    Audio {
        generation: u64,
        samples: Vec<f32>,
        queued: Arc<AtomicU64>,
    },
    Silence {
        generation: u64,
        samples: usize,
        queued: Arc<AtomicU64>,
    },
    Finish {
        generation: u64,
        reply: oneshot::Sender<Result<FinalTranscript, Error>>,
    },
    /// Wakes the worker so it closes an aborted session.
    Aborted,
}

/// Streaming local engine. Every session gets a new generation number; the
/// worker drops whatever belongs to an older one, so `abort` only has to bump
/// the number and never waits for the model.
pub struct TinyAsrEngine {
    commands: std_mpsc::Sender<Command>,
    shared: Arc<Shared>,
    generation: u64,
    files: TinyFiles,
    threads: usize,
    limits: TinyLimits,
    /// Samples of the current session the worker has not processed yet.
    queued: Arc<AtomicU64>,
}

impl TinyAsrEngine {
    /// Starts the worker thread. Nothing is loaded until `start`. The thread
    /// ends when the engine is dropped; it is never joined.
    pub fn new(backend: impl TinyBackend, files: TinyFiles, threads: usize) -> Self {
        Self::with_limits(backend, files, threads, TinyLimits::default())
    }

    /// [`Self::new`] with other bounds than production's.
    pub fn with_limits(
        backend: impl TinyBackend,
        files: TinyFiles,
        threads: usize,
        limits: TinyLimits,
    ) -> Self {
        let (commands, queue) = std_mpsc::channel();
        let shared = Arc::new(Shared::default());
        let worker = Worker {
            backend: Box::new(backend),
            shared: Arc::clone(&shared),
            session: None,
        };
        let spawned = std::thread::Builder::new()
            .name("whisperspree-tinyasr".into())
            .spawn(move || worker.run(queue));
        if let Err(error) = spawned {
            // The queue is gone with the closure, so `start` reports the failure.
            tracing::error!(%error, "tinyasr worker thread did not start");
        }
        Self {
            commands,
            shared,
            generation: 0,
            files,
            threads,
            limits,
            queued: Arc::default(),
        }
    }

    /// The audio of the current session the model has not processed yet.
    pub fn queued_audio(&self) -> Duration {
        audio_duration(self.queued.load(Ordering::SeqCst))
    }

    /// Ends the current generation and returns the next one.
    fn next_generation(&mut self) -> u64 {
        self.generation = self.shared.live.fetch_add(1, Ordering::SeqCst) + 1;
        self.generation
    }

    fn send(&self, command: Command) -> Result<(), Error> {
        self.commands.send(command).map_err(|_| worker_stopped())
    }

    /// The reason the current session failed on the worker, if it did.
    fn failure(&self) -> Result<(), Error> {
        match &*self.shared.failed() {
            Some((generation, error)) if *generation == self.generation => Err(error.clone()),
            _ => Ok(()),
        }
    }

    /// Queues `command`, which carries `samples` of audio or silence, unless
    /// the session has failed or the model is too far behind.
    fn enqueue(
        &mut self,
        samples: usize,
        command: impl FnOnce(u64, Arc<AtomicU64>) -> Command,
    ) -> Result<(), Error> {
        self.failure()?;
        let queued = self.queued.load(Ordering::SeqCst) + samples as u64;
        if audio_duration(queued) > self.limits.max_queued_audio {
            let behind = self.limits.max_queued_audio.as_secs();
            return Err(self.give_up(Error::AsrSlow(format!(
                "tinyasr fell more than {behind} s behind the microphone"
            ))));
        }
        self.queued.fetch_add(samples as u64, Ordering::SeqCst);
        self.send(command(self.generation, Arc::clone(&self.queued)))
    }

    /// Ends the current session as failed without waiting for the model: the
    /// worker drops what is queued and whatever the model still returns, and
    /// every later call of this session reports `error`.
    fn give_up(&mut self, error: Error) -> Error {
        tracing::warn!(
            code = error.code(),
            queued_ms = self.queued_audio().as_millis() as u64,
            "tinyasr session abandoned"
        );
        *self.shared.failed() = Some((self.generation, error.clone()));
        self.shared.live.fetch_add(1, Ordering::SeqCst);
        let _ = self.commands.send(Command::Aborted);
        error
    }
}

fn worker_stopped() -> Error {
    Error::AsrLoad("tinyasr worker stopped".into())
}

#[async_trait]
impl SpeechRecognizer for TinyAsrEngine {
    async fn start(&mut self, cfg: AsrConfig, tx: mpsc::Sender<AsrEvent>) -> Result<(), Error> {
        let generation = self.next_generation();
        // Audio of an earlier session is counted where that session left it.
        self.queued = Arc::default();
        let (reply, opened) = oneshot::channel();
        self.send(Command::Start {
            generation,
            files: self.files.clone(),
            language: session_language(cfg.language.as_deref()),
            threads: self.threads,
            events: tx,
            reply,
        })?;
        opened.await.map_err(|_| worker_stopped())?
    }

    fn feed(&mut self, pcm_16k_mono: &[f32]) -> Result<(), Error> {
        let samples = pcm_16k_mono.to_vec();
        self.enqueue(samples.len(), |generation, queued| Command::Audio {
            generation,
            samples,
            queued,
        })
    }

    /// A model that died while listening ends the session here: the session
    /// loop calls this on every round.
    async fn service(&mut self) -> Result<(), Error> {
        self.failure()
    }

    /// The voice gate drops silence; the model needs it to end a sentence.
    fn endpoint_silence(&mut self, silence_ms: u32) -> Result<(), Error> {
        let samples = silence_ms as usize * SAMPLES_PER_MS;
        self.enqueue(samples, |generation, queued| Command::Silence {
            generation,
            samples,
            queued,
        })
    }

    /// Every pause is that much audio for the model to work through, and a
    /// replay queues all of them at once.
    fn replay_silence_limit_ms(&self) -> Option<u32> {
        Some(MAX_REPLAY_SILENCE_MS)
    }

    /// Waits for the model to work through what is queued, but not for good:
    /// a model that hangs or cannot keep up fails the session with `ASR-SLOW`
    /// and is left behind, so the session thread is free again.
    async fn finalize(&mut self) -> Result<FinalTranscript, Error> {
        self.failure()?;
        let (reply, finished) = oneshot::channel();
        self.send(Command::Finish {
            generation: self.generation,
            reply,
        })?;
        let bound = self
            .limits
            .finalize_bound(self.queued.load(Ordering::SeqCst));
        match tokio::time::timeout(bound, finished).await {
            Ok(finished) => finished.map_err(|_| {
                Error::AsrLoad("tinyasr session ended before it was finalized".into())
            })?,
            Err(_) => Err(self.give_up(Error::AsrSlow(format!(
                "tinyasr did not finish within {} s",
                bound.as_secs()
            )))),
        }
    }

    async fn abort(&mut self) {
        self.next_generation();
        let _ = self.commands.send(Command::Aborted);
    }
}

/// One bare lower-case language code: region tags are stripped (`en-US`,
/// `EN_us` → `en`) and no choice or "auto" means English.
fn session_language(configured: Option<&str>) -> String {
    let configured = configured.map_or("", str::trim);
    if configured.is_empty() || configured.eq_ignore_ascii_case("auto") {
        return DEFAULT_LANGUAGE.to_owned();
    }
    let bare = configured.split(['-', '_']).next().unwrap_or_default();
    bare.to_lowercase()
}

/// What the engine and its worker both see.
#[derive(Default)]
struct Shared {
    /// The generation that may still produce events.
    live: AtomicU64,
    /// The session whose model died, with the reason.
    failed: Mutex<Option<(u64, Error)>>,
}

impl Shared {
    fn failed(&self) -> MutexGuard<'_, Option<(u64, Error)>> {
        self.failed.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Segment {
    text: String,
    words: Vec<WordTiming>,
}

impl Segment {
    fn new(words: &[TinyWord]) -> Self {
        Self {
            text: join_words(words.iter()),
            words: word_timings(words),
        }
    }
}

/// The worker's side of one started session.
struct Session {
    generation: u64,
    shared: Arc<Shared>,
    events: mpsc::Sender<AsrEvent>,
    language: String,
    segments: Vec<Segment>,
    samples: usize,
    partials: usize,
}

impl Session {
    /// False once the engine aborted or restarted: nothing may be sent anymore.
    fn is_live(&self) -> bool {
        self.shared.live.load(Ordering::SeqCst) == self.generation
    }

    fn apply(&mut self, events: Vec<TinyEvent>) {
        for event in events {
            match event {
                TinyEvent::Commit(words) if words.is_empty() => {}
                TinyEvent::Commit(words) => {
                    let segment = Segment::new(&words);
                    // The session task drains this channel on its own task, so
                    // waiting for room here cannot stall the session.
                    let _ = self.events.blocking_send(AsrEvent::Segment {
                        text: segment.text.clone(),
                        words: segment.words.clone(),
                    });
                    self.segments.push(segment);
                }
                TinyEvent::Replace(words) => {
                    self.segments.clear();
                    if !words.is_empty() {
                        self.segments.push(Segment::new(&words));
                    }
                }
                TinyEvent::Partial { open, tail } => {
                    self.partials += 1;
                    // A preview is replaced by the next one; never wait for room.
                    let _ = self.events.try_send(AsrEvent::Partial {
                        text: join_words(open.iter().chain(&tail)),
                    });
                }
            }
        }
    }

    fn transcript(&self) -> FinalTranscript {
        let texts: Vec<&str> = self
            .segments
            .iter()
            .map(|segment| segment.text.as_str())
            .filter(|text| !text.is_empty())
            .collect();
        FinalTranscript {
            text: texts.join(" "),
            words: self
                .segments
                .iter()
                .flat_map(|segment| segment.words.iter().cloned())
                .collect(),
            language: Some(self.language.clone()),
        }
    }
}

/// The session `generation` belongs to, while it may still produce events.
fn current(session: &mut Option<Session>, generation: u64) -> Option<&mut Session> {
    session
        .as_mut()
        .filter(|session| session.generation == generation && session.is_live())
}

struct Worker {
    backend: Box<dyn TinyBackend>,
    shared: Arc<Shared>,
    session: Option<Session>,
}

impl Worker {
    /// Runs until the engine is dropped. The backend is dropped on this thread.
    fn run(mut self, queue: std_mpsc::Receiver<Command>) {
        while let Ok(command) = queue.recv() {
            if self.session.as_ref().is_some_and(|open| !open.is_live()) {
                self.close();
            }
            match command {
                Command::Start {
                    generation,
                    files,
                    language,
                    threads,
                    events,
                    reply,
                } => {
                    let opened = self.start(generation, &files, &language, threads, events);
                    let _ = reply.send(opened);
                }
                Command::Audio {
                    generation,
                    samples,
                    queued,
                } => {
                    self.push(generation, &samples, &queued);
                }
                Command::Silence {
                    generation,
                    samples,
                    queued,
                } => {
                    let zeros = vec![0.0; samples.min(MAX_SLICE_SAMPLES)];
                    let mut left = samples;
                    while left > 0 {
                        let slice = &zeros[..left.min(zeros.len())];
                        left -= slice.len();
                        if !self.push(generation, slice, &queued) {
                            break;
                        }
                    }
                    // What an ended session did not hear is off the queue too.
                    queued.fetch_sub(left as u64, Ordering::SeqCst);
                }
                Command::Finish { generation, reply } => {
                    if let Some(finished) = self.finish(generation) {
                        let _ = reply.send(finished);
                    }
                }
                Command::Aborted => {}
            }
        }
        self.close();
    }

    fn start(
        &mut self,
        generation: u64,
        files: &TinyFiles,
        language: &str,
        threads: usize,
        events: mpsc::Sender<AsrEvent>,
    ) -> Result<(), Error> {
        self.close();
        let started = Instant::now();
        let language = self
            .backend
            .open(files, language, threads)
            .inspect_err(|error| {
                tracing::warn!(code = error.code(), "tinyasr session did not open");
            })?;
        tracing::debug!(
            language = %language,
            threads,
            open_ms = started.elapsed().as_millis() as u64,
            "tinyasr session opened"
        );
        self.session = Some(Session {
            generation,
            shared: Arc::clone(&self.shared),
            events,
            language,
            segments: Vec::new(),
            samples: 0,
            partials: 0,
        });
        Ok(())
    }

    /// Pushes `samples` in slices. False once the session is gone, aborted or
    /// failed; what the model returns after an abort is dropped.
    /// Every sample leaves `queued`, heard or not.
    fn push(&mut self, generation: u64, samples: &[f32], queued: &AtomicU64) -> bool {
        let mut left = samples.len();
        let pushed = samples.chunks(MAX_SLICE_SAMPLES).all(|slice| {
            let pushed = self.push_slice(generation, slice);
            if pushed {
                left -= slice.len();
                queued.fetch_sub(slice.len() as u64, Ordering::SeqCst);
            }
            pushed
        });
        queued.fetch_sub(left as u64, Ordering::SeqCst);
        pushed
    }

    fn push_slice(&mut self, generation: u64, slice: &[f32]) -> bool {
        let Some(session) = current(&mut self.session, generation) else {
            return false;
        };
        let pushed = self.backend.push(slice);
        if !session.is_live() {
            return false;
        }
        match pushed {
            Ok(events) => {
                session.samples += slice.len();
                session.apply(events);
                true
            }
            Err(error) => {
                self.fail(generation, error);
                false
            }
        }
    }

    /// `None` when there is no such session to answer for: the caller then
    /// learns that from the dropped reply.
    fn finish(&mut self, generation: u64) -> Option<Result<FinalTranscript, Error>> {
        let Some(session) = current(&mut self.session, generation) else {
            // A session that failed earlier ends with its own error.
            return match &*self.shared.failed() {
                Some((failed, error)) if *failed == generation => Some(Err(error.clone())),
                _ => None,
            };
        };
        let started = Instant::now();
        let finished = self.backend.finish();
        if !session.is_live() {
            return None;
        }
        let events = match finished {
            Ok(events) => events,
            Err(error) => {
                self.fail(generation, error.clone());
                return Some(Err(error));
            }
        };
        session.apply(events);
        let transcript = session.transcript();
        // §12 P-3: counts and durations only, never text.
        tracing::debug!(
            audio_ms = (session.samples / SAMPLES_PER_MS) as u64,
            segments = session.segments.len(),
            words = transcript.words.len(),
            partials = session.partials,
            finish_ms = started.elapsed().as_millis() as u64,
            "tinyasr session finished"
        );
        self.close();
        Some(Ok(transcript))
    }

    /// The model is gone: the session ends here and every later call of the
    /// engine reports `error`. What was committed so far is not a transcript.
    fn fail(&mut self, generation: u64, error: Error) {
        tracing::warn!(code = error.code(), "tinyasr session failed");
        *self.shared.failed() = Some((generation, error));
        self.close();
    }

    fn close(&mut self) {
        if self.session.take().is_some() {
            self.backend.close();
        }
    }
}

/// A space before each word unless it is marked `join` or starts the text.
fn join_words<'a>(words: impl Iterator<Item = &'a TinyWord>) -> String {
    let mut text = String::new();
    for word in words {
        if !word.join && !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&word.text);
    }
    text
}

/// Timings at whitespace-word granularity (§8.2): a `join` word extends the
/// word before it.
fn word_timings(words: &[TinyWord]) -> Vec<WordTiming> {
    let mut timings: Vec<WordTiming> = Vec::new();
    for word in words {
        let (start, end) = (seconds_to_ms(word.start_s), seconds_to_ms(word.end_s));
        match timings.last_mut().filter(|_| word.join) {
            Some(last) => {
                last.w.push_str(&word.text);
                last.e = last.e.max(end);
            }
            None => timings.push(WordTiming {
                w: word.text.clone(),
                s: start,
                e: end.max(start),
            }),
        }
    }
    timings
}

fn seconds_to_ms(seconds: f32) -> u32 {
    // `as` saturates: a negative or NaN time becomes 0.
    (f64::from(seconds) * 1_000.0).round() as u32
}

// --- Production backend ------------------------------------------------------
//
// `tinyasr::Session` borrows the `Models` it was created from and is not
// `Send`, so the pair cannot be stored in a struct that moves between threads.
// `RealBackend` therefore holds only a channel: a model thread keeps the models
// in a stack frame, the session borrows from that frame, and both are created
// and dropped there. The thread starts at the first `open` and ends when the
// backend is dropped.

type Loaded = (TinyFiles, usize, Arc<::tinyasr::Models>);
type ModelCache = Arc<Mutex<Option<Loaded>>>;

enum Call {
    Open {
        files: TinyFiles,
        lang: String,
        threads: usize,
        reply: std_mpsc::Sender<Result<String, Error>>,
    },
    Push(Vec<f32>, std_mpsc::Sender<Vec<TinyEvent>>),
    Finish(std_mpsc::Sender<Vec<TinyEvent>>),
    Close,
}

/// [`TinyBackend`] over the vendored tinyasr library. Loads nothing until `open`.
#[derive(Default)]
pub struct RealBackend {
    models: ModelCache,
    calls: Option<std_mpsc::Sender<Call>>,
}

impl RealBackend {
    /// A backend for another engine that reuses the models this one loaded, so
    /// a second dictation does not load the same files again.
    pub fn sharing_models(&self) -> Self {
        Self {
            models: Arc::clone(&self.models),
            calls: None,
        }
    }

    /// Sends one call to the model thread and waits for its answer. An error
    /// when no session is open or the thread is gone, for instance after a
    /// panic in the model library; the next call then starts a new thread.
    fn ask<T>(&mut self, call: impl FnOnce(std_mpsc::Sender<T>) -> Call) -> Result<T, Error> {
        let models = &self.models;
        let calls = self.calls.get_or_insert_with(|| {
            let (calls, queue) = std_mpsc::channel();
            let models = Arc::clone(models);
            let _ = std::thread::Builder::new()
                .name("whisperspree-tinyasr-model".into())
                .spawn(move || serve_models(&models, &queue));
            calls
        });
        let (reply, answer) = std_mpsc::channel();
        let answered = calls
            .send(call(reply))
            .ok()
            .and_then(|()| answer.recv().ok());
        if answered.is_none() {
            // Dropping the sender ends a thread that is still there.
            self.calls = None;
        }
        answered.ok_or_else(model_stopped)
    }
}

impl TinyBackend for RealBackend {
    fn open(&mut self, files: &TinyFiles, lang: &str, threads: usize) -> Result<String, Error> {
        let files = files.clone();
        let lang = lang.to_owned();
        self.ask(|reply| Call::Open {
            files,
            lang,
            threads,
            reply,
        })
        .unwrap_or_else(Err)
    }

    fn push(&mut self, pcm: &[f32]) -> Result<Vec<TinyEvent>, Error> {
        self.ask(|reply| Call::Push(pcm.to_vec(), reply))
    }

    fn finish(&mut self) -> Result<Vec<TinyEvent>, Error> {
        self.ask(Call::Finish)
    }

    fn close(&mut self) {
        if let Some(calls) = &self.calls {
            let _ = calls.send(Call::Close);
        }
    }

    /// Reads, verifies and parses the files into the shared cache, on the
    /// calling thread.
    fn warm(&mut self, files: &TinyFiles, threads: usize) -> Result<(), Error> {
        load_models(&self.models, files, threads).map(drop)
    }
}

/// No session is open, or the model thread ended (it does when the model
/// library panics). Never "no events": that would end a dictation as silence.
fn model_stopped() -> Error {
    Error::AsrLoad("the tinyasr model stopped".into())
}

/// The model thread: one session at a time, borrowing the models held here.
fn serve_models(cache: &ModelCache, queue: &std_mpsc::Receiver<Call>) {
    let mut next = queue.recv().ok();
    while let Some(call) = next.take() {
        // Without an open session only `Open` means anything. Any other call
        // is dropped here, before the next one is awaited: its caller waits
        // on the reply channel inside it and reads the drop as a failed model.
        let (files, lang, threads, reply) = match call {
            Call::Open {
                files,
                lang,
                threads,
                reply,
            } => (files, lang, threads, reply),
            other => {
                drop(other);
                next = queue.recv().ok();
                continue;
            }
        };
        {
            match load_models(cache, &files, threads) {
                Err(error) => drop(reply.send(Err(error))),
                Ok(models) => {
                    match ::tinyasr::Session::new(&models, &lang, ::tinyasr::Options::default()) {
                        Err(_) => drop(reply.send(Err(Error::AsrNoModel(format!(
                            "the installed tinyasr pack has no language '{lang}'"
                        ))))),
                        Ok(mut session) => {
                            let _ = reply.send(Ok(session.lang().to_owned()));
                            next = serve_session(&mut session, queue);
                        }
                    }
                }
            }
        }
        next = next.or_else(|| queue.recv().ok());
    }
}

/// Serves one session until it is closed. Returns the `Open` that replaced it.
fn serve_session(
    session: &mut ::tinyasr::Session<'_>,
    queue: &std_mpsc::Receiver<Call>,
) -> Option<Call> {
    loop {
        match queue.recv().ok()? {
            Call::Push(pcm, reply) => drop(reply.send(tiny_events(session.push(&pcm)))),
            Call::Finish(reply) => drop(reply.send(tiny_events(session.finish()))),
            Call::Close => return None,
            open @ Call::Open { .. } => return Some(open),
        }
    }
}

/// The cached models for `files`, loaded again only when the paths, the
/// expected checksums or the thread count change. The files are read and
/// verified once: a file replaced while the app runs is not read again, so it
/// has no effect until the next launch, where it is verified.
fn load_models(
    cache: &ModelCache,
    files: &TinyFiles,
    threads: usize,
) -> Result<Arc<::tinyasr::Models>, Error> {
    let mut cached = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, _, models)) = cached
        .as_ref()
        .filter(|(loaded, with, _)| loaded == files && *with == threads)
    {
        return Ok(Arc::clone(models));
    }
    // Release the old models first; two sets need not fit in memory.
    *cached = None;
    if !files.asr.is_file() || !files.vad.is_file() {
        return Err(Error::AsrNoModel(
            "no installed tinyasr language pack".into(),
        ));
    }
    let started = Instant::now();
    let asr = read_verified(&files.asr, files.asr_sha256.as_deref(), "language pack")?;
    let vad = read_verified(
        &files.vad,
        files.vad_sha256.as_deref(),
        "voice-activity model",
    )?;
    let verify_ms = started.elapsed().as_millis() as u64;
    // The library parses exactly the bytes that were verified.
    let mut models = ::tinyasr::Models::load(::tinyasr::Files {
        asr: &asr,
        vad: &vad,
    })
    .map_err(|error| Error::AsrLoad(format!("loading tinyasr model: {error}")))?;
    tracing::debug!(
        verify_ms,
        load_ms = started.elapsed().as_millis() as u64,
        "tinyasr models verified and loaded"
    );
    models.set_threads(threads);
    let models = Arc::new(models);
    *cached = Some((files.clone(), threads, Arc::clone(&models)));
    Ok(models)
}

/// The bytes of an installed model file, once they match the SHA-256 the
/// manifest pins for it. `kind` names the file in the message; a path never
/// appears there.
fn read_verified(path: &Path, expected: Option<&str>, kind: &str) -> Result<Vec<u8>, Error> {
    let refused = |reason: &str| {
        let error = Error::AsrLoad(format!("the installed tinyasr {kind} {reason}"));
        tracing::warn!(code = error.code(), "tinyasr model file refused");
        error
    };
    let Some(expected) = expected else {
        return Err(refused("has no expected checksum"));
    };
    let bytes = std::fs::read(path).map_err(|_| refused("cannot be read"))?;
    let actual = format!("{:x}", Sha256::digest(&bytes));
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(refused("does not match its checksum"));
    }
    Ok(bytes)
}

fn tiny_events(events: Vec<::tinyasr::Event>) -> Vec<TinyEvent> {
    let words = |words: Vec<::tinyasr::Word>| -> Vec<TinyWord> {
        words
            .into_iter()
            .map(|word| TinyWord {
                text: word.text,
                start_s: word.start,
                end_s: word.end,
                join: word.join,
            })
            .collect()
    };
    events
        .into_iter()
        .filter_map(|event| match event {
            ::tinyasr::Event::Commit(committed) => Some(TinyEvent::Commit(words(committed))),
            ::tinyasr::Event::Replace(replaced) => Some(TinyEvent::Replace(words(replaced))),
            ::tinyasr::Event::Partial { open, tail } => Some(TinyEvent::Partial {
                open: words(open),
                tail: words(tail),
            }),
            // End-of-turn diagnostics.
            ::tinyasr::Event::Eou { .. } => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_word(text: &str, start: f32, end: f32, join: bool) -> ::tinyasr::Word {
        ::tinyasr::Word {
            text: text.to_owned(),
            start,
            end,
            join,
        }
    }

    fn word(text: &str, start_s: f32, end_s: f32, join: bool) -> TinyWord {
        TinyWord {
            text: text.to_owned(),
            start_s,
            end_s,
            join,
        }
    }

    #[test]
    fn model_events_keep_their_order_and_words_and_diagnostics_are_dropped() {
        let events = vec![
            ::tinyasr::Event::Partial {
                open: vec![model_word("hel", 0.0, 0.25, false)],
                tail: vec![model_word("lo", 0.25, 0.5, true)],
            },
            ::tinyasr::Event::Eou { at: 0.5, p: 0.9 },
            ::tinyasr::Event::Commit(vec![
                model_word("hello", 0.0, 0.5, false),
                model_word(",", 0.5, 0.5, true),
            ]),
            ::tinyasr::Event::Replace(vec![model_word("Hello", 0.0, 0.5, false)]),
            ::tinyasr::Event::Commit(Vec::new()),
        ];

        assert_eq!(
            tiny_events(events),
            [
                TinyEvent::Partial {
                    open: vec![word("hel", 0.0, 0.25, false)],
                    tail: vec![word("lo", 0.25, 0.5, true)],
                },
                TinyEvent::Commit(vec![
                    word("hello", 0.0, 0.5, false),
                    word(",", 0.5, 0.5, true),
                ]),
                TinyEvent::Replace(vec![word("Hello", 0.0, 0.5, false)]),
                TinyEvent::Commit(Vec::new()),
            ]
        );
        assert_eq!(tiny_events(Vec::new()), []);
        let only_diagnostics = vec![::tinyasr::Event::Eou { at: 1.0, p: 0.1 }];
        assert_eq!(tiny_events(only_diagnostics), []);
    }
}
