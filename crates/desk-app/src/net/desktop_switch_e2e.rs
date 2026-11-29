//! Input-desktop switch end-to-end test (lock / unlock simulation, Pitfall #22).
//!
//! Locking Windows moves the input desktop `Default` -> `Winlogon`, unlocking moves it back. This
//! test reproduces the same switch with a private desktop that shows a full-screen magenta window,
//! and drives a real agent-mode host session (DXGI/GDI capture -> encoder -> Noise -> viewer
//! decoder) through it. A small marker square in the middle of `Default` changes colour on
//! demand, so "the picture is live again after unlock" is checked, not just "some picture":
//! 1. connected on `Default`, lock (switch to the test desktop) and unlock three times: the
//!    decoded picture must follow both ways and a marker colour change after every unlock must
//!    reach the viewer (the bug: picture frozen on the lock screen until reconnecting);
//! 2. connect while "locked": the first picture must arrive, then follow the unlock live.
//!
//! Ignored by default because it really switches the interactive desktop for a few seconds (the
//! screen shows magenta, keyboard/mouse go to the test desktop meanwhile, a coloured square sits
//! in the middle of the screen). Run it from a normal interactive session, never from a
//! sandboxed desktop (Pitfall #9):
//! `$env:FLASHDESK_DESKTOP_SWITCH_E2E = "1"; cargo test -p desk-app --release desktop_switch -- --ignored --nocapture`

use crate::codec::probe_capabilities;
use crate::net::direct::serve_direct_connection;
use crate::net::host_session::{HostSessionOptions, PendingHostChannels};
use crate::net::viewer_session::{start_direct_viewer_session, ViewerCommand, ViewerSessionHandle};
use anyhow::{Context, Result};
use eframe::egui::ColorImage;
use protocol::auth::{DeviceBundle, RootKeypair};
use std::sync::{mpsc as std_mpsc, Arc};
use std::time::{Duration, Instant};
use uuid::Uuid;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateSolidBrush, DeleteObject, FillRect, GetDC, GetPixel, InvalidateRect,
    ReleaseDC, HDC, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, CreateDesktopW, OpenDesktopW, SetThreadDesktop, SwitchDesktop,
    DESKTOP_CONTROL_FLAGS, DESKTOP_SWITCHDESKTOP, HDESK,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, PostThreadMessageW, RegisterClassW, SetWindowLongPtrW,
    TranslateMessage, GWLP_USERDATA, MSG, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WM_APP, WM_ERASEBKGND, WM_QUIT,
    WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

#[link(name = "imm32")]
extern "system" {
    /// Keeps TSF / IME out of the test window threads: on a private desktop without ctfmon its
    /// uninitialisation blocks forever when the thread exits (seen with the Pinyin IME).
    fn ImmDisableIME(thread_id: u32) -> i32;
}

const DESKTOP_ALL_ACCESS: u32 = 0x01FF;
/// The switch must show up on the viewer within this time (lock / unlock latency budget).
const FOLLOW_TIMEOUT: Duration = Duration::from_secs(6);
const FIRST_PICTURE_TIMEOUT: Duration = Duration::from_secs(10);
/// Time spent on each desktop: a real lock / unlock lasts seconds, long enough for the capture
/// to settle on the new desktop (not just race through the switch).
const DWELL: Duration = Duration::from_millis(1500);
const SET_COLOR: u32 = WM_APP + 1;
/// COLORREF values (0x00BBGGRR).
const MAGENTA: u32 = 0x00FF_00FF;
const CYAN: u32 = 0x00FF_FF00;
const YELLOW: u32 = 0x0000_FFFF;
const BLUE: u32 = 0x00FF_0000;
const MARKER_SIZE: i32 = 240;

unsafe extern "system" fn color_wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => {
            let color = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
            let brush = CreateSolidBrush(COLORREF(color));
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            FillRect(HDC(wp.0 as *mut _), &rc, brush);
            let _ = DeleteObject(HGDIOBJ(brush.0));
            LRESULT(1)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// A topmost, non-activating, solid-colour window on its own thread (optionally attached to a
/// given desktop first).
struct ColorWindow {
    tid: u32,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ColorWindow {
    fn spawn(desk: Option<usize>, rect: (i32, i32, i32, i32), color: u32) -> Result<Self> {
        let (tx, rx) = std_mpsc::channel::<Result<(isize, u32), String>>();
        let thread = std::thread::Builder::new()
            .name("flashdesk-switch-test-window".into())
            .spawn(move || unsafe {
                // Fresh thread: no windows/hooks yet, so SetThreadDesktop is allowed.
                if let Some(d) = desk {
                    if let Err(e) = SetThreadDesktop(HDESK(d as *mut _)) {
                        let _ = tx.send(Err(format!("SetThreadDesktop: {e}")));
                        return;
                    }
                }
                let _ = ImmDisableIME(GetCurrentThreadId());
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                let class = w!("FlashDeskSwitchTestWnd");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(color_wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: class,
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc); // fails harmlessly when already registered
                let hwnd = match CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    class,
                    w!("FlashDesk desktop switch test"),
                    WS_POPUP,
                    rect.0,
                    rect.1,
                    rect.2,
                    rect.3,
                    None,
                    None,
                    hinst,
                    None,
                ) {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = tx.send(Err(format!("CreateWindowExW: {e}")));
                        return;
                    }
                };
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, color as isize);
                let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                    hwnd,
                    windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE,
                );
                let _ = tx.send(Ok((hwnd.0 as isize, GetCurrentThreadId())));
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    if msg.hwnd.0.is_null() && msg.message == SET_COLOR {
                        // Thread message (works across desktops): recolour our window.
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, msg.wParam.0 as isize);
                        let _ = InvalidateRect(hwnd, None, true);
                        continue;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })?;
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok((_hwnd, tid))) => Ok(Self {
                tid,
                thread: Some(thread),
            }),
            other => anyhow::bail!("test window failed: {other:?}"),
        }
    }

    /// Recolours the window. A thread message, so it also reaches a window on another desktop.
    fn set_color(&self, color: u32) -> Result<()> {
        unsafe { PostThreadMessageW(self.tid, SET_COLOR, WPARAM(color as usize), LPARAM(0)) }
            .context("PostThreadMessageW(SET_COLOR)")
    }
}

impl Drop for ColorWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        // Bounded wait: never let a stuck window thread hang the test process.
        if let Some(h) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !h.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }
}

/// A private desktop with a full-screen magenta window. Dropping it always switches the input
/// desktop back to `Default` first.
struct TestDesktop {
    desk: HDESK,
    default_desk: HDESK,
    window: Option<ColorWindow>,
}

impl TestDesktop {
    fn create() -> Result<Self> {
        let name = format!("FlashDeskSwitchTest-{}", std::process::id());
        let name_w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let desk = unsafe {
            CreateDesktopW(
                PCWSTR(name_w.as_ptr()),
                PCWSTR::null(),
                None,
                DESKTOP_CONTROL_FLAGS(0),
                DESKTOP_ALL_ACCESS,
                None,
            )
        }
        .context("CreateDesktopW")?;
        let default_desk = match unsafe {
            OpenDesktopW(w!("Default"), DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_SWITCHDESKTOP.0)
        } {
            Ok(d) => d,
            Err(e) => {
                unsafe {
                    let _ = CloseDesktop(desk);
                }
                return Err(e).context("OpenDesktopW(Default)");
            }
        };
        let mut me = Self {
            desk,
            default_desk,
            window: None,
        };
        let full = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        me.window = Some(ColorWindow::spawn(Some(desk.0 as usize), full, MAGENTA)?);
        Ok(me)
    }

    fn show_test(&self) -> Result<()> {
        unsafe { SwitchDesktop(self.desk) }.context("SwitchDesktop(test)")?;
        // Harness self-check: the test desktop really is on screen and magenta, so a failure
        // below is the capture path's fault, not the test's.
        let desk_raw = self.desk.0 as usize;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let px = std::thread::spawn(move || unsafe {
                SetThreadDesktop(HDESK(desk_raw as *mut _)).ok()?;
                let dc = GetDC(HWND::default());
                let c = GetPixel(
                    dc,
                    GetSystemMetrics(SM_CXSCREEN) / 2,
                    GetSystemMetrics(SM_CYSCREEN) / 2,
                );
                ReleaseDC(HWND::default(), dc);
                Some(c.0)
            })
            .join()
            .ok()
            .flatten();
            if px == Some(MAGENTA) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                anyhow::bail!("harness: test desktop not showing magenta (center pixel {px:x?})");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn show_default(&self) -> Result<()> {
        unsafe { SwitchDesktop(self.default_desk) }.context("SwitchDesktop(Default)")
    }

    /// Recolours the full-screen "lock screen" window (typing the password changes the picture).
    fn set_color(&self, color: u32) -> Result<()> {
        self.window
            .as_ref()
            .context("test desktop window gone")?
            .set_color(color)
    }
}

impl Drop for TestDesktop {
    fn drop(&mut self) {
        unsafe {
            let _ = SwitchDesktop(self.default_desk);
        }
        self.window.take();
        unsafe {
            let _ = CloseDesktop(self.desk);
            let _ = CloseDesktop(self.default_desk);
        }
    }
}

fn is_color(px: eframe::egui::Color32, colorref: u32) -> bool {
    let (r, g, b) = (colorref & 0xFF, (colorref >> 8) & 0xFF, (colorref >> 16) & 0xFF);
    let near = |v: u8, want: u32| (v as i32 - want as i32).abs() < 60;
    near(px.r(), r) && near(px.g(), g) && near(px.b(), b)
}

/// Fraction of a 9x9 sample grid (10 %..90 % of the picture) that is magenta.
fn magenta_fraction(image: &ColorImage) -> f32 {
    let [w, h] = image.size;
    if w == 0 || h == 0 {
        return 0.0;
    }
    let mut hits = 0u32;
    for gy in 0..9 {
        for gx in 0..9 {
            let x = w * (10 + gx * 10) / 100;
            let y = h * (10 + gy * 10) / 100;
            if is_color(image.pixels[y.min(h - 1) * w + x.min(w - 1)], MAGENTA) {
                hits += 1;
            }
        }
    }
    hits as f32 / 81.0
}

/// The 5x5 block in the middle of the picture (where the marker square sits) is `colorref`.
fn center_is(image: &ColorImage, colorref: u32) -> bool {
    let [w, h] = image.size;
    if w < 8 || h < 8 {
        return false;
    }
    (0..5).all(|dy| {
        (0..5).all(|dx| is_color(image.pixels[(h / 2 + dy - 2) * w + (w / 2 + dx - 2)], colorref))
    })
}

/// Waits until the viewer decodes a picture matching `want`; returns how long it took.
fn wait_for(
    viewer: &ViewerSessionHandle,
    pictures: &std_mpsc::Receiver<()>,
    timeout: Duration,
    what: &str,
    want: impl Fn(&ColorImage) -> bool,
) -> Result<Duration> {
    let start = Instant::now();
    let mut decoded = 0u32;
    let mut last_magenta = None;
    while start.elapsed() < timeout {
        if let Some(frame) = viewer.latest_frame.lock().unwrap().take() {
            decoded += 1;
            last_magenta = Some(magenta_fraction(&frame.image));
            if want(&frame.image) {
                return Ok(start.elapsed());
            }
        }
        if let Some(reason) = viewer.disconnected_reason.lock().unwrap().clone() {
            anyhow::bail!("{what}: session ended: {reason}");
        }
        let _ = pictures.recv_timeout(Duration::from_millis(50));
    }
    anyhow::bail!(
        "{what}: no matching picture within {timeout:?} ({decoded} picture(s) decoded meanwhile, last magenta fraction {})",
        last_magenta.map_or("-".to_string(), |f| format!("{f:.2}"))
    )
}

fn connect_viewer(
    bundle: &DeviceBundle,
    caps: &crate::codec::CodecCapabilities,
    host_addr: &str,
) -> (ViewerSessionHandle, std_mpsc::Receiver<()>) {
    let (tx, rx) = std_mpsc::channel::<()>();
    let viewer = start_direct_viewer_session(
        bundle.clone(),
        Vec::new(),
        host_addr.to_string(),
        caps.clone(),
        30,
        4000,
        (0, 0),
        Arc::new(move || {
            let _ = tx.send(());
        }),
    );
    (viewer, rx)
}

/// Connect while the display is powered off (a locked PC turns its display off after a minute):
/// the viewer must still get a first picture instead of spinning on "connecting" forever.
/// Turns the real display off for a few seconds, then wakes it with a zero mouse move.
#[test]
#[ignore = "turns the real display off; set FLASHDESK_DISPLAY_OFF_E2E=1 and run with --ignored"]
fn display_off_connect_gets_first_picture() -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, HWND_BROADCAST, SC_MONITORPOWER, SMTO_ABORTIFHUNG, WM_SYSCOMMAND,
    };
    if std::env::var_os("FLASHDESK_DISPLAY_OFF_E2E").is_none() {
        eprintln!("FLASHDESK_DISPLAY_OFF_E2E not set; skipping");
        return Ok(());
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info")
        .with_test_writer()
        .try_init();
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    struct WakeOnDrop;
    impl Drop for WakeOnDrop {
        fn drop(&mut self) {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dwFlags: MOUSEEVENTF_MOVE,
                        ..Default::default()
                    },
                },
            };
            unsafe {
                SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
            }
        }
    }

    let caps = probe_capabilities();
    let root = RootKeypair::generate();
    let host_bundle = DeviceBundle {
        root_pubkey: root.pubkey_bytes(),
        identity: root.sign_device_cert(Uuid::new_v4(), "DisplayOffHost", 3600),
        relay_nodes: Vec::new(),
    };
    let viewer_bundle = DeviceBundle {
        root_pubkey: root.pubkey_bytes(),
        identity: root.sign_device_cert(Uuid::new_v4(), "DisplayOffViewer", 3600),
        relay_nodes: Vec::new(),
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let _rt_guard = rt.enter();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let host_addr = listener.local_addr()?.to_string();
    let host_opts = HostSessionOptions {
        caps: caps.clone(),
        bundle: host_bundle,
        revoked_ids: Vec::new(),
        agent_mode: true,
        auto_vdd_on_headless: false,
        pending_channels: Arc::new(PendingHostChannels::new()),
        frame_source: None,
    };
    rt.spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve_direct_connection(stream, host_opts.clone()));
        }
    });

    let _wake = WakeOnDrop;
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SYSCOMMAND,
            WPARAM(SC_MONITORPOWER as usize),
            LPARAM(2),
            SMTO_ABORTIFHUNG,
            2000,
            None,
        );
    }
    std::thread::sleep(Duration::from_secs(3));
    let (viewer, pictures) = connect_viewer(&viewer_bundle, &caps, &host_addr);
    let res = wait_for(&viewer, &pictures, FIRST_PICTURE_TIMEOUT, "first picture, display off", |_| true);
    println!("[display-off-e2e] first picture with display off: {res:?}");
    viewer.send(ViewerCommand::Disconnect);
    std::thread::sleep(Duration::from_millis(500));
    res.map(|_| ())
}

#[test]
#[ignore = "switches the real interactive desktop; set FLASHDESK_DESKTOP_SWITCH_E2E=1 and run with --ignored"]
fn desktop_switch_host_session_follows_lock_and_unlock() -> Result<()> {
    if std::env::var_os("FLASHDESK_DESKTOP_SWITCH_E2E").is_none() {
        eprintln!("FLASHDESK_DESKTOP_SWITCH_E2E not set; skipping");
        return Ok(());
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info")
        .with_test_writer()
        .try_init();
    unsafe {
        // Same DPI mode as the real host process (physical-pixel monitor rects).
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }

    let caps = probe_capabilities();
    anyhow::ensure!(!caps.encode_codecs.is_empty(), "no working video encoder");
    let root = RootKeypair::generate();
    let host_bundle = DeviceBundle {
        root_pubkey: root.pubkey_bytes(),
        identity: root.sign_device_cert(Uuid::new_v4(), "SwitchTestHost", 3600),
        relay_nodes: Vec::new(),
    };
    let viewer_bundle = DeviceBundle {
        root_pubkey: root.pubkey_bytes(),
        identity: root.sign_device_cert(Uuid::new_v4(), "SwitchTestViewer", 3600),
        relay_nodes: Vec::new(),
    };

    // Guards first so they are dropped last: the input desktop always returns to Default.
    let desk = TestDesktop::create()?;
    let (sw, sh) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let marker = ColorWindow::spawn(
        None,
        ((sw - MARKER_SIZE) / 2, (sh - MARKER_SIZE) / 2, MARKER_SIZE, MARKER_SIZE),
        CYAN,
    )?;
    let marker_color = std::cell::Cell::new(CYAN);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let _rt_guard = rt.enter();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let host_addr = listener.local_addr()?.to_string();
    let host_opts = HostSessionOptions {
        caps: caps.clone(),
        bundle: host_bundle,
        revoked_ids: Vec::new(),
        // Real capture, following the input desktop exactly like the SYSTEM `--agent`.
        agent_mode: true,
        auto_vdd_on_headless: false,
        pending_channels: Arc::new(PendingHostChannels::new()),
        frame_source: None,
    };
    rt.spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve_direct_connection(stream, host_opts.clone()));
        }
    });

    // Every step is checked and reported; a failing step does not stop the later scenarios, so
    // one run shows the whole picture.
    let mut failures: Vec<String> = Vec::new();
    let mut step = |label: &str, res: Result<Duration>| match res {
        Ok(d) => println!("[switch-e2e] {label}: ok after {d:?}"),
        Err(e) => {
            println!("[switch-e2e] {label}: FAIL: {e:#}");
            failures.push(format!("{label}: {e:#}"));
        }
    };
    // Unlock check: the picture shows Default again, and a change made after the unlock arrives.
    let check_unlock = |label: &str,
                            viewer: &ViewerSessionHandle,
                            pictures: &std_mpsc::Receiver<()>,
                            step: &mut dyn FnMut(&str, Result<Duration>)|
     -> Result<()> {
        let shown = marker_color.get();
        step(
            &format!("{label} unlock"),
            wait_for(viewer, pictures, FOLLOW_TIMEOUT, "unlock", |img| center_is(img, shown)),
        );
        let want = if shown == CYAN { YELLOW } else { CYAN };
        marker_color.set(want);
        marker.set_color(want)?;
        step(
            &format!("{label} live after unlock"),
            wait_for(viewer, pictures, FOLLOW_TIMEOUT, "live after unlock", |img| {
                center_is(img, want)
            }),
        );
        Ok(())
    };
    // "Lock screen" stays live: recolour it and back, both changes must reach the viewer (a single
    // matching picture can be a transition frame from the old capture thread).
    let check_live_locked = |label: &str,
                             viewer: &ViewerSessionHandle,
                             pictures: &std_mpsc::Receiver<()>,
                             step: &mut dyn FnMut(&str, Result<Duration>)|
     -> Result<()> {
        desk.set_color(BLUE)?;
        step(
            &format!("{label} live while locked"),
            wait_for(viewer, pictures, FOLLOW_TIMEOUT, "live while locked", |img| {
                center_is(img, BLUE)
            }),
        );
        desk.set_color(MAGENTA)?;
        step(
            &format!("{label} live while locked (back)"),
            wait_for(viewer, pictures, FOLLOW_TIMEOUT, "live while locked", |img| {
                magenta_fraction(img) >= 0.9
            }),
        );
        Ok(())
    };

    // Scenario 1: lock / unlock while a session is running.
    let (viewer, pictures) = connect_viewer(&viewer_bundle, &caps, &host_addr);
    step(
        "session 1 first picture (Default)",
        wait_for(&viewer, &pictures, FIRST_PICTURE_TIMEOUT, "first picture", |img| {
            center_is(img, CYAN)
        }),
    );
    for cycle in 1..=3 {
        desk.show_test()?;
        step(
            &format!("session 1 cycle {cycle} lock"),
            wait_for(&viewer, &pictures, FOLLOW_TIMEOUT, "lock", |img| {
                magenta_fraction(img) >= 0.9
            }),
        );
        check_live_locked(&format!("session 1 cycle {cycle}"), &viewer, &pictures, &mut step)?;
        std::thread::sleep(DWELL);
        desk.show_default()?;
        check_unlock(&format!("session 1 cycle {cycle}"), &viewer, &pictures, &mut step)?;
        std::thread::sleep(DWELL);
    }

    // Steady state on the agent path (every frame crosses to the capture worker thread and back):
    // keep the marker changing for 3 s and report what the viewer and host measured.
    let busy_until = Instant::now() + Duration::from_secs(3);
    let mut toggle = false;
    while Instant::now() < busy_until {
        toggle = !toggle;
        marker.set_color(if toggle { YELLOW } else { CYAN })?;
        std::thread::sleep(Duration::from_millis(33));
        while pictures.try_recv().is_ok() {}
        viewer.latest_frame.lock().unwrap().take();
    }
    {
        let hud = viewer.hud.lock().unwrap().clone();
        let host = hud.host.clone().unwrap_or_default();
        println!(
            "[switch-e2e] steady state (marker toggling at 30 Hz, 30 fps target): viewer {:.1} fps, host sent {:.1} fps, capture {:.1} ms, encode {:.1} ms, decode {:.1} ms",
            hud.fps, host.sent_fps, host.capture_ms, host.encode_ms, hud.decode_ms
        );
    }
    marker_color.set(if toggle { YELLOW } else { CYAN });
    viewer.send(ViewerCommand::Disconnect);
    std::thread::sleep(Duration::from_millis(800));

    // Scenario 2: connect while "locked", then unlock.
    desk.show_test()?;
    std::thread::sleep(DWELL);
    let (viewer2, pictures2) = connect_viewer(&viewer_bundle, &caps, &host_addr);
    step(
        "session 2 connect while locked",
        wait_for(&viewer2, &pictures2, FIRST_PICTURE_TIMEOUT, "locked connect", |img| {
            magenta_fraction(img) >= 0.9
        }),
    );
    check_live_locked("session 2", &viewer2, &pictures2, &mut step)?;
    std::thread::sleep(DWELL);
    desk.show_default()?;
    check_unlock("session 2", &viewer2, &pictures2, &mut step)?;
    viewer2.send(ViewerCommand::Disconnect);
    std::thread::sleep(Duration::from_millis(800));

    if failures.is_empty() {
        println!("[switch-e2e] PASS");
        Ok(())
    } else {
        anyhow::bail!("{} step(s) failed:\n  {}", failures.len(), failures.join("\n  "))
    }
}
