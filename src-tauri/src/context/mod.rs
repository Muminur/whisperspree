//! Frontmost-app context snapshot and FR-2.3 style resolution.
//!
//! The operating-system boundary is deliberately a small synchronous trait so
//! session code can take one deterministic snapshot at hotkey-down (SM-5), and
//! tests never need an active desktop window.

#[cfg(target_os = "macos")]
pub mod macos;
mod rules;

pub use rules::{AppStyle, ContextResolver, ResolvedContext, StyleId};

use crate::{error::Error, inject::InjectContext, pipeline::AppContext};
use std::path::Path;

/// This application's bundle identifier (`tauri.conf.json`). A frontmost match
/// means the user is looking at one of WhisperSpree's own windows, which FR-1.4
/// treats as focus loss (never synthesize keys into ourselves).
pub const OWN_BUNDLE_ID: &str = "com.whisperspree.app";

/// Pure FR-1.4 mapping from a frontmost snapshot to the injection policy
/// context. Total function: missing AX trust disables typing only, and a
/// missing/opaque target invalidates it instead of failing resolution.
pub fn inject_context(
    frontmost: Option<&AppContext>,
    accessibility_trusted: bool,
) -> InjectContext {
    let Some(target) = frontmost else {
        return InjectContext {
            secure_input: false,
            target_is_valid: false,
            typing_available: accessibility_trusted,
        };
    };
    InjectContext {
        secure_input: target.secure_input,
        target_is_valid: !matches!(target.bundle_id.as_str(), "" | "unknown" | OWN_BUNDLE_ID),
        typing_available: accessibility_trusted,
    }
}

/// Whether an accessibility element is a password field. macOS reports those as
/// role `AXTextField` with *subrole* `AXSecureTextField`; the role is accepted
/// too because custom controls do not always follow that split.
pub fn is_secure_text_field(role: Option<&str>, subrole: Option<&str>) -> bool {
    const SECURE_TEXT_FIELD: &str = "AXSecureTextField";
    [role, subrole]
        .into_iter()
        .flatten()
        .any(|value| value.eq_ignore_ascii_case(SECURE_TEXT_FIELD))
}

/// `CFBundleIdentifier` of the innermost bundle containing `path`, which may be
/// the bundle itself or its executable. Reads XML and binary property lists.
pub fn bundle_identifier(path: &Path) -> Option<String> {
    let info = path
        .ancestors()
        .find_map(|root| plist::Value::from_file(root.join("Contents/Info.plist")).ok())?;
    let id = info
        .as_dictionary()?
        .get("CFBundleIdentifier")?
        .as_string()?
        .trim();
    (!id.is_empty()).then(|| id.to_owned())
}

/// Source of a frontmost application/window snapshot.
///
/// The macOS backend belongs behind this trait; fixtures can provide an exact
/// snapshot without querying the host OS.
pub trait FrontmostSnapshot {
    fn frontmost(&mut self) -> Result<AppContext, Error>;
}

/// Normative §9.3 context-provider boundary consumed by runtime composition.
pub trait ContextProvider: Send {
    fn frontmost(&mut self) -> Result<AppContext, Error>;
}

impl<T: FrontmostSnapshot + Send> ContextProvider for T {
    fn frontmost(&mut self) -> Result<AppContext, Error> {
        FrontmostSnapshot::frontmost(self)
    }
}
