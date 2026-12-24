//! T1.1 capture-facing helpers.
//!
//! The CPAL callback is deliberately limited to an allocation-free, lock-free
//! hand-off. Resampling and `AudioRingBuffer` ownership stay on the session
//! task, where the existing helpers may allocate safely.

use std::{
    cell::UnsafeCell,
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    Sample, SampleFormat, Stream, StreamConfig,
};
use serde::{Deserialize, Serialize};

use super::{
    level::{calculate_level, should_emit_level, AudioLevel},
    resample::StreamingResampler,
    ring_buffer::AudioRingBuffer,
};

/// Publicly exposed input-device shape (`list_input_devices` RPC payload).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioInputDevice {
    pub id: String,
    pub name: String,
    pub default: bool,
}

/// Queue headroom of a dictation session. The stream is opened before the
/// engine is set up and nothing polls until the model has loaded, so the queue
/// must hold all of that audio. It stays below the session's 10 s decoder ring,
/// which receives the whole backlog in one poll.
pub const CAPTURE_QUEUE_HEADROOM: Duration = Duration::from_secs(8);

/// Size of the callback queue. The queue holds native-rate mono frames, so a
/// [`Duration`] is resolved against the device's sample rate once the device is
/// known and buys the same headroom at 16 kHz and at 192 kHz.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueCapacity {
    /// A fixed number of native-rate frames.
    Frames(usize),
    /// Enough native-rate frames to hold this much audio.
    Duration(Duration),
}

impl QueueCapacity {
    /// Number of frames to allocate for a device running at `sample_rate_hz`
    /// (never zero).
    pub fn frames(self, sample_rate_hz: u32) -> usize {
        let frames = match self {
            Self::Frames(frames) => frames,
            Self::Duration(duration) => {
                let frames =
                    (duration.as_nanos() * u128::from(sample_rate_hz)).div_ceil(1_000_000_000);
                usize::try_from(frames).unwrap_or(usize::MAX)
            }
        };
        frames.max(1)
    }
}

impl From<usize> for QueueCapacity {
    fn from(frames: usize) -> Self {
        Self::Frames(frames)
    }
}

impl From<Duration> for QueueCapacity {
    fn from(duration: Duration) -> Self {
        Self::Duration(duration)
    }
}

/// Channels at least 30 dB below the loudest one carry no microphone signal.
const DEAD_CHANNEL_ENERGY_RATIO: f32 = 1.0e-3;
/// A sum of all channels holding less than this share of their energy means
/// they cancel each other: one of them is wired with inverted polarity.
const CANCELLED_MIX_ENERGY_RATIO: f32 = 1.0e-2;
/// Devices with more channels than the mask holds are averaged as a whole.
const MAX_MASKED_CHANNELS: usize = u64::BITS as usize;

/// Picks the channels of one callback buffer to average into mono, as a bit
/// mask (`None`: all of them). A plain average would divide a microphone on one
/// input of an N-input device by N, and cancel an inverted pair to silence.
/// Allocation-free.
fn downmix_mask<T>(input: &[T], channels: usize) -> Option<u64>
where
    T: Sample,
    f32: cpal::FromSample<T>,
{
    if !(2..=MAX_MASKED_CHANNELS).contains(&channels) {
        return None;
    }

    let mut energy = [0.0_f32; MAX_MASKED_CHANNELS];
    let mut sum_energy = 0.0;
    for frame in input.chunks_exact(channels) {
        let mut sum = 0.0;
        for (total, sample) in energy.iter_mut().zip(frame) {
            let value = sample.to_sample::<f32>();
            *total += value * value;
            sum += value;
        }
        sum_energy += sum * sum;
    }

    let energy = &energy[..channels];
    let (mut loudest, mut peak) = (0, 0.0);
    for (index, &channel) in energy.iter().enumerate() {
        if channel > peak {
            (loudest, peak) = (index, channel);
        }
    }
    if sum_energy < energy.iter().sum::<f32>() * CANCELLED_MIX_ENERGY_RATIO {
        return Some(1 << loudest);
    }
    let live = energy
        .iter()
        .enumerate()
        .fold(0, |mask, (index, &channel)| {
            mask | u64::from(channel >= peak * DEAD_CHANNEL_ENERGY_RATIO) << index
        });
    Some(live)
}

/// Single-producer/single-consumer queue used between CPAL's real-time thread
/// and the session task. The producer drops new frames rather than blocking
/// when the consumer falls behind.
///
/// Exactly one producer may call [`Self::push_interleaved`] and exactly one
/// consumer may call [`Self::drain_into`]. Both operations are allocation-free.
struct CaptureQueue {
    samples: Box<[UnsafeCell<f32>]>,
    capacity: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
    dropped: AtomicUsize,
}

// SAFETY: entries are only written by the designated producer before `head` is
// published (Release), and only read by the designated consumer after observing
// `head` (Acquire). The consumer publishes `tail` after its reads (Release).
unsafe impl Sync for CaptureQueue {}

impl CaptureQueue {
    fn new(capacity_frames: usize) -> Self {
        assert!(
            capacity_frames > 0,
            "capture queue capacity must be non-zero"
        );
        let samples = std::iter::repeat_with(|| UnsafeCell::new(0.0))
            .take(capacity_frames)
            .collect();

        Self {
            samples,
            capacity: capacity_frames,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
        }
    }

    /// Converts interleaved input to mono and hands it to the session task.
    /// It does not allocate, lock, log, or invoke user code. The shared indices
    /// are read and published once per buffer, not once per frame.
    fn push_interleaved<T>(&self, input: &[T], channels: u16)
    where
        T: Sample,
        f32: cpal::FromSample<T>,
    {
        let channels = usize::from(channels.max(1));
        let mask = downmix_mask(input, channels);
        let mixed = mask.map_or(channels, |mask| mask.count_ones() as usize);

        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        let frames = input.len() / channels;
        let accepted = frames.min(self.capacity - head.wrapping_sub(tail));
        for (offset, frame) in input.chunks_exact(channels).take(accepted).enumerate() {
            let mut sum = 0.0;
            for (index, sample) in frame.iter().enumerate() {
                if mask.map_or(true, |mask| mask & (1 << index) != 0) {
                    sum += sample.to_sample::<f32>();
                }
            }
            let slot = head.wrapping_add(offset) % self.capacity;
            // SAFETY: the SPSC contract means this producer has exclusive access
            // to the free slots after `head` until it publishes the new head.
            unsafe { *self.samples[slot].get() = sum / mixed as f32 };
        }
        self.head
            .store(head.wrapping_add(accepted), Ordering::Release);

        if accepted < frames {
            self.dropped.fetch_add(frames - accepted, Ordering::Relaxed);
        }
    }

    /// Moves all currently available native-rate mono samples into a buffer
    /// owned by the non-real-time session task.
    fn drain_into(&self, output: &mut Vec<f32>) {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        output.extend((0..head.wrapping_sub(tail)).map(|offset| {
            let slot = tail.wrapping_add(offset) % self.capacity;
            // SAFETY: acquiring `head` observes the producer's write, and the
            // producer cannot reuse this slot until `tail` is published below.
            unsafe { *self.samples[slot].get() }
        }));
        self.tail.store(head, Ordering::Release);
    }

    fn dropped_frames(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// The sole handle that may write to a capture queue. It is moved into CPAL's
/// callback and intentionally has no `Clone` implementation.
pub struct CaptureProducer {
    queue: Arc<CaptureQueue>,
}

impl CaptureProducer {
    /// Converts interleaved samples to mono and enqueues them without
    /// allocation, locking, logging, or calling user code.
    pub fn push_interleaved<T>(&mut self, input: &[T], channels: u16)
    where
        T: Sample,
        f32: cpal::FromSample<T>,
    {
        self.queue.push_interleaved(input, channels);
    }
}

/// The sole handle that may drain capture frames. It is owned by the
/// non-real-time session task and deliberately has no `Clone` implementation.
pub struct CaptureConsumer {
    queue: Arc<CaptureQueue>,
}

impl CaptureConsumer {
    pub fn drain_into(&mut self, output: &mut Vec<f32>) {
        self.queue.drain_into(output);
    }

    pub fn dropped_frames(&self) -> usize {
        self.queue.dropped_frames()
    }
}

/// Creates the one producer and one consumer required by the capture queue.
/// Neither endpoint can be cloned, structurally preserving the SPSC invariant.
pub fn capture_queue(capacity_frames: usize) -> (CaptureProducer, CaptureConsumer) {
    let queue = Arc::new(CaptureQueue::new(capacity_frames));
    (
        CaptureProducer {
            queue: Arc::clone(&queue),
        },
        CaptureConsumer { queue },
    )
}

/// Non-real-time capture processing for the future session task. It drains the
/// callback queue, performs stateful 16 kHz resampling, appends to the decoder
/// ring, and returns an at-most-20-Hz level measurement.
pub struct CaptureProcessor {
    consumer: CaptureConsumer,
    resampler: StreamingResampler,
    native_frames: Vec<f32>,
    resampled_frames: Vec<f32>,
    last_level_at: Option<std::time::Instant>,
    /// Queue drops already reported to the log.
    reported_dropped_frames: usize,
}

impl CaptureProcessor {
    pub fn new(consumer: CaptureConsumer, input_rate_hz: u32) -> Self {
        Self {
            consumer,
            resampler: StreamingResampler::new(input_rate_hz),
            native_frames: Vec::new(),
            resampled_frames: Vec::new(),
            last_level_at: None,
            reported_dropped_frames: 0,
        }
    }

    pub fn poll(
        &mut self,
        now: std::time::Instant,
        decoder_ring: &mut AudioRingBuffer,
    ) -> Option<AudioLevel> {
        self.native_frames.clear();
        self.consumer.drain_into(&mut self.native_frames);
        self.report_dropped_frames();
        if self.native_frames.is_empty() {
            return None;
        }

        self.resampled_frames.clear();
        self.resampler
            .resample_into(&self.native_frames, &mut self.resampled_frames);
        if self.resampled_frames.is_empty() {
            return None;
        }

        decoder_ring.push_frames(&self.resampled_frames);
        if should_emit_level(now, self.last_level_at) {
            self.last_level_at = Some(now);
            Some(calculate_level(&self.resampled_frames))
        } else {
            None
        }
    }

    /// Moves what the resampler still holds into the ring. Call once no more
    /// audio will be polled, or the last few milliseconds never arrive.
    pub fn finish(&mut self, decoder_ring: &mut AudioRingBuffer) {
        self.resampled_frames.clear();
        self.resampler.finish(&mut self.resampled_frames);
        decoder_ring.push_frames(&self.resampled_frames);
    }

    /// Audio lost to a full queue is otherwise invisible: the transcript just
    /// starts late or has a gap.
    fn report_dropped_frames(&mut self) {
        let dropped = self.consumer.dropped_frames();
        if dropped > self.reported_dropped_frames {
            tracing::warn!(
                dropped_frames = dropped - self.reported_dropped_frames,
                "capture queue overflowed; audio was lost"
            );
            self.reported_dropped_frames = dropped;
        }
    }
}

/// An active CPAL input stream. Calling [`Self::stop`] or dropping this handle
/// stops capture. Its paired [`CaptureConsumer`] is owned by the session task.
pub struct CaptureStream {
    _stream: Stream,
    sample_rate_hz: u32,
    stream_error: Arc<AtomicBool>,
}

impl CaptureStream {
    pub fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    /// Returns whether CPAL reported a stream error. Session ownership maps
    /// this to the PRD's `MIC-DEV` transition in T1.5.
    pub fn has_stream_error(&self) -> bool {
        self.stream_error.load(Ordering::Acquire)
    }

    /// Explicit lifecycle endpoint; dropping the returned handle closes CPAL's
    /// stream immediately.
    pub fn stop(self) {}
}

/// Device IDs for the enumerated names: the name itself, suffixed `#n` for
/// repeats. Real names may contain `#`, so a suffix that spells another
/// device's name is skipped to keep IDs unique.
fn device_ids(names: &[String]) -> Vec<String> {
    let real_names: HashSet<&str> = names.iter().map(String::as_str).collect();
    let mut suffixes = HashMap::<&str, usize>::new();
    names
        .iter()
        .map(|name| match suffixes.get_mut(name.as_str()) {
            None => {
                suffixes.insert(name, 0);
                name.clone()
            }
            Some(suffix) => loop {
                *suffix += 1;
                let id = format!("{name}#{suffix}");
                if !real_names.contains(id.as_str()) {
                    break id;
                }
            },
        })
        .collect()
}

fn canonicalize_device_names(
    names: Vec<String>,
    default_name: Option<&str>,
) -> Vec<AudioInputDevice> {
    // cpal exposes no comparable device identity, so among identically named
    // devices the first one is flagged.
    let default_index = names
        .iter()
        .position(|name| default_name == Some(name.as_str()));

    let mut devices: Vec<AudioInputDevice> = device_ids(&names)
        .into_iter()
        .zip(names)
        .enumerate()
        .map(|(index, (id, name))| AudioInputDevice {
            id,
            name,
            default: default_index == Some(index),
        })
        .collect();

    devices.sort_by(|a, b| {
        use std::cmp::Ordering;

        match (a.default, b.default) {
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            _ => a.name.cmp(&b.name),
        }
    });

    devices
}

pub fn to_mono_f32<T>(input: &[T], channels: u16) -> Vec<f32>
where
    T: Sample,
    f32: cpal::FromSample<T>,
{
    if channels <= 1 {
        return input.iter().copied().map(Sample::to_sample).collect();
    }

    let channels = channels as usize;
    let frame_count = input.len() / channels;
    let mut out = Vec::with_capacity(frame_count);

    for frame in 0..frame_count {
        let base = frame * channels;
        let mut sum = 0.0f32;

        for ch in 0..channels {
            sum += input[base + ch].to_sample::<f32>();
        }

        out.push(sum / channels as f32);
    }

    out
}

/// Enumerate input devices from `cpal`, returning display-safe IDs and the
/// default-device flag.
pub fn list_input_devices() -> Result<Vec<AudioInputDevice>, String> {
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|device| device.name().ok());

    let names: Vec<String> = host
        .input_devices()
        .map_err(|error| error.to_string())?
        .filter_map(|device| device.name().ok())
        .collect();

    Ok(canonicalize_device_names(names, default_name.as_deref()))
}

/// Selects the requested input ID, or the enumerated default when no explicit
/// selection is configured. Kept pure so device preference behavior is tested
/// without requiring a microphone.
pub fn select_input_device_id(
    devices: &[AudioInputDevice],
    requested_id: Option<&str>,
) -> Result<String, String> {
    if let Some(id) = requested_id {
        return devices
            .iter()
            .find(|device| device.id == id)
            .map(|device| device.id.clone())
            .ok_or_else(|| format!("input device '{id}' is unavailable"));
    }

    devices
        .iter()
        .find(|device| device.default)
        .or_else(|| devices.first())
        .map(|device| device.id.clone())
        .ok_or_else(|| "no input devices are available".to_string())
}

/// Opens and starts a real CPAL input stream. The callback only normalizes to
/// mono and copies into its [`CaptureProducer`]; it intentionally performs no
/// resampling, allocation, locking, or logging. `queue_capacity` is either a
/// native-rate frame count or a [`Duration`] (see [`QueueCapacity`]).
pub fn open_input_stream(
    requested_device_id: Option<&str>,
    queue_capacity: impl Into<QueueCapacity>,
) -> Result<(CaptureStream, CaptureConsumer), String> {
    let host = cpal::default_host();
    let device = resolve_input_device(&host, requested_device_id)?;
    let device_name = device.name().unwrap_or_else(|_| "input device".to_string());
    let supported = device
        .default_input_config()
        .map_err(|error| format!("could not open {device_name}: {error}"))?;
    let sample_rate_hz = supported.sample_rate().0;
    let config: StreamConfig = supported.config();
    let (producer, consumer) = capture_queue(queue_capacity.into().frames(sample_rate_hz));
    let stream_error = Arc::new(AtomicBool::new(false));

    let stream = match supported.sample_format() {
        SampleFormat::F32 => build_stream::<f32>(&device, &config, producer, &stream_error),
        SampleFormat::I16 => build_stream::<i16>(&device, &config, producer, &stream_error),
        SampleFormat::U16 => build_stream::<u16>(&device, &config, producer, &stream_error),
        format => return Err(format!("unsupported input sample format: {format:?}")),
    }?;
    stream
        .play()
        .map_err(|error| format!("could not start {device_name}: {error}"))?;

    Ok((
        CaptureStream {
            _stream: stream,
            sample_rate_hz,
            stream_error,
        },
        consumer,
    ))
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    mut producer: CaptureProducer,
    stream_error: &Arc<AtomicBool>,
) -> Result<Stream, String>
where
    T: Sample + cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    let stream_error_callback = Arc::clone(stream_error);
    let channels = config.channels;
    device
        .build_input_stream(
            config,
            move |data: &[T], _| producer.push_interleaved(data, channels),
            move |_| stream_error_callback.store(true, Ordering::Release),
            None,
        )
        .map_err(|error| error.to_string())
}

fn resolve_input_device(
    host: &cpal::Host,
    requested_device_id: Option<&str>,
) -> Result<cpal::Device, String> {
    let Some(requested_id) = requested_device_id else {
        return host
            .default_input_device()
            .ok_or_else(|| "no default input device is available".to_string());
    };

    let mut devices: Vec<cpal::Device> = host
        .input_devices()
        .map_err(|error| error.to_string())?
        .collect();
    find_device_index(devices.iter().map(DeviceTrait::name), requested_id)
        .map(|index| devices.swap_remove(index))
        .ok_or_else(|| format!("input device '{requested_id}' is unavailable"))
}

/// Position of the device with `requested_id` among the enumerated names.
/// Devices whose name cannot be read are skipped, exactly as
/// [`list_input_devices`] skips them.
fn find_device_index<E>(
    names: impl Iterator<Item = Result<String, E>>,
    requested_id: &str,
) -> Option<usize> {
    let (positions, names): (Vec<usize>, Vec<String>) = names
        .enumerate()
        .filter_map(|(position, name)| name.ok().map(|name| (position, name)))
        .unzip();
    let found = device_ids(&names)
        .iter()
        .position(|id| id == requested_id)?;
    Some(positions[found])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fr_1_1_capture_to_mono_f32_stereo_averages_channels() {
        let raw = [30000i16, 10000, -20000, -10000, 5000, 7000];
        let mono = to_mono_f32(&raw, 2);

        let expected0 = (raw[0].to_sample::<f32>() + raw[1].to_sample::<f32>()) / 2.0;
        let expected1 = (raw[2].to_sample::<f32>() + raw[3].to_sample::<f32>()) / 2.0;
        let expected2 = (raw[4].to_sample::<f32>() + raw[5].to_sample::<f32>()) / 2.0;

        assert_eq!(mono.len(), 3);
        assert!((mono[0] - expected0).abs() < 0.0001);
        assert!((mono[1] - expected1).abs() < 0.0001);
        assert!((mono[2] - expected2).abs() < 0.0001);
    }

    #[test]
    fn fr_1_1_list_input_devices_dedupes_duplicate_names_and_marks_default() {
        let names = vec![
            "Studio Mic".to_string(),
            "Studio Mic".to_string(),
            "Headset".to_string(),
        ];

        let devices = canonicalize_device_names(names, Some("Studio Mic"));
        assert_eq!(devices.len(), 3);
        assert_eq!(devices[0].id, "Studio Mic");
        assert_eq!(devices[1].id, "Headset");
        assert_eq!(devices[2].id, "Studio Mic#1");

        assert!(devices[0].default);
        assert!(!devices[1].default);
        assert!(!devices[2].default);
    }

    #[test]
    fn fr_1_1_device_names_containing_a_hash_are_kept_whole_and_get_unique_ids() {
        let devices = canonicalize_device_names(
            vec!["USB Audio #2".to_string(), "Built-in".to_string()],
            Some("USB Audio #2"),
        );
        assert_eq!(devices[0].id, "USB Audio #2");
        assert_eq!(devices[0].name, "USB Audio #2");
        assert!(devices[0].default);

        let names = ["Mic", "Mic", "Mic#1"].map(String::from).to_vec();
        let devices = canonicalize_device_names(names, None);
        let mut listed: Vec<(&str, &str)> = devices
            .iter()
            .map(|device| (device.id.as_str(), device.name.as_str()))
            .collect();
        listed.sort_unstable();
        // The device really called "Mic#1" keeps that ID; the repeat skips it.
        assert_eq!(
            listed,
            [("Mic", "Mic"), ("Mic#1", "Mic#1"), ("Mic#2", "Mic")]
        );
    }

    #[test]
    fn fr_1_1_every_listed_device_id_selects_its_own_device() {
        let names = ["Mic", "Mic", "Mic#1"];
        for (id, position) in [("Mic", 0), ("Mic#2", 1), ("Mic#1", 2)] {
            let enumerated = names.iter().map(|name| Ok::<_, ()>(name.to_string()));
            assert_eq!(find_device_index(enumerated, id), Some(position), "{id}");
        }
    }

    #[test]
    fn fr_1_1_a_device_with_an_unreadable_name_does_not_block_selection() {
        let names = [
            Err("disconnected"),
            Ok("USB Microphone".to_string()),
            Ok("USB Microphone".to_string()),
        ];
        assert_eq!(
            find_device_index(names.clone().into_iter(), "USB Microphone"),
            Some(1)
        );
        assert_eq!(
            find_device_index(names.into_iter(), "USB Microphone#1"),
            Some(2)
        );
    }

    #[test]
    fn fr_1_1_selected_device_id_prefers_requested_input() {
        let devices = vec![
            AudioInputDevice {
                id: "Built-in Microphone".to_string(),
                name: "Built-in Microphone".to_string(),
                default: true,
            },
            AudioInputDevice {
                id: "USB Microphone".to_string(),
                name: "USB Microphone".to_string(),
                default: false,
            },
        ];

        assert_eq!(
            select_input_device_id(&devices, Some("USB Microphone")).unwrap(),
            "USB Microphone"
        );
        assert_eq!(
            select_input_device_id(&devices, None).unwrap(),
            "Built-in Microphone"
        );
        assert!(select_input_device_id(&devices, Some("missing")).is_err());
    }

    #[test]
    fn fr_1_1_callback_queue_normalizes_stereo_without_allocation() {
        let (mut producer, mut consumer) = capture_queue(4);
        let input = [1.0f32, -1.0, 0.5, 0.0, -0.5, -0.5];

        producer.push_interleaved(&input, 2);

        let mut frames = Vec::with_capacity(3);
        consumer.drain_into(&mut frames);
        assert_eq!(frames, vec![0.0, 0.25, -0.5]);
        assert_eq!(consumer.dropped_frames(), 0);
    }

    #[test]
    fn fr_1_1_callback_queue_is_bounded_and_drops_new_frames_when_consumer_lags() {
        let (mut producer, mut consumer) = capture_queue(2);
        producer.push_interleaved(&[0.1f32, 0.2, 0.3], 1);

        let mut frames = Vec::with_capacity(2);
        consumer.drain_into(&mut frames);
        assert_eq!(frames, vec![0.1, 0.2]);
        assert_eq!(consumer.dropped_frames(), 1);
    }

    #[test]
    fn fr_1_1_callback_queue_keeps_order_across_wrap_around_and_overflow() {
        let (mut producer, mut consumer) = capture_queue(5);
        let mut received = Vec::new();
        for round in 0..4 {
            let base = (round * 10) as f32;
            producer.push_interleaved(&[base, base + 1.0, base + 2.0], 1);
            producer.push_interleaved(&[base + 3.0, base + 4.0, base + 5.0], 1);
            consumer.drain_into(&mut received);
        }

        // Five frames fit, so the sixth of every round is the one dropped.
        let expected: Vec<f32> = (0..4)
            .flat_map(|round| (0..5).map(move |frame| (round * 10 + frame) as f32))
            .collect();
        assert_eq!(received, expected);
        assert_eq!(consumer.dropped_frames(), 4);
    }

    #[test]
    fn fr_1_1_queue_capacity_in_time_scales_with_the_native_rate() {
        let two_seconds = QueueCapacity::from(Duration::from_secs(2));
        assert_eq!(two_seconds.frames(16_000), 32_000);
        assert_eq!(two_seconds.frames(48_000), 96_000);
        assert_eq!(two_seconds.frames(192_000), 384_000);
        // A partial frame rounds up, and a zero duration still yields a usable queue.
        let one_millisecond = QueueCapacity::from(Duration::from_millis(1));
        assert_eq!(one_millisecond.frames(44_100), 45);
        assert_eq!(QueueCapacity::from(Duration::ZERO).frames(48_000), 1);
        // A frame count is taken as given, whatever the device rate.
        assert_eq!(QueueCapacity::from(16_000).frames(48_000), 16_000);
    }

    #[derive(Clone, Default)]
    struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn fr_1_1_audio_lost_to_a_full_queue_is_logged_once_per_loss() {
        let log = CapturedLog::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .without_time()
            .finish();
        let (mut producer, consumer) = capture_queue(4);
        let mut processor = CaptureProcessor::new(consumer, 16_000);
        let mut ring = AudioRingBuffer::new(16);
        let now = std::time::Instant::now();

        tracing::subscriber::with_default(subscriber, || {
            producer.push_interleaved(&[0.5_f32; 10], 1);
            processor.poll(now, &mut ring);
            // Nothing more was lost, so there is nothing more to report.
            producer.push_interleaved(&[0.5_f32; 4], 1);
            processor.poll(now, &mut ring);
        });

        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert_eq!(log.matches("capture queue overflowed").count(), 1, "{log}");
        assert!(log.contains("dropped_frames=6"), "{log}");
    }

    #[test]
    fn fr_1_1_queue_sized_in_time_holds_a_slow_engine_start_without_dropping() {
        let capacity = QueueCapacity::from(Duration::from_secs(2)).frames(48_000);
        let (mut producer, mut consumer) = capture_queue(capacity);

        // One second of 48 kHz callbacks arrive before the first poll.
        producer.push_interleaved(&vec![0.25_f32; 48_000], 1);

        let mut frames = Vec::new();
        consumer.drain_into(&mut frames);
        assert_eq!(frames.len(), 48_000);
        assert_eq!(consumer.dropped_frames(), 0);
    }

    fn downmix(input: &[f32], channels: u16) -> Vec<f32> {
        let (mut producer, mut consumer) = capture_queue(64);
        producer.push_interleaved(input, channels);
        let mut frames = Vec::new();
        consumer.drain_into(&mut frames);
        frames
    }

    #[test]
    fn fr_1_1_downmix_does_not_attenuate_a_mic_on_one_input_of_many() {
        // An 8-input interface with the microphone on input 1.
        let digital_silence = [0.8_f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert_eq!(downmix(&digital_silence, 8), vec![0.8]);

        // Unused analog inputs carry a little noise rather than exact zeros.
        let noisy_inputs = [
            0.5_f32, 0.001, -0.001, 0.001, //
            -0.5, -0.001, 0.001, -0.001,
        ];
        assert_eq!(downmix(&noisy_inputs, 4), vec![0.5, -0.5]);
    }

    #[test]
    fn fr_1_1_downmix_does_not_cancel_a_polarity_inverted_pair() {
        let inverted = [0.5_f32, -0.5, -0.25, 0.25];
        assert_eq!(downmix(&inverted, 2), vec![0.5, -0.25]);
    }

    #[test]
    fn fr_1_1_capture_to_mono_f32_converts_unsigned_samples() {
        let mono = to_mono_f32(&[0u16, u16::MAX], 2);
        assert_eq!(mono.len(), 1);
        assert!(
            mono[0].abs() < 0.000_1,
            "unsigned stereo should average to zero"
        );
    }

    #[test]
    fn fr_1_1_capture_processor_resamples_into_ring_and_throttles_levels() {
        let (mut producer, consumer) = capture_queue(4_096);
        let input: Vec<f32> = (0..2_048)
            .map(|frame| (frame as f32 * std::f32::consts::TAU / 32.0).sin())
            .collect();
        producer.push_interleaved(&input, 1);

        let mut processor = CaptureProcessor::new(consumer, 32_000);
        let mut ring = crate::audio::ring_buffer::AudioRingBuffer::new(2_048);
        let start = std::time::Instant::now();
        let level = processor.poll(start, &mut ring).expect("level is emitted");
        assert!(level.rms > 0.1);
        assert!(level.peak > 0.5);
        assert!(
            (900..=1_000).contains(&ring.len()),
            "Rubato output should approach the 2:1 rate after filter warmup, got {}",
            ring.len()
        );
        assert!(processor.poll(start, &mut ring).is_none());
    }
}
