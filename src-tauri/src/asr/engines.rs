//! Recognizer selection for one dictation session (T3.1/T3.2, T3.19, EC-1.1).

use super::{
    deepgram::{DeepgramEngine, DeepgramOptions, SocketConnector},
    local_whisper::{
        default_thread_count, DecoderCache, EffectiveModelPersistence, LocalDecoder,
        LocalWhisperEngine,
    },
    mode::{resolve_mode, EngineMode, ModeAvailability},
    model_manager::{ModelEngine, ModelManager},
    tiny_models::{normalize_lang, pack_for},
    tinyasr::{TinyAsrEngine, TinyBackend, TinyFiles, TinyLimits},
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
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::SystemTime,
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

    fn replay_silence_limit_ms(&self) -> Option<u32> {
        match self {
            Self::Local(engine) => engine.replay_silence_limit_ms(),
            Self::Cloud(engine) => engine.replay_silence_limit_ms(),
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

/// The local recognizer of a session: Whisper or tinyasr. Every trait method
/// is forwarded, for the reason given at [`ActiveEngine`].
pub enum LocalEngine<W, T> {
    Whisper(W),
    Tiny(T),
}

#[async_trait]
impl<W: SpeechRecognizer, T: SpeechRecognizer> SpeechRecognizer for LocalEngine<W, T> {
    async fn start(&mut self, cfg: AsrConfig, tx: mpsc::Sender<AsrEvent>) -> Result<(), Error> {
        match self {
            Self::Whisper(engine) => engine.start(cfg, tx).await,
            Self::Tiny(engine) => engine.start(cfg, tx).await,
        }
    }

    fn feed(&mut self, pcm_16k_mono: &[f32]) -> Result<(), Error> {
        match self {
            Self::Whisper(engine) => engine.feed(pcm_16k_mono),
            Self::Tiny(engine) => engine.feed(pcm_16k_mono),
        }
    }

    fn endpoint_silence(&mut self, silence_ms: u32) -> Result<(), Error> {
        match self {
            Self::Whisper(engine) => engine.endpoint_silence(silence_ms),
            Self::Tiny(engine) => engine.endpoint_silence(silence_ms),
        }
    }

    fn replay_silence_limit_ms(&self) -> Option<u32> {
        match self {
            Self::Whisper(engine) => engine.replay_silence_limit_ms(),
            Self::Tiny(engine) => engine.replay_silence_limit_ms(),
        }
    }

    async fn service(&mut self) -> Result<(), Error> {
        match self {
            Self::Whisper(engine) => engine.service().await,
            Self::Tiny(engine) => engine.service().await,
        }
    }

    async fn finalize(&mut self) -> Result<FinalTranscript, Error> {
        match self {
            Self::Whisper(engine) => engine.finalize().await,
            Self::Tiny(engine) => engine.finalize().await,
        }
    }

    fn finalized(&self) -> FinalizedSpeech {
        match self {
            Self::Whisper(engine) => engine.finalized(),
            Self::Tiny(engine) => engine.finalized(),
        }
    }

    async fn abort(&mut self) {
        match self {
            Self::Whisper(engine) => engine.abort().await,
            Self::Tiny(engine) => engine.abort().await,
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

    /// Called while no session runs: load ahead what the next local session
    /// would otherwise load at the key press, before the microphone opens.
    /// Must return at once and report nothing; a session reports for itself.
    fn prewarm(&mut self, _settings: &Settings) {}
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
    let (ignored, found) = locate_local_model(settings, models);
    if let Some(error) = ignored {
        tracing::warn!(%error, "ignoring the automatic model downgrade");
    }
    found
}

/// [`resolve_local_model`] without its log line: why the automatic downgrade
/// was passed over, if it was, and the model that serves instead. The idle
/// recheck asks this every few seconds and must stay silent.
fn locate_local_model(
    settings: &Settings,
    models: &ModelManager,
) -> (Option<Error>, Result<(String, PathBuf), Error>) {
    let mut ignored = None;
    if let Some(model) = &settings.asr.effective_local_model {
        match installed_whisper_model(models, model) {
            Ok(path) => return (None, Ok((model.clone(), path))),
            Err(error) => ignored = Some(error),
        }
    }
    let model = settings.asr.local_model.clone();
    let found = installed_whisper_model(models, &model).map(|path| (model, path));
    (ignored, found)
}

/// `asr.localModel` is a free string: a tinyasr pack or the VAD file named
/// there is not a model the Whisper decoder may be handed.
fn installed_whisper_model(models: &ModelManager, id: &str) -> Result<PathBuf, Error> {
    let no_model = |error: &dyn std::fmt::Display| Error::AsrNoModel(error.to_string());
    let details = models.details(id).map_err(|error| no_model(&error))?;
    if details.engine != ModelEngine::Whisper {
        return Err(Error::AsrNoModel(format!("{id} is not a Whisper model")));
    }
    models
        .resolve_installed(id)
        .map_err(|error| no_model(&error))
}

/// An installed tinyasr pack with the one language its session will use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TinyPack {
    pub id: String,
    pub files: TinyFiles,
    pub language: String,
}

/// The installed pack that serves `asr.language` ("auto" is English). A
/// language outside every installed pack is an error that names it: tinyasr
/// is never opened in another language.
pub fn resolve_tiny_pack(settings: &Settings, models: &ModelManager) -> Result<TinyPack, Error> {
    let configured = settings.asr.language.trim();
    let language = normalize_lang(if configured.is_empty() {
        "auto"
    } else {
        configured
    });
    let pack = pack_for(models.manifest(), &language).ok_or_else(|| {
        Error::AsrNoModel(format!(
            "no tinyasr language pack serves the language \"{language}\""
        ))
    })?;
    let missing = |error: &dyn std::fmt::Display| {
        Error::AsrNoModel(format!(
            "the tinyasr language pack {} for \"{language}\" is not installed: {error}",
            pack.id
        ))
    };
    let asr = models
        .resolve_installed(&pack.id)
        .map_err(|error| missing(&error))?;
    let vad = pack.requires.iter().find(|id| {
        models
            .details(id)
            .is_ok_and(|details| details.engine == ModelEngine::Vad)
    });
    let vad = vad.ok_or_else(|| missing(&"the pack names no voice-activity model"))?;
    // What the installed file must be: checked again when it is loaded.
    let vad_sha256 = models
        .manifest()
        .models
        .iter()
        .find(|model| model.id == *vad);
    let vad_sha256 = vad_sha256.and_then(|model| model.installed_sha256());
    let vad = models
        .resolve_installed(vad)
        .map_err(|error| missing(&error))?;
    Ok(TinyPack {
        id: pack.id.clone(),
        files: TinyFiles {
            asr,
            vad,
            asr_sha256: pack.installed_sha256(),
            vad_sha256,
        },
        language,
    })
}

/// More threads than this do not shorten a tinyasr decode further.
const TINY_MAX_THREADS: usize = 4;

fn tiny_thread_count() -> usize {
    usize::try_from(default_thread_count())
        .unwrap_or(1)
        .clamp(1, TINY_MAX_THREADS)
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
type NewTinyBackend<B> = Box<dyn FnMut() -> B + Send>;
type Job = Box<dyn FnOnce() + Send>;
type SpawnWarmUp = Box<dyn FnMut(Job) -> std::io::Result<()> + Send>;

fn spawn_warm_up(warm_up: Job) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("whisperspree-tinyasr-warm".into())
        .spawn(warm_up)
        .map(drop)
}

/// The two local engines, as `asr.localEngine` names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalKind {
    Tiny,
    Whisper,
}

impl LocalKind {
    /// Settings validation admits only the two names; anything else reads as
    /// the default engine.
    fn configured(settings: &Settings) -> Self {
        match settings.asr.local_engine.as_str() {
            "whisper" => Self::Whisper,
            _ => Self::Tiny,
        }
    }

    fn other(self) -> Self {
        match self {
            Self::Tiny => Self::Whisper,
            Self::Whisper => Self::Tiny,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Tiny => "tinyasr",
            Self::Whisper => "whisper",
        }
    }
}

/// The installed files a local session will run on. Finding them loads nothing.
enum LocalFiles {
    Whisper { model: String, path: PathBuf },
    Tiny(TinyPack),
}

/// A warm-up that was started: for which pack, in which state its files were
/// on disk, and whether it failed. A pack that is downloaded again has the
/// paths and checksums of the one before, so only the state on disk tells
/// that a failed load is worth one more attempt.
struct WarmUp {
    files: TinyFiles,
    on_disk: [Option<FileState>; 2],
    failed: Arc<AtomicBool>,
}

/// Size and modification time: what changes when a file is written again.
type FileState = (u64, Option<SystemTime>);

fn files_on_disk(files: &TinyFiles) -> [Option<FileState>; 2] {
    [&files.asr, &files.vad].map(|path| {
        let metadata = std::fs::metadata(path).ok()?;
        Some((metadata.len(), metadata.modified().ok()))
    })
}

/// Production provider: installed Whisper models and tinyasr packs plus
/// Deepgram. The loaded Whisper model is kept between sessions; tinyasr
/// models are kept by the backends `tiny_backend` hands out.
pub struct InstalledEngines<D, S, B> {
    settings: Arc<Mutex<SettingsStore>>,
    models: ModelManager,
    keys: Arc<dyn KeyStore>,
    connector: S,
    decoders: DecoderCache<D>,
    load: LoadDecoder<D>,
    tiny_backend: NewTinyBackend<B>,
    tiny_limits: TinyLimits,
    spawn_warm_up: SpawnWarmUp,
    /// The last warm-up that was started.
    warmed: Option<WarmUp>,
}

impl<D: LocalDecoder, S: SocketConnector + Clone, B: TinyBackend> InstalledEngines<D, S, B> {
    /// `tiny_backend` is called once for every tinyasr engine that is built,
    /// never for a Whisper or cloud session.
    pub fn new(
        settings: Arc<Mutex<SettingsStore>>,
        models: ModelManager,
        keys: Arc<dyn KeyStore>,
        connector: S,
        load: impl FnMut(&Path) -> Result<D, Error> + Send + 'static,
        tiny_backend: impl FnMut() -> B + Send + 'static,
    ) -> Self {
        Self {
            settings,
            models,
            keys,
            connector,
            decoders: DecoderCache::default(),
            load: Box::new(load),
            tiny_backend: Box::new(tiny_backend),
            tiny_limits: TinyLimits::default(),
            spawn_warm_up: Box::new(spawn_warm_up),
            warmed: None,
        }
    }

    /// Other bounds for the tinyasr engines built from now on; tests shorten
    /// them, production keeps [`TinyLimits::default`].
    pub fn set_tiny_limits(&mut self, limits: TinyLimits) {
        self.tiny_limits = limits;
    }

    /// Another way to run a warm-up than on a thread of its own; tests let it
    /// fail, as a system that is out of threads does.
    pub fn set_warm_up_spawner(
        &mut self,
        spawn: impl FnMut(Box<dyn FnOnce() + Send>) -> std::io::Result<()> + Send + 'static,
    ) {
        self.spawn_warm_up = Box::new(spawn);
    }

    fn local_files(&self, kind: LocalKind, settings: &Settings) -> Result<LocalFiles, Error> {
        match kind {
            LocalKind::Whisper => resolve_local_model(settings, &self.models)
                .map(|(model, path)| LocalFiles::Whisper { model, path }),
            LocalKind::Tiny => resolve_tiny_pack(settings, &self.models).map(LocalFiles::Tiny),
        }
    }

    /// `asr.localEngine` decides. When it has nothing installed for this
    /// session and the other local engine has, that one serves it; a model
    /// that is installed but cannot be loaded is never papered over this way.
    fn installed_local_files(&self, settings: &Settings) -> Result<LocalFiles, Error> {
        let (files, instead_of) = self.find_local_files(settings)?;
        if let Some(missing) = instead_of {
            let configured = LocalKind::configured(settings);
            tracing::warn!(
                configured = configured.name(),
                using = configured.other().name(),
                reason = %missing,
                "the configured local engine has no installed model for this session; using the other local engine"
            );
        }
        Ok(files)
    }

    /// The files of [`Self::installed_local_files`] and, when the other
    /// local engine stands in, why the configured one could not serve.
    fn find_local_files(&self, settings: &Settings) -> Result<(LocalFiles, Option<Error>), Error> {
        let configured = LocalKind::configured(settings);
        let missing = match self.local_files(configured, settings) {
            Err(missing @ Error::AsrNoModel(_)) => missing,
            found => return found.map(|files| (files, None)),
        };
        match self.local_files(configured.other(), settings) {
            Ok(files) => Ok((files, Some(missing))),
            Err(_) => Err(missing),
        }
    }

    /// The pack a warm-up is for: the one [`Self::find_local_files`] would
    /// select, found without a log line. Nothing when Whisper would serve the
    /// session, or when no local engine can.
    fn tiny_pack_to_warm(&self, settings: &Settings) -> Option<TinyPack> {
        if LocalKind::configured(settings) == LocalKind::Whisper {
            match locate_local_model(settings, &self.models).1 {
                // Only a Whisper engine with nothing installed is stood in for.
                Err(Error::AsrNoModel(_)) => {}
                _ => return None,
            }
        }
        resolve_tiny_pack(settings, &self.models).ok()
    }

    fn cloud_key(&self) -> Result<Option<String>, Error> {
        let key = self.keys.get(Provider::Deepgram.account_name())?;
        Ok(key.filter(|key| !key.trim().is_empty()))
    }
}

impl<D: LocalDecoder, S: SocketConnector + Clone, B: TinyBackend> EngineProvider
    for InstalledEngines<D, S, B>
{
    type Recognizer =
        ActiveEngine<LocalEngine<LocalWhisperEngine<D>, TinyAsrEngine>, DeepgramEngine<S>>;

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
        let (engine, config) = match self.installed_local_files(settings)? {
            LocalFiles::Whisper { model, path } => {
                let decoder = self.decoders.get_or_load(&path, &mut self.load)?;
                let mut engine = LocalWhisperEngine::with_shared_decoder(decoder);
                engine.set_effective_model_persistence(Arc::new(SettingsModelPersistence {
                    settings: Arc::clone(&self.settings),
                    models: self.models.clone(),
                }));
                (LocalEngine::Whisper(engine), asr_config(settings, model))
            }
            // The pack is loaded by the engine's `start`, off this thread.
            LocalFiles::Tiny(pack) => {
                let backend = (self.tiny_backend)();
                let (threads, limits) = (tiny_thread_count(), self.tiny_limits);
                let engine = TinyAsrEngine::with_limits(backend, pack.files, threads, limits);
                let config = AsrConfig {
                    language: Some(pack.language),
                    ..AsrConfig::local(pack.id)
                };
                (LocalEngine::Tiny(engine), config)
            }
        };
        Ok(SelectedEngine {
            recognizer: ActiveEngine::Local(engine),
            config,
            mode: EngineMode::Local,
        })
    }

    /// Loads the tinyasr pack a local session would run on into the cache
    /// its backends share, on a thread of its own: the first load reads,
    /// verifies and parses about 39 MB, and nothing is recorded while a
    /// session start waits for that. Each set of files is tried once, and a
    /// set that failed once more when its files on disk have changed. A
    /// warm-up whose thread did not start counts as not tried. A recheck that
    /// has nothing to start logs nothing: it runs every few seconds.
    fn prewarm(&mut self, settings: &Settings) {
        let Some(pack) = self.tiny_pack_to_warm(settings) else {
            return;
        };
        let on_disk = files_on_disk(&pack.files);
        let last = self.warmed.as_ref();
        if let Some(last) = last.filter(|last| last.files == pack.files) {
            // Loaded, still loading, or failed on exactly these files.
            if !last.failed.load(Ordering::SeqCst) || last.on_disk == on_disk {
                return;
            }
        }
        let failed = Arc::new(AtomicBool::new(false));
        let warm_up = WarmUp {
            files: pack.files.clone(),
            on_disk,
            failed: Arc::clone(&failed),
        };
        let mut backend = (self.tiny_backend)();
        let threads = tiny_thread_count();
        let warming = (self.spawn_warm_up)(Box::new(move || {
            let started = std::time::Instant::now();
            let warmed = backend.warm(&pack.files, threads);
            let warm_ms = started.elapsed().as_millis() as u64;
            match warmed {
                Ok(()) => tracing::debug!(warm_ms, "tinyasr pack loaded ahead of a session"),
                // The session that needs the pack reports the failure.
                Err(error) => {
                    failed.store(true, Ordering::SeqCst);
                    tracing::warn!(code = error.code(), warm_ms, "tinyasr warm-up failed");
                }
            }
        }));
        match warming {
            Ok(()) => self.warmed = Some(warm_up),
            // Nothing was tried, so the next recheck tries it.
            Err(error) => tracing::warn!(%error, "the tinyasr warm-up thread did not start"),
        }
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

    // T3.19. The provider itself is specified through sessions in
    // `tests/session_runtime.rs`; here only the Whisper tier lookup.

    /// The named Whisper models next to an installed tinyasr pack and its VAD.
    fn whisper_models_next_to_the_pack(whisper: &[&str]) -> (tempfile::TempDir, ModelManager) {
        let dir = tempfile::tempdir().unwrap();
        for model in whisper {
            std::fs::write(dir.path().join(format!("ggml-{model}.bin")), b"model").unwrap();
        }
        for file in ["en-es-it-pt.tzf", "silero_vad.onnx"] {
            std::fs::write(dir.path().join(file), b"model").unwrap();
        }
        let models = ModelManager::new(dir.path()).unwrap();
        assert!(models.resolve_installed("en-es-it-pt").is_ok());
        (dir, models)
    }

    #[test]
    fn fr_1_1_the_whisper_tier_is_resolved_the_same_next_to_a_tinyasr_pack() {
        let (dir, models) = whisper_models_next_to_the_pack(&["small", "medium"]);
        for engine in ["tinyasr", "whisper"] {
            let mut settings = Settings::default();
            settings.asr.local_engine = engine.into();
            settings.asr.local_model = "medium".into();
            assert_eq!(
                resolve_local_model(&settings, &models).unwrap(),
                ("medium".to_owned(), dir.path().join("ggml-medium.bin"))
            );
            settings.asr.effective_local_model = Some("small".into());
            assert_eq!(
                resolve_local_model(&settings, &models).unwrap(),
                ("small".to_owned(), dir.path().join("ggml-small.bin")),
                "the automatic downgrade still wins"
            );
            settings.asr.effective_local_model = Some("base".into());
            assert_eq!(
                resolve_local_model(&settings, &models).unwrap().0,
                "medium",
                "a downgrade that is not installed is still only a hint"
            );
            settings.asr.local_model = "base".into();
            let missing = resolve_local_model(&settings, &models).unwrap_err();
            assert_eq!(missing.code(), "ASR-NOMODEL");
        }
    }

    /// `asr.localModel` is a free string. Naming a pack or the VAD file must
    /// not hand that file to the Whisper decoder.
    #[test]
    fn t3_19_the_whisper_tier_never_resolves_a_tinyasr_pack_or_the_vad_file() {
        let (dir, models) = whisper_models_next_to_the_pack(&["small"]);
        for not_whisper in ["en-es-it-pt", "silero-vad"] {
            let mut settings = Settings::default();
            settings.asr.local_model = not_whisper.into();
            let resolved = resolve_local_model(&settings, &models);
            assert_eq!(
                resolved.as_ref().map_err(Error::code).err(),
                Some("ASR-NOMODEL"),
                "{not_whisper} is not a Whisper model: {resolved:?}"
            );

            settings.asr.local_model = "small".into();
            settings.asr.effective_local_model = Some(not_whisper.into());
            assert_eq!(
                resolve_local_model(&settings, &models).unwrap(),
                ("small".to_owned(), dir.path().join("ggml-small.bin")),
                "{not_whisper} as the downgrade is ignored like a missing model"
            );
        }
    }

    /// N3: a pack that is served unpacked is on disk what was downloaded, so
    /// the download checksum is what the installed file must have.
    #[test]
    fn t3_19_a_pack_that_is_not_gzipped_is_checked_against_its_download_checksum() {
        let (pack_sum, vad_sum, inflated) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
        let manifest = serde_json::json!({
            "base_url": "https://huggingface.co/models/",
            "models": [
                {"id": "plain-pack", "file": "plain.tzf", "engine": "tinyasr", "approx_bytes": 5,
                 "sha256": pack_sum, "languages": ["en"], "requires": ["plain-vad"]},
                {"id": "plain-vad", "file": "silero_vad.onnx", "engine": "vad", "approx_bytes": 5,
                 "sha256": vad_sum},
                {"id": "packed-pack", "file": "packed.tzf", "engine": "tinyasr", "gzip": true,
                 "approx_bytes": 5, "sha256": pack_sum, "unpacked_bytes": 5,
                 "unpacked_sha256": inflated, "languages": ["es"], "requires": ["plain-vad"]},
            ],
        });
        let dir = tempfile::tempdir().unwrap();
        for file in ["plain.tzf", "packed.tzf", "silero_vad.onnx"] {
            std::fs::write(dir.path().join(file), b"model").unwrap();
        }
        let models = ModelManager::from_manifest_json(dir.path(), &manifest.to_string()).unwrap();

        let mut settings = Settings::default();
        settings.asr.language = "en".into();
        let plain = resolve_tiny_pack(&settings, &models).unwrap();
        assert_eq!(plain.id, "plain-pack");
        assert_eq!(plain.files.asr_sha256, Some(pack_sum));
        assert_eq!(plain.files.vad_sha256, Some(vad_sum.clone()));

        // A gzip entry is inflated on install: only the unpacked checksum fits.
        settings.asr.language = "es".into();
        let packed = resolve_tiny_pack(&settings, &models).unwrap();
        assert_eq!(packed.files.asr_sha256, Some(inflated));
        assert_eq!(packed.files.vad_sha256, Some(vad_sum));
    }
}
