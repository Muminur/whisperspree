use whisperspree_lib::asr::mode::{resolve_mode, EngineMode, ModeAvailability};

#[test]
fn auto_prefers_cloud_when_key_and_stream_are_available() {
    assert_eq!(
        resolve_mode(
            "auto",
            ModeAvailability {
                cloud_key: true,
                local_model: true
            }
        )
        .unwrap(),
        EngineMode::Cloud
    );
}

#[test]
fn auto_falls_back_to_local_without_cloud_key() {
    assert_eq!(
        resolve_mode(
            "auto",
            ModeAvailability {
                cloud_key: false,
                local_model: true
            }
        )
        .unwrap(),
        EngineMode::Local
    );
}

#[test]
fn explicit_modes_are_respected_and_unavailable_modes_error() {
    assert_eq!(
        resolve_mode(
            "local",
            ModeAvailability {
                cloud_key: true,
                local_model: true
            }
        )
        .unwrap(),
        EngineMode::Local
    );
    assert_eq!(
        resolve_mode(
            "cloud",
            ModeAvailability {
                cloud_key: true,
                local_model: false
            }
        )
        .unwrap(),
        EngineMode::Cloud
    );
    assert!(resolve_mode(
        "local",
        ModeAvailability {
            cloud_key: true,
            local_model: false
        }
    )
    .is_err());
}

// ---------------------------------------------------------------------------
// tinyasr language lookup (T3.19, decision 4). Signatures these tests fix for
// the new module `asr/tiny_models.rs`:
//
//   pub fn normalize_lang(lang: &str) -> String
//       lower-case, region tag stripped ("en-US", "en_US" -> "en"),
//       "auto" -> "en".
//   pub fn pack_for<'a>(manifest: &'a ModelManifest, lang: &str) -> Option<&'a ModelSpec>
//       the tinyasr entry whose `languages` holds normalize_lang(lang);
//       None when no pack serves it. Never a whisper or VAD entry.
// ---------------------------------------------------------------------------

use whisperspree_lib::asr::{
    model_manager::ModelManifest,
    tiny_models::{normalize_lang, pack_for},
};

const SHA: &str = "03ac674216f3e15c761ee1a5e255f067953623c8b388b4459e13f978d7c846f4";

fn pack_entry(id: &str, file: &str, languages: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "id": id, "file": file, "engine": "tinyasr", "gzip": true,
        "approx_bytes": 4, "sha256": SHA, "unpacked_bytes": 4, "unpacked_sha256": SHA,
        "languages": languages, "requires": ["silero-vad"],
    })
}

/// A whisper model, the VAD file and the given packs.
fn manifest_with(packs: Vec<serde_json::Value>) -> ModelManifest {
    let mut models = vec![
        serde_json::json!({
            "id": "tiny", "file": "ggml-tiny.bin", "approx_bytes": 4, "sha256": SHA,
        }),
        serde_json::json!({
            "id": "silero-vad", "file": "silero_vad.onnx", "engine": "vad", "gzip": true,
            "approx_bytes": 4, "sha256": SHA, "unpacked_bytes": 4, "unpacked_sha256": SHA,
        }),
    ];
    models.extend(packs);
    let json = serde_json::json!({
        "base_url": "https://models.example.invalid/", "models": models,
    });
    ModelManifest::from_json(&json.to_string()).expect("fixture manifest is valid")
}

fn pinned_pack() -> ModelManifest {
    manifest_with(vec![pack_entry(
        "pack-a",
        "en-es-it-pt.tzf",
        &["en", "es", "it", "pt"],
    )])
}

#[test]
fn normalize_lang_lower_cases_strips_the_region_and_reads_auto_as_english() {
    for (input, expected) in [
        ("en", "en"),
        ("EN", "en"),
        ("en-US", "en"),
        ("en_US", "en"),
        ("pt-BR", "pt"),
        ("ES_mx", "es"),
        ("auto", "en"),
        ("fr", "fr"),
    ] {
        assert_eq!(normalize_lang(input), expected, "normalize_lang({input:?})");
    }
}

#[test]
fn pack_for_resolves_each_language_of_the_pack() {
    let manifest = pinned_pack();
    for lang in ["en", "es", "it", "pt"] {
        let pack = pack_for(&manifest, lang).unwrap_or_else(|| panic!("{lang} has a pack"));
        assert_eq!(pack.id, "pack-a");
        assert_eq!(pack.file, "en-es-it-pt.tzf");
    }
}

#[test]
fn pack_for_normalises_case_and_region_tags() {
    let manifest = pinned_pack();
    for lang in ["EN", "en-US", "en_US", "pt-BR", "It"] {
        assert_eq!(
            pack_for(&manifest, lang).map(|pack| pack.id.as_str()),
            Some("pack-a"),
            "pack_for({lang:?})"
        );
    }
}

#[test]
fn pack_for_auto_resolves_to_the_english_pack() {
    let manifest = manifest_with(vec![
        pack_entry("pack-b", "de-fr.tzf", &["de", "fr"]),
        pack_entry("pack-a", "en-es-it-pt.tzf", &["en", "es", "it", "pt"]),
    ]);
    assert_eq!(
        pack_for(&manifest, "auto").map(|pack| pack.id.as_str()),
        Some("pack-a"),
        "auto means English in this version, not the first pack"
    );
    assert_eq!(
        pack_for(&manifest, "fr").map(|pack| pack.id.as_str()),
        Some("pack-b")
    );
}

#[test]
fn pack_for_a_language_without_a_pack_is_none() {
    let manifest = pinned_pack();
    for lang in ["fr", "de", "", "english", "tiny", "silero-vad"] {
        assert!(
            pack_for(&manifest, lang).is_none(),
            "{lang:?} must not resolve to another language's pack or to a non-pack entry"
        );
    }
    // Without an English pack, auto has nothing to fall back to.
    let no_english = manifest_with(vec![pack_entry("pack-b", "de-fr.tzf", &["de", "fr"])]);
    assert!(pack_for(&no_english, "auto").is_none());
}

#[test]
fn the_embedded_manifest_serves_exactly_the_four_pinned_languages() {
    let manifest = ModelManifest::embedded().expect("embedded manifest");
    for lang in ["en", "es", "it", "pt", "auto", "en-US"] {
        assert_eq!(
            pack_for(&manifest, lang).map(|pack| pack.file.as_str()),
            Some("en-es-it-pt.tzf"),
            "pack_for({lang:?})"
        );
    }
    assert!(pack_for(&manifest, "fr").is_none());
}
