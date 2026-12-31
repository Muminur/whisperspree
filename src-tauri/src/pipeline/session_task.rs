//! Session-task composition for capture, VAD, ASR, and typed output events.
//!
//! This layer deliberately owns the asynchronous recognizer pump.  Platform
//! threads only hand it already-resampled PCM; they never call a recognizer or
//! mutate coordinator state from the audio callback.

use super::session_pump::{CapturePoller, FrameGate, SessionPump, TAIL_SAMPLES};
use crate::asr::{AsrConfig, AsrEvent, FinalTranscript, FinalizedSpeech, SpeechRecognizer};
use crate::audio::{level::AudioLevel, TARGET_SAMPLE_RATE_HZ};
use crate::error::Error;
use crate::ipc::events::WordTiming;
use tokio::sync::{mpsc, oneshot};

#[derive(Debug)]
pub enum SessionTaskEvent {
    Asr(AsrEvent),
    Final(FinalTranscript),
    Cancelled,
    SilenceOnly,
    Failed(Error),
}

/// One live utterance.  The owner must call `start` exactly once, then may
/// feed arbitrary capture batches until `stop` or `cancel` is selected.
pub struct SessionTask<R, G> {
    pump: SessionPump<R, G>,
    /// Unbounded on purpose: the owner reads it only between two calls, so a
    /// full channel would block the very call that has to return first.
    events: mpsc::UnboundedSender<SessionTaskEvent>,
    started: bool,
    forwarder: Option<tokio::task::JoinHandle<()>>,
    flush: Option<mpsc::Sender<oneshot::Sender<()>>>,
    speech_reported: bool,
    speech_observer: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    /// EC-1.1: what replaced recognizers had finalized; `samples` is where the
    /// current recognizer started.
    carried: FinalizedSpeech,
}

/// Full non-real-time capture composition. It drains the CPAL consumer through
/// the stateful resampler/ring, forwards the resulting 16 kHz batches into the
/// VAD/ASR pump, and retains only the bounded release tail.
pub struct LiveCaptureSession<R, G> {
    capture: CapturePoller,
    task: SessionTask<R, G>,
    tail: Vec<f32>,
    releasing: bool,
}

impl<R: SpeechRecognizer, G: FrameGate> LiveCaptureSession<R, G> {
    pub fn new(capture: CapturePoller, task: SessionTask<R, G>) -> Self {
        Self {
            capture,
            task,
            tail: Vec::new(),
            releasing: false,
        }
    }

    pub async fn start(&mut self, config: AsrConfig) -> Result<(), Error> {
        self.task.start(config).await
    }

    pub fn poll(&mut self, now: std::time::Instant) -> Result<(), Error> {
        self.poll_with_level(now).map(|_| ())
    }

    pub fn poll_with_level(
        &mut self,
        now: std::time::Instant,
    ) -> Result<Option<AudioLevel>, Error> {
        let (samples, level) = self.capture.poll_with_level(now);
        if let Some(samples) = samples {
            if self.releasing {
                self.extend_tail(&samples);
            } else {
                self.task.push_samples(&samples)?;
            }
        }
        Ok(level)
    }

    /// SM-4 keeps the first 300 ms after the release.
    fn extend_tail(&mut self, samples: &[f32]) {
        let room = TAIL_SAMPLES.saturating_sub(self.tail.len());
        self.tail
            .extend_from_slice(&samples[..samples.len().min(room)]);
    }

    /// EC-1.1: ends a dead recognizer and returns the segments it finalized.
    /// All its events are published before this returns.
    pub async fn retire_recognizer(&mut self) -> &[String] {
        let covered = self.task.retire_recognizer().await;
        let covered = usize::try_from(covered)
            .unwrap_or(usize::MAX)
            .min(self.tail.len());
        self.tail.drain(..covered);
        &self.task.carried.segments
    }

    /// EC-1.1: continue this utterance with another recognizer, after
    /// [`Self::retire_recognizer`]. Works while listening and also after a
    /// failed `stop`, which can then be repeated.
    pub async fn switch_recognizer(
        &mut self,
        recognizer: R,
        config: AsrConfig,
    ) -> Result<(), Error> {
        self.task.switch_recognizer(recognizer, config).await
    }

    /// Enter tail mode. Audio captured before this moment is still speech and
    /// goes through the pump, not into the tail.
    pub fn begin_release(&mut self, now: std::time::Instant) -> Result<(), Error> {
        let flushed = self.poll(now);
        self.releasing = true;
        self.tail.clear();
        flushed
    }

    pub async fn service(&mut self) -> Result<(), Error> {
        self.task.service().await
    }

    pub async fn stop(&mut self) -> Result<FinalTranscript, Error> {
        if let Some(rest) = self.capture.finish() {
            self.extend_tail(&rest);
        }
        // The tail stays available: after a lost stream the same audio is
        // finalized again by another recognizer.
        self.task.stop(&self.tail).await
    }

    pub async fn cancel(&mut self) -> Result<(), Error> {
        self.tail.clear();
        self.task.cancel().await
    }

    pub async fn fail(&mut self, error: Error) {
        self.task.fail(error).await;
    }
}

impl<R: SpeechRecognizer, G: FrameGate> SessionTask<R, G> {
    pub fn new(recognizer: R, gate: G, events: mpsc::UnboundedSender<SessionTaskEvent>) -> Self {
        Self {
            pump: SessionPump::new(recognizer, gate),
            events,
            started: false,
            forwarder: None,
            flush: None,
            speech_reported: false,
            speech_observer: None,
            carried: FinalizedSpeech::default(),
        }
    }

    pub async fn start(&mut self, config: AsrConfig) -> Result<(), Error> {
        if self.started {
            return Err(Error::IllegalTransition("session already started".into()));
        }
        let (asr_tx, asr_rx) = mpsc::channel(32);
        self.pump.start(config, asr_tx).await?;
        self.started = true;
        self.speech_reported = false;
        self.spawn_forwarder(asr_rx);
        Ok(())
    }

    /// EC-1.1: ends a dead recognizer but keeps what it finalized. Returns how
    /// much of the release tail that covers.
    pub async fn retire_recognizer(&mut self) -> u64 {
        let finalized = self.pump.recognizer_mut().finalized();
        self.pump.recognizer_mut().abort().await;
        self.flush_forwarder().await;
        let handover = self.pump.hand_over(finalized.samples);
        self.carried
            .segments
            .extend(finalized.segments.iter().filter_map(|segment| {
                let segment = segment.trim();
                (!segment.is_empty()).then(|| segment.to_owned())
            }));
        let words = shifted(finalized.words, self.carried.samples);
        self.carried.words.extend(words);
        self.carried.samples += handover.replay_from + handover.tail_covered;
        handover.tail_covered
    }

    /// EC-1.1: replace a retired recognizer. The new one first hears the gated
    /// audio without a final result; capture and VAD state are kept.
    pub async fn switch_recognizer(
        &mut self,
        recognizer: R,
        config: AsrConfig,
    ) -> Result<(), Error> {
        *self.pump.recognizer_mut() = recognizer;
        let (asr_tx, asr_rx) = mpsc::channel(32);
        if self.started {
            self.pump.recognizer_mut().start(config, asr_tx).await?;
        } else {
            self.pump.start(config, asr_tx).await?;
            self.started = true;
        }
        self.spawn_forwarder(asr_rx);
        let utterance = self.pump.utterance_samples().to_vec();
        self.pump.recognizer_mut().feed(&utterance)
    }

    fn spawn_forwarder(&mut self, mut asr_rx: mpsc::Receiver<AsrEvent>) {
        let events = self.events.clone();
        let (flush_tx, mut flush_rx) = mpsc::channel::<oneshot::Sender<()>>(1);
        self.flush = Some(flush_tx);
        self.forwarder = Some(tokio::spawn(async move {
            loop {
                tokio::select! {
                    event = asr_rx.recv() => {
                        let Some(event) = event else { break };
                        if events.send(SessionTaskEvent::Asr(event)).is_err() {
                            break;
                        }
                    }
                    ack = flush_rx.recv() => {
                        let Some(ack) = ack else { break };
                        while let Ok(event) = asr_rx.try_recv() {
                            if events.send(SessionTaskEvent::Asr(event)).is_err() {
                                break;
                            }
                        }
                        let _ = ack.send(());
                        break;
                    }
                }
            }
        }));
    }

    async fn flush_forwarder(&mut self) {
        if let Some(flush) = self.flush.take() {
            let (ack_tx, ack_rx) = oneshot::channel();
            let sent = flush.send(ack_tx).await.is_ok();
            // A forwarder that ends by itself (a recognizer may close its
            // event channel when it finishes) can miss a request sent at that
            // moment. The request, and with it the acknowledgement this waits
            // for, is only dropped once this last sender is gone.
            drop(flush);
            if sent {
                let _ = ack_rx.await;
            }
        }
        if let Some(forwarder) = self.forwarder.take() {
            let _ = forwarder.await;
        }
    }

    pub fn push_samples(&mut self, samples: &[f32]) -> Result<(), Error> {
        if !self.started {
            return Err(Error::IllegalTransition(
                "audio before session start".into(),
            ));
        }
        self.pump.push_samples(samples)?;
        if self.pump.speech_observed() && !self.speech_reported {
            self.speech_reported = true;
            if let Some(observer) = &self.speech_observer {
                observer();
            }
        }
        Ok(())
    }

    pub fn set_speech_observer(&mut self, observer: std::sync::Arc<dyn Fn() + Send + Sync>) {
        self.speech_observer = Some(observer);
    }

    pub async fn service(&mut self) -> Result<(), Error> {
        if !self.started {
            return Err(Error::IllegalTransition(
                "service before session start".into(),
            ));
        }
        self.pump.service().await
    }

    pub async fn stop(&mut self, tail: &[f32]) -> Result<FinalTranscript, Error> {
        if !self.started {
            return Err(Error::IllegalTransition("stop before session start".into()));
        }
        let silence_only = self.pump.is_silence_only();
        let result = self
            .pump
            .finalize_with_tail(&tail[..tail.len().min(TAIL_SAMPLES)])
            .await;
        self.started = false;
        self.speech_reported = false;
        self.flush_forwarder().await;
        match result {
            Ok(transcript) => {
                let transcript = self.with_carried(transcript);
                // Noise can pass the VAD and still contain no words.
                let event = if silence_only || transcript.text.trim().is_empty() {
                    SessionTaskEvent::SilenceOnly
                } else {
                    SessionTaskEvent::Final(transcript.clone())
                };
                self.events
                    .send(event)
                    .map_err(|_| Error::DbIo("session event receiver dropped".into()))?;
                Ok(transcript)
            }
            Err(error) => {
                let _ = self.events.send(SessionTaskEvent::Failed(error.clone()));
                Err(error)
            }
        }
    }

    /// The transcript of the whole utterance, across a recognizer change.
    fn with_carried(&self, last: FinalTranscript) -> FinalTranscript {
        if self.carried.segments.is_empty() {
            return last;
        }
        let mut text = self.carried.segments.join(" ");
        if !last.text.trim().is_empty() {
            text.push(' ');
            text.push_str(last.text.trim());
        }
        let mut words = self.carried.words.clone();
        words.extend(shifted(last.words, self.carried.samples));
        FinalTranscript {
            text,
            words,
            language: last.language,
        }
    }

    pub async fn cancel(&mut self) -> Result<(), Error> {
        if self.started {
            self.pump.abort().await;
            self.started = false;
        }
        self.speech_reported = false;
        self.flush_forwarder().await;
        self.events
            .send(SessionTaskEvent::Cancelled)
            .map_err(|_| Error::DbIo("session event receiver dropped".into()))
    }

    /// Abort a live session after a capture/VAD/ASR polling failure and retain
    /// the failure as the terminal task event. This path deliberately avoids
    /// emitting `Cancelled`; the owner publishes the error lifecycle instead.
    pub async fn fail(&mut self, error: Error) {
        if self.started {
            self.pump.abort().await;
            self.started = false;
        }
        self.speech_reported = false;
        self.flush_forwarder().await;
        let _ = self.events.send(SessionTaskEvent::Failed(error));
    }
}

/// Word times of a recognizer that started `samples` into the utterance.
fn shifted(words: Vec<WordTiming>, samples: u64) -> impl Iterator<Item = WordTiming> {
    let offset = u32::try_from(samples * 1_000 / u64::from(TARGET_SAMPLE_RATE_HZ));
    let offset = offset.unwrap_or(u32::MAX);
    words.into_iter().map(move |word| WordTiming {
        s: word.s.saturating_add(offset),
        e: word.e.saturating_add(offset),
        ..word
    })
}
