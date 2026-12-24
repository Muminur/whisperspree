//! Lifecycle of the long-lived windows declared in `tauri.conf.json` (FR-5.2).

use crate::error::Error;
use tauri::{AppHandle, Manager, RunEvent, Runtime, WindowEvent};

/// Hide a window the user closes instead of letting Tauri destroy it: the
/// windows are created once from `tauri.conf.json`, so a destroyed one could
/// not be reopened from the tray until the app restarts.
pub fn handle_run_event<R: Runtime>(app: &AppHandle<R>, event: &RunEvent) {
    let RunEvent::WindowEvent {
        label,
        event: WindowEvent::CloseRequested { api, .. },
        ..
    } = event
    else {
        return;
    };
    api.prevent_close();
    if let Some(window) = app.get_webview_window(label) {
        if let Err(error) = window.hide() {
            tracing::warn!(code = "DB-IO", %error, %label, "closed window could not be hidden");
        }
    }
}

/// Bring a tray-opened window to the front.
pub fn open_window<R: Runtime>(app: &AppHandle<R>, label: &str) -> Result<(), Error> {
    let window = app
        .get_webview_window(label)
        .ok_or_else(|| Error::DbIo(format!("window '{label}' is unavailable")))?;
    window
        .unminimize()
        .and_then(|()| window.show())
        .and_then(|()| window.set_focus())
        .map_err(|error| Error::DbIo(format!("could not open window '{label}': {error}")))
}
