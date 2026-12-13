pub mod holder;
pub mod registry;
pub mod scrap_ledger;
pub mod sweep;
pub mod tachi_clean;
pub mod target_clean;
#[cfg(test)]
mod test_support;
pub mod work_claim;
pub mod wt_clean;
pub mod wt_open;
pub mod wt_reconcile;

/// Best-effort logical bytes, excluding symlinks and unreadable entries.
pub(crate) fn observed_bytes(path: &std::path::Path) -> u64 {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if metadata.is_file() {
        return metadata.len();
    }
    if !metadata.is_dir() {
        return 0;
    }

    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| observed_bytes(&entry.path()))
        .sum()
}
