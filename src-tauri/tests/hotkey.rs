use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use whisperspree_lib::hotkey::{
    HotkeyAction, HotkeyConfig, HotkeyControl, HotkeyManager, HotkeyMode, Key, KeyEvent,
    PermissionState, ACCIDENTAL_TAP, DEBOUNCE,
};
use whisperspree_lib::pipeline::DictationRuntime;

fn manager() -> (HotkeyManager, mpsc::Receiver<HotkeyAction>) {
    let (sender, receiver) = mpsc::channel();
    (
        HotkeyManager::new(HotkeyConfig::default(), PermissionState::Granted, sender),
        receiver,
    )
}

struct RecordingRuntime {
    actions: Mutex<Vec<&'static str>>,
}

impl DictationRuntime for RecordingRuntime {
    fn start_dictation(&self) -> Result<(), whisperspree_lib::error::Error> {
        self.actions.lock().unwrap().push("start");
        Ok(())
    }

    fn stop_dictation(&self) -> Result<(), whisperspree_lib::error::Error> {
        self.actions.lock().unwrap().push("stop");
        Ok(())
    }

    fn cancel_dictation(&self) -> Result<(), whisperspree_lib::error::Error> {
        self.actions.lock().unwrap().push("cancel");
        Ok(())
    }

    fn cancel_silent_dictation(&self) -> Result<(), whisperspree_lib::error::Error> {
        Ok(())
    }
}

#[test]
fn fr_1_3_action_bridge_routes_hotkey_actions_to_shared_runtime() {
    let (actions, receiver) = mpsc::channel();
    let runtime = Arc::new(RecordingRuntime {
        actions: Mutex::new(Vec::new()),
    });
    let worker = whisperspree_lib::hotkey::spawn_action_bridge(runtime.clone(), receiver);
    actions.send(HotkeyAction::Start).unwrap();
    actions.send(HotkeyAction::Stop).unwrap();
    actions.send(HotkeyAction::Cancel).unwrap();
    drop(actions);
    worker.join().unwrap();
    assert_eq!(
        *runtime.actions.lock().unwrap(),
        vec!["start", "stop", "cancel"]
    );
}

#[test]
fn fr_1_3_accidental_tap_cancel_is_silent_through_action_bridge() {
    let (actions, receiver) = mpsc::channel();
    let runtime = Arc::new(RecordingRuntime {
        actions: Mutex::new(Vec::new()),
    });
    let worker = whisperspree_lib::hotkey::spawn_action_bridge(runtime.clone(), receiver);
    actions.send(HotkeyAction::CancelSilent).unwrap();
    drop(actions);
    worker.join().unwrap();
    assert!(runtime.actions.lock().unwrap().is_empty());
}

#[test]
fn fr_1_3_persisted_hotkey_settings_convert_to_validated_live_config() {
    let config = HotkeyConfig::from_wire("toggle", "F8", "Ctrl+F8", false).unwrap();
    assert_eq!(config.mode, HotkeyMode::Toggle);
    assert_eq!(config.push_to_talk_key, Key::F8);
    assert!(HotkeyConfig::from_wire("push_to_talk", "Fn", "Ctrl+Space", true).is_err());
}

#[test]
fn fr_1_3_short_release_after_speech_is_stop_not_silent_cancel() {
    let (mut manager, receiver) = manager();
    let start = Instant::now();
    manager.handle(KeyEvent::down(Key::AltRight), start);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
    manager
        .apply_control(HotkeyControl::SpeechObserved)
        .unwrap();
    manager.handle(
        KeyEvent::up(Key::AltRight),
        start + Duration::from_millis(100),
    );
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Stop);
}

#[test]
fn fr_1_3_permission_revocation_cancels_active_session_and_releases_phase() {
    let (mut manager, receiver) = manager();
    let start = Instant::now();
    manager.handle(KeyEvent::down(Key::AltRight), start);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
    manager.set_permission(PermissionState::Denied);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Cancel);
    manager.set_permission(PermissionState::Granted);
    manager.session_became_idle(start + Duration::from_millis(500));
    manager.handle(
        KeyEvent::down(Key::AltRight),
        start + Duration::from_millis(800),
    );
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
}

#[test]
fn debounce_ignores_ptt_down_for_250ms_after_session_end() {
    let (mut manager, receiver) = manager();
    let began = Instant::now();

    manager.handle(KeyEvent::down(Key::AltRight), began);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
    manager.handle(KeyEvent::up(Key::AltRight), began + ACCIDENTAL_TAP);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Stop);
    manager.session_became_idle(began + ACCIDENTAL_TAP);

    manager.handle(
        KeyEvent::down(Key::AltRight),
        began + ACCIDENTAL_TAP + DEBOUNCE - Duration::from_millis(1),
    );
    assert!(receiver.try_recv().is_err());

    manager.handle(
        KeyEvent::down(Key::AltRight),
        began + ACCIDENTAL_TAP + DEBOUNCE,
    );
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
}

#[test]
fn debounce_begins_when_the_session_reports_idle_not_at_raw_key_release() {
    let (mut manager, receiver) = manager();
    let began = Instant::now();

    manager.handle(KeyEvent::down(Key::AltRight), began);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
    manager.handle(KeyEvent::up(Key::AltRight), began + ACCIDENTAL_TAP);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Stop);

    // The key has been up for much longer than the debounce period, but the
    // session is still Finalizing. It must not be possible to start a second
    // session before the coordinator has actually reached Idle.
    manager.handle(
        KeyEvent::down(Key::AltRight),
        began + Duration::from_secs(1),
    );
    assert!(receiver.try_recv().is_err());

    manager.session_became_idle(began + Duration::from_secs(1));
    manager.handle(
        KeyEvent::down(Key::AltRight),
        began + Duration::from_secs(1) + DEBOUNCE - Duration::from_millis(1),
    );
    assert!(receiver.try_recv().is_err());
    manager.handle(
        KeyEvent::down(Key::AltRight),
        began + Duration::from_secs(1) + DEBOUNCE,
    );
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
}

#[test]
fn ignored_press_while_finalizing_does_not_later_emit_a_spurious_stop() {
    let (mut manager, receiver) = manager();
    let began = Instant::now();

    manager.handle(KeyEvent::down(Key::AltRight), began);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
    manager.handle(KeyEvent::up(Key::AltRight), began + ACCIDENTAL_TAP);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Stop);

    manager.handle(
        KeyEvent::down(Key::AltRight),
        began + Duration::from_secs(1),
    );
    manager.session_became_idle(began + Duration::from_secs(1));
    manager.handle(
        KeyEvent::up(Key::AltRight),
        began + Duration::from_secs(1) + DEBOUNCE,
    );
    assert!(receiver.try_recv().is_err());

    manager.handle(
        KeyEvent::down(Key::AltRight),
        began + Duration::from_secs(1) + DEBOUNCE,
    );
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
}

#[test]
fn accidental_ptt_tap_cancels_silently_before_200ms() {
    let (mut manager, receiver) = manager();
    let began = Instant::now();

    manager.handle(KeyEvent::down(Key::AltRight), began);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
    manager.handle(
        KeyEvent::up(Key::AltRight),
        began + ACCIDENTAL_TAP - Duration::from_millis(1),
    );

    assert_eq!(receiver.recv().unwrap(), HotkeyAction::CancelSilent);
}

#[test]
fn ptt_release_after_200ms_stops_the_session() {
    let (mut manager, receiver) = manager();
    let began = Instant::now();

    manager.handle(KeyEvent::down(Key::AltRight), began);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
    manager.handle(KeyEvent::up(Key::AltRight), began + ACCIDENTAL_TAP);

    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Stop);
}

#[test]
fn escape_cancels_only_an_active_ptt_session_when_enabled() {
    let (mut manager, receiver) = manager();
    let now = Instant::now();

    manager.handle(KeyEvent::down(Key::Escape), now);
    assert!(receiver.try_recv().is_err());

    manager.handle(KeyEvent::down(Key::AltRight), now);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
    manager.handle(KeyEvent::down(Key::Escape), now + Duration::from_millis(1));
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Cancel);
}

#[test]
fn toggle_binding_starts_and_stops_without_ptt_events() {
    let (sender, receiver) = mpsc::channel();
    let config = HotkeyConfig {
        mode: HotkeyMode::Toggle,
        ..HotkeyConfig::default()
    };
    let mut manager = HotkeyManager::new(config, PermissionState::Granted, sender);
    let now = Instant::now();

    manager.handle_toggle(now);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
    manager.handle_toggle(now + Duration::from_secs(1));
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Stop);
}

#[test]
fn rebinding_ptt_applies_live_and_releases_the_old_binding() {
    let (mut manager, receiver) = manager();
    let now = Instant::now();

    manager
        .rebind(HotkeyConfig {
            push_to_talk_key: Key::F9,
            ..HotkeyConfig::default()
        })
        .unwrap();
    manager.handle(KeyEvent::down(Key::AltRight), now);
    assert!(receiver.try_recv().is_err());
    manager.handle(KeyEvent::down(Key::F9), now);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
    manager.handle(KeyEvent::up(Key::F9), now + ACCIDENTAL_TAP);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Stop);
}

#[test]
fn input_monitoring_denied_degrades_without_emitting_actions() {
    let (sender, receiver) = mpsc::channel();
    let mut manager = HotkeyManager::new(HotkeyConfig::default(), PermissionState::Denied, sender);

    manager.handle(KeyEvent::down(Key::AltRight), Instant::now());
    assert!(receiver.try_recv().is_err());
    assert!(manager.is_degraded());
}

#[test]
fn fn_cannot_be_bound_as_ptt() {
    let (mut manager, _) = manager();
    let result = manager.rebind(HotkeyConfig {
        push_to_talk_key: Key::Fn,
        ..HotkeyConfig::default()
    });

    assert!(result.is_err());
}

#[test]
fn runtime_control_commands_rebind_permission_and_idle_boundary() {
    let (sender, receiver) = mpsc::channel();
    let mut manager = HotkeyManager::new(HotkeyConfig::default(), PermissionState::Granted, sender);
    let now = Instant::now();

    manager
        .apply_control(whisperspree_lib::hotkey::HotkeyControl::Rebind(
            HotkeyConfig {
                push_to_talk_key: Key::F8,
                ..HotkeyConfig::default()
            },
        ))
        .unwrap();
    manager.handle(KeyEvent::down(Key::AltRight), now);
    assert!(receiver.try_recv().is_err());
    manager.handle(KeyEvent::down(Key::F8), now);
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);

    manager
        .apply_control(whisperspree_lib::hotkey::HotkeyControl::SetPermission(
            PermissionState::Denied,
        ))
        .unwrap();
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Cancel);
    manager.handle(KeyEvent::up(Key::F8), now + ACCIDENTAL_TAP);
    assert!(receiver.try_recv().is_err());

    manager
        .apply_control(whisperspree_lib::hotkey::HotkeyControl::SetPermission(
            PermissionState::Granted,
        ))
        .unwrap();
    manager
        .apply_control(whisperspree_lib::hotkey::HotkeyControl::SessionBecameIdle(
            now + Duration::from_secs(1),
        ))
        .unwrap();
    manager.handle(
        KeyEvent::down(Key::F8),
        now + Duration::from_secs(1) + DEBOUNCE,
    );
    assert_eq!(receiver.recv().unwrap(), HotkeyAction::Start);
}

fn collected(receiver: &mpsc::Receiver<HotkeyAction>) -> Vec<HotkeyAction> {
    receiver.try_iter().collect()
}

#[test]
fn escape_still_cancels_while_the_session_has_not_confirmed_idle() {
    let (mut manager, receiver) = manager();
    let start = Instant::now();
    manager.handle(KeyEvent::down(Key::AltRight), start);
    let released = start + Duration::from_millis(300);
    manager.handle(KeyEvent::up(Key::AltRight), released);
    assert_eq!(
        collected(&receiver),
        vec![HotkeyAction::Start, HotkeyAction::Stop]
    );

    // The runtime never reports Idle (e.g. the cloud fallback kept recording).
    manager.handle(
        KeyEvent::down(Key::Escape),
        released + Duration::from_secs(1),
    );
    assert_eq!(collected(&receiver), vec![HotkeyAction::Cancel]);
}

#[test]
fn a_session_that_never_reports_idle_cannot_disable_the_hotkey_forever() {
    let (mut manager, receiver) = manager();
    let start = Instant::now();
    manager.handle(KeyEvent::down(Key::AltRight), start);
    let released = start + Duration::from_millis(300);
    manager.handle(KeyEvent::up(Key::AltRight), released);
    assert_eq!(
        collected(&receiver),
        vec![HotkeyAction::Start, HotkeyAction::Stop]
    );

    let recovery = released + Duration::from_secs(30);
    manager.handle(
        KeyEvent::down(Key::AltRight),
        recovery - Duration::from_millis(1),
    );
    manager.handle(
        KeyEvent::up(Key::AltRight),
        recovery - Duration::from_millis(1),
    );
    assert!(collected(&receiver).is_empty());
    manager.handle(KeyEvent::down(Key::AltRight), recovery);
    assert_eq!(collected(&receiver), vec![HotkeyAction::Start]);
}

#[test]
fn held_ptt_key_auto_repeat_does_not_restart_a_cancelled_session() {
    let (mut manager, receiver) = manager();
    manager
        .rebind(HotkeyConfig {
            push_to_talk_key: Key::F5,
            ..HotkeyConfig::default()
        })
        .unwrap();
    let start = Instant::now();
    manager.handle(KeyEvent::down(Key::F5), start);
    let cancelled = start + Duration::from_secs(1);
    manager.handle(KeyEvent::down(Key::Escape), cancelled);
    manager.session_became_idle(cancelled);
    manager.handle(
        KeyEvent::down(Key::F5),
        cancelled + Duration::from_millis(300),
    );
    assert_eq!(
        collected(&receiver),
        vec![HotkeyAction::Start, HotkeyAction::Cancel]
    );

    manager.handle(
        KeyEvent::up(Key::F5),
        cancelled + Duration::from_millis(400),
    );
    manager.handle(
        KeyEvent::down(Key::F5),
        cancelled + Duration::from_millis(500),
    );
    assert_eq!(collected(&receiver), vec![HotkeyAction::Start]);
}

#[test]
fn rebinding_toggle_to_ptt_mid_session_leaves_a_working_stop() {
    let (sender, receiver) = mpsc::channel();
    let toggle = HotkeyConfig {
        mode: HotkeyMode::Toggle,
        ..HotkeyConfig::default()
    };
    let mut manager = HotkeyManager::new(toggle, PermissionState::Granted, sender);
    let start = Instant::now();
    manager.handle_toggle(start);
    manager.rebind(HotkeyConfig::default()).unwrap();
    manager.handle_toggle(start + Duration::from_secs(1));
    manager.handle(
        KeyEvent::down(Key::AltRight),
        start + Duration::from_secs(2),
    );
    manager.handle(KeyEvent::up(Key::AltRight), start + Duration::from_secs(3));
    assert_eq!(
        collected(&receiver),
        vec![HotkeyAction::Start, HotkeyAction::Stop]
    );
}

#[test]
fn rebinding_ptt_to_toggle_while_held_still_stops_on_release() {
    let (mut manager, receiver) = manager();
    let start = Instant::now();
    manager.handle(KeyEvent::down(Key::AltRight), start);
    manager
        .rebind(HotkeyConfig {
            mode: HotkeyMode::Toggle,
            ..HotkeyConfig::default()
        })
        .unwrap();
    manager.handle(KeyEvent::up(Key::AltRight), start + Duration::from_secs(1));
    assert_eq!(
        collected(&receiver),
        vec![HotkeyAction::Start, HotkeyAction::Stop]
    );
}

#[test]
fn a_session_resumed_after_stop_can_be_stopped_by_the_next_ptt_press() {
    let (mut manager, receiver) = manager();
    let start = Instant::now();
    manager.handle(KeyEvent::down(Key::AltRight), start);
    manager.handle(KeyEvent::up(Key::AltRight), start + Duration::from_secs(1));
    // Cloud fallback: the runtime answers Stop by listening again.
    manager
        .apply_control(HotkeyControl::SessionBecameActive)
        .unwrap();
    manager.handle(
        KeyEvent::down(Key::AltRight),
        start + Duration::from_secs(2),
    );
    manager.handle(KeyEvent::up(Key::AltRight), start + Duration::from_secs(3));
    assert_eq!(
        collected(&receiver),
        vec![HotkeyAction::Start, HotkeyAction::Stop, HotkeyAction::Stop]
    );
}

#[test]
fn listening_confirmation_of_a_ptt_start_keeps_release_semantics() {
    let (mut manager, receiver) = manager();
    let start = Instant::now();
    manager.handle(KeyEvent::down(Key::AltRight), start);
    manager
        .apply_control(HotkeyControl::SessionBecameActive)
        .unwrap();
    manager.handle(
        KeyEvent::up(Key::AltRight),
        start + Duration::from_millis(100),
    );
    assert_eq!(
        collected(&receiver),
        vec![HotkeyAction::Start, HotkeyAction::CancelSilent]
    );
}

#[test]
fn pausing_hotkeys_is_reversible_and_does_not_discard_the_dictation() {
    let (mut manager, receiver) = manager();
    let start = Instant::now();
    manager.handle(KeyEvent::down(Key::AltRight), start);
    manager
        .apply_control(HotkeyControl::SetPaused(true))
        .unwrap();
    assert_eq!(
        collected(&receiver),
        vec![HotkeyAction::Start, HotkeyAction::Stop]
    );
    manager.handle(KeyEvent::up(Key::AltRight), start + Duration::from_secs(1));
    manager.session_became_idle(start + Duration::from_secs(1));
    manager.handle(
        KeyEvent::down(Key::AltRight),
        start + Duration::from_secs(2),
    );
    manager.handle(KeyEvent::up(Key::AltRight), start + Duration::from_secs(3));
    assert!(collected(&receiver).is_empty());
    // A user pause is not a missing permission.
    assert!(!manager.is_degraded());

    manager
        .apply_control(HotkeyControl::SetPaused(false))
        .unwrap();
    manager.handle(
        KeyEvent::down(Key::AltRight),
        start + Duration::from_secs(4),
    );
    assert_eq!(collected(&receiver), vec![HotkeyAction::Start]);
}

#[test]
fn permission_recovery_does_not_undo_a_user_pause() {
    let (mut manager, receiver) = manager();
    for control in [
        HotkeyControl::SetPaused(true),
        HotkeyControl::SetPermission(PermissionState::Denied),
        HotkeyControl::SetPermission(PermissionState::Granted),
    ] {
        manager.apply_control(control).unwrap();
    }
    manager.handle(KeyEvent::down(Key::AltRight), Instant::now());
    assert!(collected(&receiver).is_empty());
}

#[test]
fn escape_is_rejected_as_a_ptt_key() {
    assert!(HotkeyConfig::from_wire("push_to_talk", "Escape", "Ctrl+Alt+Space", true).is_err());
}

#[test]
fn invalid_wire_values_name_the_actual_problem() {
    let mode = HotkeyConfig::from_wire("hold", "AltRight", "Ctrl+Alt+Space", true).unwrap_err();
    assert_eq!(
        mode,
        whisperspree_lib::hotkey::HotkeyError::InvalidMode("hold".into())
    );
    assert_eq!(mode.to_string(), "unknown hotkey mode \"hold\"");
    let key = HotkeyConfig::from_wire("push_to_talk", "F13", "Ctrl+Alt+Space", true).unwrap_err();
    assert_eq!(
        key,
        whisperspree_lib::hotkey::HotkeyError::UnsupportedKey("F13".into())
    );
    assert_eq!(
        key.to_string(),
        "\"F13\" is not a supported push-to-talk key"
    );
}

// ---------------------------------------------------------------------------
// FR-1.3: Esc while the session is still finalizing. The bridge serves the
// hotkey actions one at a time; a stop does not end before the recognizer
// has, so the bridge must not wait for it before it reads the next action.
//
// Timing: the runtime double holds every stop until the test lets it go, so
// "the stop has not ended" is a fact, not a race. Positive waits have a 10 s
// deadline.
// ---------------------------------------------------------------------------

type Outcome = Result<(), whisperspree_lib::error::Error>;
type Request = (&'static str, mpsc::Sender<Outcome>);

#[derive(Default)]
struct Serial {
    /// Requests in the order they reached the runtime.
    requested: Vec<&'static str>,
    /// Requests in the order the session thread finished them.
    served: Vec<&'static str>,
    stops_held: bool,
    stops_fail: bool,
}

/// A runtime with one session thread, like the real one: requests are served
/// in the order they were made, each caller waits for its own result, and a
/// stop can be queued without waiting for it.
struct SerialRuntime {
    state: Arc<(Mutex<Serial>, std::sync::Condvar)>,
    queue: Mutex<mpsc::Sender<Request>>,
}

impl SerialRuntime {
    fn new(stops_held: bool, stops_fail: bool) -> Arc<Self> {
        let state = Arc::new((
            Mutex::new(Serial {
                stops_held,
                stops_fail,
                ..Serial::default()
            }),
            std::sync::Condvar::new(),
        ));
        let (queue, requests) = mpsc::channel::<Request>();
        let session = Arc::clone(&state);
        std::thread::spawn(move || {
            while let Ok((name, reply)) = requests.recv() {
                let (serial, changed) = &*session;
                let mut serial = serial.lock().unwrap();
                while name == "stop" && serial.stops_held {
                    serial = changed.wait(serial).unwrap();
                }
                serial.served.push(name);
                let outcome = if name == "stop" && serial.stops_fail {
                    Err(whisperspree_lib::error::Error::AsrSlow("double".into()))
                } else {
                    Ok(())
                };
                changed.notify_all();
                drop(serial);
                let _ = reply.send(outcome);
            }
        });
        Arc::new(Self {
            state,
            queue: Mutex::new(queue),
        })
    }

    /// Queues the request now; the returned closure waits for its result.
    fn request(&self, name: &'static str) -> whisperspree_lib::pipeline::PendingStop {
        let (reply, outcome) = mpsc::channel();
        {
            // One lock for both, so `requested` is the order of the queue.
            let mut serial = self.state.0.lock().unwrap();
            serial.requested.push(name);
            self.queue.lock().unwrap().send((name, reply)).unwrap();
            self.state.1.notify_all();
        }
        Box::new(move || outcome.recv().unwrap())
    }

    fn release_stops(&self) {
        self.state.0.lock().unwrap().stops_held = false;
        self.state.1.notify_all();
    }

    fn requested(&self) -> Vec<&'static str> {
        self.state.0.lock().unwrap().requested.clone()
    }

    fn served(&self) -> Vec<&'static str> {
        self.state.0.lock().unwrap().served.clone()
    }

    /// Waits until the runtime has received `count` requests.
    fn wait_for_requests(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let (serial, changed) = &*self.state;
        let mut serial = serial.lock().unwrap();
        while serial.requested.len() < count {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // Not while the state is locked: the stops are released on
                // the way out and need it.
                let requested = serial.requested.clone();
                drop(serial);
                panic!("the runtime received only {requested:?} within 10 s");
            }
            serial = changed.wait_timeout(serial, left).unwrap().0;
        }
    }
}

impl DictationRuntime for SerialRuntime {
    fn start_dictation(&self) -> Outcome {
        self.request("start")()
    }
    fn stop_dictation(&self) -> Outcome {
        self.request("stop")()
    }
    fn stop_dictation_queued(&self) -> whisperspree_lib::pipeline::PendingStop {
        self.request("stop")
    }
    fn cancel_dictation(&self) -> Outcome {
        self.request("cancel")()
    }
    fn cancel_silent_dictation(&self) -> Outcome {
        self.request("cancel_silent")()
    }
}

/// Releases the held stops when the test ends, also when it fails.
struct ReleaseStops(Arc<SerialRuntime>);

impl Drop for ReleaseStops {
    fn drop(&mut self) {
        self.0.release_stops();
    }
}

#[test]
fn fr_1_3_escape_reaches_the_runtime_while_the_stop_of_the_key_release_has_not_ended() {
    let runtime = SerialRuntime::new(true, false);
    let release = ReleaseStops(Arc::clone(&runtime));
    let (actions, receiver) = mpsc::channel();
    let worker = whisperspree_lib::hotkey::spawn_action_bridge(runtime.clone(), receiver);

    // Press, release (the recognizer does not finish), then Esc.
    actions.send(HotkeyAction::Start).unwrap();
    actions.send(HotkeyAction::Stop).unwrap();
    actions.send(HotkeyAction::Cancel).unwrap();
    runtime.wait_for_requests(3);
    assert_eq!(runtime.requested(), ["start", "stop", "cancel"]);
    assert_eq!(runtime.served(), ["start"], "the stop is still running");

    drop(release);
    drop(actions);
    worker.join().unwrap();
    assert_eq!(runtime.served(), ["start", "stop", "cancel"]);
}

#[test]
fn fr_1_3_actions_reach_the_runtime_in_the_order_they_were_pressed() {
    let runtime = SerialRuntime::new(true, false);
    let release = ReleaseStops(Arc::clone(&runtime));
    let (actions, receiver) = mpsc::channel();
    let worker = whisperspree_lib::hotkey::spawn_action_bridge(runtime.clone(), receiver);

    // A start that follows a stop waits for it; it never overtakes it.
    for action in [
        HotkeyAction::Stop,
        HotkeyAction::Start,
        HotkeyAction::Stop,
        HotkeyAction::CancelSilent,
        HotkeyAction::Start,
    ] {
        actions.send(action).unwrap();
    }
    runtime.wait_for_requests(2);
    assert_eq!(runtime.requested(), ["stop", "start"]);
    assert_eq!(runtime.served(), [""; 0], "nothing ends before the stop");

    drop(release);
    drop(actions);
    worker.join().unwrap();
    let pressed = ["stop", "start", "stop", "cancel_silent", "start"];
    assert_eq!(runtime.requested(), pressed);
    assert_eq!(runtime.served(), pressed);
}

#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogCapture {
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

/// The result of a stop is read off the bridge thread now; a failure is
/// still logged with its code and the action, as for every other action.
#[test]
fn fr_1_3_a_stop_that_fails_is_still_logged_with_its_code() {
    // The line is written on another thread, so the capture is the process
    // default. No other test of this file reads the log.
    let capture = LogCapture::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(capture.clone())
        .with_ansi(false)
        .finish();
    tracing::subscriber::set_global_default(subscriber).expect("the only global subscriber");

    let runtime = SerialRuntime::new(false, true);
    let (actions, receiver) = mpsc::channel();
    let worker = whisperspree_lib::hotkey::spawn_action_bridge(runtime.clone(), receiver);
    actions.send(HotkeyAction::Stop).unwrap();
    drop(actions);
    // Joining the bridge also waits for the result of the stop.
    worker.join().unwrap();

    let logged = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    let line = logged
        .lines()
        .find(|line| line.contains("hotkey action dispatch failed"))
        .unwrap_or_else(|| panic!("the failed stop was not logged: {logged}"));
    assert!(line.contains("ASR-SLOW") && line.contains("Stop"), "{line}");
}
