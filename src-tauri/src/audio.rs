//! System-audio and microphone capture via WASAPI.
//!
//! Two independent streams:
//!
//! - **them** — loopback off the *render* endpoint, i.e. whatever is being
//!   played to the speakers. Taking the output device and initializing it for
//!   `Direction::Capture` is what makes the wasapi crate set
//!   `AUDCLNT_STREAMFLAGS_LOOPBACK`. No mic access, no picker dialog.
//! - **me** — the default capture endpoint, i.e. your microphone.
//!
//! Both are normalized to 16 kHz mono f32 and kept in separate buffers so each
//! side of the conversation stays independently addressable. Two consumers use
//! them differently:
//!
//! - [`AudioState::take_source`] drains one buffer alone. This is the Gemini
//!   path, which opens a connection per source; nothing couples the two.
//! - [`AudioState::take_stereo`] interleaves them into one stream for Deepgram,
//!   whose `multichannel` mode returns a transcript per channel.
//!
//! Mixing to mono in this layer would throw attribution away permanently, which
//! is why neither consumer gets a pre-mixed stream.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter};

/// Speech models overwhelmingly expect 16 kHz mono per channel.
pub const TARGET_RATE: usize = 16_000;
/// Rolling audio kept per source for whatever consumes it next.
const BUFFER_SECONDS: usize = 120;
/// If one source runs more than this far ahead, drop its oldest audio rather
/// than letting the two sides drift apart without bound.
const MAX_SKEW: Duration = Duration::from_millis(1000);
/// A source that has produced nothing for this long is treated as idle, and the
/// other side stops waiting for it. Longer than a normal WASAPI burst gap, so a
/// live-but-quiet stream is never mistaken for a dead one.
const IDLE_GRACE: Duration = Duration::from_millis(400);
/// How often to push a level update to the UI.
const LEVEL_INTERVAL: Duration = Duration::from_millis(100);
/// Amplitude at which a sample counts as clipped, just below the rail so
/// values that were already squashed by the driver still register.
const CLIP_LEVEL: f32 = 0.99;
/// How long to listen before deciding a source is delivering nothing at all.
const SILENCE_PROBE: Duration = Duration::from_secs(6);
/// Below this peak, a source is not quiet — it is dead. Every real microphone
/// sits well above its own noise floor; a virtual endpoint that nothing is
/// feeding (Steam Streaming Microphone, NVIDIA Virtual Audio, a disconnected
/// Bluetooth headset) returns digital silence and opens without complaint.
const SILENCE_FLOOR: f32 = 0.0005;

/// Which side of the conversation a stream carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Loopback: the remote participants.
    Them,
    /// Microphone: you.
    Me,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Them => "them",
            Source::Me => "me",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    pub name: String,
    pub source_rate: u32,
    pub source_channels: u16,
    /// True when WASAPI resampled for us rather than us doing it in Rust.
    pub native_target_format: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureInfo {
    pub them: Option<DeviceInfo>,
    pub me: Option<DeviceInfo>,
    pub target_rate: u32,
    /// Where the debug WAV is being written, if recording was requested.
    pub recording_path: Option<String>,
    /// Set when one source failed but capture continued with the other —
    /// usually the mic being blocked by Windows privacy settings.
    pub warning: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListenStatus {
    pub listening: bool,
    pub info: Option<CaptureInfo>,
    /// Seconds of audio pulled downstream in this session.
    pub seconds: f32,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct Level {
    source: &'static str,
    rms: f32,
    peak: f32,
    /// Samples in this window that hit the rail. A mic with input boost on
    /// clips constantly, and clipped speech is what makes a recogniser drop
    /// words, so the UI surfaces it rather than leaving it to a spectrogram.
    clipped: u32,
}

/// A capture endpoint the user can pick for the microphone.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaptureDevice {
    pub name: String,
    /// Whether Windows would hand this one out as the default.
    pub is_default: bool,
}

/// Emitted when a source opened cleanly but has produced only silence, which
/// is otherwise indistinguishable from a quiet room until someone notices the
/// transcript only ever has one speaker in it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SilentSource {
    source: &'static str,
    device: String,
}

/// One source's rolling buffer, written by its capture thread.
#[derive(Default)]
pub struct StreamBuffer {
    samples: Mutex<VecDeque<f32>>,
    /// When this source last delivered audio, used to tell "idle" from "dead".
    last_write: Mutex<Option<Instant>>,
}

impl StreamBuffer {
    fn push(&self, input: &[f32]) {
        if let Ok(mut seen) = self.last_write.lock() {
            *seen = Some(Instant::now());
        }
        let Ok(mut buf) = self.samples.lock() else {
            return;
        };
        buf.extend(input.iter().copied());
        let capacity = BUFFER_SECONDS * TARGET_RATE;
        while buf.len() > capacity {
            buf.pop_front();
        }
    }

    /// Take exactly `frames`, zero-padding when this source is behind. A source
    /// that is absent entirely reads as silence rather than stalling the other.
    fn take_padded(&self, frames: usize) -> Vec<f32> {
        let Ok(mut buf) = self.samples.lock() else {
            return vec![0.0; frames];
        };

        // Correct drift: a source producing slightly faster than we drain would
        // otherwise fall further behind in wall-clock terms every tick.
        let skew = (MAX_SKEW.as_secs_f32() * TARGET_RATE as f32) as usize;
        if buf.len() > frames + skew {
            let excess = buf.len() - frames - skew;
            buf.drain(..excess);
        }

        let take = frames.min(buf.len());
        let mut out: Vec<f32> = buf.drain(..take).collect();
        out.resize(frames, 0.0);
        out
    }

    /// Take up to `max` samples, never padding. This is the per-source
    /// transcription path: each stream has its own connection, so a quiet
    /// source must return nothing rather than silence, and must never make
    /// the other side wait.
    fn take_upto(&self, max: usize) -> Vec<f32> {
        let Ok(mut buf) = self.samples.lock() else {
            return Vec::new();
        };
        // Same drift correction as take_padded: a source producing slightly
        // faster than we drain would otherwise fall further behind every tick.
        let skew = (MAX_SKEW.as_secs_f32() * TARGET_RATE as f32) as usize;
        if buf.len() > max + skew {
            let excess = buf.len() - max - skew;
            buf.drain(..excess);
        }
        let take = max.min(buf.len());
        buf.drain(..take).collect()
    }

    fn drain_all(&self) -> Vec<f32> {
        match self.samples.lock() {
            Ok(mut buf) => buf.drain(..).collect(),
            Err(_) => Vec::new(),
        }
    }

    fn len(&self) -> usize {
        self.samples.lock().map(|b| b.len()).unwrap_or(0)
    }

    /// Whether this source is still delivering. A device that never opened, or
    /// one that has stalled, reads as inactive so the other side can proceed.
    fn is_active(&self) -> bool {
        self.last_write
            .lock()
            .ok()
            .and_then(|seen| *seen)
            .is_some_and(|t| t.elapsed() < IDLE_GRACE)
    }
}

struct Session {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    info: CaptureInfo,
    them: Arc<StreamBuffer>,
    me: Arc<StreamBuffer>,
    consumed: Arc<AtomicUsize>,
    /// Kept so the WAV header can be patched with the real length on stop.
    writer: Option<Arc<Mutex<wav::Writer>>>,
}

#[derive(Default)]
pub struct AudioState {
    session: Mutex<Option<Session>>,
}

impl AudioState {
    pub fn status(&self) -> ListenStatus {
        let Ok(guard) = self.session.lock() else {
            return ListenStatus::default();
        };
        match guard.as_ref() {
            None => ListenStatus::default(),
            Some(session) => ListenStatus {
                listening: true,
                info: Some(session.info.clone()),
                seconds: session.consumed.load(Ordering::Relaxed) as f32 / TARGET_RATE as f32,
            },
        }
    }

    /// Interleave both sources into stereo: left = them, right = me.
    ///
    /// Deepgram gets this as `channels=2&multichannel=true` and returns a
    /// separate transcript per channel, which is where speaker attribution
    /// comes from. Frames are taken on a fixed cadence and short sources are
    /// zero-padded, so one side going quiet never stalls the other.
    pub fn take_stereo(&self, max_frames: usize) -> Vec<f32> {
        let Ok(guard) = self.session.lock() else {
            return Vec::new();
        };
        let Some(session) = guard.as_ref() else {
            return Vec::new();
        };

        let them_active = session.them.is_active();
        let me_active = session.me.is_active();

        // Only pad a source that is genuinely idle. While both are live, take
        // the shorter of the two so the streams stay sample-aligned without
        // injecting silence -- padding mid-burst punches holes in speech and
        // measurably costs the recogniser words.
        let frames = match (them_active, me_active) {
            (true, true) => session.them.len().min(session.me.len()),
            (true, false) => session.them.len(),
            (false, true) => session.me.len(),
            (false, false) => 0,
        }
        .min(max_frames);

        if frames == 0 {
            return Vec::new();
        }

        let them = session.them.take_padded(frames);
        let me = session.me.take_padded(frames);
        session.consumed.fetch_add(frames, Ordering::Relaxed);

        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            out.push(them[i]);
            out.push(me[i]);
        }
        out
    }

    /// Drain one source on its own, as mono.
    ///
    /// Unlike [`take_stereo`](Self::take_stereo) this never consults the other
    /// buffer, so a silent or dead source cannot hold back the one that is
    /// actually carrying speech. Engines that take a single mono stream (Gemini
    /// live transcription) open one connection per source and pull through here.
    pub fn take_source(&self, source: Source, max_frames: usize) -> Vec<f32> {
        let Ok(guard) = self.session.lock() else {
            return Vec::new();
        };
        let Some(session) = guard.as_ref() else {
            return Vec::new();
        };

        let buffer = match source {
            Source::Them => &session.them,
            Source::Me => &session.me,
        };
        let out = buffer.take_upto(max_frames);

        // Count one source only: `seconds` is meant to read as elapsed meeting
        // time, and adding both would make it run at double speed.
        if source == Source::Them {
            session.consumed.fetch_add(out.len(), Ordering::Relaxed);
        }
        out
    }

    /// Whether a source opened at all. The mic is optional, so the transcriber
    /// asks before spending a connection on it.
    pub fn has_source(&self, source: Source) -> bool {
        let Ok(guard) = self.session.lock() else {
            return false;
        };
        let Some(session) = guard.as_ref() else {
            return false;
        };
        match source {
            Source::Them => session.info.them.is_some(),
            Source::Me => session.info.me.is_some(),
        }
    }

    /// Both sources summed to mono, for engines that cannot take two channels.
    /// Attribution is lost, which is why this is not the default path.
    #[allow(dead_code)]
    pub fn take_mono(&self) -> Vec<f32> {
        let Ok(guard) = self.session.lock() else {
            return Vec::new();
        };
        let Some(session) = guard.as_ref() else {
            return Vec::new();
        };

        let them = session.them.drain_all();
        let me = session.me.drain_all();
        session
            .consumed
            .fetch_add(them.len().max(me.len()), Ordering::Relaxed);

        let n = them.len().max(me.len());
        (0..n)
            .map(|i| {
                let a = them.get(i).copied().unwrap_or(0.0);
                let b = me.get(i).copied().unwrap_or(0.0);
                (a + b).clamp(-1.0, 1.0)
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Windows implementation
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod imp {
    use super::*;
    use wasapi::{AudioClient, Device, DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

    /// Ask for the format we actually want. WASAPI's own sample-rate converter
    /// beats anything cheap we would write, so try it first and only fall back
    /// to converting in Rust if the driver refuses.
    fn open_client(device: &Device) -> Result<(AudioClient, WaveFormat, bool), String> {
        let min_period = device
            .get_iaudioclient()
            .map_err(|e| e.to_string())?
            .get_device_period()
            .map_err(|e| e.to_string())?
            .1;

        let mode = StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: min_period,
        };

        // Some drivers reject a default channel mask for mono; a zero mask is
        // the documented workaround, so try both before giving up.
        let wanted = [
            WaveFormat::new(32, 32, &SampleType::Float, TARGET_RATE, 1, None),
            WaveFormat::new(32, 32, &SampleType::Float, TARGET_RATE, 1, Some(0)),
        ];

        for format in wanted {
            let mut client = device.get_iaudioclient().map_err(|e| e.to_string())?;
            if client
                .initialize_client(&format, &Direction::Capture, &mode)
                .is_ok()
            {
                return Ok((client, format, true));
            }
        }

        // Fall back to the engine's own mix format and convert ourselves.
        let mut client = device.get_iaudioclient().map_err(|e| e.to_string())?;
        let mix = client.get_mixformat().map_err(|e| e.to_string())?;
        client
            .initialize_client(&mix, &Direction::Capture, &mode)
            .map_err(|e| format!("could not initialize capture: {e}"))?;
        Ok((client, mix, false))
    }

    pub struct Started {
        pub handle: JoinHandle<()>,
        pub info: DeviceInfo,
    }

    /// Every active capture endpoint, so the user can pick one when the
    /// default is a virtual device that produces nothing.
    pub fn capture_devices() -> Result<Vec<CaptureDevice>, String> {
        let _ = wasapi::initialize_mta().ok();
        let enumerator = DeviceEnumerator::new().map_err(|e| e.to_string())?;
        let default = enumerator
            .get_default_device(&Direction::Capture)
            .ok()
            .and_then(|d| d.get_friendlyname().ok());

        let collection = enumerator
            .get_device_collection(&Direction::Capture)
            .map_err(|e| e.to_string())?;
        let count = collection.get_nbr_devices().map_err(|e| e.to_string())?;

        let mut devices = Vec::new();
        for index in 0..count {
            let Ok(device) = collection.get_device_at_index(index) else {
                continue;
            };
            let Ok(name) = device.get_friendlyname() else {
                continue;
            };
            let is_default = default.as_deref() == Some(name.as_str());
            devices.push(CaptureDevice { name, is_default });
        }
        Ok(devices)
    }

    pub fn spawn(
        app: AppHandle,
        stop: Arc<AtomicBool>,
        buffer: Arc<StreamBuffer>,
        source: Source,
        record: Option<Arc<Mutex<super::wav::Writer>>>,
        preferred: Option<String>,
    ) -> Result<Started, String> {
        let (tx, rx) = mpsc::channel::<Result<DeviceInfo, String>>();

        let handle = std::thread::Builder::new()
            .name(format!("wasapi-{}", source.label()))
            .spawn(move || {
                // COM has to be initialized on the thread that touches WASAPI.
                let _ = wasapi::initialize_mta().ok();
                if let Err(e) = run(&app, &stop, &buffer, source, record, preferred, &tx) {
                    if tx.send(Err(e.clone())).is_err() {
                        let _ = app.emit("audio:error", e);
                    }
                }
            })
            .map_err(|e| e.to_string())?;

        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(info)) => Ok(Started { handle, info }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(format!("timed out starting {} capture", source.label())),
        }
    }

    fn run(
        app: &AppHandle,
        stop: &AtomicBool,
        buffer: &StreamBuffer,
        source: Source,
        record: Option<Arc<Mutex<super::wav::Writer>>>,
        preferred: Option<String>,
        tx: &mpsc::Sender<Result<DeviceInfo, String>>,
    ) -> Result<(), String> {
        let enumerator = DeviceEnumerator::new().map_err(|e| e.to_string())?;

        // Them: the render endpoint, opened for capture, which is loopback.
        // Me: the capture endpoint, which is an ordinary microphone stream.
        let direction = match source {
            Source::Them => Direction::Render,
            Source::Me => Direction::Capture,
        };
        // A named microphone wins over the default. This machine class often
        // has several virtual capture endpoints, and Windows will happily hand
        // out one that nothing ever writes to.
        let device = match preferred.as_deref().filter(|name| !name.is_empty()) {
            Some(name) => enumerator
                .get_device_collection(&Direction::Capture)
                .and_then(|collection| collection.get_device_with_name(name))
                .map_err(|e| format!("microphone \"{name}\" is not available: {e}"))?,
            None => enumerator.get_default_device(&direction).map_err(|e| {
                match source {
                    Source::Them => format!("no default output device: {e}"),
                    Source::Me => format!("no default microphone: {e}"),
                }
            })?,
        };
        let name = device
            .get_friendlyname()
            .unwrap_or_else(|_| source.label().to_string());

        let (client, format, native) = open_client(&device).map_err(|e| match source {
            Source::Me => format!(
                "microphone unavailable ({e}). Check Windows Settings > Privacy > Microphone."
            ),
            Source::Them => e,
        })?;

        let block_align = format.get_blockalign() as usize;
        let channels = format.get_nchannels();
        let rate = format.get_samplespersec();
        let bits = format.get_bitspersample();
        let sample_type = format.get_subformat().map_err(|e| e.to_string())?;

        let info = DeviceInfo {
            name: name.clone(),
            source_rate: rate,
            source_channels: channels,
            native_target_format: native,
        };
        println!(
            "[audio] {} on \"{}\": {} Hz {}ch {}-bit -> {} Hz mono ({})",
            source.label(),
            name,
            rate,
            channels,
            bits,
            TARGET_RATE,
            if native { "converted by WASAPI" } else { "resampled in-process" }
        );
        // Setup succeeded; unblock the caller before entering the loop.
        let _ = tx.send(Ok(info));

        let event = client.set_get_eventhandle().map_err(|e| e.to_string())?;
        let capture = client.get_audiocaptureclient().map_err(|e| e.to_string())?;
        client.start_stream().map_err(|e| e.to_string())?;

        let mut raw: VecDeque<u8> = VecDeque::with_capacity(block_align * 8192);
        let mut decoder = Decoder::new(channels as usize, bits, sample_type);
        let mut resampler = BoxResampler::new(rate as f64, TARGET_RATE as f64, native);

        let mut last_level = Instant::now();
        let mut window: Vec<f32> = Vec::with_capacity(TARGET_RATE / 4);

        // Watchdog for a device that opens but never carries anything. It has
        // to be checked before the event wait, because the worst case -- an
        // endpoint delivering no packets at all -- never reaches the code below.
        let opened = Instant::now();
        let mut loudest = 0.0f32;
        let mut probed = false;

        while !stop.load(Ordering::Relaxed) {
            if !probed && opened.elapsed() >= SILENCE_PROBE {
                probed = true;
                if loudest < SILENCE_FLOOR {
                    eprintln!(
                        "[audio] {} on \"{}\" has produced only silence for {}s",
                        source.label(),
                        name,
                        SILENCE_PROBE.as_secs()
                    );
                    let _ = app.emit(
                        "audio:silent",
                        SilentSource { source: source.label(), device: name.clone() },
                    );
                }
            }

            // A timeout rather than a blocking wait, so the stop flag is still
            // observed when the device goes completely idle.
            if event.wait_for_event(500).is_err() {
                continue;
            }
            if capture.read_from_device_to_deque(&mut raw).is_err() {
                break;
            }

            let mono = decoder.drain(&mut raw, block_align);
            let out = resampler.push(&mono);
            if out.is_empty() {
                continue;
            }
            if !probed {
                for &sample in &out {
                    loudest = loudest.max(sample.abs());
                }
            }

            if let Some(writer) = record.as_ref() {
                if let Ok(mut w) = writer.lock() {
                    let _ = w.write(source, &out);
                }
            }
            buffer.push(&out);

            window.extend_from_slice(&out);
            if last_level.elapsed() >= LEVEL_INTERVAL {
                let _ = app.emit("audio:level", measure(source, &window));
                window.clear();
                last_level = Instant::now();
            }
        }

        let _ = client.stop_stream();
        Ok(())
    }

    fn measure(source: Source, samples: &[f32]) -> Level {
        if samples.is_empty() {
            return Level { source: source.label(), rms: 0.0, peak: 0.0, clipped: 0 };
        }
        let mut sum = 0.0f64;
        let mut peak = 0.0f32;
        let mut clipped = 0u32;
        for &s in samples {
            sum += (s * s) as f64;
            let magnitude = s.abs();
            peak = peak.max(magnitude);
            if magnitude >= CLIP_LEVEL {
                clipped += 1;
            }
        }
        Level {
            source: source.label(),
            rms: (sum / samples.len() as f64).sqrt() as f32,
            peak,
            clipped,
        }
    }

    /// Turns interleaved device bytes into mono f32, whatever the mix format is.
    struct Decoder {
        channels: usize,
        bits: u16,
        sample_type: SampleType,
    }

    impl Decoder {
        fn new(channels: usize, bits: u16, sample_type: SampleType) -> Self {
            Self { channels, bits, sample_type }
        }

        fn sample(&self, bytes: &[u8]) -> f32 {
            match (self.sample_type, self.bits) {
                (SampleType::Float, 32) => {
                    f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
                }
                (SampleType::Int, 16) => i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32768.0,
                (SampleType::Int, 32) => {
                    i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as f32
                        / 2_147_483_648.0
                }
                // 24-bit packed little-endian, sign-extended through an i32.
                (SampleType::Int, 24) => {
                    let v = (((bytes[2] as i32) << 24)
                        | ((bytes[1] as i32) << 16)
                        | ((bytes[0] as i32) << 8))
                        >> 8;
                    v as f32 / 8_388_608.0
                }
                _ => 0.0,
            }
        }

        /// Consume whole frames, averaging channels down to mono.
        fn drain(&mut self, raw: &mut VecDeque<u8>, block_align: usize) -> Vec<f32> {
            let frames = raw.len() / block_align;
            if frames == 0 {
                return Vec::new();
            }
            let bytes_per_sample = block_align / self.channels.max(1);
            let mut out = Vec::with_capacity(frames);
            let chunk: Vec<u8> = raw.drain(..frames * block_align).collect();

            for frame in chunk.chunks_exact(block_align) {
                let mut acc = 0.0f32;
                for ch in 0..self.channels {
                    let start = ch * bytes_per_sample;
                    acc += self.sample(&frame[start..start + bytes_per_sample]);
                }
                out.push(acc / self.channels as f32);
            }
            out
        }
    }

    /// Box-filter decimator. Averaging every input sample that falls inside an
    /// output period is a crude low-pass, which keeps 44.1/48 kHz content from
    /// aliasing down into the speech band the way bare sample-dropping would.
    /// A no-op when WASAPI already delivered the target rate.
    struct BoxResampler {
        step: f64,
        phase: f64,
        acc: f32,
        count: f32,
        passthrough: bool,
    }

    impl BoxResampler {
        fn new(from: f64, to: f64, passthrough: bool) -> Self {
            Self {
                step: from / to,
                phase: 0.0,
                acc: 0.0,
                count: 0.0,
                passthrough: passthrough || (from - to).abs() < f64::EPSILON,
            }
        }

        fn push(&mut self, input: &[f32]) -> Vec<f32> {
            if self.passthrough {
                return input.to_vec();
            }
            let mut out = Vec::with_capacity((input.len() as f64 / self.step) as usize + 1);
            for &s in input {
                self.acc += s;
                self.count += 1.0;
                self.phase += 1.0;
                if self.phase >= self.step {
                    out.push(self.acc / self.count);
                    self.acc = 0.0;
                    self.count = 0.0;
                    self.phase -= self.step;
                }
            }
            out
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal 16-bit stereo PCM WAV writer, used to prove capture works
// ---------------------------------------------------------------------------

mod wav {
    use std::fs::File;
    use std::io::{self, Seek, SeekFrom, Write};
    use std::path::Path;

    use super::Source;

    /// Writes them/me to left/right so the debug recording can be listened to
    /// with the two sides separated, the same way the transcriber sees them.
    /// The two sources arrive on different threads at slightly different times,
    /// so each keeps its own queue and frames are emitted once both have data.
    pub struct Writer {
        file: File,
        frames: u32,
        them: Vec<f32>,
        me: Vec<f32>,
    }

    impl Writer {
        pub fn create(path: &Path) -> io::Result<Self> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut file = File::create(path)?;
            // Sizes are patched in finish(); write placeholders for now.
            file.write_all(&header(0))?;
            Ok(Self { file, frames: 0, them: Vec::new(), me: Vec::new() })
        }

        pub fn write(&mut self, source: Source, samples: &[f32]) -> io::Result<()> {
            match source {
                Source::Them => self.them.extend_from_slice(samples),
                Source::Me => self.me.extend_from_slice(samples),
            }

            let pairs = self.them.len().min(self.me.len());
            if pairs == 0 {
                return Ok(());
            }

            let mut bytes = Vec::with_capacity(pairs * 4);
            for i in 0..pairs {
                for value in [self.them[i], self.me[i]] {
                    let v = (value.clamp(-1.0, 1.0) * 32767.0) as i16;
                    bytes.extend_from_slice(&v.to_le_bytes());
                }
            }
            self.them.drain(..pairs);
            self.me.drain(..pairs);

            self.file.write_all(&bytes)?;
            self.frames += pairs as u32;
            Ok(())
        }

        pub fn finish(&mut self) -> io::Result<()> {
            self.file.seek(SeekFrom::Start(0))?;
            self.file.write_all(&header(self.frames))?;
            self.file.flush()
        }
    }

    fn header(frames: u32) -> [u8; 44] {
        let rate = super::TARGET_RATE as u32;
        let channels: u16 = 2;
        let block_align = channels * 2;
        let data_len = frames * block_align as u32;
        let mut h = [0u8; 44];
        h[0..4].copy_from_slice(b"RIFF");
        h[4..8].copy_from_slice(&(36 + data_len).to_le_bytes());
        h[8..12].copy_from_slice(b"WAVE");
        h[12..16].copy_from_slice(b"fmt ");
        h[16..20].copy_from_slice(&16u32.to_le_bytes()); // PCM chunk size
        h[20..22].copy_from_slice(&1u16.to_le_bytes()); // format: PCM
        h[22..24].copy_from_slice(&channels.to_le_bytes());
        h[24..28].copy_from_slice(&rate.to_le_bytes());
        h[28..32].copy_from_slice(&(rate * block_align as u32).to_le_bytes());
        h[32..34].copy_from_slice(&block_align.to_le_bytes());
        h[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits per sample
        h[36..40].copy_from_slice(b"data");
        h[40..44].copy_from_slice(&data_len.to_le_bytes());
        h
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub struct Started {
        pub handle: JoinHandle<()>,
        pub info: DeviceInfo,
    }

    pub fn spawn(
        _app: AppHandle,
        _stop: Arc<AtomicBool>,
        _buffer: Arc<StreamBuffer>,
        _source: Source,
        _record: Option<Arc<Mutex<super::wav::Writer>>>,
        _preferred: Option<String>,
    ) -> Result<Started, String> {
        Err("audio capture is only implemented for Windows".into())
    }

    pub fn capture_devices() -> Result<Vec<CaptureDevice>, String> {
        Err("audio capture is only implemented for Windows".into())
    }
}

#[tauri::command]
pub fn start_listening(
    app: AppHandle,
    state: tauri::State<'_, AudioState>,
    record: Option<bool>,
    mic: Option<bool>,
    mic_device: Option<String>,
) -> Result<CaptureInfo, String> {
    let mut guard = state.session.lock().map_err(|_| "audio state poisoned")?;
    if let Some(existing) = guard.as_ref() {
        return Ok(existing.info.clone());
    }

    let record_path = record
        .unwrap_or(false)
        .then(|| std::env::temp_dir().join("ai-meeting-copilot").join("capture.wav"));
    let writer = match record_path.as_ref() {
        Some(path) => Some(Arc::new(Mutex::new(
            wav::Writer::create(path).map_err(|e| e.to_string())?,
        ))),
        None => None,
    };

    let stop = Arc::new(AtomicBool::new(false));
    let them_buffer = Arc::new(StreamBuffer::default());
    let me_buffer = Arc::new(StreamBuffer::default());
    let mut threads = Vec::new();

    // Loopback is the point of the app, so a failure here fails the whole call.
    let them = imp::spawn(
        app.clone(),
        stop.clone(),
        them_buffer.clone(),
        Source::Them,
        writer.clone(),
        None,
    )?;
    threads.push(them.handle);

    // The mic is optional: Windows privacy settings or a headset that is not
    // plugged in should degrade to hearing only the remote side, not fail.
    let mut warning = None;
    let mut me_info = None;
    if mic.unwrap_or(true) {
        match imp::spawn(
            app.clone(),
            stop.clone(),
            me_buffer.clone(),
            Source::Me,
            writer.clone(),
            mic_device,
        ) {
            Ok(started) => {
                threads.push(started.handle);
                me_info = Some(started.info);
            }
            Err(e) => {
                eprintln!("[audio] mic unavailable: {e}");
                warning = Some(e);
            }
        }
    }

    let info = CaptureInfo {
        them: Some(them.info),
        me: me_info,
        target_rate: TARGET_RATE as u32,
        recording_path: record_path.map(|p| p.display().to_string()),
        warning,
    };

    *guard = Some(Session {
        stop,
        threads,
        info: info.clone(),
        them: them_buffer,
        me: me_buffer,
        consumed: Arc::new(AtomicUsize::new(0)),
        writer,
    });
    let _ = app.emit("audio:state", true);

    Ok(info)
}

/// Tear down capture and patch the WAV header, whether or not anything is
/// running.
///
/// `Ctrl+Shift+Q` calls `app.exit(0)`, which never runs the `stop_listening`
/// command, so without a hook that lands here the debug recording is left with
/// a zeroed length field and will not open in a player even though the samples
/// are all on disk.
pub fn shutdown(app: &AppHandle, state: &AudioState) -> ListenStatus {
    let Ok(mut guard) = state.session.lock() else {
        return ListenStatus::default();
    };
    let Some(mut session) = guard.take() else {
        return ListenStatus::default();
    };

    let consumed = session.consumed.load(Ordering::Relaxed);
    println!(
        "[audio] stop requested after {:.2}s",
        consumed as f32 / TARGET_RATE as f32
    );

    session.stop.store(true, Ordering::Relaxed);
    for handle in session.threads.drain(..) {
        let _ = handle.join();
    }
    // Only safe once the capture threads are joined and no longer writing.
    if let Some(writer) = session.writer.take() {
        if let Ok(mut w) = writer.lock() {
            let _ = w.finish();
        }
    }
    let _ = app.emit("audio:state", false);

    ListenStatus {
        listening: false,
        info: Some(session.info),
        seconds: consumed as f32 / TARGET_RATE as f32,
    }
}

#[tauri::command]
pub fn stop_listening(
    app: AppHandle,
    state: tauri::State<'_, AudioState>,
) -> Result<ListenStatus, String> {
    Ok(shutdown(&app, &state))
}

/// Every capture endpoint Windows currently reports as active.
#[tauri::command]
pub fn list_capture_devices() -> Result<Vec<CaptureDevice>, String> {
    imp::capture_devices()
}

#[tauri::command]
pub fn listening_status(state: tauri::State<'_, AudioState>) -> ListenStatus {
    state.status()
}
