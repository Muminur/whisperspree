//! Session-task audio/VAD/ASR pump (FR-1.1, §5.3–§5.4).

use crate::{
    asr::{AsrConfig, AsrEvent, FinalTranscript, SpeechRecognizer},
    audio::{
        capture::CaptureProcessor,
        level::AudioLevel,
        ring_buffer::AudioRingBuffer,
        vad::{VadDecision, VadSegmenter, VAD_FRAME_SAMPLES},
        TARGET_SAMPLE_RATE_HZ,
    },
    error::Error,
};
use std::collections::VecDeque;
use tokio::sync::mpsc;

/// Maximum release tail accepted by SM-4.
pub const TAIL_SAMPLES: usize = TARGET_SAMPLE_RATE_HZ as usize * 300 / 1_000;

/// Non-real-time bridge from the CPAL SPSC queue into the session pump. It
/// owns the stateful resampler and bounded decoder ring; callers invoke it on
/// the Tokio session task, never from the audio callback.
pub struct CapturePoller {
    processor: CaptureProcessor,
    ring: AudioRingBuffer,
}

impl CapturePoller {
    pub fn new(processor: CaptureProcessor, ring_capacity_samples: usize) -> Self {
        Self {
            processor,
            ring: AudioRingBuffer::new(ring_capacity_samples),
        }
    }

    pub fn poll(&mut self, now: std::time::Instant) -> Option<Vec<f32>> {
        self.poll_with_level(now).0
    }

    pub fn poll_with_level(
        &mut self,
        now: std::time::Instant,
    ) -> (Option<Vec<f32>>, Option<AudioLevel>) {
        let level = self.processor.poll(now, &mut self.ring);
        (self.take_samples(), level)
    }

    /// The end of the capture, still held by the resampler. Call once no more
    /// audio will be polled.
    pub fn finish(&mut self) -> Option<Vec<f32>> {
        self.processor.finish(&mut self.ring);
        self.take_samples()
    }

    fn take_samples(&mut self) -> Option<Vec<f32>> {
        (!self.ring.is_empty()).then(|| self.ring.pop_frames(self.ring.len()))
    }
}

/// A small testable boundary around the VAD classifier. Production uses the
/// WebRTC segmenter; fixture tests can script decisions without depending on
/// host audio classification.
pub trait FrameGate {
    fn classify(&mut self, frame: &[f32]) -> Result<VadDecision, Error>;
    fn is_silence_only(&self) -> bool {
        false
    }
}

impl FrameGate for VadSegmenter {
    fn classify(&mut self, frame: &[f32]) -> Result<VadDecision, Error> {
        self.process_frame(frame)
            .map_err(|error| Error::AsrLoad(format!("VAD rejected audio frame: {error:?}")))
    }

    fn is_silence_only(&self) -> bool {
        VadSegmenter::is_silence_only(self)
    }
}

/// One session-task owner. It never runs on the CPAL callback: callers drain
/// capture samples on the Tokio session task and pass them here in batches.
pub struct SessionPump<R, G> {
    recognizer: R,
    gate: G,
    pending_samples: Vec<f32>,
    pre_speech: VecDeque<Vec<f32>>,
    /// Non-speech frames seen since the last speech frame of the open
    /// utterance. They are fed once speech resumes, so the recognizer never
    /// hears a hole inside a word, and dropped if the endpoint fires instead.
    held_non_speech: Vec<f32>,
    in_speech: bool,
    speech_observed: bool,
    started: bool,
    /// EC-1.1: every gated frame actually fed to the recognizer, capped to the
    /// newest 30 s so a mid-session cloud->local swap can replay the utterance
    /// without unbounded memory.
    utterance: Vec<f32>,
    /// All gated samples since the current recognizer started.
    gated_samples: u64,
    /// EC-1.1: the pauses inside `utterance`, whose silence the gate dropped:
    /// (position in gated samples, milliseconds told to the recognizer). A
    /// pause leaves with the speech before it, so this is bounded like the
    /// buffer: every entry has speech of its own behind it.
    pauses: VecDeque<(u64, u32)>,
}

/// Where a replacement recognizer picks up the utterance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handover {
    /// Position of the first replayed sample, on the predecessor's timeline.
    pub replay_from: u64,
    /// Samples at the start of the release tail that are already transcribed.
    pub tail_covered: u64,
}

/// 30 s of 16 kHz mono — the EC-1.1 replay ceiling.
const MAX_UTTERANCE_SAMPLES: usize = 16_000 * 30;
/// How far the replay buffer overshoots the ceiling before it is trimmed, so
/// that 30 s of audio is not shifted for every 30 ms frame.
const UTTERANCE_TRIM_SAMPLES: usize = 16_000;
/// The silence all pauses of one EC-1.1 replay stand for, at most. With the
/// 30 s of retained speech a replay is then at most 45 s of audio, which
/// leaves a recognizer that gives up at 60 s of unprocessed audio (tinyasr)
/// room for what is said while it catches up.
const MAX_REPLAY_SILENCE_MS: u32 = 15_000;

impl<R: SpeechRecognizer, G: FrameGate> SessionPump<R, G> {
    pub fn new(recognizer: R, gate: G) -> Self {
        Self {
            recognizer,
            gate,
            pending_samples: Vec::new(),
            pre_speech: VecDeque::with_capacity(3),
            held_non_speech: Vec::new(),
            in_speech: false,
            speech_observed: false,
            started: false,
            utterance: Vec::new(),
            gated_samples: 0,
            pauses: VecDeque::new(),
        }
    }

    pub async fn start(
        &mut self,
        config: AsrConfig,
        events: mpsc::Sender<AsrEvent>,
    ) -> Result<(), Error> {
        self.recognizer.start(config, events).await?;
        self.clear_buffers();
        self.speech_observed = false;
        self.started = true;
        Ok(())
    }

    /// Append 16 kHz mono samples and process every complete 30 ms frame.
    /// Partial frames remain owned by the session task for the next poll.
    pub fn push_samples(&mut self, samples: &[f32]) -> Result<(), Error> {
        if !self.started {
            return Err(Error::IllegalTransition(
                "audio before recognizer start".into(),
            ));
        }
        self.pending_samples.extend_from_slice(samples);
        // Frames are read in place and the buffer is compacted once: shifting
        // the backlog after every frame is quadratic for a long one.
        let mut pending = std::mem::take(&mut self.pending_samples);
        let mut consumed = 0;
        let result = pending
            .chunks_exact(VAD_FRAME_SAMPLES)
            .try_for_each(|frame| {
                consumed += frame.len();
                self.process_frame(frame)
            });
        pending.drain(..consumed);
        self.pending_samples = pending;
        result
    }

    pub async fn service(&mut self) -> Result<(), Error> {
        if !self.started {
            return Err(Error::IllegalTransition(
                "service before recognizer start".into(),
            ));
        }
        self.recognizer.service().await
    }

    fn process_frame(&mut self, frame: &[f32]) -> Result<(), Error> {
        let decision = self.gate.classify(frame)?;
        match decision {
            VadDecision::Suppress if !self.in_speech => {
                if self.pre_speech.len() == 3 {
                    self.pre_speech.pop_front();
                }
                self.pre_speech.push_back(frame.to_vec());
            }
            VadDecision::SpeechStarted { buffered_frames } => {
                self.in_speech = true;
                self.speech_observed = true;
                let buffered_frames = buffered_frames.saturating_sub(1) as usize;
                let skip = self.pre_speech.len().saturating_sub(buffered_frames);
                let mut onset: Vec<f32> = self.pre_speech.drain(..).skip(skip).flatten().collect();
                onset.extend_from_slice(frame);
                self.feed_gated(&onset)?;
            }
            VadDecision::Feed => {
                self.in_speech = true;
                self.speech_observed = true;
                self.held_non_speech.extend_from_slice(frame);
                self.feed_held()?;
            }
            VadDecision::Endpoint => {
                self.in_speech = false;
                self.pre_speech.clear();
                self.held_non_speech.clear();
                let silence_ms = crate::audio::vad::ENDPOINT_SILENCE_MS;
                self.pauses.push_back((self.gated_samples, silence_ms));
                self.recognizer.endpoint_silence(silence_ms)?;
            }
            VadDecision::Suppress => self.held_non_speech.extend_from_slice(frame),
        }
        Ok(())
    }

    /// Delivers utterance audio to the replay buffer and the recognizer. All of
    /// it is retained first: whatever a dying recognizer refuses is replayed.
    fn feed_gated(&mut self, samples: &[f32]) -> Result<(), Error> {
        self.retain_utterance(samples);
        samples
            .chunks(VAD_FRAME_SAMPLES)
            .try_for_each(|frame| self.recognizer.feed(frame))
    }

    fn feed_held(&mut self) -> Result<(), Error> {
        let mut held = std::mem::take(&mut self.held_non_speech);
        let result = self.feed_gated(&held);
        held.clear();
        self.held_non_speech = held;
        result
    }

    /// The tail continues exactly where polling stopped, so everything still
    /// buffered goes first: the quiet frames of an open utterance, a word too
    /// young for the VAD, and the unfinished frame.
    fn feed_buffered(&mut self) -> Result<(), Error> {
        let mut buffered: Vec<f32> = self.pre_speech.drain(..).flatten().collect();
        buffered.append(&mut self.held_non_speech);
        buffered.append(&mut self.pending_samples);
        self.feed_gated(&buffered)
    }

    fn clear_buffers(&mut self) {
        self.pending_samples.clear();
        self.pre_speech.clear();
        self.held_non_speech.clear();
        self.in_speech = false;
    }

    /// Ends the current utterance; further audio needs a new `start`.
    fn close(&mut self) {
        self.started = false;
        self.clear_buffers();
    }

    /// EC-1.1 replay buffer: the gated frames the current recognizer received.
    pub fn utterance_samples(&self) -> &[f32] {
        let start = self.utterance.len().saturating_sub(MAX_UTTERANCE_SAMPLES);
        &self.utterance[start..]
    }

    /// EC-1.1: drops the start of the replay buffer, of which the recognizer
    /// already transcribed the first `covered` samples it was fed.
    pub fn hand_over(&mut self, covered: u64) -> Handover {
        let open = self.gated_samples.saturating_sub(covered);
        let kept = usize::try_from(open)
            .unwrap_or(usize::MAX)
            .min(self.utterance_samples().len());
        let handover = Handover {
            replay_from: self.gated_samples - kept as u64,
            tail_covered: covered.saturating_sub(self.gated_samples),
        };
        if open > kept as u64 {
            tracing::warn!(
                lost_samples = open - kept as u64,
                "the replay buffer no longer holds all unrecognized speech"
            );
        }
        self.utterance.drain(..self.utterance.len() - kept);
        // The pauses move with the audio; one at or before the new start
        // belongs to speech the successor does not hear.
        let dropped = self.gated_samples - kept as u64;
        self.pauses.retain_mut(|(position, _)| {
            let kept = *position > dropped;
            *position = position.saturating_sub(dropped);
            kept
        });
        self.gated_samples = kept as u64;
        handover
    }

    /// EC-1.1: lets the current recognizer hear the retained utterance as
    /// its predecessor did: the speech in order, and between two phrases the
    /// `endpoint_silence` that stands for the pause the gate dropped. Without
    /// the pauses a streaming recognizer hears the phrases butted together.
    ///
    /// The replay arrives at once, so all of it waits for the recognizer,
    /// and a streaming one takes each pause as that much silence. Together
    /// the pauses stand for at most [`MAX_REPLAY_SILENCE_MS`]: when there are
    /// more than fit, each one is replayed equally shorter.
    pub fn replay_utterance(&mut self) -> Result<(), Error> {
        let start = self.utterance.len().saturating_sub(MAX_UTTERANCE_SAMPLES);
        let audio = &self.utterance[start..];
        let first = self.gated_samples - audio.len() as u64;
        // A pause at the very start has no speech before it anymore.
        let replayed = |&(position, silence_ms): &(u64, u32)| {
            let end = position.checked_sub(first).filter(|end| *end > 0)?;
            Some((end, silence_ms))
        };
        let pauses = self.pauses.iter().filter_map(replayed).count();
        let longest = MAX_REPLAY_SILENCE_MS / u32::try_from(pauses).unwrap_or(u32::MAX).max(1);
        let mut fed = 0;
        for (end, silence_ms) in self.pauses.iter().filter_map(replayed) {
            let end = usize::try_from(end).unwrap_or(usize::MAX).min(audio.len());
            if end > fed {
                self.recognizer.feed(&audio[fed..end])?;
                fed = end;
            }
            self.recognizer.endpoint_silence(silence_ms.min(longest))?;
        }
        if fed < audio.len() {
            self.recognizer.feed(&audio[fed..])?;
        }
        Ok(())
    }

    /// EC-1.1 seam: replace the recognizer mid-session (cloud drop -> local).
    pub fn recognizer_mut(&mut self) -> &mut R {
        &mut self.recognizer
    }

    fn retain_utterance(&mut self, frame: &[f32]) {
        self.gated_samples += frame.len() as u64;
        self.utterance.extend_from_slice(frame);
        let excess = self.utterance.len().saturating_sub(MAX_UTTERANCE_SAMPLES);
        if excess > UTTERANCE_TRIM_SAMPLES {
            self.utterance.drain(..excess);
            let first = self.gated_samples - self.utterance.len() as u64;
            while self.pauses.front().is_some_and(|(at, _)| *at <= first) {
                self.pauses.pop_front();
            }
        }
    }

    pub fn speech_observed(&self) -> bool {
        self.speech_observed
    }

    /// Feed up to 300 ms of release tail directly to the recognizer, then
    /// drain its final transcript. Tail audio is intentionally exempt from
    /// VAD gating per SM-4.
    pub async fn finalize_with_tail(
        &mut self,
        tail_samples: &[f32],
    ) -> Result<FinalTranscript, Error> {
        if !self.started {
            return Err(Error::IllegalTransition(
                "finalize before recognizer start".into(),
            ));
        }
        if self.gate.is_silence_only() {
            self.recognizer.abort().await;
            self.close();
            return Ok(FinalTranscript {
                text: String::new(),
                words: Vec::new(),
                language: None,
            });
        }
        let accepted = tail_samples.len().min(TAIL_SAMPLES);
        let fed = self.feed_buffered().and_then(|()| {
            tail_samples[..accepted]
                .chunks(VAD_FRAME_SAMPLES)
                .try_for_each(|chunk| self.recognizer.feed(chunk))
        });
        if let Err(error) = fed {
            self.recognizer.abort().await;
            self.close();
            return Err(error);
        }
        let result = self.recognizer.finalize().await;
        self.close();
        result
    }

    pub fn is_silence_only(&self) -> bool {
        self.gate.is_silence_only()
    }

    pub async fn abort(&mut self) {
        self.recognizer.abort().await;
        self.close();
    }
}

/// Convenience constructor for the production WebRTC VAD gate.
pub fn local_vad_gate() -> VadSegmenter {
    VadSegmenter::new()
}
