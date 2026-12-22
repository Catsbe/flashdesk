use anyhow::{Context, Result};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_SERVICE_ALREADY_RUNNING,
    ERROR_SERVICE_CANNOT_ACCEPT_CTRL, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE, HWND,
    WAIT_OBJECT_0,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_DWORD,
    REG_OPTION_NON_VOLATILE,
};
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, StartServiceW, SC_ACTION,
    SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT, SERVICE_ALL_ACCESS,
    SERVICE_AUTO_START, SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_STOP, SERVICE_ERROR_NORMAL,
    SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
    SERVICE_START, SERVICE_START_TYPE, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STOP,
    SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_WIN32_OWN_PROCESS,
};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

pub const SERVICE_NAME: &str = "FlashDeskService";
pub const SERVICE_DISPLAY_NAME: &str = "FlashDesk 远程桌面后台服务";
pub const SHARED_CONFIG_PATH: &str = r"C:\ProgramData\FlashDesk\config.json";
pub const ELEVATED_CLI_LOG_PATH: &str = r"C:\ProgramData\FlashDesk\flashdesk-elevated.log";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    NotInstalled,
    Running,
    Stopped,
    Unknown,
}

impl ServiceState {
    pub fn label(&self) -> &'static str {
        match self {
            ServiceState::NotInstalled => "未安装（当前为绿色便携模式）",
            ServiceState::Running => "系统服务运行中（支持锁屏/UAC）",
            ServiceState::Stopped => "已安装但未运行",
            ServiceState::Unknown => "状态未知",
        }
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

struct ScHandleGuard(SC_HANDLE);
impl Drop for ScHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
        }
    }
}

pub fn query_service_state() -> ServiceState {
    unsafe {
        let Ok(scm) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else {
            return ServiceState::Unknown;
        };
        let _scm_guard = ScHandleGuard(scm);
        let svc_name = to_wide_null(OsStr::new(SERVICE_NAME));
        match OpenServiceW(scm, PCWSTR(svc_name.as_ptr()), SERVICE_QUERY_STATUS) {
            Ok(svc) => {
                let _svc_guard = ScHandleGuard(svc);
                // Not the `windows` wrapper (read-only buffer pointer, see win32_raw).
                match crate::win32_raw::query_service_status(svc).map(|s| s.dwCurrentState) {
                    Some(SERVICE_RUNNING) => ServiceState::Running,
                    Some(SERVICE_STOPPED) => ServiceState::Stopped,
                    _ => ServiceState::Unknown,
                }
            }
            Err(e) => {
                if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() {
                    ServiceState::NotInstalled
                } else {
                    ServiceState::Unknown
                }
            }
        }
    }
}

pub fn sync_config_file_to_program_data(source_cfg: &Path) -> Result<PathBuf> {
    let text = std::fs::read_to_string(source_cfg).with_context(|| {
        format!("读取配置 {} 失败", source_cfg.display())
    })?;
    let parsed: crate::config::AppConfig = serde_json::from_str(&text).with_context(|| {
        format!("解析配置 {} 失败", source_cfg.display())
    })?;
    anyhow::ensure!(
        parsed.bundle.is_some(),
        "拒绝同步空白配置到系统服务：请先初始化根密钥或导入设备配置包"
    );

    let dst = PathBuf::from(SHARED_CONFIG_PATH);
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if source_cfg != dst {
        // Direct in-place write preserves existing file ACLs (IU Modify on config.json) even when
        // non-elevated GUI users only hold modify permission on the file, not the ProgramData dir.
        let content = std::fs::read(source_cfg)
            .with_context(|| format!("读取配置 {} 失败", source_cfg.display()))?;
        std::fs::write(&dst, &content)
            .with_context(|| format!("写入配置 {} 失败", dst.display()))?;
    }
    let _ = base_common::ensure_shared_config_writable(&dst);
    Ok(dst)
}

fn enable_software_sas_policy() -> Result<()> {
    unsafe {
        let mut hkey = HKEY::default();
        let subkey = w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System");
        let status = RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey,
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        );
        if status.is_err() {
            anyhow::bail!("RegCreateKeyExW failed: {:?}", status);
        }
        let val: u32 = 1; // 1 = Services allowed to call SendSAS
        let res = RegSetValueExW(
            hkey,
            w!("SoftwareSASGeneration"),
            0,
            REG_DWORD,
            Some(&val.to_le_bytes()),
        );
        let _ = RegCloseKey(hkey);
        if res.is_err() {
            anyhow::bail!("RegSetValueExW(SoftwareSASGeneration) failed: {:?}", res);
        }
        Ok(())
    }
}

pub fn install_and_start_service(source_cfg: Option<&Path>) -> Result<()> {
    if let Some(src) = source_cfg {
        let _ = sync_config_file_to_program_data(src)?;
    } else if let Some(parent) = Path::new(SHARED_CONFIG_PATH).parent() {
        std::fs::create_dir_all(parent)?;
    }

    if let Err(e) = enable_software_sas_policy() {
        tracing::warn!("failed to set SoftwareSASGeneration policy: {e}");
    }

    let exe = std::env::current_exe().context("无法获取当前 exe 路径")?;
    let bin_cmd = match base_common::detect_install_layout(&exe) {
        base_common::InstallLayout::ManagedCore { install_dir, .. }
        | base_common::InstallLayout::ManagedRoot { install_dir } => {
            let svc_exe = install_dir.join("bin").join(base_common::SVC_EXE_NAME);
            let _ = base_common::ensure_ipc_dir_writable(Path::new(base_common::UPDATE_IPC_DIR));
            if svc_exe.is_file() {
                format!("\"{}\" --config \"{}\"", svc_exe.display(), SHARED_CONFIG_PATH)
            } else {
                format!("\"{}\" --service --config \"{}\"", exe.display(), SHARED_CONFIG_PATH)
            }
        }
        base_common::InstallLayout::Portable => {
            format!("\"{}\" --service --config \"{}\"", exe.display(), SHARED_CONFIG_PATH)
        }
    };
    let bin_w = to_wide_null(OsStr::new(&bin_cmd));
    let svc_name_w = to_wide_null(OsStr::new(SERVICE_NAME));
    let disp_name_w = to_wide_null(OsStr::new(SERVICE_DISPLAY_NAME));

    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS)
            .context("OpenSCManagerW 失败，请以管理员权限运行")?;
        let _scm_guard = ScHandleGuard(scm);

        let svc = match OpenServiceW(scm, PCWSTR(svc_name_w.as_ptr()), SERVICE_ALL_ACCESS) {
            Ok(existing) => {
                ChangeServiceConfigW(
                    existing,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    PCWSTR(bin_w.as_ptr()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    PCWSTR(disp_name_w.as_ptr()),
                )
                .context("更新已有服务配置失败")?;
                existing
            }
            Err(_) => CreateServiceW(
                scm,
                PCWSTR(svc_name_w.as_ptr()),
                PCWSTR(disp_name_w.as_ptr()),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(bin_w.as_ptr()),
                None,
                None,
                None,
                None,
                None,
            )
            .context("创建 Windows 系统服务失败")?,
        };
        let _svc_guard = ScHandleGuard(svc);

        let mut actions = [
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 3000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 5000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 10000,
            },
        ];
        let failure_actions = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 86400,
            lpRebootMsg: PWSTR::null(),
            lpCommand: PWSTR::null(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        let _ = ChangeServiceConfig2W(
            svc,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some(&failure_actions as *const _ as *const _),
        );

        let _ = SERVICE_NO_CHANGE;
        let _ = SERVICE_START_TYPE(0);

        if let Err(e) = base_common::grant_interactive_user_service_control(SERVICE_NAME) {
            tracing::warn!("failed to grant interactive user service control: {e:#}");
        }

        if let Err(e) = StartServiceW(svc, None) {
            if e.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult() {
                return Err(e.into());
            }
        }
    }

    let _ = base_common::ensure_shared_config_writable(std::path::Path::new(SHARED_CONFIG_PATH));
    let port = base_common::read_direct_listen_port_from_config(std::path::Path::new(
        SHARED_CONFIG_PATH,
    ));
    if let Err(e) = base_common::ensure_direct_firewall_rule(port) {
        tracing::warn!("设置直连防火墙规则失败 (port={port}): {e:#}");
    }

    Ok(())
}

/// Waits until the service has really stopped. Running out of time is an error, so a service that
/// is still up can not be reported as stopped.
fn wait_for_service_stopped(svc: SC_HANDLE, max_wait: std::time::Duration) -> Result<()> {
    wait_until_stopped(
        || crate::win32_raw::query_service_status(svc).map(|s| s.dwCurrentState),
        max_wait,
    )
}

fn wait_until_stopped(
    mut query: impl FnMut() -> Option<SERVICE_STATUS_CURRENT_STATE>,
    max_wait: std::time::Duration,
) -> Result<()> {
    let deadline = std::time::Instant::now() + max_wait;
    loop {
        let state = query();
        if state == Some(SERVICE_STOPPED) {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            let now = match state {
                Some(SERVICE_STOP_PENDING) => "仍在停止中".to_string(),
                Some(SERVICE_RUNNING) => "仍在运行".to_string(),
                Some(s) => format!("状态码 {}", s.0),
                None => "状态读取失败".to_string(),
            };
            anyhow::bail!("{SERVICE_NAME} 在 {} 秒内没有停止（{now}）", max_wait.as_secs_f32());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn direct_stop_outcome(waited: Result<()>) -> DirectServiceControl {
    match waited {
        Ok(()) => DirectServiceControl::Ok,
        Err(e) => DirectServiceControl::Failed(format!("{e:#}")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectServiceControl {
    Ok,
    AlreadyInState,
    NotInstalled,
    AccessDenied,
    Failed(String),
}

/// Attempts to stop `FlashDeskService` without UAC elevation. Succeeds directly once the
/// service DACL grants `IU` start/stop rights.
pub fn try_stop_service_direct() -> DirectServiceControl {
    unsafe {
        let scm = match OpenSCManagerW(None, None, SC_MANAGER_CONNECT) {
            Ok(h) => h,
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                return DirectServiceControl::AccessDenied;
            }
            Err(e) => return DirectServiceControl::Failed(e.to_string()),
        };
        let _scm_guard = ScHandleGuard(scm);
        let svc_name_w = to_wide_null(OsStr::new(SERVICE_NAME));
        let svc = match OpenServiceW(
            scm,
            PCWSTR(svc_name_w.as_ptr()),
            SERVICE_STOP | SERVICE_QUERY_STATUS,
        ) {
            Ok(h) => h,
            Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                return DirectServiceControl::NotInstalled;
            }
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                return DirectServiceControl::AccessDenied;
            }
            Err(e) => return DirectServiceControl::Failed(e.to_string()),
        };
        let _svc_guard = ScHandleGuard(svc);

        let mut status = SERVICE_STATUS::default();
        match ControlService(svc, SERVICE_CONTROL_STOP, &mut status) {
            Ok(()) => {
                let waited = wait_for_service_stopped(svc, std::time::Duration::from_secs(5));
                if waited.is_ok() {
                    let _ = std::fs::remove_file(base_common::AGENT_STATUS_PATH);
                }
                direct_stop_outcome(waited)
            }
            Err(e) if e.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult() => {
                let _ = std::fs::remove_file(base_common::AGENT_STATUS_PATH);
                DirectServiceControl::AlreadyInState
            }
            Err(e) if e.code() == ERROR_SERVICE_CANNOT_ACCEPT_CTRL.to_hresult() => {
                let waited = wait_for_service_stopped(svc, std::time::Duration::from_secs(5));
                if waited.is_ok() {
                    let _ = std::fs::remove_file(base_common::AGENT_STATUS_PATH);
                }
                direct_stop_outcome(waited)
            }
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                DirectServiceControl::AccessDenied
            }
            Err(e) => DirectServiceControl::Failed(e.to_string()),
        }
    }
}

/// Attempts to start `FlashDeskService` without UAC elevation. Succeeds directly once the
/// service DACL grants `IU` start/stop rights.
pub fn try_start_service_direct() -> DirectServiceControl {
    unsafe {
        let scm = match OpenSCManagerW(None, None, SC_MANAGER_CONNECT) {
            Ok(h) => h,
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                return DirectServiceControl::AccessDenied;
            }
            Err(e) => return DirectServiceControl::Failed(e.to_string()),
        };
        let _scm_guard = ScHandleGuard(scm);
        let svc_name_w = to_wide_null(OsStr::new(SERVICE_NAME));
        let svc = match OpenServiceW(
            scm,
            PCWSTR(svc_name_w.as_ptr()),
            SERVICE_START | SERVICE_QUERY_STATUS,
        ) {
            Ok(h) => h,
            Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
                return DirectServiceControl::NotInstalled;
            }
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                return DirectServiceControl::AccessDenied;
            }
            Err(e) => return DirectServiceControl::Failed(e.to_string()),
        };
        let _svc_guard = ScHandleGuard(svc);

        match StartServiceW(svc, None) {
            Ok(()) => DirectServiceControl::Ok,
            Err(e) if e.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => {
                DirectServiceControl::AlreadyInState
            }
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                DirectServiceControl::AccessDenied
            }
            Err(e) => DirectServiceControl::Failed(e.to_string()),
        }
    }
}

pub fn stop_service_elevated() -> Result<()> {
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS)
            .context("OpenSCManagerW 失败，请以管理员权限运行")?;
        let _scm_guard = ScHandleGuard(scm);
        let svc_name_w = to_wide_null(OsStr::new(SERVICE_NAME));
        let svc = match OpenServiceW(scm, PCWSTR(svc_name_w.as_ptr()), SERVICE_ALL_ACCESS) {
            Ok(s) => s,
            Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => return Ok(()),
            Err(e) => return Err(e).context("打开 FlashDeskService 失败"),
        };
        let _svc_guard = ScHandleGuard(svc);

        let _ = base_common::grant_interactive_user_service_control(SERVICE_NAME);

        let mut status = SERVICE_STATUS::default();
        if let Err(e) = ControlService(svc, SERVICE_CONTROL_STOP, &mut status) {
            if e.code() != ERROR_SERVICE_NOT_ACTIVE.to_hresult()
                && e.code() != ERROR_SERVICE_CANNOT_ACCEPT_CTRL.to_hresult()
            {
                return Err(e).context("停止 FlashDeskService 失败");
            }
        }
        wait_for_service_stopped(svc, std::time::Duration::from_secs(10))?;
    }
    let _ = std::fs::remove_file(base_common::AGENT_STATUS_PATH);
    Ok(())
}

pub fn start_service_elevated() -> Result<()> {
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS)
            .context("OpenSCManagerW 失败，请以管理员权限运行")?;
        let _scm_guard = ScHandleGuard(scm);
        let svc_name_w = to_wide_null(OsStr::new(SERVICE_NAME));
        let svc = OpenServiceW(scm, PCWSTR(svc_name_w.as_ptr()), SERVICE_ALL_ACCESS)
            .context("打开 FlashDeskService 失败（服务未安装？）")?;
        let _svc_guard = ScHandleGuard(svc);

        let _ = base_common::grant_interactive_user_service_control(SERVICE_NAME);

        if let Err(e) = StartServiceW(svc, None) {
            if e.code() != ERROR_SERVICE_ALREADY_RUNNING.to_hresult() {
                return Err(e).context("启动 FlashDeskService 失败");
            }
        }
    }
    Ok(())
}

/// Stops `FlashDeskService` when the user exits FlashDesk from the taskbar tray.
/// Falls back to an elevated UAC helper once if an older installation lacks `IU` stop rights.
pub fn stop_service_for_app_exit() {
    if matches!(
        query_service_state(),
        ServiceState::NotInstalled | ServiceState::Stopped
    ) {
        return;
    }
    match try_stop_service_direct() {
        DirectServiceControl::Ok
        | DirectServiceControl::AlreadyInState
        | DirectServiceControl::NotInstalled => {
            tracing::info!("FlashDeskService stopped on app exit");
        }
        DirectServiceControl::AccessDenied => {
            tracing::info!("FlashDeskService stop requires elevation; requesting UAC");
            let _ = launch_elevated_service_cmd("--stop-service");
        }
        DirectServiceControl::Failed(msg) => {
            tracing::warn!("failed to stop FlashDeskService on app exit: {msg}");
        }
    }
}

/// Stops (if running) and starts the service again, e.g. after replacing flashdesk.exe or when the
/// desktop agent failed to spawn. Requires Administrator.
pub fn restart_service() -> Result<()> {
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS)
            .context("OpenSCManagerW 失败，请以管理员权限运行")?;
        let _scm_guard = ScHandleGuard(scm);
        let svc_name_w = to_wide_null(OsStr::new(SERVICE_NAME));
        let svc = OpenServiceW(scm, PCWSTR(svc_name_w.as_ptr()), SERVICE_ALL_ACCESS)
            .context("打开 FlashDeskService 失败（服务未安装？）")?;
        let _svc_guard = ScHandleGuard(svc);

        let mut status = SERVICE_STATUS::default();
        let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut status);
        wait_for_service_stopped(svc, std::time::Duration::from_secs(10))
            .context("重启前停止服务失败")?;
        if let Err(e) = base_common::grant_interactive_user_service_control(SERVICE_NAME) {
            tracing::warn!("failed to grant interactive user service control: {e:#}");
        }
        StartServiceW(svc, None).context("重新启动 FlashDeskService 失败")?;
    }
    Ok(())
}

pub fn stop_and_uninstall_service() -> Result<()> {
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS)
            .context("OpenSCManagerW 失败，请以管理员权限运行")?;
        let _scm_guard = ScHandleGuard(scm);
        let svc_name_w = to_wide_null(OsStr::new(SERVICE_NAME));
        let svc = OpenServiceW(scm, PCWSTR(svc_name_w.as_ptr()), SERVICE_ALL_ACCESS)
            .context("打开 FlashDeskService 失败")?;
        let _svc_guard = ScHandleGuard(svc);

        let mut status = SERVICE_STATUS::default();
        let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut status);
        // Deleting a service that never stops only marks it for deletion, and re-installing then
        // fails until the next reboot. Fail here instead: nothing is changed and a retry works.
        wait_for_service_stopped(svc, std::time::Duration::from_secs(10))
            .context("卸载前停止服务失败")?;

        DeleteService(svc).context("DeleteService 失败")?;
    }
    let _ = std::fs::remove_file(base_common::AGENT_STATUS_PATH);
    Ok(())
}

pub(crate) fn interpret_elevated_exit_code(wait_res: u32, exit_code: u32) -> Result<()> {
    if wait_res != WAIT_OBJECT_0.0 {
        anyhow::bail!(
            "等待提权操作超时或异常 (wait=0x{wait_res:08X})，详情见日志: {ELEVATED_CLI_LOG_PATH}"
        );
    }
    if exit_code != 0 {
        anyhow::bail!(
            "提权操作失败 (exit_code={exit_code})，详情见日志: {ELEVATED_CLI_LOG_PATH}"
        );
    }
    Ok(())
}

/// Launches an elevated child `flashdesk.exe` via UAC `runas` to install, uninstall,
/// or sync config to `FlashDeskService`, waiting for the child to exit and checking its exit code.
pub fn launch_elevated_service_cmd(args: &str) -> Result<()> {
    let exe = std::env::current_exe().context("无法获取当前 exe 路径")?;
    let exe_w = to_wide_null(exe.as_os_str());
    let args_w = to_wide_null(OsStr::new(args));

    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        hwnd: HWND::default(),
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe_w.as_ptr()),
        lpParameters: PCWSTR(args_w.as_ptr()),
        lpDirectory: PCWSTR::null(),
        nShow: SW_HIDE.0,
        ..Default::default()
    };

    if let Err(e) = unsafe { ShellExecuteExW(&mut sei) } {
        anyhow::bail!("提权操作被取消或启动失败: {e}");
    }
    if sei.hProcess.is_invalid() {
        anyhow::bail!("提权操作未返回进程句柄");
    }

    let mut exit_code = 1u32;
    let wait_res = unsafe {
        let w = WaitForSingleObject(sei.hProcess, 60_000);
        let _ = GetExitCodeProcess(sei.hProcess, &mut exit_code);
        let _ = CloseHandle(sei.hProcess);
        w
    };
    interpret_elevated_exit_code(wait_res.0, exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::WAIT_TIMEOUT;

    const SHORT: std::time::Duration = std::time::Duration::from_millis(250);

    #[test]
    fn stop_wait_accepts_only_a_stopped_service() {
        // Slow but successful stop.
        let mut left = 2;
        let slow = wait_until_stopped(
            || {
                left -= 1;
                Some(if left < 0 { SERVICE_STOPPED } else { SERVICE_STOP_PENDING })
            },
            std::time::Duration::from_secs(5),
        );
        assert_eq!(direct_stop_outcome(slow), DirectServiceControl::Ok);

        // Still up, still stopping or unreadable when time runs out: never a success.
        for (state, hint) in [
            (Some(SERVICE_RUNNING), "仍在运行"),
            (Some(SERVICE_STOP_PENDING), "仍在停止中"),
            (None, "状态读取失败"),
        ] {
            match direct_stop_outcome(wait_until_stopped(|| state, SHORT)) {
                DirectServiceControl::Failed(msg) => assert!(msg.contains(hint), "{msg}"),
                other => panic!("{state:?} reported as {other:?}"),
            }
        }
    }

    /// Same wait against the real service manager. `RpcSs` runs on every Windows machine and is
    /// opened with query rights only, so nothing is stopped.
    #[test]
    fn stop_wait_times_out_on_a_real_running_service() {
        unsafe {
            let scm = OpenSCManagerW(None, None, SC_MANAGER_CONNECT).unwrap();
            let _scm_guard = ScHandleGuard(scm);
            let svc = OpenServiceW(scm, w!("RpcSs"), SERVICE_QUERY_STATUS).unwrap();
            let _svc_guard = ScHandleGuard(svc);
            let err = wait_for_service_stopped(svc, SHORT).unwrap_err().to_string();
            assert!(err.contains("仍在运行"), "{err}");
        }
    }

    #[test]
    fn elevated_exit_code_interpretation_distinguishes_success_failure_and_timeout() {
        assert!(interpret_elevated_exit_code(WAIT_OBJECT_0.0, 0).is_ok());
        let fail_err = interpret_elevated_exit_code(WAIT_OBJECT_0.0, 1)
            .expect_err("non-zero exit code must error")
            .to_string();
        assert!(fail_err.contains("exit_code=1"));
        assert!(fail_err.contains(ELEVATED_CLI_LOG_PATH));

        let timeout_err = interpret_elevated_exit_code(WAIT_TIMEOUT.0, 0)
            .expect_err("wait timeout must error")
            .to_string();
        assert!(timeout_err.contains("超时"));
        assert!(timeout_err.contains(ELEVATED_CLI_LOG_PATH));
    }
}
