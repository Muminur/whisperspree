//! Local model manifest (Whisper models, tinyasr packs and the VAD file they
//! share) and safe on-disk installation.

use crate::network::guard::{is_model_host, NetworkGuard, NetworkGuardError};
use flate2::bufread::GzDecoder;
use futures_util::{Stream, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

pub const EMBEDDED_MANIFEST: &str = include_str!("../../resources/model_manifest.json");
/// The unverified download, `<file>.part`.
const PART_SUFFIX: &str = ".part";
/// The inflated copy of a gzip download before it is verified,
/// `<file>.unpacked.part`.
const UNPACKED_PART_SUFFIX: &str = ".unpacked.part";
/// Longest silence of the model server before the download fails.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_BATCH_BYTES: usize = 1024 * 1024;
const INFLATE_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadProgress {
    pub id: String,
    pub received: u64,
    pub total: u64,
}

/// What a manifest entry is for. `Vad` entries are support files of tinyasr
/// packs: they are installed with a pack and never listed as a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelEngine {
    #[default]
    Whisper,
    Tinyasr,
    Vad,
}

/// Engine and languages of a manifest entry, for the model list.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelDetails {
    pub engine: ModelEngine,
    pub languages: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledModel {
    pub id: String,
    pub label: String,
    /// Bytes to download, including the entries the model requires (for a
    /// gzip entry the compressed size): it is shown before the download starts.
    pub size_bytes: u64,
    pub installed: bool,
    pub path: Option<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum ModelManagerError {
    #[error("model manifest is invalid: {0}")]
    InvalidManifest(String),
    #[error("unknown model: {0}")]
    UnknownModel(String),
    #[error("model I/O failed: {0}")]
    Io(#[from] io::Error),
    // The texts of these errors are logged and sent over IPC: they name no
    // path and no URL (PRD §12 P-3). `Debug` still has both.
    #[error("refusing unsafe partial-download path")]
    UnsafePartPath(PathBuf),
    #[error("model download failed: {}", http_reason(.0))]
    Http(#[from] reqwest::Error),
    #[error("model network policy rejected request: {}", network_reason(.0))]
    Network(#[from] NetworkGuardError),
    #[error("checksum mismatch for {id}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        id: String,
        expected: String,
        actual: String,
    },
}

/// What went wrong with a request, without the URL reqwest puts in its text.
fn http_reason(error: &reqwest::Error) -> String {
    if let Some(status) = error.status() {
        return format!("the server answered {}", status.as_u16());
    }
    let reason = if error.is_timeout() {
        "the request timed out"
    } else if error.is_redirect() {
        "a redirect was refused"
    } else if error.is_connect() {
        "the connection failed"
    } else if error.is_body() || error.is_decode() {
        "the response could not be read"
    } else {
        "the request failed"
    };
    reason.to_owned()
}

fn network_reason(error: &NetworkGuardError) -> String {
    match error {
        NetworkGuardError::Client(error) => http_reason(error),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelManifest {
    /// Download location of every entry without a `base_url` of its own.
    pub base_url: String,
    pub models: Vec<ModelSpec>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelSpec {
    pub id: String,
    /// The name on disk: `ggml-*.bin`, `*.tzf` or `silero_vad.onnx`.
    pub file: String,
    /// Size of the downloaded bytes (of `<file>.gz` for a gzip entry).
    pub approx_bytes: u64,
    /// SHA-256 of the downloaded bytes (of `<file>.gz` for a gzip entry).
    pub sha256: String,
    #[serde(default)]
    pub engine: ModelEngine,
    /// Replaces the manifest `base_url` for this entry.
    #[serde(default)]
    pub base_url: Option<String>,
    /// The server file is `<file>.gz` and is inflated after verification.
    #[serde(default)]
    pub gzip: bool,
    /// Exact size after inflating; nothing beyond it is ever written.
    #[serde(default)]
    pub unpacked_bytes: Option<u64>,
    /// SHA-256 after inflating.
    #[serde(default)]
    pub unpacked_sha256: Option<String>,
    /// Language codes a tinyasr pack serves.
    #[serde(default)]
    pub languages: Vec<String>,
    /// Ids of entries that must be installed for this one to be usable.
    #[serde(default)]
    pub requires: Vec<String>,
}

impl ModelManifest {
    pub fn embedded() -> Result<Self, ModelManagerError> {
        Self::from_json(EMBEDDED_MANIFEST)
    }

    pub fn from_json(json: &str) -> Result<Self, ModelManagerError> {
        let manifest: Self = serde_json::from_str(json)
            .map_err(|error| ModelManagerError::InvalidManifest(error.to_string()))?;
        if manifest.base_url.trim().is_empty() || manifest.models.is_empty() {
            return Err(ModelManagerError::InvalidManifest(
                "base_url and models must be non-empty".to_string(),
            ));
        }
        validate_base_url(&manifest.base_url)?;
        let mut ids = HashSet::new();
        let mut files = HashSet::new();
        for model in &manifest.models {
            validate_spec(model)?;
            if !ids.insert(model.id.as_str()) || !files.insert(model.file.as_str()) {
                return Err(ModelManagerError::InvalidManifest(
                    "model IDs and destination files must be unique".to_string(),
                ));
            }
        }
        for model in &manifest.models {
            let known = |id: &String| *id != model.id && ids.contains(id.as_str());
            if !model.requires.iter().all(known) {
                return Err(ModelManagerError::InvalidManifest(format!(
                    "model entry {} requires an entry the manifest does not have",
                    model.id
                )));
            }
        }
        // A pack without its voice detector would fail only when a session
        // starts; the file name rule allows one VAD entry per manifest.
        for model in &manifest.models {
            if model.engine != ModelEngine::Tinyasr {
                continue;
            }
            let required = manifest.requirements(&model.id)?;
            let detectors = required
                .iter()
                .filter(|entry| entry.engine == ModelEngine::Vad)
                .count();
            if detectors != 1 {
                return Err(ModelManagerError::InvalidManifest(format!(
                    "tinyasr entry {} must require exactly one vad entry",
                    model.id
                )));
            }
        }
        Ok(manifest)
    }

    /// Replaces the manifest's default download location. Entries with a
    /// `base_url` of their own keep it: theirs is pinned to a repository and
    /// revision that another host would not serve.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Result<Self, ModelManagerError> {
        let base_url = base_url.into();
        validate_base_url(&base_url)?;
        self.base_url = base_url;
        Ok(self)
    }

    fn model(&self, id: &str) -> Result<&ModelSpec, ModelManagerError> {
        self.models
            .iter()
            .find(|model| model.id == id)
            .ok_or_else(|| ModelManagerError::UnknownModel(id.to_owned()))
    }

    /// Every entry `id` needs, directly or through another requirement, each
    /// once and before the entries that need it. `id` itself is not included.
    fn requirements(&self, id: &str) -> Result<Vec<&ModelSpec>, ModelManagerError> {
        fn visit<'a>(
            manifest: &'a ModelManifest,
            model: &'a ModelSpec,
            seen: &mut HashSet<&'a str>,
            found: &mut Vec<&'a ModelSpec>,
        ) -> Result<(), ModelManagerError> {
            for required in &model.requires {
                let required = manifest.model(required)?;
                if seen.insert(required.id.as_str()) {
                    visit(manifest, required, seen, found)?;
                    found.push(required);
                }
            }
            Ok(())
        }
        let model = self.model(id)?;
        let (mut seen, mut found) = (HashSet::from([model.id.as_str()]), Vec::new());
        visit(self, model, &mut seen, &mut found)?;
        Ok(found)
    }
}

impl ModelSpec {
    /// Where this entry is downloaded from: below its own `base_url` when it
    /// has one, else below `base_url` (the manifest's). A gzip entry is
    /// fetched as `<file>.gz`.
    pub fn download_url(&self, base_url: &str) -> Result<String, ModelManagerError> {
        let mut base = reqwest::Url::parse(self.base_url.as_deref().unwrap_or(base_url))
            .map_err(|error| ModelManagerError::InvalidManifest(error.to_string()))?;
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        let served = if self.gzip {
            format!("{}.gz", self.file)
        } else {
            self.file.clone()
        };
        base.join(&served)
            .map(|url| url.to_string())
            .map_err(|error| ModelManagerError::InvalidManifest(error.to_string()))
    }

    /// SHA-256 the installed file must have: a gzip entry is inflated when
    /// it is installed, any other is on disk what was downloaded.
    pub fn installed_sha256(&self) -> Option<String> {
        if self.gzip {
            self.unpacked_sha256.clone()
        } else {
            Some(self.sha256.clone())
        }
    }

    pub fn details(&self) -> ModelDetails {
        ModelDetails {
            engine: self.engine,
            languages: self.languages.clone(),
        }
    }
}

/// The download location a developer asked for, honoured in debug builds only.
fn base_url_override(debug_build: bool, requested: Option<String>) -> Option<String> {
    requested.filter(|base_url| debug_build && !base_url.trim().is_empty())
}

#[derive(Debug, Clone)]
pub struct ModelManager {
    models_dir: PathBuf,
    manifest: ModelManifest,
}

impl ModelManager {
    /// The embedded manifest. In a debug build `WHISPERSPREE_MODEL_BASE_URL`
    /// replaces the manifest's default download location only, see
    /// [`ModelManifest::with_base_url`]; it must still be on a model host. A
    /// release build ignores the variable.
    pub fn new(models_dir: impl Into<PathBuf>) -> Result<Self, ModelManagerError> {
        let manifest = ModelManifest::embedded()?;
        let manifest = match base_url_override(
            cfg!(debug_assertions),
            std::env::var("WHISPERSPREE_MODEL_BASE_URL").ok(),
        ) {
            Some(base_url) => manifest.with_base_url(base_url)?,
            None => manifest,
        };
        Ok(Self {
            models_dir: models_dir.into(),
            manifest,
        })
    }

    pub fn from_manifest_json(
        models_dir: impl Into<PathBuf>,
        json: &str,
    ) -> Result<Self, ModelManagerError> {
        Ok(Self {
            models_dir: models_dir.into(),
            manifest: ModelManifest::from_json(json)?,
        })
    }

    pub fn manifest(&self) -> &ModelManifest {
        &self.manifest
    }

    /// The models a user can choose, in manifest order. VAD files are not
    /// listed. A model is installed when its file and every file it requires
    /// are present.
    pub fn list_models(&self) -> Result<Vec<InstalledModel>, ModelManagerError> {
        self.manifest
            .models
            .iter()
            .filter(|model| model.engine != ModelEngine::Vad)
            .map(|model| {
                let installed = self.is_installed(model)?;
                Ok(InstalledModel {
                    id: model.id.clone(),
                    label: label_for(model),
                    size_bytes: self.download_bytes(model)?,
                    installed,
                    path: installed.then(|| self.models_dir.join(&model.file)),
                })
            })
            .collect()
    }

    /// Engine and languages of a manifest entry.
    pub fn details(&self, id: &str) -> Result<ModelDetails, ModelManagerError> {
        Ok(self.model(id)?.details())
    }

    /// Resolve only a verified, installed manifest entry for session startup.
    /// A model id never becomes a filesystem path directly, so settings cannot
    /// escape the manager's confined models directory. An entry whose required
    /// files are missing is not installed.
    pub fn resolve_installed(&self, id: &str) -> Result<PathBuf, ModelManagerError> {
        let model = self.model(id)?;
        let path = self.model_path(model)?;
        if !self.is_installed(model)? {
            return Err(ModelManagerError::Io(io::Error::new(
                io::ErrorKind::NotFound,
                format!("model {id} is not installed"),
            )));
        }
        Ok(path)
    }

    /// The entries [`Self::download`] fetches for `id`, in order: every
    /// required entry whose file is missing, then `id` itself.
    pub fn download_plan(&self, id: &str) -> Result<Vec<String>, ModelManagerError> {
        let mut plan = Vec::new();
        for required in self.manifest.requirements(id)? {
            if !self.model_path(required)?.is_file() {
                plan.push(required.id.clone());
            }
        }
        plan.push(self.model(id)?.id.clone());
        Ok(plan)
    }

    /// Installs bytes supplied by an already-open source. Tests use this boundary
    /// with in-memory readers; production uses [`Self::download`] below.
    pub fn install_from_reader<R, F>(
        &self,
        id: &str,
        mut source: R,
        mut on_progress: F,
    ) -> Result<(), ModelManagerError>
    where
        R: Read,
        F: FnMut(DownloadProgress),
    {
        let model = self.model(id)?;
        fs::create_dir_all(&self.models_dir)?;
        let destination = self.model_path(model)?;
        let part = part_path(&destination);
        let unpacked = unpacked_part_path(&destination);
        let mut file = create_new_part_file(&part)?;
        let result = (|| {
            let mut hash = Sha256::new();
            let mut received = 0_u64;
            let mut buffer = [0_u8; 64 * 1024];
            loop {
                let count = source.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                file.write_all(&buffer[..count])?;
                hash.update(&buffer[..count]);
                received += count as u64;
                on_progress(DownloadProgress {
                    id: model.id.clone(),
                    received,
                    total: model.approx_bytes,
                });
            }
            file.sync_all()?;
            verify_checksum(model, format!("{:x}", hash.finalize()))?;
            match Unpack::of(model) {
                None => fs::rename(&part, &destination)?,
                Some(unpack) => {
                    let actual = inflate(&part, &unpacked, unpack.bytes, &AtomicBool::new(false))?;
                    unpack.verify(model, actual)?;
                    fs::rename(&unpacked, &destination)?;
                    discard_promoted_download(model, &part);
                }
            }
            Ok(())
        })();
        if result.is_err() {
            remove_temp_files(&[&part, &unpacked]);
        }
        result
    }

    /// Streams the verified remote model to disk, after every required entry
    /// that is not on disk yet (a tinyasr pack brings its VAD file). A failed
    /// requirement fails the download before the model itself is fetched.
    /// Progress is reported under `id` only and covers the whole download:
    /// `received` and `total` count the requirements fetched with it too, so
    /// `total` stays the same from the first event to the last.
    /// This is deliberately not used by unit tests: tests inject bytes
    /// through [`Self::install_from_stream`].
    ///
    /// Nothing here locks the temp files: two downloads that fetch the same
    /// entry would unlink and promote each other's `.part`. The command layer
    /// keeps that from happening by reserving every entry of
    /// [`Self::download_plan`] for as long as a download runs
    /// (`IpcState::start_download_with_error`); a caller that bypasses it must
    /// do the same.
    pub async fn download<F>(&self, id: &str, mut on_progress: F) -> Result<(), ModelManagerError>
    where
        F: FnMut(DownloadProgress),
    {
        let plan = self.download_plan(id)?;
        let sizes = plan
            .iter()
            .map(|entry| Ok(self.model(entry)?.approx_bytes))
            .collect::<Result<Vec<u64>, ModelManagerError>>()?;
        let mut before = 0_u64;
        for (index, entry) in plan.iter().enumerate() {
            let after: u64 = sizes[index + 1..].iter().sum();
            let url = self.model(entry)?.download_url(&self.manifest.base_url)?;
            let request = NetworkGuard::new()?.request(&url)?.send();
            let response = tokio::time::timeout(STALL_TIMEOUT, request)
                .await
                .map_err(|_| stalled())??
                .error_for_status()?;
            let total = response.content_length();
            let chunks = Box::pin(response.bytes_stream().map_err(ModelManagerError::from));
            let mut received = 0_u64;
            self.install_from_stream(entry, chunks, total, STALL_TIMEOUT, |progress| {
                received = progress.received;
                on_progress(overall_progress(id, before, after, progress));
            })
            .await?;
            before += received;
        }
        Ok(())
    }

    /// Installs a model that arrives in chunks. Gives up when the source is
    /// silent for `stall` or sends clearly more than the manifest announces.
    /// A gzip entry is inflated once its downloaded bytes are verified.
    async fn install_from_stream<S, B, F>(
        &self,
        id: &str,
        mut chunks: S,
        total: Option<u64>,
        stall: Duration,
        mut on_progress: F,
    ) -> Result<(), ModelManagerError>
    where
        S: Stream<Item = Result<B, ModelManagerError>> + Unpin,
        B: AsRef<[u8]>,
        F: FnMut(DownloadProgress),
    {
        let model = self.model(id)?;
        let limit = model.approx_bytes.saturating_add(model.approx_bytes / 10);
        let total = total.unwrap_or(model.approx_bytes);
        fs::create_dir_all(&self.models_dir)?;
        let destination = self.model_path(model)?;
        let part = part_path(&destination);
        let unpacked = unpacked_part_path(&destination);
        let mut writer = PartWriter {
            file: create_new_part_file(&part)?,
            hash: Sha256::new(),
        };
        let result = async {
            let mut received = 0_u64;
            let mut buffer = Vec::new();
            while let Some(chunk) = tokio::time::timeout(stall, chunks.next())
                .await
                .map_err(|_| stalled())?
            {
                let chunk = chunk?;
                received += chunk.as_ref().len() as u64;
                if received > limit {
                    return Err(ModelManagerError::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("the server sent more than the expected size of model {id}"),
                    )));
                }
                buffer.extend_from_slice(chunk.as_ref());
                if buffer.len() >= WRITE_BATCH_BYTES {
                    writer = writer.write(std::mem::take(&mut buffer)).await?;
                }
                on_progress(DownloadProgress {
                    id: model.id.clone(),
                    received,
                    total,
                });
            }
            let actual = writer.write(buffer).await?.finish().await?;
            verify_checksum(model, actual)?;
            // Renamed here, not on the blocking pool: a cancelled download must
            // not promote a file that a newer download is already writing.
            let Some(unpack) = Unpack::of(model) else {
                fs::rename(&part, &destination)?;
                return Ok(());
            };
            // Dropping this future (a cancelled download) stops the inflate.
            let cancel = CancelOnDrop(Arc::new(AtomicBool::new(false)));
            let (cancelled, from, to) = (cancel.0.clone(), part.clone(), unpacked.clone());
            let actual =
                run_blocking_model(move || inflate(&from, &to, unpack.bytes, &cancelled)).await?;
            unpack.verify(model, actual)?;
            fs::rename(&unpacked, &destination)?;
            discard_promoted_download(model, &part);
            Ok(())
        }
        .await;
        if result.is_err() {
            remove_temp_files(&[&part, &unpacked]);
        }
        result
    }

    /// Removes the model and what a download of it left behind. Files it
    /// requires stay: other models share them.
    pub fn delete(&self, id: &str) -> Result<(), ModelManagerError> {
        let destination = self.model_path(self.model(id)?)?;
        remove_if_present(&destination)?;
        self.remove_partial(id)
    }

    /// Removes only an incomplete download: the temp files of `id` and of the
    /// entries downloaded with it. Cancellation must never delete a verified
    /// model that was already installed before the download started.
    pub fn remove_partial(&self, id: &str) -> Result<(), ModelManagerError> {
        let mut entries = self.manifest.requirements(id)?;
        entries.push(self.model(id)?);
        for entry in entries {
            let destination = self.model_path(entry)?;
            remove_if_present(&part_path(&destination))?;
            remove_if_present(&unpacked_part_path(&destination))?;
        }
        Ok(())
    }

    /// Bytes a download of `model` fetches when nothing is installed: its
    /// own and those of every entry it requires.
    fn download_bytes(&self, model: &ModelSpec) -> Result<u64, ModelManagerError> {
        let required = self.manifest.requirements(&model.id)?;
        Ok(required.iter().fold(model.approx_bytes, |bytes, entry| {
            bytes.saturating_add(entry.approx_bytes)
        }))
    }

    fn is_installed(&self, model: &ModelSpec) -> Result<bool, ModelManagerError> {
        if !self.model_path(model)?.is_file() {
            return Ok(false);
        }
        for required in self.manifest.requirements(&model.id)? {
            if !self.model_path(required)?.is_file() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn model(&self, id: &str) -> Result<&ModelSpec, ModelManagerError> {
        self.manifest.model(id)
    }

    fn model_path(&self, model: &ModelSpec) -> Result<PathBuf, ModelManagerError> {
        validate_spec(model)?;
        Ok(self.models_dir.join(&model.file))
    }
}

/// The unverified download. Disk work (up to 1.6 GB plus the final sync) runs
/// on the blocking pool so it never holds up the async runtime.
struct PartWriter {
    file: File,
    hash: Sha256,
}

impl PartWriter {
    async fn write(mut self, bytes: Vec<u8>) -> Result<Self, ModelManagerError> {
        run_blocking(move || {
            self.file.write_all(&bytes)?;
            self.hash.update(&bytes);
            Ok(self)
        })
        .await
    }

    async fn finish(self) -> Result<String, ModelManagerError> {
        run_blocking(move || {
            self.file.sync_all()?;
            Ok(format!("{:x}", self.hash.finalize()))
        })
        .await
    }
}

async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, ModelManagerError> {
    let result = tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)?;
    Ok(result?)
}

async fn run_blocking_model<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ModelManagerError> + Send + 'static,
) -> Result<T, ModelManagerError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)?
}

/// Tells the inflate on the blocking pool to stop once its download is gone.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// What a gzip entry must inflate to.
struct Unpack {
    bytes: u64,
    sha256: String,
}

impl Unpack {
    /// `None` for an entry that is stored as downloaded. A gzip entry always
    /// announces both values, see [`validate_spec`].
    fn of(model: &ModelSpec) -> Option<Self> {
        match (model.gzip, model.unpacked_bytes, &model.unpacked_sha256) {
            (true, Some(bytes), Some(sha256)) => Some(Self {
                bytes,
                sha256: sha256.clone(),
            }),
            _ => None,
        }
    }

    fn verify(&self, model: &ModelSpec, actual: String) -> Result<(), ModelManagerError> {
        if actual.eq_ignore_ascii_case(&self.sha256) {
            return Ok(());
        }
        Err(ModelManagerError::ChecksumMismatch {
            id: model.id.clone(),
            expected: self.sha256.clone(),
            actual,
        })
    }
}

/// Inflates the verified gzip download `part` into the new file `unpacked`
/// and returns the SHA-256 of what it wrote. The output is streamed through
/// one buffer and hashed while it is written. It must be exactly `expected`
/// bytes of a single gzip member with nothing after it: a longer output is
/// refused before the excess reaches the disk, never cut off.
fn inflate(
    part: &Path,
    unpacked: &Path,
    expected: u64,
    cancelled: &AtomicBool,
) -> Result<String, ModelManagerError> {
    let source = File::open(part)?;
    // A cancel may have cleaned up already: do not put a new file behind it.
    if cancelled.load(Ordering::SeqCst) {
        return Err(interrupted());
    }
    let output = create_new_part_file(unpacked)?;
    let result = inflate_into(source, output, expected, cancelled);
    if result.is_err() {
        // The caller's cleanup may have run before this file existed.
        remove_temp_files(&[unpacked]);
    }
    result
}

fn interrupted() -> ModelManagerError {
    ModelManagerError::Io(io::Error::new(
        io::ErrorKind::Interrupted,
        "the model download was cancelled",
    ))
}

fn inflate_into(
    source: File,
    mut output: File,
    expected: u64,
    cancelled: &AtomicBool,
) -> Result<String, ModelManagerError> {
    let refuse = |problem: &str| {
        ModelManagerError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the downloaded model {problem}"),
        ))
    };
    let mut decoder = GzDecoder::new(BufReader::new(source));
    let mut hash = Sha256::new();
    let mut buffer = vec![0_u8; INFLATE_BUFFER_BYTES];
    let mut written = 0_u64;
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err(interrupted());
        }
        let count = decoder.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        written += count as u64;
        if written > expected {
            return Err(refuse("inflates to more than its announced size"));
        }
        output.write_all(&buffer[..count])?;
        hash.update(&buffer[..count]);
    }
    if written != expected {
        return Err(refuse("inflates to less than its announced size"));
    }
    if !decoder.into_inner().fill_buf()?.is_empty() {
        return Err(refuse("has data after its gzip stream"));
    }
    output.sync_all()?;
    Ok(format!("{:x}", hash.finalize()))
}

/// The progress of one entry of a download as progress of the whole download
/// of `id`: `before` bytes came from the entries already installed and `after`
/// bytes are still to come from the entries that follow.
fn overall_progress(
    id: &str,
    before: u64,
    after: u64,
    entry: DownloadProgress,
) -> DownloadProgress {
    DownloadProgress {
        id: id.to_owned(),
        received: before.saturating_add(entry.received),
        total: before.saturating_add(entry.total).saturating_add(after),
    }
}

fn stalled() -> ModelManagerError {
    ModelManagerError::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        "the model server stopped responding",
    ))
}

fn verify_checksum(model: &ModelSpec, actual: String) -> Result<(), ModelManagerError> {
    if actual.eq_ignore_ascii_case(&model.sha256) {
        return Ok(());
    }
    Err(ModelManagerError::ChecksumMismatch {
        id: model.id.clone(),
        expected: model.sha256.clone(),
        actual,
    })
}

fn is_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A bare file name of the kind the entry's engine stores. The name is joined
/// to the models directory, so nothing that could leave it is accepted on any
/// platform: no separators, drive prefixes or `..`.
fn is_safe_file(file: &str, engine: ModelEngine) -> bool {
    let bare = !file.starts_with('.')
        && !file.contains("..")
        && file
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    bare && match engine {
        ModelEngine::Whisper => {
            file.len() > "ggml-.bin".len() && file.starts_with("ggml-") && file.ends_with(".bin")
        }
        ModelEngine::Tinyasr => file.len() > ".tzf".len() && file.ends_with(".tzf"),
        ModelEngine::Vad => file == "silero_vad.onnx",
    }
}

fn validate_spec(model: &ModelSpec) -> Result<(), ModelManagerError> {
    let unpacked = !model.gzip
        || (model.unpacked_bytes.is_some_and(|bytes| bytes > 0)
            && model.unpacked_sha256.as_deref().is_some_and(is_sha256));
    let languages = model.languages.iter().all(|language| {
        !language.is_empty() && language.bytes().all(|byte| byte.is_ascii_lowercase())
    });
    if model.id.is_empty()
        || !is_safe_file(&model.file, model.engine)
        || !is_sha256(&model.sha256)
        || model.approx_bytes == 0
        || !unpacked
        || !languages
    {
        return Err(ModelManagerError::InvalidManifest(format!(
            "invalid model entry {}",
            model.id
        )));
    }
    if let Some(base_url) = &model.base_url {
        validate_base_url(base_url)?;
    }
    Ok(())
}

fn validate_base_url(base_url: &str) -> Result<(), ModelManagerError> {
    let url = reqwest::Url::parse(base_url)
        .map_err(|error| ModelManagerError::InvalidManifest(error.to_string()))?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ModelManagerError::InvalidManifest(
            "base_url must be a credential-free HTTPS origin/path without query or fragment"
                .to_string(),
        ));
    }
    if !is_model_host(&url) {
        return Err(ModelManagerError::InvalidManifest(
            "base_url must be on the model host".to_string(),
        ));
    }
    Ok(())
}

fn create_new_part_file(part: &Path) -> Result<File, ModelManagerError> {
    match fs::symlink_metadata(part) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(ModelManagerError::UnsafePartPath(part.to_path_buf()));
        }
        Ok(_) => fs::remove_file(part)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(part)?)
}

fn part_path(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}{}", path.display(), PART_SUFFIX))
}

fn unpacked_part_path(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}{}", path.display(), UNPACKED_PART_SUFFIX))
}

fn remove_if_present(path: &Path) -> Result<(), ModelManagerError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Removes the verified download once its inflated copy is the installed
/// model. The install has succeeded by then, so a download that cannot be
/// removed is only logged: the next download or delete of the model removes it.
fn discard_promoted_download(model: &ModelSpec, part: &Path) {
    if let Err(error) = remove_if_present(part) {
        tracing::warn!(
            code = "ASR-LOAD",
            model = %model.id,
            %error,
            "the download of an installed model could not be removed"
        );
    }
}

/// Best-effort cleanup after a failed install.
fn remove_temp_files(paths: &[&Path]) {
    for path in paths {
        let _ = fs::remove_file(path);
    }
}

fn label_for(model: &ModelSpec) -> String {
    if model.engine == ModelEngine::Tinyasr {
        // The languages are listed next to the label, not in it.
        return match model.languages.as_slice() {
            [] => format!("TinyASR {}", model.id),
            [code] => format!("TinyASR {}", language_name(code)),
            _ => "TinyASR Multilingual".to_owned(),
        };
    }
    match model.id.as_str() {
        "tiny" => "Tiny",
        "base" => "Base",
        "small" => "Small",
        "medium" => "Medium",
        "large-v3-turbo" => "Large v3 Turbo",
        other => other,
    }
    .to_owned()
}

/// English name of a pack language; the code itself when it is not known.
fn language_name(code: &str) -> &str {
    match code {
        "en" => "English",
        "es" => "Spanish",
        "it" => "Italian",
        "pt" => "Portuguese",
        "de" => "German",
        "fr" => "French",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fr_1_1_resolve_installed_requires_manifest_entry_and_regular_file() {
        let temp = tempfile::tempdir().unwrap();
        let manager = ModelManager::from_manifest_json(
            temp.path(),
            r#"{"base_url":"https://models.hf.co/","models":[{"id":"tiny","file":"ggml-tiny.bin","approx_bytes":1,"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}"#,
        )
        .unwrap();
        assert!(matches!(
            manager.resolve_installed("tiny"),
            Err(ModelManagerError::Io(_))
        ));
        std::fs::write(temp.path().join("ggml-tiny.bin"), b"model").unwrap();
        assert_eq!(
            manager.resolve_installed("tiny").unwrap(),
            temp.path().join("ggml-tiny.bin")
        );
        assert!(matches!(
            manager.resolve_installed("../tiny"),
            Err(ModelManagerError::UnknownModel(_))
        ));
    }
    use std::{fs, io::Cursor};

    const FIXTURE_MANIFEST: &str = r#"{
      "base_url": "https://models.hf.co/",
      "models": [
        {"id":"tiny","file":"ggml-tiny.bin","approx_bytes":4,"sha256":"03ac674216f3e15c761ee1a5e255f067953623c8b388b4459e13f978d7c846f4"}
      ]
    }"#;

    fn manager() -> (tempfile::TempDir, ModelManager) {
        let temp = tempfile::tempdir().expect("real model directory");
        let manager = ModelManager::from_manifest_json(temp.path(), FIXTURE_MANIFEST)
            .expect("fixture manifest is valid");
        (temp, manager)
    }

    #[test]
    fn model_manager_parses_manifest_and_uses_env_base_url_override() {
        let manifest = ModelManifest::from_json(FIXTURE_MANIFEST).expect("valid manifest");
        assert_eq!(manifest.models[0].id, "tiny");
        assert_eq!(
            manifest.models[0].download_url(&manifest.base_url).unwrap(),
            "https://models.hf.co/ggml-tiny.bin"
        );
        assert_eq!(
            {
                let overridden = manifest
                    .with_base_url("https://mirror.hf.co/models")
                    .unwrap();
                overridden.models[0]
                    .download_url(&overridden.base_url)
                    .unwrap()
            },
            "https://mirror.hf.co/models/ggml-tiny.bin"
        );
    }

    #[test]
    fn fr_1_2_list_models_reports_manifest_entries_and_installed_path_only_after_verified_file() {
        let (temp, manager) = manager();
        let before = manager.list_models().expect("list models");
        assert_eq!(before[0].id, "tiny");
        assert!(!before[0].installed);
        assert_eq!(before[0].path, None);

        fs::write(temp.path().join("ggml-tiny.bin"), b"1234").expect("fixture model");
        let after = manager.list_models().expect("list models");
        assert!(after[0].installed);
        assert_eq!(after[0].path, Some(temp.path().join("ggml-tiny.bin")));
    }

    #[test]
    fn fr_1_2_download_streams_to_part_emits_cumulative_progress_hashes_and_atomically_promotes() {
        let (temp, manager) = manager();
        let mut progress = Vec::new();
        manager
            .install_from_reader("tiny", Cursor::new(b"1234"), |update| progress.push(update))
            .expect("correctly hashed model installs");

        assert_eq!(
            progress.last(),
            Some(&DownloadProgress {
                id: "tiny".into(),
                received: 4,
                total: 4
            })
        );
        assert_eq!(
            fs::read(temp.path().join("ggml-tiny.bin")).unwrap(),
            b"1234"
        );
        assert!(
            !temp.path().join("ggml-tiny.bin.part").exists(),
            "part must be renamed, not retained"
        );
    }

    #[test]
    fn ec_1_2_checksum_mismatch_removes_part_and_never_promotes_corrupt_model() {
        let (temp, manager) = manager();
        let error = manager
            .install_from_reader("tiny", Cursor::new(b"bad!"), |_| {})
            .expect_err("corrupt bytes must be rejected");
        assert!(matches!(error, ModelManagerError::ChecksumMismatch { .. }));
        assert!(!temp.path().join("ggml-tiny.bin.part").exists());
        assert!(!temp.path().join("ggml-tiny.bin").exists());
    }

    fn chunks(
        parts: &[&'static [u8]],
    ) -> impl futures_util::Stream<Item = Result<&'static [u8], ModelManagerError>> + Unpin {
        futures_util::stream::iter(parts.iter().map(|part| Ok(*part)).collect::<Vec<_>>())
    }

    #[tokio::test]
    async fn fr_1_2_streamed_download_reports_progress_and_promotes_the_model() {
        let (temp, manager) = manager();
        let mut progress = Vec::new();
        manager
            .install_from_stream(
                "tiny",
                chunks(&[b"12", b"34"]),
                None,
                STALL_TIMEOUT,
                |update| progress.push((update.received, update.total)),
            )
            .await
            .expect("verified model installs");
        assert_eq!(progress, [(2, 4), (4, 4)]);
        assert_eq!(
            fs::read(temp.path().join("ggml-tiny.bin")).unwrap(),
            b"1234"
        );
        assert!(!temp.path().join("ggml-tiny.bin.part").exists());
    }

    #[tokio::test]
    async fn ec_1_2_a_stalled_download_fails_and_removes_the_part() {
        let (temp, manager) = manager();
        let stalled = chunks(&[b"12"]).chain(futures_util::stream::pending());
        let stall = std::time::Duration::from_millis(50);
        let install = manager.install_from_stream("tiny", stalled, None, stall, |_| {});
        let error = tokio::time::timeout(std::time::Duration::from_secs(5), install)
            .await
            .expect("a stalled server must not block forever")
            .unwrap_err();
        assert!(
            matches!(error, ModelManagerError::Io(error) if error.kind() == io::ErrorKind::TimedOut)
        );
        assert!(!temp.path().join("ggml-tiny.bin.part").exists());
    }

    #[tokio::test]
    async fn ec_1_2_an_oversized_download_stops_at_the_limit() {
        let (temp, manager) = manager();
        let mut received = 0;
        let endless = futures_util::stream::repeat_with(|| Ok([0_u8; 64]));
        let error = manager
            .install_from_stream("tiny", endless, None, STALL_TIMEOUT, |update| {
                received = update.received
            })
            .await
            .unwrap_err();
        assert!(matches!(error, ModelManagerError::Io(_)), "{error}");
        assert_eq!(received, 0, "nothing beyond the limit is accepted");
        assert!(!temp.path().join("ggml-tiny.bin.part").exists());
    }

    #[test]
    fn ec_1_2_an_upper_case_manifest_checksum_matches() {
        let temp = tempfile::tempdir().unwrap();
        let json = FIXTURE_MANIFEST.replace(
            "03ac674216f3e15c761ee1a5e255f067953623c8b388b4459e13f978d7c846f4",
            "03AC674216F3E15C761EE1A5E255F067953623C8B388B4459E13F978D7C846F4",
        );
        ModelManager::from_manifest_json(temp.path(), &json)
            .unwrap()
            .install_from_reader("tiny", Cursor::new(b"1234"), |_| {})
            .expect("hexadecimal digits have no case");
    }

    #[test]
    fn ec_1_2_unknown_or_unsafe_model_id_cannot_escape_models_directory() {
        let (temp, manager) = manager();
        assert!(matches!(
            manager.install_from_reader("../tiny", Cursor::new(b"1234"), |_| {}),
            Err(ModelManagerError::UnknownModel(_))
        ));
        assert!(!temp.path().parent().unwrap().join("ggml-tiny.bin").exists());
    }

    #[cfg(unix)]
    #[test]
    fn ec_1_2_existing_part_symlink_is_rejected_without_truncating_its_target() {
        use std::os::unix::fs::symlink;

        let (temp, manager) = manager();
        let victim = temp.path().join("victim.bin");
        fs::write(&victim, b"do not overwrite").unwrap();
        symlink(&victim, temp.path().join("ggml-tiny.bin.part")).unwrap();

        let error = manager
            .install_from_reader("tiny", Cursor::new(b"1234"), |_| {})
            .expect_err("a .part symlink must never be opened for truncation");
        assert!(matches!(error, ModelManagerError::UnsafePartPath(_)));
        assert_eq!(fs::read(victim).unwrap(), b"do not overwrite");
    }

    #[test]
    fn manifest_requires_https_base_url_without_credentials_or_query() {
        for base_url in [
            "http://models.hf.co/",
            "https://user:password@models.hf.co/",
            "https://models.hf.co/?redirect=https://other.example/",
        ] {
            let invalid = FIXTURE_MANIFEST.replace("https://models.hf.co/", base_url);
            assert!(
                matches!(
                    ModelManifest::from_json(&invalid),
                    Err(ModelManagerError::InvalidManifest(_))
                ),
                "must reject {base_url}"
            );
        }
    }

    #[test]
    fn fr_1_2_delete_removes_model_and_stale_part_but_rejects_unknown_id() {
        let (temp, manager) = manager();
        fs::write(temp.path().join("ggml-tiny.bin"), b"1234").unwrap();
        fs::write(temp.path().join("ggml-tiny.bin.part"), b"partial").unwrap();
        manager.delete("tiny").expect("known model deletes");
        assert!(!temp.path().join("ggml-tiny.bin").exists());
        assert!(!temp.path().join("ggml-tiny.bin.part").exists());
        assert!(matches!(
            manager.delete("other"),
            Err(ModelManagerError::UnknownModel(_))
        ));
    }

    #[test]
    fn ec_1_3_cancel_cleanup_removes_only_partial_download_and_keeps_installed_model() {
        let (temp, manager) = manager();
        let installed = temp.path().join("ggml-tiny.bin");
        let partial = temp.path().join("ggml-tiny.bin.part");
        fs::write(&installed, b"verified").unwrap();
        fs::write(&partial, b"incomplete").unwrap();

        manager
            .remove_partial("tiny")
            .expect("cancelling a download must remove the .part file");

        assert_eq!(fs::read(installed).unwrap(), b"verified");
        assert!(
            !partial.exists(),
            "cancellation cleanup must not retain a corrupt partial file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn ec_1_3_preexisting_partial_symlink_is_never_followed_or_truncated() {
        use std::os::unix::fs::symlink;

        let (temp, manager) = manager();
        let victim = temp.path().join("private-data");
        fs::write(&victim, b"do not alter").unwrap();
        symlink(&victim, temp.path().join("ggml-tiny.bin.part")).unwrap();

        let error = manager
            .install_from_reader("tiny", Cursor::new(b"1234"), |_| {})
            .expect_err("an attacker-controlled partial symlink must not be opened");
        assert!(matches!(error, ModelManagerError::UnsafePartPath(_)));
        assert_eq!(fs::read(victim).unwrap(), b"do not alter");
    }

    #[cfg(unix)]
    #[test]
    fn ec_1_3_final_promotion_replaces_destination_symlink_without_touching_its_target() {
        use std::os::unix::fs::symlink;

        let (temp, manager) = manager();
        let victim = temp.path().join("private-data");
        let destination = temp.path().join("ggml-tiny.bin");
        fs::write(&victim, b"do not alter").unwrap();
        symlink(&victim, &destination).unwrap();

        manager
            .install_from_reader("tiny", Cursor::new(b"1234"), |_| {})
            .expect("promotion must replace a destination symlink itself");
        assert_eq!(fs::read(&victim).unwrap(), b"do not alter");
        assert_eq!(fs::read(destination).unwrap(), b"1234");
    }

    #[test]
    fn ec_1_3_manifest_rejects_duplicate_ids_and_filenames() {
        for duplicate in [
            r#"{"base_url":"https://models.hf.co/","models":[
                {"id":"tiny","file":"ggml-tiny.bin","approx_bytes":4,"sha256":"03ac674216f3e15c761ee1a5e255f067953623c8b388b4459e13f978d7c846f4"},
                {"id":"tiny","file":"ggml-other.bin","approx_bytes":4,"sha256":"03ac674216f3e15c761ee1a5e255f067953623c8b388b4459e13f978d7c846f4"}
            ]}"#,
            r#"{"base_url":"https://models.hf.co/","models":[
                {"id":"tiny","file":"ggml-tiny.bin","approx_bytes":4,"sha256":"03ac674216f3e15c761ee1a5e255f067953623c8b388b4459e13f978d7c846f4"},
                {"id":"base","file":"ggml-tiny.bin","approx_bytes":4,"sha256":"03ac674216f3e15c761ee1a5e255f067953623c8b388b4459e13f978d7c846f4"}
            ]}"#,
        ] {
            assert!(matches!(
                ModelManifest::from_json(duplicate),
                Err(ModelManagerError::InvalidManifest(_))
            ));
        }
    }

    #[test]
    fn ec_1_3_manifest_and_override_require_https_base_urls() {
        let insecure = FIXTURE_MANIFEST.replace("https://models.hf.co/", "http://models.hf.co/");
        assert!(matches!(
            ModelManifest::from_json(&insecure),
            Err(ModelManagerError::InvalidManifest(_))
        ));
        assert!(matches!(
            ModelManifest::from_json(FIXTURE_MANIFEST)
                .unwrap()
                .with_base_url("http://models.hf.co/"),
            Err(ModelManagerError::InvalidManifest(_))
        ));
    }

    #[test]
    #[ignore = "requires an explicitly supplied local model; never downloads a model"]
    fn opt_in_real_model_path_is_a_regular_file() {
        let path = std::env::var_os("WHISPERSPREE_TEST_MODEL")
            .expect("set WHISPERSPREE_TEST_MODEL=/path/to/ggml-tiny.bin");
        assert!(std::path::Path::new(&path).is_file());
    }

    // -----------------------------------------------------------------------
    // tinyasr model packs (T3.19).
    //
    // Manifest contract these tests fix. Every entry keeps `id`, `file`,
    // `approx_bytes`, `sha256` and may add:
    //   engine           "whisper" (default) | "tinyasr" | "vad"
    //   base_url         replaces the manifest `base_url` for this entry
    //   gzip             the server file is `<file>.gz`; `approx_bytes` and
    //                    `sha256` then describe those downloaded bytes
    //   unpacked_bytes   exact size after inflating (the hard inflate cap)
    //   unpacked_sha256  SHA-256 after inflating
    //   languages        language codes of a tinyasr pack
    //   requires         ids of entries that must be installed as well
    // `file` is always the name on disk: `ggml-*.bin`, `*.tzf` or
    // `silero_vad.onnx`, a bare file name.
    // Temp files: the download is `<file>.part` as before, the inflated copy
    // is `<file>.unpacked.part`.
    // -----------------------------------------------------------------------

    use serde_json::{json, Value};

    const INFLATE_PART_SUFFIX: &str = ".unpacked.part";
    const WHISPER_TINY_SHA: &str =
        "03ac674216f3e15c761ee1a5e255f067953623c8b388b4459e13f978d7c846f4";

    fn sha256_hex(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0_u32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    /// A gzip member around a raw deflate stream (RFC 1952).
    fn gzip_frame(deflate: Vec<u8>, crc: u32, plain_len: u32) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        out.extend(deflate);
        out.extend(crc.to_le_bytes());
        out.extend(plain_len.to_le_bytes());
        out
    }

    /// Valid gzip of `plain` made of stored deflate blocks, so the tests need
    /// no compression library of their own.
    fn gzip_stored(plain: &[u8]) -> Vec<u8> {
        let mut deflate = Vec::new();
        let blocks: Vec<&[u8]> = plain.chunks(65_535).collect();
        for (index, block) in blocks.iter().enumerate() {
            deflate.push(u8::from(index + 1 == blocks.len()));
            let len = block.len() as u16;
            deflate.extend(len.to_le_bytes());
            deflate.extend((!len).to_le_bytes());
            deflate.extend_from_slice(block);
        }
        gzip_frame(deflate, crc32(plain), plain.len() as u32)
    }

    /// One fixed-Huffman deflate block that inflates to `1 + 258 * matches`
    /// zero bytes: a literal 0, then `matches` copies of length 258 at
    /// distance 1 (13 bits each).
    fn deflate_zeros(matches: usize) -> Vec<u8> {
        let mut deflate = Vec::new();
        let (mut current, mut used) = (0_u8, 0_u8);
        let mut push = |code: u16, bits: u8, msb_first: bool| {
            for index in 0..bits {
                let shift = if msb_first { bits - 1 - index } else { index };
                current |= (((code >> shift) & 1) as u8) << used;
                used += 1;
                if used == 8 {
                    deflate.push(current);
                    current = 0;
                    used = 0;
                }
            }
        };
        push(1, 1, false); // BFINAL
        push(1, 2, false); // BTYPE = fixed Huffman
        push(0b0011_0000, 8, true); // literal 0
        for _ in 0..matches {
            push(0b1100_0101, 8, true); // length 258
            push(0, 5, true); // distance 1
        }
        push(0, 7, true); // end of block
        push(0, 7, false); // pad to a whole byte
        deflate
    }

    /// Valid, highly compressed gzip of zero bytes, with its plain bytes.
    fn gzip_zeros(matches: usize) -> (Vec<u8>, Vec<u8>) {
        let plain = vec![0_u8; 1 + 258 * matches];
        let gzip = gzip_frame(deflate_zeros(matches), crc32(&plain), plain.len() as u32);
        (gzip, plain)
    }

    /// A gzip entry whose compressed size and checksum match `served`.
    fn gzip_entry(
        id: &str,
        file: &str,
        engine: &str,
        served: &[u8],
        unpacked_bytes: usize,
        unpacked_sha256: &str,
    ) -> Value {
        json!({
            "id": id,
            "file": file,
            "engine": engine,
            "gzip": true,
            "approx_bytes": served.len(),
            "sha256": sha256_hex(served),
            "unpacked_bytes": unpacked_bytes,
            "unpacked_sha256": unpacked_sha256,
        })
    }

    fn manifest_of(models: Vec<Value>) -> String {
        json!({ "base_url": "https://models.hf.co/", "models": models }).to_string()
    }

    /// A manager with the single gzip pack `pack` -> `pack.tzf` and the VAD
    /// entry every pack requires, which these tests never install.
    fn pack_manager(
        served: &[u8],
        unpacked_bytes: usize,
        unpacked_sha256: &str,
    ) -> (tempfile::TempDir, ModelManager) {
        let mut entry = gzip_entry(
            "pack",
            "pack.tzf",
            "tinyasr",
            served,
            unpacked_bytes,
            unpacked_sha256,
        );
        entry["languages"] = json!(["en"]);
        entry["requires"] = json!(["vad"]);
        let temp = tempfile::tempdir().expect("real model directory");
        let models = manifest_of(vec![entry, vad_entry()]);
        let manager = ModelManager::from_manifest_json(temp.path(), &models)
            .expect("a gzip tinyasr entry named *.tzf must be a valid manifest entry");
        (temp, manager)
    }

    /// Pack `pack` (needs `vad`), the VAD entry and one whisper model.
    fn pack_vad_whisper_manifest() -> String {
        let mut pack = gzip_entry(
            "pack",
            "pack.tzf",
            "tinyasr",
            b"gz",
            4,
            &sha256_hex(b"pack"),
        );
        pack["languages"] = json!(["en", "es"]);
        pack["requires"] = json!(["vad"]);
        let vad = gzip_entry(
            "vad",
            "silero_vad.onnx",
            "vad",
            b"gz",
            3,
            &sha256_hex(b"vad"),
        );
        let whisper = json!({
            "id": "tiny", "file": "ggml-tiny.bin", "approx_bytes": 4, "sha256": WHISPER_TINY_SHA
        });
        manifest_of(vec![whisper, pack, vad])
    }

    fn pack_vad_whisper_manager() -> (tempfile::TempDir, ModelManager) {
        let temp = tempfile::tempdir().expect("real model directory");
        let manager = ModelManager::from_manifest_json(temp.path(), &pack_vad_whisper_manifest())
            .expect("a manifest with a pack, its VAD and a whisper model must be valid");
        (temp, manager)
    }

    fn owned_chunks(
        bytes: &[u8],
    ) -> impl futures_util::Stream<Item = Result<Vec<u8>, ModelManagerError>> + Unpin {
        futures_util::stream::iter(
            bytes
                .chunks(4096)
                .map(|chunk| Ok(chunk.to_vec()))
                .collect::<Vec<_>>(),
        )
    }

    async fn install_pack(manager: &ModelManager, served: &[u8]) -> Result<(), ModelManagerError> {
        manager
            .install_from_stream("pack", owned_chunks(served), None, STALL_TIMEOUT, |_| {})
            .await
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn manifest_accepts_tinyasr_and_vad_entries_and_rejects_other_file_names() {
        let valid = pack_vad_whisper_manifest();
        let manifest = ModelManifest::from_json(&valid)
            .expect("engine tinyasr with *.tzf and engine vad with silero_vad.onnx must validate");
        let files: Vec<&str> = manifest
            .models
            .iter()
            .map(|model| model.file.as_str())
            .collect();
        assert_eq!(files, ["ggml-tiny.bin", "pack.tzf", "silero_vad.onnx"]);

        // Entries without any of the new fields are whisper models, as before.
        ModelManifest::from_json(FIXTURE_MANIFEST).expect("a whisper-only manifest still parses");

        for bad in [
            "../pack.tzf",
            "sub/pack.tzf",
            "sub\\\\pack.tzf",
            "/abs/pack.tzf",
            "C:\\\\pack.tzf",
            "..",
            ".tzf/..",
            "pack.tzf.gz",
            "pack.tzf.exe",
            "pack.onnx",
            "silero_vad.onnx.gz",
            "pack.bin",
            "pack",
        ] {
            let invalid = valid.replace("\"pack.tzf\"", &format!("\"{bad}\""));
            assert_ne!(
                invalid, valid,
                "the fixture must contain the pack file name"
            );
            assert!(
                matches!(
                    ModelManifest::from_json(&invalid),
                    Err(ModelManagerError::InvalidManifest(_))
                ),
                "file name {bad} must be rejected"
            );
        }

        let unknown_engine = valid.replace("\"tinyasr\"", "\"other\"");
        assert!(
            matches!(
                ModelManifest::from_json(&unknown_engine),
                Err(ModelManagerError::InvalidManifest(_))
            ),
            "an engine that is not whisper, tinyasr or vad must be rejected"
        );
    }

    #[test]
    fn a_gzip_entry_must_announce_its_unpacked_size_and_checksum() {
        let complete = pack_requiring("pack", &["vad"]);
        let manifest_of = |entry: Value| manifest_of(vec![entry, vad_entry()]);
        ModelManifest::from_json(&manifest_of(complete.clone()))
            .expect("the complete gzip entry is valid");

        let mut no_size = complete.clone();
        no_size.as_object_mut().unwrap().remove("unpacked_bytes");
        let mut zero_size = complete.clone();
        zero_size["unpacked_bytes"] = json!(0);
        let mut no_checksum = complete.clone();
        no_checksum
            .as_object_mut()
            .unwrap()
            .remove("unpacked_sha256");
        let mut short_checksum = complete.clone();
        short_checksum["unpacked_sha256"] = json!("abc123");
        for (reason, entry) in [
            ("no unpacked_bytes", no_size),
            ("unpacked_bytes of 0", zero_size),
            ("no unpacked_sha256", no_checksum),
            ("unpacked_sha256 that is not 64 hex digits", short_checksum),
        ] {
            assert!(
                matches!(
                    ModelManifest::from_json(&manifest_of(entry)),
                    Err(ModelManagerError::InvalidManifest(_))
                ),
                "a gzip entry with {reason} must be rejected"
            );
        }
    }

    #[test]
    fn a_requirement_must_name_an_entry_of_the_manifest() {
        let dangling = pack_vad_whisper_manifest().replace("[\"vad\"]", "[\"missing\"]");
        assert!(matches!(
            ModelManifest::from_json(&dangling),
            Err(ModelManagerError::InvalidManifest(_))
        ));
    }

    #[test]
    fn embedded_manifest_has_the_pinned_tinyasr_pack() {
        const REVISION: &str = "0b8ad96c026b90e3d47e20fa2b3d7b0c87a68239";
        let raw: Value = serde_json::from_str(EMBEDDED_MANIFEST).expect("embedded manifest JSON");
        let entries = raw["models"].as_array().expect("models array");
        let by_file = |file: &str| {
            entries
                .iter()
                .find(|entry| entry["file"] == file)
                .unwrap_or_else(|| panic!("the embedded manifest must have an entry for {file}"))
        };

        let pack = by_file("en-es-it-pt.tzf");
        let vad = by_file("silero_vad.onnx");
        assert_eq!(pack["engine"], "tinyasr");
        assert_eq!(pack["gzip"], true);
        assert_eq!(pack["approx_bytes"], 32_201_841);
        assert_eq!(
            pack["sha256"],
            "7f2dcfcf16abd076769291aff538afa48ae08697c1ec69b90c7b9896f28b2e20"
        );
        assert_eq!(pack["unpacked_bytes"], 36_923_569);
        assert_eq!(
            pack["unpacked_sha256"],
            "93d31b5893148bc52012611ad0075fd84d1b51eee5b32bac8fca39fa1c8afdf3"
        );
        assert_eq!(pack["languages"], json!(["en", "es", "it", "pt"]));
        assert_eq!(pack["requires"], json!([vad["id"]]));

        assert_eq!(vad["engine"], "vad");
        assert_eq!(vad["gzip"], true);
        assert_eq!(vad["approx_bytes"], 1_936_861);
        assert_eq!(
            vad["sha256"],
            "4f4fd094f7d05a852d037c5c190c91fd2c0b87047f4f788da63ad7322e7fbc13"
        );
        assert_eq!(vad["unpacked_bytes"], 2_204_103);
        assert_eq!(
            vad["unpacked_sha256"],
            "f6f4407b41e05e277e7f5cfd9b9ae957b1dfe763c6076a934734c0b448e09b31"
        );

        for entry in [pack, vad] {
            let base_url = entry["base_url"]
                .as_str()
                .expect("tinyasr files have their own base_url");
            assert!(
                base_url.contains(REVISION),
                "{base_url} must pin the revision"
            );
            assert!(
                !base_url.contains("/main/"),
                "{base_url} must not follow main"
            );
        }

        let manifest = ModelManifest::embedded().expect("the embedded manifest validates");
        let url_of = |file: &str| {
            manifest
                .models
                .iter()
                .find(|model| model.file == file)
                .unwrap()
                .download_url(&manifest.base_url)
                .unwrap()
        };
        let models =
            format!("https://huggingface.co/TelegramMessenger/TinyASR/resolve/{REVISION}/models");
        assert_eq!(
            url_of("en-es-it-pt.tzf"),
            format!("{models}/en-es-it-pt.tzf.gz")
        );
        assert_eq!(
            url_of("silero_vad.onnx"),
            format!("{models}/silero_vad.onnx.gz")
        );
        // The five whisper models are untouched.
        assert_eq!(
            url_of("ggml-tiny.bin"),
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.bin"
        );
        for id in ["tiny", "base", "small", "medium", "large-v3-turbo"] {
            assert!(
                manifest.models.iter().any(|model| model.id == id),
                "whisper model {id} must stay in the manifest"
            );
        }
    }

    #[test]
    fn an_entry_base_url_is_honoured_and_held_to_the_same_rules() {
        let own_base = |base_url: &str| {
            let mut pack = gzip_entry(
                "pack",
                "pack.tzf",
                "tinyasr",
                b"gz",
                4,
                &sha256_hex(b"pack"),
            );
            pack["base_url"] = json!(base_url);
            pack["requires"] = json!(["vad"]);
            let whisper = json!({
                "id": "tiny", "file": "ggml-tiny.bin", "approx_bytes": 4, "sha256": WHISPER_TINY_SHA
            });
            manifest_of(vec![whisper, pack, vad_entry()])
        };

        let manifest = ModelManifest::from_json(&own_base("https://packs.hf.co/rev/models"))
            .expect("an HTTPS per-entry base_url is valid");
        let url_of = |id: &str| {
            manifest
                .models
                .iter()
                .find(|model| model.id == id)
                .unwrap()
                .download_url(&manifest.base_url)
                .unwrap()
        };
        assert_eq!(
            url_of("pack"),
            "https://packs.hf.co/rev/models/pack.tzf.gz",
            "the entry's own base_url wins and a gzip entry is fetched as <file>.gz"
        );
        assert_eq!(
            url_of("tiny"),
            "https://models.hf.co/ggml-tiny.bin",
            "entries without base_url keep the manifest base_url"
        );

        for unsafe_base in [
            "http://packs.hf.co/",
            "https://user:password@packs.hf.co/",
            "https://packs.hf.co/?redirect=https://other.example/",
            "not a url",
        ] {
            assert!(
                matches!(
                    ModelManifest::from_json(&own_base(unsafe_base)),
                    Err(ModelManagerError::InvalidManifest(_))
                ),
                "per-entry base_url {unsafe_base} must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn fr_1_2_a_gzip_model_is_verified_inflated_and_promoted() {
        let text: Vec<u8> = (0..150_000_u32).map(|index| (index % 251) as u8).collect();
        let (zeros_gzip, zeros) = gzip_zeros(400);
        for (served, plain) in [(gzip_stored(&text), text), (zeros_gzip, zeros)] {
            let (temp, manager) = pack_manager(&served, plain.len(), &sha256_hex(&plain));
            let mut last = None;
            manager
                .install_from_stream(
                    "pack",
                    owned_chunks(&served),
                    None,
                    STALL_TIMEOUT,
                    |update| last = Some(update.received),
                )
                .await
                .expect("a gzip model with matching checksums installs");

            assert_eq!(
                last,
                Some(served.len() as u64),
                "progress counts the download"
            );
            assert!(
                fs::read(temp.path().join("pack.tzf")).unwrap() == plain,
                "the installed file must hold the inflated bytes"
            );
            assert_eq!(
                files_in(temp.path()),
                ["pack.tzf"],
                "no part or temp file may remain"
            );
            fs::write(temp.path().join("silero_vad.onnx"), b"vad").unwrap();
            assert_eq!(
                manager.resolve_installed("pack").unwrap(),
                temp.path().join("pack.tzf")
            );
        }
    }

    #[tokio::test]
    async fn ec_1_2_an_inflate_larger_than_announced_is_refused() {
        const ANNOUNCED: usize = 1024;
        // Inflates to about 64 MiB from about 400 kB. The trailer is never
        // reached by an inflate that stops at the announced size.
        let bomb = gzip_frame(deflate_zeros(250_000), 0, 0);
        // The announced checksum is that of the first ANNOUNCED bytes, so
        // cutting the output off at the cap instead of refusing it would pass.
        let (temp, manager) = pack_manager(&bomb, ANNOUNCED, &sha256_hex(&[0_u8; ANNOUNCED]));

        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watcher = {
            let (done, dir) = (done.clone(), temp.path().to_path_buf());
            std::thread::spawn(move || {
                let mut most = 0_u64;
                while !done.load(std::sync::atomic::Ordering::SeqCst) {
                    let now: u64 = fs::read_dir(&dir)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .filter_map(|entry| entry.metadata().ok())
                        .map(|metadata| metadata.len())
                        .sum();
                    most = most.max(now);
                }
                most
            })
        };
        let result = install_pack(&manager, &bomb).await;
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        let most_on_disk = watcher.join().unwrap();

        let error = result.expect_err("more inflated bytes than announced must be refused");
        assert!(
            matches!(error, ModelManagerError::Io(_)),
            "the size cap, not a checksum, must stop it: {error}"
        );
        assert_eq!(files_in(temp.path()), Vec::<String>::new());
        let allowed = (bomb.len() + ANNOUNCED + 1024 * 1024) as u64;
        assert!(
            most_on_disk <= allowed,
            "inflating must stop at the announced size, but {most_on_disk} bytes were on disk"
        );
    }

    #[tokio::test]
    async fn ec_1_2_a_wrong_unpacked_checksum_promotes_nothing() {
        let served = gzip_stored(b"tiny model bytes");
        let (temp, manager) = pack_manager(&served, 16, &sha256_hex(b"another model..."));
        let error = install_pack(&manager, &served)
            .await
            .expect_err("inflated bytes with another checksum must be refused");
        assert!(
            matches!(error, ModelManagerError::ChecksumMismatch { .. }),
            "{error}"
        );
        assert_eq!(files_in(temp.path()), Vec::<String>::new());
    }

    #[tokio::test]
    async fn ec_1_2_corrupt_gzip_promotes_nothing() {
        let plain = b"tiny model bytes";
        let valid = gzip_stored(plain);
        let truncated = valid[..valid.len() / 2].to_vec();
        let not_gzip = b"this is not a gzip stream at all".to_vec();
        for served in [truncated, not_gzip] {
            // The download itself is intact: only the content is not gzip.
            let (temp, manager) = pack_manager(&served, plain.len(), &sha256_hex(plain));
            install_pack(&manager, &served)
                .await
                .expect_err("corrupt gzip must be refused");
            assert_eq!(files_in(temp.path()), Vec::<String>::new());
            assert!(manager.resolve_installed("pack").is_err());
        }
    }

    #[tokio::test]
    async fn ec_1_2_a_wrong_compressed_checksum_is_refused_before_inflating() {
        let plain = b"tiny model bytes";
        let announced = gzip_stored(plain);
        // Not gzip: inflating it first would fail with another error.
        let served = vec![b'x'; announced.len()];
        let (temp, manager) = pack_manager(&announced, plain.len(), &sha256_hex(plain));
        let error = install_pack(&manager, &served)
            .await
            .expect_err("downloaded bytes with another checksum must be refused");
        match error {
            ModelManagerError::ChecksumMismatch {
                expected, actual, ..
            } => {
                assert_eq!(expected, sha256_hex(&announced));
                assert_eq!(actual, sha256_hex(&served));
            }
            other => panic!("the downloaded bytes must be verified before inflating: {other}"),
        }
        assert_eq!(files_in(temp.path()), Vec::<String>::new());
    }

    #[test]
    fn fr_1_2_a_pack_is_installed_only_with_its_vad() {
        let (temp, manager) = pack_vad_whisper_manager();
        let pack_path = temp.path().join("pack.tzf");
        let vad_path = temp.path().join("silero_vad.onnx");
        let pack = |manager: &ModelManager| {
            manager
                .list_models()
                .unwrap()
                .into_iter()
                .find(|model| model.id == "pack")
                .expect("the pack is listed")
        };

        fs::write(&pack_path, b"pack").unwrap();
        let alone = pack(&manager);
        assert!(!alone.installed, "a pack without its VAD is not installed");
        assert_eq!(alone.path, None);
        assert!(
            manager.resolve_installed("pack").is_err(),
            "a session must not start on a pack whose VAD is missing"
        );

        fs::write(&vad_path, b"vad").unwrap();
        let complete = pack(&manager);
        assert!(complete.installed);
        assert_eq!(complete.path, Some(pack_path.clone()));
        assert_eq!(manager.resolve_installed("pack").unwrap(), pack_path);
        assert_eq!(manager.resolve_installed("vad").unwrap(), vad_path);

        fs::remove_file(&pack_path).unwrap();
        assert!(!pack(&manager).installed, "the VAD alone is not a pack");
    }

    #[test]
    fn list_hides_vad_entries() {
        let (temp, manager) = pack_vad_whisper_manager();
        fs::write(temp.path().join("silero_vad.onnx"), b"vad").unwrap();
        let ids: Vec<String> = manager
            .list_models()
            .unwrap()
            .into_iter()
            .map(|model| model.id)
            .collect();
        assert_eq!(ids, ["tiny", "pack"], "the VAD is not a model to choose");
    }

    #[test]
    fn deleting_a_pack_keeps_the_shared_vad() {
        let (temp, manager) = pack_vad_whisper_manager();
        for (name, bytes) in [
            ("pack.tzf", &b"pack"[..]),
            ("pack.tzf.part", b"download"),
            ("silero_vad.onnx", b"vad"),
        ] {
            fs::write(temp.path().join(name), bytes).unwrap();
        }
        fs::write(
            temp.path().join(format!("pack.tzf{INFLATE_PART_SUFFIX}")),
            b"inflating",
        )
        .unwrap();

        manager.delete("pack").expect("an installed pack deletes");

        assert_eq!(
            files_in(temp.path()),
            ["silero_vad.onnx"],
            "the pack and its temp files go, the VAD shared by all packs stays"
        );
        assert_eq!(
            fs::read(temp.path().join("silero_vad.onnx")).unwrap(),
            b"vad"
        );
    }

    #[test]
    fn ec_1_3_cancel_removes_the_part_and_the_inflate_temp_file() {
        let (temp, manager) = pack_vad_whisper_manager();
        for (name, bytes) in [
            ("pack.tzf", &b"pack"[..]),
            ("pack.tzf.part", b"download"),
            ("silero_vad.onnx", b"vad"),
        ] {
            fs::write(temp.path().join(name), bytes).unwrap();
        }
        fs::write(
            temp.path().join(format!("pack.tzf{INFLATE_PART_SUFFIX}")),
            b"inflating",
        )
        .unwrap();

        manager
            .remove_partial("pack")
            .expect("cancelling removes what the download left behind");

        assert_eq!(
            files_in(temp.path()),
            ["pack.tzf", "silero_vad.onnx"],
            "only the two temp files go; verified files stay"
        );
        assert_eq!(fs::read(temp.path().join("pack.tzf")).unwrap(), b"pack");
    }

    // -----------------------------------------------------------------------
    // Characterization of what the pack implementation added on top of the
    // contract above: the download plan, the size shown for a pack, the two
    // remaining inflate refusals and two manifest rules.
    // -----------------------------------------------------------------------

    /// A tinyasr pack `id` -> `<id>.tzf` that requires `requires`.
    fn pack_requiring(id: &str, requires: &[&str]) -> Value {
        let mut pack = gzip_entry(
            id,
            &format!("{id}.tzf"),
            "tinyasr",
            b"gz",
            4,
            &sha256_hex(b"pack"),
        );
        pack["languages"] = json!(["en"]);
        pack["requires"] = json!(requires);
        pack
    }

    fn vad_entry() -> Value {
        gzip_entry(
            "vad",
            "silero_vad.onnx",
            "vad",
            b"gz",
            3,
            &sha256_hex(b"vad"),
        )
    }

    fn manager_of(models: Vec<Value>) -> (tempfile::TempDir, ModelManager) {
        let temp = tempfile::tempdir().expect("real model directory");
        let manager = ModelManager::from_manifest_json(temp.path(), &manifest_of(models))
            .expect("the fixture manifest is valid");
        (temp, manager)
    }

    #[test]
    fn fr_1_2_download_plan_fetches_a_missing_requirement_before_the_model() {
        let (temp, manager) = pack_vad_whisper_manager();
        assert_eq!(
            manager.download_plan("pack").unwrap(),
            ["vad", "pack"],
            "the VAD file comes first: a pack is unusable without it"
        );
        assert_eq!(manager.download_plan("vad").unwrap(), ["vad"]);
        assert_eq!(
            manager.download_plan("tiny").unwrap(),
            ["tiny"],
            "a whisper model requires nothing"
        );

        // A pack file without its VAD does not change what is still needed.
        fs::write(temp.path().join("pack.tzf"), b"pack").unwrap();
        assert_eq!(manager.download_plan("pack").unwrap(), ["vad", "pack"]);

        fs::write(temp.path().join("silero_vad.onnx"), b"vad").unwrap();
        assert_eq!(
            manager.download_plan("pack").unwrap(),
            ["pack"],
            "an installed requirement is not fetched again"
        );

        assert!(matches!(
            manager.download_plan("missing"),
            Err(ModelManagerError::UnknownModel(_))
        ));
    }

    #[test]
    fn fr_1_2_download_plan_follows_transitive_requirements_once_and_in_order() {
        let (temp, manager) = manager_of(vec![
            pack_requiring("top", &["middle", "vad"]),
            pack_requiring("middle", &["vad"]),
            vad_entry(),
        ]);
        assert_eq!(
            manager.download_plan("top").unwrap(),
            ["vad", "middle", "top"],
            "each requirement once, before the entry that needs it"
        );

        fs::write(temp.path().join("silero_vad.onnx"), b"vad").unwrap();
        assert_eq!(manager.download_plan("top").unwrap(), ["middle", "top"]);
        fs::write(temp.path().join("top.tzf"), b"pack").unwrap();
        assert!(
            manager.resolve_installed("top").is_err(),
            "a requirement of a requirement is still missing"
        );
        fs::write(temp.path().join("middle.tzf"), b"pack").unwrap();
        assert_eq!(
            manager.resolve_installed("top").unwrap(),
            temp.path().join("top.tzf")
        );
    }

    #[test]
    fn fr_1_2_cyclic_requirements_end_instead_of_looping() {
        let (temp, manager) = manager_of(vec![
            pack_requiring("first", &["second"]),
            pack_requiring("second", &["first", "vad"]),
            vad_entry(),
        ]);
        assert_eq!(
            manager.download_plan("first").unwrap(),
            ["vad", "second", "first"]
        );
        let plan = manager.download_plan("second").unwrap();
        assert_eq!(plan.last().map(String::as_str), Some("second"));
        let mut sorted = plan.clone();
        sorted.sort();
        assert_eq!(sorted, ["first", "second", "vad"], "each entry once");

        // Everything else that walks the requirements ends as well.
        let listed = manager.list_models().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(
            listed.iter().all(|model| model.size_bytes == 6),
            "both packs fetch each other and the VAD: {listed:?}"
        );
        assert!(manager.resolve_installed("first").is_err());
        for file in ["first.tzf", "second.tzf", "silero_vad.onnx"] {
            fs::write(temp.path().join(file), b"file").unwrap();
        }
        assert!(manager.resolve_installed("first").is_ok());
        assert!(manager.resolve_installed("second").is_ok());
        manager.remove_partial("first").unwrap();
    }

    #[test]
    fn fr_1_2_the_size_of_a_pack_includes_what_it_requires() {
        let size_of = |manager: &ModelManager, id: &str| {
            let models = manager.list_models().unwrap();
            let model = models.into_iter().find(|model| model.id == id);
            model.unwrap_or_else(|| panic!("{id} is listed")).size_bytes
        };

        let (temp, manager) = pack_vad_whisper_manager();
        assert_eq!(size_of(&manager, "pack"), 4, "2 bytes of pack + 2 of VAD");
        assert_eq!(size_of(&manager, "tiny"), 4, "a whisper model is its own");
        // It is the size of a complete download, also once a part is on disk.
        fs::write(temp.path().join("silero_vad.onnx"), b"vad").unwrap();
        assert_eq!(size_of(&manager, "pack"), 4);

        let temp = tempfile::tempdir().unwrap();
        let embedded = ModelManager::from_manifest_json(temp.path(), EMBEDDED_MANIFEST).unwrap();
        assert_eq!(
            size_of(&embedded, "en-es-it-pt"),
            34_138_702,
            "32,201,841 bytes of pack + 1,936,861 bytes of VAD"
        );
        assert_eq!(size_of(&embedded, "tiny"), 77_691_713);
    }

    #[tokio::test]
    async fn ec_1_2_an_inflate_shorter_than_announced_is_refused() {
        let plain = b"tiny model";
        let served = gzip_stored(plain);
        // The announced checksum is that of the short output, so only the
        // size can refuse it.
        let (temp, manager) = pack_manager(&served, plain.len() + 6, &sha256_hex(plain));
        let error = install_pack(&manager, &served)
            .await
            .expect_err("fewer inflated bytes than announced must be refused");
        assert!(
            matches!(&error, ModelManagerError::Io(cause) if cause.kind() == io::ErrorKind::InvalidData),
            "{error}"
        );
        assert_eq!(files_in(temp.path()), Vec::<String>::new());

        // The same rule on the reader path.
        let error = manager
            .install_from_reader("pack", Cursor::new(served), |_| {})
            .expect_err("the reader path refuses it too");
        assert!(matches!(error, ModelManagerError::Io(_)), "{error}");
        assert_eq!(files_in(temp.path()), Vec::<String>::new());
        assert!(manager.resolve_installed("pack").is_err());
    }

    #[tokio::test]
    async fn ec_1_2_bytes_after_the_gzip_member_are_refused() {
        let plain = b"tiny model bytes";
        let member = gzip_stored(plain);
        let with_garbage = [member.as_slice(), b"trailing bytes"].concat();
        let with_second_member = [member.as_slice(), member.as_slice()].concat();
        for served in [with_garbage, with_second_member] {
            // Size and checksum of the first member are exactly as announced.
            let (temp, manager) = pack_manager(&served, plain.len(), &sha256_hex(plain));
            let error = install_pack(&manager, &served)
                .await
                .expect_err("data after the gzip member must be refused");
            assert!(
                matches!(&error, ModelManagerError::Io(cause) if cause.kind() == io::ErrorKind::InvalidData),
                "{error}"
            );
            assert_eq!(files_in(temp.path()), Vec::<String>::new());
            assert!(manager.resolve_installed("pack").is_err());
        }
    }

    #[test]
    fn a_file_name_must_be_of_the_kind_its_engine_stores() {
        let entry = |engine: &str, file: &str| {
            let mut entry = gzip_entry("entry", file, engine, b"gz", 4, &sha256_hex(b"pack"));
            if engine == "tinyasr" {
                entry["languages"] = json!(["en"]);
                entry["requires"] = json!(["vad"]);
                return manifest_of(vec![entry, vad_entry()]);
            }
            manifest_of(vec![entry])
        };
        for (engine, file) in [
            ("whisper", "ggml-tiny.bin"),
            ("tinyasr", "pack.tzf"),
            ("vad", "silero_vad.onnx"),
        ] {
            ModelManifest::from_json(&entry(engine, file))
                .unwrap_or_else(|error| panic!("{engine} stores {file}: {error}"));
        }
        for (engine, file) in [
            ("whisper", "pack.tzf"),
            ("whisper", "silero_vad.onnx"),
            ("whisper", "ggml-.bin"),
            ("tinyasr", "ggml-pack.bin"),
            ("tinyasr", "silero_vad.onnx"),
            ("tinyasr", ".tzf"),
            ("vad", "pack.tzf"),
            ("vad", "ggml-vad.bin"),
            ("vad", "other_vad.onnx"),
        ] {
            assert!(
                matches!(
                    ModelManifest::from_json(&entry(engine, file)),
                    Err(ModelManagerError::InvalidManifest(_))
                ),
                "an entry of engine {engine} must not be stored as {file}"
            );
        }
    }

    #[test]
    fn an_entry_cannot_require_itself() {
        let own = manifest_of(vec![pack_requiring("pack", &["pack"]), vad_entry()]);
        assert!(matches!(
            ModelManifest::from_json(&own),
            Err(ModelManagerError::InvalidManifest(_))
        ));
        let also_own = manifest_of(vec![pack_requiring("pack", &["vad", "pack"]), vad_entry()]);
        assert!(matches!(
            ModelManifest::from_json(&also_own),
            Err(ModelManagerError::InvalidManifest(_))
        ));
        ModelManifest::from_json(&manifest_of(vec![
            pack_requiring("pack", &["vad"]),
            vad_entry(),
        ]))
        .expect("requiring another entry is valid");
    }

    // -----------------------------------------------------------------------
    // Progress of a download that fetches more than one entry. The settings
    // and onboarding screens draw one bar per download: every event must
    // carry the id that was asked for and the same `total`.
    // -----------------------------------------------------------------------

    const EMBEDDED_PACK: &str = "en-es-it-pt";
    const EMBEDDED_PACK_BYTES: u64 = 32_201_841;
    const EMBEDDED_VAD_BYTES: u64 = 1_936_861;

    /// What the server does for one entry of a plan: the Content-Length it
    /// announces (`None` when it announces none) and the bytes it sends.
    struct Served {
        content_length: Option<u64>,
        sent: u64,
    }

    impl Served {
        /// A server that sends exactly the size in the manifest.
        fn as_announced(bytes: u64) -> Self {
            Self {
                content_length: Some(bytes),
                sent: bytes,
            }
        }
    }

    /// The events `download(id, ..)` reports for the current plan of `id`:
    /// each entry's own progress, as `install_from_stream` reports it in four
    /// chunks, mapped through `overall_progress` with the bytes received
    /// before it and the manifest sizes still to come after it.
    fn reported_progress(
        manager: &ModelManager,
        id: &str,
        served: &[Served],
    ) -> Vec<DownloadProgress> {
        let plan = manager.download_plan(id).unwrap();
        assert_eq!(plan.len(), served.len(), "one server answer per entry");
        let sizes: Vec<u64> = plan
            .iter()
            .map(|entry| manager.model(entry).unwrap().approx_bytes)
            .collect();
        let mut events = Vec::new();
        let mut before = 0_u64;
        for (index, (entry, answer)) in plan.iter().zip(served).enumerate() {
            let after: u64 = sizes[index + 1..].iter().sum();
            let total = answer.content_length.unwrap_or(sizes[index]);
            for quarter in 1..=4 {
                let own = DownloadProgress {
                    id: entry.clone(),
                    received: answer.sent * quarter / 4,
                    total,
                };
                events.push(overall_progress(id, before, after, own));
            }
            before += answer.sent;
        }
        events
    }

    fn embedded_manager() -> (tempfile::TempDir, ModelManager) {
        let temp = tempfile::tempdir().expect("real model directory");
        let manager = ModelManager::from_manifest_json(temp.path(), EMBEDDED_MANIFEST)
            .expect("the embedded manifest is valid");
        (temp, manager)
    }

    fn assert_received_never_decreases(events: &[DownloadProgress]) {
        for pair in events.windows(2) {
            assert!(
                pair[0].received <= pair[1].received,
                "received went backwards: {} then {}",
                pair[0].received,
                pair[1].received
            );
        }
    }

    #[test]
    fn fr_1_2_pack_progress_with_a_missing_vad_has_one_total_of_vad_plus_pack_under_the_pack_id() {
        let (_temp, manager) = embedded_manager();
        assert_eq!(
            manager.download_plan(EMBEDDED_PACK).unwrap(),
            ["silero-vad", EMBEDDED_PACK]
        );
        let events = reported_progress(
            &manager,
            EMBEDDED_PACK,
            &[
                Served::as_announced(EMBEDDED_VAD_BYTES),
                Served::as_announced(EMBEDDED_PACK_BYTES),
            ],
        );

        let whole = EMBEDDED_VAD_BYTES + EMBEDDED_PACK_BYTES;
        assert_eq!(events.len(), 8);
        for event in &events {
            assert_eq!(
                event.id, EMBEDDED_PACK,
                "the VAD file is fetched under the id of the pack that was asked for"
            );
            assert_eq!(
                event.total, whole,
                "one total from the first event to the last: {event:?}"
            );
        }
        assert_received_never_decreases(&events);
        assert!(events[0].received > 0);
        assert_eq!(
            events[3].received, EMBEDDED_VAD_BYTES,
            "the VAD entry ends where the pack entry starts"
        );
        assert!(events[4].received > EMBEDDED_VAD_BYTES);
        assert_eq!(events[7].received, whole, "the bar ends full");
        // It is the size the model list shows for the pack.
        let listed = manager.list_models().unwrap();
        let pack = listed.iter().find(|model| model.id == EMBEDDED_PACK);
        assert_eq!(pack.map(|model| model.size_bytes), Some(whole));
    }

    #[test]
    fn fr_1_2_pack_progress_with_the_vad_installed_has_a_total_of_the_pack_only() {
        let (temp, manager) = embedded_manager();
        fs::write(temp.path().join("silero_vad.onnx"), b"vad").unwrap();
        assert_eq!(
            manager.download_plan(EMBEDDED_PACK).unwrap(),
            [EMBEDDED_PACK]
        );
        let events = reported_progress(
            &manager,
            EMBEDDED_PACK,
            &[Served::as_announced(EMBEDDED_PACK_BYTES)],
        );

        assert_eq!(events.len(), 4);
        for event in &events {
            assert_eq!(event.id, EMBEDDED_PACK);
            assert_eq!(
                event.total, EMBEDDED_PACK_BYTES,
                "an installed VAD file is not counted again: {event:?}"
            );
        }
        assert_received_never_decreases(&events);
        assert_eq!(events[3].received, EMBEDDED_PACK_BYTES);
    }

    #[test]
    fn fr_1_2_a_server_without_content_length_is_reported_with_the_manifest_sizes() {
        let (_temp, manager) = embedded_manager();
        let silent = |bytes: u64| Served {
            content_length: None,
            sent: bytes,
        };
        let events = reported_progress(
            &manager,
            EMBEDDED_PACK,
            &[silent(EMBEDDED_VAD_BYTES), silent(EMBEDDED_PACK_BYTES)],
        );
        let whole = EMBEDDED_VAD_BYTES + EMBEDDED_PACK_BYTES;
        assert!(events.iter().all(|event| event.total == whole));
        assert_eq!(events[7].received, whole);
    }

    /// Known caveat, pinned as it is: `total` trusts the Content-Length of the
    /// entry in flight and the manifest for the entries still to come. When a
    /// server announces another size than the manifest for a later entry, the
    /// total changes once, at the moment that entry starts.
    #[test]
    fn fr_1_2_known_caveat_a_content_length_unlike_the_manifest_moves_the_total_when_its_entry_starts(
    ) {
        let (_temp, manager) = embedded_manager();
        // Within the +10 % the stream limit accepts.
        let larger_pack = EMBEDDED_PACK_BYTES + 1_000;
        let events = reported_progress(
            &manager,
            EMBEDDED_PACK,
            &[
                Served::as_announced(EMBEDDED_VAD_BYTES),
                Served::as_announced(larger_pack),
            ],
        );
        let (vad_events, pack_events) = events.split_at(4);
        assert!(
            vad_events
                .iter()
                .all(|event| event.total == EMBEDDED_VAD_BYTES + EMBEDDED_PACK_BYTES),
            "while the VAD file arrives the pack is counted at its manifest size"
        );
        assert!(
            pack_events
                .iter()
                .all(|event| event.total == EMBEDDED_VAD_BYTES + larger_pack),
            "from the pack's first event on its Content-Length is used"
        );
        assert_received_never_decreases(&events);
        assert_eq!(
            events[7].received,
            EMBEDDED_VAD_BYTES + larger_pack,
            "the bar still ends full"
        );

        // A first entry that differs moves the total from the first event on,
        // away from the size the model list shows, and then keeps it.
        let larger_vad = EMBEDDED_VAD_BYTES + 100;
        let events = reported_progress(
            &manager,
            EMBEDDED_PACK,
            &[
                Served::as_announced(larger_vad),
                Served::as_announced(EMBEDDED_PACK_BYTES),
            ],
        );
        assert!(events
            .iter()
            .all(|event| event.total == larger_vad + EMBEDDED_PACK_BYTES));
        assert_eq!(events[7].received, larger_vad + EMBEDDED_PACK_BYTES);
    }

    #[test]
    fn fr_1_2_overall_progress_saturates_instead_of_overflowing() {
        let own = DownloadProgress {
            id: "vad".into(),
            received: 2,
            total: u64::MAX,
        };
        assert_eq!(
            overall_progress("pack", u64::MAX, 5, own),
            DownloadProgress {
                id: "pack".into(),
                received: u64::MAX,
                total: u64::MAX,
            }
        );
    }

    // -----------------------------------------------------------------------
    // Review round: manifest rules, leftovers, hosts and error texts.
    // -----------------------------------------------------------------------

    #[test]
    fn a_download_that_cannot_be_removed_after_promotion_is_not_a_failure() {
        // No portable way makes the removal fail inside a whole install (the
        // rename next to it would fail too), so the step is driven directly: a
        // directory in the place of the download cannot be unlinked as a file.
        let (temp, manager) = pack_vad_whisper_manager();
        let part = temp.path().join("pack.tzf.part");
        fs::create_dir(&part).unwrap();
        discard_promoted_download(manager.model("pack").unwrap(), &part);
        assert!(part.is_dir(), "the leftover stays and nothing panicked");

        // The usual case: the download is gone, and a missing one is fine.
        fs::remove_dir(&part).unwrap();
        fs::write(&part, b"download").unwrap();
        discard_promoted_download(manager.model("pack").unwrap(), &part);
        discard_promoted_download(manager.model("pack").unwrap(), &part);
        assert_eq!(files_in(temp.path()), Vec::<String>::new());
    }

    #[test]
    fn the_base_url_override_is_honoured_in_debug_builds_only() {
        let requested = || Some("https://huggingface.co/mirror/".to_owned());
        assert_eq!(base_url_override(true, requested()), requested());
        assert_eq!(base_url_override(false, requested()), None);
        assert_eq!(base_url_override(true, Some("  ".into())), None);
        assert_eq!(base_url_override(true, None), None);
    }

    #[test]
    fn a_tinyasr_entry_must_require_a_vad_entry() {
        let invalid = |models: Vec<Value>, reason: &str| {
            assert!(
                matches!(
                    ModelManifest::from_json(&manifest_of(models)),
                    Err(ModelManagerError::InvalidManifest(_))
                ),
                "{reason}"
            );
        };
        invalid(
            vec![pack_requiring("pack", &[]), vad_entry()],
            "a pack that requires nothing would fail only when a session starts",
        );
        let whisper = json!({
            "id": "tiny", "file": "ggml-tiny.bin", "approx_bytes": 4, "sha256": WHISPER_TINY_SHA
        });
        invalid(
            vec![pack_requiring("pack", &["tiny"]), whisper, vad_entry()],
            "a requirement that is not a VAD entry does not count",
        );

        // Directly or through another entry, each is fine.
        ModelManifest::from_json(&manifest_of(vec![
            pack_requiring("top", &["middle"]),
            pack_requiring("middle", &["vad"]),
            vad_entry(),
        ]))
        .expect("a VAD required through another entry counts");
        ModelManifest::embedded().expect("the embedded manifest still validates");
    }

    #[test]
    fn ec_1_3_an_inflate_that_is_cancelled_or_refused_leaves_no_temp_file() {
        let temp = tempfile::tempdir().unwrap();
        let part = temp.path().join("pack.tzf.part");
        let unpacked = temp.path().join(format!("pack.tzf{INFLATE_PART_SUFFIX}"));
        fs::write(&part, gzip_stored(b"tiny model bytes")).unwrap();

        // The cancel arrived before the inflate got to its output file.
        let cancelled = inflate(&part, &unpacked, 16, &AtomicBool::new(true))
            .expect_err("a cancelled inflate must stop");
        assert!(matches!(cancelled, ModelManagerError::Io(_)), "{cancelled}");
        assert_eq!(files_in(temp.path()), ["pack.tzf.part"]);

        // A refused one cleans up after itself as well.
        inflate(&part, &unpacked, 4, &AtomicBool::new(false))
            .expect_err("more bytes than announced must be refused");
        assert_eq!(files_in(temp.path()), ["pack.tzf.part"]);

        inflate(&part, &unpacked, 16, &AtomicBool::new(false)).expect("the intact part inflates");
        assert_eq!(fs::read(&unpacked).unwrap(), b"tiny model bytes");
    }

    #[test]
    fn a_base_url_outside_the_model_hosts_is_refused_when_the_manifest_loads() {
        let whisper = |base_url: Option<&str>| {
            let mut entry = json!({
                "id": "tiny", "file": "ggml-tiny.bin", "approx_bytes": 4, "sha256": WHISPER_TINY_SHA
            });
            if let Some(base_url) = base_url {
                entry["base_url"] = json!(base_url);
            }
            entry
        };
        let manifest = |base_url: &str, entry: Value| {
            ModelManifest::from_json(
                &json!({ "base_url": base_url, "models": [entry] }).to_string(),
            )
        };

        for allowed in [
            "https://huggingface.co/org/repo/resolve/main/",
            "https://cdn-lfs.huggingface.co/",
            "https://us.aws.cdn.hf.co/",
        ] {
            manifest(allowed, whisper(None)).expect(allowed);
            manifest("https://huggingface.co/", whisper(Some(allowed))).expect(allowed);
        }
        for elsewhere in [
            "https://models.example.invalid/",
            "https://huggingface.co.example.invalid/",
            "https://evilhf.co/",
            "https://127.0.0.1/",
        ] {
            assert!(
                matches!(
                    manifest(elsewhere, whisper(None)),
                    Err(ModelManagerError::InvalidManifest(_))
                ),
                "manifest base_url {elsewhere}"
            );
            assert!(
                matches!(
                    manifest("https://huggingface.co/", whisper(Some(elsewhere))),
                    Err(ModelManagerError::InvalidManifest(_))
                ),
                "entry base_url {elsewhere}"
            );
            let valid = manifest("https://huggingface.co/", whisper(None)).unwrap();
            assert!(
                matches!(
                    valid.with_base_url(elsewhere),
                    Err(ModelManagerError::InvalidManifest(_))
                ),
                "override {elsewhere}"
            );
        }
    }

    /// A manifest that skipped validation must still not reach another host.
    #[tokio::test]
    async fn a_download_from_a_host_outside_the_model_hosts_is_refused_before_any_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (connected, was_connected) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if listener.accept().await.is_ok() {
                let _ = connected.send(());
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let mut manifest = ModelManifest::from_json(FIXTURE_MANIFEST).unwrap();
        manifest.base_url = format!("https://{address}/models/");
        let manager = ModelManager {
            models_dir: temp.path().to_path_buf(),
            manifest,
        };

        let error = manager
            .download("tiny", |_| {})
            .await
            .expect_err("a host that is not a model host must be refused");
        assert!(matches!(error, ModelManagerError::Network(_)), "{error}");
        let reached = tokio::time::timeout(Duration::from_millis(300), was_connected).await;
        assert!(reached.is_err(), "a connection was made");
        assert_eq!(files_in(temp.path()), Vec::<String>::new());
    }

    /// The text of an error is logged and sent over IPC; the request failure
    /// with its URL is covered in `ipc/commands.rs`.
    #[test]
    fn p3_an_unsafe_part_path_error_does_not_name_the_path() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().to_string_lossy().into_owned();
        let part = temp.path().join("ggml-tiny.bin.part");
        fs::create_dir(&part).unwrap();
        let manager = ModelManager::from_manifest_json(temp.path(), FIXTURE_MANIFEST).unwrap();
        let error = manager
            .install_from_reader("tiny", Cursor::new(b"1234".to_vec()), |_| {})
            .expect_err("a part path that is a directory is refused");
        assert!(
            matches!(error, ModelManagerError::UnsafePartPath(_)),
            "{error}"
        );
        assert!(!error.to_string().contains(&directory), "{error}");
        assert!(error.to_string().contains("partial-download"), "{error}");
    }
}
