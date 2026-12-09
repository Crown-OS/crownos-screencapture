use anyhow::{Context, Result};

use super::announce::{Capture, announce};
use crate::Client;
use crate::cli::SaveArgs;
use crate::config::Settings;
use crate::record::Container;
use crate::util::paths::timestamped_file;

const REPLAY_PREFIX: &str = "Replay";

/// Asks the running replay to save its buffer. Errors when nothing is recording.
pub fn run(arguments: SaveArgs) -> Result<()> {
    let path = match arguments.path {
        Some(path) => path,
        None => {
            let settings = Settings::load();
            timestamped_file(
                &settings.recording_directory(),
                REPLAY_PREFIX,
                Container::from(settings.0.video_container).extension(),
            )
        }
    };
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory)
            .with_context(|| format!("cannot create {}", directory.display()))?;
    }
    let mut recorder = Client::connect().context("no recording is running")?;
    let saved = recorder
        .save(path.display().to_string())
        .and_then(|pending| recorder.wait(pending, None))
        .context("the recorder could not save the replay")?;
    println!("{saved}");
    announce(Capture::Recording, std::path::Path::new(&saved));
    Ok(())
}
