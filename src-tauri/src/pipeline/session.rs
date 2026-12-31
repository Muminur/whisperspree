//! Session coordination state and transition invariants (T1.5).
//!
//! The coordinator runs on the session task.  The CPAL callback remains outside
//! this module: it only copies samples to the audio ring buffer (§5.4); callers
//! forward tail samples here from non-real-time work.

/// Entry point of the macOS dictation runtime (see [`super::session_runtime`]).
#[cfg(target_os = "macos")]
pub struct MacSessionRuntime;

#[cfg(target_os = "macos")]
impl MacSessionRuntime {
    pub fn spawn(
        settings: Arc<Mutex<crate::store::settings::SettingsStore>>,
        injector: Arc<dyn crate::inject::Injector>,
        keys: Arc<dyn crate::store::keychain::KeyStore>,
    ) -> super::session_runtime::SessionRuntime {
        super::session_runtime::spawn_installed_runtime(
            crate::context::macos::MacFrontmostSnapshot,
            settings,
            injector,
            keys,
        )
    }
}

use crate::pipeline::session_task::SessionTaskEvent;

/// Logs a failure that must not end the session.
pub(super) fn warn_emit(result: Result<(), Error>, context: &'static str) {
    if let Err(error) = result {
        tracing::warn!(code = %error.code(), %error, context);
    }
}

/// Runtime-facing bridge for typed §9.2 events. Implementations are installed
/// by the application shell after Tauri has created its AppHandle; the session
/// thread only invokes this non-real-time boundary while draining its queue.
pub trait SessionEventSink: Send + Sync {
    fn emit_task(&self, session_id: &str, event: SessionTaskEvent) -> Result<(), Error>;
    /// `engine` is the ACTUAL recognizer serving this session ("local"/"cloud");
    /// it drives the HUD badge (FR-5.2 / T3.2).
    fn emit_state(&self, session_id: &str, state: SessionState, engine: &str) -> Result<(), Error>;
    fn emit_audio_level(&self, _session_id: &str, _rms: f32, _peak: f32) -> Result<(), Error> {
        Ok(())
    }
    /// Notify the hotkey policy only after the coordinator has published Idle.
    /// The default keeps deterministic test sinks source-compatible.
    fn session_became_idle(&self, _at: std::time::Instant) {}
    /// §9.2 `inject:done {sessionId, method}` plus the P-5 history-suppression
    /// flag for secure-field outcomes. `persist_history=false` is consumed by
    /// the T6.1 history writer; absent writers treat it as informational.
    fn emit_injection_outcome(
        &self,
        _session_id: &str,
        _method: &str,
        _persist_history: bool,
    ) -> Result<(), Error> {
        Ok(())
    }
    /// Forward evidence that speech was observed so accidental-tap policy does
    /// not classify a real utterance as silent.
    fn speech_observed(&self) {}
}

use crate::error::Error;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex,
};

/// Maximum audio retained after hotkey release (SM-4).
pub const TAIL_MS: u32 = 300;
const PCM_SAMPLE_RATE: usize = 16_000;
const TAIL_SAMPLES: usize = PCM_SAMPLE_RATE * TAIL_MS as usize / 1_000;

/// The frontmost application snapshot captured at dictation start and injection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppContext {
    pub bundle_id: String,
    pub title: String,
    pub secure_input: bool,
}

/// OS boundary implemented by T2.3.
pub trait ContextDetector {
    fn snapshot(&mut self) -> Result<AppContext, Error>;
}

/// OS microphone boundary.  The capture implementation must keep its real-time
/// callback allocation- and lock-free (§5.4); these lifecycle calls occur on the
/// coordinator task, never in that callback.
pub trait Microphone {
    fn open(&mut self) -> Result<(), Error>;
    fn close(&mut self) -> Result<(), Error>;
}

/// Waits for a stop that [`DictationRuntime::stop_dictation_queued`] requested.
pub type PendingStop = Box<dyn FnOnce() -> Result<(), Error> + Send>;

/// Synchronous control boundary shared by hotkeys, tray actions, and §9.1 IPC.
/// Implementations serialize all calls onto the one session owner; they never
/// run inside CPAL's callback.
pub trait DictationRuntime: Send + Sync {
    fn start_dictation(&self) -> Result<(), Error>;
    fn stop_dictation(&self) -> Result<(), Error>;
    /// Requests a stop and returns before it has ended; the returned closure
    /// waits for its result. The stop takes its place behind every request
    /// made before this call and ahead of every request made after it, so a
    /// caller that must keep serving requests (a cancel for the session that
    /// is finishing) can do so without changing their order. A runtime that
    /// cannot split a stop runs it here.
    fn stop_dictation_queued(&self) -> PendingStop {
        let stopped = self.stop_dictation();
        Box::new(move || stopped)
    }
    fn cancel_dictation(&self) -> Result<(), Error>;
    /// Silently discard an accidental sub-200 ms tap. Idle runtimes treat this
    /// as a no-op; active runtimes close the session without publishing a user
    /// visible cancellation or history row.
    fn cancel_silent_dictation(&self) -> Result<(), Error> {
        self.cancel_dictation()
    }
    fn toggle_dictation(&self) -> Result<(), Error> {
        self.start_dictation()
    }
    fn set_event_sink(&self, _sink: std::sync::Arc<dyn SessionEventSink>) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectionMethod {
    Normal,
    ClipboardOnly,
}

/// Internal, ordered output for the eventual §9.2 Tauri event adapter and T2.2
/// injector. State always precedes a destination-state-specific event (SM-3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordinatorEvent {
    State(SessionState),
    TailAudioAccepted {
        samples: usize,
    },
    InjectionReady {
        target: AppContext,
        style: AppContext,
        method: InjectionMethod,
        /// False for secure-field outcomes (P-5: raw + processed text are
        /// discarded after the clipboard set) and for unknown targets where a
        /// secure field cannot be ruled out.
        persist_history: bool,
    },
}

/// Data owned for the lifetime of one dictation session. The start snapshot is
/// used for style while `injection_context` is the actual current target (SM-5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionContext {
    pub session_id: String,
    pub start_context: AppContext,
    pub injection_context: Option<AppContext>,
    pub tail_samples: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    Listening,
    Finalizing,
    PostProcessing,
    Injecting,
    Cancelled,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    HotkeyDown,
    Release,
    Finalized,
    Processed,
    InjectDone,
    Escape,
    Reset,
    Failed,
}

/// Explicit, side-effect-free state transition table (§5.2). It is separately
/// useful to hotkey code and pins that illegal moves never mutate the state.
pub struct SessionTransition {
    state: SessionState,
    events: Vec<SessionState>,
}

impl SessionTransition {
    pub fn new() -> Self {
        Self {
            state: SessionState::Idle,
            events: Vec::new(),
        }
    }

    pub fn state(&self) -> SessionState {
        self.state
    }

    pub fn take_events(&mut self) -> Vec<SessionState> {
        std::mem::take(&mut self.events)
    }

    pub fn apply(&mut self, event: SessionEvent) -> Result<SessionState, Error> {
        let next = match (self.state, event) {
            (SessionState::Idle, SessionEvent::HotkeyDown) => SessionState::Listening,
            // SM-1: a second press never creates a second session.
            (SessionState::Listening, SessionEvent::HotkeyDown) => SessionState::Listening,
            (SessionState::Listening, SessionEvent::Escape) => SessionState::Cancelled,
            (SessionState::Listening, SessionEvent::Release) => SessionState::Finalizing,
            (SessionState::Finalizing, SessionEvent::Finalized) => SessionState::PostProcessing,
            (SessionState::PostProcessing, SessionEvent::Processed) => SessionState::Injecting,
            (SessionState::Injecting, SessionEvent::InjectDone) => SessionState::Idle,
            (
                SessionState::Listening
                | SessionState::Finalizing
                | SessionState::PostProcessing
                | SessionState::Injecting
                | SessionState::Cancelled
                | SessionState::Error,
                SessionEvent::Reset,
            ) => SessionState::Idle,
            (
                SessionState::Listening
                | SessionState::Finalizing
                | SessionState::PostProcessing
                | SessionState::Injecting,
                SessionEvent::Failed,
            ) => SessionState::Error,
            _ => {
                let error = Error::IllegalTransition(format!("{event:?} from {:?}", self.state));
                tracing::warn!(code = %error.code(), state = ?self.state, event = ?event, "illegal session transition");
                return Err(error);
            }
        };
        if next != self.state {
            self.state = next;
            self.events.push(next);
        }
        Ok(next)
    }
}

impl Default for SessionTransition {
    fn default() -> Self {
        Self::new()
    }
}

/// Single-session owner. All methods are intended for the one coordinator task;
/// it owns the microphone lifetime, snapshots both contexts, and produces ordered
/// domain events without calling Tauri or an OS injector directly.
pub struct SessionCoordinator<M, C> {
    transition: SessionTransition,
    microphone: M,
    context_detector: C,
    microphone_open: bool,
    session: Option<SessionContext>,
    events: Vec<CoordinatorEvent>,
}

impl<M: Microphone, C: ContextDetector> SessionCoordinator<M, C> {
    pub fn new(microphone: M, context_detector: C) -> Self {
        Self {
            transition: SessionTransition::new(),
            microphone,
            context_detector,
            microphone_open: false,
            session: None,
            events: Vec::new(),
        }
    }

    pub fn state(&self) -> SessionState {
        self.transition.state()
    }
    pub fn microphone(&self) -> &M {
        &self.microphone
    }
    pub fn microphone_is_open(&self) -> bool {
        self.microphone_open
    }
    pub fn tail_samples(&self) -> usize {
        self.session
            .as_ref()
            .map_or(0, |session| session.tail_samples)
    }
    pub fn session_context(&self) -> Option<&SessionContext> {
        self.session.as_ref()
    }
    pub fn take_events(&mut self) -> Vec<CoordinatorEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn hotkey_down(&mut self, session_id: impl Into<String>) -> Result<SessionState, Error> {
        if self.state() != SessionState::Idle {
            return self.transition.apply(SessionEvent::HotkeyDown);
        }
        let context = match self.context_detector.snapshot() {
            Ok(context) => context,
            Err(error) => {
                // Accessibility/frontmost metadata is advisory for dictation;
                // preserve the utterance and let injection fall back to its
                // conservative clipboard-only path when the target is not
                // available.
                tracing::warn!(code = %error.code(), %error, "frontmost context unavailable; using unknown context");
                AppContext {
                    bundle_id: "unknown".into(),
                    title: String::new(),
                    secure_input: false,
                }
            }
        };
        self.microphone.open()?;
        self.microphone_open = true;
        self.session = Some(SessionContext {
            session_id: session_id.into(),
            start_context: context,
            injection_context: None,
            tail_samples: 0,
        });
        self.transition_and_emit(SessionEvent::HotkeyDown)
    }

    pub fn release(&mut self) -> Result<SessionState, Error> {
        self.transition_and_emit(SessionEvent::Release)
    }

    /// Stores only the first 300 ms of samples captured after release. The caller
    /// can forward the accepted prefix to its recognizer without reallocating on
    /// the real-time audio thread.
    pub fn feed_tail(&mut self, samples: &[f32]) -> Result<usize, Error> {
        if self.state() != SessionState::Finalizing {
            return Err(Error::DbIo("tail audio received outside finalizing".into()));
        }
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| Error::DbIo("missing session context".into()))?;
        let accepted = (TAIL_SAMPLES - session.tail_samples).min(samples.len());
        session.tail_samples += accepted;
        if accepted != 0 {
            self.events
                .push(CoordinatorEvent::TailAudioAccepted { samples: accepted });
        }
        Ok(accepted)
    }

    pub fn finalized(&mut self) -> Result<SessionState, Error> {
        if self.state() != SessionState::Finalizing {
            return Err(Error::DbIo("illegal session transition".into()));
        }
        self.close_microphone()?;
        self.transition_and_emit(SessionEvent::Finalized)
    }

    pub fn processed(&mut self) -> Result<SessionState, Error> {
        let (target, method, persist_history) = match self.context_detector.snapshot() {
            Ok(target) => {
                // P-5: a resolved secure field suppresses injection strategy
                // and the history row together.
                let method = if target.secure_input {
                    InjectionMethod::ClipboardOnly
                } else {
                    InjectionMethod::Normal
                };
                let persist_history = !target.secure_input;
                (target, method, persist_history)
            }
            Err(error) => {
                // The target may disappear while the utterance is being
                // post-processed. Injection must still complete safely: use
                // an unknown target and force the conservative clipboard-only
                // strategy instead of leaving the coordinator stuck in
                // PostProcessing.
                tracing::warn!(
                    code = %error.code(),
                    %error,
                    "frontmost context unavailable at injection; using clipboard-only fallback"
                );
                (
                    AppContext {
                        bundle_id: "unknown".into(),
                        title: String::new(),
                        secure_input: false,
                    },
                    InjectionMethod::ClipboardOnly,
                    // The destination could not be probed; a secure field
                    // cannot be ruled out, so the utterance is never written
                    // to history (P-5, conservative).
                    false,
                )
            }
        };
        let style = self
            .session
            .clone()
            .ok_or_else(|| Error::DbIo("missing session context".into()))?;
        let style = style.start_context;
        let state = self.transition_and_emit(SessionEvent::Processed)?;
        self.session
            .as_mut()
            .expect("active session required for processing")
            .injection_context = Some(target.clone());
        self.events.push(CoordinatorEvent::InjectionReady {
            method,
            target,
            style,
            persist_history,
        });
        Ok(state)
    }

    pub fn inject_done(&mut self) -> Result<SessionState, Error> {
        let state = self.transition_and_emit(SessionEvent::InjectDone)?;
        self.clear_completed_session();
        Ok(state)
    }

    pub fn escape(&mut self) -> Result<SessionState, Error> {
        if self.state() != SessionState::Listening {
            return Err(Error::DbIo("illegal session transition".into()));
        }
        let close_result = self.close_microphone();
        let state = self.transition_and_emit(SessionEvent::Escape)?;
        close_result.map(|_| state)
    }

    pub fn reset(&mut self) -> Result<SessionState, Error> {
        let close_result = self.close_microphone();
        let state = self.transition_and_emit(SessionEvent::Reset)?;
        self.session = None;
        close_result.map(|_| state)
    }

    pub fn failed(&mut self) -> Result<SessionState, Error> {
        let close_result = self.close_microphone();
        let state = self.transition_and_emit(SessionEvent::Failed)?;
        close_result.map(|_| state)
    }

    fn close_microphone(&mut self) -> Result<(), Error> {
        if self.microphone_open {
            self.microphone.close()?;
            self.microphone_open = false;
        }
        Ok(())
    }

    fn transition_and_emit(&mut self, event: SessionEvent) -> Result<SessionState, Error> {
        let state = self.transition.apply(event)?;
        if self.transition.take_events().last().copied() == Some(state) {
            self.events.push(CoordinatorEvent::State(state));
        }
        Ok(state)
    }

    fn clear_completed_session(&mut self) {
        self.session = None;
    }
}

/// Minimal production coordinator adapter. This gives every external control
/// surface one serialized owner for the T1.5 state machine. Audio polling,
/// VAD feeding, and recognizer finalization remain session-task work and are
/// deliberately not performed by IPC threads.
pub struct CoordinatorRuntime<M, C> {
    coordinator: Mutex<SessionCoordinator<M, C>>,
    next_session: AtomicU64,
}

impl<M: Microphone, C: ContextDetector> CoordinatorRuntime<M, C> {
    pub fn new(microphone: M, context_detector: C) -> Self {
        Self {
            coordinator: Mutex::new(SessionCoordinator::new(microphone, context_detector)),
            next_session: AtomicU64::new(1),
        }
    }

    pub fn take_events(&self) -> Result<Vec<CoordinatorEvent>, Error> {
        let mut coordinator = self
            .coordinator
            .lock()
            .map_err(|_| Error::DbIo("dictation runtime lock failed".into()))?;
        Ok(coordinator.take_events())
    }

    pub fn state(&self) -> Result<SessionState, Error> {
        let coordinator = self
            .coordinator
            .lock()
            .map_err(|_| Error::DbIo("dictation runtime lock failed".into()))?;
        Ok(coordinator.state())
    }

    pub fn start_control(&self) -> Result<(), Error> {
        self.start_control_with_id().map(|_| ())
    }

    /// Correlation id reserved for the next start attempt. This lets a
    /// platform owner publish a coded error even when context probing fails
    /// before `hotkey_down` can return its id.
    pub fn next_session_id(&self) -> String {
        format!("session-{}", self.next_session.load(Ordering::Relaxed))
    }

    /// Start a session and return the coordinator-authoritative identifier so
    /// runtime adapters can use the same correlation key for every IPC event.
    pub fn start_control_with_id(&self) -> Result<String, Error> {
        let mut coordinator = self
            .coordinator
            .lock()
            .map_err(|_| Error::DbIo("dictation runtime lock failed".into()))?;
        let session = self.next_session.fetch_add(1, Ordering::Relaxed);
        let session_id = format!("session-{session}");
        coordinator.hotkey_down(session_id.clone())?;
        Ok(session_id)
    }

    pub fn stop_control(&self) -> Result<(), Error> {
        let mut coordinator = self
            .coordinator
            .lock()
            .map_err(|_| Error::DbIo("dictation runtime lock failed".into()))?;
        coordinator.release()?;
        Ok(())
    }

    pub fn finalized_control(&self) -> Result<(), Error> {
        let mut coordinator = self
            .coordinator
            .lock()
            .map_err(|_| Error::DbIo("dictation runtime lock failed".into()))?;
        coordinator.finalized()?;
        Ok(())
    }

    /// PostProcessing → Injecting. Returns the ordered coordinator output so
    /// the caller observes the `InjectionReady` payload atomically.
    pub fn processed_control(&self) -> Result<Vec<CoordinatorEvent>, Error> {
        let mut coordinator = self
            .coordinator
            .lock()
            .map_err(|_| Error::DbIo("dictation runtime lock failed".into()))?;
        coordinator.processed()?;
        Ok(coordinator.take_events())
    }

    pub fn inject_done_control(&self) -> Result<(), Error> {
        let mut coordinator = self
            .coordinator
            .lock()
            .map_err(|_| Error::DbIo("dictation runtime lock failed".into()))?;
        coordinator.inject_done()?;
        Ok(())
    }

    pub fn cancel_control(&self) -> Result<(), Error> {
        let mut coordinator = self
            .coordinator
            .lock()
            .map_err(|_| Error::DbIo("dictation runtime lock failed".into()))?;
        coordinator.escape()?;
        Ok(())
    }

    /// Transition an active session to the terminal error state while closing
    /// the microphone. Runtime adapters use this when capture/VAD/ASR polling
    /// fails outside the explicit stop/cancel commands.
    pub fn failed_control(&self) -> Result<(), Error> {
        let mut coordinator = self
            .coordinator
            .lock()
            .map_err(|_| Error::DbIo("dictation runtime lock failed".into()))?;
        coordinator.failed()?;
        Ok(())
    }

    pub fn reset_control(&self) -> Result<(), Error> {
        let mut coordinator = self
            .coordinator
            .lock()
            .map_err(|_| Error::DbIo("dictation runtime lock failed".into()))?;
        coordinator.reset()?;
        Ok(())
    }
}

/// §9.2 wire spelling for the coordinator-level strategy hint.
pub fn injection_method_wire(method: InjectionMethod) -> &'static str {
    match method {
        InjectionMethod::Normal => "paste",
        InjectionMethod::ClipboardOnly => "clipboard_only",
    }
}

#[cfg(target_os = "macos")]
fn accessibility_trusted() -> bool {
    crate::context::macos::accessibility_trusted()
}

#[cfg(not(target_os = "macos"))]
fn accessibility_trusted() -> bool {
    false
}

/// Executes the SM-3/SM-5 injection phase for one finished utterance:
/// PostProcessing → Injecting → (policy inject) → `inject:done` → Idle.
///
/// Public for deterministic tests; the production caller passes the managed
/// injector from `IpcState`. An injection failure never wedges the machine:
/// it is published as Error plus the coded failure and returned, and the
/// coordinator still ends in Idle without an outcome event. The transcript
/// itself was already published with the final task event.
pub fn run_injection_phase<
    M: Microphone,
    C: ContextDetector,
    I: crate::inject::Injector + ?Sized,
>(
    runtime: &CoordinatorRuntime<M, C>,
    injector: &I,
    sink: Option<&Arc<dyn SessionEventSink>>,
    session_id: &str,
    final_text: Option<String>,
) -> Result<(), Error> {
    let events = runtime.processed_control()?;
    if let Some(sink) = sink {
        warn_emit(
            sink.emit_state(session_id, SessionState::Injecting, "unknown"),
            "injecting state emission failed",
        );
    }
    let ready = events.into_iter().find_map(|event| match event {
        CoordinatorEvent::InjectionReady {
            target,
            persist_history,
            ..
        } => Some((target, persist_history)),
        _ => None,
    });
    let Some((target, persist_history)) = ready else {
        // No ready payload means the coordinator already degraded; finish the
        // machine so a missing transcript can never strand the state graph.
        return runtime.inject_done_control();
    };
    let context = crate::context::inject_context(Some(&target), accessibility_trusted());
    let mut injected = Ok(());
    // An empty injection would still replace the user's clipboard.
    if let Some(text) = final_text.filter(|text| !text.trim().is_empty()) {
        match injector.inject(&text, &context) {
            Ok(method) => {
                if let Some(sink) = sink {
                    warn_emit(
                        sink.emit_injection_outcome(
                            session_id,
                            crate::inject::wire_method(method),
                            persist_history,
                        ),
                        "inject done emission failed",
                    );
                }
            }
            Err(error) => {
                tracing::warn!(code = %error.code(), %error, "injection failed; returning to idle");
                if let Some(sink) = sink {
                    warn_emit(
                        sink.emit_state(session_id, SessionState::Error, "unknown"),
                        "error state emission after injection failed",
                    );
                    warn_emit(
                        sink.emit_task(session_id, SessionTaskEvent::Failed(error.clone())),
                        "injection failure event emission failed",
                    );
                }
                injected = Err(error);
            }
        }
    } else {
        tracing::debug!("no final transcript; skipping injection");
    }
    if injected.is_ok() {
        runtime.inject_done_control()?;
    } else {
        runtime.failed_control()?;
        runtime.reset_control()?;
    }
    if let Some(sink) = sink {
        warn_emit(
            sink.emit_state(session_id, SessionState::Idle, "unknown"),
            "idle state emission after injection failed",
        );
    }
    injected
}

impl<M: Microphone + Send, C: ContextDetector + Send> DictationRuntime
    for CoordinatorRuntime<M, C>
{
    fn start_dictation(&self) -> Result<(), Error> {
        self.start_control()
    }

    fn stop_dictation(&self) -> Result<(), Error> {
        self.stop_control()
    }

    fn cancel_dictation(&self) -> Result<(), Error> {
        self.cancel_control()
    }

    fn cancel_silent_dictation(&self) -> Result<(), Error> {
        if self.state()? == SessionState::Idle {
            Ok(())
        } else {
            self.cancel_control().map(|_| ())
        }
    }

    fn toggle_dictation(&self) -> Result<(), Error> {
        match self.state()? {
            SessionState::Idle => self.start_control(),
            SessionState::Listening => self.stop_control(),
            _ => Err(Error::IllegalTransition(
                "toggle requested while session is finalizing".into(),
            )),
        }
    }
}
