//! Which tinyasr pack serves a dictation language.

use super::model_manager::{ModelEngine, ModelManifest, ModelSpec};

/// The language tinyasr uses for `"auto"`: it takes one language per session
/// and does not detect it.
const AUTO_LANGUAGE: &str = "en";

/// The pack language code of a language setting: lower-case, without a region
/// tag (`en-US` and `en_US` are `en`), and `auto` as English.
pub fn normalize_lang(lang: &str) -> String {
    let code = lang
        .trim()
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if code == "auto" {
        AUTO_LANGUAGE.to_owned()
    } else {
        code
    }
}

/// The tinyasr pack that serves `lang`, or `None` when no pack does. Never
/// another language's pack, a Whisper model or the VAD file.
pub fn pack_for<'a>(manifest: &'a ModelManifest, lang: &str) -> Option<&'a ModelSpec> {
    let code = normalize_lang(lang);
    manifest
        .models
        .iter()
        .find(|model| model.engine == ModelEngine::Tinyasr && model.languages.contains(&code))
}
