use std::time::Duration;

use anyhow::Result;

use super::announce::RecordingNotice;
use super::record::{audio_nodes, listen_for_requests, resolve_target};
use crate::capture::WaylandCapture;
use crate::cli::{ReplayArgs, Selection};
use crate::config::Settings;
use crate::record::video::{Crop, VideoSettings};
use crate::record::{Container, SaveState, ScreenRecording, record_replay};

/// Keeps the last `arguments.window` minutes of the screen in memory until stopped, writing them
/// whenever `crownos-screenshot save` asks.
pub fn run(arguments: ReplayArgs) -> Result<()> {
    std::thread::sleep(Duration::from_millis(arguments.record.delay));
    let settings = Settings::load();
    let mut capture = WaylandCapture::connect()?;
    let Some((target, region)) =
        resolve_target(&mut capture, Selection::from(arguments.record.target))?
    else {
        return Ok(());
    };
    std::thread::sleep(Duration::from_secs(settings.0.countdown_seconds.into()));
    let window = Duration::from_secs(arguments.window.max(1) * 60);
    let recording = ScreenRecording {
        target,
        region,
        cursor: settings.cursor(),
        video: VideoSettings {
            codec: settings.0.video_codec,
            quality: settings.0.quality,
            frames_per_second: settings.0.frame_rate,
            crop: Crop::Full,
        },
        encoder: arguments.record.encoder,
        audio: if arguments.record.no_audio {
            Vec::new()
        } else {
            audio_nodes(&settings)
        },
        container: Container::from(settings.0.video_container),
        // A replay writes only when asked, and chooses its path then.
        path: std::path::PathBuf::new(),
    };
    let save = SaveState::new()?;
    let stop = listen_for_requests(Some(save.clone()))?;
    let mut notice = RecordingNotice::new(stop.clone());
    record_replay(
        &mut capture,
        &recording,
        window,
        &stop,
        &save,
        &mut || notice.show("Recording replay"),
    )?;
    notice.dismiss();
    Ok(())
}
