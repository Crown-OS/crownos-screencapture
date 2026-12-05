use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use crownos_ipc::RemoteError;
use crownos_ipc::{ServiceBuilder, blocking};
use signal_hook::consts::{SIGINT, SIGTERM};

use super::RecordError;
use crate::protocol::protocol::{self, Handler};
use crate::util::wakeup::Wakeup;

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

/// The encode thread's queue of replay save requests: the IPC handler hands a path over and
/// waits for the written file's path back, and the queue's descriptor wakes the encode thread.
/// One queued save: the path to write and the channel its answer travels back on.
type SaveRequest = (String, mpsc::Sender<Result<String, String>>);

#[derive(Debug, Clone)]
pub struct SaveState {
    requests: Arc<Mutex<VecDeque<SaveRequest>>>,
    wakeup: Arc<Wakeup>,
}

impl SaveState {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            requests: Arc::default(),
            wakeup: Arc::new(Wakeup::new()?),
        })
    }

    /// Asks the encode thread to save the replay buffer to `path`, returning the written path.
    fn request(&self, path: String) -> Result<String, RemoteError> {
        let (reply, replied) = mpsc::channel();
        self.requests
            .lock()
            .expect("save queue")
            .push_back((path, reply));
        self.wakeup.wake();
        replied
            .recv_timeout(Duration::from_secs(60))
            .map_err(|_| RemoteError::handler("the recorder did not answer"))?
            .map_err(RemoteError::handler)
    }

    /// Every queued request, oldest first; the encode thread calls this between jobs.
    pub fn take(&self) -> Vec<SaveRequest> {
        self.requests
            .lock()
            .expect("save queue")
            .drain(..)
            .collect()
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
