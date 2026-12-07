use protocol::session::{InputEvent, MonitorInfo, MouseBtn};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::GetLastError;
use windows::Win32::System::StationsAndDesktops::{GetThreadDesktop, SetThreadDesktop, HDESK};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, MapVirtualKeyW, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
    KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MAPVK_VK_TO_VSC,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

#[link(name = "user32")]
extern "system" {
    #[link_name = "GetKeyboardState"]
    fn raw_get_keyboard_state(lp_key_state: *mut u8) -> i32;
}

const XBUTTON1_DATA: u32 = 1;
const XBUTTON2_DATA: u32 = 2;
const VK_CAPITAL: u16 = 0x14;
const VK_NUMLOCK: u16 = 0x90;
const VK_SCROLL: u16 = 0x91;
const SYNC_ERR_LOG_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RetryPolicy {
    max_attempts: usize,
    delay: Duration,
}

fn retry_policy_for_event(event: &InputEvent, agent_mode: bool) -> RetryPolicy {
    if !agent_mode {
        return RetryPolicy {
            max_attempts: 1,
            delay: Duration::ZERO,
        };
    }
    match event {
        InputEvent::Key { pressed: false, .. }
        | InputEvent::MouseButton { pressed: false, .. } => RetryPolicy {
            max_attempts: 9,
            delay: Duration::from_millis(25),
        },
        InputEvent::SyncLockKeys { .. } => RetryPolicy {
            max_attempts: 7,
            delay: Duration::from_millis(25),
        },
        InputEvent::Key { pressed: true, .. }
        | InputEvent::MouseButton { pressed: true, .. } => RetryPolicy {
            max_attempts: 4,
            delay: Duration::from_millis(20),
        },
        InputEvent::MouseMove { .. }
        | InputEvent::MouseWheel { .. }
        | InputEvent::SendSas => RetryPolicy {
            max_attempts: 1,
            delay: Duration::ZERO,
        },
    }
}

/// Per-session host input state that tracks desktop switches and lock-key parity across
/// `Default` <-> `Winlogon` transitions in SYSTEM `--agent` mode.
pub struct HostInputState {
    agent_mode: bool,
    last_desired_locks: Option<(bool, bool, bool)>,
    pending_lock_resync: bool,
    last_sync_err_log: Option<Instant>,
}

impl HostInputState {
    pub fn new(agent_mode: bool) -> Self {
        Self {
            agent_mode,
            last_desired_locks: None,
            pending_lock_resync: false,
            last_sync_err_log: None,
        }
    }

    pub fn inject(&mut self, event: &InputEvent, target_monitor: Option<&MonitorInfo>) -> bool {
        self.inject_with(
            event,
            crate::service::desktop::sync_thread_to_input_desktop,
            |ev| inject_event_once(ev, target_monitor),
            apply_lock_keys_once,
            std::thread::sleep,
        )
    }

    fn inject_with<S, I, L, W>(
        &mut self,
        event: &InputEvent,
        mut sync_desktop: S,
        mut send_event: I,
        mut apply_locks: L,
        mut sleep_fn: W,
    ) -> bool
    where
        S: FnMut() -> anyhow::Result<bool>,
        I: FnMut(&InputEvent) -> bool,
        L: FnMut((bool, bool, bool)) -> bool,
        W: FnMut(Duration),
    {
        if let InputEvent::SyncLockKeys {
            caps_lock,
            num_lock,
            scroll_lock,
        } = event
        {
            self.last_desired_locks = Some((*caps_lock, *num_lock, *scroll_lock));
        }
        let policy = retry_policy_for_event(event, self.agent_mode);
        for attempt in 0..policy.max_attempts {
            if attempt > 0 && !policy.delay.is_zero() {
                sleep_fn(policy.delay);
            }
            if self.agent_mode {
                match sync_desktop() {
                    Ok(true) => {
                        if self.last_desired_locks.is_some()
                            && !matches!(event, InputEvent::SyncLockKeys { .. })
                        {
                            self.pending_lock_resync = true;
                        }
                    }
                    Ok(false) => {}
                    Err(e) => {
                        if attempt + 1 >= policy.max_attempts {
                            if self
                                .last_sync_err_log
                                .is_none_or(|t| t.elapsed() >= SYNC_ERR_LOG_INTERVAL)
                            {
                                tracing::warn!(
                                    "sync_thread_to_input_desktop failed for {event:?}: {e:#}"
                                );
                                self.last_sync_err_log = Some(Instant::now());
                            }
                            return false;
                        }
                        continue;
                    }
                }
            }
            if self.pending_lock_resync && !matches!(event, InputEvent::SyncLockKeys { .. }) {
                if let Some(desired) = self.last_desired_locks {
                    if apply_locks(desired) {
                        self.pending_lock_resync = false;
                    }
                } else {
                    self.pending_lock_resync = false;
                }
            }
            if send_event(event) {
                if matches!(event, InputEvent::SyncLockKeys { .. }) {
                    self.pending_lock_resync = false;
                }
                return true;
            }
        }
        false
    }
}

/// Injects a remote input event onto the local Windows desktop.
/// When `target_monitor` is `Some`, normalized `[0, 1]` coordinates map inside that monitor's
/// physical rectangle; when `None` (composite all-monitors view), they map across the entire
/// virtual desktop bounding box.
#[cfg(test)]
pub fn inject_input(event: &InputEvent, target_monitor: Option<&MonitorInfo>, agent_mode: bool) -> bool {
    HostInputState::new(agent_mode).inject(event, target_monitor)
}

fn apply_lock_keys_once(desired: (bool, bool, bool)) -> bool {
    let probe = probe_lock_states();
    let mut flips_count = 0usize;
    let mut sent = 0u32;
    let mut expected = 0u32;
    let mut last_err = 0u32;
    let ok = sync_lock_keys_with(
        desired,
        || probe.states,
        |inputs| {
            flips_count = inputs.len() / 2;
            expected = inputs.len() as u32;
            sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
            if sent != expected {
                last_err = unsafe { GetLastError().0 };
            }
            sent == expected
        },
    );
    tracing::info!(
        "host sync_lock_keys: desired=({},{},{}) cur=({},{},{}) gks=({},{},{}) kbd_ok={} set_desk_ok={} flips={} sent={}/{} err={}",
        desired.0,
        desired.1,
        desired.2,
        probe.states.0,
        probe.states.1,
        probe.states.2,
        probe.gks_states.0,
        probe.gks_states.1,
        probe.gks_states.2,
        probe.kbd_state_ok,
        probe.set_desk_ok,
        flips_count,
        sent,
        expected,
        last_err,
    );
    ok
}

fn inject_event_once(event: &InputEvent, target_monitor: Option<&MonitorInfo>) -> bool {
    match event {
        InputEvent::MouseMove { norm_x, norm_y } => {
            let (vx, vy, vw, vh) = virtual_screen_rect();
            if vw <= 1 || vh <= 1 {
                return true;
            }
            let nx = norm_x.clamp(0.0, 1.0);
            let ny = norm_y.clamp(0.0, 1.0);

            let (px, py) = match target_monitor {
                Some(m) => (
                    m.left as f64 + nx as f64 * (m.width.saturating_sub(1)) as f64,
                    m.top as f64 + ny as f64 * (m.height.saturating_sub(1)) as f64,
                ),
                None => (
                    vx as f64 + nx as f64 * (vw - 1) as f64,
                    vy as f64 + ny as f64 * (vh - 1) as f64,
                ),
            };

            let abs_x = (((px - vx as f64) * 65535.0) / (vw - 1) as f64)
                .round()
                .clamp(0.0, 65535.0) as i32;
            let abs_y = (((py - vy as f64) * 65535.0) / (vh - 1) as f64)
                .round()
                .clamp(0.0, 65535.0) as i32;

            send_mouse(
                abs_x,
                abs_y,
                0,
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            )
        }
        InputEvent::MouseButton { button, pressed } => {
            let (flags, mouse_data) = match (button, pressed) {
                (MouseBtn::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                (MouseBtn::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                (MouseBtn::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                (MouseBtn::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                (MouseBtn::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                (MouseBtn::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                (MouseBtn::X1, true) => (MOUSEEVENTF_XDOWN, XBUTTON1_DATA),
                (MouseBtn::X1, false) => (MOUSEEVENTF_XUP, XBUTTON1_DATA),
                (MouseBtn::X2, true) => (MOUSEEVENTF_XDOWN, XBUTTON2_DATA),
                (MouseBtn::X2, false) => (MOUSEEVENTF_XUP, XBUTTON2_DATA),
            };
            send_mouse(0, 0, mouse_data, flags)
        }
        InputEvent::MouseWheel { delta_x, delta_y } => {
            let mut ok = true;
            if *delta_y != 0 {
                ok &= send_mouse(0, 0, (*delta_y as i32) as u32, MOUSEEVENTF_WHEEL);
            }
            if *delta_x != 0 {
                ok &= send_mouse(0, 0, (*delta_x as i32) as u32, MOUSEEVENTF_HWHEEL);
            }
            ok
        }
        InputEvent::Key {
            vk,
            scan_code,
            extended,
            pressed,
        } => {
            let input = make_key_input(*vk, *scan_code, *extended, *pressed);
            let inserted = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
            inserted > 0
        }
        InputEvent::SendSas => {
            if let Err(e) = crate::service::desktop::send_sas_ctrl_alt_del() {
                tracing::warn!("SendSAS failed (requires SYSTEM service mode): {e}");
            }
            true
        }
        InputEvent::SyncLockKeys {
            caps_lock,
            num_lock,
            scroll_lock,
        } => apply_lock_keys_once((*caps_lock, *num_lock, *scroll_lock)),
    }
}

fn make_key_input(vk: u16, scan_code: u16, extended: bool, pressed: bool) -> INPUT {
    let mut flags = Default::default();
    if vk == 0 && scan_code != 0 {
        flags |= KEYEVENTF_SCANCODE;
    }
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !pressed {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan_code,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn sync_lock_keys_with<R, S>(desired: (bool, bool, bool), read_state: R, send_inputs: S) -> bool
where
    R: FnOnce() -> (bool, bool, bool),
    S: FnOnce(&[INPUT]) -> bool,
{
    let flips = lock_keys_to_toggle(read_state(), desired);
    if flips.is_empty() {
        return true;
    }
    let inputs = build_lock_toggle_inputs(&flips);
    send_inputs(&inputs)
}

#[derive(Clone, Copy, Debug)]
struct LockProbe {
    states: (bool, bool, bool),
    gks_states: (bool, bool, bool),
    kbd_state_ok: bool,
    set_desk_ok: bool,
}

/// Reads `(effective, gks, kbd_ok)` toggle states `(CapsLock, NumLock, ScrollLock)` for the active
/// desktop using a true `*mut u8` `GetKeyboardState` FFI call.
///
/// Must NOT call `windows::Win32::UI::Input::KeyboardAndMouse::GetKeyboardState`: `windows 0.58.0`
/// forwards `core::mem::transmute(lpkeystate.as_ptr())` derived from `&[u8; 256]`, which triggers
/// LLVM `readonly` UB under `--release` (`opt-level = 3`) and constant-folds `keys` to all zeros.
pub(crate) fn read_lock_toggles_raw() -> ((bool, bool, bool), (bool, bool, bool), bool) {
    let gks = unsafe {
        (
            (GetKeyState(i32::from(VK_CAPITAL)) & 1) != 0,
            (GetKeyState(i32::from(VK_NUMLOCK)) & 1) != 0,
            (GetKeyState(i32::from(VK_SCROLL)) & 1) != 0,
        )
    };
    let mut keys = [0u8; 256];
    // GetKeyboardState issues NtUserGetKeyboardState directly rather than hitting
    // user32!GetKeyState's Win32ClientInfo+0x874 cache (which covers vk < 0x20, incl. VK_CAPITAL).
    let kbd_ok = unsafe { raw_get_keyboard_state(keys.as_mut_ptr()) } != 0;
    let effective = if kbd_ok {
        (
            (keys[usize::from(VK_CAPITAL)] & 1) != 0,
            (keys[usize::from(VK_NUMLOCK)] & 1) != 0,
            (keys[usize::from(VK_SCROLL)] & 1) != 0,
        )
    } else {
        gks
    };
    (effective, gks, kbd_ok)
}

/// Reads the active desktop's lock-key toggle states without binding the long-lived, pump-less
/// `flashdesk-host-input` thread to a stale `THREADINFO`/`pq->afKeyState` or blocking future
/// `SetThreadDesktop` switches across `Default` <-> `Winlogon` in agent mode.
fn probe_lock_states() -> LockProbe {
    let desk_raw = unsafe {
        GetThreadDesktop(GetCurrentThreadId())
            .ok()
            .map(|h| h.0 as usize)
            .unwrap_or(0)
    };
    let handle = std::thread::Builder::new()
        .name("flashdesk-lock-probe".into())
        .spawn(move || {
            let set_desk_ok = if desk_raw != 0 {
                unsafe { SetThreadDesktop(HDESK(desk_raw as *mut _)) }.is_ok()
            } else {
                true
            };
            let (states, gks_states, kbd_state_ok) = read_lock_toggles_raw();
            LockProbe {
                states,
                gks_states,
                kbd_state_ok,
                set_desk_ok,
            }
        });
    handle
        .ok()
        .and_then(|h| h.join().ok())
        .unwrap_or_else(|| {
            let (states, gks_states, kbd_state_ok) = read_lock_toggles_raw();
            LockProbe {
                states,
                gks_states,
                kbd_state_ok,
                set_desk_ok: false,
            }
        })
}

fn lock_keys_to_toggle(
    current: (bool, bool, bool),
    desired: (bool, bool, bool),
) -> Vec<(u16, bool)> {
    let mut flips = Vec::new();
    if current.0 != desired.0 {
        flips.push((VK_CAPITAL, false));
    }
    if current.1 != desired.1 {
        flips.push((VK_NUMLOCK, true));
    }
    if current.2 != desired.2 {
        flips.push((VK_SCROLL, false));
    }
    flips
}

fn lock_key_scan_code(vk: u16) -> u16 {
    let mapped = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) as u16 };
    if mapped != 0 {
        return mapped;
    }
    match vk {
        VK_CAPITAL => 0x3A,
        VK_NUMLOCK => 0x45,
        VK_SCROLL => 0x46,
        _ => 0,
    }
}

fn build_lock_toggle_inputs(flips: &[(u16, bool)]) -> Vec<INPUT> {
    let mut inputs = Vec::with_capacity(flips.len() * 2);
    for &(vk, extended) in flips {
        let scan_code = lock_key_scan_code(vk);
        inputs.push(make_key_input(vk, scan_code, extended, true));
        inputs.push(make_key_input(vk, scan_code, extended, false));
    }
    inputs
}

fn virtual_screen_rect() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

fn send_mouse(
    dx: i32,
    dy: i32,
    mouse_data: u32,
    flags: windows::Win32::UI::Input::KeyboardAndMouse::MOUSE_EVENT_FLAGS,
) -> bool {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let inserted = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    inserted > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_keys_to_toggle_only_flips_mismatched_keys() {
        assert!(lock_keys_to_toggle((true, false, true), (true, false, true)).is_empty());
        assert_eq!(
            lock_keys_to_toggle((false, true, false), (true, false, true)),
            vec![(VK_CAPITAL, false), (VK_NUMLOCK, true), (VK_SCROLL, false)]
        );
        assert_eq!(
            lock_keys_to_toggle((false, true, false), (true, true, false)),
            vec![(VK_CAPITAL, false)]
        );
    }

    #[test]
    fn build_lock_toggle_inputs_sets_extended_and_keyup_flags() {
        let inputs = build_lock_toggle_inputs(&[
            (VK_CAPITAL, false),
            (VK_NUMLOCK, true),
            (VK_SCROLL, false),
        ]);
        assert_eq!(inputs.len(), 6);
        unsafe {
            assert_eq!(inputs[0].Anonymous.ki.wVk.0, VK_CAPITAL);
            assert_eq!(inputs[0].Anonymous.ki.wScan, 0x3A);
            assert_eq!(inputs[0].Anonymous.ki.dwFlags, Default::default());
            assert_eq!(inputs[1].Anonymous.ki.wVk.0, VK_CAPITAL);
            assert_eq!(inputs[1].Anonymous.ki.wScan, 0x3A);
            assert_eq!(inputs[1].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);

            assert_eq!(inputs[2].Anonymous.ki.wVk.0, VK_NUMLOCK);
            assert_eq!(inputs[2].Anonymous.ki.wScan, 0x45);
            assert_eq!(inputs[2].Anonymous.ki.dwFlags, KEYEVENTF_EXTENDEDKEY);
            assert_eq!(inputs[3].Anonymous.ki.wVk.0, VK_NUMLOCK);
            assert_eq!(inputs[3].Anonymous.ki.wScan, 0x45);
            assert_eq!(
                inputs[3].Anonymous.ki.dwFlags,
                KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP
            );

            assert_eq!(inputs[4].Anonymous.ki.wVk.0, VK_SCROLL);
            assert_eq!(inputs[4].Anonymous.ki.wScan, 0x46);
            assert_eq!(inputs[4].Anonymous.ki.dwFlags, Default::default());
            assert_eq!(inputs[5].Anonymous.ki.wVk.0, VK_SCROLL);
            assert_eq!(inputs[5].Anonymous.ki.wScan, 0x46);
            assert_eq!(inputs[5].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
        }
    }

    #[test]
    fn sync_lock_keys_with_handles_noop_and_consecutive_flips() {
        // Matching desired state sends zero inputs.
        let mut called = false;
        assert!(sync_lock_keys_with(
            (true, false, true),
            || (true, false, true),
            |_| {
                called = true;
                true
            }
        ));
        assert!(!called);

        // Caps Lock off -> on toggles VK_CAPITAL once (down + up with scan 0x3A).
        let mut sent_on = Vec::new();
        assert!(sync_lock_keys_with(
            (true, true, false),
            || (false, true, false),
            |inputs| {
                sent_on = inputs
                    .iter()
                    .map(|i| unsafe { (i.Anonymous.ki.wVk.0, i.Anonymous.ki.wScan, i.Anonymous.ki.dwFlags.0) })
                    .collect();
                true
            }
        ));
        assert_eq!(
            sent_on,
            vec![
                (VK_CAPITAL, 0x3A, 0),
                (VK_CAPITAL, 0x3A, KEYEVENTF_KEYUP.0),
            ]
        );

        // Consecutive flip Caps Lock on -> off toggles VK_CAPITAL back cleanly.
        let mut sent_off = Vec::new();
        assert!(sync_lock_keys_with(
            (false, true, false),
            || (true, true, false),
            |inputs| {
                sent_off = inputs
                    .iter()
                    .map(|i| unsafe { (i.Anonymous.ki.wVk.0, i.Anonymous.ki.wScan, i.Anonymous.ki.dwFlags.0) })
                    .collect();
                true
            }
        ));
        assert_eq!(
            sent_off,
            vec![
                (VK_CAPITAL, 0x3A, 0),
                (VK_CAPITAL, 0x3A, KEYEVENTF_KEYUP.0),
            ]
        );
    }

    #[test]
    fn current_lock_states_from_pumpless_thread_matches_live_and_preserves_set_thread_desktop() {
        let baseline = std::thread::spawn(|| read_lock_toggles_raw().0)
            .join()
            .expect("baseline probe panicked");

        let (reads, set_desk_ok) = std::thread::Builder::new()
            .name("flashdesk-pumpless-test".into())
            .spawn(|| {
                let mut results = Vec::new();
                for _ in 0..3 {
                    results.push(probe_lock_states().states);
                }
                let set_ok = unsafe {
                    GetThreadDesktop(GetCurrentThreadId())
                        .and_then(|d| SetThreadDesktop(d))
                        .is_ok()
                };
                (results, set_ok)
            })
            .expect("spawn failed")
            .join()
            .expect("pumpless test thread panicked");

        assert!(
            set_desk_ok,
            "probe_lock_states must leave calling thread able to call SetThreadDesktop"
        );
        assert_eq!(reads, vec![baseline, baseline, baseline]);
    }

    #[test]
    fn probe_lock_states_reports_consistent_details_on_pumpless_thread() {
        let probe = std::thread::Builder::new()
            .name("flashdesk-probe-detail-test".into())
            .spawn(probe_lock_states)
            .expect("spawn failed")
            .join()
            .expect("probe thread panicked");
        assert!(probe.set_desk_ok, "expected SetThreadDesktop check to pass");
        assert!(probe.kbd_state_ok, "expected GetKeyboardState check to pass");
        assert_eq!(probe.states, probe_lock_states().states);
        assert_eq!(
            probe.states,
            probe.gks_states,
            "GetKeyboardState must match GetKeyState on a fresh thread (catches windows-0.58 as_ptr readonly UB under opt-level=3)"
        );
    }

    #[test]
    fn sync_lock_keys_noop_when_matching_live_state() {
        let (caps, num, scroll) = probe_lock_states().states;
        assert!(inject_input(
            &InputEvent::SyncLockKeys {
                caps_lock: caps,
                num_lock: num,
                scroll_lock: scroll,
            },
            None,
            false
        ));
    }

    #[test]
    fn agent_mode_retries_keyup_and_mouseup_across_desktop_switch() {
        let key_up = InputEvent::Key {
            vk: 0x11,
            scan_code: 0x1D,
            extended: false,
            pressed: false,
        };
        let mouse_up = InputEvent::MouseButton {
            button: MouseBtn::Left,
            pressed: false,
        };
        let mouse_move = InputEvent::MouseMove {
            norm_x: 0.5,
            norm_y: 0.5,
        };

        // KEYUP survives 2 sync_desktop failures + 1 SendInput == 0 before succeeding on attempt 4.
        let mut state = HostInputState::new(true);
        let mut sync_calls = 0usize;
        let mut send_calls = 0usize;
        let mut sleeps = Vec::new();
        let ok = state.inject_with(
            &key_up,
            || {
                sync_calls += 1;
                if sync_calls <= 2 {
                    anyhow::bail!("OpenInputDesktop mid-switch")
                } else {
                    Ok(false)
                }
            },
            |_| {
                send_calls += 1;
                send_calls >= 2
            },
            |_| true,
            |d| sleeps.push(d),
        );
        assert!(ok);
        assert_eq!(sync_calls, 4);
        assert_eq!(send_calls, 2);
        assert_eq!(sleeps.len(), 3);

        // MOUSEUP also retries across desktop switch.
        let mut mouse_attempts = 0usize;
        assert!(state.inject_with(
            &mouse_up,
            || Ok(false),
            |_| {
                mouse_attempts += 1;
                mouse_attempts == 4
            },
            |_| true,
            |_| {},
        ));
        assert_eq!(mouse_attempts, 4);

        // MouseMove never retries; non-agent mode never retries.
        let mut move_attempts = 0usize;
        assert!(!state.inject_with(
            &mouse_move,
            || Ok(false),
            |_| {
                move_attempts += 1;
                false
            },
            |_| true,
            |_| {},
        ));
        assert_eq!(move_attempts, 1);

        let mut non_agent = HostInputState::new(false);
        let mut non_agent_attempts = 0usize;
        assert!(!non_agent.inject_with(
            &key_up,
            || unreachable!("non-agent must not call sync_desktop"),
            |_| {
                non_agent_attempts += 1;
                false
            },
            |_| true,
            |_| {},
        ));
        assert_eq!(non_agent_attempts, 1);
    }

    #[test]
    fn desktop_switch_resyncs_lock_keys_before_injecting_key_and_retries_if_needed() {
        let mut state = HostInputState::new(true);
        assert!(state.inject_with(
            &InputEvent::SyncLockKeys {
                caps_lock: true,
                num_lock: true,
                scroll_lock: false,
            },
            || Ok(false),
            |_| true,
            |_| true,
            |_| {},
        ));

        let key_down = InputEvent::Key {
            vk: 0x41,
            scan_code: 0x1E,
            extended: false,
            pressed: true,
        };
        let order = std::cell::RefCell::new(Vec::<&'static str>::new());
        let mut apply_calls = 0usize;
        // Desktop switched (Ok(true)), first apply_locks fails -> key still sent, pending remains.
        assert!(state.inject_with(
            &key_down,
            || Ok(true),
            |_| {
                order.borrow_mut().push("send_key_1");
                true
            },
            |desired| {
                apply_calls += 1;
                assert_eq!(desired, (true, true, false));
                order.borrow_mut().push("apply_locks_fail");
                false
            },
            |_| {},
        ));
        assert_eq!(&*order.borrow(), &["apply_locks_fail", "send_key_1"]);
        assert_eq!(apply_calls, 1);

        // Next event retries pending lock resync before sending the key and succeeds.
        let order2 = std::cell::RefCell::new(Vec::<&'static str>::new());
        assert!(state.inject_with(
            &key_down,
            || Ok(false),
            |_| {
                order2.borrow_mut().push("send_key_2");
                true
            },
            |desired| {
                assert_eq!(desired, (true, true, false));
                order2.borrow_mut().push("apply_locks_ok");
                true
            },
            |_| {},
        ));
        assert_eq!(&*order2.borrow(), &["apply_locks_ok", "send_key_2"]);

        // Once synced, subsequent events do not re-apply locks unless desktop switches again.
        let mut extra_apply = false;
        assert!(state.inject_with(
            &key_down,
            || Ok(false),
            |_| true,
            |_| {
                extra_apply = true;
                true
            },
            |_| {},
        ));
        assert!(!extra_apply);
    }
}
