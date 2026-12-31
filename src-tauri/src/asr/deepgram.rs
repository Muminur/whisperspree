//! Deepgram live-streaming recognizer boundary (PRD §10.2).
//!
//! The websocket implementation is intentionally behind [`SocketConnector`].
//! It keeps parser and reconnect behavior deterministic under tests and leaves
//! actual OS/session construction to the runtime integration task.

use super::{AsrConfig, AsrEvent, FinalTranscript, FinalizedSpeech, SpeechRecognizer};
use crate::{error::Error, ipc::events::WordTiming};
use async_trait::async_trait;
use serde_json::Value;
use std::{
    collections::VecDeque,
    future::Future,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    time::sleep,
};
use tokio_tungstenite::{
    tungstenite::{protocol::frame::coding::CloseCode, Message},
    WebSocketStream,
};

const SAMPLE_RATE_HZ: usize = 16_000;
const MAX_REPLAY_SAMPLES: usize = SAMPLE_RATE_HZ * 10;
const RECONNECT_BACKOFF: Duration = Duration::from_millis(300);
const KEEPALIVE_IDLE: Duration = Duration::from_secs(8);
/// Longest wait for the provider's last results once `CloseStream` is sent.
const FINALIZE_TIMEOUT: Duration = Duration::from_secs(5);
const FINALIZE_POLL: Duration = Duration::from_millis(10);
/// Audio without a final result that is still accepted as fully transcribed
/// when the stream ends without the provider's own completion message.
const ACKNOWLEDGE_SLACK_SAMPLES: u64 = SAMPLE_RATE_HZ as u64 / 4;
const KEEPALIVE: &str = r#"{"type":"KeepAlive"}"#;
const CLOSE_STREAM: &str = r#"{"type":"CloseStream"}"#;

/// The provider websocket boundary. Production construction belongs outside the
/// recognizer; test doubles use this exact interface and never touch a network.
pub trait DeepgramSocket: Send {
    fn send_binary(&mut self, bytes: &[u8]) -> Result<(), Error>;
    fn send_text(&mut self, text: &str) -> Result<(), Error>;
    fn try_receive(&mut self) -> Result<Option<String>, Error>;
    /// True once the provider ended the stream in an orderly way and every
    /// received message was consumed. Transport failures are `Err` from
    /// [`Self::try_receive`] instead.
    fn is_closed(&self) -> bool {
        false
    }
}

/// Opens a TLS websocket with the supplied endpoint and Authorization value.
/// Implementations must not log `authorization` (PRD §12 P-3).
pub trait SocketConnector: Send + Sync {
    fn connect(&self, request: &str, authorization: &str)
        -> Result<Box<dyn DeepgramSocket>, Error>;
}

/// Cloud-only inputs not present in the generic ASR trait configuration.
#[derive(Debug, Clone, Default)]
pub struct DeepgramOptions {
    keywords: Vec<String>,
}

impl DeepgramOptions {
    pub fn new(keywords: Vec<String>) -> Self {
        Self { keywords }
    }
}

/// Stream pacing. The defaults are the §10.2 values; tests shorten them.
#[derive(Debug, Clone, Copy)]
pub struct StreamTimings {
    pub reconnect_backoff: Duration,
    pub keepalive_idle: Duration,
    pub finalize_timeout: Duration,
}

impl Default for StreamTimings {
    fn default() -> Self {
        Self {
            reconnect_backoff: RECONNECT_BACKOFF,
            keepalive_idle: KEEPALIVE_IDLE,
            finalize_timeout: FINALIZE_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketState {
    Disconnected,
    Connected,
    ReconnectPending,
}

/// Cloud recognizer implementing the normative §9.3 trait.
pub struct DeepgramEngine<C: SocketConnector> {
    connector: C,
    api_key: String,
    options: DeepgramOptions,
    socket: Option<Box<dyn DeepgramSocket>>,
    state: SocketState,
    retried: bool,
    timings: StreamTimings,
    /// Newest fed audio that no final result covers yet, bounded to 10 s.
    replay: VecDeque<f32>,
    /// Samples fed since the session started.
    fed_samples: u64,
    /// Session position up to which final results cover the audio.
    acknowledged_samples: u64,
    /// Session position of the current connection's time zero.
    connection_base: u64,
    /// Unacknowledged audio fell out of `replay` before it could be resent.
    audio_lost: bool,
    /// Text of each final result in `transcript`.
    segments: Vec<String>,
    /// The results before the first gap in the audio, once there is one.
    before_gap: Option<FinalizedSpeech>,
    /// The provider confirmed that no further results will follow.
    stream_complete: bool,
    last_sent: Instant,
    transcript: FinalTranscript,
    sender: Option<mpsc::Sender<AsrEvent>>,
    request: Option<String>,
    sent_control: Vec<String>,
    replayed_samples: usize,
}

// Manual Debug: the API key must never reach any formatter (PRD §12 P-3).
impl<C: SocketConnector> std::fmt::Debug for DeepgramEngine<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeepgramEngine")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl<C: SocketConnector> DeepgramEngine<C> {
    pub fn new(connector: C, api_key: impl Into<String>, options: DeepgramOptions) -> Self {
        Self {
            connector,
            api_key: api_key.into(),
            options,
            socket: None,
            state: SocketState::Disconnected,
            retried: false,
            timings: StreamTimings::default(),
            replay: VecDeque::new(),
            fed_samples: 0,
            acknowledged_samples: 0,
            connection_base: 0,
            audio_lost: false,
            segments: Vec::new(),
            before_gap: None,
            stream_complete: false,
            last_sent: Instant::now(),
            transcript: FinalTranscript {
                text: String::new(),
                words: Vec::new(),
                language: None,
            },
            sender: None,
            request: None,
            sent_control: Vec::new(),
            replayed_samples: 0,
        }
    }

    pub fn with_timings(mut self, timings: StreamTimings) -> Self {
        self.timings = timings;
        self
    }

    pub fn socket_state(&self) -> SocketState {
        self.state
    }
    pub fn replayed_samples_for_test(&self) -> usize {
        self.replayed_samples
    }
    pub fn sent_text_for_test(&self) -> Vec<&str> {
        self.sent_control.iter().map(String::as_str).collect()
    }

    /// Service incoming provider frames, a pending reconnect, and the idle
    /// keepalive. The session runtime calls this while listening; `feed`
    /// itself remains non-blocking.
    pub async fn service(&mut self) -> Result<(), Error> {
        self.service_after_idle(self.last_sent.elapsed()).await
    }

    /// Sends a keepalive once at least eight seconds passed without outbound
    /// audio (the VAD gate suppresses silence, so pauses send nothing).
    pub async fn service_after_idle(&mut self, idle: Duration) -> Result<(), Error> {
        if self.state == SocketState::ReconnectPending {
            sleep(self.timings.reconnect_backoff).await;
            if let Err(error) = self.reconnect_and_replay() {
                self.surface_terminal_failure(error).await;
            }
        }
        if idle >= self.timings.keepalive_idle && self.state == SocketState::Connected {
            if let Err(error) = self.send_control(KEEPALIVE) {
                self.absorb_transport_failure(error).await;
            }
        }
        self.drain_inbound().await
    }

    fn connect(&mut self) -> Result<(), Error> {
        let request = self
            .request
            .as_deref()
            .ok_or_else(|| Error::NetStream("Deepgram session was not started".into()))?;
        let authorization = format!("Token {}", self.api_key);
        self.socket = Some(self.connector.connect(request, &authorization)?);
        self.state = SocketState::Connected;
        Ok(())
    }

    fn send_control(&mut self, value: &str) -> Result<(), Error> {
        let socket = self
            .socket
            .as_mut()
            .ok_or_else(|| Error::NetStream("Deepgram socket is not connected".into()))?;
        socket.send_text(value)?;
        self.sent_control.push(value.to_owned());
        self.last_sent = Instant::now();
        Ok(())
    }

    fn record_audio(&mut self, samples: &[f32]) {
        self.fed_samples += samples.len() as u64;
        self.replay.extend(samples.iter().copied());
        let excess = self.replay.len().saturating_sub(MAX_REPLAY_SAMPLES);
        self.replay.drain(..excess);
    }

    /// Session position of the oldest sample that can still be replayed.
    fn replay_start(&self) -> u64 {
        self.fed_samples - self.replay.len() as u64
    }

    /// Final results cover this connection's audio up to `end_seconds`, so a
    /// reconnect must not send (and transcribe) that part again.
    fn acknowledge(&mut self, end_seconds: f64) {
        if !end_seconds.is_finite() || end_seconds <= 0.0 {
            return;
        }
        let end = (end_seconds * SAMPLE_RATE_HZ as f64).round() as u64;
        let position = self
            .connection_base
            .saturating_add(end)
            .min(self.fed_samples);
        self.acknowledged_samples = self.acknowledged_samples.max(position);
        let covered = self
            .acknowledged_samples
            .saturating_sub(self.replay_start())
            .min(self.replay.len() as u64) as usize;
        self.replay.drain(..covered);
    }

    fn unacknowledged_samples(&self) -> u64 {
        self.fed_samples - self.acknowledged_samples
    }

    fn transport_failed(&mut self, error: Error) -> Result<(), Error> {
        self.socket = None;
        if !self.retried {
            self.retried = true;
            self.state = SocketState::ReconnectPending;
            return Ok(());
        }
        self.state = SocketState::Disconnected;
        Err(error)
    }

    /// Record a failure seen while listening: the first one schedules the single
    /// reconnect, the second is terminal and reported on the event channel.
    async fn absorb_transport_failure(&mut self, error: Error) {
        if let Err(error) = self.transport_failed(error) {
            self.surface_terminal_failure(error).await;
        }
    }

    fn reconnect_and_replay(&mut self) -> Result<(), Error> {
        self.connect()?;
        self.connection_base = self.replay_start();
        if self.connection_base > self.acknowledged_samples && !self.audio_lost {
            self.before_gap = Some(self.finalized());
            self.audio_lost = true;
        }
        let samples: Vec<f32> = self.replay.iter().copied().collect();
        self.replayed_samples = samples.len();
        if samples.is_empty() {
            return Ok(());
        }
        let bytes = pcm_to_linear16(&samples);
        if let Some(socket) = self.socket.as_mut() {
            socket.send_binary(&bytes)?;
            self.last_sent = Instant::now();
        }
        Ok(())
    }

    async fn surface_terminal_failure(&mut self, error: Error) {
        self.socket = None;
        self.state = SocketState::Disconnected;
        if let Some(sender) = &self.sender {
            let _ = sender
                .send(AsrEvent::Error {
                    error: Error::NetStream(error.to_string()),
                })
                .await;
        }
    }

    /// Send `CloseStream` and collect results until the provider is done.
    async fn finish_stream(&mut self) -> Result<(), Error> {
        self.send_control(CLOSE_STREAM)?;
        let deadline = Instant::now() + self.timings.finalize_timeout;
        loop {
            let received = match self.socket.as_mut() {
                Some(socket) => socket.try_receive(),
                None => return Err(Error::NetStream("Deepgram socket is not connected".into())),
            };
            match received {
                Ok(Some(json)) => self.apply_message(&json).await?,
                Ok(None) => {
                    let closed = self
                        .socket
                        .as_ref()
                        .is_some_and(|socket| socket.is_closed());
                    if closed || self.stream_complete || self.unacknowledged_samples() == 0 {
                        return Ok(());
                    }
                    if Instant::now() >= deadline {
                        // A silent provider would only stall the user again.
                        self.retried = true;
                        return self.accept_if_transcribed(Error::NetStream(
                            "Deepgram did not deliver final results in time".into(),
                        ));
                    }
                    sleep(FINALIZE_POLL).await;
                }
                Err(error) => return self.accept_if_transcribed(error),
            }
        }
    }

    /// A stream that ends abruptly is only a failure when speech is missing.
    fn accept_if_transcribed(&self, error: Error) -> Result<(), Error> {
        if self.stream_complete || self.unacknowledged_samples() <= ACKNOWLEDGE_SLACK_SAMPLES {
            Ok(())
        } else {
            Err(error)
        }
    }

    async fn drain_inbound(&mut self) -> Result<(), Error> {
        loop {
            let received = match self.socket.as_mut() {
                Some(socket) => socket.try_receive(),
                None => return Ok(()),
            };
            match received {
                Ok(Some(json)) => self.apply_message(&json).await?,
                Ok(None) => {
                    if self
                        .socket
                        .as_ref()
                        .is_some_and(|socket| socket.is_closed())
                    {
                        self.absorb_transport_failure(Error::NetStream(
                            "Deepgram closed the stream while listening".into(),
                        ))
                        .await;
                    }
                    return Ok(());
                }
                Err(error) => {
                    self.absorb_transport_failure(error).await;
                    return Ok(());
                }
            }
        }
    }

    async fn apply_message(&mut self, json: &str) -> Result<(), Error> {
        let value: Value = serde_json::from_str(json)
            .map_err(|error| Error::NetStream(format!("invalid Deepgram JSON: {error}")))?;
        match value.get("type").and_then(Value::as_str) {
            Some("Results") => {}
            // Sent once, after the results that `CloseStream` flushed.
            Some("Metadata") => {
                self.stream_complete = true;
                return Ok(());
            }
            _ => return Ok(()),
        }
        let Some(alt) = value.pointer("/channel/alternatives/0") else {
            return Ok(());
        };
        let text = alt
            .get("transcript")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let is_final = value
            .get("is_final")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_final {
            let base_ms = u32::try_from(self.connection_base * 1_000 / SAMPLE_RATE_HZ as u64)
                .unwrap_or(u32::MAX);
            let words = parse_words(alt.get("words"), base_ms);
            if let Some(end) = covered_until(&value, alt) {
                self.acknowledge(end);
            }
            if !text.is_empty() {
                if !self.transcript.text.is_empty() {
                    self.transcript.text.push(' ');
                }
                self.transcript.text.push_str(&text);
                self.transcript.words.extend(words.clone());
                self.segments.push(text.clone());
            }
            if let Some(sender) = &self.sender {
                let _ = sender.send(AsrEvent::Segment { text, words }).await;
            }
            if self.transcript.language.is_none() {
                if let Some(code) = value
                    .pointer("/channel/detected_language")
                    .or_else(|| value.get("detected_language"))
                    .and_then(Value::as_str)
                {
                    self.transcript.language = Some(code.to_owned());
                    if let Some(sender) = &self.sender {
                        let _ = sender
                            .send(AsrEvent::LanguageDetected {
                                code: code.to_owned(),
                                confidence: 1.0,
                            })
                            .await;
                    }
                }
            }
        } else if let Some(sender) = &self.sender {
            let _ = sender.send(AsrEvent::Partial { text }).await;
        }
        Ok(())
    }
}

#[async_trait]
impl<C: SocketConnector> SpeechRecognizer for DeepgramEngine<C> {
    async fn start(&mut self, cfg: AsrConfig, tx: mpsc::Sender<AsrEvent>) -> Result<(), Error> {
        self.socket = None;
        self.state = SocketState::Disconnected;
        self.retried = false;
        self.replay.clear();
        self.fed_samples = 0;
        self.acknowledged_samples = 0;
        self.connection_base = 0;
        self.audio_lost = false;
        self.segments.clear();
        self.before_gap = None;
        self.stream_complete = false;
        self.last_sent = Instant::now();
        self.replayed_samples = 0;
        self.sent_control.clear();
        self.transcript = FinalTranscript {
            text: String::new(),
            words: Vec::new(),
            language: cfg.language.clone(),
        };
        self.sender = Some(tx);
        self.request = Some(build_request(
            cfg.language.as_deref(),
            &self.options.keywords,
        ));
        self.connect()
    }

    fn feed(&mut self, pcm_16k_mono: &[f32]) -> Result<(), Error> {
        self.record_audio(pcm_16k_mono);
        if self.state != SocketState::Connected {
            return Ok(());
        }
        let bytes = pcm_to_linear16(pcm_16k_mono);
        if let Some(socket) = self.socket.as_mut() {
            match socket.send_binary(&bytes) {
                Ok(()) => self.last_sent = Instant::now(),
                Err(error) => self.transport_failed(error)?,
            }
        }
        Ok(())
    }

    async fn service(&mut self) -> Result<(), Error> {
        DeepgramEngine::service(self).await
    }

    async fn finalize(&mut self) -> Result<FinalTranscript, Error> {
        loop {
            if self.state == SocketState::ReconnectPending {
                sleep(self.timings.reconnect_backoff).await;
                if let Err(error) = self.reconnect_and_replay() {
                    self.transport_failed(error)?;
                }
            }
            if self.state != SocketState::Connected {
                return Err(Error::NetStream("the Deepgram stream was lost".into()));
            }
            self.stream_complete = false;
            match self.finish_stream().await {
                Ok(()) => break,
                Err(error) => self.transport_failed(error)?,
            }
        }
        self.socket = None;
        self.state = SocketState::Disconnected;
        if self.audio_lost {
            return Err(Error::NetStream(
                "speech was lost while the Deepgram stream was down".into(),
            ));
        }
        Ok(self.transcript.clone())
    }

    /// Results after a gap are left out: the lost speech belongs before them.
    fn finalized(&self) -> FinalizedSpeech {
        self.before_gap.clone().unwrap_or_else(|| FinalizedSpeech {
            segments: self.segments.clone(),
            words: self.transcript.words.clone(),
            samples: self.acknowledged_samples,
        })
    }

    async fn abort(&mut self) {
        self.socket = None;
        self.state = SocketState::Disconnected;
        self.replay.clear();
        self.sender = None;
    }
}

fn build_request(language: Option<&str>, keywords: &[String]) -> String {
    let mut query = vec![
        "model=nova-2".to_owned(),
        "encoding=linear16".to_owned(),
        "sample_rate=16000".to_owned(),
        "channels=1".to_owned(),
        "interim_results=true".to_owned(),
        "smart_format=false".to_owned(),
        "punctuate=true".to_owned(),
    ];
    if let Some(language) = language {
        query.push(format!("language={}", percent_encode(language)));
    } else {
        query.push("detect_language=true".to_owned());
    }
    query.extend(
        keywords
            .iter()
            .map(|keyword| format!("keywords={}", percent_encode(keyword))),
    );
    format!("wss://api.deepgram.com/v1/listen?{}", query.join("&"))
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

fn pcm_to_linear16(samples: &[f32]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|sample| {
            let scaled = (sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
            scaled.to_le_bytes()
        })
        .collect()
}

/// End of the audio one final Results frame covers, in connection seconds.
fn covered_until(frame: &Value, alternative: &Value) -> Option<f64> {
    let number = |key: &str| frame.get(key).and_then(Value::as_f64);
    match (number("start"), number("duration")) {
        (Some(start), Some(duration)) => Some(start + duration),
        _ => alternative
            .get("words")?
            .as_array()?
            .last()?
            .get("end")?
            .as_f64(),
    }
}

/// Word times are relative to the connection; `base_ms` moves them onto the
/// session timeline after a reconnect.
fn parse_words(value: Option<&Value>, base_ms: u32) -> Vec<WordTiming> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|word| {
            Some(WordTiming {
                w: word.get("word")?.as_str()?.to_owned(),
                s: base_ms.saturating_add(seconds_to_ms(word.get("start")?.as_f64()?)),
                e: base_ms.saturating_add(seconds_to_ms(word.get("end")?.as_f64()?)),
            })
        })
        .collect()
}

fn seconds_to_ms(seconds: f64) -> u32 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 0;
    }
    (seconds * 1000.0).round().min(u32::MAX as f64) as u32
}

/// Real TLS connector (T3.1): opens `wss://api.deepgram.com` sockets through
/// tokio-tungstenite with rustls native roots. Endpoint validation mirrors the
/// network guard policy and runs BEFORE any I/O so off-host or cleartext
/// targets fail fast with the closed §14 code.
#[derive(Debug, Clone)]
pub struct TlsSocketConnector;

impl Default for TlsSocketConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl TlsSocketConnector {
    pub fn new() -> Self {
        Self
    }

    /// Validates the endpoint without performing network I/O.
    pub fn validate_endpoint(&self, url: &str) -> Result<(), Error> {
        let rest = url
            .strip_prefix("wss://")
            .ok_or_else(|| Error::NetStream("deepgram endpoint must use wss://".into()))?;
        let host = rest.split('/').next().unwrap_or_default();
        if host != "api.deepgram.com" {
            return Err(Error::NetStream(format!(
                "refusing non-Deepgram websocket host: {host}"
            )));
        }
        Ok(())
    }
}

/// Constructs the cloud engine from the keychain (T3.1): a missing Deepgram
/// key is the closed `ASR-NOMODEL` condition, never a network attempt.
pub fn engine_from_store<C: SocketConnector>(
    store: &dyn crate::store::keychain::KeyStore,
    connector: C,
    options: DeepgramOptions,
) -> Result<DeepgramEngine<C>, Error> {
    let account = crate::store::keychain::Provider::Deepgram.account_name();
    let key = store
        .get(account)?
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(|| Error::AsrNoModel("no Deepgram key in keychain".into()))?;
    Ok(DeepgramEngine::new(connector, key, options))
}

/// Outbound frames that may wait for a slow socket: about twelve seconds of
/// 30 ms audio frames, slightly more than a reconnect could replay.
const OUTBOUND_QUEUE_FRAMES: usize = 400;

/// Sync facade over the spawned tungstenite pump. Outbound frames funnel
/// through a bounded tokio channel; inbound text drains a std queue so
/// `try_receive` stays non-blocking exactly like the deterministic double.
/// Dropping the socket stops the pump, so audio still queued is never sent.
struct LiveSocket {
    outbound: mpsc::Sender<Frame>,
    inbound: std::sync::mpsc::Receiver<Inbound>,
    closed: bool,
    pump: tokio::task::JoinHandle<()>,
}

enum Frame {
    Binary(Vec<u8>),
    Text(String),
}

enum Inbound {
    Text(String),
    /// The provider completed the closing handshake normally.
    Closed,
    Failed(Error),
}

impl LiveSocket {
    /// Must be called inside the session's Tokio runtime.
    fn open<S>(
        connect: impl Future<Output = Result<WebSocketStream<S>, Error>> + Send + 'static,
    ) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (outbound, frames) = mpsc::channel(OUTBOUND_QUEUE_FRAMES);
        let (messages, inbound) = std::sync::mpsc::channel();
        let pump = tokio::spawn(async move {
            let last = match connect.await {
                Ok(socket) => pump_socket(socket, frames, &messages).await,
                Err(error) => Inbound::Failed(error),
            };
            let _ = messages.send(last);
        });
        Self {
            outbound,
            inbound,
            closed: false,
            pump,
        }
    }

    fn enqueue(&mut self, frame: Frame) -> Result<(), Error> {
        self.outbound.try_send(frame).map_err(|error| {
            Error::NetStream(match error {
                mpsc::error::TrySendError::Full(_) => {
                    "the Deepgram connection cannot keep up with the audio".into()
                }
                mpsc::error::TrySendError::Closed(_) => "websocket pump is gone".into(),
            })
        })
    }
}

impl Drop for LiveSocket {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

impl DeepgramSocket for LiveSocket {
    fn send_binary(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.enqueue(Frame::Binary(bytes.to_vec()))
    }

    fn send_text(&mut self, text: &str) -> Result<(), Error> {
        self.enqueue(Frame::Text(text.to_string()))
    }

    fn try_receive(&mut self) -> Result<Option<String>, Error> {
        if self.closed {
            return Ok(None);
        }
        match self.inbound.try_recv() {
            Ok(Inbound::Text(text)) => Ok(Some(text)),
            Ok(Inbound::Closed) => {
                self.closed = true;
                Ok(None)
            }
            Ok(Inbound::Failed(error)) => Err(error),
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err(Error::NetStream("websocket closed".into()))
            }
        }
    }

    fn is_closed(&self) -> bool {
        self.closed
    }
}

/// Moves frames in both directions until the stream ends, and says how it did.
async fn pump_socket<S>(
    mut socket: WebSocketStream<S>,
    mut frames: mpsc::Receiver<Frame>,
    messages: &std::sync::mpsc::Sender<Inbound>,
) -> Inbound
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use futures_util::{SinkExt, StreamExt};
    let failed = |detail: String| Inbound::Failed(Error::NetStream(detail));
    loop {
        tokio::select! {
            frame = frames.recv() => {
                let message = match frame {
                    Some(Frame::Binary(bytes)) => Message::Binary(bytes),
                    Some(Frame::Text(text)) => Message::Text(text),
                    None => return Inbound::Closed,
                };
                if let Err(error) = socket.send(message).await {
                    return failed(format!("deepgram send failed: {error}"));
                }
            }
            message = socket.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    if messages.send(Inbound::Text(text)).is_err() {
                        return Inbound::Closed;
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    return match frame {
                        Some(frame) if frame.code != CloseCode::Normal => failed(format!(
                            "deepgram closed the stream: {} {}",
                            frame.code, frame.reason
                        )),
                        _ => Inbound::Closed,
                    };
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => return failed(format!("deepgram stream failed: {error}")),
                None => return failed("deepgram stream ended without a close frame".into()),
            }
        }
    }
}

impl SocketConnector for TlsSocketConnector {
    fn connect(
        &self,
        request: &str,
        authorization: &str,
    ) -> Result<Box<dyn DeepgramSocket>, Error> {
        self.validate_endpoint(request)?;
        // The session thread keeps its runtime entered; we only spawn from here.
        let _handle = tokio::runtime::Handle::try_current()
            .map_err(|_| Error::NetStream("cloud connector requires the session runtime".into()))?;
        let request = tungstenite_request(request, authorization)?;
        Ok(Box::new(LiveSocket::open(async move {
            tokio_tungstenite::connect_async(request)
                .await
                .map(|(socket, _)| socket)
                .map_err(|error| Error::NetStream(format!("deepgram connect failed: {error}")))
        })))
    }
}

fn tungstenite_request(
    url: &str,
    authorization: &str,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, Error> {
    tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(url)
        .map_err(|e| Error::NetStream(format!("invalid websocket request: {e}")))
        .map(|mut request| {
            request.headers_mut().insert(
                "Authorization",
                tokio_tungstenite::tungstenite::http::HeaderValue::from_str(authorization)
                    .map_err(|e| Error::NetStream(format!("bad authorization header: {e}")))?,
            );
            Ok(request)
        })?
}

#[cfg(test)]
mod live_socket {
    //! The real pump over a real loopback websocket; only TLS is left out.
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn listener() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        (listener, url)
    }

    fn open(url: String) -> LiveSocket {
        LiveSocket::open(async move {
            tokio_tungstenite::connect_async(url)
                .await
                .map(|(socket, _)| socket)
                .map_err(|error| Error::NetStream(error.to_string()))
        })
    }

    async fn receive(socket: &mut LiveSocket) -> Result<Option<String>, Error> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match socket.try_receive() {
                Ok(None) if !socket.is_closed() && Instant::now() < deadline => {
                    sleep(Duration::from_millis(5)).await;
                }
                other => return other,
            }
        }
    }

    #[tokio::test]
    async fn frames_flow_both_ways_and_a_normal_close_is_not_a_failure() {
        let (listener, url) = listener().await;
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let audio = ws.next().await.unwrap().unwrap();
            assert_eq!(audio, Message::Binary(vec![1, 2, 3]));
            ws.next().await.unwrap().unwrap();
            ws.send(Message::Text("results".into())).await.unwrap();
            ws.close(None).await.unwrap();
            while let Some(Ok(_)) = ws.next().await {}
        });
        let mut socket = open(url);
        socket.send_binary(&[1, 2, 3]).unwrap();
        socket.send_text(CLOSE_STREAM).unwrap();
        assert_eq!(
            receive(&mut socket).await.unwrap().as_deref(),
            Some("results")
        );
        assert_eq!(receive(&mut socket).await.unwrap(), None);
        assert!(socket.is_closed());
        drop(socket);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn an_abrupt_disconnect_is_a_failure() {
        let (listener, url) = listener().await;
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            drop(tokio_tungstenite::accept_async(stream).await.unwrap());
        });
        let mut socket = open(url);
        assert!(receive(&mut socket).await.is_err());
        assert!(!socket.is_closed());
    }

    #[tokio::test]
    async fn dropping_the_socket_discards_queued_audio() {
        let (listener, url) = listener().await;
        let (ready, accepted) = tokio::sync::oneshot::channel();
        let mut socket = LiveSocket::open(async move {
            // Hold the handshake until the user has already cancelled.
            let _ = accepted.await;
            tokio_tungstenite::connect_async(url)
                .await
                .map(|(socket, _)| socket)
                .map_err(|error| Error::NetStream(error.to_string()))
        });
        for _ in 0..100 {
            socket.send_binary(&[0; 960]).unwrap();
        }
        drop(socket);
        let _ = ready.send(());
        let contact = tokio::time::timeout(Duration::from_millis(300), listener.accept()).await;
        assert!(contact.is_err(), "a cancelled utterance reached the server");
    }

    #[tokio::test]
    async fn a_stalled_connection_cannot_queue_audio_without_bound() {
        let mut socket = LiveSocket::open(std::future::pending::<
            Result<WebSocketStream<TcpStream>, Error>,
        >());
        let accepted = (0..10_000)
            .take_while(|_| socket.send_binary(&[0; 960]).is_ok())
            .count();
        assert_eq!(accepted, OUTBOUND_QUEUE_FRAMES);
    }
}
