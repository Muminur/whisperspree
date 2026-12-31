//! FR-5.2 — the shipped capability files must authorize every window API the
//! HUD webview calls. Uses the real `tauri.conf.json` + `capabilities/` ACL.

use serde_json::{json, Value};
use tauri::{
    ipc::{CallbackFn, InvokeBody},
    test::{get_ipc_response, mock_builder, MockRuntime, INVOKE_KEY},
    webview::InvokeRequest,
    App, WebviewWindowBuilder,
};

fn app() -> App<MockRuntime> {
    mock_builder()
        .build(tauri::generate_context!(test = true))
        .expect("the shipped configuration must build")
}

fn invoke_window_api(
    app: &App<MockRuntime>,
    label: &str,
    api: &str,
    body: Value,
) -> Result<(), Value> {
    let webview = WebviewWindowBuilder::new(app, label, Default::default())
        .build()
        .expect("MockRuntime webview must build");
    let result = get_ipc_response(
        &webview,
        InvokeRequest {
            cmd: format!("plugin:window|{api}"),
            callback: CallbackFn(0),
            error: CallbackFn(1),
            url: if cfg!(any(windows, target_os = "android")) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .expect("static URL"),
            body: InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: INVOKE_KEY.into(),
        },
    );
    result.map(|_| ())
}

#[test]
fn fr_5_2_hud_webview_may_show_hide_and_toggle_click_through() {
    for (api, body) in [
        ("show", json!({ "label": "hud" })),
        ("hide", json!({ "label": "hud" })),
        (
            "set_ignore_cursor_events",
            json!({ "label": "hud", "value": true }),
        ),
    ] {
        invoke_window_api(&app(), "hud", api, body)
            .unwrap_or_else(|error| panic!("the ACL must allow HUD window API {api}: {error}"));
    }
}

#[test]
fn fr_5_2_window_control_grants_are_scoped_to_the_hud() {
    let error = invoke_window_api(&app(), "settings", "show", json!({ "label": "hud" }))
        .expect_err("only the HUD drives native visibility from its webview");
    assert!(
        error.to_string().contains("not allowed"),
        "the rejection must come from the ACL: {error}"
    );
}
