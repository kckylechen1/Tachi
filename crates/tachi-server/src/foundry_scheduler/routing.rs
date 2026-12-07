use super::*;
use tachi_foundry::classify_foundry_route;

/// Decide how to route jobs found in `db_path`. The daemon's own global +
/// project DBs route via the existing `with_store_for_scope` path; any DB
/// under `tachi_home/projects/<name>/memory.db` routes as a named project;
/// everything else is currently treated as orphan.
pub(super) fn classify_route_in_home(
    entry: &crate::manifest::DbEntry,
    db_path: &Path,
    own_global: Option<&Path>,
    own_project: Option<&Path>,
    tachi_home: &Path,
) -> Route {
    let own_global_match = own_global == Some(db_path);
    let own_project_match = own_project == Some(db_path);
    let named_project = if own_global_match || own_project_match {
        None
    } else {
        crate::path_utils::named_project_from_path_in_home(Path::new(&entry.path), tachi_home)
            .or_else(|| crate::path_utils::named_project_for_db_path_in_home(db_path, tachi_home))
    };
    let path_route_eligible = entry.allow_write
        && entry.schema_kind == "tachi"
        && matches!(
            entry.role,
            DbRole::Agent | DbRole::Foundry | DbRole::Unknown
        );

    classify_foundry_route(
        own_global_match,
        own_project_match,
        named_project,
        path_route_eligible,
        &entry.scope_hint,
    )
}

/// Build a short label for logs / status. Prefers manifest-supplied
/// scope_hint, falls back to the parent dir + filename.
pub(super) fn manifest_label_for(db_path: &Path, scope_hint: &str) -> String {
    if !scope_hint.is_empty() {
        return scope_hint.to_string();
    }
    let file = db_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("?.db");
    let parent = db_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("?");
    format!("{parent}/{file}")
}

/// Cheap deterministic 64-bit hash of a path. Used only for startup
/// jitter; not security-sensitive.
pub(super) fn path_hash(p: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    p.hash(&mut h);
    h.finish()
}
