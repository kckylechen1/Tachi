use serde_json::Value;
pub(crate) use tachi_runtime_core::fs_util::{sync_parent_dir, write_owner_only_file_atomic};

pub(crate) fn write_owner_only_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create parent dir: {e}"))?;
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        file.write_all(bytes)
            .map_err(|e| format!("write {}: {e}", path.display()))?;
        file.sync_all()
            .map_err(|e| format!("fsync {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
    }
    sync_parent_dir(path)?;
    Ok(())
}

pub(crate) fn write_run_status_file(
    run_dir: &std::path::Path,
    status: &Value,
) -> Result<(), String> {
    let body = serde_json::to_vec_pretty(status).map_err(|e| format!("serialize json: {e}"))?;
    write_owner_only_file_atomic(&run_dir.join("status.json"), &body)
}
