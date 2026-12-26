//! Recognizer selection for one dictation session (T3.1/T3.2, EC-1.1).

use super::{
    deepgram::{DeepgramEngine, DeepgramOptions, SocketConnector},
    local_whisper::{DecoderCache, EffectiveModelPersistence, LocalDecoder, LocalWhisperEngine},
    mode::{resolve_mode, EngineMode, ModeAvailability},
    model_manager::ModelManager,
    AsrConfig, AsrEvent, FinalTranscript, FinalizedSpeech, SpeechRecognizer,
};
use crate::{
    error::Error,
    store::{
        keychain::{KeyStore, Provider},
        settings::{Settings, SettingsStore},
    },
};
use async_trait::async_trait;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;

/// The recognizer serving a session. Every trait method is forwarded, also the
/// ones with a default body: a missing one silently becomes a no-op.
pub enum ActiveEngine<L, C> {
    Local(L),
    Cloud(C),
}

#[async_trait]
impl<L: SpeechRecognizer, C: SpeechRecognizer> SpeechRecognizer for ActiveEngine<L, C> {
    async fn start(&mut self, cfg: AsrConfig, tx: mpsc::Sender<AsrEvent>) -> Result<(), Error> {
        match self {
            Self::Local(engine) => engine.start(cfg, tx).await,
            Self::Cloud(engine) => engine.start(cfg, tx).await,
        }
    }

    fn feed(&mut self, pcm_16k_mono: &[f32]) -> Result<(), Error> {
        match self {
            Self::Local(engine) => engine.feed(pcm_16k_mono),
            Self::Cloud(engine) => engine.feed(pcm_16k_mono),
        }
    }

    fn endpoint_silence(&mut self, silence_ms: u32) -> Result<(), Error> {
        match self {
            Self::Local(engine) => engine.endpoint_silence(silence_ms),
            Self::Cloud(engine) => engine.endpoint_silence(silence_ms),
        }
    }

    async fn service(&mut self) -> Result<(), Error> {
        match self {
            Self::Local(engine) => engine.service().await,
            Self::Cloud(engine) => engine.service().await,
        }
    }

    async fn finalize(&mut self) -> Result<FinalTranscript, Error> {
        match self {
            Self::Local(engine) => engine.finalize().await,
            Self::Cloud(engine) => engine.finalize().await,
        }
    }

    fn finalized(&self) -> FinalizedSpeech {
        match self {
            Self::Local(engine) => engine.finalized(),
            Self::Cloud(engine) => engine.finalized(),
        }
    }

    async fn abort(&mut self) {
        match self {
            Self::Local(engine) => engine.abort().await,
            Self::Cloud(engine) => engine.abort().await,
        }
    }
}

/// A recognizer that is ready to start, with the options to start it with.
pub struct SelectedEngine<R> {
    pub recognizer: R,
    pub config: AsrConfig,
    pub mode: EngineMode,
}

/// Source of recognizers for the session runtime.
pub trait EngineProvider {
    type Recognizer: SpeechRecognizer;

    fn select(&mut self, settings: &Settings) -> Result<SelectedEngine<Self::Recognizer>, Error>;

    /// EC-1.1: the local engine that takes over from a lost cloud stream.
    fn local_fallback(
        &mut self,
        settings: &Settings,
    ) -> Result<SelectedEngine<Self::Recognizer>, Error>;
}

/// Recognizer options the user chose. "auto" leaves the language to detection.
pub fn asr_config(settings: &Settings, local_model: impl Into<String>) -> AsrConfig {
    let language = settings.asr.language.trim();
    AsrConfig {
        language: (!language.is_empty() && !language.eq_ignore_ascii_case("auto"))
            .then(|| language.to_owned()),
        ..AsrConfig::local(local_model)
    }
}

/// The automatic slow-decode tier wins while it is installed. It is only a
/// hint: when its file is missing the configured model still works.
pub fn resolve_local_model(
    settings: &Settings,
    models: &ModelManager,
) -> Result<(String, PathBuf), Error> {
    if let Some(model) = &settings.asr.effective_local_model {
        match models.resolve_installed(model) {
            Ok(path) => return Ok((model.clone(), path)),
            Err(error) => tracing::warn!(%error, "ignoring the automatic model downgrade"),
        }
    }
    let model = settings.asr.local_model.clone();
    let path = models
        .resolve_installed(&model)
        .map_err(|error| Error::AsrNoModel(error.to_string()))?;
    Ok((model, path))
}

/// Stores the slow-decode downgrade for the next session (FR-1.1.b).
struct SettingsModelPersistence {
    settings: Arc<Mutex<SettingsStore>>,
    models: ModelManager,
}

impl EffectiveModelPersistence for SettingsModelPersistence {
    fn is_installed(&self, model: &str) -> bool {
        self.models.resolve_installed(model).is_ok()
    }

    fn set_effective_local_model(&self, model: &str) -> Result<(), Error> {
        self.settings
            .lock()
            .map_err(|_| Error::DbIo("settings lock failed while persisting ASR model".into()))?
            .update(serde_json::json!({"asr": {"effectiveLocalModel": model}}))
            .map(|_| ())
    }
}

type LoadDecoder<D> = Box<dyn FnMut(&Path) -> Result<D, Error> + Send>;

/// Production provider: installed Whisper models plus Deepgram. The loaded
/// model is kept between sessions.
pub struct InstalledEngines<D, S> {
    settings: Arc<Mutex<SettingsStore>>,
    models: ModelManager,
    keys: Arc<dyn KeyStore>,
    connector: S,
    decoders: DecoderCache<D>,
    load: LoadDecoder<D>,
}

impl<D: LocalDecoder, S: SocketConnector + Clone> InstalledEngines<D, S> {
    pub fn new(
        settings: Arc<Mutex<SettingsStore>>,
        models: ModelManager,
        keys: Arc<dyn KeyStore>,
        connector: S,
        load: impl FnMut(&Path) -> Result<D, Error> + Send + 'static,
    ) -> Self {
        Self {
            settings,
            models,
            keys,
            connector,
            decoders: DecoderCache::default(),
            load: Box::new(load),
        }
    }

    fn cloud_key(&self) -> Result<Option<String>, Error> {
        let key = self.keys.get(Provider::Deepgram.account_name())?;
        Ok(key.filter(|key| !key.trim().is_empty()))
    }
}

impl<D: LocalDecoder, S: SocketConnector + Clone> EngineProvider for InstalledEngines<D, S> {
    type Recognizer = ActiveEngine<LocalWhisperEngine<D>, DeepgramEngine<S>>;

    fn select(&mut self, settings: &Settings) -> Result<SelectedEngine<Self::Recognizer>, Error> {
        // Local dictation must not depend on the keychain.
        let cloud_key = match settings.mode.as_str() {
            "local" => None,
            _ => self.cloud_key()?,
        };
        let availability = ModeAvailability {
            cloud_key: cloud_key.is_some(),
            // A missing model is reported by `local_fallback`, with its name.
            local_model: true,
        };
        match (resolve_mode(&settings.mode, availability)?, cloud_key) {
            (EngineMode::Cloud, Some(key)) => Ok(SelectedEngine {
                recognizer: ActiveEngine::Cloud(DeepgramEngine::new(
                    self.connector.clone(),
                    key,
                    DeepgramOptions::default(),
                )),
                config: asr_config(settings, settings.asr.local_model.as_str()),
                mode: EngineMode::Cloud,
            }),
            _ => self.local_fallback(settings),
        }
    }

    fn local_fallback(
        &mut self,
        settings: &Settings,
    ) -> Result<SelectedEngine<Self::Recognizer>, Error> {
        let (model, path) = resolve_local_model(settings, &self.models)?;
        let decoder = self.decoders.get_or_load(&path, &mut self.load)?;
        let mut engine = LocalWhisperEngine::with_shared_decoder(decoder);
        engine.set_effective_model_persistence(Arc::new(SettingsModelPersistence {
            settings: Arc::clone(&self.settings),
            models: self.models.clone(),
        }));
        Ok(SelectedEngine {
            recognizer: ActiveEngine::Local(engine),
            config: asr_config(settings, model),
            mode: EngineMode::Local,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fr_1_1_a_slow_decode_downgrade_is_stored_for_the_next_session() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ggml-base.bin"), b"model").unwrap();
        let store = SettingsStore::new(dir.path().to_path_buf());
        let settings = Arc::new(Mutex::new(store));
        let persistence = SettingsModelPersistence {
            settings: Arc::clone(&settings),
            models: ModelManager::new(dir.path()).unwrap(),
        };
        assert!(persistence.is_installed("base"));
        assert!(!persistence.is_installed("small"));
        persistence.set_effective_local_model("base").unwrap();
        let stored = settings.lock().unwrap().get().unwrap();
        assert_eq!(stored.asr.effective_local_model.as_deref(), Some("base"));
        let models = ModelManager::new(dir.path()).unwrap();
        assert_eq!(resolve_local_model(&stored, &models).unwrap().0, "base");
    }
}
