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

// ---------------------------------------------------------------------------
// The onboarding window closes itself ("Finish setup"). That is the only
// window-control grant outside the HUD; the tests below pin the whole set.
// ---------------------------------------------------------------------------

const WINDOWS: [&str; 4] = ["hud", "settings", "history", "onboarding"];

/// Every window-control call a webview could use to remove or take over a
/// window, with a body the command accepts.
fn window_control_calls(label: &str) -> Vec<(&'static str, Value)> {
    vec![
        ("close", json!({ "label": label })),
        ("destroy", json!({ "label": label })),
        ("show", json!({ "label": label })),
        ("hide", json!({ "label": label })),
        ("set_focus", json!({ "label": label })),
        ("minimize", json!({ "label": label })),
        ("maximize", json!({ "label": label })),
        (
            "set_always_on_top",
            json!({ "label": label, "value": true }),
        ),
        ("set_fullscreen", json!({ "label": label, "value": true })),
        ("set_closable", json!({ "label": label, "value": false })),
        (
            "set_ignore_cursor_events",
            json!({ "label": label, "value": true }),
        ),
    ]
}

/// What the HUD and the onboarding window are granted on top of `core:default`.
fn granted(window: &str) -> &'static [&'static str] {
    match window {
        "hud" => &["show", "hide", "set_ignore_cursor_events"],
        "onboarding" => &["close"],
        _ => &[],
    }
}

/// The shipped capability files as (file name, parsed JSON), sorted by name.
fn capability_files() -> Vec<(String, Value)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("capabilities");
    let mut files: Vec<(String, Value)> = std::fs::read_dir(&dir)
        .expect("the capabilities directory is shipped")
        .map(|entry| {
            let path = entry.expect("readable directory entry").path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let text = std::fs::read_to_string(&path).expect("readable capability file");
            let parsed = serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("{name} must be JSON: {error}"));
            (name, parsed)
        })
        .collect();
    files.sort_by(|left, right| left.0.cmp(&right.0));
    files
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("expected a list, got {value}"))
        .iter()
        .map(|item| {
            item.as_str()
                .unwrap_or_else(|| panic!("expected a plain string entry, got {item}"))
                .to_owned()
        })
        .collect()
}

#[test]
fn fr_5_4_the_onboarding_capability_grants_exactly_close_to_exactly_the_onboarding_window() {
    let files = capability_files();
    let (_, onboarding) = files
        .iter()
        .find(|(name, _)| name == "onboarding.json")
        .expect("capabilities/onboarding.json is shipped");
    assert_eq!(onboarding["identifier"], "onboarding");
    assert_eq!(
        strings(&onboarding["permissions"]),
        ["core:window:allow-close"],
        "closing its own window is the only thing onboarding needs"
    );
    assert_eq!(strings(&onboarding["windows"]), ["onboarding"]);
}

#[test]
fn fr_5_4_the_onboarding_webview_may_close_its_window() {
    invoke_window_api(
        &app(),
        "onboarding",
        "close",
        json!({ "label": "onboarding" }),
    )
    .unwrap_or_else(|error| panic!("the ACL must allow onboarding to close itself: {error}"));
}

/// The shipped ACL as a whole: each window may call what is pinned in
/// `granted` and nothing else that controls a window.
#[test]
fn fr_5_4_no_window_is_granted_window_control_beyond_the_pinned_set() {
    for window in WINDOWS {
        for (api, body) in window_control_calls(window) {
            let result = invoke_window_api(&app(), window, api, body);
            if granted(window).contains(&api) {
                result.unwrap_or_else(|error| {
                    panic!("{window} is granted {api} and must be allowed to call it: {error}")
                });
            } else {
                let error = result.expect_err(&format!(
                    "the {window} webview must not be allowed to call window API {api}"
                ));
                assert!(
                    error.to_string().contains("not allowed"),
                    "{window}/{api}: the rejection must come from the ACL: {error}"
                );
            }
        }
    }
}

/// The capability files themselves, so a new file or a widened grant cannot
/// slip in next to the three that are reviewed.
#[test]
fn fr_5_4_the_capability_files_grant_exactly_the_pinned_permissions_to_the_pinned_windows() {
    let pinned: [(&str, &[&str], &[&str]); 3] = [
        (
            "default.json",
            &["hud", "settings", "history", "onboarding"],
            &["core:default"],
        ),
        (
            "hud.json",
            &["hud"],
            &[
                "core:window:allow-show",
                "core:window:allow-hide",
                "core:window:allow-set-ignore-cursor-events",
            ],
        ),
        (
            "onboarding.json",
            &["onboarding"],
            &["core:window:allow-close"],
        ),
    ];
    let files = capability_files();
    let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        ["default.json", "hud.json", "onboarding.json"],
        "a new capability file needs its grants pinned here"
    );
    for ((name, capability), (_, windows, permissions)) in files.iter().zip(pinned) {
        assert_eq!(strings(&capability["windows"]), windows, "{name}: windows");
        assert_eq!(
            strings(&capability["permissions"]),
            permissions,
            "{name}: permissions"
        );
        let mut keys: Vec<&str> = capability
            .as_object()
            .unwrap_or_else(|| panic!("{name} must be one capability object"))
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "$schema",
                "description",
                "identifier",
                "permissions",
                "windows"
            ],
            "{name}: no webviews, remote or platform scope may widen the grant"
        );
    }

    // Close and destroy are granted nowhere but in the onboarding capability.
    for (name, capability) in &files {
        for permission in strings(&capability["permissions"]) {
            let removes_a_window = permission.ends_with("allow-close")
                || permission.ends_with("allow-destroy")
                || permission == "core:window:default"
                || permission.contains('*');
            assert!(
                !removes_a_window || name == "onboarding.json",
                "{name} grants {permission}"
            );
        }
    }

    // No capability is declared inline in the configuration either.
    let config: Value = serde_json::from_str(
        &std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tauri.conf.json"),
        )
        .expect("tauri.conf.json is shipped"),
    )
    .expect("tauri.conf.json is JSON");
    assert_eq!(
        config.pointer("/app/security/capabilities"),
        None,
        "capabilities live in capabilities/*.json only"
    );
}
