use std::collections::VecDeque;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use crownos_ipc::{RemoteError, ServiceBuilder, blocking};
use signal_hook::consts::{SIGINT, SIGTERM};

use super::RecordError;
use crate::protocol::protocol::{self, Handler};
use crate::util::wakeup::Wakeup;

/// How long `crownos-screenshot save` waits for the replay buffer to be written.
const SAVE_TIMEOUT: Duration = Duration::from_secs(60);

/// Set once anything asks the recording to finish; its descriptor turns readable at the same
/// time, so a recorder can sleep in `poll` until then.
#[derive(Debug, Clone)]
pub struct StopSignal {
    raised: Arc<AtomicBool>,
    wakeup: Arc<Wakeup>,
}

impl StopSignal {
    pub fn new() -> Result<Self, RecordError> {
        Ok(Self {
            raised: Arc::default(),
            wakeup: Arc::new(Wakeup::new()?),
        })
    }

    pub fn raise(&self) {
        self.raised.store(true, Ordering::Release);
        self.wakeup.wake();
    }

    pub fn is_raised(&self) -> bool {
        self.raised.load(Ordering::Acquire)
    }

    /// Raises the signal on SIGINT and SIGTERM.
    pub fn on_termination(&self) -> Result<(), RecordError> {
        for signal in [SIGINT, SIGTERM] {
            signal_hook::flag::register(signal, Arc::clone(&self.raised))?;
            signal_hook::low_level::pipe::register(signal, self.wakeup.writer()?)?;
        }
        Ok(())
    }

    /// Serves `crownos-screenshot stop`, and `save` when the recording is a replay, for as long
    /// as the recording runs.
    pub fn serve_requests(&self, save: Option<SaveState>) -> Result<(), RecordError> {
        if protocol::Client::connect().is_ok() {
            return Err(RecordError::AlreadyRecording);
        }
        let mut server = ServiceBuilder::new(protocol::SERVICE).build()?;
        let mut handler = RecordHandler {
            stop: self.clone(),
            save,
        };
        thread::spawn(move || {
            let stop = handler.stop.clone();
            let served = blocking::serve(&mut server, |server, peer, message| {
                protocol::dispatch(&mut handler, server, peer, message)?;
                Ok(!stop.is_raised())
            });
            if let Err(error) = served {
                tracing::warn!("recorder service stopped: {error}");
            }
        });
        Ok(())
    }
}

impl AsFd for StopSignal {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.wakeup.as_fd()
    }
}

struct RecordHandler {
    stop: StopSignal,
    save: Option<SaveState>,
}

impl Handler for RecordHandler {
    fn stop(&mut self) {
        self.stop.raise();
    }

    fn save(&mut self, path: String) -> Result<String, RemoteError> {
        self.save
            .clone()
            .ok_or_else(|| RemoteError::handler("a plain recording has no replay buffer"))?
            .request(path)
    }
}

/// One queued save: the path to write and the channel that takes the answer back.
type SaveRequest = (String, mpsc::Sender<Result<String, String>>);

/// The queue of replay save requests. The IPC handler puts a path in and waits for the path of
/// the written file. The encode thread empties the queue between jobs.
#[derive(Debug, Clone, Default)]
pub struct SaveState {
    requests: Arc<Mutex<VecDeque<SaveRequest>>>,
}

impl SaveState {
    /// Asks the encode thread to save the replay buffer to `path`, returning the written path.
    fn request(&self, path: String) -> Result<String, RemoteError> {
        let (reply, replied) = mpsc::channel();
        self.queue().push_back((path, reply));
        replied
            .recv_timeout(SAVE_TIMEOUT)
            .map_err(|_| RemoteError::handler("the recorder did not answer"))?
            .map_err(RemoteError::handler)
    }

    /// Every queued request, oldest first.
    pub fn take(&self) -> Vec<SaveRequest> {
        self.queue().drain(..).collect()
    }

    fn queue(&self) -> MutexGuard<'_, VecDeque<SaveRequest>> {
        self.requests.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};

    use super::*;

    #[test]
    fn raising_wakes_the_descriptor() -> Result<(), RecordError> {
        let stop = StopSignal::new()?;
        let readable = |stop: &StopSignal| {
            let mut fds = [PollFd::new(stop, PollFlags::IN)];
            poll(&mut fds, Some(&Timespec::default())).map(|ready| ready > 0)
        };
        assert!(!stop.is_raised());
        assert!(!readable(&stop).map_err(std::io::Error::from)?);
        stop.clone().raise();
        assert!(stop.is_raised());
        assert!(readable(&stop).map_err(std::io::Error::from)?);
        Ok(())
    }
}
