pub mod client_manager;
pub mod host_handler;

use anyhow::{Context, Result};
use protocol::transfer::FileEntry;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::{c_void, OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use uuid::Uuid;
use windows::core::{w, GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_NOT_ALL_ASSIGNED, ERROR_PRIVILEGE_NOT_HELD, HANDLE,
    INVALID_HANDLE_VALUE, LUID,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, DuplicateTokenEx, GetTokenInformation, IsWellKnownSid,
    LookupPrivilegeValueW, SecurityImpersonation, TokenImpersonation, TokenUser, WinLocalSystemSid,
    LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_DUPLICATE,
    TOKEN_IMPERSONATE, TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER,
};

mod imp_ffi {
    use windows::Win32::Foundation::{BOOL, HANDLE};
    #[link(name = "advapi32")]
    extern "system" {
        pub fn ImpersonateLoggedOnUser(hToken: HANDLE) -> BOOL;
        pub fn RevertToSelf() -> BOOL;
    }
}
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Diagnostics::Debug::{
    SetThreadErrorMode, SEM_FAILCRITICALERRORS, THREAD_ERROR_MODE,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSGetActiveConsoleSessionId, WTSQueryUserToken,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::WindowsProgramming::{
    DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOTE, DRIVE_REMOVABLE,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, SHGetKnownFolderPath,
    KF_FLAG_DEFAULT, KF_FLAG_DONT_VERIFY,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeMeta {
    pub total_size: u64,
    pub file_sha256: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    Upload,
    Download,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferState {
    Queued,
    Active,
    Done,
    Failed(String),
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct TransferRecord {
    pub transfer_id: Uuid,
    pub file_name: String,
    pub local_path: String,
    pub remote_path: String,
    pub direction: TransferDirection,
    pub is_dir: bool,
    pub total_files: usize,
    pub completed_files: usize,
    pub current_file: Option<String>,
    pub failed_files: usize,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub speed_mbps: f32,
    pub via_label: String,
    pub resumed: bool,
    pub sha256_verified: bool,
    pub state: TransferState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalTreeFile {
    pub abs_path: PathBuf,
    pub rel_dir: String,
    pub file_name: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalDirTree {
    pub root_name: String,
    pub files: Vec<LocalTreeFile>,
    pub empty_dirs: Vec<String>,
    pub total_bytes: u64,
    pub skipped_symlinks: usize,
}

pub const MAX_TRANSFER_DIR_DEPTH: usize = 64;

/// Error text of a tree listing that does not fit into one message. The viewer compares against
/// it and falls back to listing folder by folder; a viewer without that fallback shows it as is.
pub const DIR_TREE_TOO_LARGE: &str =
    "文件夹内条目过多，无法一次列出；请升级主控端，或分成几个子文件夹下载";

pub fn is_windows_drive_root(path: &str) -> bool {
    let t = path.trim();
    let bytes = t.as_bytes();
    (bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || (bytes.len() == 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'\\' || bytes[2] == b'/'))
}

/// Turns a bare drive into its root: `C:` alone is drive-*relative* on Windows, i.e. it means the
/// process' current directory on `C:`. Every other path is returned unchanged.
pub fn normalize_bare_drive(path: &str) -> String {
    match path.trim().chars().next() {
        Some(drive) if is_windows_drive_root(path) => format!("{drive}:\\"),
        _ => path.to_string(),
    }
}

pub fn join_win_path(base: &str, rel: &str) -> Result<String> {
    let base_trimmed = base.trim();
    anyhow::ensure!(!base_trimmed.is_empty(), "目标基路径不能为空");
    let mut base_norm = base_trimmed.replace('/', "\\");
    if is_windows_drive_root(&base_norm) {
        base_norm = normalize_bare_drive(&base_norm);
    } else {
        while base_norm.ends_with('\\') {
            base_norm.pop();
        }
    }

    let rel_norm = rel.trim().replace('/', "\\");
    if rel_norm.is_empty() {
        return Ok(base_norm);
    }
    anyhow::ensure!(
        !rel_norm.starts_with('\\') && !rel_norm.contains(':'),
        "非法的相对路径: {rel}"
    );
    let mut parts = Vec::new();
    for seg in rel_norm.split('\\') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        anyhow::ensure!(seg != "..", "相对路径不允许包含上级引用 '..': {rel}");
        parts.push(seg);
    }
    if parts.is_empty() {
        return Ok(base_norm);
    }
    let joined_rel = parts.join("\\");
    if base_norm.ends_with('\\') {
        Ok(format!("{base_norm}{joined_rel}"))
    } else {
        Ok(format!("{base_norm}\\{joined_rel}"))
    }
}

pub fn pick_default_root_dir(roots: &[FileEntry]) -> Option<String> {
    for target in ["桌面", "下载", "文档"] {
        if let Some(entry) = roots.iter().find(|e| {
            e.is_dir
                && (e.name == target || e.name.starts_with(&format!("{target} ")))
                && !e.path.trim().is_empty()
        }) {
            return Some(entry.path.clone());
        }
    }
    roots
        .iter()
        .find(|e| e.is_dir && !e.path.trim().is_empty() && !is_windows_drive_root(&e.path))
        .map(|e| e.path.clone())
}

fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

pub fn scan_local_dir_tree(root: &Path) -> Result<LocalDirTree> {
    scan_local_dir_tree_limited(root, usize::MAX)
}

/// Like [`scan_local_dir_tree`], but gives up with [`DIR_TREE_TOO_LARGE`] as soon as the entries
/// would take more than `max_wire_bytes` inside a `ScanDirTreeResp`.
pub fn scan_local_dir_tree_limited(root: &Path, max_wire_bytes: usize) -> Result<LocalDirTree> {
    with_user_impersonation_if_needed(root, || scan_local_dir_tree_inner(root, max_wire_bytes))
}

fn scan_local_dir_tree_inner(root: &Path, max_wire_bytes: usize) -> Result<LocalDirTree> {
    // bincode: 8-byte length prefix per string, 8 bytes for the size.
    const FILE_FIXED_BYTES: usize = 4 * 8;
    const DIR_FIXED_BYTES: usize = 8;
    let root_str = root.to_string_lossy();
    anyhow::ensure!(
        !is_windows_drive_root(&root_str),
        "不支持直接将磁盘根目录作为文件夹传输: {}",
        root.display()
    );
    let root_meta = std::fs::symlink_metadata(root)
        .with_context(|| format!("无法读取文件夹信息: {}", root.display()))?;
    anyhow::ensure!(
        !is_symlink_or_reparse(&root_meta),
        "不支持直接传输符号链接或挂载点目录: {}",
        root.display()
    );
    anyhow::ensure!(
        root_meta.is_dir(),
        "目标不是文件夹: {}",
        root.display()
    );
    let root_name = root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.trim().is_empty())
        .context("无法解析文件夹名称")?;

    let mut files = Vec::new();
    let mut empty_dirs = Vec::new();
    let mut total_bytes = 0u64;
    let mut skipped_symlinks = 0usize;
    let mut wire_bytes = 0usize;
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(root.to_path_buf(), String::new(), 0)];

    while let Some((dir_abs, rel_dir, depth)) = stack.pop() {
        anyhow::ensure!(
            depth <= MAX_TRANSFER_DIR_DEPTH,
            "目录层级超过最大深度({MAX_TRANSFER_DIR_DEPTH}层): {}",
            dir_abs.display()
        );
        let mut child_dirs = Vec::new();
        let mut has_any_file = false;

        let rd = std::fs::read_dir(&dir_abs)
            .with_context(|| format!("无法读取目录: {}", dir_abs.display()))?;
        for item in rd {
            let entry = item.with_context(|| format!("读取目录项失败: {}", dir_abs.display()))?;
            let path = entry.path();
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if is_symlink_or_reparse(&meta) {
                skipped_symlinks += 1;
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if meta.is_dir() {
                let child_rel = if rel_dir.is_empty() {
                    name
                } else {
                    format!("{rel_dir}\\{name}")
                };
                child_dirs.push((path, child_rel, depth + 1));
            } else if meta.is_file() {
                has_any_file = true;
                let size = meta.len();
                total_bytes = total_bytes.saturating_add(size);
                wire_bytes += FILE_FIXED_BYTES
                    + path.to_string_lossy().len()
                    + rel_dir.len()
                    + name.len();
                anyhow::ensure!(wire_bytes <= max_wire_bytes, DIR_TREE_TOO_LARGE);
                files.push(LocalTreeFile {
                    abs_path: path,
                    rel_dir: rel_dir.clone(),
                    file_name: name,
                    size,
                });
            }
        }

        if !has_any_file && child_dirs.is_empty() {
            wire_bytes += DIR_FIXED_BYTES + rel_dir.len();
            anyhow::ensure!(wire_bytes <= max_wire_bytes, DIR_TREE_TOO_LARGE);
            empty_dirs.push(rel_dir);
        } else {
            for child in child_dirs {
                stack.push(child);
            }
        }
    }

    files.sort_by(|a, b| a.rel_dir.cmp(&b.rel_dir).then(a.file_name.cmp(&b.file_name)));
    empty_dirs.sort();
    Ok(LocalDirTree {
        root_name,
        files,
        empty_dirs,
        total_bytes,
        skipped_symlinks,
    })
}

pub fn part_and_meta_paths(final_path: &Path) -> (PathBuf, PathBuf) {
    let mut part_os = OsString::from(final_path.as_os_str());
    part_os.push(".fdesk.part");
    let mut meta_os = OsString::from(final_path.as_os_str());
    meta_os.push(".fdesk.meta");
    (PathBuf::from(part_os), PathBuf::from(meta_os))
}

pub fn compute_bytes_sha256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

pub fn compute_file_sha256(path: &Path) -> Result<[u8; 32]> {
    let mut file = File::open(path)
        .with_context(|| format!("failed to open file for SHA-256: {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct UserKnownFolders {
    desktop: Option<PathBuf>,
    documents: Option<PathBuf>,
    downloads: Option<PathBuf>,
}

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn from_raw(handle: HANDLE) -> Option<Self> {
        if handle.0.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0 .0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct CoTaskPwstr(PWSTR);

impl Drop for CoTaskPwstr {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            unsafe {
                CoTaskMemFree(Some(self.0 .0 as *const c_void));
            }
        }
    }
}

struct ErrorModeGuard(Option<THREAD_ERROR_MODE>);

impl ErrorModeGuard {
    fn suppress_critical_errors() -> Self {
        let mut prev = THREAD_ERROR_MODE::default();
        let ok = unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, Some(&mut prev)) }.is_ok();
        Self(ok.then_some(prev))
    }
}

impl Drop for ErrorModeGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.0 {
            unsafe {
                let _ = SetThreadErrorMode(prev, None);
            }
        }
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn is_system_profile_path(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('/', "\\").to_lowercase();
    normalized.contains("\\config\\systemprofile")
}

fn is_token_local_system(token: HANDLE) -> bool {
    unsafe {
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if (needed as usize) < std::mem::size_of::<TOKEN_USER>() {
            return false;
        }
        let words = (needed as usize).div_ceil(std::mem::size_of::<u64>());
        let mut buf = vec![0u64; words];
        if GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut c_void),
            needed,
            &mut needed,
        )
        .is_err()
        {
            return false;
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        IsWellKnownSid(user.User.Sid, WinLocalSystemSid).as_bool()
    }
}

pub(crate) fn is_running_as_local_system() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let Some(owned) = OwnedHandle::from_raw(token) else {
            return false;
        };
        is_token_local_system(owned.raw())
    }
}

fn active_user_session_id() -> Option<u32> {
    let mut self_sid = u32::MAX;
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut self_sid) }.is_ok()
        && self_sid != 0
        && self_sid != u32::MAX
    {
        return Some(self_sid);
    }
    let console_sid = unsafe { WTSGetActiveConsoleSessionId() };
    (console_sid != 0 && console_sid != u32::MAX).then_some(console_sid)
}

fn enable_tcb_privilege() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .is_err()
        {
            return false;
        }
        let Some(owned) = OwnedHandle::from_raw(token) else {
            return false;
        };
        let mut luid = LUID::default();
        if LookupPrivilegeValueW(None, w!("SeTcbPrivilege"), &mut luid).is_err() {
            return false;
        }
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        if AdjustTokenPrivileges(owned.raw(), false, Some(&tp), 0, None, None).is_err() {
            return false;
        }
        GetLastError() != ERROR_NOT_ALL_ASSIGNED
    }
}

fn duplicate_to_impersonation_token(token: HANDLE) -> Option<OwnedHandle> {
    unsafe {
        let mut dup = HANDLE::default();
        DuplicateTokenEx(
            token,
            TOKEN_QUERY | TOKEN_IMPERSONATE | TOKEN_DUPLICATE,
            None,
            SecurityImpersonation,
            TokenImpersonation,
            &mut dup,
        )
        .ok()?;
        OwnedHandle::from_raw(dup)
    }
}

fn find_explorer_user_token(session_id: u32) -> Option<OwnedHandle> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let _snap_guard = OwnedHandle::from_raw(snap)?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_err() {
            return None;
        }
        loop {
            let end = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
            if name.eq_ignore_ascii_case("explorer.exe") {
                let mut pid_sid = u32::MAX;
                if ProcessIdToSessionId(entry.th32ProcessID, &mut pid_sid).is_ok()
                    && pid_sid == session_id
                {
                    if let Ok(proc_h) = OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION,
                        false,
                        entry.th32ProcessID,
                    ) {
                        if let Some(proc_guard) = OwnedHandle::from_raw(proc_h) {
                            let mut tok = HANDLE::default();
                            if OpenProcessToken(
                                proc_guard.raw(),
                                TOKEN_QUERY | TOKEN_DUPLICATE,
                                &mut tok,
                            )
                            .is_ok()
                            {
                                if let Some(tok_guard) = OwnedHandle::from_raw(tok) {
                                    if let Some(imp) =
                                        duplicate_to_impersonation_token(tok_guard.raw())
                                    {
                                        if !is_token_local_system(imp.raw()) {
                                            return Some(imp);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if Process32NextW(snap, &mut entry).is_err() {
                break;
            }
        }
        None
    }
}

/// Acquires an impersonation token for the logged-in interactive user when running as SYSTEM.
fn acquire_interactive_user_token() -> Option<OwnedHandle> {
    let session_id = active_user_session_id()?;
    unsafe {
        let mut raw_tok = HANDLE::default();
        let mut res = WTSQueryUserToken(session_id, &mut raw_tok);
        if res.is_err() && GetLastError() == ERROR_PRIVILEGE_NOT_HELD && enable_tcb_privilege() {
            res = WTSQueryUserToken(session_id, &mut raw_tok);
        }
        if res.is_ok() {
            if let Some(tok_guard) = OwnedHandle::from_raw(raw_tok) {
                if !is_token_local_system(tok_guard.raw()) {
                    if let Some(imp) = duplicate_to_impersonation_token(tok_guard.raw()) {
                        return Some(imp);
                    }
                }
            }
        }
    }
    if let Some(tok) = find_explorer_user_token(session_id) {
        return Some(tok);
    }
    tracing::debug!("no interactive user token available for session {session_id}");
    None
}

fn query_known_folder_with_token(folder_id: &GUID, token: HANDLE) -> Option<PathBuf> {
    for flags in [KF_FLAG_DEFAULT, KF_FLAG_DONT_VERIFY] {
        let ptr = match unsafe { SHGetKnownFolderPath(folder_id, flags, token) } {
            Ok(p) => p,
            Err(_) => continue,
        };
        let _guard = CoTaskPwstr(ptr);
        if ptr.0.is_null() {
            continue;
        }
        let len = unsafe { (0usize..).take_while(|&i| *ptr.0.add(i) != 0).count() };
        if len == 0 {
            continue;
        }
        let path_str = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(ptr.0, len) });
        let path = PathBuf::from(path_str);
        if !is_system_profile_path(&path) && path.is_dir() {
            return Some(path);
        }
    }
    None
}

fn resolve_user_known_folders() -> UserKnownFolders {
    let token_guard = if is_running_as_local_system() {
        // Under LocalSystem, never fall back to HANDLE::default() (which resolves systemprofile).
        let Some(tok) = acquire_interactive_user_token() else {
            return UserKnownFolders::default();
        };
        Some(tok)
    } else {
        None
    };
    let token = token_guard
        .as_ref()
        .map_or(HANDLE::default(), OwnedHandle::raw);
    UserKnownFolders {
        desktop: query_known_folder_with_token(&FOLDERID_Desktop, token),
        documents: query_known_folder_with_token(&FOLDERID_Documents, token),
        downloads: query_known_folder_with_token(&FOLDERID_Downloads, token),
    }
}

fn public_desktop_fallback() -> Option<PathBuf> {
    let public = PathBuf::from(r"C:\Users\Public\Desktop");
    if public.is_dir() {
        return Some(public);
    }
    let root = PathBuf::from(r"C:\");
    root.is_dir().then_some(root)
}

pub fn default_receive_dir() -> PathBuf {
    let folders = resolve_user_known_folders();
    folders
        .desktop
        .or(folders.downloads)
        .or(folders.documents)
        .or_else(public_desktop_fallback)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn format_drive_label(letter: char, drive_type: u32, volume_name: Option<&str>) -> String {
    if let Some(name) = volume_name.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("{name} ({letter}:)");
    }
    let prefix = match drive_type {
        DRIVE_REMOVABLE => "可移动磁盘",
        DRIVE_REMOTE => "网络驱动器",
        DRIVE_CDROM => "光驱",
        DRIVE_RAMDISK => "RAM 磁盘",
        _ => "本地磁盘",
    };
    format!("{prefix} ({letter}:)")
}

fn drive_letter_of_path(path: &Path) -> Option<char> {
    let raw = path.to_string_lossy();
    let stripped = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix(r"\\.\"))
        .unwrap_or(&raw);
    let bytes = stripped.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some(bytes[0].to_ascii_uppercase() as char)
    } else {
        None
    }
}

fn drive_needs_user_impersonation(path: &Path, system_drive_mask: u32) -> bool {
    let Some(letter) = drive_letter_of_path(path) else {
        return false;
    };
    let idx = (letter as u8).saturating_sub(b'A');
    if idx >= 26 {
        return false;
    }
    (system_drive_mask & (1u32 << idx)) == 0
}

pub(crate) fn is_public_desktop_path(path: &Path) -> bool {
    let norm = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    let trimmed = norm
        .strip_prefix(r"\\?\")
        .or_else(|| norm.strip_prefix(r"\\.\"))
        .unwrap_or(&norm);
    let after_drive = if trimmed.len() >= 2
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
    {
        &trimmed[2..]
    } else {
        trimmed
    };
    after_drive == r"\users\public\desktop" || after_drive.starts_with(r"\users\public\desktop\")
}

struct ImpersonationGuard {
    active: bool,
}

impl ImpersonationGuard {
    fn enter(token: &OwnedHandle) -> Result<Self> {
        let ok = unsafe { imp_ffi::ImpersonateLoggedOnUser(token.0) };
        if !ok.as_bool() {
            return Err(std::io::Error::last_os_error()).context("ImpersonateLoggedOnUser 失败");
        }
        Ok(Self { active: true })
    }
}

impl Drop for ImpersonationGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                let _ = imp_ffi::RevertToSelf();
            }
            self.active = false;
        }
    }
}

/// Temporarily impersonates the active console user's logon token when `--agent` (LocalSystem)
/// accesses a drive letter absent from SYSTEM's DOS device mask (such as user-mapped SMB drives).
pub(crate) fn with_user_impersonation_if_needed<T, F>(path: &Path, f: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    if is_running_as_local_system() {
        let sys_mask = unsafe { GetLogicalDrives() };
        if drive_needs_user_impersonation(path, sys_mask) {
            if let Some(token) = acquire_interactive_user_token() {
                let guard = ImpersonationGuard::enter(&token)?;
                let res = f();
                drop(guard);
                return res;
            }
        }
    }
    f()
}

fn enumerate_drives() -> Vec<FileEntry> {
    let _err_guard = ErrorModeGuard::suppress_critical_errors();
    let mask = unsafe { GetLogicalDrives() };
    let mut entries = Vec::new();
    for bit in 0..26u32 {
        if (mask & (1 << bit)) == 0 {
            continue;
        }
        let letter = (b'A' + bit as u8) as char;
        let root = format!("{letter}:\\");
        let root_w = to_wide_null(&root);
        let drive_type = unsafe { GetDriveTypeW(PCWSTR(root_w.as_ptr())) };

        // Skip GetVolumeInformationW for network/CD drives (prevents multi-second stalls on offline shares/empty trays).
        let should_query_vol = matches!(drive_type, DRIVE_FIXED | DRIVE_RAMDISK)
            || (drive_type == DRIVE_REMOVABLE && !matches!(letter, 'A' | 'B'));

        // Not the `windows` wrapper: it passes the label buffer as a read-only pointer (UB,
        // see win32_raw).
        let volume_name = if should_query_vol {
            crate::win32_raw::volume_label_and_fs(&root_w).map(|(label, _fs)| label)
        } else {
            None
        };

        entries.push(FileEntry {
            name: format_drive_label(letter, drive_type, volume_name.as_deref()),
            path: root,
            is_dir: true,
            size: 0,
            modified_unix: 0,
        });
    }

    // User-mapped network drives live in the interactive user's logon session DOS device namespace.
    // Impersonate briefly to discover drive letters missing from LocalSystem's mask.
    if is_running_as_local_system() {
        if let Some(token) = acquire_interactive_user_token() {
            if let Ok(_guard) = ImpersonationGuard::enter(&token) {
                let user_mask = unsafe { GetLogicalDrives() };
                let extra_mask = user_mask & !mask;
                for bit in 0..26u32 {
                    if (extra_mask & (1 << bit)) == 0 {
                        continue;
                    }
                    let letter = (b'A' + bit as u8) as char;
                    let root = format!("{letter}:\\");
                    let root_w = to_wide_null(&root);
                    let drive_type = unsafe { GetDriveTypeW(PCWSTR(root_w.as_ptr())) };
                    if matches!(drive_type, 0 | 1) {
                        continue;
                    }
                    entries.push(FileEntry {
                        name: format_drive_label(letter, drive_type, None),
                        path: root,
                        is_dir: true,
                        size: 0,
                        modified_unix: 0,
                    });
                }
            }
        }
    }

    entries
}

fn build_root_entries(folders: &UserKnownFolders, drives: Vec<FileEntry>) -> Vec<FileEntry> {
    let mut entries = Vec::new();
    for (label, opt_path) in [
        ("桌面", &folders.desktop),
        ("文档", &folders.documents),
        ("下载", &folders.downloads),
    ] {
        if let Some(path) = opt_path {
            entries.push(FileEntry {
                name: label.into(),
                path: path.to_string_lossy().into_owned(),
                is_dir: true,
                size: 0,
                modified_unix: 0,
            });
        }
    }
    entries.extend(drives);
    entries
}

fn is_hidden_system_reparse_point(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0002;
        const FILE_ATTRIBUTE_SYSTEM: u32 = 0x0004;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        let attrs = meta.file_attributes();
        (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
            && (attrs & (FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_HIDDEN)) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

pub fn validate_new_folder_name(name: &str) -> Result<&str> {
    let trimmed = name.trim();
    anyhow::ensure!(!trimmed.is_empty(), "文件夹名称不能为空");
    anyhow::ensure!(
        trimmed != "." && trimmed != "..",
        "非法的文件夹名称: {trimmed}"
    );
    const INVALID_CHARS: &[char] = &['\\', '/', ':', '*', '?', '"', '<', '>', '|'];
    anyhow::ensure!(
        !trimmed.chars().any(|c| INVALID_CHARS.contains(&c) || c.is_control()),
        "文件夹名称包含非法字符: {trimmed}"
    );
    Ok(trimmed)
}

pub fn list_local_dir(path: &str) -> Result<Vec<FileEntry>> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        let folders = resolve_user_known_folders();
        let drives = enumerate_drives();
        return Ok(build_root_entries(&folders, drives));
    }

    let dir_path = Path::new(trimmed);
    with_user_impersonation_if_needed(dir_path, || list_local_dir_inner(dir_path))
}

fn list_local_dir_inner(dir_path: &Path) -> Result<Vec<FileEntry>> {
    let mut dirs_vec = Vec::new();
    let mut files_vec = Vec::new();

    for item in std::fs::read_dir(dir_path)
        .with_context(|| format!("无法读取目录: {}", dir_path.display()))?
    {
        let Ok(entry) = item else { continue };
        if let Ok(smeta) = std::fs::symlink_metadata(entry.path()) {
            if is_hidden_system_reparse_point(&smeta) {
                continue;
            }
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = entry.metadata().ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = if is_dir {
            0
        } else {
            meta.as_ref().map(|m| m.len()).unwrap_or(0)
        };
        let modified_unix = meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let fe = FileEntry {
            name,
            path: entry.path().to_string_lossy().into_owned(),
            is_dir,
            size,
            modified_unix,
        };
        if is_dir {
            dirs_vec.push(fe);
        } else {
            files_vec.push(fe);
        }
    }

    dirs_vec.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    files_vec.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    dirs_vec.extend(files_vec);
    Ok(dirs_vec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer::client_manager::{
        apply_cancel_command, run_download_dir_over_stream, run_download_dir_with_reconnect,
        run_download_over_stream, run_download_over_stream_with_meta_timeout,
        run_upload_dir_over_stream, run_upload_dir_with_caps, run_upload_over_stream,
        send_create_remote_dir, SafeFileReader,
    };
    use crate::transfer::host_handler::{
        run_host_file_session, run_host_file_session_legacy, run_host_file_session_with_msg_limit,
        stream_download_after_meta_with_reader_for_test,
    };
    use protocol::auth::RootKeypair;
    use protocol::noise::NoiseStream;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    async fn make_paired_noise_streams() -> (
        NoiseStream<tokio::io::DuplexStream>,
        NoiseStream<tokio::io::DuplexStream>,
    ) {
        let root = RootKeypair::generate();
        let id_a = root.sign_device_cert(Uuid::new_v4(), "Viewer", 3600);
        let id_b = root.sign_device_cert(Uuid::new_v4(), "Host", 3600);
        let root_pub = root.pubkey_bytes();
        let (sa, sb) = tokio::io::duplex(256 * 1024);
        let (ra, rb) = tokio::join!(
            NoiseStream::handshake_initiator(sa, &root_pub, &id_a, &[]),
            NoiseStream::handshake_responder(sb, &root_pub, &id_b, &[])
        );
        (ra.unwrap(), rb.unwrap())
    }

    #[tokio::test]
    async fn file_upload_and_sha256_verify() {
        let tmp = std::env::temp_dir().join(format!("fdesk_ul_{}", Uuid::new_v4()));
        let src_dir = tmp.join("src");
        let dst_dir = tmp.join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        let src_file = src_dir.join("test_payload.bin");
        let data: Vec<u8> = (0..(700 * 1024)).map(|i| ((i * 31) % 253) as u8).collect();
        std::fs::write(&src_file, &data).unwrap();

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session(host_ns));

        let (r, mut w, _) = viewer_ns.into_split();
        let mut r = SafeFileReader::spawn(r);
        let records = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let tid = Uuid::new_v4();
        let res = run_upload_over_stream(
            &mut r,
            &mut w,
            tid,
            &src_file,
            &dst_dir.to_string_lossy(),
            "test-relay",
            &records,
            &cancel,
            &|| {},
        )
        .await
        .unwrap();

        assert!(res.sha256_verified);
        assert!(!res.resumed);
        let uploaded = std::fs::read(dst_dir.join("test_payload.bin")).unwrap();
        assert_eq!(uploaded, data);

        drop(r);
        drop(w);
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn file_upload_resumes_from_partial_file() {
        let tmp = std::env::temp_dir().join(format!("fdesk_resume_{}", Uuid::new_v4()));
        let src_dir = tmp.join("src");
        let dst_dir = tmp.join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        let src_file = src_dir.join("resume_payload.bin");
        let data: Vec<u8> = (0..(600 * 1024)).map(|i| ((i * 17) % 251) as u8).collect();
        std::fs::write(&src_file, &data).unwrap();
        let expected_sha = compute_bytes_sha256(&data);

        let final_dst = dst_dir.join("resume_payload.bin");
        let (part_path, meta_path) = part_and_meta_paths(&final_dst);
        let half = 256 * 1024;
        std::fs::write(&part_path, &data[..half]).unwrap();
        let meta = ResumeMeta {
            total_size: data.len() as u64,
            file_sha256: expected_sha,
        };
        std::fs::write(&meta_path, serde_json::to_vec(&meta).unwrap()).unwrap();

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session(host_ns));

        let (r, mut w, _) = viewer_ns.into_split();
        let mut r = SafeFileReader::spawn(r);
        let records = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let tid = Uuid::new_v4();
        let res = run_upload_over_stream(
            &mut r,
            &mut w,
            tid,
            &src_file,
            &dst_dir.to_string_lossy(),
            "test-relay",
            &records,
            &cancel,
            &|| {},
        )
        .await
        .unwrap();

        assert!(res.resumed);
        assert!(res.sha256_verified);
        assert!(!part_path.exists());
        assert!(!meta_path.exists());
        assert_eq!(std::fs::read(&final_dst).unwrap(), data);

        drop(r);
        drop(w);
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn file_download_and_sha256_verify() {
        let tmp = std::env::temp_dir().join(format!("fdesk_dl_{}", Uuid::new_v4()));
        let remote_dir = tmp.join("remote");
        let local_dir = tmp.join("local");
        std::fs::create_dir_all(&remote_dir).unwrap();
        std::fs::create_dir_all(&local_dir).unwrap();

        let remote_file = remote_dir.join("movie_clip.dat");
        let data: Vec<u8> = (0..(650 * 1024)).map(|i| ((i * 13) % 241) as u8).collect();
        std::fs::write(&remote_file, &data).unwrap();

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session(host_ns));

        let (r, mut w, _) = viewer_ns.into_split();
        let mut r = SafeFileReader::spawn(r);
        let records = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let tid = Uuid::new_v4();
        let res = run_download_over_stream(
            &mut r,
            &mut w,
            tid,
            &remote_file.to_string_lossy(),
            &local_dir,
            "test-relay",
            &records,
            &cancel,
            &|| {},
        )
        .await
        .unwrap();

        assert!(res.sha256_verified);
        assert_eq!(
            std::fs::read(local_dir.join("movie_clip.dat")).unwrap(),
            data
        );

        drop(r);
        drop(w);
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn system_profile_path_guard_blocks_systemprofile() {
        assert!(is_system_profile_path(Path::new(
            r"C:\Windows\System32\config\systemprofile\Desktop"
        )));
        assert!(is_system_profile_path(Path::new(
            r"c:/windows/syswow64/config/systemprofile/Documents"
        )));
        assert!(!is_system_profile_path(Path::new(
            r"C:\Users\alice\Desktop"
        )));
    }

    #[test]
    fn build_root_entries_and_drive_label_formatting() {
        assert_eq!(
            format_drive_label('C', DRIVE_FIXED, Some("系统")),
            "系统 (C:)"
        );
        assert_eq!(
            format_drive_label('D', DRIVE_FIXED, Some("   ")),
            "本地磁盘 (D:)"
        );
        assert_eq!(
            format_drive_label('E', DRIVE_REMOVABLE, None),
            "可移动磁盘 (E:)"
        );
        assert_eq!(
            format_drive_label('F', DRIVE_REMOTE, None),
            "网络驱动器 (F:)"
        );
        assert_eq!(format_drive_label('G', DRIVE_CDROM, None), "光驱 (G:)");
        assert_eq!(
            format_drive_label('R', DRIVE_RAMDISK, None),
            "RAM 磁盘 (R:)"
        );

        let folders = UserKnownFolders {
            desktop: Some(PathBuf::from(r"C:\Users\alice\Desktop")),
            documents: None,
            downloads: Some(PathBuf::from(r"C:\Users\alice\Downloads")),
        };
        let drives = vec![FileEntry {
            name: "本地磁盘 (C:)".into(),
            path: r"C:\".into(),
            is_dir: true,
            size: 0,
            modified_unix: 0,
        }];
        let built = build_root_entries(&folders, drives);
        let names: Vec<&str> = built.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["桌面", "下载", "本地磁盘 (C:)"]);
    }

    #[test]
    fn list_local_dir_root_contains_user_shortcuts_and_drives() {
        let entries = list_local_dir("").unwrap();
        for expected in ["桌面", "文档", "下载"] {
            let entry = entries
                .iter()
                .find(|e| e.name == expected)
                .unwrap_or_else(|| panic!("missing root shortcut '{expected}' in {entries:?}"));
            assert!(entry.is_dir);
            assert!(
                !is_system_profile_path(Path::new(&entry.path)),
                "shortcut '{expected}' leaked systemprofile: {}",
                entry.path
            );
            assert!(
                Path::new(&entry.path).is_dir(),
                "shortcut '{expected}' path does not exist: {}",
                entry.path
            );
        }
        let c_drive = entries
            .iter()
            .find(|e| e.path.eq_ignore_ascii_case(r"C:\"))
            .expect("C:\\ drive missing from root entries");
        assert!(c_drive.name.contains("(C:)"), "unexpected C: label: {}", c_drive.name);
    }

    #[test]
    fn default_receive_dir_resolves_existing_user_dir() {
        let dir = default_receive_dir();
        assert_ne!(dir, PathBuf::from("."));
        assert!(!is_system_profile_path(&dir));
        assert!(dir.is_dir(), "default_receive_dir not a dir: {}", dir.display());
    }

    #[test]
    fn known_folder_query_with_duplicated_impersonation_token_works() {
        let mut proc_tok = HANDLE::default();
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE,
                &mut proc_tok,
            )
            .expect("OpenProcessToken failed");
        }
        let proc_guard = OwnedHandle::from_raw(proc_tok).expect("null proc token");
        let imp_guard = duplicate_to_impersonation_token(proc_guard.raw())
            .expect("DuplicateTokenEx to TokenImpersonation failed");

        for fid in [FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads] {
            let direct = query_known_folder_with_token(&fid, HANDLE::default());
            let via_tok = query_known_folder_with_token(&fid, imp_guard.raw());
            assert!(direct.is_some(), "direct known folder query returned None");
            assert_eq!(via_tok, direct);
        }
    }

    #[tokio::test]
    async fn remote_list_root_over_noise_returns_shortcuts_and_navigates_desktop() {
        use protocol::transfer::FileMsg;

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session(host_ns));
        let (mut r, mut w, _) = viewer_ns.into_split();

        let req = FileMsg::ListDirReq {
            path: String::new(),
        };
        w.send_msg(&bincode::serialize(&req).unwrap()).await.unwrap();
        let resp: FileMsg = bincode::deserialize(&r.recv_msg().await.unwrap()).unwrap();
        let entries = match resp {
            FileMsg::ListDirResp {
                path,
                entries,
                error,
            } => {
                assert!(path.is_empty());
                assert!(error.is_none(), "unexpected error: {error:?}");
                entries
            }
            other => panic!("unexpected FileMsg: {other:?}"),
        };

        let desktop = entries
            .iter()
            .find(|e| e.name == "桌面")
            .expect("remote root missing 桌面");
        assert!(entries.iter().any(|e| e.name == "文档"));
        assert!(entries.iter().any(|e| e.name == "下载"));
        assert!(entries.iter().any(|e| e.path.eq_ignore_ascii_case(r"C:\")));

        let nav_req = FileMsg::ListDirReq {
            path: desktop.path.clone(),
        };
        w.send_msg(&bincode::serialize(&nav_req).unwrap())
            .await
            .unwrap();
        let nav_resp: FileMsg = bincode::deserialize(&r.recv_msg().await.unwrap()).unwrap();
        match nav_resp {
            FileMsg::ListDirResp { path, error, .. } => {
                assert_eq!(path, desktop.path);
                assert!(error.is_none(), "navigating remote desktop failed: {error:?}");
            }
            other => panic!("unexpected FileMsg: {other:?}"),
        }

        drop(r);
        drop(w);
        host_task.abort();
    }

    #[test]
    fn join_win_path_handles_slashes_and_rejects_traversal() {
        assert_eq!(join_win_path(r"C:\", "foo").unwrap(), r"C:\foo");
        assert_eq!(join_win_path("d:", "a/b").unwrap(), r"d:\a\b");
        assert_eq!(join_win_path(r"D:\work\", r"sub\c.txt").unwrap(), r"D:\work\sub\c.txt");
        assert_eq!(join_win_path(r"D:\work\", "").unwrap(), r"D:\work");
        assert!(join_win_path(r"D:\work", r"..\evil").is_err());
        assert!(join_win_path(r"D:\work", r"\abs").is_err());
        assert!(join_win_path(r"D:\work", r"C:\evil").is_err());
    }

    #[test]
    fn scan_local_dir_tree_collects_nested_and_empty_dirs() {
        let tmp = std::env::temp_dir().join(format!("fdesk_scan_{}", Uuid::new_v4()));
        let bundle = tmp.join("my_bundle");
        let sub_a = bundle.join("sub_a");
        let empty_sub = bundle.join("empty_sub").join("deep_empty");
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::create_dir_all(&empty_sub).unwrap();
        std::fs::write(bundle.join("root.txt"), b"hello").unwrap();
        std::fs::write(sub_a.join("inner.bin"), b"world123").unwrap();

        let tree = scan_local_dir_tree(&bundle).unwrap();
        assert_eq!(tree.root_name, "my_bundle");
        assert_eq!(tree.files.len(), 2);
        assert_eq!(tree.total_bytes, 13);
        assert_eq!(tree.empty_dirs, vec![r"empty_sub\deep_empty".to_string()]);
        assert_eq!(tree.files[0].rel_dir, "");
        assert_eq!(tree.files[0].file_name, "root.txt");
        assert_eq!(tree.files[1].rel_dir, "sub_a");
        assert_eq!(tree.files[1].file_name, "inner.bin");

        let purely_empty = tmp.join("all_empty");
        std::fs::create_dir_all(&purely_empty).unwrap();
        let empty_tree = scan_local_dir_tree(&purely_empty).unwrap();
        assert!(empty_tree.files.is_empty());
        assert_eq!(empty_tree.empty_dirs, vec![String::new()]);

        assert!(scan_local_dir_tree(Path::new(r"C:\")).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn create_remote_dir_over_noise() {
        let tmp = std::env::temp_dir().join(format!("fdesk_mkdir_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let target = tmp.join("new_dir").join("nested");

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session(host_ns));
        let (r, mut w, _) = viewer_ns.into_split();
        let mut r = SafeFileReader::spawn(r);

        send_create_remote_dir(&mut r, &mut w, &target.to_string_lossy(), Duration::from_secs(3))
            .await
            .unwrap();
        assert!(target.is_dir());

        drop(r);
        drop(w);
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn folder_upload_preserves_tree_and_empty_dirs_over_noise() {
        let tmp = std::env::temp_dir().join(format!("fdesk_ul_dir_{}", Uuid::new_v4()));
        let src_bundle = tmp.join("src").join("project_x");
        let dst_parent = tmp.join("dst");
        std::fs::create_dir_all(src_bundle.join("docs").join("pics")).unwrap();
        std::fs::create_dir_all(src_bundle.join("empty_folder")).unwrap();
        std::fs::create_dir_all(&dst_parent).unwrap();

        let p1 = b"readme content".to_vec();
        let p2: Vec<u8> = (0..(310 * 1024)).map(|i| ((i * 19) % 247) as u8).collect();
        std::fs::write(src_bundle.join("README.md"), &p1).unwrap();
        std::fs::write(src_bundle.join("docs").join("pics").join("img.raw"), &p2).unwrap();

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session(host_ns));
        let (r, mut w, _) = viewer_ns.into_split();
        let mut r = SafeFileReader::spawn(r);

        let records = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let tid = Uuid::new_v4();
        let res = run_upload_dir_over_stream(
            &mut r,
            &mut w,
            tid,
            &src_bundle,
            &dst_parent.to_string_lossy(),
            "test-relay",
            &records,
            &cancel,
            &|| {},
        )
        .await
        .unwrap();

        assert_eq!(res.state, TransferState::Done);
        assert!(res.is_dir);
        assert!(res.sha256_verified);
        assert_eq!(res.total_files, 2);
        assert_eq!(res.completed_files, 2);
        assert_eq!(res.failed_files, 0);

        let remote_root = dst_parent.join("project_x");
        assert!(remote_root.join("empty_folder").is_dir());
        assert_eq!(std::fs::read(remote_root.join("README.md")).unwrap(), p1);
        assert_eq!(
            std::fs::read(remote_root.join("docs").join("pics").join("img.raw")).unwrap(),
            p2
        );

        drop(r);
        drop(w);
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn folder_download_preserves_tree_and_empty_dirs_over_noise() {
        let tmp = std::env::temp_dir().join(format!("fdesk_dl_dir_{}", Uuid::new_v4()));
        let remote_bundle = tmp.join("remote").join("asset_pack");
        let local_dst = tmp.join("local");
        std::fs::create_dir_all(remote_bundle.join("sub").join("nested")).unwrap();
        std::fs::create_dir_all(remote_bundle.join("empty_sub")).unwrap();
        std::fs::create_dir_all(&local_dst).unwrap();

        let f1 = b"top level data".to_vec();
        let f2: Vec<u8> = (0..(290 * 1024)).map(|i| ((i * 23) % 239) as u8).collect();
        std::fs::write(remote_bundle.join("index.txt"), &f1).unwrap();
        std::fs::write(remote_bundle.join("sub").join("nested").join("blob.bin"), &f2).unwrap();

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session(host_ns));
        let (r, mut w, _) = viewer_ns.into_split();
        let mut r = SafeFileReader::spawn(r);

        let records = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let tid = Uuid::new_v4();
        let res = run_download_dir_over_stream(
            &mut r,
            &mut w,
            tid,
            &remote_bundle.to_string_lossy(),
            &local_dst,
            "test-relay",
            &records,
            &cancel,
            &|| {},
        )
        .await
        .unwrap();

        assert_eq!(res.state, TransferState::Done);
        assert!(res.is_dir);
        assert!(res.sha256_verified);
        assert_eq!(res.total_files, 2);
        assert_eq!(res.completed_files, 2);
        assert_eq!(res.failed_files, 0);

        let dl_root = local_dst.join("asset_pack");
        assert!(dl_root.join("empty_sub").is_dir());
        assert_eq!(std::fs::read(dl_root.join("index.txt")).unwrap(), f1);
        assert_eq!(
            std::fs::read(dl_root.join("sub").join("nested").join("blob.bin")).unwrap(),
            f2
        );

        drop(r);
        drop(w);
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn folder_upload_legacy_peer_create_dir_timeout_preserves_files_and_flags_tainted() {
        let tmp = std::env::temp_dir().join(format!("fdesk_ul_legacy_{}", Uuid::new_v4()));
        let src_bundle = tmp.join("src").join("mixed_dir");
        let dst_parent = tmp.join("dst");
        std::fs::create_dir_all(src_bundle.join("empty_only")).unwrap();
        std::fs::create_dir_all(&dst_parent).unwrap();
        std::fs::write(src_bundle.join("important.txt"), b"must-land-on-disk").unwrap();

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        // Legacy peer silently ignores CreateDirReq
        let host_task = tokio::spawn(run_host_file_session_legacy(host_ns, true, false));
        let (r, mut w, _) = viewer_ns.into_split();
        let mut r = SafeFileReader::spawn(r);

        let records = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut cap = None;
        let (res, stream_tainted) = run_upload_dir_with_caps(
            &mut r,
            &mut w,
            &mut cap,
            Uuid::new_v4(),
            &src_bundle,
            &dst_parent.to_string_lossy(),
            "legacy-relay",
            &records,
            &cancel,
            &|| {},
        )
        .await
        .unwrap();

        // Normal file MUST already be written cleanly before empty-dir timeout occurs.
        assert_eq!(
            std::fs::read(dst_parent.join("mixed_dir").join("important.txt")).unwrap(),
            b"must-land-on-disk"
        );
        assert_eq!(res.completed_files, 1);
        assert_eq!(res.failed_files, 1);
        assert!(stream_tainted, "CreateDirReq timeout must taint the stream");
        assert_eq!(cap, Some(false), "peer capability must be cached as unsupported");

        drop(r);
        drop(w);
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn folder_download_legacy_peer_scan_timeout_reconnects_and_falls_back_to_bfs() {
        let tmp = std::env::temp_dir().join(format!("fdesk_dl_legacy_{}", Uuid::new_v4()));
        let remote_bundle = tmp.join("remote").join("legacy_pack");
        let local_dst = tmp.join("local");
        std::fs::create_dir_all(remote_bundle.join("nested")).unwrap();
        std::fs::create_dir_all(remote_bundle.join("empty_leaf")).unwrap();
        std::fs::create_dir_all(&local_dst).unwrap();
        std::fs::write(remote_bundle.join("a.txt"), b"alpha").unwrap();
        std::fs::write(remote_bundle.join("nested").join("b.bin"), b"bravo-data").unwrap();

        let (v1, h1) = make_paired_noise_streams().await;
        let h1_task = tokio::spawn(run_host_file_session_legacy(h1, true, true));
        let (r1, w1, _) = v1.into_split();
        let mut conn = Some((SafeFileReader::spawn(r1), w1));

        let h2_tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<Result<()>>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let h2_tasks_c = Arc::clone(&h2_tasks);
        let reconn_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reconn_c = Arc::clone(&reconn_count);

        let records = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut scan_cap = None;

        // First tunnel times out on ScanDirTreeReq; closure supplies a brand-new legacy tunnel for BFS.
        let (res, tainted) = run_download_dir_with_reconnect(
            &mut conn,
            || {
                let reconn_inner = Arc::clone(&reconn_c);
                let tasks_inner = Arc::clone(&h2_tasks_c);
                async move {
                    reconn_inner.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let (v2, h2) = make_paired_noise_streams().await;
                    let handle = tokio::spawn(run_host_file_session_legacy(h2, true, true));
                    tasks_inner.lock().unwrap().push(handle);
                    let (r2, w2, _) = v2.into_split();
                    Ok((SafeFileReader::spawn(r2), w2))
                }
            },
            &mut scan_cap,
            Uuid::new_v4(),
            &remote_bundle.to_string_lossy(),
            &local_dst,
            "legacy-bfs",
            &records,
            &cancel,
            &|| {},
        )
        .await
        .unwrap();

        assert_eq!(reconn_count.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(scan_cap, Some(false));
        assert!(!tainted);
        assert_eq!(res.state, TransferState::Done);
        assert_eq!(res.completed_files, 2);

        let out_root = local_dst.join("legacy_pack");
        assert!(out_root.join("empty_leaf").is_dir());
        assert_eq!(std::fs::read(out_root.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(
            std::fs::read(out_root.join("nested").join("b.bin")).unwrap(),
            b"bravo-data"
        );

        drop(conn);
        h1_task.abort();
        for t in h2_tasks.lock().unwrap().drain(..) {
            t.abort();
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn tree_resp_size(path: &str, tree: LocalDirTree) -> usize {
        let files = tree.files.into_iter().map(|f| protocol::transfer::RemoteTreeFile {
            path: f.abs_path.to_string_lossy().into_owned(),
            rel_dir: f.rel_dir,
            file_name: f.file_name,
            size: f.size,
        });
        let resp = protocol::transfer::FileMsg::ScanDirTreeResp {
            path: path.to_string(),
            files: files.collect(),
            empty_dirs: tree.empty_dirs,
            total_bytes: tree.total_bytes,
            skipped_symlinks: tree.skipped_symlinks,
            error: None,
        };
        bincode::serialized_size(&resp).unwrap() as usize
    }

    /// `dirs` folders with `per_dir` small files each, plus one empty folder.
    fn make_bundle(root: &Path, dirs: usize, per_dir: usize) {
        for d in 0..dirs {
            let sub = root.join(format!("目录{d}"));
            std::fs::create_dir_all(&sub).unwrap();
            for f in 0..per_dir {
                std::fs::write(sub.join(format!("报表{f}.txt")), format!("{d}-{f}")).unwrap();
            }
        }
        std::fs::create_dir_all(root.join("空目录")).unwrap();
    }

    #[test]
    fn tree_scan_budget_matches_the_real_message_size() {
        let tmp = std::env::temp_dir().join(format!("fdesk_budget_{}", Uuid::new_v4()));
        let bundle = tmp.join("bundle");
        make_bundle(&bundle, 3, 5);
        let path = bundle.to_string_lossy().into_owned();
        let size = tree_resp_size(&path, scan_local_dir_tree(&bundle).unwrap());

        // The smallest budget that still accepts the tree is exactly its share of the message.
        let smallest = (0..=size)
            .find(|b| scan_local_dir_tree_limited(&bundle, *b).is_ok())
            .unwrap();
        let overhead = size - smallest - path.len();
        assert!(overhead <= 64, "fixed part of the message is {overhead} bytes");
        let err = scan_local_dir_tree_limited(&bundle, smallest - 1).unwrap_err();
        assert_eq!(err.to_string(), DIR_TREE_TOO_LARGE);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn tree_above_message_limit_is_downloaded_folder_by_folder() {
        let tmp = std::env::temp_dir().join(format!("fdesk_limit_{}", Uuid::new_v4()));
        let bundle = tmp.join("remote").join("bundle");
        let local_dst = tmp.join("local");
        std::fs::create_dir_all(&local_dst).unwrap();
        make_bundle(&bundle, 6, 10);
        let path = bundle.to_string_lossy().into_owned();
        // Half the tree fits into a message: every single folder does, the whole tree does not.
        let limit = tree_resp_size(&path, scan_local_dir_tree(&bundle).unwrap()) / 2;

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session_with_msg_limit(host_ns, limit));
        let (r, w, _) = viewer_ns.into_split();
        let mut conn = Some((SafeFileReader::spawn(r), w));
        let records = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut scan_cap = None;
        let (rec, tainted) = run_download_dir_with_reconnect(
            &mut conn,
            || async { anyhow::bail!("the tunnel must stay usable") },
            &mut scan_cap,
            Uuid::new_v4(),
            &path,
            &local_dst,
            "limit",
            &records,
            &cancel,
            &|| {},
        )
        .await
        .unwrap();

        assert_eq!(rec.state, TransferState::Done);
        assert_eq!((rec.total_files, rec.completed_files), (60, 60));
        assert!(!tainted);
        assert_eq!(scan_cap, Some(true), "the peer does support tree scans");
        let out = local_dst.join("bundle");
        assert!(out.join("空目录").is_dir());
        assert_eq!(std::fs::read(out.join("目录5").join("报表9.txt")).unwrap(), b"5-9");
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn folder_above_message_limit_is_reported_without_losing_the_tunnel() {
        use protocol::transfer::FileMsg;
        let tmp = std::env::temp_dir().join(format!("fdesk_flat_{}", Uuid::new_v4()));
        make_bundle(&tmp, 1, 40);

        let (mut viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session_with_msg_limit(host_ns, 2048));
        for (dir, expected) in [("目录0", None), ("空目录", Some(0))] {
            let path = tmp.join(dir).to_string_lossy().into_owned();
            let req = bincode::serialize(&FileMsg::ListDirReq { path: path.clone() }).unwrap();
            viewer_ns.send_msg(&req).await.unwrap();
            let raw = viewer_ns.recv_msg().await.expect("tunnel must survive");
            let FileMsg::ListDirResp { path: p, entries, error } =
                bincode::deserialize(&raw).unwrap()
            else {
                panic!("unexpected reply")
            };
            assert_eq!(p, path);
            assert!(entries.is_empty());
            match expected {
                None => assert!(error.unwrap().contains("40 个条目")),
                Some(_) => assert_eq!(error, None),
            }
        }
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Real 16 MiB+ tree listing over a real tunnel (creates ~16k empty files, takes a while):
    /// `cargo test -p desk-app oversized_real_tree -- --ignored --test-threads=1`
    #[tokio::test]
    #[ignore = "creates ~16k files on disk"]
    async fn oversized_real_tree_download_still_lists_every_file() {
        let id = Uuid::new_v4().simple().to_string();
        let tmp = std::env::temp_dir().join(format!("fdbig_{}", &id[..8]));
        let remote_bundle = tmp.join("remote").join("big_tree");
        let local_dst = tmp.join("local");
        std::fs::create_dir_all(&local_dst).unwrap();
        // CJK names cost 3 bytes per character on the wire but one path unit on disk.
        let (dirs, per_dir) = (20usize, 850usize);
        for d in 0..dirs {
            let sub = remote_bundle.join(format!("{}{d:02}", "归档".repeat(34)));
            std::fs::create_dir_all(&sub).unwrap();
            for f in 0..per_dir {
                std::fs::write(sub.join(format!("{}{f:04}.txt", "报表".repeat(45))), b"").unwrap();
            }
        }

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session(host_ns));
        let (r, w, _) = viewer_ns.into_split();
        let mut conn = Some((SafeFileReader::spawn(r), w));
        let records = Arc::new(Mutex::new(Vec::<TransferRecord>::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let mut scan_cap = None;
        // Listing is what is under test: stop once the first few files have arrived.
        let (rec_c, cancel_c) = (Arc::clone(&records), Arc::clone(&cancel));
        let started = std::time::Instant::now();
        let res = run_download_dir_with_reconnect(
            &mut conn,
            || async { anyhow::bail!("file tunnel broke and had to be reopened") },
            &mut scan_cap,
            Uuid::new_v4(),
            &remote_bundle.to_string_lossy(),
            &local_dst,
            "big-tree",
            &records,
            &cancel,
            &move || {
                if rec_c.lock().unwrap().iter().any(|r| r.completed_files >= 5) {
                    cancel_c.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            },
        )
        .await;
        println!("oversized tree finished after {:?}", started.elapsed());
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);

        let (rec, _) = res.expect("an oversized tree must not break the file tunnel");
        assert_eq!(rec.total_files, dirs * per_dir);
        assert!(rec.completed_files >= 5);
    }

    #[tokio::test]
    async fn folder_download_skips_windows_junction_over_noise() {
        let tmp = std::env::temp_dir().join(format!("fdesk_junction_{}", Uuid::new_v4()));
        let remote_bundle = tmp.join("remote").join("docs_like");
        let external_target = tmp.join("outside_secret");
        let local_dst = tmp.join("local");
        std::fs::create_dir_all(&remote_bundle).unwrap();
        std::fs::create_dir_all(&external_target).unwrap();
        std::fs::create_dir_all(&local_dst).unwrap();
        std::fs::write(remote_bundle.join("normal.txt"), b"safe-doc").unwrap();
        std::fs::write(external_target.join("should_not_copy.txt"), b"secret").unwrap();

        #[cfg(windows)]
        {
            let junction_path = remote_bundle.join("My Pictures");
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    &junction_path.to_string_lossy(),
                    &external_target.to_string_lossy(),
                ])
                .output()
                .unwrap();
            assert!(
                status.status.success(),
                "mklink /J failed: {:?}",
                String::from_utf8_lossy(&status.stderr)
            );
        }

        // Verify validate_new_folder_name catches invalid names.
        assert!(validate_new_folder_name("  新建目录  ").unwrap() == "新建目录");
        for bad in ["", "   ", ".", "..", "a/b", "a\\b", "C:drive", "bad*name", "q?mark"] {
            assert!(validate_new_folder_name(bad).is_err(), "should reject {bad:?}");
        }

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session(host_ns));
        let (r, mut w, _) = viewer_ns.into_split();
        let mut r = SafeFileReader::spawn(r);

        let records = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let res = run_download_dir_over_stream(
            &mut r,
            &mut w,
            Uuid::new_v4(),
            &remote_bundle.to_string_lossy(),
            &local_dst,
            "test-relay",
            &records,
            &cancel,
            &|| {},
        )
        .await
        .unwrap();

        assert_eq!(res.state, TransferState::Done);
        assert_eq!(res.completed_files, 1);
        let dl_root = local_dst.join("docs_like");
        assert_eq!(std::fs::read(dl_root.join("normal.txt")).unwrap(), b"safe-doc");
        assert!(
            !dl_root.join("My Pictures").exists(),
            "NTFS junction must be skipped during folder tree download"
        );

        drop(r);
        drop(w);
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn empty_folder_upload_and_download_over_noise() {
        let tmp = std::env::temp_dir().join(format!("fdesk_empty_dir_{}", Uuid::new_v4()));
        let src_empty = tmp.join("src").join("blank_box");
        let ul_parent = tmp.join("remote_parent");
        let dl_parent = tmp.join("local_parent");
        std::fs::create_dir_all(&src_empty).unwrap();
        std::fs::create_dir_all(&ul_parent).unwrap();
        std::fs::create_dir_all(&dl_parent).unwrap();

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session(host_ns));
        let (r, mut w, _) = viewer_ns.into_split();
        let mut r = SafeFileReader::spawn(r);

        let records = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));

        let ul_res = run_upload_dir_over_stream(
            &mut r,
            &mut w,
            Uuid::new_v4(),
            &src_empty,
            &ul_parent.to_string_lossy(),
            "direct",
            &records,
            &cancel,
            &|| {},
        )
        .await
        .unwrap();
        assert_eq!(ul_res.state, TransferState::Done);
        assert_eq!(ul_res.total_files, 0);
        assert!(ul_parent.join("blank_box").is_dir());

        let dl_res = run_download_dir_over_stream(
            &mut r,
            &mut w,
            Uuid::new_v4(),
            &ul_parent.join("blank_box").to_string_lossy(),
            &dl_parent,
            "direct",
            &records,
            &cancel,
            &|| {},
        )
        .await
        .unwrap();
        assert_eq!(dl_res.state, TransferState::Done);
        assert_eq!(dl_res.total_files, 0);
        assert!(dl_parent.join("blank_box").is_dir());

        drop(r);
        drop(w);
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn folder_transfer_cancel_and_late_cancel_preserves_done() {
        let tmp = std::env::temp_dir().join(format!("fdesk_cancel_dir_{}", Uuid::new_v4()));
        let src_bundle = tmp.join("src").join("cancel_pack");
        let dst_parent = tmp.join("dst");
        std::fs::create_dir_all(&src_bundle).unwrap();
        std::fs::create_dir_all(&dst_parent).unwrap();
        std::fs::write(src_bundle.join("1.bin"), vec![1u8; 64 * 1024]).unwrap();
        std::fs::write(src_bundle.join("2.bin"), vec![2u8; 64 * 1024]).unwrap();

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session(host_ns));
        let (r, mut w, _) = viewer_ns.into_split();
        let mut r = SafeFileReader::spawn(r);

        let records: Arc<Mutex<Vec<TransferRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel);
        let records_for_cb = Arc::clone(&records);
        let tid = Uuid::new_v4();
        let repaint = move || {
            let guard = records_for_cb.lock().unwrap();
            if let Some(rec) = guard.iter().find(|r| r.transfer_id == tid) {
                if rec.completed_files >= 1 {
                    cancel_trigger.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
        };

        let mut cap = None;
        let (res, _tainted) = run_upload_dir_with_caps(
            &mut r,
            &mut w,
            &mut cap,
            tid,
            &src_bundle,
            &dst_parent.to_string_lossy(),
            "relay",
            &records,
            &cancel,
            &repaint,
        )
        .await
        .unwrap();
        assert_eq!(res.state, TransferState::Cancelled);
        assert!(!dst_parent.join("cancel_pack").join("2.bin").exists());

        // Verify late FileCommand::Cancel must NOT overwrite an already-Done record.
        let done_id = Uuid::new_v4();
        {
            let mut guard = records.lock().unwrap();
            guard.push(TransferRecord {
                transfer_id: done_id,
                file_name: "done.bin".into(),
                local_path: "a".into(),
                remote_path: "b".into(),
                direction: TransferDirection::Upload,
                is_dir: false,
                total_files: 1,
                completed_files: 1,
                current_file: None,
                failed_files: 0,
                total_bytes: 100,
                transferred_bytes: 100,
                speed_mbps: 1.0,
                via_label: "relay".into(),
                resumed: false,
                sha256_verified: true,
                state: TransferState::Done,
            });
        }
        assert!(!apply_cancel_command(&records, done_id));
        let done_rec = records
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.transfer_id == done_id)
            .unwrap()
            .clone();
        assert_eq!(done_rec.state, TransferState::Done);

        drop(r);
        drop(w);
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn download_exclusive_locked_file_returns_error_without_hanging() {
        let tmp = std::env::temp_dir().join(format!("fdesk_dl_lock_{}", Uuid::new_v4()));
        let remote_dir = tmp.join("remote");
        let local_dir = tmp.join("local");
        std::fs::create_dir_all(&remote_dir).unwrap();
        std::fs::create_dir_all(&local_dir).unwrap();

        let locked_file = remote_dir.join("locked.bin");
        let locked_payload = b"locked-file-content-for-bug1-repro";
        std::fs::write(&locked_file, locked_payload).unwrap();

        let normal_file = remote_dir.join("normal_after_err.bin");
        let normal_payload: Vec<u8> = (0..(128 * 1024)).map(|i| ((i * 7) % 251) as u8).collect();
        std::fs::write(&normal_file, &normal_payload).unwrap();

        #[cfg(windows)]
        let _lock_guard = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&locked_file)
                .expect("open with share_mode(0) failed")
        };

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(run_host_file_session(host_ns));

        let (r, mut w, _) = viewer_ns.into_split();
        let mut r = SafeFileReader::spawn(r);
        let records = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let tid = Uuid::new_v4();

        let locked_path = locked_file.to_string_lossy().into_owned();
        let timed = tokio::time::timeout(
            Duration::from_secs(3),
            run_download_over_stream(
                &mut r,
                &mut w,
                tid,
                &locked_path,
                &local_dir,
                "test-relay",
                &records,
                &cancel,
                &|| {},
            ),
        )
        .await;
        let res = timed.expect("下载被独占锁定的文件在 3 秒内超时挂起，未收到宿主的错误响应");
        let err = res.expect_err("下载无法读取的文件应当返回 Err");
        let err_text = err.to_string();
        assert!(!err_text.is_empty(), "错误原因不应为空");

        let failed_rec = records
            .lock()
            .unwrap()
            .iter()
            .find(|rec| rec.transfer_id == tid)
            .cloned()
            .expect("TransferRecord should exist");
        assert!(
            matches!(failed_rec.state, TransferState::Failed(ref msg) if !msg.is_empty()),
            "expected Failed state, got {:?}",
            failed_rec.state
        );

        let tid2 = Uuid::new_v4();
        let ok_res = tokio::time::timeout(
            Duration::from_secs(5),
            run_download_over_stream(
                &mut r,
                &mut w,
                tid2,
                &normal_file.to_string_lossy(),
                &local_dir,
                "test-relay",
                &records,
                &cancel,
                &|| {},
            ),
        )
        .await
        .expect("后续正常文件下载超时")
        .expect("后续正常文件下载失败");
        assert_eq!(ok_res.state, TransferState::Done);
        assert!(ok_res.sha256_verified);
        assert_eq!(
            std::fs::read(local_dir.join("normal_after_err.bin")).unwrap(),
            normal_payload
        );

        #[cfg(windows)]
        drop(_lock_guard);
        drop(r);
        drop(w);
        host_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    struct FailingAfterFirstChunkReader {
        first_chunk: Vec<u8>,
        sent_first: bool,
    }

    impl tokio::io::AsyncRead for FailingAfterFirstChunkReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            if !self.sent_first {
                self.sent_first = true;
                let n = self.first_chunk.len().min(buf.remaining());
                buf.put_slice(&self.first_chunk[..n]);
                return std::task::Poll::Ready(Ok(()));
            }
            std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "simulated disk read error",
            )))
        }
    }

    #[tokio::test]
    async fn download_midstream_read_error_notifies_client_and_keeps_channel_usable() {
        use protocol::transfer::FileMsg;

        let tmp = std::env::temp_dir().join(format!("fdesk_dl_midfail_{}", Uuid::new_v4()));
        let local_dir = tmp.join("local");
        std::fs::create_dir_all(&local_dir).unwrap();

        let (viewer_ns, host_ns) = make_paired_noise_streams().await;
        let host_task = tokio::spawn(async move {
            let (mut h_reader, h_writer, _) = host_ns.into_split();
            let h_writer = Arc::new(tokio::sync::Mutex::new(h_writer));

            let raw = h_reader.recv_msg().await.unwrap();
            let req: FileMsg = bincode::deserialize(&raw).unwrap();
            let tid = match req {
                FileMsg::DownloadReq { transfer_id, .. } => transfer_id,
                other => panic!("expected DownloadReq, got {other:?}"),
            };

            let fake_reader = FailingAfterFirstChunkReader {
                first_chunk: b"partial-valid-chunk".to_vec(),
                sent_first: false,
            };
            let res = stream_download_after_meta_with_reader_for_test(
                Arc::clone(&h_writer),
                tid,
                "midfail.bin".into(),
                1024,
                [7u8; 32],
                0,
                fake_reader,
                Arc::new(AtomicBool::new(false)),
            )
            .await;
            assert!(res.is_err(), "simulated read failure should return Err on host");

            // Confirm the channel remains intact for subsequent commands.
            let raw2 = h_reader.recv_msg().await.unwrap();
            let req2: FileMsg = bincode::deserialize(&raw2).unwrap();
            match req2 {
                FileMsg::ListDirReq { path } => {
                    let resp = FileMsg::ListDirResp {
                        path,
                        entries: Vec::new(),
                        error: None,
                    };
                    let bytes = bincode::serialize(&resp).unwrap();
                    h_writer.lock().await.send_msg(&bytes).await.unwrap();
                }
                other => panic!("expected ListDirReq after error, got {other:?}"),
            }
        });

        let (r, mut w, _) = viewer_ns.into_split();
        let mut r = SafeFileReader::spawn(r);
        let records = Arc::new(Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let tid = Uuid::new_v4();

        let res = tokio::time::timeout(
            Duration::from_secs(5),
            run_download_over_stream(
                &mut r,
                &mut w,
                tid,
                r"C:\fake\midfail.bin",
                &local_dir,
                "test-relay",
                &records,
                &cancel,
                &|| {},
            ),
        )
        .await
        .expect("下载中途读失败不应超时挂起");

        let err = res.expect_err("中途读失败应返回 Err");
        assert!(
            err.to_string().contains("simulated disk read error"),
            "unexpected error message: {err}"
        );

        let rec = records
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.transfer_id == tid)
            .cloned()
            .unwrap();
        assert!(
            matches!(rec.state, TransferState::Failed(ref m) if m.contains("simulated disk read error")),
            "expected Failed state with midstream cause, got {:?}",
            rec.state
        );

        // Verify next command on the same channel succeeds cleanly.
        let list_req = FileMsg::ListDirReq {
            path: r"C:\ok".into(),
        };
        w.send_msg(&bincode::serialize(&list_req).unwrap())
            .await
            .unwrap();
        let resp = tokio::time::timeout(Duration::from_secs(2), r.recv())
            .await
            .expect("后续列目录响应超时")
            .expect("后续列目录应成功");
        assert!(matches!(resp, FileMsg::ListDirResp { path, error: None, .. } if path == r"C:\ok"));

        drop(r);
        drop(w);
        host_task.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn download_waiting_for_meta_honors_cancel_and_timeout() {
        use protocol::transfer::FileMsg;

        // 场景 A：等待 DownloadMeta 期间用户点击取消，立即中断并收到 CancelTransfer
        {
            let tmp = std::env::temp_dir().join(format!("fdesk_dl_cancel_meta_{}", Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();

            let (viewer_ns, host_ns) = make_paired_noise_streams().await;
            let cancel_seen = Arc::new(AtomicBool::new(false));
            let cancel_seen_c = Arc::clone(&cancel_seen);
            let host_task = tokio::spawn(async move {
                let (mut h_reader, _h_writer, _) = host_ns.into_split();
                let raw1 = h_reader.recv_msg().await.unwrap();
                let msg1: FileMsg = bincode::deserialize(&raw1).unwrap();
                assert!(matches!(msg1, FileMsg::DownloadReq { .. }));
                // Intentionally hold DownloadMeta, wait for CancelTransfer from client.
                if let Ok(raw2) = h_reader.recv_msg().await {
                    if let Ok(FileMsg::CancelTransfer { .. }) = bincode::deserialize(&raw2) {
                        cancel_seen_c.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            });

            let (r, mut w, _) = viewer_ns.into_split();
            let mut r = SafeFileReader::spawn(r);
            let records = Arc::new(Mutex::new(Vec::new()));
            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_c = Arc::clone(&cancel);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(150)).await;
                cancel_c.store(true, std::sync::atomic::Ordering::Relaxed);
            });

            let tid = Uuid::new_v4();
            let rec = tokio::time::timeout(
                Duration::from_secs(2),
                run_download_over_stream(
                    &mut r,
                    &mut w,
                    tid,
                    r"C:\fake\slow_meta.bin",
                    &tmp,
                    "test-relay",
                    &records,
                    &cancel,
                    &|| {},
                ),
            )
            .await
            .expect("等待 DownloadMeta 期间取消超时")
            .expect("取消应返回 Ok(TransferRecord)");
            assert_eq!(rec.state, TransferState::Cancelled);

            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(
                cancel_seen.load(std::sync::atomic::Ordering::SeqCst),
                "host should receive CancelTransfer"
            );

            drop(r);
            drop(w);
            host_task.abort();
            let _ = std::fs::remove_dir_all(&tmp);
        }

        // 场景 B：等待 DownloadMeta 超时，在限定时间内退出并写明失败原因
        {
            let tmp = std::env::temp_dir().join(format!("fdesk_dl_timeout_meta_{}", Uuid::new_v4()));
            std::fs::create_dir_all(&tmp).unwrap();

            let (viewer_ns, host_ns) = make_paired_noise_streams().await;
            let host_task = tokio::spawn(async move {
                let (mut h_reader, _h_writer, _) = host_ns.into_split();
                let _ = h_reader.recv_msg().await;
                tokio::time::sleep(Duration::from_secs(10)).await;
            });

            let (r, mut w, _) = viewer_ns.into_split();
            let mut r = SafeFileReader::spawn(r);
            let records = Arc::new(Mutex::new(Vec::new()));
            let cancel = Arc::new(AtomicBool::new(false));
            let tid = Uuid::new_v4();

            let res = tokio::time::timeout(
                Duration::from_secs(2),
                run_download_over_stream_with_meta_timeout(
                    &mut r,
                    &mut w,
                    tid,
                    r"C:\fake\stalled_meta.bin",
                    &tmp,
                    "test-relay",
                    &records,
                    &cancel,
                    Duration::from_millis(300),
                    &|| {},
                ),
            )
            .await
            .expect("等待 DownloadMeta 超时测试本身不应挂起");

            let err = res.expect_err("等待 DownloadMeta 超时应返回 Err");
            assert!(err.to_string().contains("超时"), "unexpected error: {err}");

            let rec = records
                .lock()
                .unwrap()
                .iter()
                .find(|r| r.transfer_id == tid)
                .cloned()
                .unwrap();
            assert!(
                matches!(rec.state, TransferState::Failed(ref m) if m.contains("超时")),
                "expected Failed state with timeout message, got {:?}",
                rec.state
            );

            drop(r);
            drop(w);
            host_task.abort();
            let _ = std::fs::remove_dir_all(&tmp);
        }
    }

    #[test]
    fn drive_needs_user_impersonation_detects_user_only_mapped_drives() {
        // System sees C: (bit 2) and D: (bit 3).
        let sys_mask = (1u32 << 2) | (1u32 << 3);
        assert!(!drive_needs_user_impersonation(
            Path::new(r"C:\Windows\System32"),
            sys_mask
        ));
        assert!(!drive_needs_user_impersonation(
            Path::new(r"d:/projects/flashdesk"),
            sys_mask
        ));
        assert!(drive_needs_user_impersonation(
            Path::new(r"Z:\shared\docs"),
            sys_mask
        ));
        assert!(drive_needs_user_impersonation(
            Path::new(r"\\?\z:\shared\docs"),
            sys_mask
        ));
        assert!(!drive_needs_user_impersonation(
            Path::new("relative/path.txt"),
            sys_mask
        ));
    }

    #[test]
    fn public_desktop_path_detection_handles_case_and_slashes() {
        assert!(is_public_desktop_path(Path::new(
            r"C:\Users\Public\Desktop\report.pdf"
        )));
        assert!(is_public_desktop_path(Path::new(
            r"c:/users/public/desktop/sub/a.txt"
        )));
        assert!(is_public_desktop_path(Path::new(
            r"\\?\D:\Users\Public\Desktop"
        )));
        assert!(!is_public_desktop_path(Path::new(
            r"C:\Users\Public\DesktopBackup\report.pdf"
        )));
        assert!(!is_public_desktop_path(Path::new(
            r"C:\Users\alice\Desktop\report.pdf"
        )));
    }

    use std::sync::{Arc, Mutex};
}
