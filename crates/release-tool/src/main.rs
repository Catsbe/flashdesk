use anyhow::{Context, Result};
use base_common::setup_payload::{build_self_extracting_setup, SetupInputBinary};
use base_common::{replace_file_atomic, unix_now, BASE_VERSION};
use clap::{Parser, Subcommand};
use protocol::auth::{DeviceBundle, DeviceIdentity, RootKeypair};
use protocol::framing::{read_frame, write_frame};
use protocol::patch::{compress_full, create_delta_patch, decompress_full, MAX_UNCOMPRESSED_SIZE};
use protocol::relay::{
    ConnectionPurpose, RelayAuthRequest, RelayAuthResponse, RelayHello,
};
use protocol::update::{
    is_safe_artifact_name, sha256_bytes, sha256_file, DeltaPatchInfo, FullPackageInfo,
    PublishFileSpec, SignedUpdateManifest, UpdateClientMsg, UpdateManifest, UpdateServerMsg,
    MAX_UPDATE_ARTIFACT_SIZE,
};
use semver::Version;
use serde::Deserialize;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::TcpStream;
use uuid::Uuid;

const UPLOAD_CHUNK_SIZE: usize = 256 * 1024;
const DOWNLOAD_CHUNK_SIZE: u32 = 512 * 1024;
const MAX_HISTORY_DELTAS: usize = 5;
const EPHEMERAL_CERT_TTL_SECS: u64 = 600;
const DEFAULT_RELEASE_CONFIG_FILE: &str = "flashdesk-release.local.json";

#[derive(Parser)]
#[command(
    name = "flashdesk-release",
    about = "FlashDesk release packager, delta generator, signer, publisher & setup builder"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Compress core exe, compute FLDP delta patches against history, sign manifest with root.key
    Pack {
        #[arg(long)]
        core: PathBuf,
        #[arg(long)]
        version: String,
        #[arg(long)]
        min_base: Option<String>,
        #[arg(long, default_value = "")]
        notes: String,
        #[arg(long)]
        root_key: Option<PathBuf>,
        #[arg(long)]
        history_dir: Option<PathBuf>,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[arg(long)]
        release_config: Option<PathBuf>,
    },
    /// Pack, sign, and push release directly to relay server(s) via Root-verified UpdateChannel
    Publish {
        #[arg(long)]
        core: PathBuf,
        #[arg(long)]
        version: String,
        #[arg(long)]
        min_base: Option<String>,
        #[arg(long, default_value = "")]
        notes: String,
        #[arg(long)]
        root_key: Option<PathBuf>,
        #[arg(long)]
        history_dir: Option<PathBuf>,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        release_config: Option<PathBuf>,
        #[arg(long = "relay")]
        relays: Vec<String>,
        #[arg(long)]
        pack_only: bool,
        #[arg(long)]
        no_fetch_baseline: bool,
    },
    /// Bundle base binaries + core exe into single-file graphical FlashDesk-Setup.exe
    BuildSetup {
        #[arg(long)]
        stub: PathBuf,
        #[arg(long)]
        svc: PathBuf,
        #[arg(long)]
        launcher: PathBuf,
        #[arg(long)]
        uninstall: PathBuf,
        #[arg(long)]
        core: PathBuf,
        #[arg(long)]
        version: String,
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseLocalConfig {
    #[serde(default)]
    root_key: Option<String>,
    #[serde(default)]
    relays: Vec<String>,
    #[serde(default)]
    history_dir: Option<String>,
    #[serde(default)]
    min_base: Option<String>,
    #[serde(default)]
    config: Option<String>,
}

#[derive(Deserialize)]
struct PartialAppConfig {
    bundle: Option<DeviceBundle>,
}

fn default_flashdesk_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".flashdesk")
}

fn expand_config_path(raw: &str, base_dir: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    }
    if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        return dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(rest);
    }
    let p = PathBuf::from(trimmed);
    if p.is_absolute() || base_dir.as_os_str().is_empty() || base_dir == Path::new(".") {
        p
    } else {
        base_dir.join(p)
    }
}

fn load_release_local_config(explicit: Option<&Path>) -> Result<Option<(ReleaseLocalConfig, PathBuf)>> {
    let env_path = std::env::var("FLASHDESK_RELEASE_CONFIG")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let (cfg_path, required) = if let Some(p) = explicit {
        (p.to_path_buf(), true)
    } else if let Some(p) = env_path {
        (p, true)
    } else {
        (PathBuf::from(DEFAULT_RELEASE_CONFIG_FILE), false)
    };

    if !cfg_path.is_file() {
        if required {
            anyhow::bail!("release config file not found: {}", cfg_path.display());
        }
        return Ok(None);
    }

    let text = std::fs::read_to_string(&cfg_path)
        .with_context(|| format!("failed to read release config {}", cfg_path.display()))?;
    let parsed: ReleaseLocalConfig = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .with_context(|| format!("failed to parse release config {}", cfg_path.display()))?;
    let base_dir = cfg_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    Ok(Some((parsed, base_dir)))
}

fn resolve_root_key_with_cfg(
    cli: Option<PathBuf>,
    env_val: Option<&str>,
    local_cfg: Option<(&ReleaseLocalConfig, &Path)>,
) -> PathBuf {
    if let Some(p) = cli {
        return p;
    }
    if let Some(raw) = env_val.map(str::trim).filter(|s| !s.is_empty()) {
        return expand_config_path(raw, Path::new("."));
    }
    if let Some((cfg, base_dir)) = local_cfg {
        if let Some(raw) = cfg.root_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return expand_config_path(raw, base_dir);
        }
    }
    default_flashdesk_dir().join("root.key")
}

fn resolve_history_dir(
    cli: Option<PathBuf>,
    local_cfg: Option<(&ReleaseLocalConfig, &Path)>,
) -> PathBuf {
    if let Some(p) = cli {
        return p;
    }
    if let Some((cfg, base_dir)) = local_cfg {
        if let Some(raw) = cfg.history_dir.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return expand_config_path(raw, base_dir);
        }
    }
    PathBuf::from("releases/history")
}

fn resolve_min_base(cli: Option<String>, local_cfg: Option<&ReleaseLocalConfig>) -> String {
    if let Some(v) = cli.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return v.to_string();
    }
    if let Some(cfg) = local_cfg {
        if let Some(v) = cfg.min_base.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return v.to_string();
        }
    }
    BASE_VERSION.to_string()
}

fn push_unique_relays<'a>(out: &mut Vec<String>, items: impl IntoIterator<Item = &'a str>) {
    let mut seen: HashSet<String> = out.iter().cloned().collect();
    for raw in items {
        let s = raw.trim();
        if !s.is_empty() && seen.insert(s.to_string()) {
            out.push(s.to_string());
        }
    }
}

fn read_relays_from_gui_config(gui_cfg_path: &Path) -> Result<Vec<String>> {
    let cfg_text = std::fs::read_to_string(gui_cfg_path)
        .with_context(|| format!("failed to read config {}", gui_cfg_path.display()))?;
    let cfg: PartialAppConfig = serde_json::from_str(cfg_text.trim_start_matches('\u{feff}'))
        .with_context(|| format!("failed to parse config {}", gui_cfg_path.display()))?;
    let mut targets = Vec::new();
    if let Some(bundle) = cfg.bundle {
        push_unique_relays(
            &mut targets,
            bundle.relay_nodes.iter().map(|n| n.addr.as_str()),
        );
    }
    Ok(targets)
}

fn resolve_relays_with_fallback(
    cli_relays: &[String],
    env_relays: Option<&str>,
    local_cfg: Option<(&ReleaseLocalConfig, &Path)>,
    cli_gui_config: Option<PathBuf>,
) -> Result<Vec<String>> {
    let mut targets = Vec::new();

    if !cli_relays.is_empty() {
        push_unique_relays(&mut targets, cli_relays.iter().map(String::as_str));
        if !targets.is_empty() {
            return Ok(targets);
        }
    }
    if let Some(raw) = env_relays {
        push_unique_relays(&mut targets, raw.split([',', ';']));
        if !targets.is_empty() {
            return Ok(targets);
        }
    }
    if let Some(explicit_gui_cfg) = cli_gui_config {
        let from_gui = read_relays_from_gui_config(&explicit_gui_cfg)?;
        anyhow::ensure!(
            !from_gui.is_empty(),
            "指定的配置文件 {} 中没有有效的 relay_nodes",
            explicit_gui_cfg.display()
        );
        return Ok(from_gui);
    }
    if let Some((cfg, _)) = local_cfg {
        push_unique_relays(&mut targets, cfg.relays.iter().map(String::as_str));
        if !targets.is_empty() {
            return Ok(targets);
        }
    }
    if let Some((cfg, base_dir)) = local_cfg {
        if let Some(raw) = cfg.config.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let explicit_local_gui = expand_config_path(raw, base_dir);
            let from_gui = read_relays_from_gui_config(&explicit_local_gui)?;
            anyhow::ensure!(
                !from_gui.is_empty(),
                "配置中指定的 GUI config {} 没有有效的 relay_nodes",
                explicit_local_gui.display()
            );
            return Ok(from_gui);
        }
    }

    // Legacy fallback: check default %USERPROFILE%\.flashdesk\config.json if present.
    let default_gui_cfg = default_flashdesk_dir().join("config.json");
    if default_gui_cfg.is_file() {
        let from_gui = read_relays_from_gui_config(&default_gui_cfg)?;
        if !from_gui.is_empty() {
            return Ok(from_gui);
        }
    }

    anyhow::ensure!(
        !targets.is_empty(),
        "未找到中转服务器地址：请在当前目录创建 flashdesk-release.local.json（参考 flashdesk-release.local.example.json），或通过 --relay / FLASHDESK_RELAYS 指定（无需安装桌面端 config.json）"
    );
    Ok(targets)
}

fn build_ephemeral_publish_identity(root: &RootKeypair) -> DeviceIdentity {
    root.sign_device_cert(
        Uuid::new_v4(),
        "flashdesk-release-cli",
        EPHEMERAL_CERT_TTL_SECS,
    )
}

fn load_root_key(path: &Path) -> Result<RootKeypair> {
    let root_b64 = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read root key {}", path.display()))?;
    Ok(RootKeypair::from_b64(&root_b64)?)
}

pub struct PackResult {
    pub signed: SignedUpdateManifest,
    pub out_dir: PathBuf,
    pub artifact_paths: Vec<(PublishFileSpec, PathBuf)>,
    pub raw_core_bytes: usize,
    pub compressed_full_bytes: usize,
}

fn parse_history_filename(name: &str) -> Option<(Version, String)> {
    let stripped = name
        .strip_prefix("flashdesk-core-")?
        .strip_suffix(".exe")?;
    let ver = Version::parse(stripped).ok()?;
    Some((ver, stripped.to_string()))
}

#[allow(dead_code)]
pub fn pack_release(
    core_path: &Path,
    version: &str,
    min_base: &str,
    notes: &str,
    root_key_path: &Path,
    history_dir: &Path,
    out_dir: &Path,
) -> Result<PackResult> {
    let root = load_root_key(root_key_path)?;
    pack_release_with_root(core_path, version, min_base, notes, &root, history_dir, out_dir)
}

pub fn pack_release_with_root(
    core_path: &Path,
    version: &str,
    min_base: &str,
    notes: &str,
    root: &RootKeypair,
    history_dir: &Path,
    out_dir: &Path,
) -> Result<PackResult> {
    let version = version.trim();
    let min_base = min_base.trim();
    let target_ver = Version::parse(version)
        .with_context(|| format!("invalid target semver '{version}'"))?;
    Version::parse(min_base)
        .with_context(|| format!("invalid min-base semver '{min_base}'"))?;

    let new_bytes = std::fs::read(core_path)
        .with_context(|| format!("failed to read core executable {}", core_path.display()))?;
    let target_size = new_bytes.len() as u64;
    let target_sha256 = sha256_bytes(&new_bytes);

    std::fs::create_dir_all(out_dir)?;
    std::fs::create_dir_all(history_dir)?;

    let full_z = compress_full(&new_bytes)?;
    let full_name = format!("flashdesk-core-{version}.exe.deflate");
    let full_out = out_dir.join(&full_name);
    std::fs::write(&full_out, &full_z)?;
    let full_sha = sha256_bytes(&full_z);

    let mut artifact_paths = vec![(
        PublishFileSpec {
            filename: full_name.clone(),
            size: full_z.len() as u64,
            sha256: full_sha.clone(),
        },
        full_out,
    )];

    // Collect historical versions sorted newest-first.
    let mut history_bins: Vec<(Version, String, PathBuf)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(history_dir) {
        for entry in rd.flatten() {
            let fname = entry.file_name().to_string_lossy().into_owned();
            if let Some((ver, ver_str)) = parse_history_filename(&fname) {
                if ver != target_ver && entry.path().is_file() {
                    history_bins.push((ver, ver_str, entry.path()));
                }
            }
        }
    }
    history_bins.sort_by(|a, b| b.0.cmp(&a.0));
    history_bins.truncate(MAX_HISTORY_DELTAS);

    let mut deltas = Vec::new();
    let mut seen_old_shas = HashSet::new();
    for (_old_ver, old_ver_str, old_path) in history_bins {
        let old_bytes = std::fs::read(&old_path)?;
        let old_sha = sha256_bytes(&old_bytes);
        if old_sha == target_sha256 || !seen_old_shas.insert(old_sha.clone()) {
            continue;
        }
        let patch = create_delta_patch(&old_bytes, &new_bytes)?;
        // Skip delta if it is >= 85% of the compressed full binary.
        if patch.len().saturating_mul(100) >= full_z.len().saturating_mul(85) {
            println!(
                "  - skip delta from v{old_ver_str} ({} B >= 85% of full {} B)",
                patch.len(),
                full_z.len()
            );
            continue;
        }
        let delta_name = format!("flashdesk-{old_ver_str}-to-{version}.fldp");
        let delta_out = out_dir.join(&delta_name);
        std::fs::write(&delta_out, &patch)?;
        let delta_sha = sha256_bytes(&patch);
        println!(
            "  - delta v{old_ver_str} -> v{version}: {} B ({:.1}% of full compressed)",
            patch.len(),
            (patch.len() as f64 * 100.0) / (full_z.len().max(1) as f64)
        );
        deltas.push(DeltaPatchInfo {
            from_version: old_ver_str,
            from_sha256: old_sha,
            filename: delta_name.clone(),
            size: patch.len() as u64,
            sha256: delta_sha.clone(),
        });
        artifact_paths.push((
            PublishFileSpec {
                filename: delta_name,
                size: patch.len() as u64,
                sha256: delta_sha,
            },
            delta_out,
        ));
    }

    let manifest = UpdateManifest {
        format_version: 1,
        version: version.to_string(),
        min_base_version: min_base.to_string(),
        released_at: unix_now(),
        notes: notes.to_string(),
        full: FullPackageInfo {
            filename: full_name,
            size: full_z.len() as u64,
            sha256: full_sha,
            target_size,
            target_sha256,
        },
        deltas,
    };
    let signed = root.sign_update_manifest(manifest);
    std::fs::write(
        out_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&signed)?,
    )?;

    // Archive current core exe into history_dir for future delta generation.
    let archive_path = history_dir.join(format!("flashdesk-core-{version}.exe"));
    std::fs::write(&archive_path, &new_bytes)?;

    Ok(PackResult {
        signed,
        out_dir: out_dir.to_path_buf(),
        artifact_paths,
        raw_core_bytes: new_bytes.len(),
        compressed_full_bytes: full_z.len(),
    })
}

async fn connect_and_auth_relay(
    addr: &str,
    identity: &DeviceIdentity,
    purpose: ConnectionPurpose,
) -> Result<TcpStream> {
    let mut stream = tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(addr))
        .await
        .map_err(|_| anyhow::anyhow!("connect timeout to {addr}"))??;
    let _ = stream.set_nodelay(true);
    let raw_hello = read_frame(&mut stream).await?;
    let hello: RelayHello = bincode::deserialize(&raw_hello)?;
    let req = RelayAuthRequest {
        cert: identity.cert.clone(),
        challenge_sig: identity.sign_challenge(&hello.server_nonce, &purpose.canonical_bytes()),
        purpose,
    };
    write_frame(&mut stream, &bincode::serialize(&req)?).await?;
    let resp: RelayAuthResponse = bincode::deserialize(&read_frame(&mut stream).await?)?;
    match resp {
        RelayAuthResponse::Ok => Ok(stream),
        RelayAuthResponse::Rejected(reason) => anyhow::bail!("relay rejected auth: {reason}"),
    }
}

async fn exchange_update_msg(
    stream: &mut TcpStream,
    msg: &UpdateClientMsg,
) -> Result<UpdateServerMsg> {
    write_frame(stream, &bincode::serialize(msg)?).await?;
    let raw = tokio::time::timeout(Duration::from_secs(30), read_frame(stream))
        .await
        .map_err(|_| anyhow::anyhow!("relay update response timeout"))??;
    Ok(bincode::deserialize(&raw)?)
}

async fn fetch_online_baseline_from_relay(
    addr: &str,
    root: &RootKeypair,
    identity: &DeviceIdentity,
    target_version: &str,
    history_dir: &Path,
) -> Result<Option<PathBuf>> {
    let mut stream =
        connect_and_auth_relay(addr, identity, ConnectionPurpose::UpdateChannel).await?;

    let signed = match exchange_update_msg(&mut stream, &UpdateClientMsg::GetManifest).await? {
        UpdateServerMsg::Manifest(None) => return Ok(None),
        UpdateServerMsg::Manifest(Some(signed)) => signed,
        UpdateServerMsg::Error(e) => anyhow::bail!("GetManifest failed on {addr}: {e}"),
        other => anyhow::bail!("unexpected GetManifest response from {addr}: {other:?}"),
    };

    signed.verify(&root.pubkey_bytes(), unix_now())?;
    let online_ver = signed.manifest.version.trim();
    let parsed_online = Version::parse(online_ver)
        .with_context(|| format!("invalid online manifest version '{online_ver}'"))?;
    if let Ok(parsed_target) = Version::parse(target_version.trim()) {
        if parsed_online == parsed_target {
            return Ok(None);
        }
    } else if online_ver == target_version.trim() {
        return Ok(None);
    }

    let archive_name = format!("flashdesk-core-{online_ver}.exe");
    anyhow::ensure!(
        is_safe_artifact_name(&archive_name),
        "unsafe baseline filename derived from online version: {archive_name}"
    );
    let full = &signed.manifest.full;
    anyhow::ensure!(
        is_safe_artifact_name(&full.filename),
        "unsafe online artifact filename: {}",
        full.filename
    );
    anyhow::ensure!(
        full.size > 0 && full.size <= MAX_UPDATE_ARTIFACT_SIZE,
        "online compressed artifact size {} out of bounds",
        full.size
    );
    anyhow::ensure!(
        full.target_size > 0 && full.target_size <= MAX_UNCOMPRESSED_SIZE as u64,
        "online uncompressed target size {} out of bounds",
        full.target_size
    );

    std::fs::create_dir_all(history_dir)?;
    let dest = history_dir.join(&archive_name);
    if dest.is_file() {
        if let Ok(existing_sha) = sha256_file(&dest) {
            if existing_sha == full.target_sha256 {
                println!("  - baseline v{online_ver} already cached in {}", dest.display());
                return Ok(Some(dest));
            }
        }
    }

    let mut compressed = Vec::with_capacity(full.size as usize);
    let mut offset = 0u64;
    while offset < full.size {
        match exchange_update_msg(
            &mut stream,
            &UpdateClientMsg::DownloadChunk {
                filename: full.filename.clone(),
                offset,
                max_len: DOWNLOAD_CHUNK_SIZE,
            },
        )
        .await?
        {
            UpdateServerMsg::ChunkData {
                offset: resp_off,
                data,
                total_size,
                eof,
            } => {
                anyhow::ensure!(
                    resp_off == offset,
                    "baseline chunk offset mismatch: expected {offset}, got {resp_off}"
                );
                anyhow::ensure!(
                    total_size == full.size,
                    "baseline total size mismatch: manifest {}, server {total_size}",
                    full.size
                );
                anyhow::ensure!(
                    (compressed.len() as u64).saturating_add(data.len() as u64) <= full.size
                        && (compressed.len() as u64).saturating_add(data.len() as u64)
                            <= MAX_UPDATE_ARTIFACT_SIZE,
                    "baseline download exceeded declared size {}",
                    full.size
                );
                if !eof && data.is_empty() {
                    anyhow::bail!("unexpected empty baseline chunk before EOF");
                }
                compressed.extend_from_slice(&data);
                offset += data.len() as u64;
                if eof {
                    break;
                }
            }
            UpdateServerMsg::Error(e) => {
                anyhow::bail!("DownloadChunk failed on {addr}: {e}");
            }
            other => {
                anyhow::bail!("unexpected DownloadChunk response from {addr}: {other:?}");
            }
        }
    }

    anyhow::ensure!(
        compressed.len() as u64 == full.size,
        "incomplete baseline download: got {} B, expected {} B",
        compressed.len(),
        full.size
    );
    anyhow::ensure!(
        sha256_bytes(&compressed) == full.sha256,
        "online baseline compressed SHA-256 mismatch"
    );

    let raw = decompress_full(&compressed, full.target_size as usize)?;
    anyhow::ensure!(
        raw.len() as u64 == full.target_size,
        "decompressed baseline size mismatch: got {} B, expected {} B",
        raw.len(),
        full.target_size
    );
    anyhow::ensure!(
        sha256_bytes(&raw) == full.target_sha256,
        "decompressed baseline SHA-256 mismatch"
    );

    let tmp_path = history_dir.join(format!(".{archive_name}.tmp.{}", Uuid::new_v4()));
    if let Err(e) = std::fs::write(&tmp_path, &raw) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.into());
    }
    if let Err(e) = replace_file_atomic(&tmp_path, &dest) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    println!(
        "  - fetched online baseline v{online_ver} ({} B) from {addr} -> {}",
        raw.len(),
        dest.display()
    );
    Ok(Some(dest))
}

async fn sync_online_baseline_to_history(
    targets: &[String],
    root: &RootKeypair,
    identity: &DeviceIdentity,
    target_version: &str,
    history_dir: &Path,
) -> bool {
    let mut had_error = false;
    for addr in targets {
        if let Err(e) =
            fetch_online_baseline_from_relay(addr, root, identity, target_version, history_dir)
                .await
        {
            had_error = true;
            eprintln!("warning: failed to fetch online baseline from {addr}: {e}");
        }
    }
    had_error
}

async fn push_to_relay(
    addr: &str,
    identity: &DeviceIdentity,
    pack: &PackResult,
) -> Result<()> {
    let mut stream =
        connect_and_auth_relay(addr, identity, ConnectionPurpose::UpdateChannel).await?;
    let specs: Vec<PublishFileSpec> = pack.artifact_paths.iter().map(|(s, _)| s.clone()).collect();
    match exchange_update_msg(
        &mut stream,
        &UpdateClientMsg::BeginPublish {
            manifest: pack.signed.clone(),
            files: specs,
        },
    )
    .await?
    {
        UpdateServerMsg::PublishReady => {}
        UpdateServerMsg::Error(e) => anyhow::bail!("BeginPublish rejected by {addr}: {e}"),
        other => anyhow::bail!("unexpected BeginPublish response from {addr}: {other:?}"),
    }

    for (spec, path) in &pack.artifact_paths {
        let bytes = std::fs::read(path)?;
        let mut offset = 0usize;
        while offset < bytes.len() {
            let end = (offset + UPLOAD_CHUNK_SIZE).min(bytes.len());
            let eof = end == bytes.len();
            match exchange_update_msg(
                &mut stream,
                &UpdateClientMsg::UploadChunk {
                    filename: spec.filename.clone(),
                    offset: offset as u64,
                    data: bytes[offset..end].to_vec(),
                    eof,
                },
            )
            .await?
            {
                UpdateServerMsg::UploadAck { .. } => {}
                UpdateServerMsg::Error(e) => anyhow::bail!("UploadChunk failed on {addr}: {e}"),
                other => anyhow::bail!("unexpected UploadAck from {addr}: {other:?}"),
            }
            offset = end;
        }
    }

    match exchange_update_msg(&mut stream, &UpdateClientMsg::CommitPublish).await? {
        UpdateServerMsg::PublishCommitted { version, files } => {
            println!("  -> {addr}: committed v{version} ({files} artifacts)");
            Ok(())
        }
        UpdateServerMsg::Error(e) => anyhow::bail!("CommitPublish failed on {addr}: {e}"),
        other => anyhow::bail!("unexpected CommitPublish response from {addr}: {other:?}"),
    }
}

pub fn build_setup_binary(
    stub: &Path,
    svc: &Path,
    launcher: &Path,
    uninstall: &Path,
    core: &Path,
    version: &str,
    out: &Path,
) -> Result<usize> {
    Version::parse(version.trim())
        .with_context(|| format!("invalid setup core version '{version}'"))?;
    let stub_bytes = std::fs::read(stub).with_context(|| format!("read {}", stub.display()))?;
    let svc_bytes = std::fs::read(svc).with_context(|| format!("read {}", svc.display()))?;
    let launcher_bytes =
        std::fs::read(launcher).with_context(|| format!("read {}", launcher.display()))?;
    let uninstall_bytes =
        std::fs::read(uninstall).with_context(|| format!("read {}", uninstall.display()))?;
    let core_bytes = std::fs::read(core).with_context(|| format!("read {}", core.display()))?;

    let packed = build_self_extracting_setup(
        &stub_bytes,
        version.trim(),
        BASE_VERSION,
        &[
            SetupInputBinary {
                role: "svc",
                bytes: &svc_bytes,
            },
            SetupInputBinary {
                role: "launcher",
                bytes: &launcher_bytes,
            },
            SetupInputBinary {
                role: "uninstall",
                bytes: &uninstall_bytes,
            },
            SetupInputBinary {
                role: "core",
                bytes: &core_bytes,
            },
        ],
    )?;

    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(out, &packed)?;
    Ok(packed.len())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Pack {
            core,
            version,
            min_base,
            notes,
            root_key,
            history_dir,
            out_dir,
            release_config,
        } => {
            let version = version.trim().to_string();
            let loaded_cfg = load_release_local_config(release_config.as_deref())?;
            let cfg_ref = loaded_cfg.as_ref().map(|(c, d)| (c, d.as_path()));
            let env_rk = std::env::var("FLASHDESK_ROOT_KEY").ok();
            let rk = resolve_root_key_with_cfg(root_key, env_rk.as_deref(), cfg_ref);
            let hist = resolve_history_dir(history_dir, cfg_ref);
            let min_b = resolve_min_base(min_base, loaded_cfg.as_ref().map(|(c, _)| c));
            let out = out_dir.unwrap_or_else(|| PathBuf::from("releases").join(&version));
            let root = load_root_key(&rk)?;
            let res = pack_release_with_root(
                &core,
                &version,
                &min_b,
                &notes,
                &root,
                &hist,
                &out,
            )?;
            println!(
                "Packed v{version}: raw={} B, full_compressed={} B, deltas={}, out={}",
                res.raw_core_bytes,
                res.compressed_full_bytes,
                res.signed.manifest.deltas.len(),
                res.out_dir.display()
            );
        }
        Commands::Publish {
            core,
            version,
            min_base,
            notes,
            root_key,
            history_dir,
            out_dir,
            config,
            release_config,
            relays,
            pack_only,
            no_fetch_baseline,
        } => {
            let version = version.trim().to_string();
            let loaded_cfg = load_release_local_config(release_config.as_deref())?;
            let cfg_ref = loaded_cfg.as_ref().map(|(c, d)| (c, d.as_path()));
            let env_rk = std::env::var("FLASHDESK_ROOT_KEY").ok();
            let rk = resolve_root_key_with_cfg(root_key, env_rk.as_deref(), cfg_ref);
            let hist = resolve_history_dir(history_dir, cfg_ref);
            let min_b = resolve_min_base(min_base, loaded_cfg.as_ref().map(|(c, _)| c));
            let out = out_dir.unwrap_or_else(|| PathBuf::from("releases").join(&version));

            let root = load_root_key(&rk)?;
            let env_relays = std::env::var("FLASHDESK_RELAYS").ok();
            let mut baseline_fetch_errored = false;
            let (targets, identity) = if pack_only {
                (Vec::new(), None)
            } else {
                let targets = resolve_relays_with_fallback(
                    &relays,
                    env_relays.as_deref(),
                    cfg_ref,
                    config,
                )?;
                let identity = build_ephemeral_publish_identity(&root);
                if !no_fetch_baseline {
                    baseline_fetch_errored = sync_online_baseline_to_history(
                        &targets, &root, &identity, &version, &hist,
                    )
                    .await;
                }
                (targets, Some(identity))
            };

            let res = pack_release_with_root(
                &core,
                &version,
                &min_b,
                &notes,
                &root,
                &hist,
                &out,
            )?;
            if baseline_fetch_errored && res.signed.manifest.deltas.is_empty() {
                eprintln!(
                    "warning: publishing v{version} with 0 delta patches after online baseline fetch failed; clients will fall back to full package"
                );
            }
            println!(
                "Packed v{version}: raw={} B, full_compressed={} B, deltas={}",
                res.raw_core_bytes,
                res.compressed_full_bytes,
                res.signed.manifest.deltas.len()
            );
            if pack_only {
                return Ok(());
            }

            let identity = identity.expect("ephemeral publish identity initialized");
            println!("Publishing v{version} to {} relay node(s)...", targets.len());
            for addr in targets {
                push_to_relay(&addr, &identity, &res).await?;
            }
        }
        Commands::BuildSetup {
            stub,
            svc,
            launcher,
            uninstall,
            core,
            version,
            out,
        } => {
            let bytes =
                build_setup_binary(&stub, &svc, &launcher, &uninstall, &core, &version, &out)?;
            println!(
                "Built single-file installer {} ({:.2} MiB)",
                out.display(),
                bytes as f64 / (1024.0 * 1024.0)
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base_common::setup_payload::read_self_extracting_setup;
    use uuid::Uuid;

    #[test]
    fn pack_generates_signed_manifest_and_smaller_delta_from_history() {
        let dir = std::env::temp_dir().join(format!("flashdesk-rel-test-{}", Uuid::new_v4()));
        let hist = dir.join("history");
        let out = dir.join("out");
        std::fs::create_dir_all(&hist).unwrap();

        let root = RootKeypair::generate();
        let rk_path = dir.join("root.key");
        std::fs::write(&rk_path, root.to_b64()).unwrap();

        let mut old_bin = Vec::with_capacity(512 * 1024);
        let mut s = 0x9876_5432_10FE_DCBAu64;
        for _ in 0..(512 * 1024) {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
            old_bin.push((s >> 56) as u8);
        }
        std::fs::write(hist.join("flashdesk-core-0.1.0.exe"), &old_bin).unwrap();

        let mut new_bin = old_bin;
        new_bin[10_000..10_256].fill(0x55);
        let new_core = dir.join("flashdesk-0.2.0.exe");
        std::fs::write(&new_core, &new_bin).unwrap();

        let pack = pack_release(
            &new_core,
            "0.2.0",
            "1.0.0",
            "test notes",
            &rk_path,
            &hist,
            &out,
        )
        .unwrap();

        pack.signed
            .verify(&root.pubkey_bytes(), protocol::unix_timestamp_secs())
            .unwrap();
        assert_eq!(pack.signed.manifest.deltas.len(), 1);
        assert!(pack.signed.manifest.deltas[0].size < pack.signed.manifest.full.size);
        assert!(hist.join("flashdesk-core-0.2.0.exe").is_file());
        assert!(out.join("manifest.json").is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_setup_packs_and_verifies_via_reader() {
        let dir = std::env::temp_dir().join(format!("flashdesk-setup-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let stub = dir.join("stub.exe");
        let svc = dir.join("svc.exe");
        let launcher = dir.join("launcher.exe");
        let uninstall = dir.join("uninstall.exe");
        let core = dir.join("core.exe");
        let out = dir.join("FlashDesk-Setup.exe");

        std::fs::write(&stub, b"MZ-STUB").unwrap();
        std::fs::write(&svc, b"SVC").unwrap();
        std::fs::write(&launcher, b"LAUNCHER").unwrap();
        std::fs::write(&uninstall, b"UNINSTALL").unwrap();
        std::fs::write(&core, b"CORE").unwrap();

        let total = build_setup_binary(
            &stub,
            &svc,
            &launcher,
            &uninstall,
            &core,
            "0.1.0",
            &out,
        )
        .unwrap();
        assert!(total > 7);

        let extracted = read_self_extracting_setup(&out).unwrap();
        assert_eq!(extracted.manifest.core_version, "0.1.0");
        assert_eq!(extracted.binaries.len(), 4);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn release_local_config_resolves_paths_relays_and_ephemeral_cert() {
        let dir = std::env::temp_dir().join(format!("flashdesk-localcfg-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("flashdesk-release.local.json");
        std::fs::write(
            &cfg_path,
            r#"{
                "root_key": "keys/root.key",
                "relays": [" 10.0.0.1:9442 ", "10.0.0.2:9442", "10.0.0.1:9442"],
                "history_dir": "hist_cache",
                "min_base": "1.2.0"
            }"#,
        )
        .unwrap();

        let (cfg, base_dir) = load_release_local_config(Some(&cfg_path)).unwrap().unwrap();
        assert_eq!(base_dir, dir);

        let rk_from_cfg = resolve_root_key_with_cfg(None, None, Some((&cfg, &base_dir)));
        assert_eq!(rk_from_cfg, dir.join("keys/root.key"));

        let rk_from_env =
            resolve_root_key_with_cfg(None, Some("env.key"), Some((&cfg, &base_dir)));
        assert_eq!(rk_from_env, PathBuf::from("env.key"));

        let rk_from_cli = resolve_root_key_with_cfg(
            Some(PathBuf::from("cli.key")),
            Some("env.key"),
            Some((&cfg, &base_dir)),
        );
        assert_eq!(rk_from_cli, PathBuf::from("cli.key"));

        assert_eq!(
            resolve_history_dir(None, Some((&cfg, &base_dir))),
            dir.join("hist_cache")
        );
        assert_eq!(
            resolve_history_dir(Some(PathBuf::from("custom_hist")), Some((&cfg, &base_dir))),
            PathBuf::from("custom_hist")
        );
        assert_eq!(resolve_min_base(None, Some(&cfg)), "1.2.0");
        assert_eq!(resolve_min_base(Some("2.0.0".into()), Some(&cfg)), "2.0.0");

        let relays_from_cfg =
            resolve_relays_with_fallback(&[], None, Some((&cfg, &base_dir)), None).unwrap();
        assert_eq!(relays_from_cfg, vec!["10.0.0.1:9442", "10.0.0.2:9442"]);

        let relays_from_env =
            resolve_relays_with_fallback(&[], Some(" 1.1.1.1:443 ; 2.2.2.2:443 , 1.1.1.1:443 "), Some((&cfg, &base_dir)), None)
                .unwrap();
        assert_eq!(relays_from_env, vec!["1.1.1.1:443", "2.2.2.2:443"]);

        let relays_from_cli = resolve_relays_with_fallback(
            &[" 9.9.9.9:9442 ".into()],
            Some("1.1.1.1:443"),
            Some((&cfg, &base_dir)),
            None,
        )
        .unwrap();
        assert_eq!(relays_from_cli, vec!["9.9.9.9:9442"]);

        let root = RootKeypair::generate();
        let identity = build_ephemeral_publish_identity(&root);
        identity
            .cert
            .verify(&root.pubkey_bytes(), unix_now())
            .unwrap();
        assert_eq!(identity.cert.device_name, "flashdesk-release-cli");

        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn spawn_mock_update_relay(
        root_pub: [u8; 32],
    ) -> (String, tokio::task::JoinHandle<()>) {
        use std::collections::HashMap;
        use std::sync::Arc;
        use tokio::net::TcpListener;
        use tokio::sync::Mutex;

        struct Store {
            manifest: Option<SignedUpdateManifest>,
            files: HashMap<String, Vec<u8>>,
        }

        let store = Arc::new(Mutex::new(Store {
            manifest: None,
            files: HashMap::new(),
        }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let store = Arc::clone(&store);
                tokio::spawn(async move {
                    let nonce = [42u8; 32];
                    let hello = RelayHello {
                        server_version: 1,
                        server_nonce: nonce,
                    };
                    if write_frame(&mut stream, &bincode::serialize(&hello).unwrap())
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let Ok(raw_auth) = read_frame(&mut stream).await else {
                        return;
                    };
                    let auth: RelayAuthRequest = bincode::deserialize(&raw_auth).unwrap();
                    if let Err(e) = auth.verify(&root_pub, &nonce, &[], unix_now()) {
                        let _ = write_frame(
                            &mut stream,
                            &bincode::serialize(&RelayAuthResponse::Rejected(e.to_string()))
                                .unwrap(),
                        )
                        .await;
                        return;
                    }
                    let _ = write_frame(
                        &mut stream,
                        &bincode::serialize(&RelayAuthResponse::Ok).unwrap(),
                    )
                    .await;

                    let mut pending_manifest: Option<SignedUpdateManifest> = None;
                    let mut pending_files: HashMap<String, Vec<u8>> = HashMap::new();

                    while let Ok(raw_msg) = read_frame(&mut stream).await {
                        let msg: UpdateClientMsg = bincode::deserialize(&raw_msg).unwrap();
                        let resp = match msg {
                            UpdateClientMsg::GetManifest => {
                                let g = store.lock().await;
                                UpdateServerMsg::Manifest(g.manifest.clone())
                            }
                            UpdateClientMsg::DownloadChunk {
                                filename,
                                offset,
                                max_len,
                            } => {
                                let g = store.lock().await;
                                if let Some(bytes) = g.files.get(&filename) {
                                    let start = (offset as usize).min(bytes.len());
                                    let end = (start + max_len as usize).min(bytes.len());
                                    UpdateServerMsg::ChunkData {
                                        offset,
                                        data: bytes[start..end].to_vec(),
                                        total_size: bytes.len() as u64,
                                        eof: end == bytes.len(),
                                    }
                                } else {
                                    UpdateServerMsg::Error(format!("missing {filename}"))
                                }
                            }
                            UpdateClientMsg::BeginPublish { manifest, files } => {
                                if let Err(e) = manifest.verify(&root_pub, unix_now()) {
                                    UpdateServerMsg::Error(e.to_string())
                                } else {
                                    pending_manifest = Some(manifest);
                                    pending_files.clear();
                                    for f in files {
                                        pending_files.insert(f.filename, Vec::new());
                                    }
                                    UpdateServerMsg::PublishReady
                                }
                            }
                            UpdateClientMsg::UploadChunk {
                                filename,
                                offset,
                                data,
                                ..
                            } => {
                                let buf = pending_files.get_mut(&filename).unwrap();
                                assert_eq!(buf.len() as u64, offset);
                                buf.extend_from_slice(&data);
                                UpdateServerMsg::UploadAck {
                                    filename,
                                    received: buf.len() as u64,
                                }
                            }
                            UpdateClientMsg::CommitPublish => {
                                let mut g = store.lock().await;
                                let m = pending_manifest.take().unwrap();
                                let ver = m.manifest.version.clone();
                                let count = pending_files.len();
                                for (k, v) in pending_files.drain() {
                                    g.files.insert(k, v);
                                }
                                g.manifest = Some(m);
                                UpdateServerMsg::PublishCommitted {
                                    version: ver,
                                    files: count,
                                }
                            }
                        };
                        if write_frame(&mut stream, &bincode::serialize(&resp).unwrap())
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        (addr, task)
    }

    #[tokio::test]
    async fn fresh_machine_fetches_online_baseline_and_generates_delta_without_gui_config() {
        use protocol::patch::{apply_delta_patch, MAX_UNCOMPRESSED_SIZE};

        let dir = std::env::temp_dir().join(format!("flashdesk-fresh-pub-{}", Uuid::new_v4()));
        let hist_a = dir.join("machine_a_hist");
        let out_a = dir.join("machine_a_out");
        let hist_b = dir.join("machine_b_hist");
        let out_b = dir.join("machine_b_out");
        std::fs::create_dir_all(&hist_a).unwrap();
        std::fs::create_dir_all(&hist_b).unwrap();

        let root = RootKeypair::generate();
        let (addr, server_task) = spawn_mock_update_relay(root.pubkey_bytes()).await;

        let mut bin_018 = Vec::with_capacity(600 * 1024);
        let mut s = 0x1234_5678_9ABC_DEF0u64;
        for _ in 0..(600 * 1024) {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
            bin_018.push((s >> 56) as u8);
        }
        let mut bin_019 = bin_018.clone();
        bin_019[24_000..24_512].fill(0xAA);

        let core_018 = dir.join("core-0.1.8.exe");
        let core_019 = dir.join("core-0.1.9.exe");
        std::fs::write(&core_018, &bin_018).unwrap();
        std::fs::write(&core_019, &bin_019).unwrap();

        // Machine A publishes 0.1.8 using only an ephemeral identity derived from root.key.
        let id_a = build_ephemeral_publish_identity(&root);
        let pack_a = pack_release_with_root(
            &core_018,
            "0.1.8",
            "1.0.0",
            "initial",
            &root,
            &hist_a,
            &out_a,
        )
        .unwrap();
        push_to_relay(&addr, &id_a, &pack_a).await.unwrap();

        // Machine B starts with a completely empty history dir and NO GUI config.json.
        let id_b = build_ephemeral_publish_identity(&root);
        sync_online_baseline_to_history(
            &[addr.clone()],
            &root,
            &id_b,
            "0.1.9",
            &hist_b,
        )
        .await;
        let fetched_baseline = hist_b.join("flashdesk-core-0.1.8.exe");
        assert!(fetched_baseline.is_file(), "online v0.1.8 baseline should be cached");
        assert_eq!(std::fs::read(&fetched_baseline).unwrap(), bin_018);

        let pack_b = pack_release_with_root(
            &core_019,
            "0.1.9",
            "1.0.0",
            "bug1 fix",
            &root,
            &hist_b,
            &out_b,
        )
        .unwrap();
        assert_eq!(pack_b.signed.manifest.deltas.len(), 1);
        let delta_info = &pack_b.signed.manifest.deltas[0];
        assert_eq!(delta_info.from_version, "0.1.8");
        assert!(delta_info.size < pack_b.signed.manifest.full.size);

        let delta_bytes = std::fs::read(out_b.join(&delta_info.filename)).unwrap();
        let patched = apply_delta_patch(&bin_018, &delta_bytes, MAX_UNCOMPRESSED_SIZE).unwrap();
        assert_eq!(patched, bin_019);

        push_to_relay(&addr, &id_b, &pack_b).await.unwrap();

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn baseline_fetch_rejects_tampered_manifest_and_empty_relay_returns_none() {
        let dir = std::env::temp_dir().join(format!("flashdesk-bad-base-{}", Uuid::new_v4()));
        let hist = dir.join("history");
        std::fs::create_dir_all(&hist).unwrap();

        let real_root = RootKeypair::generate();
        let foreign_root = RootKeypair::generate();
        let (addr, server_task) = spawn_mock_update_relay(real_root.pubkey_bytes()).await;

        let id = build_ephemeral_publish_identity(&real_root);

        // 1) Empty relay store returns Ok(None).
        let empty = fetch_online_baseline_from_relay(&addr, &real_root, &id, "0.1.9", &hist)
            .await
            .unwrap();
        assert!(empty.is_none());

        // 2) Publish a valid v0.1.8 under real_root, then attempt fetch verifying against foreign_root.
        let bin = vec![0x33u8; 64 * 1024];
        let core_018 = dir.join("core-0.1.8.exe");
        std::fs::write(&core_018, &bin).unwrap();
        let out_a = dir.join("out_a");
        let hist_a = dir.join("hist_a");
        let pack = pack_release_with_root(
            &core_018,
            "0.1.8",
            "1.0.0",
            "legit",
            &real_root,
            &hist_a,
            &out_a,
        )
        .unwrap();
        push_to_relay(&addr, &id, &pack).await.unwrap();

        // Client authenticates to relay using real_root identity, but verifies manifest against foreign_root.
        let err = fetch_online_baseline_from_relay(&addr, &foreign_root, &id, "0.1.9", &hist)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("signature verification failed"),
            "unexpected verify error: {err}"
        );
        assert!(!hist.join("flashdesk-core-0.1.8.exe").exists());

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_gui_config_fallback_and_explicit_config_errors() {
        use protocol::auth::{RelayNodeConfig, RelayNodeRole};

        let dir = std::env::temp_dir().join(format!("flashdesk-gui-fb-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1) Valid GUI config.json with UTF-8 BOM and no relays in local config -> falls back cleanly.
        let root = RootKeypair::generate();
        let identity = build_ephemeral_publish_identity(&root);
        let bundle = DeviceBundle {
            root_pubkey: root.pubkey_bytes(),
            identity,
            relay_nodes: vec![
                RelayNodeConfig {
                    id: "n1".into(),
                    name: "Primary".into(),
                    addr: " 11.22.33.44:9442 ".into(),
                    role: RelayNodeRole::PrimaryControl,
                },
                RelayNodeConfig {
                    id: "n2".into(),
                    name: "Backup".into(),
                    addr: "55.66.77.88:443".into(),
                    role: RelayNodeRole::Backup,
                },
            ],
        };
        let gui_cfg_path = dir.join("legacy_config.json");
        let gui_json = format!(
            "\u{feff}{}",
            serde_json::to_string_pretty(&serde_json::json!({ "bundle": bundle })).unwrap()
        );
        std::fs::write(&gui_cfg_path, gui_json).unwrap();

        let resolved =
            resolve_relays_with_fallback(&[], None, None, Some(gui_cfg_path.clone())).unwrap();
        assert_eq!(resolved, vec!["11.22.33.44:9442", "55.66.77.88:443"]);

        // 2) Explicit --config overrides local_cfg.relays rather than being silently ignored.
        let local_cfg = ReleaseLocalConfig {
            relays: vec!["99.99.99.99:9442".into()],
            ..Default::default()
        };
        let resolved_override = resolve_relays_with_fallback(
            &[],
            None,
            Some((&local_cfg, &dir)),
            Some(gui_cfg_path.clone()),
        )
        .unwrap();
        assert_eq!(
            resolved_override,
            vec!["11.22.33.44:9442", "55.66.77.88:443"]
        );

        // 3) Missing explicit --config returns clear error naming the missing file.
        let missing_gui = dir.join("missing_gui.json");
        let err_cli =
            resolve_relays_with_fallback(&[], None, None, Some(missing_gui.clone())).unwrap_err();
        assert!(err_cli.to_string().contains("missing_gui.json"));

        // 4) Missing local_cfg.config also returns explicit error rather than generic fallback message.
        let local_with_missing_cfg = ReleaseLocalConfig {
            config: Some("sub/nonexistent.json".into()),
            ..Default::default()
        };
        let err_local = resolve_relays_with_fallback(
            &[],
            None,
            Some((&local_with_missing_cfg, &dir)),
            None,
        )
        .unwrap_err();
        assert!(err_local.to_string().contains("nonexistent.json"));

        // 5) BOM + deny_unknown_fields check on flashdesk-release.local.json.
        let bom_cfg = dir.join("bom.local.json");
        std::fs::write(
            &bom_cfg,
            "\u{feff}{\"root_key\":\"rk.key\",\"relays\":[\"1.2.3.4:9442\"]}",
        )
        .unwrap();
        let (parsed_bom, _) = load_release_local_config(Some(&bom_cfg)).unwrap().unwrap();
        assert_eq!(parsed_bom.relays, vec!["1.2.3.4:9442"]);

        let typo_cfg = dir.join("typo.local.json");
        std::fs::write(&typo_cfg, r#"{"relay":["1.2.3.4:9442"]}"#).unwrap();
        assert!(load_release_local_config(Some(&typo_cfg)).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn multi_node_baseline_sync_skips_empty_and_failed_nodes_and_collects_versions() {
        let dir = std::env::temp_dir().join(format!("flashdesk-multinode-{}", Uuid::new_v4()));
        let hist_target = dir.join("clean_hist");
        let out_target = dir.join("clean_out");
        std::fs::create_dir_all(&hist_target).unwrap();

        let root = RootKeypair::generate();
        let id = build_ephemeral_publish_identity(&root);

        // Node 0: completely empty relay (Manifest(None))
        let (addr_empty, task_empty) = spawn_mock_update_relay(root.pubkey_bytes()).await;

        // Node 1: closed unreachable port
        let tmp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_dead = tmp_listener.local_addr().unwrap().to_string();
        drop(tmp_listener);

        // Node 2: holds v0.1.8
        let (addr_v018, task_v018) = spawn_mock_update_relay(root.pubkey_bytes()).await;
        // Node 3: holds older v0.1.7
        let (addr_v017, task_v017) = spawn_mock_update_relay(root.pubkey_bytes()).await;

        let mut bin_017 = vec![0x11u8; 128 * 1024];
        for (i, b) in bin_017.iter_mut().enumerate() {
            *b = ((i * 31) % 251) as u8;
        }
        let mut bin_018 = bin_017.clone();
        bin_018[10_000..10_256].fill(0x22);
        let mut bin_019 = bin_018.clone();
        bin_019[20_000..20_256].fill(0x33);

        let p17 = dir.join("c17.exe");
        let p18 = dir.join("c18.exe");
        let p19 = dir.join("c19.exe");
        std::fs::write(&p17, &bin_017).unwrap();
        std::fs::write(&p18, &bin_018).unwrap();
        std::fs::write(&p19, &bin_019).unwrap();

        let pack_17 = pack_release_with_root(
            &p17,
            "0.1.7",
            "1.0.0",
            "v17",
            &root,
            &dir.join("h17"),
            &dir.join("o17"),
        )
        .unwrap();
        push_to_relay(&addr_v017, &id, &pack_17).await.unwrap();

        let pack_18 = pack_release_with_root(
            &p18,
            "0.1.8",
            "1.0.0",
            "v18",
            &root,
            &dir.join("h18"),
            &dir.join("o18"),
        )
        .unwrap();
        push_to_relay(&addr_v018, &id, &pack_18).await.unwrap();

        // Sync across [empty, dead, v0.1.8, v0.1.7]
        let had_err = sync_online_baseline_to_history(
            &[addr_empty, addr_dead, addr_v018, addr_v017],
            &root,
            &id,
            "0.1.9",
            &hist_target,
        )
        .await;
        assert!(had_err, "dead node failure should be reported");
        assert!(hist_target.join("flashdesk-core-0.1.8.exe").is_file());
        assert!(hist_target.join("flashdesk-core-0.1.7.exe").is_file());

        let pack_19 = pack_release_with_root(
            &p19,
            "0.1.9",
            "1.0.0",
            "v19",
            &root,
            &hist_target,
            &out_target,
        )
        .unwrap();
        assert_eq!(pack_19.signed.manifest.deltas.len(), 2);

        task_empty.abort();
        task_v018.abort();
        task_v017.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn baseline_fetch_rejects_corrupted_chunk_without_leaving_temp_files() {
        use tokio::net::TcpListener;

        let dir = std::env::temp_dir().join(format!("flashdesk-corrupt-{}", Uuid::new_v4()));
        let hist = dir.join("hist");
        std::fs::create_dir_all(&hist).unwrap();

        let root = RootKeypair::generate();
        let root_pub = root.pubkey_bytes();
        let id = build_ephemeral_publish_identity(&root);

        let bin = vec![0x44u8; 32 * 1024];
        let p18 = dir.join("c18.exe");
        std::fs::write(&p18, &bin).unwrap();
        let pack = pack_release_with_root(
            &p18,
            "0.1.8",
            "1.0.0",
            "good manifest",
            &root,
            &dir.join("h_src"),
            &dir.join("o_src"),
        )
        .unwrap();
        let signed = pack.signed.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let nonce = [7u8; 32];
            write_frame(
                &mut stream,
                &bincode::serialize(&RelayHello {
                    server_version: 1,
                    server_nonce: nonce,
                })
                .unwrap(),
            )
            .await
            .unwrap();
            let raw_auth = read_frame(&mut stream).await.unwrap();
            let auth: RelayAuthRequest = bincode::deserialize(&raw_auth).unwrap();
            auth.verify(&root_pub, &nonce, &[], unix_now()).unwrap();
            write_frame(
                &mut stream,
                &bincode::serialize(&RelayAuthResponse::Ok).unwrap(),
            )
            .await
            .unwrap();

            // 1) Return valid signed manifest
            let _ = read_frame(&mut stream).await.unwrap();
            write_frame(
                &mut stream,
                &bincode::serialize(&UpdateServerMsg::Manifest(Some(signed.clone()))).unwrap(),
            )
            .await
            .unwrap();

            // 2) Return same-length but corrupted bytes for DownloadChunk
            let _ = read_frame(&mut stream).await.unwrap();
            let corrupted = vec![0x99u8; signed.manifest.full.size as usize];
            write_frame(
                &mut stream,
                &bincode::serialize(&UpdateServerMsg::ChunkData {
                    offset: 0,
                    data: corrupted,
                    total_size: signed.manifest.full.size,
                    eof: true,
                })
                .unwrap(),
            )
            .await
            .unwrap();
        });

        let err = fetch_online_baseline_from_relay(&addr, &root, &id, "0.1.9", &hist)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("SHA-256 mismatch"),
            "expected SHA-256 mismatch error, got {err}"
        );
        assert_eq!(std::fs::read_dir(&hist).unwrap().count(), 0);

        server_task.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
