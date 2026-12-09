//! Instant replay: the last few minutes of a recording kept in memory, written to a file on
//! demand. Encoded packets are buffered instead of frames, so a minute of replay costs what a
//! minute of the recording costs on disk, up to [`MEMORY_LIMIT`].

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Once;
use std::time::Duration;

use ffmpeg_next::Packet;

use super::clock::RecordingClock;
use super::mux::Muxer;
use super::{Container, EncodedStream, PacketSink, RecordError};

/// The most memory the buffered packets may use. Past it, the oldest keyframe groups go even
/// when they are still inside the window, so a high bit rate cannot exhaust memory.
const MEMORY_LIMIT: usize = 1 << 30;
static MEMORY_LIMIT_REACHED: Once = Once::new();

/// An encoded packet kept for a possible replay, with the facts the buffer trims by.
struct Stored {
    packet: Packet,
    video: bool,
    keyframe: bool,
    /// Presentation time on the recording clock, in the packet's own time base.
    pts: i64,
}

/// The tail of a running recording, trimmed at keyframes so a saved file always starts on one.
pub struct ReplayBuffer {
    window: i64,
    memory_limit: usize,
    packets: VecDeque<Stored>,
    bytes: usize,
}

impl ReplayBuffer {
    /// A buffer keeping the last `window` of video; audio older than the kept video is dropped
    /// when the replay is saved.
    pub fn new(window: Duration) -> Self {
        Self::with_memory_limit(window, MEMORY_LIMIT)
    }

    fn with_memory_limit(window: Duration, memory_limit: usize) -> Self {
        Self {
            window: i64::try_from(window.as_micros()).unwrap_or(i64::MAX),
            memory_limit,
            packets: VecDeque::new(),
            bytes: 0,
        }
    }

    /// Writes the buffered recording to `path` and keeps recording.
    pub fn save_to(
        &mut self,
        path: &Path,
        container: Container,
        video: &dyn EncodedStream,
        audio: Option<&dyn EncodedStream>,
    ) -> Result<(), RecordError> {
        let start = self
            .packets
            .iter()
            .position(|stored| stored.video && stored.keyframe)
            .ok_or(RecordError::EmptyReplay)?;
        let origin = self.packets[start].pts;
        let audio_origin = audio.map(|audio| {
            let base = audio.context().time_base();
            origin * i64::from(base.denominator())
                / i64::from(base.numerator())
                / i64::from(RecordingClock::MICROSECONDS)
        });
        let mut muxer = Muxer::create(path, container, Some(video), audio)?;
        for stored in self.packets.range(start..) {
            let shift = if stored.video {
                origin
            } else {
                let Some(origin) = audio_origin else { continue };
                if stored.pts < origin {
                    continue;
                }
                origin
            };
            let mut packet = stored.packet.clone();
            packet.set_pts(packet.pts().map(|pts| (pts - shift).max(0)));
            packet.set_dts(packet.dts().map(|dts| (dts - shift).max(0)));
            if stored.video {
                muxer.video(packet)?;
            } else {
                muxer.audio(packet)?;
            }
        }
        muxer.finish()
    }

    fn push(&mut self, video: bool, packet: Packet) {
        let keyframe = video && packet.is_key();
        let pts = packet.pts().unwrap_or(0);
        self.bytes += packet.size();
        self.packets.push_back(Stored {
            packet,
            video,
            keyframe,
            pts,
        });
        if keyframe {
            self.trim(pts);
        }
    }

    /// Drops whole keyframe groups from the front while the next group still starts outside the
    /// window ending at `latest`, or while the buffer is over its memory limit. The newest group
    /// always stays.
    fn trim(&mut self, latest: i64) {
        let cutoff = latest.saturating_sub(self.window);
        while let Some(next_group) = self.second_keyframe() {
            let outside_window = self.packets[next_group].pts <= cutoff;
            let over_limit = self.bytes > self.memory_limit;
            if !outside_window && !over_limit {
                break;
            }
            if over_limit && !outside_window {
                MEMORY_LIMIT_REACHED.call_once(|| {
                    tracing::warn!("the replay buffer is full; it keeps less than its window");
                });
            }
            for stored in self.packets.drain(..next_group) {
                self.bytes -= stored.packet.size();
            }
        }
    }

    fn second_keyframe(&self) -> Option<usize> {
        self.packets
            .iter()
            .enumerate()
            .filter(|(_, stored)| stored.video && stored.keyframe)
            .nth(1)
            .map(|(index, _)| index)
    }
}

impl PacketSink for ReplayBuffer {
    fn video(&mut self, packet: Packet) -> Result<(), RecordError> {
        self.push(true, packet);
        Ok(())
    }

    fn audio(&mut self, packet: Packet) -> Result<(), RecordError> {
        self.push(false, packet);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ffmpeg_next::packet;

    use super::*;

    fn video(pts: i64, keyframe: bool) -> Packet {
        let mut packet = Packet::new(1000);
        packet.set_pts(Some(pts));
        packet.set_dts(Some(pts));
        if keyframe {
            packet.set_flags(packet::Flags::KEY);
        }
        packet
    }

    fn keyframes(buffer: &ReplayBuffer) -> Vec<i64> {
        buffer
            .packets
            .iter()
            .filter(|stored| stored.video && stored.keyframe)
            .map(|stored| stored.pts)
            .collect()
    }

    fn len(buffer: &ReplayBuffer) -> usize {
        buffer.packets.len()
    }

    #[test]
    fn keeps_everything_inside_the_window() {
        let mut buffer = ReplayBuffer::new(Duration::from_secs(10));
        for second in 0..5 {
            buffer.push(true, video(second * 1_000_000, true));
        }
        assert_eq!(len(&buffer), 5);
    }

    #[test]
    fn drops_only_whole_keyframe_groups() {
        let mut buffer = ReplayBuffer::new(Duration::from_secs(5));
        for frame in 0..20 {
            buffer.push(true, video(frame * 1_000_000, frame % 2 == 0));
        }
        // Keyframes at 0, 2, ..., 18 seconds; the window reaching back from 18 starts at 13,
        // inside the group that opened at 12, so that group and everything after it stays.
        assert_eq!(
            keyframes(&buffer),
            vec![12_000_000, 14_000_000, 16_000_000, 18_000_000]
        );
        assert_eq!(len(&buffer), 8);
    }

    #[test]
    fn keeps_at_least_the_latest_keyframe_group() {
        let mut buffer = ReplayBuffer::new(Duration::from_secs(1));
        for frame in 0..10 {
            buffer.push(true, video(frame * 1_000_000, frame == 0));
        }
        assert_eq!(len(&buffer), 10);
    }

    #[test]
    fn audio_travels_with_the_video_it_heard() {
        let mut buffer = ReplayBuffer::new(Duration::from_secs(5));
        buffer.push(false, video(0, false));
        for frame in 0..10 {
            buffer.push(true, video(frame * 1_000_000, frame % 2 == 0));
        }
        // The window reaching back from 8 seconds covers 3, so the groups starting at 0 and 2
        // seconds fall away, the audio packet with the first of them.
        assert_eq!(len(&buffer), 8);
        assert!(buffer.packets.front().is_some_and(|stored| stored.keyframe));
    }

    #[test]
    fn the_memory_limit_drops_groups_inside_the_window() {
        let mut buffer = ReplayBuffer::with_memory_limit(Duration::from_secs(60), 3500);
        for frame in 0..10 {
            buffer.push(true, video(frame * 1_000_000, frame % 2 == 0));
        }
        // Each packet holds 1000 bytes, so only the newest groups that fit stay.
        assert_eq!(keyframes(&buffer), vec![6_000_000, 8_000_000]);
        assert_eq!(buffer.bytes, 4000);
    }

    #[test]
    fn a_saved_replay_starts_on_a_keyframe_and_keeps_the_window()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use crownos_config::schema::{RecordingQuality, VideoCodec};

        use crate::capture::{CapturedFrame, FramePixels, PixelFormat, ShmFrame};
        use crate::record::video::{
            Crop, KeyframeSchedule, SoftwareBackend, VideoBackend, VideoSettings,
        };

        ffmpeg_next::init()?;
        let frame = CapturedFrame {
            pixels: FramePixels::Memory(Arc::new(ShmFrame::allocate(64, 64, PixelFormat::Bgrx)?)),
            slot: 0,
            generation: 0,
            presented_at: Duration::ZERO,
            damage: Vec::new(),
        };
        let settings = VideoSettings {
            codec: VideoCodec::H264,
            quality: RecordingQuality::Low,
            frames_per_second: 10,
            crop: Crop::Full,
        };
        let Ok(mut encoder) = SoftwareBackend.open(&frame, None, &settings) else {
            eprintln!("no software H.264 encoder; skipped");
            return Ok(());
        };
        let mut buffer = ReplayBuffer::new(Duration::from_secs(3));
        let mut keyframes = KeyframeSchedule::new(2_000_000);
        for index in 0..80 {
            let timestamp = index * 100_000;
            encoder.encode(
                &frame,
                timestamp,
                keyframes.picture_at(timestamp),
                &mut buffer,
            )?;
        }
        encoder.finish(&mut buffer)?;
        let path = std::env::temp_dir().join(format!("crownos-replay-{}.mkv", std::process::id()));
        buffer.save_to(&path, Container::Matroska, encoder.as_ref(), None)?;

        let mut input = ffmpeg_next::format::input(&path)?;
        let packets: Vec<_> = input.packets().map(|(_, packet)| packet).collect();
        std::fs::remove_file(&path)?;
        assert!(packets.first().is_some_and(Packet::is_key));
        // Keyframes come every 2 s; the window reaching back from the last one at 6 s starts
        // at 3 s, inside the group that opened at 2 s, so 6 s of the 8 s recording stay.
        assert_eq!(packets.len(), 60);
        assert_eq!(packets[0].pts(), Some(0));
        Ok(())
    }
}
