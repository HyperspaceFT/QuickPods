//! Pauses and resumes playback through Windows' system media controls, the
//! sessions that browsers, Spotify and most players publish. Only sessions
//! that are actually playing get paused, and only those get resumed, so taking
//! a bud out never starts something that was not playing.

use std::sync::OnceLock;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
};
use windows::Win32::Foundation::ERROR_TIMEOUT;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::core::{Error, Result, RuntimeType};
use windows_future::IAsyncOperation;

use crate::log::log;

/// How long one call may take before it is given up, so an app that never
/// answers cannot hold up every later request.
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq)]
pub enum Media {
    Pause,
    Resume,
}

/// Queues a request; a background thread carries it out, because the WinRT
/// calls block until each app answers.
pub fn send(request: Media) {
    static WORKER: OnceLock<Sender<Media>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let (tx, rx) = channel::<Media>();
        std::thread::spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            // Sessions paused by the last Pause. Kept as sessions rather than
            // app ids: one app (a browser) can publish several.
            let mut paused: Vec<Session> = Vec::new();
            for request in rx {
                match request {
                    Media::Pause => {
                        if let Err(e) = pause(&mut paused) {
                            log(format!("media control failed: {}", e.message()));
                        }
                    }
                    Media::Resume => resume(&mut paused),
                }
            }
        });
        tx
    });
    let _ = worker.send(request);
}

/// Waits for `op`, at most TIMEOUT.
fn wait<T: RuntimeType + Send + 'static>(op: IAsyncOperation<T>) -> Result<T> {
    let (tx, rx) = channel();
    op.when(move |result| {
        let _ = tx.send(result);
    })?;
    rx.recv_timeout(TIMEOUT).unwrap_or_else(|_| {
        let _ = op.Cancel();
        Err(Error::from_hresult(ERROR_TIMEOUT.to_hresult()))
    })
}

fn sessions() -> Result<Vec<Session>> {
    let manager = wait(GlobalSystemMediaTransportControlsSessionManager::RequestAsync()?)?;
    let list = manager.GetSessions()?;
    (0..list.Size()?).map(|i| list.GetAt(i)).collect()
}

fn app(session: &Session) -> String {
    session.SourceAppUserModelId().map(|id| id.to_string()).unwrap_or_default()
}

fn pause(paused: &mut Vec<Session>) -> Result<()> {
    paused.clear();
    for session in sessions()? {
        // One app failing or not answering does not stop the others.
        let playing = session.GetPlaybackInfo().and_then(|info| info.PlaybackStatus());
        match playing {
            Ok(PlaybackStatus::Playing) => {}
            Ok(_) => continue,
            Err(e) => {
                log(format!("could not read {}: {}", app(&session), e.message()));
                continue;
            }
        }
        match session.TryPauseAsync().and_then(wait) {
            Ok(true) => {
                log(format!("paused {}", app(&session)));
                paused.push(session);
            }
            Ok(false) => {}
            Err(e) => {
                // It may still pause after the timeout; resuming one that is
                // already playing does nothing, so keep it for the resume.
                log(format!("could not pause {}: {}", app(&session), e.message()));
                paused.push(session);
            }
        }
    }
    if paused.is_empty() {
        log("nothing was playing");
    }
    Ok(())
}

fn resume(paused: &mut Vec<Session>) {
    for session in paused.drain(..) {
        match session.TryPlayAsync().and_then(wait) {
            Ok(true) => log(format!("resumed {}", app(&session))),
            Ok(false) => log(format!("{} did not resume", app(&session))),
            Err(e) => log(format!("could not resume {}: {}", app(&session), e.message())),
        }
    }
}
