use crate::net::connect_and_auth_relay;
use crate::net::direct::connect_direct_channel;
use crate::transfer::{
    compute_bytes_sha256, compute_file_sha256, is_windows_drive_root, join_win_path,
    part_and_meta_paths, pick_default_root_dir, scan_local_dir_tree, validate_new_folder_name,
    ResumeMeta, TransferDirection, TransferRecord, TransferState, DIR_TREE_TOO_LARGE,
    MAX_TRANSFER_DIR_DEPTH,
};
use anyhow::{Context, Result};
use protocol::auth::{DeviceBundle, RelayNodeConfig};
use protocol::noise::{NoiseReader, NoiseStream, NoiseWriter};
use protocol::relay::{ChannelKind, ConnectionPurpose};
use protocol::session::ControlMsg;
use protocol::transfer::{FileEntry, FileMsg, FILE_CHUNK_SIZE};
use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, SeekFrom, WriteHalf,
};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

#[derive(Clone)]
pub enum FileTransportMode {
    Relay {
        bundle: DeviceBundle,
        revoked_ids: Vec<Uuid>,
        peer_device_id: Uuid,
        fallback_relay: RelayNodeConfig,
    },
    Direct {
        bundle: DeviceBundle,
        revoked_ids: Vec<Uuid>,
        direct_addr: String,
    },
}

#[derive(Debug)]
pub enum FileCommand {
    ListRemoteDir(String),
    UploadFile {
        local_path: PathBuf,
        remote_dir: String,
    },
    UploadDir {
        local_dir: PathBuf,
        remote_dir: String,
    },
    DownloadFile {
        remote_path: String,
        local_dir: PathBuf,
    },
    DownloadDir {
        remote_dir: String,
        local_dir: PathBuf,
    },
    CreateRemoteDir {
        parent_dir: String,
        name: String,
    },
    ClearFinished,
    SetRelay(Option<RelayNodeConfig>),
    Cancel(Uuid),
    Shutdown,
}

#[derive(Clone)]
pub struct FileClientHandle {
    pub cmd_tx: mpsc::UnboundedSender<FileCommand>,
    pub remote_dir: Arc<Mutex<String>>,
    pub remote_entries: Arc<Mutex<Vec<FileEntry>>>,
    pub remote_roots: Arc<Mutex<Vec<FileEntry>>>,
    pub remote_error: Arc<Mutex<Option<String>>>,
    pub remote_loading: Arc<AtomicBool>,
    pub local_refresh_seq: Arc<AtomicU64>,
    pub transfers: Arc<Mutex<Vec<TransferRecord>>>,
    pub active_via_label: Arc<Mutex<String>>,
    pub cancel_flags: Arc<Mutex<std::collections::HashMap<Uuid, Arc<AtomicBool>>>>,
}

impl FileClientHandle {
    pub fn send(&self, cmd: FileCommand) {
        if let FileCommand::Cancel(id) = &cmd {
            if let Some(flag) = self.cancel_flags.lock().unwrap().get(id) {
                flag.store(true, Ordering::Relaxed);
            }
        }
        let _ = self.cmd_tx.send(cmd);
    }
}

pub fn spawn_file_client(
    mode: FileTransportMode,
    initial_file_relay: Option<RelayNodeConfig>,
    ctrl_out_tx: mpsc::Sender<ControlMsg>,
    repaint: Arc<dyn Fn() + Send + Sync>,
) -> FileClientHandle {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<FileCommand>();
    let remote_dir = Arc::new(Mutex::new(String::new()));
    let remote_entries = Arc::new(Mutex::new(Vec::new()));
    let remote_roots = Arc::new(Mutex::new(Vec::new()));
    let remote_error = Arc::new(Mutex::new(None));
    let remote_loading = Arc::new(AtomicBool::new(false));
    let local_refresh_seq = Arc::new(AtomicU64::new(0));
    let transfers = Arc::new(Mutex::new(Vec::new()));
    let cancel_flags = Arc::new(Mutex::new(std::collections::HashMap::new()));

    let init_label = compute_via_label(&mode, &initial_file_relay);
    let active_via_label = Arc::new(Mutex::new(init_label));

    let handle = FileClientHandle {
        cmd_tx,
        remote_dir: Arc::clone(&remote_dir),
        remote_entries: Arc::clone(&remote_entries),
        remote_roots: Arc::clone(&remote_roots),
        remote_error: Arc::clone(&remote_error),
        remote_loading: Arc::clone(&remote_loading),
        local_refresh_seq: Arc::clone(&local_refresh_seq),
        transfers: Arc::clone(&transfers),
        active_via_label: Arc::clone(&active_via_label),
        cancel_flags: Arc::clone(&cancel_flags),
    };

    tokio::spawn(async move {
        let mut selected_relay = initial_file_relay;
        let mut conn: Option<(SafeFileReader, NoiseWriter<WriteHalf<TcpStream>>)> = None;
        let mut peer_supports_create_dir: Option<bool> = None;
        let mut peer_supports_tree_scan: Option<bool> = None;

        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                FileCommand::Shutdown => break,
                FileCommand::ClearFinished => {
                    transfers.lock().unwrap().retain(|r| {
                        matches!(r.state, TransferState::Queued | TransferState::Active)
                    });
                    repaint();
                }
                FileCommand::SetRelay(new_relay) => {
                    selected_relay = new_relay;
                    *active_via_label.lock().unwrap() = compute_via_label(&mode, &selected_relay);
                    conn = None; // Drop old tunnel so next operation opens on new relay node
                    repaint();
                }
                FileCommand::Cancel(tid) => {
                    if apply_cancel_command(&transfers, tid) {
                        if let Some((_, w)) = &mut conn {
                            if let Ok(bytes) =
                                bincode::serialize(&FileMsg::CancelTransfer { transfer_id: tid })
                            {
                                let _ = w.send_msg(&bytes).await;
                            }
                        }
                        repaint();
                    }
                }
                FileCommand::ListRemoteDir(path) => {
                    remote_loading.store(true, Ordering::Relaxed);
                    *remote_error.lock().unwrap() = None;
                    repaint();

                    if let Err(e) = ensure_conn(&mut conn, &mode, &selected_relay, &ctrl_out_tx).await {
                        *remote_error.lock().unwrap() = Some(format!("连接文件通道失败: {e}"));
                        remote_loading.store(false, Ordering::Relaxed);
                        repaint();
                        continue;
                    }

                    let (r, w) = conn.as_mut().unwrap();
                    match fetch_remote_dir(r, w, &path).await {
                        Ok((p, entries, error)) => {
                            if p.trim().is_empty() && error.is_none() {
                                *remote_roots.lock().unwrap() = entries.clone();
                            }
                            *remote_dir.lock().unwrap() = p;
                            *remote_entries.lock().unwrap() = entries;
                            *remote_error.lock().unwrap() = error;
                        }
                        Err(e) => {
                            conn = None;
                            *remote_error.lock().unwrap() = Some(format!("目录读取失败: {e}"));
                        }
                    }
                    remote_loading.store(false, Ordering::Relaxed);
                    repaint();
                }
                FileCommand::CreateRemoteDir { parent_dir, name } => {
                    let clean_name = match validate_new_folder_name(&name) {
                        Ok(n) => n.to_string(),
                        Err(e) => {
                            *remote_error.lock().unwrap() = Some(e.to_string());
                            repaint();
                            continue;
                        }
                    };
                    if parent_dir.trim().is_empty() {
                        *remote_error.lock().unwrap() = Some("请先打开目标文件夹后再新建".into());
                        repaint();
                        continue;
                    }
                    if peer_supports_create_dir == Some(false) {
                        *remote_error.lock().unwrap() =
                            Some("被控端版本较旧，不支持创建文件夹，请升级被控端".into());
                        repaint();
                        continue;
                    }
                    let target = match join_win_path(parent_dir.trim(), &clean_name) {
                        Ok(p) => p,
                        Err(e) => {
                            *remote_error.lock().unwrap() = Some(e.to_string());
                            repaint();
                            continue;
                        }
                    };
                    if let Err(e) = ensure_conn(&mut conn, &mode, &selected_relay, &ctrl_out_tx).await {
                        *remote_error.lock().unwrap() = Some(format!("连接文件通道失败: {e}"));
                        repaint();
                        continue;
                    }
                    let dummy_cancel = AtomicBool::new(false);
                    let (r, w) = conn.as_mut().unwrap();
                    match send_create_remote_dir_checked(
                        r,
                        w,
                        &target,
                        Duration::from_secs(3),
                        &dummy_cancel,
                    )
                    .await
                    {
                        Ok(CreateDirOutcome::Created) => {
                            peer_supports_create_dir = Some(true);
                            *remote_error.lock().unwrap() = None;
                            let cur = remote_dir.lock().unwrap().clone();
                            if !cur.trim().is_empty() {
                                match fetch_remote_dir(r, w, &cur).await {
                                    Ok((p, entries, err)) => {
                                        *remote_dir.lock().unwrap() = p;
                                        *remote_entries.lock().unwrap() = entries;
                                        *remote_error.lock().unwrap() = err;
                                    }
                                    Err(_) => conn = None,
                                }
                            }
                        }
                        Ok(CreateDirOutcome::PeerRejected(msg)) => {
                            peer_supports_create_dir = Some(true);
                            *remote_error.lock().unwrap() = Some(msg);
                        }
                        Ok(CreateDirOutcome::TimedOut) => {
                            peer_supports_create_dir = Some(false);
                            conn = None;
                            *remote_error.lock().unwrap() =
                                Some("远程端响应超时（可能被控端版本较旧，请升级被控端）".into());
                        }
                        Ok(CreateDirOutcome::Cancelled) => {
                            conn = None;
                        }
                        Err(e) => {
                            conn = None;
                            *remote_error.lock().unwrap() = Some(e.to_string());
                        }
                    }
                    repaint();
                }
                FileCommand::UploadFile {
                    local_path,
                    remote_dir: rdir,
                } => {
                    let via = active_via_label.lock().unwrap().clone();
                    let tid = Uuid::new_v4();
                    let cancel = Arc::new(AtomicBool::new(false));
                    cancel_flags.lock().unwrap().insert(tid, Arc::clone(&cancel));

                    if let Err(e) = ensure_conn(&mut conn, &mode, &selected_relay, &ctrl_out_tx).await {
                        push_failed_record(
                            &transfers,
                            tid,
                            &local_path,
                            &rdir,
                            TransferDirection::Upload,
                            false,
                            &via,
                            format!("打开文件通道失败: {e}"),
                        );
                        cancel_flags.lock().unwrap().remove(&tid);
                        repaint();
                        continue;
                    }

                    let (r, w) = conn.as_mut().unwrap();
                    let repaint_cb = || repaint();
                    let res = run_upload_over_stream(
                        r,
                        w,
                        tid,
                        &local_path,
                        &rdir,
                        &via,
                        &transfers,
                        &cancel,
                        &repaint_cb,
                    )
                    .await;
                    match res {
                        Ok(rec) => {
                            if rec.state == TransferState::Cancelled {
                                conn = None;
                            } else if rec.state == TransferState::Done {
                                let cur = remote_dir.lock().unwrap().clone();
                                if !cur.trim().is_empty() {
                                    match fetch_remote_dir(r, w, &cur).await {
                                        Ok((p, entries, err)) => {
                                            *remote_dir.lock().unwrap() = p;
                                            *remote_entries.lock().unwrap() = entries;
                                            *remote_error.lock().unwrap() = err;
                                        }
                                        Err(_) => conn = None,
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            conn = None;
                            update_record_state(&transfers, tid, TransferState::Failed(e.to_string()));
                        }
                    }
                    cancel_flags.lock().unwrap().remove(&tid);
                    repaint();
                }
                FileCommand::UploadDir {
                    local_dir,
                    remote_dir: rdir,
                } => {
                    let via = active_via_label.lock().unwrap().clone();
                    let tid = Uuid::new_v4();
                    let cancel = Arc::new(AtomicBool::new(false));
                    cancel_flags.lock().unwrap().insert(tid, Arc::clone(&cancel));

                    if let Err(e) = ensure_conn(&mut conn, &mode, &selected_relay, &ctrl_out_tx).await {
                        push_failed_record(
                            &transfers,
                            tid,
                            &local_dir,
                            &rdir,
                            TransferDirection::Upload,
                            true,
                            &via,
                            format!("打开文件通道失败: {e}"),
                        );
                        cancel_flags.lock().unwrap().remove(&tid);
                        repaint();
                        continue;
                    }

                    let (r, w) = conn.as_mut().unwrap();
                    let repaint_cb = || repaint();
                    let target_base = match resolve_remote_base_dir(r, w, &rdir, &remote_roots).await {
                        Ok(b) => b,
                        Err(e) => {
                            conn = None;
                            push_failed_record(
                                &transfers,
                                tid,
                                &local_dir,
                                &rdir,
                                TransferDirection::Upload,
                                true,
                                &via,
                                format!("解析远程目标目录失败: {e}"),
                            );
                            cancel_flags.lock().unwrap().remove(&tid);
                            repaint();
                            continue;
                        }
                    };

                    match run_upload_dir_with_caps(
                        r,
                        w,
                        &mut peer_supports_create_dir,
                        tid,
                        &local_dir,
                        &target_base,
                        &via,
                        &transfers,
                        &cancel,
                        &repaint_cb,
                    )
                    .await
                    {
                        Ok((rec, stream_tainted)) => {
                            let need_refresh =
                                rec.completed_files > 0 || rec.state == TransferState::Done;
                            if rec.state == TransferState::Cancelled || stream_tainted {
                                conn = None;
                            }
                            if need_refresh
                                && ensure_conn(&mut conn, &mode, &selected_relay, &ctrl_out_tx)
                                    .await
                                    .is_ok()
                            {
                                if let Some((r2, w2)) = conn.as_mut() {
                                    let cur = remote_dir.lock().unwrap().clone();
                                    if !cur.trim().is_empty() {
                                        match fetch_remote_dir(r2, w2, &cur).await {
                                            Ok((p, entries, err)) => {
                                                *remote_dir.lock().unwrap() = p;
                                                *remote_entries.lock().unwrap() = entries;
                                                *remote_error.lock().unwrap() = err;
                                            }
                                            Err(_) => conn = None,
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            conn = None;
                            update_record_state(&transfers, tid, TransferState::Failed(e.to_string()));
                        }
                    }
                    cancel_flags.lock().unwrap().remove(&tid);
                    repaint();
                }
                FileCommand::DownloadFile {
                    remote_path,
                    local_dir,
                } => {
                    let via = active_via_label.lock().unwrap().clone();
                    let tid = Uuid::new_v4();
                    let cancel = Arc::new(AtomicBool::new(false));
                    cancel_flags.lock().unwrap().insert(tid, Arc::clone(&cancel));

                    if let Err(e) = ensure_conn(&mut conn, &mode, &selected_relay, &ctrl_out_tx).await {
                        push_failed_record(
                            &transfers,
                            tid,
                            &local_dir,
                            &remote_path,
                            TransferDirection::Download,
                            false,
                            &via,
                            format!("打开文件通道失败: {e}"),
                        );
                        cancel_flags.lock().unwrap().remove(&tid);
                        repaint();
                        continue;
                    }

                    let (r, w) = conn.as_mut().unwrap();
                    let repaint_cb = || repaint();
                    match run_download_over_stream(
                        r,
                        w,
                        tid,
                        &remote_path,
                        &local_dir,
                        &via,
                        &transfers,
                        &cancel,
                        &repaint_cb,
                    )
                    .await
                    {
                        Ok(rec) => {
                            if rec.state == TransferState::Cancelled {
                                conn = None;
                            } else if rec.state == TransferState::Done {
                                local_refresh_seq.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(e) => {
                            conn = None;
                            update_record_state(&transfers, tid, TransferState::Failed(e.to_string()));
                        }
                    }
                    cancel_flags.lock().unwrap().remove(&tid);
                    repaint();
                }
                FileCommand::DownloadDir {
                    remote_dir: rdir,
                    local_dir,
                } => {
                    let via = active_via_label.lock().unwrap().clone();
                    let tid = Uuid::new_v4();
                    let cancel = Arc::new(AtomicBool::new(false));
                    cancel_flags.lock().unwrap().insert(tid, Arc::clone(&cancel));

                    if let Err(e) = ensure_conn(&mut conn, &mode, &selected_relay, &ctrl_out_tx).await {
                        push_failed_record(
                            &transfers,
                            tid,
                            &local_dir,
                            &rdir,
                            TransferDirection::Download,
                            true,
                            &via,
                            format!("打开文件通道失败: {e}"),
                        );
                        cancel_flags.lock().unwrap().remove(&tid);
                        repaint();
                        continue;
                    }

                    let mode_c = mode.clone();
                    let relay_c = selected_relay.clone();
                    let ctrl_c = ctrl_out_tx.clone();
                    let repaint_cb = || repaint();
                    match run_download_dir_with_reconnect(
                        &mut conn,
                        || {
                            let mode_i = mode_c.clone();
                            let relay_i = relay_c.clone();
                            let ctrl_i = ctrl_c.clone();
                            async move { open_split_file_tunnel(&mode_i, &relay_i, &ctrl_i).await }
                        },
                        &mut peer_supports_tree_scan,
                        tid,
                        &rdir,
                        &local_dir,
                        &via,
                        &transfers,
                        &cancel,
                        &repaint_cb,
                    )
                    .await
                    {
                        Ok((rec, stream_tainted)) => {
                            if rec.state == TransferState::Cancelled || stream_tainted {
                                conn = None;
                            }
                            if rec.completed_files > 0 || rec.state == TransferState::Done {
                                local_refresh_seq.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Err(e) => {
                            conn = None;
                            update_record_state(&transfers, tid, TransferState::Failed(e.to_string()));
                        }
                    }
                    cancel_flags.lock().unwrap().remove(&tid);
                    repaint();
                }
            }
        }
    });

    handle
}

/// Cancel-safe reader over `NoiseReader`: a dedicated background task owns
/// `NoiseReader::recv_msg()` so timing out or aborting channel waits never drops
/// partial TCP frames or desynchronizes Noise nonces (AGENTS.md #7).
pub struct SafeFileReader {
    rx: mpsc::UnboundedReceiver<Result<FileMsg>>,
    task: JoinHandle<()>,
}

impl Drop for SafeFileReader {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SafeFileReader {
    pub fn spawn<R: AsyncRead + Unpin + Send + 'static>(mut reader: NoiseReader<R>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            loop {
                match reader.recv_msg().await {
                    Ok(raw) => {
                        let parsed =
                            bincode::deserialize::<FileMsg>(&raw).map_err(anyhow::Error::from);
                        let is_err = parsed.is_err();
                        if tx.send(parsed).is_err() || is_err {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e.into()));
                        break;
                    }
                }
            }
        });
        Self { rx, task }
    }

    pub async fn recv(&mut self) -> Result<FileMsg> {
        match self.rx.recv().await {
            Some(res) => res,
            None => anyhow::bail!("文件通道读协程已退出"),
        }
    }

    pub async fn recv_timeout(&mut self, dur: Duration) -> Result<Option<FileMsg>> {
        match tokio::time::timeout(dur, self.rx.recv()).await {
            Ok(Some(res)) => Ok(Some(res?)),
            Ok(None) => anyhow::bail!("文件通道读协程已退出"),
            Err(_) => Ok(None),
        }
    }
}

/// Transitions a transfer record to `Cancelled` only while still active or queued.
pub fn apply_cancel_command(transfers: &Arc<Mutex<Vec<TransferRecord>>>, tid: Uuid) -> bool {
    let mut guard = transfers.lock().unwrap();
    if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == tid) {
        if matches!(r.state, TransferState::Queued | TransferState::Active) {
            r.state = TransferState::Cancelled;
            return true;
        }
    }
    false
}

enum TimeoutRecv {
    Msg(FileMsg),
    TimedOut,
    Cancelled,
}

async fn recv_with_timeout_and_cancel(
    reader: &mut SafeFileReader,
    timeout_dur: Duration,
    cancel: &AtomicBool,
) -> Result<TimeoutRecv> {
    let deadline = Instant::now() + timeout_dur;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(TimeoutRecv::Cancelled);
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Ok(TimeoutRecv::TimedOut);
        }
        let step = rem.min(Duration::from_millis(100));
        if let Some(msg) = reader.recv_timeout(step).await? {
            return Ok(TimeoutRecv::Msg(msg));
        }
    }
}

pub enum CreateDirOutcome {
    Created,
    PeerRejected(String),
    TimedOut,
    Cancelled,
}

async fn open_split_file_tunnel(
    mode: &FileTransportMode,
    selected_relay: &Option<RelayNodeConfig>,
    ctrl_out_tx: &mpsc::Sender<ControlMsg>,
) -> Result<(SafeFileReader, NoiseWriter<WriteHalf<TcpStream>>)> {
    let ns = open_file_tunnel(mode, selected_relay, ctrl_out_tx).await?;
    let (r, w, _) = ns.into_split();
    Ok((SafeFileReader::spawn(r), w))
}

async fn ensure_conn(
    conn: &mut Option<(SafeFileReader, NoiseWriter<WriteHalf<TcpStream>>)>,
    mode: &FileTransportMode,
    selected_relay: &Option<RelayNodeConfig>,
    ctrl_out_tx: &mpsc::Sender<ControlMsg>,
) -> Result<()> {
    if conn.is_none() {
        *conn = Some(open_split_file_tunnel(mode, selected_relay, ctrl_out_tx).await?);
    }
    Ok(())
}

async fn fetch_remote_dir<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    path: &str,
) -> Result<(String, Vec<FileEntry>, Option<String>)> {
    let req = FileMsg::ListDirReq {
        path: path.to_string(),
    };
    writer.send_msg(&bincode::serialize(&req)?).await?;
    match reader.recv().await? {
        FileMsg::ListDirResp {
            path: p,
            entries,
            error,
        } => Ok((p, entries, error)),
        other => anyhow::bail!("意外的文件目录响应: {other:?}"),
    }
}

async fn resolve_remote_base_dir<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    remote_dir: &str,
    remote_roots: &Arc<Mutex<Vec<FileEntry>>>,
) -> Result<String> {
    let trimmed = remote_dir.trim();
    if !trimmed.is_empty() {
        return Ok(trimmed.to_string());
    }
    if let Some(found) = pick_default_root_dir(&remote_roots.lock().unwrap()) {
        return Ok(found);
    }
    let (_, entries, error) = fetch_remote_dir(reader, writer, "").await?;
    if error.is_none() {
        *remote_roots.lock().unwrap() = entries.clone();
        if let Some(found) = pick_default_root_dir(&entries) {
            return Ok(found);
        }
    }
    Ok(r"C:\Users\Public\Desktop".to_string())
}

pub async fn send_create_remote_dir_checked<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    target_path: &str,
    timeout_dur: Duration,
    cancel: &AtomicBool,
) -> Result<CreateDirOutcome> {
    let req = FileMsg::CreateDirReq {
        path: target_path.to_string(),
    };
    writer.send_msg(&bincode::serialize(&req)?).await?;
    match recv_with_timeout_and_cancel(reader, timeout_dur, cancel).await? {
        TimeoutRecv::TimedOut => Ok(CreateDirOutcome::TimedOut),
        TimeoutRecv::Cancelled => Ok(CreateDirOutcome::Cancelled),
        TimeoutRecv::Msg(FileMsg::CreateDirResp { ok, error, .. }) => {
            if ok {
                Ok(CreateDirOutcome::Created)
            } else {
                Ok(CreateDirOutcome::PeerRejected(
                    error.unwrap_or_else(|| "远程创建目录失败".into()),
                ))
            }
        }
        TimeoutRecv::Msg(other) => anyhow::bail!("意外的创建目录响应: {other:?}"),
    }
}

#[cfg(test)]
pub async fn send_create_remote_dir<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    target_path: &str,
    timeout_dur: Duration,
) -> Result<()> {
    let cancel = AtomicBool::new(false);
    match send_create_remote_dir_checked(reader, writer, target_path, timeout_dur, &cancel).await? {
        CreateDirOutcome::Created => Ok(()),
        CreateDirOutcome::PeerRejected(err) => anyhow::bail!("{err}"),
        CreateDirOutcome::TimedOut => {
            anyhow::bail!("远程端响应超时（可能被控端版本较旧，请升级被控端）")
        }
        CreateDirOutcome::Cancelled => anyhow::bail!("已取消"),
    }
}

fn compute_via_label(mode: &FileTransportMode, selected: &Option<RelayNodeConfig>) -> String {
    match mode {
        FileTransportMode::Direct { direct_addr, .. } => format!("直连 ({direct_addr})"),
        FileTransportMode::Relay { fallback_relay, .. } => {
            let n = selected.as_ref().unwrap_or(fallback_relay);
            format!("{} [{}]", n.name, n.addr)
        }
    }
}

async fn open_file_tunnel(
    mode: &FileTransportMode,
    selected_relay: &Option<RelayNodeConfig>,
    ctrl_out_tx: &mpsc::Sender<ControlMsg>,
) -> Result<NoiseStream<TcpStream>> {
    let transfer_session_id = Uuid::new_v4();
    match mode {
        FileTransportMode::Relay {
            bundle,
            revoked_ids,
            peer_device_id,
            fallback_relay,
        } => {
            let node = selected_relay.as_ref().unwrap_or(fallback_relay);
            ctrl_out_tx
                .send(ControlMsg::OpenFileChannel {
                    transfer_session_id,
                    relay_addr: Some(node.addr.clone()),
                })
                .await
                .context("控制通道已关闭")?;

            let tcp = connect_and_auth_relay(
                &node.addr,
                &bundle.identity,
                ConnectionPurpose::PairTunnel {
                    session_id: transfer_session_id,
                    channel: ChannelKind::File,
                    peer_device_id: *peer_device_id,
                },
            )
            .await?;

            Ok(NoiseStream::handshake_initiator(
                tcp,
                &bundle.root_pubkey,
                &bundle.identity,
                revoked_ids,
            )
            .await?)
        }
        FileTransportMode::Direct {
            bundle,
            revoked_ids,
            direct_addr,
        } => {
            ctrl_out_tx
                .send(ControlMsg::OpenFileChannel {
                    transfer_session_id,
                    relay_addr: None,
                })
                .await
                .context("控制通道已关闭")?;

            let tcp =
                connect_direct_channel(direct_addr, transfer_session_id, ChannelKind::File).await?;
            Ok(NoiseStream::handshake_initiator(
                tcp,
                &bundle.root_pubkey,
                &bundle.identity,
                revoked_ids,
            )
            .await?)
        }
    }
}

enum SingleTransferOutcome {
    Done {
        saved_path: String,
        total_size: u64,
        resumed: bool,
        newly_transferred: u64,
    },
    Cancelled,
    FileError(String),
}

async fn upload_single_file_raw<W, FInit, FProg>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    transfer_id: Uuid,
    local_path: &Path,
    remote_dir: &str,
    cancel: &Arc<AtomicBool>,
    mut on_init: FInit,
    mut on_progress: FProg,
) -> Result<SingleTransferOutcome>
where
    W: AsyncWrite + Unpin,
    FInit: FnMut(u64, u64, &str, bool),
    FProg: FnMut(u64, u64),
{
    let file_name = local_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file.bin".into());
    let meta = match tokio::fs::metadata(local_path).await {
        Ok(m) => m,
        Err(e) => return Ok(SingleTransferOutcome::FileError(format!("无法读取文件: {e}"))),
    };
    if !meta.is_file() {
        return Ok(SingleTransferOutcome::FileError(format!(
            "只支持传输普通文件: {}",
            local_path.display()
        )));
    }
    let total_size = meta.len();

    let lp_clone = local_path.to_path_buf();
    let file_sha256 = match tokio::task::spawn_blocking(move || compute_file_sha256(&lp_clone)).await? {
        Ok(sha) => sha,
        Err(e) => return Ok(SingleTransferOutcome::FileError(e.to_string())),
    };

    let init = FileMsg::UploadInit {
        transfer_id,
        remote_dir: remote_dir.to_string(),
        file_name,
        total_size,
        file_sha256,
    };
    writer.send_msg(&bincode::serialize(&init)?).await?;

    let ack = reader.recv().await?;
    let (resume_offset, already_complete, saved_path) = match ack {
        FileMsg::UploadAck {
            resume_offset,
            already_complete,
            saved_path,
            error,
            ..
        } => {
            if let Some(err) = error {
                return Ok(SingleTransferOutcome::FileError(err));
            }
            (resume_offset, already_complete, saved_path)
        }
        other => anyhow::bail!("expected UploadAck, got {other:?}"),
    };

    if already_complete {
        on_init(total_size, total_size, &saved_path, true);
        return Ok(SingleTransferOutcome::Done {
            saved_path,
            total_size,
            resumed: true,
            newly_transferred: 0,
        });
    }

    on_init(total_size, resume_offset, &saved_path, false);

    let mut file = tokio::fs::File::open(local_path).await?;
    file.seek(SeekFrom::Start(resume_offset)).await?;

    let mut offset = resume_offset;
    let mut sent_since_start = 0u64;
    let mut buf = vec![0u8; FILE_CHUNK_SIZE];

    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = writer
                .send_msg(&bincode::serialize(&FileMsg::CancelTransfer { transfer_id })?)
                .await;
            return Ok(SingleTransferOutcome::Cancelled);
        }
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let chunk_data = buf[..n].to_vec();
        let chunk_sha256 = compute_bytes_sha256(&chunk_data);
        let msg = FileMsg::FileChunk {
            transfer_id,
            offset,
            chunk_sha256,
            data: chunk_data,
        };
        writer.send_msg(&bincode::serialize(&msg)?).await?;

        offset += n as u64;
        sent_since_start += n as u64;
        on_progress(offset, sent_since_start);
    }

    writer
        .send_msg(&bincode::serialize(&FileMsg::UploadComplete { transfer_id })?)
        .await?;

    let res = reader.recv().await?;
    match res {
        FileMsg::TransferResult {
            ok,
            saved_path,
            error,
            ..
        } => {
            if !ok {
                return Ok(SingleTransferOutcome::FileError(
                    error.unwrap_or_else(|| "未知上传错误".into()),
                ));
            }
            Ok(SingleTransferOutcome::Done {
                saved_path,
                total_size,
                resumed: resume_offset > 0,
                newly_transferred: sent_since_start,
            })
        }
        other => anyhow::bail!("expected TransferResult, got {other:?}"),
    }
}

// 参照同文件 recv_with_timeout_and_cancel 3s 控制请求超时的模式；下载前置需计算远端文件 SHA-256，
// 设 30s 以避免大文件校验误超时，等待期间每 100ms 响应取消标志。
const DOWNLOAD_META_TIMEOUT: Duration = Duration::from_secs(30);

async fn download_single_file_raw<W, FMeta, FProg>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    transfer_id: Uuid,
    remote_path: &str,
    local_dir: &Path,
    cancel: &Arc<AtomicBool>,
    on_meta: FMeta,
    on_progress: FProg,
) -> Result<SingleTransferOutcome>
where
    W: AsyncWrite + Unpin,
    FMeta: FnMut(u64, u64),
    FProg: FnMut(u64, u64, u64),
{
    download_single_file_raw_with_timeout(
        reader,
        writer,
        transfer_id,
        remote_path,
        local_dir,
        cancel,
        DOWNLOAD_META_TIMEOUT,
        on_meta,
        on_progress,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn download_single_file_raw_with_timeout<W, FMeta, FProg>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    transfer_id: Uuid,
    remote_path: &str,
    local_dir: &Path,
    cancel: &Arc<AtomicBool>,
    meta_timeout: Duration,
    mut on_meta: FMeta,
    mut on_progress: FProg,
) -> Result<SingleTransferOutcome>
where
    W: AsyncWrite + Unpin,
    FMeta: FnMut(u64, u64),
    FProg: FnMut(u64, u64, u64),
{
    std::fs::create_dir_all(local_dir)?;
    let remote_name = Path::new(remote_path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download.bin".into());

    let local_final = local_dir.join(&remote_name);
    let (part_path, meta_path) = part_and_meta_paths(&local_final);
    let mut initial_resume = 0u64;
    if part_path.exists() && meta_path.exists() {
        if let Ok(part_meta) = std::fs::metadata(&part_path) {
            initial_resume = part_meta.len();
        }
    }

    let req = FileMsg::DownloadReq {
        transfer_id,
        remote_path: remote_path.to_string(),
        resume_offset: initial_resume,
    };
    writer.send_msg(&bincode::serialize(&req)?).await?;

    let meta_msg = match recv_with_timeout_and_cancel(reader, meta_timeout, cancel).await? {
        TimeoutRecv::Msg(msg) => msg,
        TimeoutRecv::Cancelled => {
            let _ = writer
                .send_msg(&bincode::serialize(&FileMsg::CancelTransfer { transfer_id })?)
                .await;
            return Ok(SingleTransferOutcome::Cancelled);
        }
        TimeoutRecv::TimedOut => {
            let _ = writer
                .send_msg(&bincode::serialize(&FileMsg::CancelTransfer { transfer_id })?)
                .await;
            anyhow::bail!("等待远程文件信息超时");
        }
    };
    let (total_size, expected_sha256, valid_offset) = match meta_msg {
        FileMsg::DownloadMeta {
            transfer_id: msg_tid,
            total_size,
            file_sha256,
            resume_offset,
            error,
            ..
        } => {
            anyhow::ensure!(msg_tid == transfer_id, "DownloadMeta transfer_id 不匹配");
            if let Some(err) = error {
                return Ok(SingleTransferOutcome::FileError(err));
            }
            (total_size, file_sha256, resume_offset)
        }
        FileMsg::TransferResult {
            transfer_id: msg_tid,
            ok: false,
            error,
            ..
        } if msg_tid == transfer_id => {
            return Ok(SingleTransferOutcome::FileError(
                error.unwrap_or_else(|| "远程文件下载失败".into()),
            ));
        }
        other => anyhow::bail!("expected DownloadMeta, got {other:?}"),
    };

    // Validate local resume meta matches remote SHA-256; if not, restart cleanly from 0
    let mut actual_resume = 0u64;
    if valid_offset > 0 && part_path.exists() && meta_path.exists() {
        if let Ok(bytes) = std::fs::read(&meta_path) {
            if let Ok(rm) = serde_json::from_slice::<ResumeMeta>(&bytes) {
                if rm.total_size == total_size && rm.file_sha256 == expected_sha256 {
                    actual_resume = valid_offset;
                }
            }
        }
    }

    if actual_resume == 0 && valid_offset > 0 {
        // Remote started streaming from valid_offset: abort this stream so caller drops stale chunks.
        let _ = writer
            .send_msg(&bincode::serialize(&FileMsg::CancelTransfer { transfer_id })?)
            .await;
        anyhow::bail!("本地断点元数据不匹配，请重试以从头下载");
    }

    let mut out_file = if actual_resume > 0 {
        tokio::fs::OpenOptions::new()
            .write(true)
            .open(&part_path)
            .await?
    } else {
        let rm = ResumeMeta {
            total_size,
            file_sha256: expected_sha256,
        };
        std::fs::write(&meta_path, serde_json::to_vec(&rm)?)?;
        tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&part_path)
            .await?
    };
    out_file.seek(SeekFrom::Start(actual_resume)).await?;

    on_meta(total_size, actual_resume);

    let mut received_since_start = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = writer
                .send_msg(&bincode::serialize(&FileMsg::CancelTransfer { transfer_id })?)
                .await;
            return Ok(SingleTransferOutcome::Cancelled);
        }

        let Some(msg) = reader.recv_timeout(Duration::from_millis(200)).await? else {
            continue;
        };
        match msg {
            FileMsg::FileChunk {
                offset,
                chunk_sha256,
                data,
                ..
            } => {
                anyhow::ensure!(
                    compute_bytes_sha256(&data) == chunk_sha256,
                    "下载分片 SHA-256 校验失败"
                );
                out_file.seek(SeekFrom::Start(offset)).await?;
                out_file.write_all(&data).await?;
                let current_offset = offset + data.len() as u64;
                received_since_start += data.len() as u64;
                on_progress(current_offset, total_size, received_since_start);
            }
            FileMsg::DownloadComplete { .. } => {
                break;
            }
            FileMsg::TransferResult {
                transfer_id: msg_tid,
                ok: false,
                error,
                ..
            } if msg_tid == transfer_id => {
                let _ = out_file.flush().await;
                drop(out_file);
                return Ok(SingleTransferOutcome::FileError(
                    error.unwrap_or_else(|| "远程文件读取失败".into()),
                ));
            }
            other => anyhow::bail!("unexpected download msg: {other:?}"),
        }
    }

    out_file.flush().await?;
    drop(out_file);

    let part_clone = part_path.clone();
    let actual_sha = tokio::task::spawn_blocking(move || compute_file_sha256(&part_clone)).await??;
    anyhow::ensure!(actual_sha == expected_sha256, "下载文件完整 SHA-256 校验失败");

    if local_final.exists() {
        let _ = std::fs::remove_file(&local_final);
    }
    std::fs::rename(&part_path, &local_final)?;
    let _ = std::fs::remove_file(&meta_path);

    Ok(SingleTransferOutcome::Done {
        saved_path: local_final.to_string_lossy().into_owned(),
        total_size,
        resumed: actual_resume > 0,
        newly_transferred: received_since_start,
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn run_upload_over_stream<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    transfer_id: Uuid,
    local_path: &Path,
    remote_dir: &str,
    via_label: &str,
    transfers: &Arc<Mutex<Vec<TransferRecord>>>,
    cancel: &Arc<AtomicBool>,
    repaint: &(dyn Fn() + Send + Sync),
) -> Result<TransferRecord> {
    let file_name = local_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file.bin".into());
    let meta = tokio::fs::metadata(local_path).await?;
    anyhow::ensure!(meta.is_file(), "只支持传输普通文件: {}", local_path.display());
    let total_size = meta.len();

    upsert_record(
        transfers,
        TransferRecord {
            transfer_id,
            file_name,
            local_path: local_path.to_string_lossy().into_owned(),
            remote_path: remote_dir.to_string(),
            direction: TransferDirection::Upload,
            is_dir: false,
            total_files: 1,
            completed_files: 0,
            current_file: None,
            failed_files: 0,
            total_bytes: total_size,
            transferred_bytes: 0,
            speed_mbps: 0.0,
            via_label: via_label.to_string(),
            resumed: false,
            sha256_verified: false,
            state: TransferState::Queued,
        },
    );
    repaint();

    let start_time = Instant::now();
    let mut last_ui_tick = Instant::now();

    let outcome = upload_single_file_raw(
        reader,
        writer,
        transfer_id,
        local_path,
        remote_dir,
        cancel,
        |total, resume_offset, saved_path, already_complete| {
            let mut guard = transfers.lock().unwrap();
            if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == transfer_id) {
                r.remote_path = saved_path.to_string();
                r.total_bytes = total;
                r.transferred_bytes = resume_offset;
                r.resumed = resume_offset > 0 || already_complete;
                if !already_complete {
                    r.state = TransferState::Active;
                }
            }
            drop(guard);
            repaint();
        },
        |offset, sent_since_start| {
            if last_ui_tick.elapsed().as_millis() >= 100 || offset == total_size {
                let secs = start_time.elapsed().as_secs_f32().max(0.001);
                let mbps = (sent_since_start as f32 * 8.0) / (secs * 1_000_000.0);
                update_record_progress(transfers, transfer_id, offset, mbps);
                repaint();
                last_ui_tick = Instant::now();
            }
        },
    )
    .await?;

    match outcome {
        SingleTransferOutcome::Done {
            saved_path,
            total_size,
            resumed,
            ..
        } => {
            let mut guard = transfers.lock().unwrap();
            let rec = guard
                .iter_mut()
                .find(|r| r.transfer_id == transfer_id)
                .unwrap();
            rec.remote_path = saved_path;
            rec.transferred_bytes = total_size;
            rec.completed_files = 1;
            rec.resumed = resumed;
            rec.sha256_verified = true;
            rec.state = TransferState::Done;
            let out = rec.clone();
            drop(guard);
            repaint();
            Ok(out)
        }
        SingleTransferOutcome::Cancelled => {
            update_record_state(transfers, transfer_id, TransferState::Cancelled);
            repaint();
            Ok(get_record(transfers, transfer_id).unwrap())
        }
        SingleTransferOutcome::FileError(err) => {
            anyhow::bail!("{err}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_download_over_stream<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    transfer_id: Uuid,
    remote_path: &str,
    local_dir: &Path,
    via_label: &str,
    transfers: &Arc<Mutex<Vec<TransferRecord>>>,
    cancel: &Arc<AtomicBool>,
    repaint: &(dyn Fn() + Send + Sync),
) -> Result<TransferRecord> {
    run_download_over_stream_with_meta_timeout_impl(
        reader,
        writer,
        transfer_id,
        remote_path,
        local_dir,
        via_label,
        transfers,
        cancel,
        DOWNLOAD_META_TIMEOUT,
        repaint,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_download_over_stream_with_meta_timeout<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    transfer_id: Uuid,
    remote_path: &str,
    local_dir: &Path,
    via_label: &str,
    transfers: &Arc<Mutex<Vec<TransferRecord>>>,
    cancel: &Arc<AtomicBool>,
    meta_timeout: Duration,
    repaint: &(dyn Fn() + Send + Sync),
) -> Result<TransferRecord> {
    run_download_over_stream_with_meta_timeout_impl(
        reader,
        writer,
        transfer_id,
        remote_path,
        local_dir,
        via_label,
        transfers,
        cancel,
        meta_timeout,
        repaint,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_download_over_stream_with_meta_timeout_impl<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    transfer_id: Uuid,
    remote_path: &str,
    local_dir: &Path,
    via_label: &str,
    transfers: &Arc<Mutex<Vec<TransferRecord>>>,
    cancel: &Arc<AtomicBool>,
    meta_timeout: Duration,
    repaint: &(dyn Fn() + Send + Sync),
) -> Result<TransferRecord> {
    let remote_name = Path::new(remote_path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download.bin".into());
    let local_final = local_dir.join(&remote_name);
    let (part_path, meta_path) = part_and_meta_paths(&local_final);
    let initial_resume = if part_path.exists() && meta_path.exists() {
        std::fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };

    upsert_record(
        transfers,
        TransferRecord {
            transfer_id,
            file_name: remote_name,
            local_path: local_final.to_string_lossy().into_owned(),
            remote_path: remote_path.to_string(),
            direction: TransferDirection::Download,
            is_dir: false,
            total_files: 1,
            completed_files: 0,
            current_file: None,
            failed_files: 0,
            total_bytes: 0,
            transferred_bytes: initial_resume,
            speed_mbps: 0.0,
            via_label: via_label.to_string(),
            resumed: initial_resume > 0,
            sha256_verified: false,
            state: TransferState::Queued,
        },
    );
    repaint();

    let start_time = Instant::now();
    let mut last_ui_tick = Instant::now();

    let outcome = match download_single_file_raw_with_timeout(
        reader,
        writer,
        transfer_id,
        remote_path,
        local_dir,
        cancel,
        meta_timeout,
        |total, actual_resume| {
            let mut guard = transfers.lock().unwrap();
            if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == transfer_id) {
                r.total_bytes = total;
                r.transferred_bytes = actual_resume;
                r.resumed = actual_resume > 0;
                r.state = TransferState::Active;
            }
            drop(guard);
            repaint();
        },
        |current_offset, total_expected, received_since_start| {
            if last_ui_tick.elapsed().as_millis() >= 100 || current_offset == total_expected {
                let secs = start_time.elapsed().as_secs_f32().max(0.001);
                let mbps = (received_since_start as f32 * 8.0) / (secs * 1_000_000.0);
                update_record_progress(transfers, transfer_id, current_offset, mbps);
                repaint();
                last_ui_tick = Instant::now();
            }
        },
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(e) => {
            update_record_state(transfers, transfer_id, TransferState::Failed(e.to_string()));
            repaint();
            return Err(e);
        }
    };

    match outcome {
        SingleTransferOutcome::Done {
            total_size,
            resumed,
            ..
        } => {
            let mut guard = transfers.lock().unwrap();
            let rec = guard
                .iter_mut()
                .find(|r| r.transfer_id == transfer_id)
                .unwrap();
            rec.total_bytes = total_size;
            rec.transferred_bytes = total_size;
            rec.completed_files = 1;
            rec.resumed = resumed;
            rec.sha256_verified = true;
            rec.state = TransferState::Done;
            let out = rec.clone();
            drop(guard);
            repaint();
            Ok(out)
        }
        SingleTransferOutcome::Cancelled => {
            update_record_state(transfers, transfer_id, TransferState::Cancelled);
            repaint();
            Ok(get_record(transfers, transfer_id).unwrap())
        }
        SingleTransferOutcome::FileError(err) => {
            update_record_state(transfers, transfer_id, TransferState::Failed(err.clone()));
            repaint();
            anyhow::bail!("{err}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_upload_dir_with_caps<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    peer_supports_create_dir: &mut Option<bool>,
    transfer_id: Uuid,
    local_dir: &Path,
    remote_base_dir: &str,
    via_label: &str,
    transfers: &Arc<Mutex<Vec<TransferRecord>>>,
    cancel: &Arc<AtomicBool>,
    repaint: &(dyn Fn() + Send + Sync),
) -> Result<(TransferRecord, bool)> {
    let dir_name = local_dir
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| local_dir.to_string_lossy().into_owned());

    upsert_record(
        transfers,
        TransferRecord {
            transfer_id,
            file_name: dir_name.clone(),
            local_path: local_dir.to_string_lossy().into_owned(),
            remote_path: remote_base_dir.to_string(),
            direction: TransferDirection::Upload,
            is_dir: true,
            total_files: 0,
            completed_files: 0,
            current_file: Some("正在扫描本地文件夹…".into()),
            failed_files: 0,
            total_bytes: 0,
            transferred_bytes: 0,
            speed_mbps: 0.0,
            via_label: via_label.to_string(),
            resumed: false,
            sha256_verified: false,
            state: TransferState::Queued,
        },
    );
    repaint();

    let scan_path = local_dir.to_path_buf();
    let tree = tokio::task::spawn_blocking(move || scan_local_dir_tree(&scan_path)).await??;
    let target_root = join_win_path(remote_base_dir, &tree.root_name)?;

    {
        let mut guard = transfers.lock().unwrap();
        if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == transfer_id) {
            r.file_name = tree.root_name.clone();
            r.remote_path = target_root.clone();
            r.total_files = tree.files.len();
            r.total_bytes = tree.total_bytes;
            r.state = TransferState::Active;
            r.current_file = None;
        }
    }
    repaint();

    if cancel.load(Ordering::Relaxed) {
        update_record_state(transfers, transfer_id, TransferState::Cancelled);
        repaint();
        return Ok((get_record(transfers, transfer_id).unwrap(), false));
    }

    let mut failed_files = 0usize;
    let mut first_error: Option<String> = None;

    let start_time = Instant::now();
    let mut last_ui_tick = Instant::now();
    let mut completed_bytes = 0u64;
    let mut newly_sent_total = 0u64;
    let mut completed_files = 0usize;
    let mut any_resumed = false;

    // Upload normal files FIRST so an older host ignoring CreateDirReq cannot taint
    // the stream before all normal files have landed safely on disk.
    for f in &tree.files {
        if cancel.load(Ordering::Relaxed) {
            update_record_state(transfers, transfer_id, TransferState::Cancelled);
            repaint();
            return Ok((get_record(transfers, transfer_id).unwrap(), false));
        }

        let rel_display = if f.rel_dir.is_empty() {
            f.file_name.clone()
        } else {
            format!("{}\\{}", f.rel_dir, f.file_name)
        };
        {
            let mut guard = transfers.lock().unwrap();
            if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == transfer_id) {
                r.current_file = Some(rel_display);
            }
        }
        repaint();

        let dest_dir = join_win_path(&target_root, &f.rel_dir)?;
        let sub_tid = Uuid::new_v4();
        let file_base_bytes = completed_bytes;
        let newly_base = newly_sent_total;

        let outcome = upload_single_file_raw(
            reader,
            writer,
            sub_tid,
            &f.abs_path,
            &dest_dir,
            cancel,
            |_, resume_offset, _, already_complete| {
                if resume_offset > 0 || already_complete {
                    any_resumed = true;
                }
            },
            |file_offset, sent_this_file| {
                if last_ui_tick.elapsed().as_millis() >= 100 {
                    let total_prog = (file_base_bytes + file_offset).min(tree.total_bytes);
                    let secs = start_time.elapsed().as_secs_f32().max(0.001);
                    let mbps = ((newly_base + sent_this_file) as f32 * 8.0) / (secs * 1_000_000.0);
                    let mut guard = transfers.lock().unwrap();
                    if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == transfer_id) {
                        r.transferred_bytes = total_prog;
                        r.speed_mbps = mbps;
                    }
                    drop(guard);
                    repaint();
                    last_ui_tick = Instant::now();
                }
            },
        )
        .await?;

        match outcome {
            SingleTransferOutcome::Done {
                total_size,
                resumed,
                newly_transferred,
                ..
            } => {
                completed_files += 1;
                completed_bytes = completed_bytes.saturating_add(total_size);
                newly_sent_total = newly_sent_total.saturating_add(newly_transferred);
                if resumed {
                    any_resumed = true;
                }
                let secs = start_time.elapsed().as_secs_f32().max(0.001);
                let mbps = (newly_sent_total as f32 * 8.0) / (secs * 1_000_000.0);
                let mut guard = transfers.lock().unwrap();
                if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == transfer_id) {
                    r.completed_files = completed_files;
                    r.transferred_bytes = completed_bytes.min(tree.total_bytes);
                    r.speed_mbps = mbps;
                    r.resumed = any_resumed;
                }
                drop(guard);
                repaint();
            }
            SingleTransferOutcome::Cancelled => {
                update_record_state(transfers, transfer_id, TransferState::Cancelled);
                repaint();
                return Ok((get_record(transfers, transfer_id).unwrap(), true));
            }
            SingleTransferOutcome::FileError(err) => {
                failed_files += 1;
                if first_error.is_none() {
                    first_error = Some(err);
                }
                completed_bytes = completed_bytes.saturating_add(f.size);
            }
        }
    }

    // Create empty directories AFTER normal files have been transferred.
    let dirs_to_create: Vec<String> = if tree.files.is_empty() && tree.empty_dirs.is_empty() {
        vec![String::new()]
    } else {
        tree.empty_dirs.clone()
    };

    let mut stream_tainted = false;
    if !dirs_to_create.is_empty() {
        if *peer_supports_create_dir == Some(false) {
            if tree.files.is_empty() {
                anyhow::bail!("被控端版本较旧，不支持创建空文件夹，请升级被控端");
            }
            failed_files += dirs_to_create.len();
            if first_error.is_none() {
                first_error = Some("被控端版本较旧，不支持创建空文件夹（普通文件已完成）".into());
            }
        } else {
            for (idx, rel_dir) in dirs_to_create.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    update_record_state(transfers, transfer_id, TransferState::Cancelled);
                    repaint();
                    return Ok((get_record(transfers, transfer_id).unwrap(), stream_tainted));
                }
                let display_dir = if rel_dir.is_empty() {
                    tree.root_name.clone()
                } else {
                    rel_dir.clone()
                };
                {
                    let mut guard = transfers.lock().unwrap();
                    if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == transfer_id) {
                        r.current_file = Some(format!("创建空目录: {display_dir}"));
                    }
                }
                repaint();

                let remote_dir_path = join_win_path(&target_root, rel_dir)?;
                match send_create_remote_dir_checked(
                    reader,
                    writer,
                    &remote_dir_path,
                    Duration::from_secs(3),
                    cancel,
                )
                .await?
                {
                    CreateDirOutcome::Created => {
                        *peer_supports_create_dir = Some(true);
                    }
                    CreateDirOutcome::PeerRejected(msg) => {
                        *peer_supports_create_dir = Some(true);
                        if tree.files.is_empty() {
                            anyhow::bail!("{msg}");
                        }
                        failed_files += 1;
                        if first_error.is_none() {
                            first_error = Some(msg);
                        }
                    }
                    CreateDirOutcome::TimedOut => {
                        *peer_supports_create_dir = Some(false);
                        stream_tainted = true;
                        if tree.files.is_empty() {
                            anyhow::bail!("远程端响应超时（可能被控端版本较旧，请升级被控端）");
                        }
                        failed_files += dirs_to_create.len() - idx;
                        if first_error.is_none() {
                            first_error =
                                Some("远程端响应超时，不支持创建空文件夹（普通文件已完成）".into());
                        }
                        break;
                    }
                    CreateDirOutcome::Cancelled => {
                        update_record_state(transfers, transfer_id, TransferState::Cancelled);
                        repaint();
                        return Ok((get_record(transfers, transfer_id).unwrap(), true));
                    }
                }
            }
        }
    }

    let mut guard = transfers.lock().unwrap();
    let rec = guard
        .iter_mut()
        .find(|r| r.transfer_id == transfer_id)
        .unwrap();
    rec.current_file = None;
    rec.completed_files = completed_files;
    rec.failed_files = failed_files;
    rec.resumed = any_resumed;
    if failed_files == 0 {
        rec.transferred_bytes = tree.total_bytes;
        rec.sha256_verified = true;
        rec.state = TransferState::Done;
    } else {
        let err_detail = first_error.unwrap_or_else(|| "部分文件传输失败".into());
        rec.state = TransferState::Failed(format!(
            "完成 {}/{}，失败 {} 项：{err_detail}",
            completed_files, tree.files.len(), failed_files
        ));
    }
    let out = rec.clone();
    drop(guard);
    repaint();
    Ok((out, stream_tainted))
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub async fn run_upload_dir_over_stream<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    transfer_id: Uuid,
    local_dir: &Path,
    remote_base_dir: &str,
    via_label: &str,
    transfers: &Arc<Mutex<Vec<TransferRecord>>>,
    cancel: &Arc<AtomicBool>,
    repaint: &(dyn Fn() + Send + Sync),
) -> Result<TransferRecord> {
    let mut cap = None;
    let (rec, _) = run_upload_dir_with_caps(
        reader,
        writer,
        &mut cap,
        transfer_id,
        local_dir,
        remote_base_dir,
        via_label,
        transfers,
        cancel,
        repaint,
    )
    .await?;
    Ok(rec)
}

#[derive(Clone)]
struct RemoteFileItem {
    remote_path: String,
    rel_dir: String,
    name: String,
    size: u64,
}

fn is_valid_rel_segment(seg: &str) -> bool {
    let s = seg.trim();
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains('\\')
        && !s.contains('/')
        && !s.contains(':')
        && !s.chars().any(|c| c.is_control())
}

fn sanitize_rel_dir(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(String::new());
    }
    let mut parts = Vec::new();
    for seg in trimmed.split(['\\', '/']) {
        let seg_t = seg.trim();
        if seg_t.is_empty() {
            continue;
        }
        if !is_valid_rel_segment(seg_t) {
            return None;
        }
        parts.push(seg_t);
    }
    Some(parts.join("\\"))
}

fn is_compat_junction_error(abs_dir: &str, err: &str) -> bool {
    let leaf = abs_dir
        .trim()
        .trim_end_matches(['\\', '/'])
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    const COMPAT_JUNCTIONS: &[&str] = &[
        "my music",
        "my pictures",
        "my videos",
        "application data",
        "cookies",
        "local settings",
        "nethood",
        "printhood",
        "recent",
        "sendto",
        "start menu",
        "templates",
    ];
    if !COMPAT_JUNCTIONS.contains(&leaf.as_str()) {
        return false;
    }
    let lower = err.to_ascii_lowercase();
    err.contains("拒绝访问") || lower.contains("access is denied") || lower.contains("os error 5")
}

enum ScanFastOutcome {
    Ready {
        dirs_to_create: Vec<String>,
        files: Vec<RemoteFileItem>,
        total_bytes: u64,
    },
    /// The tree does not fit into one message; the tunnel stays clean.
    TooLarge,
    TimedOut,
    Cancelled,
}

async fn scan_remote_tree_fast<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    trimmed_remote: &str,
    timeout_dur: Duration,
    cancel: &AtomicBool,
) -> Result<ScanFastOutcome> {
    let req = FileMsg::ScanDirTreeReq {
        path: trimmed_remote.to_string(),
    };
    writer.send_msg(&bincode::serialize(&req)?).await?;
    match recv_with_timeout_and_cancel(reader, timeout_dur, cancel).await? {
        TimeoutRecv::TimedOut => Ok(ScanFastOutcome::TimedOut),
        TimeoutRecv::Cancelled => Ok(ScanFastOutcome::Cancelled),
        TimeoutRecv::Msg(FileMsg::ScanDirTreeResp {
            files,
            empty_dirs,
            error,
            ..
        }) => {
            if let Some(err) = error {
                if err == DIR_TREE_TOO_LARGE {
                    return Ok(ScanFastOutcome::TooLarge);
                }
                anyhow::bail!("{err}");
            }
            let mut dirs_to_create = Vec::new();
            for d in empty_dirs {
                if let Some(clean) = sanitize_rel_dir(&d) {
                    if !clean.is_empty() {
                        dirs_to_create.push(clean);
                    }
                }
            }
            let mut sanitized_files = Vec::new();
            let mut total_bytes = 0u64;
            for f in files {
                let Some(rel_dir) = sanitize_rel_dir(&f.rel_dir) else {
                    continue;
                };
                let name = f.file_name.trim().to_string();
                if !is_valid_rel_segment(&name) {
                    continue;
                }
                if !rel_dir.is_empty() {
                    dirs_to_create.push(rel_dir.clone());
                }
                total_bytes = total_bytes.saturating_add(f.size);
                sanitized_files.push(RemoteFileItem {
                    remote_path: f.path,
                    rel_dir,
                    name,
                    size: f.size,
                });
            }
            Ok(ScanFastOutcome::Ready {
                dirs_to_create,
                files: sanitized_files,
                total_bytes,
            })
        }
        TimeoutRecv::Msg(other) => anyhow::bail!("意外的目录树扫描响应: {other:?}"),
    }
}

async fn scan_remote_tree_bfs<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    trimmed_remote: &str,
    cancel: &AtomicBool,
) -> Result<Option<(Vec<String>, Vec<RemoteFileItem>, u64, usize, Option<String>)>> {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back((trimmed_remote.to_string(), String::new(), 0usize));
    visited.insert(trimmed_remote.to_lowercase());

    let mut dirs_to_create = Vec::new();
    let mut files_to_download = Vec::new();
    let mut total_bytes = 0u64;
    let mut scan_failed_dirs = 0usize;
    let mut first_error: Option<String> = None;

    while let Some((abs_dir, rel_dir, depth)) = queue.pop_front() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        anyhow::ensure!(
            depth <= MAX_TRANSFER_DIR_DEPTH,
            "远程目录层级超过最大深度({MAX_TRANSFER_DIR_DEPTH}层): {abs_dir}"
        );

        let (_p, entries, error) = fetch_remote_dir(reader, writer, &abs_dir).await?;
        if let Some(err) = error {
            if depth == 0 {
                anyhow::bail!("{err}");
            }
            if is_compat_junction_error(&abs_dir, &err) {
                continue;
            }
            scan_failed_dirs += 1;
            if first_error.is_none() {
                first_error = Some(err);
            }
            continue;
        }
        dirs_to_create.push(rel_dir.clone());

        for entry in entries {
            let name = entry.name.trim();
            if !is_valid_rel_segment(name) {
                continue;
            }
            if entry.is_dir {
                let child_key = entry.path.trim().to_lowercase();
                if visited.insert(child_key) {
                    let child_rel = if rel_dir.is_empty() {
                        name.to_string()
                    } else {
                        format!("{rel_dir}\\{name}")
                    };
                    queue.push_back((entry.path, child_rel, depth + 1));
                }
            } else {
                total_bytes = total_bytes.saturating_add(entry.size);
                files_to_download.push(RemoteFileItem {
                    remote_path: entry.path,
                    rel_dir: rel_dir.clone(),
                    name: name.to_string(),
                    size: entry.size,
                });
            }
        }
    }

    Ok(Some((
        dirs_to_create,
        files_to_download,
        total_bytes,
        scan_failed_dirs,
        first_error,
    )))
}

#[allow(clippy::too_many_arguments)]
async fn download_scanned_items<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    transfer_id: Uuid,
    local_target_root: &Path,
    dirs_to_create: &[String],
    files_to_download: &[RemoteFileItem],
    total_bytes: u64,
    scan_failed_dirs: usize,
    mut first_error: Option<String>,
    transfers: &Arc<Mutex<Vec<TransferRecord>>>,
    cancel: &Arc<AtomicBool>,
    repaint: &(dyn Fn() + Send + Sync),
) -> Result<(TransferRecord, bool)> {
    std::fs::create_dir_all(local_target_root)?;
    for rel_dir in dirs_to_create {
        if !rel_dir.is_empty() {
            let mut p = local_target_root.to_path_buf();
            for seg in rel_dir.split('\\') {
                if !seg.is_empty() {
                    p.push(seg);
                }
            }
            std::fs::create_dir_all(&p)?;
        }
    }

    {
        let mut guard = transfers.lock().unwrap();
        if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == transfer_id) {
            r.total_files = files_to_download.len();
            r.total_bytes = total_bytes;
            r.state = TransferState::Active;
            r.current_file = None;
        }
    }
    repaint();

    let start_time = Instant::now();
    let mut last_ui_tick = Instant::now();
    let mut completed_bytes = 0u64;
    let mut newly_recv_total = 0u64;
    let mut completed_files = 0usize;
    let mut failed_files = scan_failed_dirs;
    let mut any_resumed = false;

    for f in files_to_download {
        if cancel.load(Ordering::Relaxed) {
            update_record_state(transfers, transfer_id, TransferState::Cancelled);
            repaint();
            return Ok((get_record(transfers, transfer_id).unwrap(), false));
        }

        let rel_display = if f.rel_dir.is_empty() {
            f.name.clone()
        } else {
            format!("{}\\{}", f.rel_dir, f.name)
        };
        {
            let mut guard = transfers.lock().unwrap();
            if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == transfer_id) {
                r.current_file = Some(rel_display);
            }
        }
        repaint();

        let mut dest_dir = local_target_root.to_path_buf();
        for seg in f.rel_dir.split('\\') {
            if !seg.is_empty() {
                dest_dir.push(seg);
            }
        }

        let sub_tid = Uuid::new_v4();
        let file_base_bytes = completed_bytes;
        let newly_base = newly_recv_total;

        let outcome = download_single_file_raw(
            reader,
            writer,
            sub_tid,
            &f.remote_path,
            &dest_dir,
            cancel,
            |_, actual_resume| {
                if actual_resume > 0 {
                    any_resumed = true;
                }
            },
            |file_offset, _total, recv_this_file| {
                if last_ui_tick.elapsed().as_millis() >= 100 {
                    let total_prog = (file_base_bytes + file_offset).min(total_bytes);
                    let secs = start_time.elapsed().as_secs_f32().max(0.001);
                    let mbps = ((newly_base + recv_this_file) as f32 * 8.0) / (secs * 1_000_000.0);
                    let mut guard = transfers.lock().unwrap();
                    if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == transfer_id) {
                        r.transferred_bytes = total_prog;
                        r.speed_mbps = mbps;
                    }
                    drop(guard);
                    repaint();
                    last_ui_tick = Instant::now();
                }
            },
        )
        .await?;

        match outcome {
            SingleTransferOutcome::Done {
                total_size,
                resumed,
                newly_transferred,
                ..
            } => {
                completed_files += 1;
                completed_bytes = completed_bytes.saturating_add(total_size);
                newly_recv_total = newly_recv_total.saturating_add(newly_transferred);
                if resumed {
                    any_resumed = true;
                }
                let secs = start_time.elapsed().as_secs_f32().max(0.001);
                let mbps = (newly_recv_total as f32 * 8.0) / (secs * 1_000_000.0);
                let mut guard = transfers.lock().unwrap();
                if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == transfer_id) {
                    r.completed_files = completed_files;
                    r.transferred_bytes = completed_bytes.min(total_bytes);
                    r.speed_mbps = mbps;
                    r.resumed = any_resumed;
                }
                drop(guard);
                repaint();
            }
            SingleTransferOutcome::Cancelled => {
                update_record_state(transfers, transfer_id, TransferState::Cancelled);
                repaint();
                return Ok((get_record(transfers, transfer_id).unwrap(), true));
            }
            SingleTransferOutcome::FileError(err) => {
                failed_files += 1;
                if first_error.is_none() {
                    first_error = Some(err);
                }
                completed_bytes = completed_bytes.saturating_add(f.size);
            }
        }
    }

    let mut guard = transfers.lock().unwrap();
    let rec = guard
        .iter_mut()
        .find(|r| r.transfer_id == transfer_id)
        .unwrap();
    rec.current_file = None;
    rec.completed_files = completed_files;
    rec.failed_files = failed_files;
    rec.resumed = any_resumed;
    if failed_files == 0 {
        rec.transferred_bytes = total_bytes;
        rec.sha256_verified = true;
        rec.state = TransferState::Done;
    } else {
        let err_detail = first_error.unwrap_or_else(|| "部分文件传输失败".into());
        rec.state = TransferState::Failed(format!(
            "完成 {}/{}，失败 {} 项：{err_detail}",
            completed_files,
            files_to_download.len(),
            failed_files
        ));
    }
    let out = rec.clone();
    drop(guard);
    repaint();
    Ok((out, false))
}

#[allow(clippy::too_many_arguments)]
pub async fn run_download_dir_with_reconnect<W, FReconn, Fut>(
    conn: &mut Option<(SafeFileReader, NoiseWriter<W>)>,
    mut reconnect: FReconn,
    peer_supports_tree_scan: &mut Option<bool>,
    transfer_id: Uuid,
    remote_dir: &str,
    local_base_dir: &Path,
    via_label: &str,
    transfers: &Arc<Mutex<Vec<TransferRecord>>>,
    cancel: &Arc<AtomicBool>,
    repaint: &(dyn Fn() + Send + Sync),
) -> Result<(TransferRecord, bool)>
where
    W: AsyncWrite + Unpin,
    FReconn: FnMut() -> Fut,
    Fut: Future<Output = Result<(SafeFileReader, NoiseWriter<W>)>>,
{
    let trimmed_remote = remote_dir.trim().trim_end_matches(['\\', '/']);
    anyhow::ensure!(
        !trimmed_remote.is_empty() && !is_windows_drive_root(remote_dir),
        "不支持直接将磁盘根目录作为文件夹下载: {remote_dir}"
    );
    let folder_name = Path::new(trimmed_remote)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.trim().is_empty())
        .context("无法解析远程文件夹名称")?;
    let local_target_root = local_base_dir.join(&folder_name);

    upsert_record(
        transfers,
        TransferRecord {
            transfer_id,
            file_name: folder_name,
            local_path: local_target_root.to_string_lossy().into_owned(),
            remote_path: remote_dir.to_string(),
            direction: TransferDirection::Download,
            is_dir: true,
            total_files: 0,
            completed_files: 0,
            current_file: Some("正在扫描远程文件夹…".into()),
            failed_files: 0,
            total_bytes: 0,
            transferred_bytes: 0,
            speed_mbps: 0.0,
            via_label: via_label.to_string(),
            resumed: false,
            sha256_verified: false,
            state: TransferState::Queued,
        },
    );
    repaint();

    if cancel.load(Ordering::Relaxed) {
        update_record_state(transfers, transfer_id, TransferState::Cancelled);
        repaint();
        return Ok((get_record(transfers, transfer_id).unwrap(), false));
    }

    if conn.is_none() {
        *conn = Some(reconnect().await?);
    }

    let mut dirs_to_create = Vec::new();
    let mut files_to_download = Vec::new();
    let mut total_bytes = 0u64;
    let mut scan_failed_dirs = 0usize;
    let mut first_error: Option<String> = None;
    let mut need_bfs = *peer_supports_tree_scan == Some(false);

    if !need_bfs {
        let (r, w) = conn.as_mut().unwrap();
        match scan_remote_tree_fast(r, w, trimmed_remote, Duration::from_secs(3), cancel).await? {
            ScanFastOutcome::Ready {
                dirs_to_create: dirs,
                files,
                total_bytes: total,
            } => {
                *peer_supports_tree_scan = Some(true);
                dirs_to_create = dirs;
                files_to_download = files;
                total_bytes = total;
            }
            ScanFastOutcome::TooLarge => {
                *peer_supports_tree_scan = Some(true);
                need_bfs = true;
            }
            ScanFastOutcome::TimedOut => {
                *peer_supports_tree_scan = Some(false);
                // Destroy the tainted tunnel before opening a clean tunnel for BFS fallback.
                *conn = None;
                *conn = Some(reconnect().await?);
                need_bfs = true;
            }
            ScanFastOutcome::Cancelled => {
                update_record_state(transfers, transfer_id, TransferState::Cancelled);
                repaint();
                return Ok((get_record(transfers, transfer_id).unwrap(), true));
            }
        }
    }

    if need_bfs {
        let (r, w) = conn.as_mut().unwrap();
        match scan_remote_tree_bfs(r, w, trimmed_remote, cancel).await? {
            Some((dirs, files, total, failed_dirs, err)) => {
                dirs_to_create = dirs;
                files_to_download = files;
                total_bytes = total;
                scan_failed_dirs = failed_dirs;
                first_error = err;
            }
            None => {
                update_record_state(transfers, transfer_id, TransferState::Cancelled);
                repaint();
                return Ok((get_record(transfers, transfer_id).unwrap(), false));
            }
        }
    }

    let (r, w) = conn.as_mut().unwrap();
    download_scanned_items(
        r,
        w,
        transfer_id,
        &local_target_root,
        &dirs_to_create,
        &files_to_download,
        total_bytes,
        scan_failed_dirs,
        first_error,
        transfers,
        cancel,
        repaint,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub async fn run_download_dir_over_stream<W: AsyncWrite + Unpin>(
    reader: &mut SafeFileReader,
    writer: &mut NoiseWriter<W>,
    transfer_id: Uuid,
    remote_dir: &str,
    local_base_dir: &Path,
    via_label: &str,
    transfers: &Arc<Mutex<Vec<TransferRecord>>>,
    cancel: &Arc<AtomicBool>,
    repaint: &(dyn Fn() + Send + Sync),
) -> Result<TransferRecord> {
    let trimmed_remote = remote_dir.trim().trim_end_matches(['\\', '/']);
    anyhow::ensure!(
        !trimmed_remote.is_empty() && !is_windows_drive_root(remote_dir),
        "不支持直接将磁盘根目录作为文件夹下载: {remote_dir}"
    );
    let folder_name = Path::new(trimmed_remote)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.trim().is_empty())
        .context("无法解析远程文件夹名称")?;
    let local_target_root = local_base_dir.join(&folder_name);

    upsert_record(
        transfers,
        TransferRecord {
            transfer_id,
            file_name: folder_name,
            local_path: local_target_root.to_string_lossy().into_owned(),
            remote_path: remote_dir.to_string(),
            direction: TransferDirection::Download,
            is_dir: true,
            total_files: 0,
            completed_files: 0,
            current_file: Some("正在扫描远程文件夹…".into()),
            failed_files: 0,
            total_bytes: 0,
            transferred_bytes: 0,
            speed_mbps: 0.0,
            via_label: via_label.to_string(),
            resumed: false,
            sha256_verified: false,
            state: TransferState::Queued,
        },
    );
    repaint();

    match scan_remote_tree_fast(reader, writer, trimmed_remote, Duration::from_secs(3), cancel)
        .await?
    {
        ScanFastOutcome::Ready {
            dirs_to_create,
            files,
            total_bytes,
        } => {
            let (rec, _) = download_scanned_items(
                reader,
                writer,
                transfer_id,
                &local_target_root,
                &dirs_to_create,
                &files,
                total_bytes,
                0,
                None,
                transfers,
                cancel,
                repaint,
            )
            .await?;
            Ok(rec)
        }
        ScanFastOutcome::TooLarge => anyhow::bail!(DIR_TREE_TOO_LARGE),
        ScanFastOutcome::TimedOut => {
            anyhow::bail!("远程目录扫描超时（请通过可重连通道回退兼容模式）")
        }
        ScanFastOutcome::Cancelled => {
            update_record_state(transfers, transfer_id, TransferState::Cancelled);
            repaint();
            Ok(get_record(transfers, transfer_id).unwrap())
        }
    }
}

fn upsert_record(list: &Arc<Mutex<Vec<TransferRecord>>>, rec: TransferRecord) {
    let mut guard = list.lock().unwrap();
    if let Some(pos) = guard.iter().position(|r| r.transfer_id == rec.transfer_id) {
        guard[pos] = rec;
    } else {
        guard.insert(0, rec);
    }
}

fn get_record(list: &Arc<Mutex<Vec<TransferRecord>>>, id: Uuid) -> Option<TransferRecord> {
    list.lock()
        .unwrap()
        .iter()
        .find(|r| r.transfer_id == id)
        .cloned()
}

fn update_record_progress(
    list: &Arc<Mutex<Vec<TransferRecord>>>,
    id: Uuid,
    bytes: u64,
    mbps: f32,
) {
    let mut guard = list.lock().unwrap();
    if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == id) {
        r.transferred_bytes = bytes;
        r.speed_mbps = mbps;
    }
}

fn update_record_state(list: &Arc<Mutex<Vec<TransferRecord>>>, id: Uuid, state: TransferState) {
    let mut guard = list.lock().unwrap();
    if let Some(r) = guard.iter_mut().find(|r| r.transfer_id == id) {
        r.state = state;
    }
}

fn push_failed_record(
    list: &Arc<Mutex<Vec<TransferRecord>>>,
    tid: Uuid,
    local_path: &Path,
    remote_path: &str,
    direction: TransferDirection,
    is_dir: bool,
    via_label: &str,
    err: String,
) {
    let file_name = local_path
        .file_name()
        .or_else(|| Path::new(remote_path).file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    upsert_record(
        list,
        TransferRecord {
            transfer_id: tid,
            file_name,
            local_path: local_path.to_string_lossy().into_owned(),
            remote_path: remote_path.to_string(),
            direction,
            is_dir,
            total_files: if is_dir { 0 } else { 1 },
            completed_files: 0,
            current_file: None,
            failed_files: 0,
            total_bytes: 0,
            transferred_bytes: 0,
            speed_mbps: 0.0,
            via_label: via_label.to_string(),
            resumed: false,
            sha256_verified: false,
            state: TransferState::Failed(err),
        },
    );
}
