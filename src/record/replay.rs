//! Instant replay: the last few minutes of a recording kept in memory, written to a file on
//! demand. Encoded packets are buffered instead of frames, so an hour of replay costs what an
//! hour of the recording itself costs on disk.

use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use ffmpeg_next::Packet;

use super::clock::RecordingClock;
use super::mux::Muxer;
use super::{Container, EncodedStream, PacketSink, RecordError};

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
    packets: VecDeque<Stored>,
}

impl ReplayBuffer {
    /// A buffer keeping the last `window` of video; audio older than the kept video is dropped
    /// when the replay is saved.
    pub fn new(window: Duration) -> Self {
        Self {
            window: window.as_micros() as i64,
            packets: VecDeque::new(),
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
            .ok_or(RecordError::NoEncoder("replay without a keyframe"))?;
        let origin = self.packets[start].pts;
        let audio_origin = audio.map(|audio| {
            let base = audio.context().time_base();
            origin * i64::from(base.denominator()) / i64::from(base.numerator())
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

    /// Drops everything before the oldest keyframe still inside the window ending at `latest`.
    fn trim(&mut self, latest: i64) {
        let cutoff = latest - self.window;
        while let Some(boundary) = self
            .packets
            .iter()
            .enumerate()
            .filter(|(_, stored)| stored.video && stored.keyframe)
            .nth(1)
            .map(|(index, _)| index)
        {
            if self.packets[boundary].pts > cutoff {
                break;
            }
            for _ in 0..boundary {
                self.packets.pop_front();
            }
        }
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
        let mut packet = Packet::empty();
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
        assert_eq!(keyframes(&buffer), vec![12_000_000, 14_000_000, 16_000_000, 18_000_000]);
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
}
