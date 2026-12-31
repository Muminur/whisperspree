//! T3.1 Deepgram boundary contract tests.  The socket is a deterministic
//! network-boundary double: no test opens a connection or sends provider traffic.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;
use whisperspree_lib::asr::{
    deepgram::{DeepgramEngine, DeepgramOptions, DeepgramSocket, SocketConnector, SocketState},
    AsrConfig, AsrEvent, FinalizedSpeech, SpeechRecognizer,
};
use whisperspree_lib::error::Error;

const INTERIM: &str = include_str!("fixtures/deepgram/interim.json");
const FINAL: &str = include_str!("fixtures/deepgram/final.json");

#[derive(Default)]
struct ScriptedSocket {
    inbound: VecDeque<Result<String, Error>>,
    sent_binary: Vec<Vec<u8>>,
    sent_text: Vec<String>,
}

impl DeepgramSocket for ScriptedSocket {
    fn send_binary(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.sent_binary.push(bytes.to_vec());
        Ok(())
    }

    fn send_text(&mut self, text: &str) -> Result<(), Error> {
        self.sent_text.push(text.to_owned());
        Ok(())
    }

    fn try_receive(&mut self) -> Result<Option<String>, Error> {
        self.inbound.pop_front().transpose()
    }
}

#[derive(Clone, Default)]
struct ScriptedConnector {
    sockets: Arc<Mutex<VecDeque<Result<ScriptedSocket, Error>>>>,
    requests: Arc<Mutex<Vec<String>>>,
}

impl SocketConnector for ScriptedConnector {
    fn connect(
        &self,
        request: &str,
        _authorization: &str,
    ) -> Result<Box<dyn DeepgramSocket>, Error> {
        self.requests.lock().unwrap().push(request.to_owned());
        self.sockets
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(Error::NetStream("no scripted socket".into())))
            .map(|socket| Box::new(socket) as Box<dyn DeepgramSocket>)
    }
}

fn engine(connector: ScriptedConnector) -> DeepgramEngine<ScriptedConnector> {
    DeepgramEngine::new(connector, "test-key", DeepgramOptions::default())
}

mod deepgram {
    use super::*;

    #[tokio::test]
    async fn parse_recorded_interim_and_final_maps_events_and_word_milliseconds() {
        let connector = ScriptedConnector {
            sockets: Arc::new(Mutex::new(VecDeque::from([Ok(ScriptedSocket {
                inbound: VecDeque::from([Ok(INTERIM.into()), Ok(FINAL.into())]),
                ..Default::default()
            })]))),
            ..Default::default()
        };
        let mut recognizer = engine(connector);
        let (tx, mut rx) = mpsc::channel(8);

        recognizer
            .start(AsrConfig::local("unused"), tx)
            .await
            .unwrap();
        recognizer.service().await.unwrap();

        assert!(matches!(rx.recv().await, Some(AsrEvent::Partial { text }) if text == "hello wor"));
        assert!(
            matches!(rx.recv().await, Some(AsrEvent::Segment { text, words })
            if text == "hello world" && words.iter().map(|word| (word.w.as_str(), word.s, word.e)).collect::<Vec<_>>() == vec![("hello", 125, 500), ("world", 550, 1125)])
        );
        assert!(
            matches!(rx.recv().await, Some(AsrEvent::LanguageDetected { code, confidence }) if code == "en" && confidence == 1.0)
        );
    }
}

#[tokio::test]
async fn request_has_pinned_parameters_optional_language_and_repeated_keywords() {
    let connector = ScriptedConnector {
        sockets: Arc::new(Mutex::new(VecDeque::from([Ok(ScriptedSocket::default())]))),
        ..Default::default()
    };
    let mut recognizer = DeepgramEngine::new(
        connector.clone(),
        "test-key",
        DeepgramOptions::new(vec!["Rust:2".into(), "Tauri:2".into()]),
    );
    let (tx, _rx) = mpsc::channel(1);
    let mut config = AsrConfig::local("unused");
    config.language = Some("es".into());
    recognizer.start(config, tx).await.unwrap();
    let request = connector.requests.lock().unwrap()[0].clone();

    assert!(request.contains("model=nova-2&encoding=linear16&sample_rate=16000&channels=1&interim_results=true&smart_format=false&punctuate=true&language=es"));
    assert!(!request.contains("detect_language=true"));
    assert!(request.contains("keywords=Rust%3A2") && request.contains("keywords=Tauri%3A2"));
}

#[tokio::test]
async fn auto_language_request_enables_detection_and_first_final_sets_language() {
    let connector = ScriptedConnector {
        sockets: Arc::new(Mutex::new(VecDeque::from([Ok(ScriptedSocket {
            inbound: VecDeque::from([Ok(FINAL.into())]),
            ..Default::default()
        })]))),
        ..Default::default()
    };
    let mut recognizer = engine(connector.clone());
    let (tx, _rx) = mpsc::channel(8);
    recognizer
        .start(AsrConfig::local("unused"), tx)
        .await
        .unwrap();
    recognizer.service().await.unwrap();
    assert!(connector.requests.lock().unwrap()[0].contains("detect_language=true"));
    assert_eq!(
        recognizer.finalize().await.unwrap().language.as_deref(),
        Some("en")
    );
}

#[tokio::test]
async fn reconnect_waits_300ms_replays_at_most_ten_seconds_and_only_retries_once() {
    let failing = ScriptedSocket {
        inbound: VecDeque::from([Err(Error::NetStream("socket dropped".into()))]),
        ..Default::default()
    };
    let replay = ScriptedSocket {
        inbound: VecDeque::from([Err(Error::NetStream("second drop".into()))]),
        ..Default::default()
    };
    let connector = ScriptedConnector {
        sockets: Arc::new(Mutex::new(VecDeque::from([Ok(failing), Ok(replay)]))),
        ..Default::default()
    };
    let mut recognizer = engine(connector.clone());
    let (tx, mut rx) = mpsc::channel(8);
    recognizer
        .start(AsrConfig::local("unused"), tx)
        .await
        .unwrap();
    recognizer.feed(&vec![0.25; 16_000 * 12]).unwrap();
    recognizer.service().await.unwrap();
    assert_eq!(recognizer.socket_state(), SocketState::ReconnectPending);
    recognizer.service().await.unwrap();
    assert_eq!(connector.requests.lock().unwrap().len(), 2);
    assert_eq!(recognizer.replayed_samples_for_test(), 160_000);
    assert!(matches!(
        rx.recv().await,
        Some(AsrEvent::Error {
            error: Error::NetStream(_)
        })
    ));
}

#[tokio::test]
async fn idle_keepalive_and_finalize_close_stream_then_drains_results() {
    let socket = ScriptedSocket {
        inbound: VecDeque::from([Ok(FINAL.into())]),
        ..Default::default()
    };
    let connector = ScriptedConnector {
        sockets: Arc::new(Mutex::new(VecDeque::from([Ok(socket)]))),
        ..Default::default()
    };
    let mut recognizer = engine(connector);
    let (tx, _rx) = mpsc::channel(8);
    recognizer
        .start(AsrConfig::local("unused"), tx)
        .await
        .unwrap();
    recognizer
        .service_after_idle(std::time::Duration::from_secs(8))
        .await
        .unwrap();
    let final_transcript = recognizer.finalize().await.unwrap();
    assert_eq!(final_transcript.text, "hello world");
    assert_eq!(
        recognizer.sent_text_for_test(),
        vec!["{\"type\":\"KeepAlive\"}", "{\"type\":\"CloseStream\"}"]
    );
}

#[test]
fn t3_1_real_connector_rejects_non_tls_or_off_host_endpoints_without_network() {
    use whisperspree_lib::asr::deepgram::TlsSocketConnector;

    let connector = TlsSocketConnector::new();
    // Only wss://api.deepgram.com is a valid target (§10.2).
    let e1 = connector
        .validate_endpoint("ws://api.deepgram.com/v1/listen")
        .unwrap_err();
    assert_eq!(e1.code(), "NET-STREAM");
    let e2 = connector
        .validate_endpoint("wss://evil.example.com/v1/listen")
        .unwrap_err();
    assert_eq!(e2.code(), "NET-STREAM");
    connector
        .validate_endpoint("wss://api.deepgram.com/v1/listen")
        .expect("the pinned Deepgram endpoint must validate");
}

#[test]
fn t3_1_engine_factory_requires_a_deepgram_key_from_the_keystore() {
    use whisperspree_lib::{
        asr::deepgram::{DeepgramOptions, TlsSocketConnector},
        store::keychain::KeyStore,
        testutil::mocks::InMemoryKeyStore,
    };

    let empty = InMemoryKeyStore::new();
    let err = whisperspree_lib::asr::deepgram::engine_from_store(
        &empty,
        TlsSocketConnector::new(),
        DeepgramOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err.code(), "ASR-NOMODEL");

    let store = InMemoryKeyStore::new();
    store
        .set("deepgram_api_key", "dg-test-key")
        .expect("set key");
    let _engine = whisperspree_lib::asr::deepgram::engine_from_store(
        &store,
        TlsSocketConnector::new(),
        DeepgramOptions::default(),
    )
    .expect("a stored key must construct the cloud engine");
}

/// Opt-in live smoke test (PRD §15.3 / CLAUDE.md §4): exercises the REAL
/// wss://api.deepgram.com handshake. Never runs in CI; requires both env vars.
#[tokio::test(flavor = "current_thread")]
#[ignore = "requires WHISPERSPREE_LIVE_DG=1 plus a real Deepgram key"]
async fn dg_live_connect_reaches_the_real_websocket() {
    if std::env::var("WHISPERSPREE_LIVE_DG").as_deref() != Ok("1") {
        return;
    }
    let key = std::env::var("WHISPERSPREE_DG_KEY").expect("live run needs WHISPERSPREE_DG_KEY");
    let engine = whisperspree_lib::asr::deepgram::DeepgramEngine::new(
        whisperspree_lib::asr::deepgram::TlsSocketConnector::new(),
        key,
        whisperspree_lib::asr::deepgram::DeepgramOptions::default(),
    );
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let mut engine = engine;
    engine
        .start(
            whisperspree_lib::asr::AsrConfig::local("unused-for-cloud"),
            tx,
        )
        .await
        .expect("live handshake must succeed");
    assert_eq!(
        engine.socket_state(),
        whisperspree_lib::asr::deepgram::SocketState::Connected
    );
    engine.abort().await;
    drop(rx);
}

/// Provider double that behaves like the live endpoint: it answers only after
/// the client asks it to finish, and it can drop the stream part-way through.
#[derive(Default)]
struct LiveLikeSocket {
    audio_bytes: usize,
    fail_after_bytes: Option<usize>,
    queued: VecDeque<String>,
    after_close: VecDeque<String>,
    empty_polls_before_reply: usize,
    close_requested: bool,
    closes_cleanly: bool,
    drained: bool,
}

impl DeepgramSocket for LiveLikeSocket {
    fn send_binary(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.audio_bytes += bytes.len();
        if self
            .fail_after_bytes
            .is_some_and(|limit| self.audio_bytes > limit)
        {
            return Err(Error::NetStream("socket dropped".into()));
        }
        Ok(())
    }

    fn send_text(&mut self, text: &str) -> Result<(), Error> {
        self.close_requested |= text.contains("CloseStream");
        Ok(())
    }

    fn try_receive(&mut self) -> Result<Option<String>, Error> {
        if let Some(message) = self.queued.pop_front() {
            return Ok(Some(message));
        }
        if !self.close_requested {
            return Ok(None);
        }
        if self.empty_polls_before_reply > 0 {
            self.empty_polls_before_reply -= 1;
            return Ok(None);
        }
        if let Some(message) = self.after_close.pop_front() {
            return Ok(Some(message));
        }
        self.drained = true;
        if self.closes_cleanly {
            Ok(None)
        } else {
            Err(Error::NetStream("websocket closed".into()))
        }
    }

    fn is_closed(&self) -> bool {
        self.closes_cleanly && self.drained
    }
}

struct LiveLikeConnector(Mutex<VecDeque<Result<LiveLikeSocket, Error>>>);

impl LiveLikeConnector {
    fn new(sockets: impl IntoIterator<Item = Result<LiveLikeSocket, Error>>) -> Self {
        Self(Mutex::new(sockets.into_iter().collect()))
    }
}

impl SocketConnector for LiveLikeConnector {
    fn connect(&self, _: &str, _: &str) -> Result<Box<dyn DeepgramSocket>, Error> {
        self.0
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(Error::NetStream("offline".into())))
            .map(|socket| Box::new(socket) as Box<dyn DeepgramSocket>)
    }
}

/// One `is_final` Results frame covering `start..start + duration` seconds.
fn final_results(text: &str, start: f64, duration: f64) -> String {
    let step = duration / text.split_whitespace().count().max(1) as f64;
    let words: Vec<_> = text
        .split_whitespace()
        .enumerate()
        .map(|(index, word)| {
            let word_start = start + step * index as f64;
            serde_json::json!({"word": word, "start": word_start, "end": word_start + step})
        })
        .collect();
    serde_json::json!({
        "type": "Results", "is_final": true, "start": start, "duration": duration,
        "channel": {"alternatives": [{"transcript": text, "words": words}]}
    })
    .to_string()
}

fn seconds(count: usize) -> Vec<f32> {
    vec![0.25; 16_000 * count]
}

async fn started(
    connector: LiveLikeConnector,
) -> (Box<dyn SpeechRecognizer>, mpsc::Receiver<AsrEvent>) {
    let (tx, rx) = mpsc::channel(32);
    let mut recognizer: Box<dyn SpeechRecognizer> = Box::new(DeepgramEngine::new(
        connector,
        "test-key",
        DeepgramOptions::default(),
    ));
    recognizer
        .start(AsrConfig::local("unused"), tx)
        .await
        .unwrap();
    (recognizer, rx)
}

#[tokio::test]
async fn trait_service_drains_provider_frames_while_listening() {
    let (mut recognizer, mut events) = started(LiveLikeConnector::new([Ok(LiveLikeSocket {
        queued: VecDeque::from([INTERIM.to_owned()]),
        ..Default::default()
    })]))
    .await;
    recognizer.service().await.unwrap();
    assert!(matches!(
        events.try_recv(),
        Ok(AsrEvent::Partial { text }) if text == "hello wor"
    ));
}

#[tokio::test]
async fn finalize_waits_for_results_that_arrive_after_close_stream() {
    let (mut recognizer, _events) = started(LiveLikeConnector::new([Ok(LiveLikeSocket {
        after_close: VecDeque::from([final_results("hello world", 0.0, 1.0)]),
        empty_polls_before_reply: 3,
        closes_cleanly: true,
        ..Default::default()
    })]))
    .await;
    recognizer.feed(&seconds(1)).unwrap();
    recognizer.service().await.unwrap();
    assert_eq!(recognizer.finalize().await.unwrap().text, "hello world");
}

#[tokio::test]
async fn finalize_reports_net_stream_when_the_lost_stream_cannot_be_restored() {
    let (mut recognizer, _events) = started(LiveLikeConnector::new([Ok(LiveLikeSocket {
        fail_after_bytes: Some(0),
        ..Default::default()
    })]))
    .await;
    recognizer.feed(&seconds(1)).unwrap();
    recognizer.feed(&seconds(5)).unwrap();
    assert!(matches!(
        recognizer.finalize().await,
        Err(Error::NetStream(_))
    ));
}

#[tokio::test]
async fn finalize_restores_a_stream_dropped_just_before_release() {
    let (mut recognizer, _events) = started(LiveLikeConnector::new([
        Ok(LiveLikeSocket {
            fail_after_bytes: Some(0),
            ..Default::default()
        }),
        Ok(LiveLikeSocket {
            after_close: VecDeque::from([final_results("whole phrase", 0.0, 2.0)]),
            closes_cleanly: true,
            ..Default::default()
        }),
    ]))
    .await;
    recognizer.feed(&seconds(2)).unwrap();
    assert_eq!(recognizer.finalize().await.unwrap().text, "whole phrase");
}

#[tokio::test]
async fn a_close_after_every_sample_is_transcribed_is_not_a_failure() {
    let (mut recognizer, mut events) = started(LiveLikeConnector::new([Ok(LiveLikeSocket {
        after_close: VecDeque::from([final_results("all done", 0.0, 1.0)]),
        ..Default::default()
    })]))
    .await;
    recognizer.feed(&seconds(1)).unwrap();
    assert_eq!(recognizer.finalize().await.unwrap().text, "all done");
    while let Ok(event) = events.try_recv() {
        assert!(!matches!(event, AsrEvent::Error { .. }), "{event:?}");
    }
}

#[tokio::test]
async fn reconnect_replays_only_audio_without_a_final_result() {
    let (mut recognizer, _events) = started(LiveLikeConnector::new([
        Ok(LiveLikeSocket {
            fail_after_bytes: Some(16_000 * 2 * 5),
            queued: VecDeque::from([final_results("alpha beta", 0.0, 5.0)]),
            ..Default::default()
        }),
        Ok(LiveLikeSocket {
            // Fails if anything beyond the one unacknowledged second arrives.
            fail_after_bytes: Some(16_000 * 2),
            after_close: VecDeque::from([final_results("gamma", 0.0, 1.0)]),
            closes_cleanly: true,
            ..Default::default()
        }),
    ]))
    .await;
    recognizer.feed(&seconds(5)).unwrap();
    recognizer.service().await.unwrap();
    recognizer.feed(&seconds(1)).unwrap();
    recognizer.service().await.unwrap();
    let transcript = recognizer.finalize().await.unwrap();
    assert_eq!(transcript.text, "alpha beta gamma");
    let times: Vec<_> = transcript.words.iter().map(|w| (w.s, w.e)).collect();
    assert_eq!(times, vec![(0, 2_500), (2_500, 5_000), (5_000, 6_000)]);
}

#[tokio::test]
async fn audio_that_outlived_the_replay_ring_is_reported_as_a_lost_stream() {
    let (mut recognizer, _events) = started(LiveLikeConnector::new([
        Ok(LiveLikeSocket {
            fail_after_bytes: Some(0),
            ..Default::default()
        }),
        Ok(LiveLikeSocket {
            after_close: VecDeque::from([final_results("only the end", 0.0, 10.0)]),
            closes_cleanly: true,
            ..Default::default()
        }),
    ]))
    .await;
    recognizer.feed(&seconds(12)).unwrap();
    recognizer.service().await.unwrap();
    assert!(matches!(
        recognizer.finalize().await,
        Err(Error::NetStream(_))
    ));
    // The end must not be kept without the speech that belongs before it.
    assert_eq!(recognizer.finalized(), FinalizedSpeech::default());
}

#[tokio::test]
async fn silence_longer_than_the_idle_limit_sends_keepalive_from_service() {
    use whisperspree_lib::asr::deepgram::StreamTimings;
    let connector = ScriptedConnector {
        sockets: Arc::new(Mutex::new(VecDeque::from([Ok(ScriptedSocket::default())]))),
        ..Default::default()
    };
    // The engine reads the real clock here, so both checks below hold only
    // while the runner stalls for less than the idle limit; a second is far
    // beyond any stall seen in CI.
    let idle_limit = std::time::Duration::from_secs(1);
    let mut recognizer = engine(connector).with_timings(StreamTimings {
        keepalive_idle: idle_limit,
        ..Default::default()
    });
    let (tx, _rx) = mpsc::channel(8);
    recognizer
        .start(AsrConfig::local("unused"), tx)
        .await
        .unwrap();
    SpeechRecognizer::service(&mut recognizer).await.unwrap();
    assert!(recognizer.sent_text_for_test().is_empty());
    tokio::time::sleep(idle_limit + std::time::Duration::from_millis(100)).await;
    SpeechRecognizer::service(&mut recognizer).await.unwrap();
    SpeechRecognizer::service(&mut recognizer).await.unwrap();
    assert_eq!(
        recognizer.sent_text_for_test(),
        vec!["{\"type\":\"KeepAlive\"}"],
        "one keepalive per idle interval"
    );
}

#[tokio::test]
async fn finalize_gives_up_on_a_provider_that_never_answers() {
    use whisperspree_lib::asr::deepgram::StreamTimings;
    let connector = LiveLikeConnector::new([Ok(LiveLikeSocket {
        empty_polls_before_reply: usize::MAX,
        ..Default::default()
    })]);
    let mut recognizer = DeepgramEngine::new(connector, "k", DeepgramOptions::default())
        .with_timings(StreamTimings {
            finalize_timeout: std::time::Duration::from_millis(50),
            ..Default::default()
        });
    let (tx, _rx) = mpsc::channel(8);
    recognizer
        .start(AsrConfig::local("unused"), tx)
        .await
        .unwrap();
    recognizer.feed(&seconds(1)).unwrap();
    let result =
        tokio::time::timeout(std::time::Duration::from_secs(5), recognizer.finalize()).await;
    assert!(matches!(result, Ok(Err(Error::NetStream(_)))));
}

/// The TLS client must have a crypto provider compiled in; without one rustls
/// panics on the first `wss://` connect and cloud mode can never work.
#[tokio::test]
async fn tls_websocket_client_reports_handshake_failures_instead_of_panicking() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { drop(listener.accept().await) });
    let result = tokio_tungstenite::connect_async(format!("wss://{address}/v1/listen")).await;
    assert!(result.is_err(), "a dropped TLS handshake is an error");
}
