//! Screen and voice recording: capture on one thread, encode → mux on another, with lock-free
//! audio.

pub mod audio;
mod clock;
mod control;
mod encode;
mod error;
mod feed;
mod mux;
mod replay;
pub mod video;

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use ffmpeg_next::{Packet, codec};

use self::audio::AudioTrack;
pub use self::audio::CaptureNode;
use self::clock::RecordingClock;
pub use self::control::{SaveState, StopSignal};
use self::encode::{AUDIO_CADENCE, EncoderEvents, Encoding};
pub use self::error::RecordError;
use self::feed::FrameFeed;
pub use self::mux::Container;
use self::mux::{Muxer, PendingPackets};
pub use self::replay::ReplayBuffer;
use self::video::{
    Crop, KeyframeSchedule, NvencBackend, SoftwareBackend, VaapiBackend, VideoBackend,
    VideoSettings, VulkanBackend,
};
use crate::capture::{CaptureError, CaptureTarget, CursorMode, FrameStream, Region, ScreenCapture};

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Seekable and crash-recoverable to within this long, however quiet the screen.
const KEYFRAME_INTERVAL: i64 = 2 * RecordingClock::MICROSECONDS as i64;

/// An encoder whose stream settings the muxer copies.
pub trait EncodedStream {
    fn context(&self) -> &codec::Context;
}

/// Where encoded packets go.
pub trait PacketSink {
    fn video(&mut self, packet: Packet) -> Result<(), RecordError>;
    fn audio(&mut self, packet: Packet) -> Result<(), RecordError>;
}

/// Everything about a screen recording that is known before it starts.
#[derive(Debug, Clone)]
pub struct ScreenRecording {
    pub target: CaptureTarget,
    pub region: Option<OutputRegion>,
    pub cursor: CursorMode,
    pub video: VideoSettings,
    pub encoder: EncoderChoice,
    pub audio: Vec<CaptureNode>,
    pub container: Container,
    pub path: PathBuf,
}

/// Which video encoders a recording may try.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum EncoderChoice {
    /// VA-API, then NVENC, then Vulkan, then software.
    #[default]
    Auto,
    Vaapi,
    Nvenc,
    Vulkan,
    Software,
}

impl EncoderChoice {
    fn backends(self) -> &'static [&'static dyn VideoBackend] {
        match self {
            Self::Auto => &[
                &VaapiBackend,
                &NvencBackend,
                &VulkanBackend,
                &SoftwareBackend,
            ],
            Self::Vaapi => &[&VaapiBackend],
            Self::Nvenc => &[&NvencBackend],
            Self::Vulkan => &[&VulkanBackend],
            Self::Software => &[&SoftwareBackend],
        }
    }
}

/// Where a running recording's packets go: straight into a file, or into a replay buffer that
/// keeps only the last few minutes.
pub enum RecordingOutput {
    File(Muxer),
    Replay(ReplayBuffer),
}

impl RecordingOutput {
    fn finish(self) -> Result<(), RecordError> {
        match self {
            Self::File(muxer) => muxer.finish(),
            Self::Replay(_) => Ok(()),
        }
    }
}

impl PacketSink for RecordingOutput {
    fn video(&mut self, packet: Packet) -> Result<(), RecordError> {
        match self {
            Self::File(muxer) => muxer.video(packet),
            Self::Replay(buffer) => buffer.video(packet),
        }
    }

    fn audio(&mut self, packet: Packet) -> Result<(), RecordError> {
        match self {
            Self::File(muxer) => muxer.audio(packet),
            Self::Replay(buffer) => buffer.audio(packet),
        }
    }
}

/// A region of an output, with that output's logical size to scale it to buffer pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputRegion {
    pub region: Region,
    pub logical_width: u32,
    pub logical_height: u32,
}

enum Attempt {
    Recorded,
    Unsupported(RecordError),
}

/// Records until `stop` is raised, on the GPU when possible and on the CPU otherwise.
/// `started` runs once the first frame is encoded.
pub fn record_screen(
    capture: &mut impl ScreenCapture,
    recording: &ScreenRecording,
    stop: &StopSignal,
    started: &mut dyn FnMut(),
) -> Result<(), RecordError> {
    record(capture, recording, stop, None, None, started)
}

/// Records into a replay buffer keeping the last `window` until `stop` is raised, answering
/// `save` requests along the way.
pub fn record_replay(
    capture: &mut impl ScreenCapture,
    recording: &ScreenRecording,
    window: Duration,
    stop: &StopSignal,
    save: &SaveState,
    started: &mut dyn FnMut(),
) -> Result<(), RecordError> {
    record(capture, recording, stop, Some(window), Some(save), started)
}

fn record(
    capture: &mut impl ScreenCapture,
    recording: &ScreenRecording,
    stop: &StopSignal,
    replay_window: Option<Duration>,
    save: Option<&SaveState>,
    started: &mut dyn FnMut(),
) -> Result<(), RecordError> {
    ffmpeg_next::init()?;
    let mut last_failure = None;
    for &backend in recording.encoder.backends() {
        match record_with(
            capture,
            backend,
            recording,
            stop,
            replay_window,
            save,
            started,
        )? {
            Attempt::Recorded => return Ok(()),
            Attempt::Unsupported(error) => {
                tracing::warn!("{} encoding unavailable: {error}", backend.name());
                last_failure = Some(error);
            }
        }
    }
    Err(last_failure.unwrap_or(RecordError::NoEncoder("video")))
}

fn record_with(
    capture: &mut impl ScreenCapture,
    backend: &dyn VideoBackend,
    recording: &ScreenRecording,
    stop: &StopSignal,
    replay_window: Option<Duration>,
    save: Option<&SaveState>,
    started: &mut dyn FnMut(),
) -> Result<Attempt, RecordError> {
    let mut stream = match capture.stream(
        &recording.target,
        recording.cursor,
        backend.buffer_kind(),
        backend.pixel_formats(),
    ) {
        Ok(stream) => stream,
        Err(
            error @ (CaptureError::Unsupported(_)
            | CaptureError::NoBufferFormat
            | CaptureError::NoRenderNode(_)),
        ) => {
            return Ok(Attempt::Unsupported(error.into()));
        }
        Err(error) => return Err(error.into()),
    };
    stream.set_frame_interval(Duration::from_secs(1) / recording.video.frames_per_second.max(1));
    let render_node = stream.render_node().map(Path::to_path_buf);
    let settings = VideoSettings {
        crop: crop(recording, stream.buffer_size()),
        ..recording.video
    };
    let clock = RecordingClock::start();
    let mut keyframes = KeyframeSchedule::new(KEYFRAME_INTERVAL);
    let mut pending = PendingPackets::default();
    let first = stream
        .next_frame(&[], Some(FIRST_FRAME_TIMEOUT))?
        .ok_or(CaptureError::Failed("no frame arrived"))?;
    let opened = backend
        .open(&first, render_node.as_deref(), &settings)
        .and_then(|mut encoder| {
            let timestamp = clock.microseconds_at(first.presented_at);
            encoder.encode(
                &first,
                timestamp,
                keyframes.picture_at(timestamp),
                &mut pending,
            )?;
            Ok(encoder)
        });
    drop(first);
    let encoder = match opened {
        Ok(encoder) => encoder,
        Err(error) => return Ok(Attempt::Unsupported(error)),
    };
    let audio = (!recording.audio.is_empty())
        .then(|| AudioTrack::start(&recording.audio))
        .transpose()?;
    let mut output = match replay_window {
        Some(window) => RecordingOutput::Replay(ReplayBuffer::new(window)),
        None => RecordingOutput::File(Muxer::create(
            &recording.path,
            recording.container,
            Some(encoder.as_ref() as &dyn EncodedStream),
            audio
                .as_ref()
                .map(|track| track.encoder() as &dyn EncodedStream),
        )?),
    };
    pending.replay(&mut output)?;
    started();
    let encoding = Encoding {
        encoder,
        audio,
        output,
        container: recording.container,
        clock,
        save: save.cloned(),
    };
    let events = EncoderEvents::new()?;
    let (jobs, queued) = mpsc::sync_channel(stream.capacity());
    thread::scope(|scope| {
        let encode_thread = thread::Builder::new()
            .name("encode".into())
            .spawn_scoped(scope, || encoding.run(queued, &events))?;
        let captured = FrameFeed {
            stop,
            events: &events,
            crop: settings.crop,
            clock,
            keyframes,
        }
        .run(&mut stream, jobs);
        let encoded = encode_thread
            .join()
            .map_err(|_| RecordError::EncodeThreadPanicked)?;
        captured.and(encoded)
    })?;
    Ok(Attempt::Recorded)
}

fn crop(recording: &ScreenRecording, (buffer_width, buffer_height): (u32, u32)) -> Crop {
    match recording.region {
        Some(OutputRegion {
            region,
            logical_width,
            logical_height,
        }) => Crop::Region(region.to_pixels(
            logical_width,
            logical_height,
            buffer_width,
            buffer_height,
        )),
        None => Crop::Full,
    }
}

/// Records sound only, into an Ogg Opus file, until `stop` is raised.
pub fn record_voice(
    path: &Path,
    nodes: &[CaptureNode],
    stop: &StopSignal,
    started: &mut dyn FnMut(),
) -> Result<(), RecordError> {
    ffmpeg_next::init()?;
    let mut track = AudioTrack::start(nodes)?;
    let mut muxer = Muxer::create(path, Container::OggOpus, None, Some(track.encoder()))?;
    let clock = RecordingClock::start();
    started();
    while !stop.is_raised() {
        std::thread::sleep(AUDIO_CADENCE);
        track.pump(clock.elapsed(), &mut muxer)?;
    }
    track.finish(&mut muxer)?;
    muxer.finish()
}
