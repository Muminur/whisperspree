//! FR-5.2 — Settings/History/Onboarding survive being closed.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tauri::{
    test::{mock_builder, mock_context, noop_assets},
    Manager,
};
use whisperspree_lib::ipc::windows;

#[test]
fn fr_5_2_closing_a_window_hides_it_instead_of_destroying_it() {
    let app = mock_builder()
        .build(mock_context(noop_assets()))
        .expect("mock app");
    tauri::WebviewWindowBuilder::new(&app, "settings", Default::default())
        .build()
        .expect("settings window");
    // The mock runtime drops an unprevented window and, it being the last
    // one, requests exit before the first idle tick.
    let survived_close = Arc::new(AtomicBool::new(false));
    let observed = Arc::clone(&survived_close);
    app.run(move |app, event| {
        windows::handle_run_event(app, &event);
        match event {
            tauri::RunEvent::Ready => app
                .get_webview_window("settings")
                .expect("settings window")
                .close()
                .expect("request close"),
            tauri::RunEvent::MainEventsCleared => {
                observed.store(true, Ordering::SeqCst);
                let _ = app
                    .get_webview_window("settings")
                    .map(|window| window.destroy());
            }
            _ => {}
        }
    });
    assert!(
        survived_close.load(Ordering::SeqCst),
        "a closed Settings window must stay alive so the tray can reopen it"
    );
}

#[test]
fn fr_5_2_opening_a_missing_window_reports_the_failure() {
    let app = mock_builder()
        .build(mock_context(noop_assets()))
        .expect("mock app");
    assert!(windows::open_window(app.handle(), "settings").is_err());
    tauri::WebviewWindowBuilder::new(&app, "settings", Default::default())
        .build()
        .expect("settings window");
    assert!(windows::open_window(app.handle(), "settings").is_ok());
}
