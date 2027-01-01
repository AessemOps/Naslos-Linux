//! Operations shared by the HTTP broker, the worker process and the
//! in-process test executor.

use crate::fsops::{self, OpError, OpResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum WorkerOp {
    ProbeRoot {
        dataset: String,
    },
    List {
        dataset: String,
        path: String,
        offset: usize,
        limit: usize,
    },
    Stat {
        dataset: String,
        path: String,
    },
    /// Re-open one indexed path under the user's worker before a search hit is
    /// returned (FR-RAG C3 live permission check). Optional expected metadata
    /// binds the check to the indexed file identity so a replaced file cannot
    /// surface the previously indexed snippet.
    CheckRead {
        dataset: String,
        path: String,
        #[serde(default)]
        expected_inode: Option<i64>,
        #[serde(default)]
        expected_size: Option<i64>,
        #[serde(default)]
        expected_mtime: Option<i64>,
        #[serde(default)]
        expected_ctime: Option<i64>,
    },
    Mkdir {
        dataset: String,
        path: String,
        name: String,
    },
    Rename {
        dataset: String,
        path: String,
        name: String,
    },
    Move {
        dataset: String,
        from_path: String,
        to_path: String,
    },
    Copy {
        dataset: String,
        from_path: String,
        to_path: String,
    },
    CopyTree {
        from_dataset: String,
        from_path: String,
        to_dataset: String,
        to_dir: String,
        to_name: String,
        staging_name: String,
        move_source: bool,
    },
    RemoveStaging {
        dataset: String,
        dir_path: String,
        staging_name: String,
    },
    DeleteTrash {
        dataset: String,
        path: String,
    },
    TrashList {
        dataset: String,
    },
    TrashRestore {
        dataset: String,
        id: String,
    },
    TrashEmpty {
        dataset: String,
    },
    UploadCreate {
        dataset: String,
        dir_path: String,
        part_name: String,
    },
    UploadResume {
        dataset: String,
        dir_path: String,
        part_name: String,
    },
    UploadWrite {
        dataset: String,
        dir_path: String,
        part_name: String,
        offset: u64,
        length: usize,
    },
    UploadCommit {
        dataset: String,
        dir_path: String,
        name: String,
        part_name: String,
        overwrite: bool,
    },
    UploadCancel {
        dataset: String,
        dir_path: String,
        part_name: String,
    },
    Download {
        dataset: String,
        path: String,
        offset: u64,
        length: u64,
        #[serde(default)]
        expected_inode: Option<u64>,
        #[serde(default)]
        expected_device: Option<u64>,
    },
    Zip {
        dataset: String,
        path: String,
        #[serde(default)]
        expected_inode: Option<u64>,
        #[serde(default)]
        expected_device: Option<u64>,
    },
}

impl WorkerOp {
    /// Dataset names this operation touches (used for the quiesce gate).
    pub fn datasets(&self) -> Vec<&str> {
        match self {
            WorkerOp::CopyTree {
                from_dataset,
                to_dataset,
                ..
            } => vec![from_dataset.as_str(), to_dataset.as_str()],
            WorkerOp::ProbeRoot { dataset }
            | WorkerOp::List { dataset, .. }
            | WorkerOp::Stat { dataset, .. }
            | WorkerOp::CheckRead { dataset, .. }
            | WorkerOp::Mkdir { dataset, .. }
            | WorkerOp::Rename { dataset, .. }
            | WorkerOp::Move { dataset, .. }
            | WorkerOp::Copy { dataset, .. }
            | WorkerOp::RemoveStaging { dataset, .. }
            | WorkerOp::DeleteTrash { dataset, .. }
            | WorkerOp::TrashList { dataset }
            | WorkerOp::TrashRestore { dataset, .. }
            | WorkerOp::TrashEmpty { dataset }
            | WorkerOp::UploadCreate { dataset, .. }
            | WorkerOp::UploadResume { dataset, .. }
            | WorkerOp::UploadWrite { dataset, .. }
            | WorkerOp::UploadCommit { dataset, .. }
            | WorkerOp::UploadCancel { dataset, .. }
            | WorkerOp::Download { dataset, .. }
            | WorkerOp::Zip { dataset, .. } => vec![dataset.as_str()],
        }
    }

    pub fn requires_body(&self) -> bool {
        matches!(self, WorkerOp::UploadWrite { .. })
    }

    pub fn is_stream(&self) -> bool {
        matches!(self, WorkerOp::Download { .. } | WorkerOp::Zip { .. })
    }
}

/// Execute a JSON-returning operation (in the already-dropped worker or in the
/// in-process test executor).
pub fn execute_json(datasets_root: &Path, op: &WorkerOp, body: &[u8]) -> OpResult<Value> {
    match op {
        WorkerOp::ProbeRoot { dataset } => {
            let accessible = crate::worker::probe_open_root(datasets_root, dataset);
            match accessible {
                Ok(v) => Ok(json!({ "accessible": v })),
                Err(e) => Err(OpError::bad_request(e)),
            }
        }
        WorkerOp::List {
            dataset,
            path,
            offset,
            limit,
        } => to_value(&fsops::list(datasets_root, dataset, path, *offset, *limit)?),
        WorkerOp::Stat { dataset, path } => {
            to_value(&fsops::stat_entry(datasets_root, dataset, path)?)
        }
        WorkerOp::CheckRead {
            dataset,
            path,
            expected_inode,
            expected_size,
            expected_mtime,
            expected_ctime,
        } => {
            let readable = fsops::check_readable(
                datasets_root,
                dataset,
                path,
                *expected_inode,
                *expected_size,
                *expected_mtime,
                *expected_ctime,
            )?;
            Ok(json!({ "readable": readable }))
        }
        WorkerOp::Mkdir {
            dataset,
            path,
            name,
        } => {
            fsops::mkdir(datasets_root, dataset, path, name)?;
            Ok(json!({ "ok": true }))
        }
        WorkerOp::Rename {
            dataset,
            path,
            name,
        } => {
            fsops::rename_in_place(datasets_root, dataset, path, name)?;
            Ok(json!({ "ok": true }))
        }
        WorkerOp::Move {
            dataset,
            from_path,
            to_path,
        } => {
            fsops::move_within_dataset(datasets_root, dataset, from_path, to_path)?;
            Ok(json!({ "ok": true }))
        }
        WorkerOp::Copy {
            dataset,
            from_path,
            to_path,
        } => to_value(&fsops::copy_within_dataset(
            datasets_root,
            dataset,
            from_path,
            to_path,
        )?),
        WorkerOp::CopyTree {
            from_dataset,
            from_path,
            to_dataset,
            to_dir,
            to_name,
            staging_name,
            move_source,
        } => to_value(&fsops::copy_between_datasets(
            datasets_root,
            from_dataset,
            from_path,
            to_dataset,
            to_dir,
            to_name,
            staging_name,
            *move_source,
        )?),
        WorkerOp::RemoveStaging {
            dataset,
            dir_path,
            staging_name,
        } => {
            fsops::remove_staging(datasets_root, dataset, dir_path, staging_name)?;
            Ok(json!({ "ok": true }))
        }
        WorkerOp::DeleteTrash { dataset, path } => {
            to_value(&fsops::delete_to_trash(datasets_root, dataset, path)?)
        }
        WorkerOp::TrashList { dataset } => to_value(&fsops::list_trash(datasets_root, dataset)?),
        WorkerOp::TrashRestore { dataset, id } => {
            to_value(&fsops::restore_trash(datasets_root, dataset, id)?)
        }
        WorkerOp::TrashEmpty { dataset } => {
            let removed = fsops::empty_trash(datasets_root, dataset)?;
            Ok(json!({ "removed": removed }))
        }
        WorkerOp::UploadCreate {
            dataset,
            dir_path,
            part_name,
        } => to_value(&fsops::upload_create(
            datasets_root,
            dataset,
            dir_path,
            part_name,
        )?),
        WorkerOp::UploadResume {
            dataset,
            dir_path,
            part_name,
        } => to_value(&fsops::upload_resume(
            datasets_root,
            dataset,
            dir_path,
            part_name,
        )?),
        WorkerOp::UploadWrite {
            dataset,
            dir_path,
            part_name,
            offset,
            length,
        } => {
            if body.len() != *length {
                return Err(OpError::bad_request("upload chunk body length mismatch"));
            }
            to_value(&fsops::upload_write(
                datasets_root,
                dataset,
                dir_path,
                part_name,
                *offset,
                body,
            )?)
        }
        WorkerOp::UploadCommit {
            dataset,
            dir_path,
            name,
            part_name,
            overwrite,
        } => {
            fsops::upload_commit(
                datasets_root,
                dataset,
                dir_path,
                name,
                part_name,
                *overwrite,
            )?;
            Ok(json!({ "ok": true }))
        }
        WorkerOp::UploadCancel {
            dataset,
            dir_path,
            part_name,
        } => {
            fsops::upload_cancel(datasets_root, dataset, dir_path, part_name)?;
            Ok(json!({ "ok": true }))
        }
        WorkerOp::Download { .. } | WorkerOp::Zip { .. } => Err(OpError::internal(
            "streaming operation cannot be executed as JSON",
        )),
    }
}

/// Execute a streaming operation, writing raw payload bytes to `out`.
pub fn execute_stream(
    datasets_root: &Path,
    op: &WorkerOp,
    out: &mut dyn std::io::Write,
) -> OpResult<()> {
    match op {
        WorkerOp::Download {
            dataset,
            path,
            offset,
            length,
            expected_inode,
            expected_device,
        } => {
            let fd = fsops::open_download_expected(
                datasets_root,
                dataset,
                path,
                *offset,
                *length,
                *expected_inode,
                *expected_device,
            )?;
            fsops::stream_fd(fd, *length, out)
        }
        WorkerOp::Zip {
            dataset,
            path,
            expected_inode,
            expected_device,
        } => fsops::prepare_zip_expected(
            datasets_root,
            dataset,
            path,
            *expected_inode,
            *expected_device,
        )?
        .write(out),
        _ => Err(OpError::internal("operation is not a stream")),
    }
}

fn to_value<T: Serialize>(value: &T) -> OpResult<Value> {
    serde_json::to_value(value).map_err(|e| OpError::internal(e.to_string()))
}
