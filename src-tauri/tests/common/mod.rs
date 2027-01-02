//! Shared real `MockRuntime` IPC harness for T0.5 integration tests.
//!
//! It always configures the entire production command registry through the
//! future `ipc::configure_ipc` helper; individual tests never install a subset
//! of handlers that could drift from production.

use std::sync::Arc;

use serde_json::Value;
use tauri::{
    ipc::{CallbackFn, InvokeBody},
    test::{get_ipc_response, mock_builder, mock_context, noop_assets, INVOKE_KEY},
    webview::InvokeRequest,
    WebviewWindowBuilder,
};
use whisperspree_lib::{
    error::Error,
    ipc::commands,
    pipeline::DictationRuntime,
    store::{keychain::KeyStore, settings::SettingsStore},
};

/// Runtime double for tests that never dictate. The production constructor
/// builds the platform runtime and, on macOS, starts the process-global key
/// listener, which must not run (let alone run concurrently) inside a test
/// binary.
#[allow(dead_code)]
pub struct NoopRuntime;

impl DictationRuntime for NoopRuntime {
    fn start_dictation(&self) -> Result<(), Error> {
        Ok(())
    }
    fn stop_dictation(&self) -> Result<(), Error> {
        Ok(())
    }
    fn cancel_dictation(&self) -> Result<(), Error> {
        Ok(())
    }
}

/// Managed IPC state over a real settings store with [`NoopRuntime`]: no
/// hotkey listener, microphone, or session thread is started.
#[allow(dead_code)]
pub fn listener_free_state(
    settings_dir: std::path::PathBuf,
    key_store: Arc<dyn KeyStore>,
) -> commands::IpcState {
    commands::IpcState::with_runtime(
        SettingsStore::new(settings_dir),
        key_store,
        Arc::new(NoopRuntime),
    )
}

pub struct IpcHarness {
    _app: tauri::App<tauri::test::MockRuntime>,
    webview: tauri::WebviewWindow<tauri::test::MockRuntime>,
}

impl IpcHarness {
    /// Full registry over real settings in `settings_dir` and a no-op runtime.
    #[allow(dead_code)]
    pub fn new_at(settings_dir: std::path::PathBuf, key_store: Arc<dyn KeyStore>) -> Self {
        Self::with_state(listener_free_state(settings_dir, key_store))
    }

    /// Full registry over a caller-built state so feature tasks can install
    /// deterministic seams before dispatching through real Tauri macros.
    pub fn with_state(state: commands::IpcState) -> Self {
        let app = whisperspree_lib::ipc::configure_ipc(mock_builder(), state)
            .build(mock_context(noop_assets()))
            .expect("MockRuntime app must use the canonical full IPC configuration");
        let webview = WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .expect("MockRuntime webview must build for IPC dispatch");
        Self { _app: app, webview }
    }

    pub fn invoke(&self, command: &str, body: Value) -> Result<Value, Value> {
        get_ipc_response(
            &self.webview,
            InvokeRequest {
                cmd: command.into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                // The ACL only treats the platform's own origin as local.
                url: if cfg!(any(windows, target_os = "android")) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .unwrap(),
                body: InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.into(),
            },
        )
        .map(|response| {
            response
                .deserialize::<Value>()
                .expect("IPC command result must be valid JSON")
        })
    }
}
