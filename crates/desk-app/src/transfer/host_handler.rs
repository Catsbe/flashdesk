use crate::transfer::{
    compute_bytes_sha256, compute_file_sha256, default_receive_dir, list_local_dir,
    part_and_meta_paths, scan_local_dir_tree_limited, ResumeMeta,
};
use anyhow::Result;
use protocol::framing::MAX_FRAME_LEN;
use protocol::noise::{NoiseStream, NoiseWriter};
use protocol::transfer::{FileEntry, FileMsg, RemoteTreeFile, FILE_CHUNK_SIZE};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, SeekFrom};
use tokio::sync::Mutex;
use uuid::Uuid;

struct ActiveUpload {
    final_path: PathBuf,
    part_path: PathBuf,
    meta_path: PathBuf,
    file: tokio::fs::File,
    expected_sha256: [u8; 32],
}

pub async fn run_host_file_session<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    stream: NoiseStream<S>,
) -> Result<()> {
    run_host_file_session_with_options(stream, false, false, MAX_FRAME_LEN).await
}

/// Host whose listings must fit into `max_msg_len` instead of the real 16 MiB.
#[cfg(test)]
pub async fn run_host_file_session_with_msg_limit<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    stream: NoiseStream<S>,
    max_msg_len: usize,
) -> Result<()> {
    run_host_file_session_with_options(stream, false, false, max_msg_len).await
}

#[cfg(test)]
pub async fn run_host_file_session_legacy<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    stream: NoiseStream<S>,
    ignore_create_dir: bool,
    ignore_scan_tree: bool,
) -> Result<()> {
    run_host_file_session_with_options(stream, ignore_create_dir, ignore_scan_tree, MAX_FRAME_LEN)
        .await
}

async fn run_host_file_session_with_options<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    stream: NoiseStream<S>,
    ignore_create_dir: bool,
    ignore_scan_tree: bool,
    max_msg_len: usize,
) -> Result<()> {
    let (mut reader, writer, peer_cert) = stream.into_split();
    tracing::info!("host file channel started for '{}'", peer_cert.device_name);

    let writer = Arc::new(Mutex::new(writer));
    let active_cancels: Arc<Mutex<HashMap<Uuid, Arc<AtomicBool>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mut uploads: HashMap<Uuid, ActiveUpload> = HashMap::new();

    while let Ok(raw) = reader.recv_msg().await {
        let Ok(msg) = bincode::deserialize::<FileMsg>(&raw) else {
            continue;
        };

        match msg {
            FileMsg::ListDirReq { path } => {
                let p_clone = path.clone();
                let res = tokio::task::spawn_blocking(move || list_local_dir(&p_clone)).await;
                let resp = match res {
                    Ok(Ok(entries)) => list_dir_resp(path, entries, max_msg_len),
                    Ok(Err(e)) => FileMsg::ListDirResp {
                        path,
                        entries: Vec::new(),
                        error: Some(e.to_string()),
                    },
                    Err(e) => FileMsg::ListDirResp {
                        path,
                        entries: Vec::new(),
                        error: Some(e.to_string()),
                    },
                };
                if send_file_msg(&writer, &resp).await.is_err() {
                    break;
                }
            }
            FileMsg::UploadInit {
                transfer_id,
                remote_dir,
                file_name,
                total_size,
                file_sha256,
            } => {
                let ack = handle_upload_init(
                    transfer_id,
                    &remote_dir,
                    &file_name,
                    total_size,
                    file_sha256,
                    &mut uploads,
                )
                .await;
                if send_file_msg(&writer, &ack).await.is_err() {
                    break;
                }
            }
            FileMsg::FileChunk {
                transfer_id,
                offset,
                chunk_sha256,
                data,
            } => {
                if compute_bytes_sha256(&data) != chunk_sha256 {
                    uploads.remove(&transfer_id);
                    let _ = send_file_msg(
                        &writer,
                        &FileMsg::TransferResult {
                            transfer_id,
                            ok: false,
                            saved_path: String::new(),
                            error: Some("数据块 SHA-256 校验失败".into()),
                        },
                    )
                    .await;
                    continue;
                }
                if let Some(up) = uploads.get_mut(&transfer_id) {
                    if let Err(e) = async {
                        up.file.seek(SeekFrom::Start(offset)).await?;
                        up.file.write_all(&data).await?;
                        Ok::<_, std::io::Error>(())
                    }
                    .await
                    {
                        uploads.remove(&transfer_id);
                        let _ = send_file_msg(
                            &writer,
                            &FileMsg::TransferResult {
                                transfer_id,
                                ok: false,
                                saved_path: String::new(),
                                error: Some(format!("写入磁盘失败: {e}")),
                            },
                        )
                        .await;
                    }
                }
            }
            FileMsg::UploadComplete { transfer_id } => {
                let res_msg = handle_upload_complete(transfer_id, &mut uploads).await;
                if send_file_msg(&writer, &res_msg).await.is_err() {
                    break;
                }
            }
            FileMsg::DownloadReq {
                transfer_id,
                remote_path,
                resume_offset,
            } => {
                let cancel = Arc::new(AtomicBool::new(false));
                active_cancels
                    .lock()
                    .await
                    .insert(transfer_id, Arc::clone(&cancel));
                let w_clone = Arc::clone(&writer);
                let cancels_clone = Arc::clone(&active_cancels);
                tokio::spawn(async move {
                    let remote_path_buf = PathBuf::from(remote_path);
                    if let Err(e) = stream_download_to_peer(
                        w_clone,
                        transfer_id,
                        remote_path_buf.clone(),
                        resume_offset,
                        cancel,
                    )
                    .await
                    {
                        tracing::warn!(
                            "host download failed (transfer_id={}, path={}): {e}",
                            transfer_id,
                            remote_path_buf.display()
                        );
                    }
                    cancels_clone.lock().await.remove(&transfer_id);
                });
            }
            FileMsg::CancelTransfer { transfer_id } => {
                uploads.remove(&transfer_id);
                if let Some(flag) = active_cancels.lock().await.remove(&transfer_id) {
                    flag.store(true, Ordering::Relaxed);
                }
            }
            FileMsg::CreateDirReq { path } => {
                if ignore_create_dir {
                    continue;
                }
                let trimmed = path.trim().to_string();
                let resp = if trimmed.is_empty() {
                    FileMsg::CreateDirResp {
                        path,
                        ok: false,
                        error: Some("目录路径不能为空".into()),
                    }
                } else {
                    let p_clone = trimmed.clone();
                    match tokio::task::spawn_blocking(move || {
                        crate::transfer::with_user_impersonation_if_needed(
                            Path::new(&p_clone),
                            || Ok(std::fs::create_dir_all(Path::new(&p_clone))),
                        )
                        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
                    })
                    .await
                    {
                        Ok(Ok(())) => FileMsg::CreateDirResp {
                            path: trimmed,
                            ok: true,
                            error: None,
                        },
                        Ok(Err(e)) => FileMsg::CreateDirResp {
                            path: trimmed,
                            ok: false,
                            error: Some(format!("创建目录失败: {e}")),
                        },
                        Err(e) => FileMsg::CreateDirResp {
                            path: trimmed,
                            ok: false,
                            error: Some(format!("创建目录任务异常: {e}")),
                        },
                    }
                };
                if send_file_msg(&writer, &resp).await.is_err() {
                    break;
                }
            }
            FileMsg::ScanDirTreeReq { path } => {
                if ignore_scan_tree {
                    continue;
                }
                let p_clone = path.clone();
                let entry_budget = max_msg_len.saturating_sub(TREE_RESP_FIXED_BYTES + path.len());
                let resp = match tokio::task::spawn_blocking(move || {
                    scan_local_dir_tree_limited(Path::new(p_clone.trim()), entry_budget)
                })
                .await
                {
                    Ok(Ok(tree)) => FileMsg::ScanDirTreeResp {
                        path,
                        files: tree
                            .files
                            .into_iter()
                            .map(|f| RemoteTreeFile {
                                path: f.abs_path.to_string_lossy().into_owned(),
                                rel_dir: f.rel_dir,
                                file_name: f.file_name,
                                size: f.size,
                            })
                            .collect(),
                        empty_dirs: tree.empty_dirs,
                        total_bytes: tree.total_bytes,
                        skipped_symlinks: tree.skipped_symlinks,
                        error: None,
                    },
                    Ok(Err(e)) => FileMsg::ScanDirTreeResp {
                        path,
                        files: Vec::new(),
                        empty_dirs: Vec::new(),
                        total_bytes: 0,
                        skipped_symlinks: 0,
                        error: Some(e.to_string()),
                    },
                    Err(e) => FileMsg::ScanDirTreeResp {
                        path,
                        files: Vec::new(),
                        empty_dirs: Vec::new(),
                        total_bytes: 0,
                        skipped_symlinks: 0,
                        error: Some(format!("扫描目录树任务异常: {e}")),
                    },
                };
                if send_file_msg(&writer, &resp).await.is_err() {
                    break;
                }
            }
            _ => {}
        }
    }

    tracing::info!("host file channel closed for '{}'", peer_cert.device_name);
    Ok(())
}

/// Upper bound for everything in a `ScanDirTreeResp` except its path, files and empty dirs.
const TREE_RESP_FIXED_BYTES: usize = 64;

/// A message above the frame limit cannot be sent: the attempt fails and ends the whole file
/// session. Answer an oversized folder with an error instead, which keeps the tunnel usable.
fn list_dir_resp(path: String, entries: Vec<FileEntry>, max_msg_len: usize) -> FileMsg {
    let count = entries.len();
    let resp = FileMsg::ListDirResp {
        path,
        entries,
        error: None,
    };
    if bincode::serialized_size(&resp).is_ok_and(|n| n <= max_msg_len as u64) {
        return resp;
    }
    let FileMsg::ListDirResp { path, .. } = resp else {
        unreachable!()
    };
    tracing::warn!("listing of '{path}' is too large to send ({count} entries)");
    FileMsg::ListDirResp {
        path,
        entries: Vec::new(),
        error: Some(format!("该目录直接包含 {count} 个条目，数量过多无法列出")),
    }
}

async fn send_file_msg<W: AsyncWrite + Unpin>(
    writer: &Arc<Mutex<NoiseWriter<W>>>,
    msg: &FileMsg,
) -> Result<()> {
    let bytes = bincode::serialize(msg)?;
    let mut guard = writer.lock().await;
    guard.send_msg(&bytes).await?;
    Ok(())
}

async fn handle_upload_init(
    transfer_id: Uuid,
    remote_dir: &str,
    file_name: &str,
    total_size: u64,
    file_sha256: [u8; 32],
    uploads: &mut HashMap<Uuid, ActiveUpload>,
) -> FileMsg {
    let safe_name = Path::new(file_name)
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| "uploaded_file.bin".into());

    let dir = if remote_dir.trim().is_empty() {
        tokio::task::spawn_blocking(default_receive_dir)
            .await
            .unwrap_or_else(|_| PathBuf::from("."))
    } else {
        PathBuf::from(remote_dir.trim())
    };

    let final_path = dir.join(safe_name);
    let saved_str = final_path.to_string_lossy().into_owned();
    let (part_path, meta_path) = part_and_meta_paths(&final_path);

    enum UploadPrepOutcome {
        EarlyAck(FileMsg),
        OpenFile {
            resume_offset: u64,
            file_res: std::io::Result<std::fs::File>,
        },
    }

    let prep_dir = dir.clone();
    let prep_final = final_path.clone();
    let prep_saved = saved_str.clone();
    let prep_part = part_path.clone();
    let prep_meta = meta_path.clone();
    let prep_sha = file_sha256.clone();

    let prep = tokio::task::spawn_blocking(move || {
        crate::transfer::with_user_impersonation_if_needed(&prep_dir, || {
            if let Err(e) = std::fs::create_dir_all(&prep_dir) {
                return Ok(UploadPrepOutcome::EarlyAck(FileMsg::UploadAck {
                    transfer_id,
                    resume_offset: 0,
                    already_complete: false,
                    saved_path: String::new(),
                    error: Some(format!("无法创建目标目录: {e}")),
                }));
            }

            if prep_final.exists() {
                if let Ok(meta) = std::fs::metadata(&prep_final) {
                    if meta.len() == total_size {
                        if let Ok(existing_sha) = compute_file_sha256(&prep_final) {
                            if existing_sha == prep_sha {
                                return Ok(UploadPrepOutcome::EarlyAck(FileMsg::UploadAck {
                                    transfer_id,
                                    resume_offset: total_size,
                                    already_complete: true,
                                    saved_path: prep_saved,
                                    error: None,
                                }));
                            }
                        }
                    }
                }
            }

            let mut resume_offset = 0u64;
            if prep_part.exists() && prep_meta.exists() {
                if let Ok(meta_bytes) = std::fs::read(&prep_meta) {
                    if let Ok(rm) = serde_json::from_slice::<ResumeMeta>(&meta_bytes) {
                        if rm.total_size == total_size && rm.file_sha256 == prep_sha {
                            if let Ok(part_meta) = std::fs::metadata(&prep_part) {
                                if part_meta.len() <= total_size {
                                    resume_offset = part_meta.len();
                                }
                            }
                        }
                    }
                }
            }

            let file_res = if resume_offset > 0 {
                std::fs::OpenOptions::new().write(true).open(&prep_part)
            } else {
                let rm = ResumeMeta {
                    total_size,
                    file_sha256: prep_sha,
                };
                if let Ok(json) = serde_json::to_vec(&rm) {
                    let _ = std::fs::write(&prep_meta, json);
                }
                std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&prep_part)
            };

            Ok(UploadPrepOutcome::OpenFile {
                resume_offset,
                file_res,
            })
        })
    })
    .await;

    let (resume_offset, file_res): (u64, std::io::Result<tokio::fs::File>) = match prep {
        Ok(Ok(UploadPrepOutcome::EarlyAck(ack))) => return ack,
        Ok(Ok(UploadPrepOutcome::OpenFile {
            resume_offset,
            file_res,
        })) => (resume_offset, file_res.map(tokio::fs::File::from_std)),
        Ok(Err(e)) => (0, Err(std::io::Error::other(e.to_string()))),
        Err(e) => (0, Err(std::io::Error::other(e.to_string()))),
    };

    match file_res {
        Ok(file) => {
            uploads.insert(
                transfer_id,
                ActiveUpload {
                    final_path,
                    part_path,
                    meta_path,
                    file,
                    expected_sha256: file_sha256,
                },
            );
            FileMsg::UploadAck {
                transfer_id,
                resume_offset,
                already_complete: false,
                saved_path: saved_str,
                error: None,
            }
        }
        Err(e) => FileMsg::UploadAck {
            transfer_id,
            resume_offset: 0,
            already_complete: false,
            saved_path: saved_str,
            error: Some(format!("打开临时文件失败: {e}")),
        },
    }
}

async fn handle_upload_complete(
    transfer_id: Uuid,
    uploads: &mut HashMap<Uuid, ActiveUpload>,
) -> FileMsg {
    let Some(mut up) = uploads.remove(&transfer_id) else {
        return FileMsg::TransferResult {
            transfer_id,
            ok: false,
            saved_path: String::new(),
            error: Some("上传会话不存在".into()),
        };
    };

    if let Err(e) = up.file.flush().await {
        return FileMsg::TransferResult {
            transfer_id,
            ok: false,
            saved_path: String::new(),
            error: Some(format!("刷新文件缓冲失败: {e}")),
        };
    }
    drop(up.file);

    let part_clone = up.part_path.clone();
    let sha_res = tokio::task::spawn_blocking(move || {
        crate::transfer::with_user_impersonation_if_needed(&part_clone, || {
            compute_file_sha256(&part_clone)
        })
    })
    .await;
    match sha_res {
        Ok(Ok(actual)) if actual == up.expected_sha256 => {
            let part_fin = up.part_path.clone();
            let final_fin = up.final_path.clone();
            let meta_fin = up.meta_path.clone();
            let fin_res = tokio::task::spawn_blocking(move || {
                crate::transfer::with_user_impersonation_if_needed(&final_fin, || {
                    if final_fin.exists() {
                        let _ = std::fs::remove_file(&final_fin);
                    }
                    std::fs::rename(&part_fin, &final_fin)
                        .map_err(|e| anyhow::anyhow!("重命名目标文件失败: {e}"))?;
                    let _ = std::fs::remove_file(&meta_fin);
                    if crate::transfer::is_running_as_local_system()
                        && crate::transfer::is_public_desktop_path(&final_fin)
                    {
                        if let Err(e) =
                            base_common::grant_interactive_user_file_modify(&final_fin)
                        {
                            tracing::warn!(
                                "设置公共桌面文件可修改/删除权限失败 {}: {e:#}",
                                final_fin.display()
                            );
                        }
                    }
                    Ok(())
                })
            })
            .await;
            match fin_res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    return FileMsg::TransferResult {
                        transfer_id,
                        ok: false,
                        saved_path: String::new(),
                        error: Some(e.to_string()),
                    };
                }
                Err(e) => {
                    return FileMsg::TransferResult {
                        transfer_id,
                        ok: false,
                        saved_path: String::new(),
                        error: Some(format!("完成文件落盘任务异常: {e}")),
                    };
                }
            }
            FileMsg::TransferResult {
                transfer_id,
                ok: true,
                saved_path: up.final_path.to_string_lossy().into_owned(),
                error: None,
            }
        }
        Ok(Ok(_)) => FileMsg::TransferResult {
            transfer_id,
            ok: false,
            saved_path: String::new(),
            error: Some("文件完整 SHA-256 校验失败".into()),
        },
        Ok(Err(e)) => FileMsg::TransferResult {
            transfer_id,
            ok: false,
            saved_path: String::new(),
            error: Some(format!("校验计算失败: {e}")),
        },
        Err(e) => FileMsg::TransferResult {
            transfer_id,
            ok: false,
            saved_path: String::new(),
            error: Some(e.to_string()),
        },
    }
}

async fn send_download_meta_error<W: AsyncWrite + Unpin>(
    writer: &Arc<Mutex<NoiseWriter<W>>>,
    transfer_id: Uuid,
    file_name: &str,
    err_msg: String,
) -> Result<()> {
    send_file_msg(
        writer,
        &FileMsg::DownloadMeta {
            transfer_id,
            file_name: file_name.to_string(),
            total_size: 0,
            file_sha256: [0u8; 32],
            resume_offset: 0,
            error: Some(err_msg),
        },
    )
    .await
}

async fn send_download_transfer_error<W: AsyncWrite + Unpin>(
    writer: &Arc<Mutex<NoiseWriter<W>>>,
    transfer_id: Uuid,
    err_msg: String,
) -> Result<()> {
    send_file_msg(
        writer,
        &FileMsg::TransferResult {
            transfer_id,
            ok: false,
            saved_path: String::new(),
            error: Some(err_msg),
        },
    )
    .await
}

async fn stream_download_body<W: AsyncWrite + Unpin, R: AsyncRead + Unpin>(
    writer: &Arc<Mutex<NoiseWriter<W>>>,
    transfer_id: Uuid,
    mut reader: R,
    start_offset: u64,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut offset = start_offset;
    let mut buf = vec![0u8; FILE_CHUNK_SIZE];

    while !cancel.load(Ordering::Relaxed) {
        let n = match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let msg = format!("读取文件失败: {e}");
                let _ = send_download_transfer_error(writer, transfer_id, msg.clone()).await;
                anyhow::bail!("{msg}");
            }
        };
        let chunk_data = buf[..n].to_vec();
        let chunk_sha256 = compute_bytes_sha256(&chunk_data);
        send_file_msg(
            writer,
            &FileMsg::FileChunk {
                transfer_id,
                offset,
                chunk_sha256,
                data: chunk_data,
            },
        )
        .await?;
        offset += n as u64;
    }

    if !cancel.load(Ordering::Relaxed) {
        send_file_msg(writer, &FileMsg::DownloadComplete { transfer_id }).await?;
    }

    Ok(())
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_download_after_meta_with_reader_for_test<
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
>(
    writer: Arc<Mutex<NoiseWriter<W>>>,
    transfer_id: Uuid,
    file_name: String,
    total_size: u64,
    file_sha256: [u8; 32],
    resume_offset: u64,
    reader: R,
    cancel: Arc<AtomicBool>,
) -> Result<()> {
    send_file_msg(
        &writer,
        &FileMsg::DownloadMeta {
            transfer_id,
            file_name,
            total_size,
            file_sha256,
            resume_offset,
            error: None,
        },
    )
    .await?;
    stream_download_body(&writer, transfer_id, reader, resume_offset, &cancel).await
}

async fn stream_download_to_peer<W: AsyncWrite + Unpin>(
    writer: Arc<Mutex<NoiseWriter<W>>>,
    transfer_id: Uuid,
    remote_path: PathBuf,
    resume_offset: u64,
    cancel: Arc<AtomicBool>,
) -> Result<()> {
    let file_name = remote_path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download.bin".into());

    let rp_meta = remote_path.clone();
    let meta = match tokio::task::spawn_blocking(move || {
        crate::transfer::with_user_impersonation_if_needed(&rp_meta, || {
            Ok(std::fs::metadata(&rp_meta))
        })
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
    {
        Ok(m) if m.is_file() => m,
        Ok(_) => {
            let msg = "目标不是普通文件".to_string();
            let _ = send_download_meta_error(&writer, transfer_id, &file_name, msg.clone()).await;
            anyhow::bail!("{msg}");
        }
        Err(e) => {
            let msg = format!("无法访问文件: {e}");
            let _ = send_download_meta_error(&writer, transfer_id, &file_name, msg.clone()).await;
            anyhow::bail!("{msg}");
        }
    };

    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }

    let total_size = meta.len();
    let rp_clone = remote_path.clone();
    let file_sha256 = match tokio::task::spawn_blocking(move || {
        crate::transfer::with_user_impersonation_if_needed(&rp_clone, || {
            compute_file_sha256(&rp_clone)
        })
    })
    .await
    {
            Ok(Ok(sha)) => sha,
            Ok(Err(e)) => {
                let msg = format!("读取文件校验失败: {e}");
                let _ =
                    send_download_meta_error(&writer, transfer_id, &file_name, msg.clone()).await;
                anyhow::bail!("{msg}");
            }
            Err(e) => {
                let msg = format!("计算文件校验任务异常: {e}");
                let _ =
                    send_download_meta_error(&writer, transfer_id, &file_name, msg.clone()).await;
                anyhow::bail!("{msg}");
            }
        };

    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }

    let valid_offset = resume_offset.min(total_size);

    send_file_msg(
        &writer,
        &FileMsg::DownloadMeta {
            transfer_id,
            file_name,
            total_size,
            file_sha256,
            resume_offset: valid_offset,
            error: None,
        },
    )
    .await?;

    let rp_open = remote_path.clone();
    let mut file = match tokio::task::spawn_blocking(move || {
        crate::transfer::with_user_impersonation_if_needed(&rp_open, || {
            Ok(std::fs::File::open(&rp_open).map(tokio::fs::File::from_std))
        })
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
    {
        Ok(f) => f,
        Err(e) => {
            let msg = format!("打开文件失败: {e}");
            let _ = send_download_transfer_error(&writer, transfer_id, msg.clone()).await;
            anyhow::bail!("{msg}");
        }
    };
    if let Err(e) = file.seek(SeekFrom::Start(valid_offset)).await {
        let msg = format!("定位文件偏移失败: {e}");
        let _ = send_download_transfer_error(&writer, transfer_id, msg.clone()).await;
        anyhow::bail!("{msg}");
    }

    stream_download_body(&writer, transfer_id, file, valid_offset, &cancel).await
}
