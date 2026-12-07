use anyhow::{Context, Result};
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};
use windows::core::{s, w};
use windows::Win32::Foundation::{BOOL, HANDLE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;

static PENDING_CLOSE_DESKTOPS: OnceLock<Mutex<Vec<isize>>> = OnceLock::new();

fn pending_close_queue() -> &'static Mutex<Vec<isize>> {
    PENDING_CLOSE_DESKTOPS.get_or_init(|| Mutex::new(Vec::new()))
}

#[derive(Default)]
struct DesktopHandleTracker {
    initial_desk: Option<isize>,
    owned_desk: Option<isize>,
}

impl DesktopHandleTracker {
    fn switch_to<S, C, E>(
        &mut self,
        current_desk: Option<isize>,
        new_desk: isize,
        mut set_fn: S,
        mut close_fn: C,
        pending: &mut Vec<isize>,
    ) -> std::result::Result<(), E>
    where
        S: FnMut(isize) -> std::result::Result<(), E>,
        C: FnMut(isize) -> std::result::Result<(), ()>,
    {
        if self.initial_desk.is_none() {
            self.initial_desk = current_desk;
        }
        if let Err(e) = set_fn(new_desk) {
            let _ = close_fn(new_desk);
            return Err(e);
        }
        if let Some(old) = self.owned_desk.replace(new_desk) {
            if old != new_desk && Some(old) != self.initial_desk && close_fn(old).is_err() {
                if !pending.contains(&old) {
                    pending.push(old);
                }
            }
        }
        Ok(())
    }

    fn release_on_exit<S, C, E>(
        &mut self,
        mut set_fn: S,
        mut close_fn: C,
        pending: &mut Vec<isize>,
    ) where
        S: FnMut(isize) -> std::result::Result<(), E>,
        C: FnMut(isize) -> std::result::Result<(), ()>,
    {
        if let Some(old) = self.owned_desk.take() {
            if let Some(init) = self.initial_desk {
                if init != old {
                    let _ = set_fn(init);
                }
            }
            if Some(old) != self.initial_desk && close_fn(old).is_err() && !pending.contains(&old)
            {
                pending.push(old);
            }
        }
    }
}

fn drain_pending_closes<C>(pending: &mut Vec<isize>, mut close_fn: C)
where
    C: FnMut(isize) -> std::result::Result<(), ()>,
{
    pending.retain(|&h| close_fn(h).is_err());
}

fn set_hdesk(raw: isize) -> windows::core::Result<()> {
    unsafe { SetThreadDesktop(HDESK(raw as *mut c_void)) }
}

fn close_hdesk(raw: isize) -> std::result::Result<(), ()> {
    if raw == 0 {
        return Ok(());
    }
    unsafe { CloseDesktop(HDESK(raw as *mut c_void)) }.map_err(|_| ())
}

#[derive(Default)]
struct ThreadDesktopGuard {
    tracker: DesktopHandleTracker,
}

impl Drop for ThreadDesktopGuard {
    fn drop(&mut self) {
        let mut pending = pending_close_queue()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.tracker
            .release_on_exit(set_hdesk, close_hdesk, &mut pending);
    }
}

thread_local! {
    static THREAD_DESKTOP: RefCell<ThreadDesktopGuard> = RefCell::new(ThreadDesktopGuard::default());
}

fn desktop_name(hdesk: HDESK) -> Option<String> {
    if hdesk.0.is_null() {
        return None;
    }
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(hdesk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut c_void),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
    };
    if ok.is_err() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Name of the desktop currently receiving user input (`Default`, `Winlogon` while locked or on
/// a UAC prompt, ...). `None` while it cannot be opened (mid-switch, or no access to it).
pub fn input_desktop_name() -> Option<String> {
    unsafe {
        let desk = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS).ok()?;
        let name = desktop_name(desk);
        let _ = CloseDesktop(desk);
        name
    }
}

/// Name of the desktop the calling thread is attached to.
pub fn thread_desktop_name() -> Option<String> {
    unsafe { GetThreadDesktop(GetCurrentThreadId()).ok().and_then(desktop_name) }
}

/// `true` when the input desktop is known and is not the calling thread's desktop (a lock,
/// unlock or UAC switch happened since this thread attached).
pub fn input_desktop_moved_away() -> bool {
    match (input_desktop_name(), thread_desktop_name()) {
        (Some(input), Some(current)) => input != current,
        _ => false,
    }
}

/// Ensures the calling thread is attached to the current active input desktop (`Default` or
/// `Winlogon` on lockscreen/UAC). Returns `Ok(true)` if the desktop changed.
///
/// Never call this on a thread that already created D3D/DXGI objects: after a desktop switch
/// such a thread cannot get a working DXGI duplication again (Pitfall #22); screen capture
/// follows desktops by moving to a fresh thread instead (`capture::DesktopBoundCapturer`).
pub fn sync_thread_to_input_desktop() -> Result<bool> {
    {
        let mut pending = pending_close_queue()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        drain_pending_closes(&mut pending, close_hdesk);
    }

    unsafe {
        // DESKTOP_ALL_ACCESS (0x01FF) covers read/write/switch/hooks for capture & SendInput
        let input_desk = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(0x01FF),
        )
        .context("OpenInputDesktop failed")?;

        let cur_desk = GetThreadDesktop(GetCurrentThreadId()).ok();
        let cur_name = cur_desk.and_then(desktop_name);
        let target_name = desktop_name(input_desk);

        if cur_name.is_some() && cur_name == target_name {
            let _ = CloseDesktop(input_desk);
            return Ok(false);
        }

        let current_raw = cur_desk.map(|h| h.0 as isize).filter(|&v| v != 0);
        let new_raw = input_desk.0 as isize;

        let res = THREAD_DESKTOP.with(|cell| {
            let mut guard = cell.borrow_mut();
            let mut pending = pending_close_queue()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard
                .tracker
                .switch_to(current_raw, new_raw, set_hdesk, close_hdesk, &mut pending)
        });
        res.context("SetThreadDesktop failed")?;
        if let Some(name) = target_name {
            tracing::info!("switched thread desktop to '{}'", name);
        }
        Ok(true)
    }
}

/// Sends a real Windows Secure Attention Sequence (Ctrl+Alt+Del) via `sas.dll`.
/// Requires running as SYSTEM / elevated service with `SoftwareSASGeneration` enabled.
pub fn send_sas_ctrl_alt_del() -> Result<()> {
    type SendSasFn = unsafe extern "system" fn(BOOL);
    unsafe {
        let hmod = LoadLibraryW(w!("sas.dll")).context("无法加载 sas.dll")?;
        let proc = GetProcAddress(hmod, s!("SendSAS")).context("sas.dll 未导出 SendSAS")?;
        let func: SendSasFn = std::mem::transmute(proc);
        func(BOOL(0)); // AsUser = FALSE (service / SYSTEM mode)
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_closes_old_handle_only_after_switching_and_keeps_initial() {
        let mut tracker = DesktopHandleTracker::default();
        let mut pending = Vec::new();
        let mut closed = Vec::new();
        let mut current = 100isize;

        tracker
            .switch_to(
                Some(current),
                200,
                |h| {
                    current = h;
                    Ok::<(), ()>(())
                },
                |h| {
                    closed.push(h);
                    Ok(())
                },
                &mut pending,
            )
            .unwrap();
        assert!(closed.is_empty(), "active H1 must stay open after SetThreadDesktop");
        assert_eq!(tracker.initial_desk, Some(100));
        assert_eq!(tracker.owned_desk, Some(200));

        tracker
            .switch_to(
                Some(current),
                300,
                |h| {
                    current = h;
                    Ok::<(), ()>(())
                },
                |h| {
                    closed.push(h);
                    Ok(())
                },
                &mut pending,
            )
            .unwrap();
        assert_eq!(closed, vec![200], "H1 must be closed once H2 is active");
        assert!(!closed.contains(&100), "initial desktop handle must never be closed");
        assert_eq!(tracker.owned_desk, Some(300));
        assert!(pending.is_empty());
    }

    #[test]
    fn tracker_closes_new_handle_on_set_failure_and_keeps_owned() {
        let mut tracker = DesktopHandleTracker::default();
        let mut pending = Vec::new();
        let mut closed = Vec::new();

        tracker
            .switch_to(
                Some(100),
                200,
                |_| Ok::<(), ()>(()),
                |h| {
                    closed.push(h);
                    Ok(())
                },
                &mut pending,
            )
            .unwrap();

        let err = tracker.switch_to(
            Some(200),
            300,
            |_| Err::<(), &'static str>("access denied"),
            |h| {
                closed.push(h);
                Ok(())
            },
            &mut pending,
        );
        assert!(err.is_err());
        assert_eq!(closed, vec![300], "failed new handle must be closed immediately");
        assert_eq!(tracker.owned_desk, Some(200));
    }

    #[test]
    fn tracker_queues_busy_handles_for_later_drain() {
        let mut tracker = DesktopHandleTracker::default();
        let mut pending = Vec::new();

        tracker
            .switch_to(Some(100), 200, |_| Ok::<(), ()>(()), |_| Ok(()), &mut pending)
            .unwrap();
        tracker
            .switch_to(Some(200), 300, |_| Ok::<(), ()>(()), |_| Err(()), &mut pending)
            .unwrap();
        assert_eq!(pending, vec![200]);

        let mut drained = Vec::new();
        drain_pending_closes(&mut pending, |h| {
            drained.push(h);
            Ok(())
        });
        assert_eq!(drained, vec![200]);
        assert!(pending.is_empty());
    }

    #[test]
    fn tracker_release_on_exit_restores_initial_or_defers_busy_handle() {
        let mut tracker = DesktopHandleTracker::default();
        let mut pending = Vec::new();
        let active = std::cell::Cell::new(100isize);
        let mut closed = Vec::new();

        tracker
            .switch_to(
                Some(active.get()),
                200,
                |h| {
                    active.set(h);
                    Ok::<(), ()>(())
                },
                |_| Ok(()),
                &mut pending,
            )
            .unwrap();

        tracker.release_on_exit(
            |h| {
                active.set(h);
                Ok::<(), ()>(())
            },
            |h| {
                if h == active.get() {
                    Err(())
                } else {
                    closed.push(h);
                    Ok(())
                }
            },
            &mut pending,
        );
        assert_eq!(active.get(), 100);
        assert_eq!(closed, vec![200]);
        assert!(tracker.owned_desk.is_none());
        assert!(pending.is_empty());

        // When SetThreadDesktop(initial) fails at thread teardown, CloseDesktop returns ERROR_BUSY
        // and the handle is queued to be closed on the next drain.
        let mut tracker2 = DesktopHandleTracker::default();
        tracker2
            .switch_to(Some(100), 400, |_| Ok::<(), ()>(()), |_| Ok(()), &mut pending)
            .unwrap();
        tracker2.release_on_exit(|_| Err::<(), ()>(()), |_| Err(()), &mut pending);
        assert_eq!(pending, vec![400]);

        let mut closed_after = Vec::new();
        drain_pending_closes(&mut pending, |h| {
            closed_after.push(h);
            Ok(())
        });
        assert_eq!(closed_after, vec![400]);
        assert!(pending.is_empty());
    }
}
