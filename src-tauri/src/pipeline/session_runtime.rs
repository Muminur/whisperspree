//! The thread that owns dictation sessions, from hotkey to injected text.
//!
//! Nothing here depends on the operating system: the microphone, the frontmost
//! window, the recognizers and the injector are supplied by the caller.

use super::{
    command_layer::CommandLayer,
    run_injection_phase,
    session::warn_emit,
    session_pump::{CapturePoller, FrameGate},
    session_task::{LiveCaptureSession, SessionTask, SessionTaskEvent},
    ContextDetector, CoordinatorRuntime, DictationRuntime, Microphone, PendingStop,
    SessionEventSink, SessionState,
};
use crate::{
    asr::{
        engines::{EngineProvider, SelectedEngine},
        mode::EngineMode,
        AsrEvent,
    },
    audio::{CaptureProcessor, CAPTURE_QUEUE_HEADROOM},
    error::Error,
    inject::Injector,
    store::settings::{Settings, SettingsStore},
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::mpsc as async_mpsc;

/// How often a live session is polled.
const POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Audio still recorded after the release (SM-4).
const RELEASE_TAIL: Duration = Duration::from_millis(super::TAIL_MS as u64);
/// How often the idle production runtime looks for a pack to load ahead: soon
/// enough for the first dictation after a download, rare enough to cost
/// nothing.
const PREWARM_RECHECK: Duration = Duration::from_secs(5);
/// Decoder-side ring: ten seconds of 16 kHz audio.
const CAPTURE_RING_SAMPLES: usize = 160_000;

/// The microphone as the runtime uses it, on top of its open/close lifecycle.
pub trait SessionMicrophone: Microphone {
    fn select_device(&mut self, device_id: Option<String>);
    /// The capture consumer; available once after each `open`.
    fn take_processor(&mut self) -> Option<CaptureProcessor>;
    fn has_stream_error(&self) -> bool;
}

/// The coordinator tracks the microphone state; the runtime opens the device.
struct NoopMicrophone;

impl Microphone for NoopMicrophone {
    fn open(&mut self) -> Result<(), Error> {
        Ok(())
    }
    fn close(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

struct ActiveSession<R, G> {
    session: LiveCaptureSession<R, G>,
    events: async_mpsc::UnboundedReceiver<SessionTaskEvent>,
    id: String,
    mode: EngineMode,
    /// Final segments of the utterance, for the voice commands.
    segments: Vec<String>,
    /// Cancelled while finalizing: a result the recognizer still delivered
    /// is not published.
    cancelled: bool,
}

impl<R, G> ActiveSession<R, G> {
    /// FR-5.2 / T3.2: the HUD badge shows the recognizer actually running.
    fn engine(&self) -> &'static str {
        match self.mode {
            EngineMode::Local => "local",
            EngineMode::Cloud => "cloud",
        }
    }

    /// EC-1.1 applies to a cloud session whose stream is gone for good.
    fn can_continue_locally(&self, error: &Error) -> bool {
        self.mode == EngineMode::Cloud && matches!(error, Error::NetStream(_))
    }
}

#[derive(Default)]
struct Drained {
    silence_only: bool,
    final_text: Option<String>,
    /// The recognizer reported its stream as lost. Not published yet: that
    /// depends on whether another recognizer can take over.
    stream_lost: Option<Error>,
}

/// Owner of at most one live session. All calls run on one thread.
pub struct SessionLoop<M, C, P: EngineProvider, G> {
    coordinator: CoordinatorRuntime<NoopMicrophone, C>,
    microphone: M,
    engines: P,
    new_gate: fn() -> G,
    settings: Arc<Mutex<SettingsStore>>,
    injector: Arc<dyn Injector>,
    executor: tokio::runtime::Runtime,
    sink: Option<Arc<dyn SessionEventSink>>,
    active: Option<ActiveSession<P::Recognizer, G>>,
    /// Raised by a cancel request before it is queued, so that a `stop` which
    /// is waiting for the recognizer can serve it.
    cancel_requested: Option<Arc<AtomicBool>>,
    /// The session a queued cancel request was meant for has already ended.
    cancel_served: bool,
    /// How often an idle loop lets the provider load models ahead, and when
    /// it does so next. `None`: never.
    prewarm: Option<(Duration, Instant)>,
}

impl<M, C, P, G> SessionLoop<M, C, P, G>
where
    M: SessionMicrophone,
    C: ContextDetector,
    P: EngineProvider,
    G: FrameGate,
{
    pub fn new(
        microphone: M,
        context: C,
        engines: P,
        new_gate: fn() -> G,
        settings: Arc<Mutex<SettingsStore>>,
        injector: Arc<dyn Injector>,
    ) -> Result<Self, Error> {
        // A worker thread keeps the websocket and live decodes running while
        // this thread polls audio; a current-thread runtime would stop them.
        let executor = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("whisperspree-asr")
            .enable_all()
            .build()
            .map_err(|error| Error::AsrLoad(format!("starting the ASR runtime: {error}")))?;
        Ok(Self {
            coordinator: CoordinatorRuntime::new(NoopMicrophone, context),
            microphone,
            engines,
            new_gate,
            settings,
            injector,
            executor,
            sink: None,
            active: None,
            cancel_requested: None,
            cancel_served: false,
            prewarm: None,
        })
    }

    /// From the next idle round on, and then every `recheck`, the provider
    /// may load ahead what a local session would otherwise load at the key
    /// press. Checking again picks up a model that was installed, or a
    /// setting that was changed, while the app runs; it costs a settings read
    /// and a few file lookups.
    pub fn enable_prewarm(&mut self, recheck: Duration) {
        self.prewarm = Some((recheck, Instant::now()));
    }

    fn prewarm_when_due(&mut self) {
        let Some((recheck, due)) = self.prewarm else {
            return;
        };
        let now = Instant::now();
        if now < due {
            return;
        }
        self.prewarm = Some((recheck, now + recheck));
        if let Ok(settings) = self.current_settings() {
            self.engines.prewarm(&settings);
        }
    }

    pub fn set_event_sink(&mut self, sink: Arc<dyn SessionEventSink>) {
        self.sink = Some(sink);
    }

    /// The flag a cancel request raises before it is queued. A `stop` that
    /// waits for the recognizer reads it, because the request itself is only
    /// read after that `stop` has returned.
    pub fn set_cancel_signal(&mut self, requested: Arc<AtomicBool>) {
        self.cancel_requested = Some(requested);
    }

    pub fn start(&mut self) -> Result<(), Error> {
        if self.active.is_some() {
            return Err(Error::IllegalTransition("session already active".into()));
        }
        let mut id = self.coordinator.next_session_id();
        match self.open_session(&mut id) {
            Ok(session) => {
                self.emit_state(&session.id, SessionState::Listening, session.engine());
                self.active = Some(session);
                Ok(())
            }
            Err(error) => {
                self.close_microphone();
                self.end_failed(&id, "unknown", &error);
                Err(error)
            }
        }
    }

    pub fn stop(&mut self) -> Result<(), Error> {
        let Some(mut current) = self.active.take() else {
            self.coordinator.stop_control()?;
            return self.coordinator.reset_control();
        };
        self.emit_state(&current.id, SessionState::Finalizing, current.engine());
        let released = self.release(&mut current);
        self.close_microphone();
        let mut finished = match released {
            Ok(()) => self.finalize(&mut current),
            Err(error) => Some(Err(error)),
        };
        let mut drained = self.drain(&mut current);
        if let Some(Err(lost)) = &finished {
            if current.can_continue_locally(lost) {
                let lost = lost.clone();
                let continued = match self.continue_locally(&mut current, &lost) {
                    Ok(()) => self.finalize(&mut current),
                    Err(error) => Some(Err(error)),
                };
                finished = continued.map(|finalized| {
                    finalized.map_err(|error| {
                        tracing::warn!(code = %error.code(), %error, "local fallback failed");
                        lost
                    })
                });
                drained = self.drain(&mut current);
            }
        }
        let Some(finished) = finished else {
            // Cancelled while finalizing; the request itself is still queued.
            self.cancel_served = true;
            return self.end_cancelled(&current);
        };
        match finished {
            Ok(()) => self.deliver(&current, drained),
            Err(error) => {
                self.executor.block_on(current.session.fail(error.clone()));
                self.end_failed(&current.id, current.engine(), &error);
                Err(error)
            }
        }
    }

    pub fn cancel(&mut self) -> Result<(), Error> {
        if let Some(requested) = &self.cancel_requested {
            requested.store(false, Ordering::SeqCst);
        }
        if std::mem::take(&mut self.cancel_served) {
            return Ok(());
        }
        let Some(mut current) = self.active.take() else {
            self.coordinator.cancel_control()?;
            return self.coordinator.reset_control();
        };
        let cancelled = self.executor.block_on(current.session.cancel());
        self.drain(&mut current);
        cancelled.and(self.end_cancelled(&current))
    }

    /// Discards an accidental tap: no cancellation is shown or recorded.
    pub fn cancel_silent(&mut self) -> Result<(), Error> {
        let Some(mut current) = self.active.take() else {
            return if self.coordinator.state()? == SessionState::Idle {
                Ok(())
            } else {
                self.coordinator.reset_control()
            };
        };
        let cancelled = self.executor.block_on(current.session.cancel());
        cancelled.and(self.end_cancelled(&current))
    }

    pub fn toggle(&mut self) -> Result<(), Error> {
        if self.active.is_some() {
            self.stop()
        } else {
            self.start()
        }
    }

    /// One round of live work: capture, recognizer upkeep, events.
    pub fn tick(&mut self) {
        let Some(mut current) = self.active.take() else {
            self.prewarm_when_due();
            return;
        };
        let serviced = self.service(&mut current);
        let drained = self.drain(&mut current);
        let Some(error) = serviced.err().or(drained.stream_lost) else {
            self.active = Some(current);
            return;
        };
        if current.can_continue_locally(&error) {
            match self.continue_locally(&mut current, &error) {
                Ok(()) => {
                    self.emit_state(&current.id, SessionState::Listening, current.engine());
                    self.active = Some(current);
                    return;
                }
                Err(fallback) => {
                    tracing::warn!(code = %fallback.code(), error = %fallback, "local fallback failed");
                }
            }
        }
        tracing::warn!(code = %error.code(), %error, "live session failed");
        self.executor.block_on(current.session.fail(error.clone()));
        self.close_microphone();
        self.drain(&mut current);
        self.end_failed(&current.id, current.engine(), &error);
    }

    fn open_session(&mut self, id: &mut String) -> Result<ActiveSession<P::Recognizer, G>, Error> {
        *id = self.coordinator.start_control_with_id()?;
        let settings = self.current_settings()?;
        // Loading a model takes up to seconds, so the engine comes first:
        // recording starts when "Listening" is about to be true.
        let SelectedEngine {
            recognizer,
            config,
            mode,
        } = self.engines.select(&settings)?;
        let (sender, events) = async_mpsc::unbounded_channel();
        let mut task = SessionTask::new(recognizer, (self.new_gate)(), sender);
        if let Some(sink) = self.sink.clone() {
            task.set_speech_observer(Arc::new(move || sink.speech_observed()));
        }
        // A local engine may load its model only when it starts, and a model
        // that cannot be loaded must fail before anything is recorded. The
        // cloud engine starts after the microphone, as before: what is said
        // while it connects waits in the capture queue.
        let mut config = Some(config);
        if mode == EngineMode::Local {
            if let Some(config) = config.take() {
                self.executor.block_on(task.start(config))?;
            }
        }
        self.microphone
            .select_device(settings.audio.input_device_id.clone());
        self.microphone.open()?;
        let processor = self
            .microphone
            .take_processor()
            .ok_or_else(|| Error::MicDev("capture processor unavailable".into()))?;
        let mut session =
            LiveCaptureSession::new(CapturePoller::new(processor, CAPTURE_RING_SAMPLES), task);
        if let Some(config) = config {
            self.executor.block_on(session.start(config))?;
        }
        Ok(ActiveSession {
            session,
            events,
            id: id.clone(),
            mode,
            segments: Vec::new(),
            cancelled: false,
        })
    }

    fn service(&mut self, current: &mut ActiveSession<P::Recognizer, G>) -> Result<(), Error> {
        let level = {
            // Recognizers start background decodes from `feed`.
            let _runtime = self.executor.enter();
            current.session.poll_with_level(Instant::now())?
        };
        if self.microphone.has_stream_error() {
            return Err(Error::MicDev("input stream failed during dictation".into()));
        }
        if let (Some(level), Some(sink)) = (level, &self.sink) {
            warn_emit(
                sink.emit_audio_level(&current.id, level.rms, level.peak),
                "audio level event emission failed",
            );
        }
        self.executor.block_on(current.session.service())
    }

    /// Hands over the audio up to the release and records the tail. A lost
    /// stream still records it, because the fallback needs the last word too.
    fn release(&mut self, current: &mut ActiveSession<P::Recognizer, G>) -> Result<(), Error> {
        let released_at = Instant::now();
        let flushed = {
            let _runtime = self.executor.enter();
            current.session.begin_release(released_at)
        };
        loop {
            current.session.poll(Instant::now())?;
            if released_at.elapsed() >= RELEASE_TAIL {
                return flushed;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// Waits for the recognizer's final result. `None` when a cancel was
    /// requested meanwhile: the session is then cancelled, not finished. This
    /// thread cannot read the request itself while it waits here, hence the
    /// flag.
    fn finalize(
        &mut self,
        current: &mut ActiveSession<P::Recognizer, G>,
    ) -> Option<Result<(), Error>> {
        let requested = self.cancel_requested.clone();
        let cancel_requested = || {
            let requested = requested.as_ref();
            requested.is_some_and(|requested| requested.swap(false, Ordering::SeqCst))
        };
        let finished = self.executor.block_on(async {
            let stop = current.session.stop();
            tokio::pin!(stop);
            loop {
                tokio::select! {
                    // A recognizer that finishes between two looks at the
                    // flag must not get a cancelled dictation typed.
                    finished = &mut stop => {
                        break (!cancel_requested()).then(|| finished.map(|_| ()));
                    }
                    () = tokio::time::sleep(POLL_INTERVAL) => {
                        if cancel_requested() {
                            break None;
                        }
                    }
                }
            }
        });
        if finished.is_none() {
            current.cancelled = true;
            let cancelled = self.executor.block_on(current.session.cancel());
            warn_emit(cancelled, "cancelling a finalizing session failed");
        }
        finished
    }

    /// EC-1.1: replaces the lost cloud recognizer by the local one. Text the
    /// cloud already finalized is kept; only the rest is recognized again.
    fn continue_locally(
        &mut self,
        current: &mut ActiveSession<P::Recognizer, G>,
        lost: &Error,
    ) -> Result<(), Error> {
        let settings = self.current_settings()?;
        let local = self.engines.local_fallback(&settings)?;
        let finalized = self
            .executor
            .block_on(current.session.retire_recognizer())
            .to_vec();
        // The last cloud events, before the local engine adds its own.
        self.drain(current);
        current.segments = finalized;
        self.executor.block_on(
            current
                .session
                .switch_recognizer(local.recognizer, local.config),
        )?;
        current.mode = local.mode;
        tracing::warn!(code = %lost.code(), error = %lost, "cloud stream lost; continuing on the local engine");
        self.emit_task(
            &current.id,
            SessionTaskEvent::Asr(AsrEvent::Error {
                error: lost.clone(),
            }),
        );
        Ok(())
    }

    /// Places the finished utterance for the user.
    fn deliver(
        &mut self,
        current: &ActiveSession<P::Recognizer, G>,
        drained: Drained,
    ) -> Result<(), Error> {
        if drained.silence_only {
            return self.end_idle(&current.id, current.engine());
        }
        let final_text = match drained.final_text {
            Some(text) => match self.apply_commands(text, &current.segments) {
                Some(text) => Some(text),
                None => {
                    self.emit_task(&current.id, SessionTaskEvent::Cancelled);
                    return self.end_idle(&current.id, current.engine());
                }
            },
            None => None,
        };
        let delivered = self
            .coordinator
            .stop_control()
            .and_then(|()| self.coordinator.finalized_control())
            .and_then(|()| {
                self.emit_state(&current.id, SessionState::PostProcessing, current.engine());
                run_injection_phase(
                    &self.coordinator,
                    self.injector.as_ref(),
                    self.sink.as_ref(),
                    &current.id,
                    final_text,
                )
            });
        if delivered.is_err() && self.coordinator.state()? != SessionState::Idle {
            warn_emit(
                self.end_idle(&current.id, current.engine()),
                "coordinator reset after an incomplete delivery failed",
            );
        }
        delivered
    }

    /// FR-3.3 spoken commands; `None` means the user cancelled by voice.
    fn apply_commands(&self, text: String, segments: &[String]) -> Option<String> {
        let enabled = self
            .current_settings()
            .is_ok_and(|settings| settings.commands.enabled);
        if !enabled {
            return Some(text);
        }
        // Commands address segments; use them only if they are the transcript.
        let segments = if segments.join(" ") == text {
            segments.to_vec()
        } else {
            vec![text]
        };
        let output = CommandLayer::new(true).apply(segments);
        (!output.cancelled).then(|| output.text())
    }

    fn drain(&self, current: &mut ActiveSession<P::Recognizer, G>) -> Drained {
        let mut drained = Drained::default();
        while let Ok(event) = current.events.try_recv() {
            match &event {
                SessionTaskEvent::Final(_) | SessionTaskEvent::SilenceOnly if current.cancelled => {
                    continue;
                }
                SessionTaskEvent::SilenceOnly => drained.silence_only = true,
                SessionTaskEvent::Final(transcript) => {
                    drained.final_text = Some(transcript.text.clone());
                }
                SessionTaskEvent::Asr(AsrEvent::Segment { text, .. }) => {
                    let text = text.trim();
                    if !text.is_empty() {
                        current.segments.push(text.to_owned());
                    }
                }
                SessionTaskEvent::Asr(AsrEvent::Error { error })
                    if current.can_continue_locally(error) =>
                {
                    drained.stream_lost = Some(error.clone());
                    continue;
                }
                // The caller holds this error and publishes the outcome.
                SessionTaskEvent::Failed(_) => continue,
                _ => {}
            }
            self.emit_task(&current.id, event);
        }
        drained
    }

    fn current_settings(&self) -> Result<Settings, Error> {
        self.settings
            .lock()
            .map_err(|_| Error::DbIo("settings lock failed in the session runtime".into()))?
            .get()
    }

    fn close_microphone(&mut self) {
        warn_emit(self.microphone.close(), "microphone close failed");
    }

    fn end_cancelled(&mut self, current: &ActiveSession<P::Recognizer, G>) -> Result<(), Error> {
        self.close_microphone();
        warn_emit(
            self.coordinator.cancel_control(),
            "coordinator cancel transition failed",
        );
        self.end_idle(&current.id, current.engine())
    }

    fn end_failed(&self, id: &str, engine: &str, error: &Error) {
        if !matches!(self.coordinator.state(), Ok(SessionState::Idle)) {
            warn_emit(
                self.coordinator.failed_control(),
                "coordinator failure transition failed",
            );
            warn_emit(
                self.coordinator.reset_control(),
                "coordinator reset after a failure failed",
            );
        }
        self.emit_state(id, SessionState::Error, engine);
        self.emit_task(id, SessionTaskEvent::Failed(error.clone()));
        self.emit_state(id, SessionState::Idle, engine);
    }

    /// Always publishes Idle: the hotkeys stay disarmed until it arrives.
    fn end_idle(&self, id: &str, engine: &str) -> Result<(), Error> {
        let reset = self.coordinator.reset_control();
        self.emit_state(id, SessionState::Idle, engine);
        reset
    }

    fn emit_state(&self, id: &str, state: SessionState, engine: &str) {
        if let Some(sink) = &self.sink {
            warn_emit(
                sink.emit_state(id, state, engine),
                "session state emission failed",
            );
        }
    }

    fn emit_task(&self, id: &str, event: SessionTaskEvent) {
        if let Some(sink) = &self.sink {
            warn_emit(sink.emit_task(id, event), "session task emission failed");
        }
    }
}

enum Command {
    Start(Sender<Result<(), Error>>),
    Stop(Sender<Result<(), Error>>),
    Cancel(Sender<Result<(), Error>>),
    CancelSilent(Sender<Result<(), Error>>),
    Toggle(Sender<Result<(), Error>>),
    SetEventSink(Arc<dyn SessionEventSink>),
}

/// Handle to the session thread, shared by hotkeys, tray actions and IPC.
pub struct SessionRuntime {
    commands: Sender<Command>,
    /// Tells a session thread that is waiting for a recognizer to finish
    /// that a cancel request is queued behind that wait.
    cancel_requested: Arc<AtomicBool>,
}

impl SessionRuntime {
    /// `build` runs on the session thread, which then owns everything it
    /// creates (the audio stream cannot move between threads). If it fails,
    /// every request reports that error.
    pub fn spawn<M, C, P, G>(
        build: impl FnOnce() -> Result<SessionLoop<M, C, P, G>, Error> + Send + 'static,
    ) -> Self
    where
        M: SessionMicrophone + 'static,
        C: ContextDetector + 'static,
        P: EngineProvider + 'static,
        G: FrameGate + 'static,
    {
        let (commands, receiver) = mpsc::channel();
        let cancel_requested = Arc::new(AtomicBool::new(false));
        let requested = Arc::clone(&cancel_requested);
        let spawned = thread::Builder::new()
            .name("whisperspree-session".into())
            .spawn(move || {
                let mut session = build();
                match &mut session {
                    Ok(session) => session.set_cancel_signal(requested),
                    Err(error) => {
                        tracing::error!(code = %error.code(), %error, "dictation is unavailable");
                    }
                }
                loop {
                    match receiver.recv_timeout(POLL_INTERVAL) {
                        Ok(command) => dispatch(&mut session, command),
                        Err(RecvTimeoutError::Timeout) => {
                            if let Ok(session) = &mut session {
                                session.tick();
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
        if let Err(error) = spawned {
            tracing::error!(%error, "the session thread could not start");
        }
        Self {
            commands,
            cancel_requested,
        }
    }

    fn call(&self, command: fn(Sender<Result<(), Error>>) -> Command) -> Result<(), Error> {
        self.request(command)()
    }

    /// Queues `command` now; the returned closure waits for its result.
    fn request(&self, command: fn(Sender<Result<(), Error>>) -> Command) -> PendingStop {
        let (reply, result) = mpsc::channel();
        let queued = self.commands.send(command(reply));
        Box::new(move || {
            queued.map_err(|_| Error::DbIo("session runtime thread stopped".into()))?;
            result
                .recv()
                .map_err(|_| Error::DbIo("session runtime reply dropped".into()))?
        })
    }
}

fn dispatch<M, C, P, G>(session: &mut Result<SessionLoop<M, C, P, G>, Error>, command: Command)
where
    M: SessionMicrophone,
    C: ContextDetector,
    P: EngineProvider,
    G: FrameGate,
{
    type Action<S> = fn(&mut S) -> Result<(), Error>;
    let (action, reply): (Action<SessionLoop<M, C, P, G>>, _) = match command {
        Command::Start(reply) => (SessionLoop::start, reply),
        Command::Stop(reply) => (SessionLoop::stop, reply),
        Command::Cancel(reply) => (SessionLoop::cancel, reply),
        Command::CancelSilent(reply) => (SessionLoop::cancel_silent, reply),
        Command::Toggle(reply) => (SessionLoop::toggle, reply),
        Command::SetEventSink(sink) => {
            if let Ok(session) = session {
                session.set_event_sink(sink);
            }
            return;
        }
    };
    let result = match session {
        Ok(session) => action(session),
        Err(error) => Err(error.clone()),
    };
    // A caller that went away does not need the result.
    let _ = reply.send(result);
}

impl DictationRuntime for SessionRuntime {
    fn start_dictation(&self) -> Result<(), Error> {
        self.call(Command::Start)
    }
    fn stop_dictation(&self) -> Result<(), Error> {
        self.call(Command::Stop)
    }
    fn stop_dictation_queued(&self) -> PendingStop {
        self.request(Command::Stop)
    }
    fn cancel_dictation(&self) -> Result<(), Error> {
        // The session thread may be waiting for a recognizer to finish and
        // would read the request only afterwards.
        self.cancel_requested.store(true, Ordering::SeqCst);
        self.call(Command::Cancel)
    }
    fn cancel_silent_dictation(&self) -> Result<(), Error> {
        self.call(Command::CancelSilent)
    }
    fn toggle_dictation(&self) -> Result<(), Error> {
        self.call(Command::Toggle)
    }
    fn set_event_sink(&self, sink: Arc<dyn SessionEventSink>) {
        if self.commands.send(Command::SetEventSink(sink)).is_err() {
            tracing::warn!("unable to install session event sink: session thread stopped");
        }
    }
}

/// The production runtime: CPAL capture, WebRTC VAD, installed tinyasr packs
/// and Whisper models, and Deepgram. Only the frontmost-window probe differs
/// per platform.
pub fn spawn_installed_runtime<C: ContextDetector + Send + 'static>(
    context: C,
    settings: Arc<Mutex<SettingsStore>>,
    injector: Arc<dyn Injector>,
    keys: Arc<dyn crate::store::keychain::KeyStore>,
) -> SessionRuntime {
    use crate::asr::{
        deepgram::TlsSocketConnector, engines::InstalledEngines, local_whisper::WhisperRsDecoder,
        model_manager::ModelManager, tinyasr::RealBackend,
    };
    SessionRuntime::spawn(move || {
        let models = ModelManager::new(crate::store::app_data_dir().join("models"))
            .map_err(|error| Error::AsrNoModel(error.to_string()))?;
        // Every tinyasr session shares the models the first one loaded.
        let tiny_models = RealBackend::default();
        let engines = InstalledEngines::new(
            Arc::clone(&settings),
            models,
            keys,
            TlsSocketConnector::new(),
            |path| WhisperRsDecoder::load(path),
            move || tiny_models.sharing_models(),
        );
        let mut session = SessionLoop::new(
            super::microphone::CpalMicrophone::new(None, CAPTURE_QUEUE_HEADROOM),
            context,
            engines,
            super::session_pump::local_vad_gate,
            settings,
            injector,
        )?;
        // The first tinyasr load reads and parses about 39 MB; done at the
        // key press it would cost the opening words of the first dictation.
        session.enable_prewarm(PREWARM_RECHECK);
        Ok(session)
    })
}
