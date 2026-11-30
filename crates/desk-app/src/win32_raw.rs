//! Win32 calls whose `windows` 0.58 wrappers must not be used.
//!
//! These wrappers take a `&mut` buffer but hand the OS `slice.as_ptr()`, a pointer derived from a
//! *shared* borrow, and the OS then writes through it. That is undefined behaviour: with
//! `GetKeyboardState` it made release builds read the buffer back as all zeros (see
//! `input::win_input::raw_get_keyboard_state`). The wrappers replaced here read back correctly in
//! today's release build (checked 2026-11-29), but nothing guarantees that, so they are declared
//! here with `*mut` parameters and called with `as_mut_ptr()`.
//!
//! Before using another `windows` wrapper that fills a caller buffer, check its source for
//! `.as_ptr()` on the buffer argument; if it is there, add a declaration here instead.

use windows::core::PCWSTR;
use windows::Win32::Foundation::{BOOL, HWND};
use windows::Win32::System::Services::{
    SC_HANDLE, SC_STATUS_PROCESS_INFO, SC_STATUS_TYPE, SERVICE_STATUS_PROCESS,
};

#[link(name = "kernel32")]
extern "system" {
    #[link_name = "GetVolumeInformationW"]
    fn raw_get_volume_information_w(
        root_path_name: PCWSTR,
        volume_name_buffer: *mut u16,
        volume_name_size: u32,
        volume_serial_number: *mut u32,
        maximum_component_length: *mut u32,
        file_system_flags: *mut u32,
        file_system_name_buffer: *mut u16,
        file_system_name_size: u32,
    ) -> BOOL;
}

/// `PROCESS_MEMORY_COUNTERS_EX` (psapi.h). Declared here so the `windows` crate does not need the
/// `Win32_System_ProcessStatus` feature for one call.
#[repr(C)]
#[derive(Default)]
struct ProcessMemoryCountersEx {
    cb: u32,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_usage: usize,
}

#[link(name = "kernel32")]
extern "system" {
    #[link_name = "GetCurrentProcess"]
    fn raw_get_current_process() -> isize;
    #[link_name = "K32GetProcessMemoryInfo"]
    fn raw_get_process_memory_info(
        process: isize,
        counters: *mut ProcessMemoryCountersEx,
        cb: u32,
    ) -> BOOL;
}

/// `(private bytes, working set)` of this process, in bytes. Private bytes is what Task Manager's
/// "Commit size" shows and what runs out when the process leaks.
pub fn process_memory() -> Option<(u64, u64)> {
    let mut c = ProcessMemoryCountersEx {
        cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32,
        ..Default::default()
    };
    let ok = unsafe { raw_get_process_memory_info(raw_get_current_process(), &mut c, c.cb) }.as_bool();
    ok.then_some((c.private_usage as u64, c.working_set_size as u64))
}

#[link(name = "user32")]
extern "system" {
    #[link_name = "GetWindowTextW"]
    fn raw_get_window_text_w(hwnd: HWND, string: *mut u16, max_count: i32) -> i32;
}

#[link(name = "advapi32")]
extern "system" {
    #[link_name = "QueryServiceStatusEx"]
    fn raw_query_service_status_ex(
        service: SC_HANDLE,
        info_level: SC_STATUS_TYPE,
        buffer: *mut u8,
        buffer_size: u32,
        bytes_needed: *mut u32,
    ) -> BOOL;
}

fn wide_until_nul(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// `(volume label, file-system name)` of a volume root such as `"C:\\"`; `root` must be a
/// NUL-terminated UTF-16 string.
pub fn volume_label_and_fs(root: &[u16]) -> Option<(String, String)> {
    debug_assert_eq!(root.last(), Some(&0), "root path must be NUL-terminated");
    // MAX_PATH + 1, as documented for both buffers.
    let mut label = [0u16; 261];
    let mut fs = [0u16; 261];
    let ok = unsafe {
        raw_get_volume_information_w(
            PCWSTR(root.as_ptr()),
            label.as_mut_ptr(),
            label.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    }
    .as_bool();
    ok.then(|| (wide_until_nul(&label), wide_until_nul(&fs)))
}

/// Title of a window (empty when it has none or the call fails).
pub fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { raw_get_window_text_w(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..len.clamp(0, buf.len() as i32) as usize])
}

/// `SERVICE_STATUS_PROCESS` of a service handle opened with `SERVICE_QUERY_STATUS`.
///
/// Fills the struct directly: the old code cast a `[u8; N]` buffer (alignment 1) to
/// `&SERVICE_STATUS_PROCESS` (alignment 4), a second, independent source of undefined behaviour.
pub fn query_service_status(service: SC_HANDLE) -> Option<SERVICE_STATUS_PROCESS> {
    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut needed = 0u32;
    let ok = unsafe {
        raw_query_service_status_ex(
            service,
            SC_STATUS_PROCESS_INFO,
            (&mut status as *mut SERVICE_STATUS_PROCESS).cast(),
            std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        )
    }
    .as_bool();
    ok.then_some(status)
}

#[cfg(test)]
mod tests {
    //! Each test checks that what the OS wrote is really read back. Run them with `--release`
    //! too: that is where the `GetKeyboardState` variant of this bug showed up.
    use super::*;
    use windows::core::w;
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, SC_MANAGER_CONNECT,
        SERVICE_QUERY_STATUS, SERVICE_RUNNING,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPED,
    };

    #[test]
    fn volume_info_of_system_drive_reads_back() {
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let root: Vec<u16> = format!("{drive}\\").encode_utf16().chain([0]).collect();
        let (_label, fs) = volume_label_and_fs(&root).expect("GetVolumeInformationW failed");
        // The label may legitimately be empty; the file-system name never is.
        assert!(
            !fs.is_empty() && fs.chars().all(|c| c.is_ascii_alphanumeric()),
            "file-system name not read back: {fs:?}"
        );
    }

    #[test]
    fn window_text_reads_back_and_tray_finds_main_window() {
        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("FlashDesk title probe"),
                WS_OVERLAPPED,
                0,
                0,
                10,
                10,
                None,
                None,
                None,
                None,
            )
            .expect("CreateWindowExW");
            let title = window_text(hwnd);
            // The tray looks the main window up by its title on the calling thread.
            let found = crate::ui::tray::find_main_window_hwnd();
            let _ = DestroyWindow(hwnd);
            assert_eq!(title, "FlashDesk title probe");
            assert_eq!(found, hwnd.0 as isize);
        }
    }

    #[test]
    fn process_memory_reads_back_and_tracks_a_large_allocation() {
        let (private_before, ws_before) = process_memory().expect("K32GetProcessMemoryInfo failed");
        assert!(private_before > 0 && ws_before > 0, "counters not read back");
        // Commit 64 MiB and touch it: private bytes must grow by about that much.
        let block = vec![1u8; 64 * 1024 * 1024];
        let (private_after, _) = process_memory().expect("K32GetProcessMemoryInfo failed");
        // Generous margin: tests running in parallel may free large buffers in between.
        assert!(
            private_after >= private_before + 32 * 1024 * 1024,
            "private bytes did not follow a 64 MiB allocation: {private_before} -> {private_after}"
        );
        drop(std::hint::black_box(block));
    }

    #[test]
    fn service_status_of_eventlog_reads_back_running() {
        unsafe {
            let scm = OpenSCManagerW(None, None, SC_MANAGER_CONNECT).expect("OpenSCManagerW");
            let svc = OpenServiceW(scm, w!("EventLog"), SERVICE_QUERY_STATUS)
                .expect("OpenServiceW(EventLog)");
            let status = query_service_status(svc);
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
            let status = status.expect("QueryServiceStatusEx failed");
            assert_eq!(status.dwCurrentState, SERVICE_RUNNING);
            assert_ne!(status.dwProcessId, 0, "process id not read back");
        }
    }
}
