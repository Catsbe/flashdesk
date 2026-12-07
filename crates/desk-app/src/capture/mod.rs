pub mod dxgi;
pub mod monitors;

use anyhow::Result;
use dxgi::{CaptureOutcome, ScreenCapturer};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Anything the host capture loop can pull frames from: the real DXGI/GDI capturer, or a
/// synthetic desktop for the `--link-bench` end-to-end benchmark.
///
/// Not `Send` on purpose: sources are created *inside* the capture thread (DXGI/COM objects stay
/// on the thread that created them) through a [`FrameSourceFactory`].
pub trait FrameSource {
    /// Native (pre-resolution-cap) even frame size.
    fn dimensions(&self) -> (u32, u32);
    /// Waits up to `timeout_ms` for a new frame; with `force_frame` returns a repeat of the last
    /// picture (`content_changed == false`) instead of `Unchanged`.
    fn capture_next(&mut self, timeout_ms: u32, force_frame: bool) -> Result<CaptureOutcome>;
    fn is_gdi_fallback(&self) -> bool {
        false
    }
}

impl FrameSource for ScreenCapturer {
    fn dimensions(&self) -> (u32, u32) {
        ScreenCapturer::dimensions(self)
    }

    fn capture_next(&mut self, timeout_ms: u32, force_frame: bool) -> Result<CaptureOutcome> {
        ScreenCapturer::capture_next(self, timeout_ms, force_frame)
    }

    fn is_gdi_fallback(&self) -> bool {
        ScreenCapturer::is_gdi_fallback(self)
    }
}

/// Opens a frame source for `(monitor_index, agent_mode)` on the calling (capture) thread.
pub type FrameSourceFactory =
    Arc<dyn Fn(u32, bool) -> Result<Box<dyn FrameSource>> + Send + Sync>;

/// Opens the real desktop capturer, or the injected source when a factory is provided.
///
/// Agent mode (SYSTEM `--agent`) gets a [`DesktopBoundCapturer`] that follows the input desktop
/// across lock / unlock / UAC switches.
pub fn open_frame_source(
    factory: Option<&FrameSourceFactory>,
    monitor_index: u32,
    agent_mode: bool,
) -> Result<Box<dyn FrameSource>> {
    match factory {
        Some(f) => f(monitor_index, agent_mode),
        None if agent_mode => Ok(Box::new(DesktopBoundCapturer::open(monitor_index)?)),
        None => Ok(Box::new(ScreenCapturer::open(monitor_index, false)?)),
    }
}

/// How often the input desktop is compared with the capture worker's desktop. Opening the input
/// desktop and reading its name costs a few microseconds.
const DESKTOP_CHECK_INTERVAL: Duration = Duration::from_millis(200);
/// Back-off after a restarted worker still could not attach to the input desktop (e.g. no
/// access to it), so a persistent failure does not respawn threads five times a second.
const DESKTOP_RETRY_BACKOFF: Duration = Duration::from_secs(2);
/// How long dropping a worker waits for it to release its D3D objects before detaching it.
const WORKER_EXIT_WAIT: Duration = Duration::from_millis(500);
/// Consecutive `Reacquired` outcomes on the same worker without delivering a frame before
/// assuming DXGI on that thread is wedged (e.g. poisoned by a `Winlogon -> Default` switch)
/// and moving capture to a fresh thread.
const WORKER_REACQUIRE_RESPAWN_THRESHOLD: u32 = 2;
/// Settle pause before spawning a replacement worker after an unhealthy worker exits.
const UNHEALTHY_RESPAWN_SETTLE: Duration = Duration::from_millis(80);
/// Minimum interval between unhealthy-worker respawns so persistent failures cannot spin.
const UNHEALTHY_RESPAWN_BACKOFF: Duration = Duration::from_secs(2);

fn should_respawn_unhealthy_worker(
    consecutive_reacquired: u32,
    now: Instant,
    backoff_until: Option<Instant>,
) -> bool {
    consecutive_reacquired >= WORKER_REACQUIRE_RESPAWN_THRESHOLD
        && backoff_until.is_none_or(|t| now >= t)
}

/// Real screen capture for agent mode, following the input desktop (`Default` <-> `Winlogon` on
/// lock / unlock / UAC) by **moving to a new thread** instead of re-attaching the old one.
///
/// A thread that has already created D3D/DXGI objects never gets a working duplication again
/// after `SetThreadDesktop`: `AcquireNextFrame` returns `DXGI_ERROR_ACCESS_LOST` right after
/// every rebuild, forever, so the viewer froze on the last picture until it reconnected (a new
/// session = a new thread, which works). Measured on 2026-11-29, Pitfall #22. So the
/// DXGI/GDI capturer lives on a worker thread that attaches to the input desktop *before* it
/// touches D3D; when the input desktop changes, the worker is dropped and a fresh one is started,
/// and the capture loop gets `Reacquired` (forces a keyframe).
pub struct DesktopBoundCapturer {
    monitor_index: u32,
    worker: Option<CaptureWorker>,
    next_desktop_check: Instant,
    /// Set when a new worker could not attach to the input desktop: no restarts before then.
    restart_backoff_until: Option<Instant>,
    /// Consecutive `Reacquired` results from the current worker with no delivered frame.
    consecutive_reacquired: u32,
    /// Cool-down after respawning an unhealthy worker on the same desktop.
    unhealthy_respawn_backoff_until: Option<Instant>,
}

struct CaptureWorker {
    /// `(timeout_ms, force_frame)` requests; dropping it ends the worker.
    req_tx: SyncSender<(u32, bool)>,
    resp_rx: Receiver<Result<CaptureOutcome>>,
    handle: JoinHandle<()>,
    /// Desktop the worker attached to before opening the capturer. Nothing on the worker thread
    /// switches desktops afterwards, so this stays the thread's real desktop.
    desktop: Option<String>,
    /// Start-up snapshot (frame size, GDI fallback). Not updated if the capturer later falls
    /// back to GDI or re-creates its duplication; only the session start reads them.
    dims: (u32, u32),
    gdi: bool,
}

impl CaptureWorker {
    fn spawn(monitor_index: u32) -> Result<Self> {
        let (req_tx, req_rx) = sync_channel::<(u32, bool)>(1);
        let (resp_tx, resp_rx) = sync_channel::<Result<CaptureOutcome>>(1);
        let (ready_tx, ready_rx) =
            sync_channel::<Result<(Option<String>, (u32, u32), bool)>>(1);
        let handle = std::thread::Builder::new()
            .name("flashdesk-capture-desk".into())
            .spawn(move || {
                // Fresh thread, no D3D objects yet: attaching here is what keeps DXGI working.
                if let Err(e) = crate::service::desktop::sync_thread_to_input_desktop() {
                    tracing::warn!("capture worker cannot attach to the input desktop: {e:#}");
                }
                let desktop = crate::service::desktop::thread_desktop_name();
                let mut cap = match ScreenCapturer::open(monitor_index, true) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok((desktop, cap.dimensions(), cap.is_gdi_fallback())));
                while let Ok((timeout_ms, force)) = req_rx.recv() {
                    if resp_tx.send(cap.capture_next(timeout_ms, force)).is_err() {
                        break;
                    }
                }
            })?;
        match ready_rx.recv() {
            Ok(Ok((desktop, dims, gdi))) => Ok(Self {
                req_tx,
                resp_rx,
                handle,
                desktop,
                dims,
                gdi,
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                anyhow::bail!("capture worker exited during start-up")
            }
        }
    }

    /// Ends the worker so its D3D objects are released on their own thread. Waits briefly (the
    /// next duplication of the same output should not overlap the old one) but never blocks on a
    /// worker stuck in a driver call.
    fn stop(self) {
        let CaptureWorker { req_tx, resp_rx, handle, .. } = self;
        drop(req_tx);
        drop(resp_rx);
        let deadline = Instant::now() + WORKER_EXIT_WAIT;
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if handle.is_finished() {
            let _ = handle.join();
        } else {
            tracing::warn!("capture worker still busy after {WORKER_EXIT_WAIT:?}; detaching it");
        }
    }
}

impl DesktopBoundCapturer {
    pub fn open(monitor_index: u32) -> Result<Self> {
        let worker = CaptureWorker::spawn(monitor_index)?;
        tracing::info!(
            "capture worker started on desktop '{}'",
            worker.desktop.as_deref().unwrap_or("?")
        );
        Ok(Self {
            monitor_index,
            worker: Some(worker),
            next_desktop_check: Instant::now() + DESKTOP_CHECK_INTERVAL,
            restart_backoff_until: None,
            consecutive_reacquired: 0,
            unhealthy_respawn_backoff_until: None,
        })
    }

    /// Moves capture to a fresh thread when the input desktop is no longer the worker's desktop.
    /// Returns `Ok(true)` when the worker was replaced.
    fn follow_input_desktop(&mut self, now: Instant) -> Result<bool> {
        self.next_desktop_check = now + DESKTOP_CHECK_INTERVAL;
        if self.restart_backoff_until.is_some_and(|t| now < t) {
            return Ok(false);
        }
        let Some(input) = crate::service::desktop::input_desktop_name() else {
            return Ok(false); // mid-switch: look again at the next check
        };
        let current = self.worker.as_ref().and_then(|w| w.desktop.clone());
        if current.as_deref() == Some(input.as_str()) {
            return Ok(false);
        }
        tracing::info!(
            "input desktop changed '{}' -> '{input}'; moving capture to a new thread",
            current.as_deref().unwrap_or("?")
        );
        if let Some(old) = self.worker.take() {
            old.stop();
        }
        self.consecutive_reacquired = 0;
        self.unhealthy_respawn_backoff_until = None;
        let worker = CaptureWorker::spawn(self.monitor_index)?;
        if worker.desktop.as_deref() == Some(input.as_str()) {
            self.restart_backoff_until = None;
        } else {
            tracing::warn!(
                "capture worker attached to '{}' instead of input desktop '{input}'; retrying in {DESKTOP_RETRY_BACKOFF:?}",
                worker.desktop.as_deref().unwrap_or("?")
            );
            self.restart_backoff_until = Some(now + DESKTOP_RETRY_BACKOFF);
        }
        self.worker = Some(worker);
        Ok(true)
    }

    /// Replaces a worker on the same desktop whose DXGI duplication keeps losing without
    /// delivering a frame (for instance right after a `Winlogon -> Default` UAC return).
    fn respawn_unhealthy_worker(&mut self) -> Result<()> {
        let desktop = self
            .worker
            .as_ref()
            .and_then(|w| w.desktop.clone())
            .unwrap_or_else(|| "?".to_string());
        tracing::warn!(
            "capture worker on desktop '{desktop}' returned {} consecutive Reacquired without a frame; respawning on a fresh thread",
            self.consecutive_reacquired
        );
        if let Some(old) = self.worker.take() {
            old.stop();
        }
        self.consecutive_reacquired = 0;
        std::thread::sleep(UNHEALTHY_RESPAWN_SETTLE);
        self.unhealthy_respawn_backoff_until = Some(Instant::now() + UNHEALTHY_RESPAWN_BACKOFF);
        let worker = CaptureWorker::spawn(self.monitor_index)?;
        self.worker = Some(worker);
        Ok(())
    }
}

impl FrameSource for DesktopBoundCapturer {
    fn dimensions(&self) -> (u32, u32) {
        self.worker.as_ref().map_or((0, 0), |w| w.dims)
    }

    fn capture_next(&mut self, timeout_ms: u32, force_frame: bool) -> Result<CaptureOutcome> {
        let now = Instant::now();
        if now >= self.next_desktop_check && self.follow_input_desktop(now)? {
            return Ok(CaptureOutcome::Reacquired);
        }
        if should_respawn_unhealthy_worker(
            self.consecutive_reacquired,
            now,
            self.unhealthy_respawn_backoff_until,
        ) {
            self.respawn_unhealthy_worker()?;
            return Ok(CaptureOutcome::Reacquired);
        }
        if self.worker.is_none() {
            // A previous restart failed (desktop mid-switch); try again now.
            let worker = CaptureWorker::spawn(self.monitor_index)?;
            self.worker = Some(worker);
            self.consecutive_reacquired = 0;
            return Ok(CaptureOutcome::Reacquired);
        }
        let worker = self.worker.as_ref().expect("worker present");
        let res = worker
            .req_tx
            .send((timeout_ms, force_frame))
            .map_err(|_| anyhow::anyhow!("capture worker exited"))
            .and_then(|_| {
                worker
                    .resp_rx
                    .recv()
                    .map_err(|_| anyhow::anyhow!("capture worker exited"))?
            });
        match &res {
            Ok(CaptureOutcome::Frame(_)) => {
                self.consecutive_reacquired = 0;
                self.unhealthy_respawn_backoff_until = None;
            }
            Ok(CaptureOutcome::Reacquired) => {
                self.consecutive_reacquired = self.consecutive_reacquired.saturating_add(1);
                // Usually the duplication was lost to a desktop switch: follow it on the next call
                // instead of waiting for the periodic check.
                self.next_desktop_check = Instant::now();
            }
            Ok(CaptureOutcome::Unchanged) => {}
            Err(_) => {
                if self.worker.as_ref().is_some_and(|w| w.handle.is_finished()) {
                    self.worker = None;
                    self.consecutive_reacquired = 0;
                }
            }
        }
        res
    }

    fn is_gdi_fallback(&self) -> bool {
        self.worker.as_ref().is_some_and(|w| w.gdi)
    }
}

impl Drop for DesktopBoundCapturer {
    fn drop(&mut self) {
        if let Some(w) = self.worker.take() {
            w.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unhealthy_worker_respawn_obeys_threshold_and_backoff() {
        let now = Instant::now();
        assert!(!should_respawn_unhealthy_worker(0, now, None));
        assert!(!should_respawn_unhealthy_worker(
            WORKER_REACQUIRE_RESPAWN_THRESHOLD - 1,
            now,
            None,
        ));
        assert!(should_respawn_unhealthy_worker(
            WORKER_REACQUIRE_RESPAWN_THRESHOLD,
            now,
            None,
        ));

        let active_backoff = Some(now + Duration::from_millis(500));
        assert!(!should_respawn_unhealthy_worker(
            WORKER_REACQUIRE_RESPAWN_THRESHOLD,
            now,
            active_backoff,
        ));

        let expired_backoff = Some(now - Duration::from_millis(1));
        assert!(should_respawn_unhealthy_worker(
            WORKER_REACQUIRE_RESPAWN_THRESHOLD,
            now,
            expired_backoff,
        ));
    }
}
