use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const FILE_CHUNK_SIZE: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_unix: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTreeFile {
    pub path: String,
    pub rel_dir: String,
    pub file_name: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FileMsg {
    ListDirReq {
        path: String,
    },
    ListDirResp {
        path: String,
        entries: Vec<FileEntry>,
        error: Option<String>,
    },
    UploadInit {
        transfer_id: Uuid,
        remote_dir: String,
        file_name: String,
        total_size: u64,
        file_sha256: [u8; 32],
    },
    UploadAck {
        transfer_id: Uuid,
        resume_offset: u64,
        already_complete: bool,
        saved_path: String,
        error: Option<String>,
    },
    FileChunk {
        transfer_id: Uuid,
        offset: u64,
        chunk_sha256: [u8; 32],
        data: Vec<u8>,
    },
    UploadComplete {
        transfer_id: Uuid,
    },
    DownloadReq {
        transfer_id: Uuid,
        remote_path: String,
        resume_offset: u64,
    },
    DownloadMeta {
        transfer_id: Uuid,
        file_name: String,
        total_size: u64,
        file_sha256: [u8; 32],
        resume_offset: u64,
        error: Option<String>,
    },
    DownloadComplete {
        transfer_id: Uuid,
    },
    TransferResult {
        transfer_id: Uuid,
        ok: bool,
        saved_path: String,
        error: Option<String>,
    },
    CancelTransfer {
        transfer_id: Uuid,
    },
    CreateDirReq {
        path: String,
    },
    CreateDirResp {
        path: String,
        ok: bool,
        error: Option<String>,
    },
    ScanDirTreeReq {
        path: String,
    },
    ScanDirTreeResp {
        path: String,
        files: Vec<RemoteTreeFile>,
        empty_dirs: Vec<String>,
        total_bytes: u64,
        skipped_symlinks: usize,
        error: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_msg_variant_indices_are_stable() {
        let msgs = [
            FileMsg::ListDirReq {
                path: String::new(),
            },
            FileMsg::ListDirResp {
                path: String::new(),
                entries: Vec::new(),
                error: None,
            },
            FileMsg::UploadInit {
                transfer_id: Uuid::nil(),
                remote_dir: String::new(),
                file_name: String::new(),
                total_size: 0,
                file_sha256: [0; 32],
            },
            FileMsg::UploadAck {
                transfer_id: Uuid::nil(),
                resume_offset: 0,
                already_complete: false,
                saved_path: String::new(),
                error: None,
            },
            FileMsg::FileChunk {
                transfer_id: Uuid::nil(),
                offset: 0,
                chunk_sha256: [0; 32],
                data: Vec::new(),
            },
            FileMsg::UploadComplete {
                transfer_id: Uuid::nil(),
            },
            FileMsg::DownloadReq {
                transfer_id: Uuid::nil(),
                remote_path: String::new(),
                resume_offset: 0,
            },
            FileMsg::DownloadMeta {
                transfer_id: Uuid::nil(),
                file_name: String::new(),
                total_size: 0,
                file_sha256: [0; 32],
                resume_offset: 0,
                error: None,
            },
            FileMsg::DownloadComplete {
                transfer_id: Uuid::nil(),
            },
            FileMsg::TransferResult {
                transfer_id: Uuid::nil(),
                ok: true,
                saved_path: String::new(),
                error: None,
            },
            FileMsg::CancelTransfer {
                transfer_id: Uuid::nil(),
            },
            FileMsg::CreateDirReq {
                path: String::new(),
            },
            FileMsg::CreateDirResp {
                path: String::new(),
                ok: true,
                error: None,
            },
            FileMsg::ScanDirTreeReq {
                path: String::new(),
            },
            FileMsg::ScanDirTreeResp {
                path: String::new(),
                files: Vec::new(),
                empty_dirs: Vec::new(),
                total_bytes: 0,
                skipped_symlinks: 0,
                error: None,
            },
        ];

        for (expected_idx, msg) in msgs.iter().enumerate() {
            let bytes = bincode::serialize(msg).unwrap();
            let idx = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
            assert_eq!(idx, expected_idx as u32, "FileMsg variant index drifted");
        }
    }
}
