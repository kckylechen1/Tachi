//! Online SQLite backup, managed snapshot listing, verified offline restore,
//! and scheduled retention pruning.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tachi_bootstrap::cli::BackupAction;

use crate::manifest::Manifest;
use crate::repair::inventory;
use crate::utils::{parse_env_bool, parse_env_u64, sync_parent_dir, write_json_file_owner_only};

pub const METADATA_FILENAME: &str = "metadata.json";
pub const DEFAULT_BACKUP_INTERVAL_SECS: u64 = 86_400;
pub const DEFAULT_BACKUP_MAX_COUNT: usize = 7;
pub const DEFAULT_BACKUP_MAX_AGE_DAYS: u64 = 30;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupStoreMetadata {
    pub label: String,
    pub filename: String,
    pub original_path: String,
    pub size_bytes: u64,
    pub schema_version: u32,
    pub verified: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupSnapshotMetadata {
    pub snapshot_id: String,
    pub timestamp: String,
    pub trigger: String,
    pub stores: Vec<BackupStoreMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupListEntry {
    pub snapshot_id: String,
    pub timestamp: String,
    pub label: String,
    pub size_bytes: u64,
    pub schema_version: u32,
    pub verified: bool,
    pub verification_status: String,
    pub path: String,
    pub original_path: String,
    pub trigger: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RestoreStoreResult {
    pub label: String,
    pub source_path: String,
    pub target_path: String,
    pub pre_restore_path: Option<String>,
    pub removed_sidecars: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RestoreReport {
    pub restored: Vec<RestoreStoreResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupScheduleConfig {
    pub enabled: bool,
    pub interval: Duration,
    pub max_count: Option<usize>,
    pub max_age_secs: Option<u64>,
}

impl BackupScheduleConfig {
    pub fn from_env() -> Self {
        let enabled_flag = parse_env_bool("TACHI_BACKUP_ENABLED").unwrap_or(true);
        let interval_secs =
            parse_env_u64("TACHI_BACKUP_INTERVAL_SECS").unwrap_or(DEFAULT_BACKUP_INTERVAL_SECS);
        let max_count_raw = parse_env_u64("TACHI_BACKUP_MAX_COUNT")
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(DEFAULT_BACKUP_MAX_COUNT);
        let max_age_days =
            parse_env_u64("TACHI_BACKUP_MAX_AGE_DAYS").unwrap_or(DEFAULT_BACKUP_MAX_AGE_DAYS);

        Self {
            enabled: enabled_flag && interval_secs > 0,
            interval: Duration::from_secs(interval_secs.max(1)),
            max_count: (max_count_raw > 0).then_some(max_count_raw),
            max_age_secs: (max_age_days > 0).then_some(max_age_days.saturating_mul(86_400)),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }
}

pub fn backups_root(app_home: &Path) -> PathBuf {
    app_home.join("backups")
}

fn ensure_owner_only_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn set_owner_only_file(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn load_manifest_for_home(app_home: &Path) -> Manifest {
    let manifest_path = if app_home.join("manifest.json").exists() {
        app_home.join("manifest.json")
    } else {
        Manifest::default_path(&dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
    };
    Manifest::load_or_empty(&manifest_path)
}

fn unique_snapshot_dir(root: &Path, now: jiff::Timestamp) -> (String, PathBuf) {
    let base = memcore::time_compat::compact_basic(now);
    let candidate = root.join(&base);
    if !candidate.exists() {
        return (base, candidate);
    }
    for suffix in 1..10_000u32 {
        let id = format!("{base}-{suffix}");
        let path = root.join(&id);
        if !path.exists() {
            return (id, path);
        }
    }
    let fallback = format!("{base}-{}", std::process::id());
    let path = root.join(&fallback);
    (fallback, path)
}

fn unique_pre_restore_path(target: &Path, now: jiff::Timestamp) -> PathBuf {
    let base_ts = memcore::time_compat::compact_basic(now);
    let first = sibling_with_suffix(target, &format!("pre_restore.{base_ts}"));
    if !first.exists() {
        return first;
    }
    for suffix in 1..10_000u32 {
        let candidate = sibling_with_suffix(target, &format!("pre_restore.{base_ts}-{suffix}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    sibling_with_suffix(
        target,
        &format!("pre_restore.{base_ts}-{}", std::process::id()),
    )
}

fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".");
    s.push(suffix);
    PathBuf::from(s)
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn sanitize_store_filename(label: &str, used: &mut HashSet<String>) -> String {
    let mut stem = String::with_capacity(label.len());
    let mut last_sep = false;
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            stem.push(ch);
            last_sep = false;
        } else if !last_sep {
            stem.push('_');
            last_sep = true;
        }
    }
    let stem = stem.trim_matches('_');
    let stem = if stem.is_empty() { "store" } else { stem };

    let first = format!("{stem}.db");
    if used.insert(first.clone()) {
        return first;
    }
    for idx in 2..10_000u32 {
        let candidate = format!("{stem}_{idx}.db");
        if used.insert(candidate.clone()) {
            return candidate;
        }
    }
    let fallback = format!("{stem}_{}.db", std::process::id());
    used.insert(fallback.clone());
    fallback
}

fn read_backup_schema_version(path: &Path) -> Result<u32, String> {
    let _ = memcore::db::enable_simple_auto_extension();
    memcore::db::register_sqlite_vec();
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|e| format!("open {} for schema version: {e}", path.display()))?;
    memcore::db::migrations::read_schema_version(&conn)
        .map_err(|e| format!("read schema version from {}: {e}", path.display()))
}

fn copy_file_owner_only_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    let tmp = sibling_with_suffix(dst, &format!("tmp.{}", std::process::id()));
    let copy_result = (|| -> std::io::Result<()> {
        let mut reader = std::fs::File::open(src)?;
        #[cfg(unix)]
        let mut writer = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?
        };
        #[cfg(not(unix))]
        let mut writer = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;

        std::io::copy(&mut reader, &mut writer)?;
        writer.flush()?;
        writer.sync_all()?;
        set_owner_only_file(&tmp)?;
        std::fs::rename(&tmp, dst)?;
        set_owner_only_file(dst)?;
        Ok(())
    })();

    if let Err(err) = copy_result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "copy {} to {}: {err}",
            src.display(),
            dst.display()
        ));
    }
    let _ = sync_parent_dir(dst);
    Ok(())
}

/// Create an online SQLite snapshot of manifest stores (all by default, or
/// filtered by `db_filter`).
pub fn create_backup(
    app_home: &Path,
    db_filter: Option<&str>,
    output_dir: Option<&Path>,
    trigger: &str,
) -> Result<(PathBuf, BackupSnapshotMetadata), String> {
    let manifest = load_manifest_for_home(app_home);
    let entries = inventory::select_dbs(&manifest, db_filter)?;
    if entries.is_empty() {
        return match db_filter {
            Some(filter) => Err(format!("no manifest DB matched '{filter}'")),
            None => Err("no Tachi stores found in manifest; run 'tachi manifest refresh' first".to_string()),
        };
    }

    let now = jiff::Timestamp::now();
    let (snapshot_id, snapshot_dir) = match output_dir {
        Some(dir) => {
            ensure_owner_only_dir(dir)
                .map_err(|e| format!("create backup directory {}: {e}", dir.display()))?;
            let id = dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| memcore::time_compat::compact_basic(now));
            (id, dir.to_path_buf())
        }
        None => {
            let root = backups_root(app_home);
            ensure_owner_only_dir(&root)
                .map_err(|e| format!("create backups root {}: {e}", root.display()))?;
            let (id, dir) = unique_snapshot_dir(&root, now);
            ensure_owner_only_dir(&dir)
                .map_err(|e| format!("create snapshot directory {}: {e}", dir.display()))?;
            (id, dir)
        }
    };

    let mut used_names = HashSet::new();
    let mut stores = Vec::with_capacity(entries.len());

    for entry in &entries {
        let label = inventory::label_for(entry);
        let filename = sanitize_store_filename(&label, &mut used_names);
        let final_path = snapshot_dir.join(&filename);
        let tmp_path = snapshot_dir.join(format!("{filename}.tmp.{}", std::process::id()));

        let src_path = PathBuf::from(&entry.path);
        let step_result = (|| -> Result<BackupStoreMetadata, String> {
            memcore::db::online_backup_file(&src_path, &tmp_path).map_err(|e| {
                format!(
                    "online backup failed for {} ({}): {e}",
                    label,
                    src_path.display()
                )
            })?;
            memcore::db::quick_check_file(&tmp_path)
                .map_err(|e| format!("snapshot verification failed for {label}: {e}"))?;
            let schema_version = read_backup_schema_version(&tmp_path)?;
            set_owner_only_file(&tmp_path)
                .map_err(|e| format!("set permissions on {}: {e}", tmp_path.display()))?;
            let size_bytes = std::fs::metadata(&tmp_path)
                .map_err(|e| format!("stat {}: {e}", tmp_path.display()))?
                .len();
            std::fs::rename(&tmp_path, &final_path).map_err(|e| {
                format!(
                    "finalize snapshot {} -> {}: {e}",
                    tmp_path.display(),
                    final_path.display()
                )
            })?;
            set_owner_only_file(&final_path)
                .map_err(|e| format!("set permissions on {}: {e}", final_path.display()))?;
            let _ = sync_parent_dir(&final_path);

            Ok(BackupStoreMetadata {
                label: label.clone(),
                filename,
                original_path: entry.path.clone(),
                size_bytes,
                schema_version,
                verified: true,
            })
        })();

        match step_result {
            Ok(meta) => stores.push(meta),
            Err(err) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(err);
            }
        }
    }

    let metadata = BackupSnapshotMetadata {
        snapshot_id,
        timestamp: memcore::time_compat::secs_z(now),
        trigger: trigger.to_string(),
        stores,
    };

    let metadata_path = snapshot_dir.join(METADATA_FILENAME);
    let value = serde_json::to_value(&metadata)
        .map_err(|e| format!("serialize backup metadata: {e}"))?;
    write_json_file_owner_only(&metadata_path, &value)?;

    Ok((snapshot_dir, metadata))
}

fn load_managed_snapshots(
    app_home: &Path,
) -> Result<Vec<(PathBuf, BackupSnapshotMetadata)>, String> {
    let root = backups_root(app_home);
    if !root.exists() {
        return Ok(Vec::new());
    }

    let mut snapshots = Vec::new();
    let entries = std::fs::read_dir(&root)
        .map_err(|e| format!("read backups directory {}: {e}", root.display()))?;
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let meta_path = dir.join(METADATA_FILENAME);
        if !meta_path.is_file() {
            continue;
        }
        let raw = match std::fs::read_to_string(&meta_path) {
            Ok(raw) => raw,
            Err(_) => continue,
        };
        let meta: BackupSnapshotMetadata = match serde_json::from_str(&raw) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        snapshots.push((dir, meta));
    }

    // Newest first by RFC 3339 timestamp, then snapshot_id.
    snapshots.sort_by(|a, b| {
        b.1.timestamp
            .cmp(&a.1.timestamp)
            .then_with(|| b.1.snapshot_id.cmp(&a.1.snapshot_id))
    });

    Ok(snapshots)
}

/// List all managed snapshots under `TACHI_HOME/backups`, sorted newest first.
pub fn list_backups(app_home: &Path) -> Result<Vec<BackupListEntry>, String> {
    let snapshots = load_managed_snapshots(app_home)?;
    let mut rows = Vec::new();

    for (dir, meta) in snapshots {
        for store in meta.stores {
            let file_path = dir.join(&store.filename);
            let (verified, verification_status, size_bytes) = if !file_path.exists() {
                (false, "missing".to_string(), store.size_bytes)
            } else {
                let actual_size = std::fs::metadata(&file_path)
                    .map(|m| m.len())
                    .unwrap_or(store.size_bytes);
                match memcore::db::quick_check_file(&file_path) {
                    Ok(()) => (true, "ok".to_string(), actual_size),
                    Err(_) => (false, "corrupt".to_string(), actual_size),
                }
            };
            rows.push(BackupListEntry {
                snapshot_id: meta.snapshot_id.clone(),
                timestamp: meta.timestamp.clone(),
                label: store.label,
                size_bytes,
                schema_version: store.schema_version,
                verified,
                verification_status,
                path: file_path.to_string_lossy().to_string(),
                original_path: store.original_path,
                trigger: meta.trigger.clone(),
            });
        }
    }

    Ok(rows)
}

struct RestoreTarget {
    label: String,
    source_path: PathBuf,
    target_path: PathBuf,
}

fn resolve_restore_targets(
    app_home: &Path,
    snapshot: &Path,
    db_filter: Option<&str>,
) -> Result<Vec<RestoreTarget>, String> {
    // Allow either an explicit path or a snapshot ID under TACHI_HOME/backups/<id>.
    let resolved_path = if snapshot.exists() {
        snapshot.to_path_buf()
    } else {
        let managed = backups_root(app_home).join(snapshot);
        if managed.exists() {
            managed
        } else {
            return Err(format!(
                "backup snapshot '{}' not found (checked path and {})",
                snapshot.display(),
                managed.display()
            ));
        }
    };

    if resolved_path.is_dir() {
        let meta_path = resolved_path.join(METADATA_FILENAME);
        let raw = std::fs::read_to_string(&meta_path).map_err(|e| {
            format!(
                "snapshot directory {} is missing {}: {e}",
                resolved_path.display(),
                METADATA_FILENAME
            )
        })?;
        let meta: BackupSnapshotMetadata = serde_json::from_str(&raw)
            .map_err(|e| format!("parse {}: {e}", meta_path.display()))?;

        let mut targets = Vec::new();
        for store in meta.stores {
            if let Some(filter) = db_filter {
                let want = filter.trim();
                let matches_label = store.label.eq_ignore_ascii_case(want);
                let matches_path = store.original_path == want;
                if !matches_label && !matches_path {
                    continue;
                }
            }
            targets.push(RestoreTarget {
                label: store.label,
                source_path: resolved_path.join(&store.filename),
                target_path: PathBuf::from(&store.original_path),
            });
        }
        if targets.is_empty() {
            return Err(match db_filter {
                Some(filter) => format!(
                    "no store matching '{filter}' in snapshot {}",
                    resolved_path.display()
                ),
                None => format!("snapshot {} contains no stores", resolved_path.display()),
            });
        }
        return Ok(targets);
    }

    // Single .db file path.
    let sibling_meta = resolved_path
        .parent()
        .map(|p| p.join(METADATA_FILENAME))
        .filter(|p| p.is_file())
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str::<BackupSnapshotMetadata>(&raw).ok());

    let matched_store = sibling_meta.and_then(|meta| {
        let file_name = resolved_path.file_name()?.to_string_lossy();
        meta.stores.into_iter().find(|s| s.filename == file_name)
    });

    if let Some(filter) = db_filter {
        let manifest = load_manifest_for_home(app_home);
        let entry = inventory::resolve_one(&manifest, filter)?.ok_or_else(|| {
            format!("no unique manifest DB matched '{filter}' for restore target")
        })?;
        return Ok(vec![RestoreTarget {
            label: inventory::label_for(&entry),
            source_path: resolved_path,
            target_path: PathBuf::from(entry.path),
        }]);
    }

    if let Some(store) = matched_store {
        return Ok(vec![RestoreTarget {
            label: store.label,
            source_path: resolved_path,
            target_path: PathBuf::from(store.original_path),
        }]);
    }

    Err(format!(
        "cannot determine restore target for {} without sibling {} — pass --db <LABEL>",
        resolved_path.display(),
        METADATA_FILENAME
    ))
}

/// Verify backup integrity with `PRAGMA quick_check(1)` and restore offline.
///
/// Refuses to run while any Tachi daemon lock holds a live PID. Never deletes
/// existing `.pre_restore` copies.
pub fn restore_backup(
    app_home: &Path,
    snapshot: &Path,
    db_filter: Option<&str>,
) -> Result<RestoreReport, String> {
    if inventory::daemon_alive(app_home) {
        return Err(
            "refusing to restore while a Tachi daemon is running; stop the daemon first (e.g. 'tachi daemon kill' or your service manager)"
                .to_string(),
        );
    }

    let targets = resolve_restore_targets(app_home, snapshot, db_filter)?;

    // Pre-flight verification: check EVERY backup file before touching any live store.
    for target in &targets {
        if !target.source_path.is_file() {
            return Err(format!(
                "backup file {} for '{}' does not exist",
                target.source_path.display(),
                target.label
            ));
        }
        memcore::db::quick_check_file(&target.source_path).map_err(|e| {
            format!(
                "backup integrity check failed for '{}' ({}); live store left untouched: {e}",
                target.label,
                target.source_path.display()
            )
        })?;
    }

    let now = jiff::Timestamp::now();
    let mut restored = Vec::with_capacity(targets.len());

    for target in targets {
        if let Some(parent) = target.target_path.parent() {
            ensure_owner_only_dir(parent)
                .map_err(|e| format!("create target directory {}: {e}", parent.display()))?;
        }

        // Stage the verified backup in the target's parent directory for atomic rename.
        let staged_path =
            sibling_with_suffix(&target.target_path, &format!("restore_tmp.{}", std::process::id()));
        let stage_res = copy_file_owner_only_atomic(&target.source_path, &staged_path);
        if let Err(err) = stage_res {
            let _ = std::fs::remove_file(&staged_path);
            return Err(format!(
                "stage verified backup for '{}': {err}",
                target.label
            ));
        }

        // Preserve the existing live DB as `<db>.pre_restore.<timestamp>`.
        let pre_restore_path = if target.target_path.exists() {
            let safety_path = unique_pre_restore_path(&target.target_path, now);
            if let Err(err) = copy_file_owner_only_atomic(&target.target_path, &safety_path) {
                let _ = std::fs::remove_file(&staged_path);
                return Err(format!(
                    "create pre-restore safety copy for '{}': {err}",
                    target.label
                ));
            }
            Some(safety_path)
        } else {
            None
        };

        // Remove stale `-wal` and `-shm` sidecars before moving the restored DB into place.
        let mut removed_sidecars = Vec::new();
        for suffix in ["-wal", "-shm"] {
            let sidecar = sidecar_path(&target.target_path, suffix);
            if sidecar.exists() {
                if let Err(err) = std::fs::remove_file(&sidecar) {
                    let _ = std::fs::remove_file(&staged_path);
                    return Err(format!(
                        "remove stale sidecar {}: {err}",
                        sidecar.display()
                    ));
                }
                removed_sidecars.push(sidecar.to_string_lossy().to_string());
            }
        }

        if let Err(err) = std::fs::rename(&staged_path, &target.target_path) {
            let _ = std::fs::remove_file(&staged_path);
            return Err(format!(
                "atomically replace {}: {err}",
                target.target_path.display()
            ));
        }
        let _ = set_owner_only_file(&target.target_path);
        let _ = sync_parent_dir(&target.target_path);

        restored.push(RestoreStoreResult {
            label: target.label,
            source_path: target.source_path.to_string_lossy().to_string(),
            target_path: target.target_path.to_string_lossy().to_string(),
            pre_restore_path: pre_restore_path.map(|p| p.to_string_lossy().to_string()),
            removed_sidecars,
        });
    }

    Ok(RestoreReport { restored })
}

/// Prune managed backup snapshots under `TACHI_HOME/backups/` that exceed
/// `max_count` or `max_age_secs`, using `memcore::db::select_expired_backups`.
pub fn prune_managed_backups(
    app_home: &Path,
    max_count: Option<usize>,
    max_age_secs: Option<u64>,
    now: jiff::Timestamp,
) -> Result<Vec<PathBuf>, String> {
    let snapshots = load_managed_snapshots(app_home)?;
    let items: Vec<(PathBuf, Option<jiff::Timestamp>)> = snapshots
        .into_iter()
        .map(|(dir, meta)| {
            let parsed_ts = meta.timestamp.parse::<jiff::Timestamp>().ok();
            (dir, parsed_ts)
        })
        .collect();

    let expired_indices =
        memcore::db::select_expired_backups(&items, max_count, max_age_secs, now);
    let mut removed = Vec::with_capacity(expired_indices.len());
    for idx in expired_indices {
        let dir = &items[idx].0;
        if let Err(err) = std::fs::remove_dir_all(dir) {
            return Err(format!(
                "prune expired backup snapshot {}: {err}",
                dir.display()
            ));
        }
        removed.push(dir.clone());
    }
    Ok(removed)
}

/// Execute one scheduled backup tick: snapshot all manifest stores and prune
/// expired managed snapshots according to `config`.
pub fn run_scheduled_backup_tick(
    app_home: &Path,
    config: &BackupScheduleConfig,
) -> Result<Option<(PathBuf, usize, usize)>, String> {
    let manifest = load_manifest_for_home(app_home);
    let entries = inventory::select_dbs(&manifest, None)?;
    if entries.is_empty() {
        return Ok(None);
    }

    let (snapshot_dir, metadata) = create_backup(app_home, None, None, "scheduled")?;
    let pruned = prune_managed_backups(
        app_home,
        config.max_count,
        config.max_age_secs,
        jiff::Timestamp::now(),
    )?;
    Ok(Some((snapshot_dir, metadata.stores.len(), pruned.len())))
}

/// CLI entrypoint for `tachi backup <create|list|restore>`.
pub fn run_backup_command(
    action: BackupAction,
    app_home: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        BackupAction::Create { db, output, json } => {
            let (snapshot_dir, metadata) =
                create_backup(app_home, db.as_deref(), output.as_deref(), "manual")?;
            if json {
                let payload = serde_json::json!({
                    "snapshot_dir": snapshot_dir.to_string_lossy(),
                    "snapshot_id": metadata.snapshot_id,
                    "timestamp": metadata.timestamp,
                    "trigger": metadata.trigger,
                    "stores": metadata.stores,
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!(
                    "Backup created: {} ({} store(s))",
                    snapshot_dir.display(),
                    metadata.stores.len()
                );
                for store in &metadata.stores {
                    println!(
                        "  - {} -> {} ({} bytes, schema v{}, verified={})",
                        store.label,
                        store.filename,
                        store.size_bytes,
                        store.schema_version,
                        store.verified
                    );
                }
            }
            Ok(())
        }
        BackupAction::List { json } => {
            let entries = list_backups(app_home)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else if entries.is_empty() {
                println!("No managed backups found in {}", backups_root(app_home).display());
            } else {
                println!(
                    "{:<22} {:<24} {:>12} {:>8} {:<10} {}",
                    "TIMESTAMP", "LABEL", "SIZE", "SCHEMA", "STATUS", "SNAPSHOT"
                );
                for entry in &entries {
                    println!(
                        "{:<22} {:<24} {:>12} {:>8} {:<10} {}",
                        entry.timestamp,
                        entry.label,
                        entry.size_bytes,
                        format!("v{}", entry.schema_version),
                        entry.verification_status,
                        entry.snapshot_id
                    );
                }
            }
            Ok(())
        }
        BackupAction::Restore { snapshot, db, json } => {
            let report = restore_backup(app_home, &snapshot, db.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Restore completed ({} store(s)):",
                    report.restored.len()
                );
                for item in &report.restored {
                    println!("  - {} -> {}", item.label, item.target_path);
                    if let Some(pre) = &item.pre_restore_path {
                        println!("      pre-restore safety copy: {pre}");
                    }
                    if !item.removed_sidecars.is_empty() {
                        println!(
                            "      cleared stale sidecars: {}",
                            item.removed_sidecars.join(", ")
                        );
                    }
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{DbEntry, DbRole};

    fn make_tachi_store(path: &Path, marker: &str) -> memcore::MemoryStore {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let store = memcore::MemoryStore::open(&path.to_string_lossy()).unwrap();
        store
            .set_state("backup_test", "marker", marker)
            .unwrap();
        store
    }

    fn write_manifest(app_home: &Path, entries: Vec<DbEntry>) {
        let manifest = Manifest {
            schema_version: crate::manifest::MANIFEST_SCHEMA_VERSION,
            generated_at: memcore::time_compat::secs_z(jiff::Timestamp::now()),
            comment: "test manifest".to_string(),
            dbs: entries,
        };
        let path = app_home.join("manifest.json");
        std::fs::write(path, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
    }

    fn db_entry(path: &Path, role: DbRole, scope_hint: &str) -> DbEntry {
        DbEntry {
            path: path.to_string_lossy().to_string(),
            role,
            owner: "tachi".to_string(),
            schema_kind: "tachi".to_string(),
            vec_enabled: true,
            allow_write: true,
            last_doctor_at: String::new(),
            last_classification: "healthy".to_string(),
            scope_hint: scope_hint.to_string(),
            notes: String::new(),
            aliases: Vec::new(),
        }
    }

    #[test]
    fn online_backup_create_all_and_single_store_with_live_wal_writer() {
        let tmp = tempfile::tempdir().unwrap();
        let app_home = tmp.path();
        let global_path = app_home.join("global").join("tachi-memory.db");
        let project_path = app_home.join("projects").join("demo").join("tachi-memory.db");

        // Keep live WAL connections open while taking online backups.
        let global_store = make_tachi_store(&global_path, "v1-global");
        let project_store = make_tachi_store(&project_path, "v1-project");
        write_manifest(
            app_home,
            vec![
                db_entry(&global_path, DbRole::Global, "global"),
                db_entry(&project_path, DbRole::Project, "project:demo"),
            ],
        );

        let (snapshot_dir, meta) = create_backup(app_home, None, None, "manual").unwrap();
        assert_eq!(meta.stores.len(), 2);
        assert!(snapshot_dir.join(METADATA_FILENAME).is_file());
        for store_meta in &meta.stores {
            let file_path = snapshot_dir.join(&store_meta.filename);
            assert!(file_path.is_file());
            assert!(store_meta.size_bytes > 0);
            assert!(store_meta.schema_version > 0);
            assert!(store_meta.verified);
            memcore::db::quick_check_file(&file_path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let file_mode = std::fs::metadata(&file_path).unwrap().permissions().mode() & 0o777;
                assert_eq!(file_mode, 0o600);
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&snapshot_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            let meta_mode = std::fs::metadata(snapshot_dir.join(METADATA_FILENAME))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(meta_mode, 0o600);
        }

        // Single-store selection via --db global.
        let custom_out = tmp.path().join("custom-out");
        let (single_dir, single_meta) =
            create_backup(app_home, Some("global"), Some(&custom_out), "manual").unwrap();
        assert_eq!(single_dir, custom_out);
        assert_eq!(single_meta.stores.len(), 1);
        assert_eq!(single_meta.stores[0].label, "global");

        // Live stores are still usable after online backup.
        global_store
            .set_state("backup_test", "marker", "v2-global")
            .unwrap();
        project_store
            .set_state("backup_test", "marker", "v2-project")
            .unwrap();
    }

    #[test]
    fn list_backups_sorts_newest_first_with_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let app_home = tmp.path();
        let global_path = app_home.join("global").join("tachi-memory.db");
        let _store = make_tachi_store(&global_path, "initial");
        write_manifest(app_home, vec![db_entry(&global_path, DbRole::Global, "global")]);

        let (dir1, _) = create_backup(app_home, None, None, "manual").unwrap();
        let (dir2, _) = create_backup(app_home, None, None, "scheduled").unwrap();

        // Rewrite timestamps deterministically so ordering is unambiguous.
        let mut m1: BackupSnapshotMetadata =
            serde_json::from_str(&std::fs::read_to_string(dir1.join(METADATA_FILENAME)).unwrap())
                .unwrap();
        m1.timestamp = "2026-01-01T00:00:00Z".to_string();
        std::fs::write(
            dir1.join(METADATA_FILENAME),
            serde_json::to_string_pretty(&m1).unwrap(),
        )
        .unwrap();

        let mut m2: BackupSnapshotMetadata =
            serde_json::from_str(&std::fs::read_to_string(dir2.join(METADATA_FILENAME)).unwrap())
                .unwrap();
        m2.timestamp = "2026-01-02T00:00:00Z".to_string();
        std::fs::write(
            dir2.join(METADATA_FILENAME),
            serde_json::to_string_pretty(&m2).unwrap(),
        )
        .unwrap();

        let listed = list_backups(app_home).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].timestamp, "2026-01-02T00:00:00Z");
        assert_eq!(listed[0].trigger, "scheduled");
        assert_eq!(listed[0].verification_status, "ok");
        assert!(listed[0].verified);
        assert_eq!(listed[1].timestamp, "2026-01-01T00:00:00Z");
        assert_eq!(listed[1].label, "global");
    }

    #[test]
    fn restore_refuses_while_daemon_lock_holds_live_pid() {
        let tmp = tempfile::tempdir().unwrap();
        let app_home = tmp.path();
        let global_path = app_home.join("global").join("tachi-memory.db");
        let _store = make_tachi_store(&global_path, "v1");
        write_manifest(app_home, vec![db_entry(&global_path, DbRole::Global, "global")]);

        let (snapshot_dir, _) = create_backup(app_home, None, None, "manual").unwrap();
        // Simulate an active scoped daemon lock with our own live PID.
        std::fs::write(
            app_home.join("daemon-deadbeef1234.lock"),
            format!("{}\n", std::process::id()),
        )
        .unwrap();

        let err = restore_backup(app_home, &snapshot_dir, None).unwrap_err();
        assert!(
            err.contains("stop the daemon first"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn restore_rejects_corrupted_backup_and_leaves_live_store_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let app_home = tmp.path();
        let global_path = app_home.join("global").join("tachi-memory.db");
        {
            let _store = make_tachi_store(&global_path, "live-good");
        }
        write_manifest(app_home, vec![db_entry(&global_path, DbRole::Global, "global")]);

        let corrupt_file = tmp.path().join("corrupt.db");
        std::fs::write(&corrupt_file, b"not a valid sqlite database at all").unwrap();

        let err = restore_backup(app_home, &corrupt_file, Some("global")).unwrap_err();
        assert!(
            err.contains("integrity check failed"),
            "unexpected error: {err}"
        );

        let store = memcore::MemoryStore::open(&global_path.to_string_lossy()).unwrap();
        assert_eq!(
            store
                .get_state_kv("backup_test", "marker")
                .unwrap()
                .map(|(v, _)| v)
                .as_deref(),
            Some("live-good")
        );
    }

    #[test]
    fn restore_creates_pre_restore_copy_clears_sidecars_and_restores_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let app_home = tmp.path();
        let global_path = app_home.join("global").join("tachi-memory.db");
        {
            let store = make_tachi_store(&global_path, "before-mutation");
            write_manifest(app_home, vec![db_entry(&global_path, DbRole::Global, "global")]);
            // Online backup while store is open.
            let _ = create_backup(app_home, None, None, "manual").unwrap();
            // Mutate after backup.
            store
                .set_state("backup_test", "marker", "after-mutation")
                .unwrap();
        }

        // Plant stale -wal and -shm sidecars and an existing .pre_restore copy.
        let wal = sidecar_path(&global_path, "-wal");
        let shm = sidecar_path(&global_path, "-shm");
        std::fs::write(&wal, b"stale wal").unwrap();
        std::fs::write(&shm, b"stale shm").unwrap();
        let existing_pre = sibling_with_suffix(&global_path, "pre_restore.20250101T000000Z");
        std::fs::write(&existing_pre, b"existing safety copy").unwrap();

        let listed = list_backups(app_home).unwrap();
        let snapshot_id = PathBuf::from(&listed[0].snapshot_id);
        let report = restore_backup(app_home, &snapshot_id, None).unwrap();
        assert_eq!(report.restored.len(), 1);
        let pre_path = PathBuf::from(report.restored[0].pre_restore_path.as_ref().unwrap());
        assert!(pre_path.is_file());
        assert!(existing_pre.is_file(), "must never delete existing .pre_restore copies");
        assert!(!wal.exists(), "stale -wal sidecar must be removed");
        assert!(!shm.exists(), "stale -shm sidecar must be removed");

        // Verify restored DB contains pre-mutation state.
        let restored_store = memcore::MemoryStore::open(&global_path.to_string_lossy()).unwrap();
        assert_eq!(
            restored_store
                .get_state_kv("backup_test", "marker")
                .unwrap()
                .map(|(v, _)| v)
                .as_deref(),
            Some("before-mutation")
        );
    }

    #[test]
    fn scheduled_backup_tick_prunes_by_count_and_age() {
        let tmp = tempfile::tempdir().unwrap();
        let app_home = tmp.path();
        let global_path = app_home.join("global").join("tachi-memory.db");
        let _store = make_tachi_store(&global_path, "scheduled-data");
        write_manifest(app_home, vec![db_entry(&global_path, DbRole::Global, "global")]);

        // Create 3 snapshots and backdate the oldest one by 60 days.
        let (d1, _) = create_backup(app_home, None, None, "scheduled").unwrap();
        let (d2, _) = create_backup(app_home, None, None, "scheduled").unwrap();
        let (d3, _) = create_backup(app_home, None, None, "scheduled").unwrap();

        let now = jiff::Timestamp::now();
        let old_ts = now
            .checked_sub(jiff::SignedDuration::from_secs(60 * 86_400))
            .unwrap();
        let mid_ts = now
            .checked_sub(jiff::SignedDuration::from_secs(2 * 86_400))
            .unwrap();
        let recent_ts = now
            .checked_sub(jiff::SignedDuration::from_secs(60))
            .unwrap();

        for (dir, ts) in [(&d1, old_ts), (&d2, mid_ts), (&d3, recent_ts)] {
            let meta_path = dir.join(METADATA_FILENAME);
            let mut m: BackupSnapshotMetadata =
                serde_json::from_str(&std::fs::read_to_string(&meta_path).unwrap()).unwrap();
            m.timestamp = memcore::time_compat::secs_z(ts);
            std::fs::write(&meta_path, serde_json::to_string_pretty(&m).unwrap()).unwrap();
        }

        // First prune by age only (30 days): removes d1, keeps d2 and d3.
        let pruned_age = prune_managed_backups(app_home, None, Some(30 * 86_400), now).unwrap();
        assert_eq!(pruned_age.len(), 1);
        assert!(!d1.exists());
        assert!(d2.exists());
        assert!(d3.exists());

        // Now run a scheduled tick with max_count = 2: creates a 3rd snapshot and prunes d2.
        let cfg = BackupScheduleConfig {
            enabled: true,
            interval: Duration::from_secs(60),
            max_count: Some(2),
            max_age_secs: Some(30 * 86_400),
        };
        let (new_dir, store_count, pruned_count) =
            run_scheduled_backup_tick(app_home, &cfg).unwrap().unwrap();
        assert_eq!(store_count, 1);
        assert_eq!(pruned_count, 1);
        assert!(new_dir.exists());
        assert!(d3.exists());
        assert!(!d2.exists());
    }
}
