//! Portable multi-harness configuration bundle (`tachi.harness_bundle.v1`).
//!
//! Captures non-secret configuration assets across supported agent hosts
//! (`antigravity`, `codex`, `claude`, `zcode`, `agents`, `cursor`) into a single
//! immutable, integrity-checked JSON bundle that can cross machines via iCloud
//! Drive (`--to icloud` / `--from icloud`), AirDrop, SCP, or local directories.
//!
//! Credentials, OAuth tokens, and live SQLite databases are never packed;
//! allowlisted files (including UTF-16/Base64 payloads) pass a fail-closed
//! secret screen on both export and restore, and restore performs a full
//! no-clobber preflight with atomic backup snapshots under
//! `<home>/.tachi/backups/harness-bundle/<run_id>/`.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use super::instruction_sync::{
    check_existing_target_parents_no_symlink, is_sha256_hex, resolve_and_validate_home,
    screen_secrets, sha256_hex,
};

#[cfg(unix)]
use super::instruction_sync::{
    c_component, create_unique_dir_under_fd, fstat_at_nofollow, fstat_fingerprint_at,
    open_dir_nofollow, open_existing_sub_dir_at, open_sub_dir_at, readlink_at_bytes,
    FileFingerprint,
};

#[cfg(not(unix))]
use super::instruction_sync::ensure_safe_dir_under_home;

const BUNDLE_SCHEMA: &str = "tachi.harness_bundle.v1";
const PACK_REPORT_SCHEMA: &str = "tachi.harness.pack.v1";
const RESTORE_REPORT_SCHEMA: &str = "tachi.harness.restore.v1";
const RESTORE_RECEIPT_SCHEMA: &str = "tachi.harness_bundle_receipt.v1";
const CREDENTIAL_POLICY: &str = "excluded_by_design_use_vault";
const HOME_PLACEHOLDER: &str = "{{TACHI_HOME}}";
const BUNDLE_SUFFIX: &str = ".harness-bundle.json";
const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";

const MAX_BUNDLE_FILE_BYTES: u64 = 1024 * 1024;
const MAX_BUNDLE_TOTAL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_BUNDLE_JSON_BYTES: u64 = 32 * 1024 * 1024;
const MAX_BUNDLE_ENTRIES: usize = 2000;
const MAX_WALK_DEPTH: usize = 16;

pub(super) const BUNDLE_SUPPORTED_HOSTS: &[&str] = &[
    "antigravity",
    "codex",
    "claude",
    "zcode",
    "agents",
    "cursor",
];

struct HostSpec {
    host: &'static str,
    files: &'static [&'static str],
    dirs: &'static [&'static str],
    excluded_credential_files: &'static [&'static str],
}

const HOST_SPECS: &[HostSpec] = &[
    HostSpec {
        host: "antigravity",
        files: &[
            ".gemini/GEMINI.md",
            ".gemini/config/AGENTS.md",
            ".gemini/config/config.json",
            ".gemini/config/mcp_config.json",
            ".gemini/antigravity/mcp_config.json",
        ],
        dirs: &[
            ".gemini/config/plugins",
            ".gemini/config/skills",
            ".gemini/antigravity/global_skills",
            ".gemini/antigravity/global_workflows",
        ],
        excluded_credential_files: &[],
    },
    HostSpec {
        host: "codex",
        files: &[".codex/AGENTS.md", ".codex/config.toml"],
        dirs: &[
            ".codex/rules",
            ".codex/skills",
            ".codex/agents",
            ".codex/prompts",
        ],
        excluded_credential_files: &[".codex/auth.json"],
    },
    HostSpec {
        host: "claude",
        files: &[
            ".claude/CLAUDE.md",
            ".claude/AGENTS.md",
            ".claude/settings.json",
            ".claude/settings.local.json",
            ".claude/.mcp.json",
            ".claude/plugins/installed_plugins.json",
            ".claude/plugins/known_marketplaces.json",
        ],
        dirs: &[
            ".claude/agents",
            ".claude/commands",
            ".claude/rules",
            ".claude/skills",
        ],
        excluded_credential_files: &[],
    },
    HostSpec {
        host: "zcode",
        files: &[".zcode/AGENTS.md", ".zcode/v2/setting.json"],
        dirs: &[".zcode/agents", ".zcode/skills"],
        excluded_credential_files: &[
            ".zcode/v2/credentials.json",
            ".zcode/v2/provider_config.json",
            ".zcode/v2/config.json",
            ".zcode/v2/bot-config.v3.json",
        ],
    },
    HostSpec {
        host: "agents",
        files: &[
            ".agents/AGENTS.md",
            ".agents/constitution/core.md",
            ".agents/worker-contract.md",
        ],
        dirs: &[".agents/rules", ".agents/skills", ".agents/workflows"],
        excluded_credential_files: &[],
    },
    HostSpec {
        host: "cursor",
        files: &[],
        dirs: &[".cursor/rules"],
        excluded_credential_files: &[],
    },
];

const IGNORED_DIR_NAMES: &[&str] = &[
    ".git",
    ".system",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    "target",
    "dist",
    "build",
    ".cache",
    "cache",
    "logs",
    "tmp",
    "backups",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
];

const IGNORED_FILE_NAMES: &[&str] = &[".DS_Store", "Thumbs.db", "installation_id"];

const IGNORED_FILE_SUFFIXES: &[&str] = &[
    ".pyc",
    ".pyo",
    ".sqlite",
    ".sqlite-wal",
    ".sqlite-shm",
    ".sqlite3",
    ".sqlite3-wal",
    ".sqlite3-shm",
    ".db",
    ".db-wal",
    ".db-shm",
    ".db3",
    ".log",
    ".lock",
    ".tmp",
    ".bak",
];

const SECRET_FILE_BASENAMES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.production",
    ".env.development",
    "credentials.json",
    "auth.json",
    "secrets.json",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
];

const SECRET_FILE_SUFFIXES: &[&str] = &[".pem", ".key", ".p12", ".pfx", ".jks"];

const OWNER_ONLY_CONFIG_BASENAMES: &[&str] = &[
    "mcp_config.json",
    "config.json",
    "config.toml",
    "settings.json",
    "settings.local.json",
    ".mcp.json",
    "setting.json",
];

pub(super) struct PackOptions {
    pub(super) hosts: Vec<String>,
    pub(super) to: Option<String>,
    pub(super) output: Option<PathBuf>,
    pub(super) keep: usize,
    pub(super) skip_secret_files: bool,
    pub(super) excludes: Vec<String>,
    pub(super) home: Option<PathBuf>,
}

pub(super) struct RestoreOptions {
    pub(super) from: Option<String>,
    pub(super) hosts: Vec<String>,
    pub(super) excludes: Vec<String>,
    pub(super) home: Option<PathBuf>,
    pub(super) dry_run: bool,
    pub(super) adopt: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum EntryEncoding {
    Utf8,
    Base64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BundleEntry {
    host: String,
    rel_path: String,
    encoding: EntryEncoding,
    content: String,
    sha256: String,
    size_bytes: u64,
    executable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unix_mode: Option<u32>,
    templated_home: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin_symlink: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SkippedItem {
    host: String,
    rel_path: String,
    reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HarnessConfigBundle {
    schema_version: String,
    bundle_id: String,
    created_at: String,
    tachi_version: String,
    source_host: String,
    hosts: Vec<String>,
    credential_policy: String,
    entries: Vec<BundleEntry>,
    #[serde(default)]
    skipped: Vec<SkippedItem>,
    bundle_sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
struct BundleHeaderProbe {
    schema_version: String,
    bundle_id: String,
    created_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct HarnessPackReport {
    schema_version: String,
    generated_at: String,
    bundle_id: String,
    bundle_path: String,
    bundle_sha256: String,
    transport: String,
    source_host: String,
    home: String,
    hosts: Vec<String>,
    credential_policy: String,
    entry_count: usize,
    total_bytes: u64,
    host_counts: BTreeMap<String, usize>,
    skipped: Vec<SkippedItem>,
    pruned_bundles: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RestoreCondition {
    InSync,
    Create,
    ConflictExisting,
    ConflictSymlink {
        link_target: String,
        link_target_b64: String,
    },
}

impl RestoreCondition {
    fn as_str(&self) -> &'static str {
        match self {
            Self::InSync => "in_sync",
            Self::Create => "create",
            Self::ConflictExisting => "conflict_existing",
            Self::ConflictSymlink { .. } => "conflict_symlink",
        }
    }

    fn is_conflict(&self) -> bool {
        matches!(self, Self::ConflictExisting | Self::ConflictSymlink { .. })
    }
}

#[cfg(unix)]
type TargetFingerprint = FileFingerprint;

#[cfg(not(unix))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NonUnixFingerprint {
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
}

#[cfg(not(unix))]
type TargetFingerprint = NonUnixFingerprint;

#[derive(Debug, Clone)]
struct PlannedRestoreEntry {
    host: String,
    rel_path: String,
    target_path: PathBuf,
    rendered_bytes: Vec<u8>,
    rendered_sha256: String,
    executable: bool,
    desired_mode: u32,
    condition: RestoreCondition,
    preflight_fingerprint: Option<TargetFingerprint>,
}

#[derive(Debug, Clone, Serialize)]
struct RestoreEntryReport {
    host: String,
    rel_path: String,
    path: String,
    condition: String,
    action: String,
    bytes: u64,
    executable: bool,
    sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_symlink_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
struct RestoreSummary {
    entries: usize,
    in_sync: usize,
    create: usize,
    conflicts: usize,
    written: usize,
    adopted: usize,
    excluded: usize,
}

#[derive(Debug, Clone, Serialize)]
struct ReadinessCheck {
    host: String,
    status: String,
    detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct HarnessRestoreReport {
    schema_version: String,
    generated_at: String,
    bundle_id: String,
    bundle_path: String,
    bundle_sha256: String,
    source_host: String,
    bundle_created_at: String,
    home: String,
    hosts: Vec<String>,
    dry_run: bool,
    status: String,
    summary: RestoreSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    evicted_icloud_placeholders: Vec<String>,
    readiness: Vec<ReadinessCheck>,
    entries: Vec<RestoreEntryReport>,
}

#[derive(Debug, Clone, Serialize)]
struct SymlinkBackupRecord {
    rel_path: String,
    target: String,
    target_b64: String,
}

#[derive(Debug, Clone, Serialize)]
struct RestoreReceipt {
    schema_version: String,
    restored_at: String,
    bundle_id: String,
    bundle_path: String,
    bundle_sha256: String,
    source_host: String,
    home: String,
    hosts: Vec<String>,
    backup_dir: Option<String>,
    written_files: Vec<String>,
}

const MAX_BUNDLE_PATH_BYTES: usize = 1024;
const MAX_BUNDLE_PATH_DEPTH: usize = MAX_WALK_DEPTH + 6;

#[derive(Default)]
struct CaseCollisionTracker {
    files: BTreeMap<String, String>,
    dirs: BTreeSet<String>,
}

impl CaseCollisionTracker {
    fn check_and_insert(&mut self, rel_path: &str) -> Result<(), String> {
        let folded = rel_path.to_lowercase();
        if let Some(prev) = self.files.get(&folded) {
            return Err(format!(
                "case-colliding bundle paths '{prev}' and '{rel_path}' cannot portably coexist across filesystems"
            ));
        }
        if self.dirs.contains(&folded) {
            return Err(format!(
                "case-colliding bundle file '{rel_path}' and existing ancestor directory cannot portably coexist across filesystems"
            ));
        }
        for (idx, ch) in folded.char_indices() {
            if ch == '/' {
                let dir_prefix = &folded[..idx];
                if let Some(prev_file) = self.files.get(dir_prefix) {
                    return Err(format!(
                        "case-colliding ancestor directory of '{rel_path}' and file '{prev_file}' cannot portably coexist across filesystems"
                    ));
                }
            }
        }
        for (idx, ch) in folded.char_indices() {
            if ch == '/' {
                self.dirs.insert(folded[..idx].to_string());
            }
        }
        self.files.insert(folded, rel_path.to_string());
        Ok(())
    }
}

pub(super) fn run_pack(options: &PackOptions) -> Result<HarnessPackReport, String> {
    let home = resolve_and_validate_home(options.home.clone())?;
    #[cfg(unix)]
    let home_fd = open_dir_nofollow(&home)?;
    let selected_hosts = normalize_hosts(&options.hosts)?;
    let excludes = normalize_excludes(&options.excludes)?;
    let home_aliases = home_path_aliases(&home);

    let mut entries: Vec<BundleEntry> = Vec::new();
    let mut seen_rel_paths: BTreeSet<String> = BTreeSet::new();
    let mut seen_folded_paths = CaseCollisionTracker::default();
    let mut skipped: Vec<SkippedItem> = Vec::new();
    let mut total_bytes: u64 = 0;

    for host_name in &selected_hosts {
        let spec = host_spec(host_name).ok_or_else(|| format!("unsupported host '{host_name}'"))?;

        for cred_rel in spec.excluded_credential_files {
            if home.join(cred_rel).symlink_metadata().is_ok() {
                skipped.push(SkippedItem {
                    host: host_name.clone(),
                    rel_path: (*cred_rel).to_string(),
                    reason: "credential_file_excluded".to_string(),
                });
            }
        }
        if spec.host == "codex" {
            record_codex_api_toml_exclusions(&home, &mut skipped);
        }

        for file_rel in spec.files {
            if is_excluded_prefix(file_rel, &excludes) {
                skipped.push(SkippedItem {
                    host: host_name.clone(),
                    rel_path: (*file_rel).to_string(),
                    reason: "excluded_by_filter".to_string(),
                });
                continue;
            }
            collect_single_file(
                &home,
                #[cfg(unix)]
                &home_fd,
                &home_aliases,
                host_name,
                file_rel,
                options.skip_secret_files,
                &mut seen_rel_paths,
                &mut seen_folded_paths,
                &mut entries,
                &mut skipped,
                &mut total_bytes,
            )?;
        }

        for dir_rel in spec.dirs {
            if is_excluded_prefix(dir_rel, &excludes) {
                skipped.push(SkippedItem {
                    host: host_name.clone(),
                    rel_path: (*dir_rel).to_string(),
                    reason: "excluded_by_filter".to_string(),
                });
                continue;
            }
            let mut active_dirs = BTreeSet::new();
            collect_directory(
                &home,
                #[cfg(unix)]
                &home_fd,
                &home_aliases,
                host_name,
                dir_rel,
                &excludes,
                options.skip_secret_files,
                0,
                &mut active_dirs,
                &mut seen_rel_paths,
                &mut seen_folded_paths,
                &mut entries,
                &mut skipped,
                &mut total_bytes,
            )?;
        }
    }

    if entries.is_empty() {
        return Err(format!(
            "no portable harness config files found under '{}' for hosts [{}]",
            home.display(),
            selected_hosts.join(", ")
        ));
    }

    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    skipped.sort_by(|a, b| a.rel_path.cmp(&b.rel_path).then(a.reason.cmp(&b.reason)));
    skipped.dedup();

    let created_at = memcore::time_compat::rfc3339_compat(jiff::Timestamp::now());
    let bundle_id = uuid::Uuid::new_v4().to_string();
    let source_host = current_sanitized_hostname();
    let bundle_sha256 = compute_bundle_sha256(
        &bundle_id,
        &created_at,
        &source_host,
        CREDENTIAL_POLICY,
        &selected_hosts,
        &entries,
    );

    let mut host_counts: BTreeMap<String, usize> = BTreeMap::new();
    for entry in &entries {
        *host_counts.entry(entry.host.clone()).or_insert(0) += 1;
    }

    let bundle = HarnessConfigBundle {
        schema_version: BUNDLE_SCHEMA.to_string(),
        bundle_id: bundle_id.clone(),
        created_at: created_at.clone(),
        tachi_version: env!("CARGO_PKG_VERSION").to_string(),
        source_host: source_host.clone(),
        hosts: selected_hosts.clone(),
        credential_policy: CREDENTIAL_POLICY.to_string(),
        entries,
        skipped: skipped.clone(),
        bundle_sha256: bundle_sha256.clone(),
    };

    let (bundle_path, transport, managed_dir) =
        resolve_pack_destination(&home, options, &source_host, &created_at, &bundle_id)?;

    let body =
        serde_json::to_vec_pretty(&bundle).map_err(|e| format!("serialize harness bundle: {e}"))?;
    if body.len() as u64 > MAX_BUNDLE_JSON_BYTES {
        return Err(format!(
            "serialized bundle exceeds maximum size ({} > {MAX_BUNDLE_JSON_BYTES} bytes)",
            body.len()
        ));
    }

    publish_immutable_bundle_file(&bundle_path, &body)?;

    let pruned_bundles = if let Some(dir) = managed_dir {
        if options.keep > 0 {
            prune_old_bundles(&dir, &source_host, &bundle_id, &bundle_path, options.keep)?
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    Ok(HarnessPackReport {
        schema_version: PACK_REPORT_SCHEMA.to_string(),
        generated_at: created_at,
        bundle_id,
        bundle_path: bundle_path.display().to_string(),
        bundle_sha256,
        transport,
        source_host,
        home: home.display().to_string(),
        hosts: selected_hosts,
        credential_policy: CREDENTIAL_POLICY.to_string(),
        entry_count: bundle.entries.len(),
        total_bytes,
        host_counts,
        skipped,
        pruned_bundles,
    })
}

pub(super) fn run_restore(options: &RestoreOptions) -> Result<HarnessRestoreReport, String> {
    let home = resolve_and_validate_home(options.home.clone())?;
    let host_filter: Option<BTreeSet<String>> = if options.hosts.is_empty() {
        None
    } else {
        Some(normalize_hosts(&options.hosts)?.into_iter().collect())
    };
    let excludes = normalize_excludes(&options.excludes)?;

    let (bundle_path, evicted_placeholders) =
        resolve_restore_source(&home, options.from.as_deref())?;
    let bundle = load_and_validate_bundle(&bundle_path)?;

    let mut summary = RestoreSummary::default();
    let mut selected_entries: Vec<&BundleEntry> = Vec::new();
    let mut restored_hosts = BTreeSet::new();

    for entry in &bundle.entries {
        if let Some(ref filter) = host_filter {
            if !filter.contains(&entry.host) {
                continue;
            }
        }
        if is_excluded_prefix(&entry.rel_path, &excludes) {
            summary.excluded += 1;
            continue;
        }
        restored_hosts.insert(entry.host.clone());
        selected_entries.push(entry);
    }

    #[cfg(unix)]
    let home_fd = open_dir_nofollow(&home)?;

    // Preflight the receipt target before touching any host config so a symlinked
    // `.tachi` directory or receipt file fails closed in both `--dry-run` and apply.
    preflight_receipt_and_backup_paths(
        &home,
        #[cfg(unix)]
        &home_fd,
    )?;

    let target_home_str = home
        .to_string_lossy()
        .trim_end_matches(['/', '\\'])
        .to_string();

    let mut planned: Vec<PlannedRestoreEntry> = Vec::with_capacity(selected_entries.len());
    for entry in selected_entries {
        let rel_path_obj = Path::new(&entry.rel_path);
        check_existing_target_parents_no_symlink(&home, rel_path_obj)?;
        let rendered_bytes = render_entry_bytes(entry, &target_home_str)?;
        let rendered_sha256 = sha256_hex(&rendered_bytes);
        let desired_mode = target_file_mode(&entry.rel_path, entry.executable, entry.unix_mode);
        let (condition, fingerprint) = inspect_restore_target(
            &home,
            #[cfg(unix)]
            &home_fd,
            &entry.rel_path,
            &rendered_bytes,
            desired_mode,
        )?;
        match condition {
            RestoreCondition::InSync => summary.in_sync += 1,
            RestoreCondition::Create => summary.create += 1,
            RestoreCondition::ConflictExisting | RestoreCondition::ConflictSymlink { .. } => {
                summary.conflicts += 1;
            }
        }
        planned.push(PlannedRestoreEntry {
            host: entry.host.clone(),
            rel_path: entry.rel_path.clone(),
            target_path: home.join(&entry.rel_path),
            rendered_bytes,
            rendered_sha256,
            executable: entry.executable,
            desired_mode,
            condition,
            preflight_fingerprint: fingerprint,
        });
    }
    summary.entries = planned.len();

    let readiness = build_readiness_checks(&planned, &target_home_str);
    let generated_at = memcore::time_compat::rfc3339_compat(jiff::Timestamp::now());
    let hosts_vec: Vec<String> = restored_hosts.into_iter().collect();

    if options.dry_run {
        let status = if summary.conflicts > 0 {
            "blocked_by_conflicts"
        } else if summary.create > 0 {
            "ready"
        } else {
            "in_sync"
        };
        return Ok(HarnessRestoreReport {
            schema_version: RESTORE_REPORT_SCHEMA.to_string(),
            generated_at,
            bundle_id: bundle.bundle_id,
            bundle_path: bundle_path.display().to_string(),
            bundle_sha256: bundle.bundle_sha256,
            source_host: bundle.source_host,
            bundle_created_at: bundle.created_at,
            home: home.display().to_string(),
            hosts: hosts_vec,
            dry_run: true,
            status: status.to_string(),
            summary,
            backup_dir: None,
            receipt_path: None,
            evicted_icloud_placeholders: evicted_placeholders,
            readiness,
            entries: planned
                .into_iter()
                .map(|item| {
                    let previous_symlink_target = match &item.condition {
                        RestoreCondition::ConflictSymlink { link_target, .. } => {
                            Some(link_target.clone())
                        }
                        _ => None,
                    };
                    RestoreEntryReport {
                        host: item.host,
                        rel_path: item.rel_path,
                        path: item.target_path.display().to_string(),
                        condition: item.condition.as_str().to_string(),
                        action: "planned".to_string(),
                        bytes: item.rendered_bytes.len() as u64,
                        executable: item.executable,
                        sha256: item.rendered_sha256,
                        previous_symlink_target,
                        backup_path: None,
                    }
                })
                .collect(),
        });
    }

    if summary.conflicts > 0 && !options.adopt {
        let conflict_list = planned
            .iter()
            .filter(|item| item.condition.is_conflict())
            .take(12)
            .map(|item| format!("{} ({})", item.rel_path, item.condition.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        let suffix = if summary.conflicts > 12 {
            format!(" ... (+{} more)", summary.conflicts - 12)
        } else {
            String::new()
        };
        return Err(format!(
            "refusing to overwrite {} conflicting target(s) without --adopt: {conflict_list}{suffix}. Re-run with --dry-run to inspect or --adopt to back up originals before replacing.",
            summary.conflicts
        ));
    }

    #[cfg(not(unix))]
    {
        let symlink_conflicts: Vec<&str> = planned
            .iter()
            .filter(|item| matches!(item.condition, RestoreCondition::ConflictSymlink { .. }))
            .map(|item| item.rel_path.as_str())
            .collect();
        if !symlink_conflicts.is_empty() {
            return Err(format!(
                "adopting symlink target(s) on this platform is refused before writing because atomic symlink backup-and-replace is unsupported: {}. Remove or move the symlink(s) manually before restoring.",
                symlink_conflicts.join(", ")
            ));
        }
    }

    let backup_dir_rel: Option<PathBuf> = if summary.conflicts > 0 {
        let run_id = format!(
            "{}-{}",
            compact_utc_timestamp(&generated_at),
            &uuid::Uuid::new_v4().as_simple().to_string()[..8]
        );
        let rel_dir = PathBuf::from(".tachi")
            .join("backups")
            .join("harness-bundle")
            .join(&run_id);
        #[cfg(unix)]
        create_unique_dir_under_fd(
            &home_fd,
            Path::new(".tachi/backups/harness-bundle"),
            &run_id,
            0o700,
        )?;
        #[cfg(not(unix))]
        ensure_safe_dir_under_home(&home, &rel_dir, true)?;
        Some(rel_dir)
    } else {
        None
    };

    let mut symlink_backups: Vec<SymlinkBackupRecord> = Vec::new();
    let mut written_files: Vec<String> = Vec::new();
    let mut entry_reports: Vec<RestoreEntryReport> = Vec::with_capacity(planned.len());

    for item in planned {
        let mut previous_symlink_target = match &item.condition {
            RestoreCondition::ConflictSymlink { link_target, .. } => Some(link_target.clone()),
            _ => None,
        };
        let mut backup_path: Option<String> = None;

        let action = match item.condition {
            RestoreCondition::InSync => "unchanged",
            RestoreCondition::Create => {
                write_rel_file_exclusive_anchored(
                    &home,
                    #[cfg(unix)]
                    &home_fd,
                    Path::new(&item.rel_path),
                    &item.rendered_bytes,
                    item.desired_mode,
                    false,
                )?;
                summary.written += 1;
                written_files.push(item.rel_path.clone());
                "created"
            }
            RestoreCondition::ConflictExisting | RestoreCondition::ConflictSymlink { .. } => {
                let rel_backup_root = backup_dir_rel
                    .as_ref()
                    .ok_or_else(|| "missing backup directory for adopt".to_string())?;
                let outcome = adopt_replace_with_atomic_backup(
                    &home,
                    #[cfg(unix)]
                    &home_fd,
                    &item,
                    rel_backup_root,
                    &mut symlink_backups,
                )?;
                backup_path = Some(outcome.backup_path);
                if let Some(actual_link) = outcome.replaced_symlink_target {
                    previous_symlink_target = Some(actual_link);
                }
                summary.written += 1;
                summary.adopted += 1;
                written_files.push(item.rel_path.clone());
                "adopted"
            }
        };

        entry_reports.push(RestoreEntryReport {
            host: item.host,
            rel_path: item.rel_path,
            path: item.target_path.display().to_string(),
            condition: item.condition.as_str().to_string(),
            action: action.to_string(),
            bytes: item.rendered_bytes.len() as u64,
            executable: item.executable,
            sha256: item.rendered_sha256,
            previous_symlink_target,
            backup_path,
        });
    }

    let backup_dir_abs = backup_dir_rel
        .as_ref()
        .map(|rel| home.join(rel).display().to_string());
    let receipt_rel = Path::new(".tachi/harness-bundle-receipt.json");
    let receipt = RestoreReceipt {
        schema_version: RESTORE_RECEIPT_SCHEMA.to_string(),
        restored_at: generated_at.clone(),
        bundle_id: bundle.bundle_id.clone(),
        bundle_path: bundle_path.display().to_string(),
        bundle_sha256: bundle.bundle_sha256.clone(),
        source_host: bundle.source_host.clone(),
        home: home.display().to_string(),
        hosts: hosts_vec.clone(),
        backup_dir: backup_dir_abs.clone(),
        written_files,
    };
    let receipt_bytes = serde_json::to_vec_pretty(&receipt)
        .map_err(|e| format!("serialize restore receipt: {e}"))?;
    write_rel_file_replace_anchored(
        &home,
        #[cfg(unix)]
        &home_fd,
        receipt_rel,
        &receipt_bytes,
        0o600,
        true,
        None,
    )?;

    let status = if summary.written > 0 {
        "restored"
    } else {
        "in_sync"
    };

    Ok(HarnessRestoreReport {
        schema_version: RESTORE_REPORT_SCHEMA.to_string(),
        generated_at,
        bundle_id: bundle.bundle_id,
        bundle_path: bundle_path.display().to_string(),
        bundle_sha256: bundle.bundle_sha256,
        source_host: bundle.source_host,
        bundle_created_at: bundle.created_at,
        home: home.display().to_string(),
        hosts: hosts_vec,
        dry_run: false,
        status: status.to_string(),
        summary,
        backup_dir: backup_dir_abs,
        receipt_path: Some(home.join(receipt_rel).display().to_string()),
        evicted_icloud_placeholders: evicted_placeholders,
        readiness,
        entries: entry_reports,
    })
}

pub(super) fn print_pack_report(report: &HarnessPackReport) {
    println!("Tachi harness pack");
    println!("  bundle:      {}", report.bundle_path);
    println!("  transport:   {}", report.transport);
    println!("  source_host: {}", report.source_host);
    println!("  hosts:       {}", report.hosts.join(", "));
    println!(
        "  packed:      {} files ({} bytes)",
        report.entry_count, report.total_bytes
    );
    println!("  sha256:      {}", &report.bundle_sha256[..16]);
    println!("  credentials: {} (never packed)", report.credential_policy);
    if !report.host_counts.is_empty() {
        let breakdown = report
            .host_counts
            .iter()
            .map(|(h, c)| format!("{h}={c}"))
            .collect::<Vec<_>>()
            .join(", ");
        println!("  breakdown:   {breakdown}");
    }
    if !report.skipped.is_empty() {
        println!("\nSkipped ({}):", report.skipped.len());
        for item in &report.skipped {
            println!(
                "  [{:<11}] {:<26} {}",
                item.host, item.reason, item.rel_path
            );
        }
    }
    if !report.pruned_bundles.is_empty() {
        println!("\nPruned old bundles: {}", report.pruned_bundles.len());
    }
}

pub(super) fn print_restore_report(report: &HarnessRestoreReport) {
    println!(
        "Tachi harness restore ({})",
        if report.dry_run { "dry-run" } else { "apply" }
    );
    println!("  status:      {}", report.status);
    println!("  bundle:      {}", report.bundle_path);
    println!(
        "  from:        {} ({})",
        report.source_host, report.bundle_created_at
    );
    println!("  home:        {}", report.home);
    println!("  hosts:       {}", report.hosts.join(", "));
    println!(
        "  summary:     entries={} in_sync={} create={} conflicts={} written={} adopted={} excluded={}",
        report.summary.entries,
        report.summary.in_sync,
        report.summary.create,
        report.summary.conflicts,
        report.summary.written,
        report.summary.adopted,
        report.summary.excluded,
    );
    if let Some(ref backup_dir) = report.backup_dir {
        println!("  backup_dir:  {backup_dir}");
    }
    if let Some(ref receipt) = report.receipt_path {
        println!("  receipt:     {receipt}");
    }
    if !report.evicted_icloud_placeholders.is_empty() {
        println!("\niCloud evicted placeholders detected (not downloaded yet):");
        for ph in &report.evicted_icloud_placeholders {
            println!("  {ph}");
        }
    }
    let notable: Vec<&RestoreEntryReport> = report
        .entries
        .iter()
        .filter(|e| e.condition != "in_sync")
        .collect();
    if !notable.is_empty() {
        println!("\nChanges ({}):", notable.len());
        for item in notable {
            println!(
                "  [{:<11}] {:<17} {:<9} {}",
                item.host, item.condition, item.action, item.rel_path
            );
        }
    }
    if !report.readiness.is_empty() {
        println!("\nReadiness checks:");
        for check in &report.readiness {
            println!(
                "  [{:<11}] {:<18} {}",
                check.host, check.status, check.detail
            );
        }
    }
}

fn host_spec(host: &str) -> Option<&'static HostSpec> {
    HOST_SPECS.iter().find(|s| s.host == host)
}

fn normalize_hosts(raw: &[String]) -> Result<Vec<String>, String> {
    if raw.is_empty() {
        return Ok(BUNDLE_SUPPORTED_HOSTS
            .iter()
            .map(|s| (*s).to_string())
            .collect());
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in raw {
        let host = item.trim().to_ascii_lowercase();
        if host.is_empty() {
            continue;
        }
        if !BUNDLE_SUPPORTED_HOSTS.contains(&host.as_str()) {
            return Err(format!(
                "unsupported host '{host}'; expected one of: {}",
                BUNDLE_SUPPORTED_HOSTS.join(", ")
            ));
        }
        if seen.insert(host.clone()) {
            out.push(host);
        }
    }
    if out.is_empty() {
        return Err("host filter resolved to empty set".to_string());
    }
    Ok(out)
}

fn normalize_excludes(raw: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for item in raw {
        let trimmed = item
            .trim()
            .replace('\\', "/")
            .trim_start_matches("./")
            .trim_end_matches('/')
            .to_string();
        if trimmed.is_empty() {
            continue;
        }
        validate_relative_bundle_path(&trimmed)?;
        out.push(trimmed);
    }
    Ok(out)
}

fn is_excluded_prefix(rel_path: &str, excludes: &[String]) -> bool {
    excludes.iter().any(|prefix| {
        rel_path == prefix
            || rel_path
                .strip_prefix(prefix.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

fn record_codex_api_toml_exclusions(home: &Path, skipped: &mut Vec<SkippedItem>) {
    let codex_dir = home.join(".codex");
    let Ok(rd) = fs::read_dir(&codex_dir) else {
        return;
    };
    let mut names: Vec<String> = rd
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| name.starts_with("api-") && name.ends_with(".config.toml"))
        .collect();
    names.sort();
    for name in names {
        skipped.push(SkippedItem {
            host: "codex".to_string(),
            rel_path: format!(".codex/{name}"),
            reason: "credential_file_excluded".to_string(),
        });
    }
}

/// Checks whether a canonical resolved target path under `home` points to an
/// excluded credential file or ignored runtime/database artifact (prevents a
/// benignly named symlink from smuggling excluded files into the bundle).
fn resolved_target_exclusion_reason(home: &Path, canonical_target: &Path) -> Option<&'static str> {
    let rel = canonical_target.strip_prefix(home).ok()?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    for spec in HOST_SPECS {
        if spec.excluded_credential_files.contains(&rel_str.as_str()) {
            return Some("credential_file_excluded");
        }
    }
    if rel_str
        .strip_prefix(".codex/")
        .is_some_and(|name| name.starts_with("api-") && name.ends_with(".config.toml"))
    {
        return Some("credential_file_excluded");
    }
    let leaf = rel.file_name().and_then(|s| s.to_str()).unwrap_or_default();
    if is_secret_file_name(leaf) {
        return Some("credential_file_excluded");
    }
    if is_ignored_file_name(leaf) {
        return Some("ignored_target_file");
    }
    if let Some(parent) = rel.parent() {
        for comp in parent.components() {
            if let Component::Normal(seg) = comp {
                if let Some(seg_str) = seg.to_str() {
                    if is_ignored_dir_name(seg_str) {
                        return Some("ignored_target_dir");
                    }
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn collect_single_file(
    home: &Path,
    #[cfg(unix)] home_fd: &fs::File,
    home_aliases: &[String],
    host: &str,
    rel_path: &str,
    skip_secret_files: bool,
    seen_rel_paths: &mut BTreeSet<String>,
    seen_folded_paths: &mut CaseCollisionTracker,
    entries: &mut Vec<BundleEntry>,
    skipped: &mut Vec<SkippedItem>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    if seen_rel_paths.contains(rel_path) {
        return Ok(());
    }
    let full = home.join(rel_path);
    let meta = match fs::symlink_metadata(&full) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("inspect '{}': {e}", full.display())),
    };

    let (canonical, origin_symlink) = if meta.file_type().is_symlink() {
        let raw_link =
            fs::read_link(&full).map_err(|e| format!("read symlink '{}': {e}", full.display()))?;
        let canonical = match fs::canonicalize(&full) {
            Ok(p) => p,
            Err(_) => {
                skipped.push(SkippedItem {
                    host: host.to_string(),
                    rel_path: rel_path.to_string(),
                    reason: "broken_symlink".to_string(),
                });
                return Ok(());
            }
        };
        if !canonical.starts_with(home) {
            skipped.push(SkippedItem {
                host: host.to_string(),
                rel_path: rel_path.to_string(),
                reason: "symlink_outside_home".to_string(),
            });
            return Ok(());
        }
        let link_display = template_home_in_text(&raw_link.to_string_lossy(), home_aliases).0;
        (canonical, Some(link_display))
    } else if meta.file_type().is_file() {
        let canonical = match fs::canonicalize(&full) {
            Ok(p) => p,
            Err(_) => {
                skipped.push(SkippedItem {
                    host: host.to_string(),
                    rel_path: rel_path.to_string(),
                    reason: "broken_symlink".to_string(),
                });
                return Ok(());
            }
        };
        if !canonical.starts_with(home) {
            skipped.push(SkippedItem {
                host: host.to_string(),
                rel_path: rel_path.to_string(),
                reason: "symlink_outside_home".to_string(),
            });
            return Ok(());
        }
        (canonical, None)
    } else {
        skipped.push(SkippedItem {
            host: host.to_string(),
            rel_path: rel_path.to_string(),
            reason: "non_regular_target".to_string(),
        });
        return Ok(());
    };

    if let Some(reason) = resolved_target_exclusion_reason(home, &canonical) {
        skipped.push(SkippedItem {
            host: host.to_string(),
            rel_path: rel_path.to_string(),
            reason: reason.to_string(),
        });
        return Ok(());
    }

    ingest_canonical_file_under_home(
        home,
        #[cfg(unix)]
        home_fd,
        &canonical,
        home_aliases,
        host,
        rel_path,
        origin_symlink,
        skip_secret_files,
        seen_rel_paths,
        seen_folded_paths,
        entries,
        skipped,
        total_bytes,
    )
}

#[allow(clippy::too_many_arguments)]
fn collect_directory(
    home: &Path,
    #[cfg(unix)] home_fd: &fs::File,
    home_aliases: &[String],
    host: &str,
    dir_rel: &str,
    excludes: &[String],
    skip_secret_files: bool,
    depth: usize,
    active_dirs: &mut BTreeSet<PathBuf>,
    seen_rel_paths: &mut BTreeSet<String>,
    seen_folded_paths: &mut CaseCollisionTracker,
    entries: &mut Vec<BundleEntry>,
    skipped: &mut Vec<SkippedItem>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    if depth > MAX_WALK_DEPTH {
        skipped.push(SkippedItem {
            host: host.to_string(),
            rel_path: dir_rel.to_string(),
            reason: "max_depth_exceeded".to_string(),
        });
        return Ok(());
    }

    let full = home.join(dir_rel);
    let meta = match fs::symlink_metadata(&full) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("inspect directory '{}': {e}", full.display())),
    };

    let real_dir = if meta.file_type().is_symlink() {
        let canonical = match fs::canonicalize(&full) {
            Ok(p) => p,
            Err(_) => {
                skipped.push(SkippedItem {
                    host: host.to_string(),
                    rel_path: dir_rel.to_string(),
                    reason: "broken_symlink".to_string(),
                });
                return Ok(());
            }
        };
        if !canonical.starts_with(home) {
            skipped.push(SkippedItem {
                host: host.to_string(),
                rel_path: dir_rel.to_string(),
                reason: "symlink_outside_home".to_string(),
            });
            return Ok(());
        }
        let target_meta =
            fs::metadata(&canonical).map_err(|e| format!("stat '{}': {e}", canonical.display()))?;
        if !target_meta.file_type().is_dir() {
            return Ok(());
        }
        canonical
    } else if meta.file_type().is_dir() {
        let canonical = fs::canonicalize(&full)
            .map_err(|e| format!("canonicalize '{}': {e}", full.display()))?;
        if !canonical.starts_with(home) {
            skipped.push(SkippedItem {
                host: host.to_string(),
                rel_path: dir_rel.to_string(),
                reason: "symlink_outside_home".to_string(),
            });
            return Ok(());
        }
        canonical
    } else {
        return Ok(());
    };

    // Track only the active ancestor stack so cyclic symlinks terminate cleanly
    // while distinct sibling aliases pointing to the same skill directory both pack.
    if !active_dirs.insert(real_dir.clone()) {
        skipped.push(SkippedItem {
            host: host.to_string(),
            rel_path: dir_rel.to_string(),
            reason: "symlink_cycle".to_string(),
        });
        return Ok(());
    }

    let walk_result = (|| -> Result<(), String> {
        let mut children: Vec<(String, PathBuf)> = Vec::new();
        for item in fs::read_dir(&real_dir)
            .map_err(|e| format!("read dir '{}': {e}", real_dir.display()))?
        {
            let item =
                item.map_err(|e| format!("read dir entry in '{}': {e}", real_dir.display()))?;
            let Some(name) = item.file_name().to_str().map(str::to_string) else {
                continue;
            };
            children.push((name, item.path()));
        }
        children.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, child_path) in children {
            let child_rel = format!("{dir_rel}/{name}");
            if is_excluded_prefix(&child_rel, excludes) {
                skipped.push(SkippedItem {
                    host: host.to_string(),
                    rel_path: child_rel,
                    reason: "excluded_by_filter".to_string(),
                });
                continue;
            }
            let child_meta = match fs::symlink_metadata(&child_path) {
                Ok(m) => m,
                Err(_) => continue,
            };

            if child_meta.file_type().is_dir() {
                if is_ignored_dir_name(&name) {
                    continue;
                }
                collect_directory(
                    home,
                    #[cfg(unix)]
                    home_fd,
                    home_aliases,
                    host,
                    &child_rel,
                    excludes,
                    skip_secret_files,
                    depth + 1,
                    active_dirs,
                    seen_rel_paths,
                    seen_folded_paths,
                    entries,
                    skipped,
                    total_bytes,
                )?;
                continue;
            }

            if child_meta.file_type().is_symlink() {
                let canonical = match fs::canonicalize(&child_path) {
                    Ok(p) => p,
                    Err(_) => {
                        skipped.push(SkippedItem {
                            host: host.to_string(),
                            rel_path: child_rel,
                            reason: "broken_symlink".to_string(),
                        });
                        continue;
                    }
                };
                if !canonical.starts_with(home) {
                    skipped.push(SkippedItem {
                        host: host.to_string(),
                        rel_path: child_rel,
                        reason: "symlink_outside_home".to_string(),
                    });
                    continue;
                }
                let Ok(target_meta) = fs::metadata(&canonical) else {
                    continue;
                };
                if target_meta.file_type().is_dir() {
                    if is_ignored_dir_name(&name) {
                        continue;
                    }
                    collect_directory(
                        home,
                        #[cfg(unix)]
                        home_fd,
                        home_aliases,
                        host,
                        &child_rel,
                        excludes,
                        skip_secret_files,
                        depth + 1,
                        active_dirs,
                        seen_rel_paths,
                        seen_folded_paths,
                        entries,
                        skipped,
                        total_bytes,
                    )?;
                    continue;
                }
                if target_meta.file_type().is_file() {
                    if is_secret_file_name(&name) {
                        skipped.push(SkippedItem {
                            host: host.to_string(),
                            rel_path: child_rel,
                            reason: "credential_file_excluded".to_string(),
                        });
                        continue;
                    }
                    if is_ignored_file_name(&name) {
                        continue;
                    }
                    if let Some(reason) = resolved_target_exclusion_reason(home, &canonical) {
                        skipped.push(SkippedItem {
                            host: host.to_string(),
                            rel_path: child_rel,
                            reason: reason.to_string(),
                        });
                        continue;
                    }
                    let raw_link = fs::read_link(&child_path)
                        .ok()
                        .map(|p| template_home_in_text(&p.to_string_lossy(), home_aliases).0);
                    ingest_canonical_file_under_home(
                        home,
                        #[cfg(unix)]
                        home_fd,
                        &canonical,
                        home_aliases,
                        host,
                        &child_rel,
                        raw_link,
                        skip_secret_files,
                        seen_rel_paths,
                        seen_folded_paths,
                        entries,
                        skipped,
                        total_bytes,
                    )?;
                }
                continue;
            }

            if !child_meta.file_type().is_file() {
                continue;
            }
            if is_secret_file_name(&name) {
                skipped.push(SkippedItem {
                    host: host.to_string(),
                    rel_path: child_rel,
                    reason: "credential_file_excluded".to_string(),
                });
                continue;
            }
            if is_ignored_file_name(&name) {
                continue;
            }
            let canonical = match fs::canonicalize(&child_path) {
                Ok(p) if p.starts_with(home) => p,
                Ok(_) => {
                    skipped.push(SkippedItem {
                        host: host.to_string(),
                        rel_path: child_rel,
                        reason: "symlink_outside_home".to_string(),
                    });
                    continue;
                }
                Err(_) => continue,
            };
            ingest_canonical_file_under_home(
                home,
                #[cfg(unix)]
                home_fd,
                &canonical,
                home_aliases,
                host,
                &child_rel,
                None,
                skip_secret_files,
                seen_rel_paths,
                seen_folded_paths,
                entries,
                skipped,
                total_bytes,
            )?;
        }
        Ok(())
    })();

    active_dirs.remove(&real_dir);
    walk_result
}

/// Anchored read of a canonical file under `home` so a concurrent symlink swap
/// between canonicalize and open cannot escape `home_fd` (`O_NOFOLLOW` on every
/// path component on Unix).
#[allow(clippy::too_many_arguments)]
fn ingest_canonical_file_under_home(
    home: &Path,
    #[cfg(unix)] home_fd: &fs::File,
    canonical_path: &Path,
    home_aliases: &[String],
    host: &str,
    rel_path: &str,
    origin_symlink: Option<String>,
    skip_secret_files: bool,
    seen_rel_paths: &mut BTreeSet<String>,
    seen_folded_paths: &mut CaseCollisionTracker,
    entries: &mut Vec<BundleEntry>,
    skipped: &mut Vec<SkippedItem>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    if seen_rel_paths.contains(rel_path) {
        return Ok(());
    }
    if let Some(reason) = resolved_target_exclusion_reason(home, canonical_path) {
        skipped.push(SkippedItem {
            host: host.to_string(),
            rel_path: rel_path.to_string(),
            reason: reason.to_string(),
        });
        return Ok(());
    }

    let canonical_rel = canonical_path
        .strip_prefix(home)
        .map_err(|_| format!("path '{}' escaped home boundary", canonical_path.display()))?;
    let canonical_rel_str = canonical_rel.to_string_lossy().replace('\\', "/");

    if entries.len() >= MAX_BUNDLE_ENTRIES {
        return Err(format!(
            "bundle entry limit exceeded ({MAX_BUNDLE_ENTRIES} files); narrow with --host or --exclude"
        ));
    }

    let (raw_bytes, raw_unix_mode) = match read_anchored_source_file(
        home,
        #[cfg(unix)]
        home_fd,
        &canonical_rel_str,
        MAX_BUNDLE_FILE_BYTES,
    ) {
        Ok(res) => res,
        Err(ReadAnchoredError::ExceedsLimit) => {
            skipped.push(SkippedItem {
                host: host.to_string(),
                rel_path: rel_path.to_string(),
                reason: "exceeds_max_file_bytes".to_string(),
            });
            return Ok(());
        }
        Err(ReadAnchoredError::NotRegularFile) => {
            skipped.push(SkippedItem {
                host: host.to_string(),
                rel_path: rel_path.to_string(),
                reason: "non_regular_target".to_string(),
            });
            return Ok(());
        }
        Err(ReadAnchoredError::Other(msg)) => return Err(msg),
    };

    if raw_bytes.starts_with(SQLITE_MAGIC) {
        skipped.push(SkippedItem {
            host: host.to_string(),
            rel_path: rel_path.to_string(),
            reason: "sqlite_database_excluded".to_string(),
        });
        return Ok(());
    }

    if *total_bytes + raw_bytes.len() as u64 > MAX_BUNDLE_TOTAL_BYTES {
        return Err(format!(
            "bundle payload size limit exceeded ({MAX_BUNDLE_TOTAL_BYTES} bytes); narrow with --host or --exclude"
        ));
    }

    let (executable, unix_mode) = normalized_source_mode(rel_path, raw_unix_mode);

    let (encoding, content, sha256, size_bytes, templated_home) = match String::from_utf8(raw_bytes)
    {
        Ok(text) => {
            if let Err(reason) = screen_bundle_secrets(rel_path, &text) {
                if skip_secret_files {
                    skipped.push(SkippedItem {
                        host: host.to_string(),
                        rel_path: rel_path.to_string(),
                        reason: "secret_detected".to_string(),
                    });
                    return Ok(());
                }
                return Err(format!(
                        "{reason}. Credentials belong in `tachi vault`, or re-run with --skip-secret-files / --exclude {rel_path}."
                    ));
            }
            let had_placeholder = text.contains(HOME_PLACEHOLDER);
            let (templated, replaced) = template_home_in_text(&text, home_aliases);
            if had_placeholder && replaced {
                return Err(format!(
                        "file '{rel_path}' mixes literal '{HOME_PLACEHOLDER}' with an absolute home path and cannot round-trip unambiguously"
                    ));
            }
            let bytes = templated.as_bytes();
            let digest = sha256_hex(bytes);
            let sz = bytes.len() as u64;
            (EntryEncoding::Utf8, templated, digest, sz, replaced)
        }
        Err(err) => {
            let bytes = err.into_bytes();
            if let Err(reason) = screen_binary_payload_secrets(rel_path, &bytes) {
                if skip_secret_files {
                    skipped.push(SkippedItem {
                        host: host.to_string(),
                        rel_path: rel_path.to_string(),
                        reason: "secret_detected".to_string(),
                    });
                    return Ok(());
                }
                return Err(format!(
                        "{reason}. Credentials belong in `tachi vault`, or re-run with --skip-secret-files / --exclude {rel_path}."
                    ));
            }
            let digest = sha256_hex(&bytes);
            let sz = bytes.len() as u64;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            (EntryEncoding::Base64, b64, digest, sz, false)
        }
    };

    seen_folded_paths.check_and_insert(rel_path)?;
    *total_bytes += size_bytes;
    seen_rel_paths.insert(rel_path.to_string());
    entries.push(BundleEntry {
        host: host.to_string(),
        rel_path: rel_path.to_string(),
        encoding,
        content,
        sha256,
        size_bytes,
        executable,
        unix_mode,
        templated_home,
        origin_symlink,
    });
    Ok(())
}

enum ReadAnchoredError {
    ExceedsLimit,
    NotRegularFile,
    Other(String),
}

fn read_anchored_source_file(
    home: &Path,
    #[cfg(unix)] home_fd: &fs::File,
    canonical_rel: &str,
    max_bytes: u64,
) -> Result<(Vec<u8>, Option<u32>), ReadAnchoredError> {
    #[cfg(unix)]
    {
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::fs::PermissionsExt;

        let _ = home;
        validate_relative_bundle_path(canonical_rel).map_err(ReadAnchoredError::Other)?;
        let rel_path = Path::new(canonical_rel);
        let parent_rel = rel_path.parent().unwrap_or_else(|| Path::new(""));
        let leaf = rel_path.file_name().ok_or_else(|| {
            ReadAnchoredError::Other(format!("missing filename in '{canonical_rel}'"))
        })?;
        let parent =
            open_sub_dir_at(home_fd, parent_rel, false, 0).map_err(ReadAnchoredError::Other)?;
        let c_leaf = c_component(leaf).map_err(ReadAnchoredError::Other)?;
        // SAFETY: live parent fd, NUL-terminated leaf, read-only O_NOFOLLOW O_NONBLOCK open.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                c_leaf.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(ReadAnchoredError::Other(format!(
                "openat '{canonical_rel}': {}",
                std::io::Error::last_os_error()
            )));
        }
        // SAFETY: fresh exclusively owned fd from openat.
        let file = unsafe { fs::File::from_raw_fd(fd) };
        let meta = file
            .metadata()
            .map_err(|e| ReadAnchoredError::Other(format!("stat '{canonical_rel}': {e}")))?;
        if !meta.file_type().is_file() {
            return Err(ReadAnchoredError::NotRegularFile);
        }
        if meta.len() > max_bytes {
            return Err(ReadAnchoredError::ExceedsLimit);
        }
        let mode = meta.permissions().mode() & 0o777;
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        file.take(max_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| ReadAnchoredError::Other(format!("read '{canonical_rel}': {e}")))?;
        if bytes.len() as u64 > max_bytes {
            return Err(ReadAnchoredError::ExceedsLimit);
        }
        Ok((bytes, Some(mode)))
    }
    #[cfg(not(unix))]
    {
        validate_relative_bundle_path(canonical_rel).map_err(ReadAnchoredError::Other)?;
        check_existing_target_parents_no_symlink(home, Path::new(canonical_rel))
            .map_err(ReadAnchoredError::Other)?;
        let full = home.join(canonical_rel);
        #[cfg(windows)]
        let file = {
            use std::ffi::OsString;
            use std::os::windows::ffi::OsStringExt;
            use std::os::windows::fs::OpenOptionsExt;
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                GetFinalPathNameByHandleW, FILE_FLAG_OPEN_REPARSE_POINT, VOLUME_NAME_DOS,
            };

            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&full)
                .map_err(|e| ReadAnchoredError::Other(format!("open '{}': {e}", full.display())))?;
            let meta = file
                .metadata()
                .map_err(|e| ReadAnchoredError::Other(format!("stat '{}': {e}", full.display())))?;
            if meta.file_type().is_symlink() {
                return Err(ReadAnchoredError::Other(format!(
                    "concurrent symlink detected at '{}'",
                    full.display()
                )));
            }
            if !meta.file_type().is_file() {
                return Err(ReadAnchoredError::NotRegularFile);
            }
            // Verify the opened handle itself still resides inside canonical `home`.
            // SAFETY: live opened file handle; zero-size query requests buffer length.
            let required = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle(),
                    std::ptr::null_mut(),
                    0,
                    VOLUME_NAME_DOS,
                )
            };
            if required == 0 || required > 32_768 {
                return Err(ReadAnchoredError::Other(format!(
                    "cannot verify canonical path of opened handle '{}'",
                    full.display()
                )));
            }
            let mut buf = vec![0u16; required as usize];
            // SAFETY: writable buffer of capacity `required`.
            let len = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle(),
                    buf.as_mut_ptr(),
                    required,
                    VOLUME_NAME_DOS,
                )
            };
            if len == 0 || len >= required {
                return Err(ReadAnchoredError::Other(format!(
                    "opened handle path changed during inspection '{}'",
                    full.display()
                )));
            }
            let final_path = PathBuf::from(OsString::from_wide(&buf[..len as usize]));
            if !final_path.starts_with(home) {
                return Err(ReadAnchoredError::Other(format!(
                    "opened file '{}' escaped home boundary",
                    full.display()
                )));
            }
            if let Some(reason) = resolved_target_exclusion_reason(home, &final_path) {
                return Err(ReadAnchoredError::Other(format!(
                    "opened file '{}' resolved to excluded target ({reason})",
                    full.display()
                )));
            }
            if meta.len() > max_bytes {
                return Err(ReadAnchoredError::ExceedsLimit);
            }
            file
        };
        #[cfg(not(windows))]
        let file = {
            let sym = fs::symlink_metadata(&full)
                .map_err(|e| ReadAnchoredError::Other(format!("stat '{}': {e}", full.display())))?;
            if sym.file_type().is_symlink() {
                return Err(ReadAnchoredError::Other(format!(
                    "concurrent symlink detected at '{}'",
                    full.display()
                )));
            }
            if !sym.file_type().is_file() {
                return Err(ReadAnchoredError::NotRegularFile);
            }
            if sym.len() > max_bytes {
                return Err(ReadAnchoredError::ExceedsLimit);
            }
            fs::OpenOptions::new()
                .read(true)
                .open(&full)
                .map_err(|e| ReadAnchoredError::Other(format!("open '{}': {e}", full.display())))?
        };
        let mut bytes = Vec::new();
        file.take(max_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| ReadAnchoredError::Other(format!("read '{}': {e}", full.display())))?;
        if bytes.len() as u64 > max_bytes {
            return Err(ReadAnchoredError::ExceedsLimit);
        }
        Ok((bytes, None))
    }
}

fn normalized_source_mode(rel_path: &str, raw_mode: Option<u32>) -> (bool, Option<u32>) {
    let leaf = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let is_owner_only_cfg = OWNER_ONLY_CONFIG_BASENAMES.contains(&leaf);
    let Some(mode) = raw_mode else {
        return (false, if is_owner_only_cfg { Some(0o600) } else { None });
    };
    let exec = (mode & 0o111) != 0;
    if is_owner_only_cfg {
        return (false, Some(0o600));
    }
    let private = (mode & 0o077) == 0;
    let clamped = match (exec, private) {
        (true, true) => 0o700,
        (true, false) => 0o755,
        (false, true) => 0o600,
        (false, false) => 0o644,
    };
    (exec, Some(clamped))
}

fn read_file_capped(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| format!("open '{}': {e}", path.display()))?
    };
    #[cfg(not(unix))]
    let file = fs::OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| format!("open '{}': {e}", path.display()))?;

    let meta = file
        .metadata()
        .map_err(|e| format!("stat '{}': {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "file '{}' exceeds maximum size ({} > {max_bytes} bytes)",
            path.display(),
            meta.len()
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read '{}': {e}", path.display()))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "file '{}' grew beyond maximum size ({max_bytes} bytes)",
            path.display()
        ));
    }
    Ok(bytes)
}

fn is_ignored_dir_name(name: &str) -> bool {
    IGNORED_DIR_NAMES.contains(&name)
}

fn is_ignored_file_name(name: &str) -> bool {
    if IGNORED_FILE_NAMES.contains(&name) {
        return true;
    }
    if name.contains(".bak.") || name.contains(".bak-") {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    IGNORED_FILE_SUFFIXES.iter().any(|suf| lower.ends_with(suf))
}

fn is_secret_file_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower == ".env.example" || lower == ".env.sample" || lower == ".env.template" {
        return false;
    }
    if lower.starts_with(".env.") {
        return true;
    }
    if SECRET_FILE_BASENAMES.contains(&lower.as_str()) {
        return true;
    }
    SECRET_FILE_SUFFIXES.iter().any(|suf| lower.ends_with(suf))
}

fn home_path_aliases(home: &Path) -> Vec<String> {
    let canonical = home
        .to_string_lossy()
        .trim_end_matches(['/', '\\'])
        .to_string();
    let mut aliases = vec![canonical.clone()];
    #[cfg(target_os = "macos")]
    {
        if let Some(rest) = canonical.strip_prefix("/private/var/") {
            aliases.push(format!("/var/{rest}"));
        } else if let Some(rest) = canonical.strip_prefix("/private/tmp/") {
            aliases.push(format!("/tmp/{rest}"));
        }
    }
    aliases.sort_by(|a, b| b.len().cmp(&a.len()).then(a.cmp(b)));
    aliases.dedup();
    aliases
}

fn template_home_in_text(text: &str, home_aliases: &[String]) -> (String, bool) {
    let mut current = text.to_string();
    let mut replaced_any = false;
    for alias in home_aliases {
        if alias.is_empty() {
            continue;
        }
        let (next, changed) = replace_bounded_home(&current, alias, HOME_PLACEHOLDER);
        if changed {
            current = next;
            replaced_any = true;
        }
    }
    (current, replaced_any)
}

fn replace_bounded_home(text: &str, needle: &str, replacement: &str) -> (String, bool) {
    if !text.contains(needle) {
        return (text.to_string(), false);
    }
    let bytes = text.as_bytes();
    let nlen = needle.len();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    let mut changed = false;

    while let Some(rel_idx) = text[pos..].find(needle) {
        let start = pos + rel_idx;
        let end = start + nlen;
        let prev_ok = if start == 0 {
            true
        } else {
            let b = bytes[start - 1];
            !b.is_ascii_alphanumeric() && b != b'_' && b != b'-' && b != b'.'
        };
        let next_ok = if end == bytes.len() {
            true
        } else {
            matches!(
                bytes[end],
                b'/' | b'\\'
                    | b'"'
                    | b'\''
                    | b' '
                    | b'\t'
                    | b'\n'
                    | b'\r'
                    | b':'
                    | b','
                    | b';'
                    | b')'
                    | b']'
                    | b'}'
            )
        };

        out.push_str(&text[pos..start]);
        if prev_ok && next_ok {
            out.push_str(replacement);
            changed = true;
        } else {
            out.push_str(needle);
        }
        pos = end;
    }
    out.push_str(&text[pos..]);
    (out, changed)
}

fn screen_bundle_secrets(rel_path: &str, content: &str) -> Result<(), String> {
    screen_secrets(rel_path, content)?;

    if contains_prefixed_token(content, "sk-", 20)
        || contains_prefixed_token(content, "pa-", 20)
        || contains_bearer_token(content)
    {
        return Err(format!(
            "secret token pattern rejected in '{rel_path}' (redacted)"
        ));
    }

    if is_structured_config_path(rel_path) {
        if rel_path.to_ascii_lowercase().ends_with(".json") {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(content) {
                screen_json_secrets(rel_path, &value)?;
            } else {
                screen_kv_lines(rel_path, content)?;
            }
        } else {
            screen_kv_lines(rel_path, content)?;
        }
    }

    Ok(())
}

/// Screens binary/Base64 payloads (SQLite magic, UTF-8 text smuggled via
/// Base64, UTF-16 BOM text configs, and raw ASCII token/PEM signatures) so
/// bundle encoding labels can never weaken secret screening.
fn screen_binary_payload_secrets(rel_path: &str, bytes: &[u8]) -> Result<(), String> {
    if bytes.starts_with(SQLITE_MAGIC) {
        return Err(format!("SQLite database payload rejected in '{rel_path}'"));
    }
    if let Ok(utf8_text) = std::str::from_utf8(bytes) {
        return screen_bundle_secrets(rel_path, utf8_text);
    }
    if let Some(decoded) = decode_utf16_bom(bytes) {
        screen_bundle_secrets(rel_path, &decoded)?;
    }
    // Scan raw ASCII runs in binary payloads for credential markers/tokens.
    let lossy = String::from_utf8_lossy(bytes);
    screen_secrets(rel_path, &lossy)?;
    if contains_prefixed_token(&lossy, "sk-", 20)
        || contains_prefixed_token(&lossy, "pa-", 20)
        || contains_bearer_token(&lossy)
    {
        return Err(format!(
            "secret token pattern rejected in binary payload '{rel_path}' (redacted)"
        ));
    }
    Ok(())
}

fn decode_utf16_bom(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 4 || !(bytes.len() - 2).is_multiple_of(2) {
        return None;
    }
    let units: Vec<u16> = if bytes.starts_with(&[0xFF, 0xFE]) {
        bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect()
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect()
    } else {
        return None;
    };
    Some(String::from_utf16_lossy(&units))
}

fn is_structured_config_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.ends_with(".json")
        || lower.ends_with(".toml")
        || lower.ends_with(".yaml")
        || lower.ends_with(".yml")
        || lower.ends_with(".ini")
        || lower.ends_with(".conf")
}

fn is_sensitive_key_name(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if matches!(
        normalized.as_str(),
        "authorization"
            | "proxyauthorization"
            | "xapikey"
            | "apikey"
            | "apisecret"
            | "authtoken"
            | "accesstoken"
            | "refreshtoken"
            | "clientsecret"
            | "privatekey"
            | "secretkey"
            | "password"
            | "passwd"
            | "passphrase"
            | "bearertoken"
            | "bottoken"
            | "cookie"
            | "setcookie"
            | "token"
            | "secret"
            | "credential"
            | "credentials"
    ) {
        return true;
    }
    const SENSITIVE_SUFFIXES: &[&str] = &[
        "apikey",
        "apisecret",
        "secretkey",
        "privatekey",
        "authtoken",
        "accesstoken",
        "refreshtoken",
        "bearertoken",
        "bottoken",
        "clientsecret",
        "password",
        "passwd",
        "passphrase",
    ];
    SENSITIVE_SUFFIXES
        .iter()
        .any(|suf| normalized.ends_with(suf))
}

fn is_env_var_reference(s: &str) -> bool {
    let body = if let Some(inner) = s.strip_prefix("${").and_then(|r| r.strip_suffix('}')) {
        inner
    } else if let Some(inner) = s.strip_prefix('$') {
        inner
    } else {
        return false;
    };
    let mut chars = body.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn looks_like_placeholder_value(val: &str) -> bool {
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    // Strip leading "Bearer " / "Basic " when checking whether the token itself is a placeholder.
    let inner = trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
        .or_else(|| trimmed.strip_prefix("Basic "))
        .or_else(|| trimmed.strip_prefix("basic "))
        .map(str::trim)
        .unwrap_or(trimmed);
    if inner.is_empty() {
        return true;
    }
    let inner_lower = inner.to_ascii_lowercase();
    is_env_var_reference(inner)
        || inner.starts_with("vault:")
        || inner.starts_with("env:")
        || inner.starts_with("op://")
        || inner.starts_with('<')
        || inner.starts_with("{{")
        || inner_lower.starts_with("your_")
        || inner_lower.starts_with("your-")
        || lower.contains("placeholder")
        || lower.contains("redacted")
        || lower.contains("example")
        || lower.contains("changeme")
        || lower.contains("dummy")
        || inner
            .chars()
            .all(|c| c == '*' || c == 'x' || c == 'X' || c == '.')
}

fn screen_json_secrets(rel_path: &str, value: &serde_json::Value) -> Result<(), String> {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                if is_sensitive_key_name(k) {
                    if let Some(s) = v.as_str() {
                        if !looks_like_placeholder_value(s) {
                            return Err(format!(
                                "secret field '{k}' rejected in '{rel_path}' (redacted)"
                            ));
                        }
                    }
                }
                screen_json_secrets(rel_path, v)?;
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                screen_json_secrets(rel_path, item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn screen_kv_lines(rel_path: &str, content: &str) -> Result<(), String> {
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        let split = line.split_once('=').or_else(|| line.split_once(':'));
        let Some((raw_key, raw_val)) = split else {
            continue;
        };
        let key = raw_key.trim().trim_matches('"').trim_matches('\'');
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            continue;
        }
        if !is_sensitive_key_name(key) {
            continue;
        }
        let val = raw_val
            .trim()
            .trim_end_matches(',')
            .trim()
            .trim_matches('"')
            .trim_matches('\'');
        if !looks_like_placeholder_value(val) {
            return Err(format!(
                "secret assignment '{key}' rejected in '{rel_path}' (redacted)"
            ));
        }
    }
    Ok(())
}

fn contains_bearer_token(content: &str) -> bool {
    let bytes = content.as_bytes();
    let lower = content.to_ascii_lowercase();
    let needle = "bearer ";
    let mut search_from = 0;
    while let Some(rel) = lower[search_from..].find(needle) {
        let start = search_from + rel;
        let prev_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let token_start = start + needle.len();
        if prev_ok && token_start < bytes.len() {
            let rest = &content[token_start..];
            let token_len = rest
                .bytes()
                .take_while(|b| {
                    !b.is_ascii_whitespace()
                        && !matches!(b, b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}')
                })
                .count();
            if token_len >= 8 {
                let token = &rest[..token_len];
                if !looks_like_placeholder_value(token) {
                    return true;
                }
            }
        }
        search_from = token_start;
    }
    false
}

fn contains_prefixed_token(content: &str, prefix: &str, min_tail_len: usize) -> bool {
    let bytes = content.as_bytes();
    let plen = prefix.len();
    let mut search_from = 0;
    while let Some(rel) = content[search_from..].find(prefix) {
        let start = search_from + rel;
        let prev_ok = start == 0 || {
            let b = bytes[start - 1];
            !b.is_ascii_alphanumeric() && b != b'_' && b != b'-'
        };
        if prev_ok {
            let tail_start = start + plen;
            let tail_len = bytes[tail_start..]
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_' || **b == b'-')
                .count();
            if tail_len >= min_tail_len {
                let tail = &content[tail_start..tail_start + tail_len];
                let repeated = tail
                    .bytes()
                    .next()
                    .is_some_and(|first| tail.bytes().all(|b| b == first));
                let lower = tail.to_ascii_lowercase();
                if !repeated
                    && !lower.contains("placeholder")
                    && !lower.contains("example")
                    && !lower.contains("redacted")
                {
                    return true;
                }
            }
        }
        search_from = start + plen;
    }
    false
}

fn icloud_drive_root(home: &Path) -> PathBuf {
    home.join("Library")
        .join("Mobile Documents")
        .join("com~apple~CloudDocs")
}

fn icloud_bundle_dir(home: &Path) -> PathBuf {
    icloud_drive_root(home)
        .join("Tachi")
        .join("harness-bundles")
}

fn default_local_bundle_dir(home: &Path) -> PathBuf {
    home.join(".tachi").join("sync").join("harness")
}

fn ensure_icloud_drive_mounted(home: &Path) -> Result<PathBuf, String> {
    let root = icloud_drive_root(home);
    let meta = fs::symlink_metadata(&root).map_err(|_| {
        format!(
            "iCloud Drive is not enabled or mounted at '{}'. Enable iCloud Drive in macOS System Settings, or pass --output <file> / --to <dir>.",
            root.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(format!(
            "iCloud Drive path '{}' is not a real directory",
            root.display()
        ));
    }
    Ok(icloud_bundle_dir(home))
}

fn resolve_pack_destination(
    home: &Path,
    options: &PackOptions,
    source_host: &str,
    created_at: &str,
    bundle_id: &str,
) -> Result<(PathBuf, String, Option<PathBuf>), String> {
    let filename = format!(
        "{source_host}-{}-{}{BUNDLE_SUFFIX}",
        compact_utc_timestamp(created_at),
        &bundle_id.replace('-', "")[..6]
    );

    if let Some(ref output) = options.output {
        let abs_output = if output.is_absolute() {
            output.clone()
        } else {
            std::env::current_dir()
                .map_err(|e| format!("resolve current working directory: {e}"))?
                .join(output)
        };
        return Ok((abs_output, "explicit_file".to_string(), None));
    }

    match options.to.as_deref() {
        Some(target) if target.eq_ignore_ascii_case("icloud") => {
            let dir = ensure_icloud_drive_mounted(home)?;
            Ok((dir.join(filename), "icloud_drive".to_string(), Some(dir)))
        }
        Some(target) => {
            let dir = expand_tilde_path(target, home);
            let abs_dir = if dir.is_absolute() {
                dir
            } else {
                std::env::current_dir()
                    .map_err(|e| format!("resolve current working directory: {e}"))?
                    .join(dir)
            };
            if let Ok(meta) = fs::symlink_metadata(&abs_dir) {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(format!(
                        "--to expects 'icloud' or a directory path, got '{}'; use --output for an explicit file path",
                        abs_dir.display()
                    ));
                }
            }
            Ok((
                abs_dir.join(filename),
                "directory".to_string(),
                Some(abs_dir),
            ))
        }
        None => {
            let dir = default_local_bundle_dir(home);
            Ok((dir.join(filename), "local_default".to_string(), Some(dir)))
        }
    }
}

#[cfg(target_os = "macos")]
fn rename_noreplace_at(
    parent: &fs::File,
    from: &std::ffi::CString,
    to: &std::ffi::CString,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: live parent directory fd and sibling NUL-terminated filenames.
    let rc = unsafe {
        libc::renameatx_np(
            parent.as_raw_fd(),
            from.as_ptr(),
            parent.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn rename_noreplace_at(
    parent: &fs::File,
    from: &std::ffi::CString,
    to: &std::ffi::CString,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: live parent directory fd and sibling NUL-terminated filenames.
    let rc = unsafe {
        libc::renameat2(
            parent.as_raw_fd(),
            from.as_ptr(),
            parent.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn rename_noreplace_at(
    _parent: &fs::File,
    _from: &std::ffi::CString,
    _to: &std::ffi::CString,
) -> std::io::Result<()> {
    Err(std::io::Error::from_raw_os_error(libc::ENOTSUP))
}

#[cfg(target_os = "macos")]
fn is_noreplace_unsupported(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::ENOTSUP) | Some(libc::EOPNOTSUPP) | Some(libc::EINVAL)
    )
}

#[cfg(target_os = "linux")]
fn is_noreplace_unsupported(err: &std::io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::ENOTSUP) | Some(libc::ENOSYS) | Some(libc::EINVAL)
    )
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn is_noreplace_unsupported(_err: &std::io::Error) -> bool {
    true
}

/// Publishes a synced sibling temp file exclusively onto `dest` without
/// overwriting any existing entry and without requiring hard-link support on
/// exFAT/FAT volumes.
#[cfg(unix)]
fn publish_sibling_exclusive_at(
    parent: &fs::File,
    c_tmp: &std::ffi::CString,
    c_dest: &std::ffi::CString,
    display_label: &str,
) -> Result<(), String> {
    use std::os::fd::AsRawFd;

    match rename_noreplace_at(parent, c_tmp, c_dest) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(format!(
            "refusing to overwrite existing path '{display_label}'"
        )),
        Err(err) if is_noreplace_unsupported(&err) => {
            // Fallback for Unix filesystems without RENAME_EXCL/RENAME_NOREPLACE.
            // SAFETY: live parent fd and sibling NUL-terminated names; linkat fails on collision.
            if unsafe {
                libc::linkat(
                    parent.as_raw_fd(),
                    c_tmp.as_ptr(),
                    parent.as_raw_fd(),
                    c_dest.as_ptr(),
                    0,
                )
            } < 0
            {
                let link_err = std::io::Error::last_os_error();
                if link_err.kind() == std::io::ErrorKind::AlreadyExists {
                    return Err(format!(
                        "refusing to overwrite existing path '{display_label}'"
                    ));
                }
                return Err(format!("exclusive publish '{display_label}': {link_err}"));
            }
            // SAFETY: remove temp link after atomic publish.
            unsafe {
                libc::unlinkat(parent.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
            Ok(())
        }
        Err(err) => Err(format!("exclusive publish '{display_label}': {err}")),
    }
}

#[cfg(windows)]
fn publish_sibling_exclusive_non_unix(
    tmp_path: &Path,
    dest: &Path,
    display_label: &str,
) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};

    let to_wide = |p: &Path| -> Vec<u16> {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let w_tmp = to_wide(tmp_path);
    let w_dest = to_wide(dest);
    // Omitting MOVEFILE_REPLACE_EXISTING fails with ALREADY_EXISTS if dest exists
    // and works atomically on both NTFS and exFAT/FAT32 volumes without hard links.
    // SAFETY: NUL-terminated UTF-16 paths in the same directory.
    let ok = unsafe { MoveFileExW(w_tmp.as_ptr(), w_dest.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(format!(
                "refusing to overwrite existing path '{display_label}'"
            ));
        }
        return Err(format!("exclusive publish '{display_label}': {err}"));
    }
    Ok(())
}

#[cfg(all(not(unix), not(windows)))]
fn publish_sibling_exclusive_non_unix(
    tmp_path: &Path,
    dest: &Path,
    display_label: &str,
) -> Result<(), String> {
    fs::hard_link(tmp_path, dest).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            format!("refusing to overwrite existing path '{display_label}'")
        } else {
            format!("exclusive publish '{display_label}': {e}")
        }
    })?;
    let _ = fs::remove_file(tmp_path);
    Ok(())
}

/// Publishes an immutable bundle atomically and exclusively: refuses to
/// overwrite any existing file, symlink, or directory, writes to a synced
/// sibling temp file (`0600`), publishes exclusively via no-replace rename
/// (compatible with exFAT/APFS/ext4/NTFS), and fsyncs the parent directory.
fn publish_immutable_bundle_file(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;

    if fs::symlink_metadata(dest).is_ok() {
        return Err(format!(
            "refusing to overwrite existing path '{}'; harness bundles are immutable — choose a new path",
            dest.display()
        ));
    }
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| format!("invalid bundle output path '{}'", dest.display()))?;
    let leaf = dest
        .file_name()
        .ok_or_else(|| format!("invalid bundle filename '{}'", dest.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("create bundle directory '{}': {e}", parent.display()))?;

    #[cfg(unix)]
    {
        use std::os::fd::{AsRawFd, FromRawFd};

        let parent_dir = fs::OpenOptions::new()
            .read(true)
            .open(parent)
            .map_err(|e| format!("open bundle directory '{}': {e}", parent.display()))?;
        let c_dest = c_component(leaf)?;
        let tmp_name = format!(".tachi-bundle-pub.tmp.{}", uuid::Uuid::new_v4().as_simple());
        let c_tmp = c_component(std::ffi::OsStr::new(&tmp_name))?;
        // SAFETY: live parent directory fd, NUL-terminated sibling temp name, O_CREAT|O_EXCL|O_NOFOLLOW.
        let tmp_fd = unsafe {
            libc::openat(
                parent_dir.as_raw_fd(),
                c_tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if tmp_fd < 0 {
            return Err(format!(
                "open temp '{tmp_name}': {}",
                std::io::Error::last_os_error()
            ));
        }
        let res = (|| -> Result<(), String> {
            // SAFETY: fresh owned fd from openat.
            let mut file = unsafe { fs::File::from_raw_fd(tmp_fd) };
            file.write_all(bytes)
                .and_then(|_| file.sync_all())
                .map_err(|e| format!("write temp '{tmp_name}': {e}"))?;
            drop(file);

            publish_sibling_exclusive_at(
                &parent_dir,
                &c_tmp,
                &c_dest,
                &format!("{} (harness bundles are immutable)", dest.display()),
            )?;
            let _ = parent_dir.sync_all();
            Ok(())
        })();
        if res.is_err() {
            unsafe {
                libc::unlinkat(parent_dir.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
        }
        res
    }
    #[cfg(not(unix))]
    {
        let _ = leaf;
        let tmp_path = dest.with_file_name(format!(
            ".tachi-bundle-pub.tmp.{}",
            uuid::Uuid::new_v4().as_simple()
        ));
        let res = (|| -> Result<(), String> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .map_err(|e| format!("open temp '{}': {e}", tmp_path.display()))?;
            file.write_all(bytes)
                .and_then(|_| file.sync_all())
                .map_err(|e| format!("write temp '{}': {e}", tmp_path.display()))?;
            drop(file);
            publish_sibling_exclusive_non_unix(
                &tmp_path,
                dest,
                &format!("{} (harness bundles are immutable)", dest.display()),
            )
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        res
    }
}

fn resolve_restore_source(
    home: &Path,
    from: Option<&str>,
) -> Result<(PathBuf, Vec<String>), String> {
    let source_path = match from {
        None => default_local_bundle_dir(home),
        Some(raw) if raw.eq_ignore_ascii_case("icloud") => ensure_icloud_drive_mounted(home)?,
        Some(raw) => expand_tilde_path(raw, home),
    };

    let is_icloud = from.is_some_and(|raw| raw.eq_ignore_ascii_case("icloud"));
    let meta = match fs::symlink_metadata(&source_path) {
        Ok(m) => m,
        Err(e) if is_icloud && e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "no harness bundles found in iCloud Drive yet at '{}'; run `tachi harness pack --to icloud` on the source Mac first",
                source_path.display()
            ));
        }
        Err(e) => {
            return Err(format!(
                "inspect restore source '{}': {e}",
                source_path.display()
            ));
        }
    };
    if meta.file_type().is_symlink() {
        return Err(format!(
            "symlink restore source is not allowed: {}",
            source_path.display()
        ));
    }
    if meta.file_type().is_file() {
        return Ok((source_path, Vec::new()));
    }
    if !meta.file_type().is_dir() {
        return Err(format!(
            "restore source '{}' is neither a regular file nor a directory",
            source_path.display()
        ));
    }

    select_newest_bundle_in_dir(&source_path)
}

fn select_newest_bundle_in_dir(dir: &Path) -> Result<(PathBuf, Vec<String>), String> {
    let mut candidates: Vec<(i128, String, PathBuf)> = Vec::new();
    let mut evicted: Vec<String> = Vec::new();

    for entry in
        fs::read_dir(dir).map_err(|e| format!("read bundle dir '{}': {e}", dir.display()))?
    {
        let entry = entry.map_err(|e| format!("read dir entry in '{}': {e}", dir.display()))?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let path = entry.path();
        if name.starts_with('.') && name.ends_with(".harness-bundle.json.icloud") {
            evicted.push(path.display().to_string());
            continue;
        }
        if !name.ends_with(BUNDLE_SUFFIX) || name.starts_with('.') {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let Some((ts_nanos, _header)) = probe_bundle_header(&path) else {
            continue;
        };
        candidates.push((ts_nanos, name, path));
    }

    evicted.sort();
    if candidates.is_empty() {
        if !evicted.is_empty() {
            return Err(format!(
                "no downloaded harness bundle found in '{}', but {} evicted iCloud placeholder(s) exist ({}). Download first with `brctl download \"{}\"` or via Finder.",
                dir.display(),
                evicted.len(),
                evicted.join(", "),
                evicted[0]
            ));
        }
        return Err(format!(
            "no valid '*{BUNDLE_SUFFIX}' bundle found in '{}'",
            dir.display()
        ));
    }

    candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let newest = candidates
        .pop()
        .map(|(_, _, p)| p)
        .ok_or_else(|| "missing bundle candidate".to_string())?;
    Ok((newest, evicted))
}

fn probe_bundle_header(path: &Path) -> Option<(i128, BundleHeaderProbe)> {
    let bytes = read_file_capped(path, MAX_BUNDLE_JSON_BYTES).ok()?;
    let header: BundleHeaderProbe = serde_json::from_slice(&bytes).ok()?;
    if header.schema_version != BUNDLE_SCHEMA || header.bundle_id.is_empty() {
        return None;
    }
    let ts = header.created_at.parse::<jiff::Timestamp>().ok()?;
    Some((ts.as_nanosecond(), header))
}

/// Prunes older integrity-verified bundles belonging strictly to `source_host`
/// (verified via full `load_and_validate_bundle` checksum validation so a
/// tampered `source_host` header can never cause deletion of another host's
/// snapshot) and never prunes the bundle just written by this pack run.
fn prune_old_bundles(
    dir: &Path,
    source_host: &str,
    just_written_id: &str,
    just_written_path: &Path,
    keep: usize,
) -> Result<Vec<String>, String> {
    let mut matching: Vec<(i128, bool, String, PathBuf)> = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return Ok(Vec::new());
    };
    for entry in rd.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !name.ends_with(BUNDLE_SUFFIX) || name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
            continue;
        }
        let Ok(validated) = load_and_validate_bundle(&path) else {
            continue;
        };
        if validated.source_host != source_host {
            continue;
        }
        let Ok(ts) = validated.created_at.parse::<jiff::Timestamp>() else {
            continue;
        };
        let is_current = validated.bundle_id == just_written_id || path == just_written_path;
        matching.push((ts.as_nanosecond(), is_current, name, path));
    }

    // Sort oldest first; tie-break so the just-written bundle is always kept last.
    matching.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    if matching.len() <= keep {
        return Ok(Vec::new());
    }
    let remove_count = matching.len() - keep;
    let mut pruned = Vec::with_capacity(remove_count);
    for (_, is_current, _, path) in matching.into_iter().take(remove_count) {
        if is_current {
            continue;
        }
        fs::remove_file(&path)
            .map_err(|e| format!("prune old bundle '{}': {e}", path.display()))?;
        pruned.push(path.display().to_string());
    }
    Ok(pruned)
}

fn load_and_validate_bundle(path: &Path) -> Result<HarnessConfigBundle, String> {
    let bytes = read_file_capped(path, MAX_BUNDLE_JSON_BYTES)?;
    let bundle: HarnessConfigBundle = serde_json::from_slice(&bytes)
        .map_err(|e| format!("parse harness bundle '{}': {e}", path.display()))?;

    if bundle.schema_version != BUNDLE_SCHEMA {
        return Err(format!(
            "unsupported bundle schema_version '{}'; expected '{BUNDLE_SCHEMA}'",
            bundle.schema_version
        ));
    }
    if bundle.bundle_id.is_empty() || bundle.source_host.is_empty() {
        return Err("bundle metadata is missing bundle_id or source_host".to_string());
    }
    bundle
        .created_at
        .parse::<jiff::Timestamp>()
        .map_err(|e| format!("invalid bundle created_at timestamp: {e}"))?;
    if bundle.entries.is_empty() {
        return Err("bundle contains no entries".to_string());
    }
    if bundle.entries.len() > MAX_BUNDLE_ENTRIES {
        return Err(format!(
            "bundle exceeds maximum entry count ({} > {MAX_BUNDLE_ENTRIES})",
            bundle.entries.len()
        ));
    }
    if !is_sha256_hex(&bundle.bundle_sha256) {
        return Err("invalid bundle_sha256 format".to_string());
    }

    let mut seen_paths = BTreeSet::new();
    let mut case_tracker = CaseCollisionTracker::default();
    let mut total_bytes: u64 = 0;

    for entry in &bundle.entries {
        if !BUNDLE_SUPPORTED_HOSTS.contains(&entry.host.as_str()) {
            return Err(format!(
                "bundle entry has unsupported host '{}'",
                entry.host
            ));
        }
        validate_relative_bundle_path(&entry.rel_path)?;
        validate_entry_allowed_for_host(&entry.host, &entry.rel_path)?;
        if !seen_paths.insert(entry.rel_path.clone()) {
            return Err(format!("duplicate bundle entry '{}'", entry.rel_path));
        }
        case_tracker.check_and_insert(&entry.rel_path)?;
        if !is_sha256_hex(&entry.sha256) {
            return Err(format!("invalid entry sha256 for '{}'", entry.rel_path));
        }
        if let Some(mode) = entry.unix_mode {
            if !matches!(mode, 0o600 | 0o644 | 0o700 | 0o755) {
                return Err(format!(
                    "unsupported unix_mode {mode:#o} for bundle entry '{}'",
                    entry.rel_path
                ));
            }
        }

        let payload_bytes = match entry.encoding {
            EntryEncoding::Utf8 => {
                screen_bundle_secrets(&entry.rel_path, &entry.content)?;
                entry.content.as_bytes().to_vec()
            }
            EntryEncoding::Base64 => {
                if entry.templated_home {
                    return Err(format!(
                        "base64 entry '{}' cannot set templated_home=true",
                        entry.rel_path
                    ));
                }
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(&entry.content)
                    .map_err(|e| format!("decode base64 entry '{}': {e}", entry.rel_path))?;
                screen_binary_payload_secrets(&entry.rel_path, &decoded)?;
                decoded
            }
        };

        if payload_bytes.len() as u64 != entry.size_bytes {
            return Err(format!(
                "size mismatch for bundle entry '{}' (declared {}, actual {})",
                entry.rel_path,
                entry.size_bytes,
                payload_bytes.len()
            ));
        }
        if entry.size_bytes > MAX_BUNDLE_FILE_BYTES {
            return Err(format!(
                "bundle entry '{}' exceeds max file size ({MAX_BUNDLE_FILE_BYTES} bytes)",
                entry.rel_path
            ));
        }
        total_bytes = total_bytes
            .checked_add(entry.size_bytes)
            .ok_or_else(|| "bundle total size overflow".to_string())?;
        if total_bytes > MAX_BUNDLE_TOTAL_BYTES {
            return Err(format!(
                "bundle payload exceeds max total size ({MAX_BUNDLE_TOTAL_BYTES} bytes)"
            ));
        }
        let actual_sha = sha256_hex(&payload_bytes);
        if actual_sha != entry.sha256 {
            return Err(format!(
                "checksum mismatch for bundle entry '{}'",
                entry.rel_path
            ));
        }
    }

    let expected_bundle_sha = compute_bundle_sha256(
        &bundle.bundle_id,
        &bundle.created_at,
        &bundle.source_host,
        &bundle.credential_policy,
        &bundle.hosts,
        &bundle.entries,
    );
    if expected_bundle_sha != bundle.bundle_sha256 {
        return Err("bundle_sha256 integrity verification failed".to_string());
    }

    Ok(bundle)
}

fn validate_relative_bundle_path(rel: &str) -> Result<(), String> {
    if rel.is_empty()
        || rel.len() > MAX_BUNDLE_PATH_BYTES
        || rel.starts_with('/')
        || rel.ends_with('/')
        || rel.contains('\\')
        || rel.contains('\0')
    {
        return Err(format!("invalid bundle relative path '{rel}'"));
    }
    let path = Path::new(rel);
    let mut count = 0usize;
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                if seg.is_empty() {
                    return Err(format!("empty segment in bundle path '{rel}'"));
                }
                count += 1;
                if count > MAX_BUNDLE_PATH_DEPTH {
                    return Err(format!(
                        "bundle path exceeds maximum depth ({MAX_BUNDLE_PATH_DEPTH} segments): '{rel}'"
                    ));
                }
            }
            _ => return Err(format!("non-normalized bundle path '{rel}'")),
        }
    }
    if count == 0 {
        return Err(format!("empty bundle path '{rel}'"));
    }
    Ok(())
}

fn validate_entry_allowed_for_host(host: &str, rel_path: &str) -> Result<(), String> {
    let spec = host_spec(host).ok_or_else(|| format!("unsupported host '{host}'"))?;

    if spec.excluded_credential_files.contains(&rel_path) {
        return Err(format!(
            "credential file '{rel_path}' is forbidden in harness bundles"
        ));
    }
    if host == "codex"
        && rel_path
            .strip_prefix(".codex/")
            .is_some_and(|name| name.starts_with("api-") && name.ends_with(".config.toml"))
    {
        return Err(format!(
            "credential file '{rel_path}' is forbidden in harness bundles"
        ));
    }

    let segments: Vec<&str> = rel_path.split('/').collect();
    if let Some(leaf) = segments.last() {
        if is_secret_file_name(leaf) || is_ignored_file_name(leaf) {
            return Err(format!(
                "forbidden or non-portable filename in bundle entry '{rel_path}'"
            ));
        }
    }
    for dir_seg in &segments[..segments.len().saturating_sub(1)] {
        if is_ignored_dir_name(dir_seg) {
            return Err(format!(
                "forbidden directory segment '{dir_seg}' in bundle entry '{rel_path}'"
            ));
        }
    }

    let in_files = spec.files.contains(&rel_path);
    let in_dirs = spec.dirs.iter().any(|dir| {
        rel_path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/') && rest.len() > 1)
    });
    if !in_files && !in_dirs {
        return Err(format!(
            "bundle entry '{rel_path}' is outside the allowlist for host '{host}'"
        ));
    }
    Ok(())
}

fn compute_bundle_sha256(
    bundle_id: &str,
    created_at: &str,
    source_host: &str,
    credential_policy: &str,
    hosts: &[String],
    entries: &[BundleEntry],
) -> String {
    let mut sorted_entries: Vec<&BundleEntry> = entries.iter().collect();
    sorted_entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let mut hasher = Sha256::new();
    hasher.update(BUNDLE_SCHEMA.as_bytes());
    hasher.update(b"\n");
    hasher.update(bundle_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(created_at.as_bytes());
    hasher.update(b"\0");
    hasher.update(source_host.as_bytes());
    hasher.update(b"\0");
    hasher.update(credential_policy.as_bytes());
    hasher.update(b"\n");
    for h in hosts {
        hasher.update(h.as_bytes());
        hasher.update(b",");
    }
    hasher.update(b"\n");
    for e in sorted_entries {
        hasher.update(e.host.as_bytes());
        hasher.update(b"\0");
        hasher.update(e.rel_path.as_bytes());
        hasher.update(b"\0");
        hasher.update(match e.encoding {
            EntryEncoding::Utf8 => b"utf8".as_slice(),
            EntryEncoding::Base64 => b"base64".as_slice(),
        });
        hasher.update(b"\0");
        hasher.update(e.sha256.as_bytes());
        hasher.update(b"\0");
        hasher.update(if e.executable { b"1" } else { b"0" });
        hasher.update(b"\0");
        if let Some(m) = e.unix_mode {
            hasher.update(format!("{m:o}").as_bytes());
        }
        hasher.update(b"\0");
        hasher.update(if e.templated_home { b"1" } else { b"0" });
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

fn render_entry_bytes(entry: &BundleEntry, target_home_str: &str) -> Result<Vec<u8>, String> {
    match entry.encoding {
        EntryEncoding::Utf8 => {
            if entry.templated_home {
                let lower = entry.rel_path.to_ascii_lowercase();
                let replacement = if target_home_str.contains('\\') {
                    if lower.ends_with(".json") {
                        target_home_str.replace('\\', "\\\\")
                    } else if lower.ends_with(".toml")
                        || lower.ends_with(".yaml")
                        || lower.ends_with(".yml")
                    {
                        // Forward slashes are valid in both TOML basic ("...") and
                        // literal ('...') strings as well as Windows filesystem APIs.
                        target_home_str.replace('\\', "/")
                    } else {
                        target_home_str.to_string()
                    }
                } else {
                    target_home_str.to_string()
                };
                Ok(entry
                    .content
                    .replace(HOME_PLACEHOLDER, &replacement)
                    .into_bytes())
            } else {
                Ok(entry.content.as_bytes().to_vec())
            }
        }
        EntryEncoding::Base64 => base64::engine::general_purpose::STANDARD
            .decode(&entry.content)
            .map_err(|e| format!("decode base64 entry '{}': {e}", entry.rel_path)),
    }
}

fn preflight_receipt_and_backup_paths(
    home: &Path,
    #[cfg(unix)] home_fd: &fs::File,
) -> Result<(), String> {
    let receipt_rel = Path::new(".tachi/harness-bundle-receipt.json");
    check_existing_target_parents_no_symlink(home, receipt_rel)?;
    check_existing_target_parents_no_symlink(
        home,
        Path::new(".tachi/backups/harness-bundle/probe"),
    )?;

    #[cfg(unix)]
    {
        if let Some(tachi_dir) = open_existing_sub_dir_at(home_fd, Path::new(".tachi"))? {
            let c_receipt = c_component(std::ffi::OsStr::new("harness-bundle-receipt.json"))?;
            if let Some((st, _)) = fstat_at_nofollow(&tachi_dir, &c_receipt)? {
                let mode_type = st.st_mode & libc::S_IFMT;
                if mode_type != libc::S_IFREG {
                    return Err(format!(
                        "unsafe non-regular receipt target at '{}'",
                        home.join(receipt_rel).display()
                    ));
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let receipt_abs = home.join(receipt_rel);
        if let Ok(meta) = fs::symlink_metadata(&receipt_abs) {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(format!(
                    "unsafe non-regular receipt target at '{}'",
                    receipt_abs.display()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn non_unix_fingerprint(meta: &fs::Metadata) -> NonUnixFingerprint {
    let (mtime_secs, mtime_nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    NonUnixFingerprint {
        size: meta.len(),
        mtime_secs,
        mtime_nanos,
    }
}

fn inspect_restore_target(
    home: &Path,
    #[cfg(unix)] home_fd: &fs::File,
    rel_path: &str,
    rendered_bytes: &[u8],
    desired_mode: u32,
) -> Result<(RestoreCondition, Option<TargetFingerprint>), String> {
    #[cfg(unix)]
    {
        let rel = Path::new(rel_path);
        let parent_rel = rel.parent().unwrap_or_else(|| Path::new(""));
        let leaf = rel
            .file_name()
            .ok_or_else(|| format!("missing filename in '{rel_path}'"))?;
        let Some(parent) = open_existing_sub_dir_at(home_fd, parent_rel)? else {
            return Ok((RestoreCondition::Create, None));
        };
        let c_leaf = c_component(leaf)?;
        let Some((st, fp)) = fstat_at_nofollow(&parent, &c_leaf)? else {
            return Ok((RestoreCondition::Create, None));
        };
        let mode_type = st.st_mode & libc::S_IFMT;
        if mode_type == libc::S_IFLNK {
            let raw_bytes = readlink_at_bytes(&parent, &c_leaf)?;
            let link_target = String::from_utf8_lossy(&raw_bytes).into_owned();
            let link_target_b64 = base64::engine::general_purpose::STANDARD.encode(&raw_bytes);
            return Ok((
                RestoreCondition::ConflictSymlink {
                    link_target,
                    link_target_b64,
                },
                Some(fp),
            ));
        }
        if mode_type != libc::S_IFREG {
            return Err(format!(
                "unsupported non-file target at '{}'",
                home.join(rel_path).display()
            ));
        }
        let existing = read_file_under_dir_fd_capped(home_fd, rel_path, MAX_BUNDLE_TOTAL_BYTES)?;
        let current_mode = (st.st_mode as u32) & 0o777;
        if existing == rendered_bytes && current_mode == desired_mode {
            Ok((RestoreCondition::InSync, Some(fp)))
        } else {
            Ok((RestoreCondition::ConflictExisting, Some(fp)))
        }
    }
    #[cfg(not(unix))]
    {
        let _ = desired_mode;
        let target_path = home.join(rel_path);
        let meta = match fs::symlink_metadata(&target_path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((RestoreCondition::Create, None))
            }
            Err(e) => return Err(format!("inspect target '{}': {e}", target_path.display())),
        };
        let fp = non_unix_fingerprint(&meta);
        if meta.file_type().is_symlink() {
            let raw_target = fs::read_link(&target_path)
                .map_err(|e| format!("read symlink '{}': {e}", target_path.display()))?;
            let link_target = raw_target.display().to_string();
            let link_target_b64 =
                base64::engine::general_purpose::STANDARD.encode(link_target.as_bytes());
            return Ok((
                RestoreCondition::ConflictSymlink {
                    link_target,
                    link_target_b64,
                },
                Some(fp),
            ));
        }
        if !meta.file_type().is_file() {
            return Err(format!(
                "unsupported non-file target at '{}'",
                target_path.display()
            ));
        }
        let existing = read_file_capped(&target_path, MAX_BUNDLE_TOTAL_BYTES)?;
        if existing == rendered_bytes {
            Ok((RestoreCondition::InSync, Some(fp)))
        } else {
            Ok((RestoreCondition::ConflictExisting, Some(fp)))
        }
    }
}

#[cfg(unix)]
fn read_file_under_dir_fd_capped(
    root: &fs::File,
    rel: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    use std::os::fd::{AsRawFd, FromRawFd};
    validate_relative_bundle_path(rel)?;
    let rel_path = Path::new(rel);
    let parent_rel = rel_path.parent().unwrap_or_else(|| Path::new(""));
    let leaf = rel_path
        .file_name()
        .ok_or_else(|| format!("missing filename in '{rel}'"))?;
    let parent = open_sub_dir_at(root, parent_rel, false, 0)?;
    let c_leaf = c_component(leaf)?;
    // SAFETY: live parent fd, NUL-terminated leaf, read-only no-follow non-blocking open.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            c_leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!(
            "openat '{rel}': {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: fresh exclusively owned fd from openat.
    let file = unsafe { fs::File::from_raw_fd(fd) };
    let meta = file.metadata().map_err(|e| format!("stat '{rel}': {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!("not a regular file: {rel}"));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "file '{rel}' exceeds maximum size ({} > {max_bytes} bytes)",
            meta.len()
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read '{rel}': {e}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "file '{rel}' grew beyond maximum size ({max_bytes} bytes)"
        ));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn read_openat_regular_capped(
    parent: &fs::File,
    c_leaf: &std::ffi::CString,
    label: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // SAFETY: live parent fd, NUL-terminated leaf, read-only O_NOFOLLOW O_NONBLOCK.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            c_leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!(
            "openat '{label}': {}",
            std::io::Error::last_os_error()
        ));
    }
    // SAFETY: fresh exclusively owned fd from openat.
    let file = unsafe { fs::File::from_raw_fd(fd) };
    let meta = file
        .metadata()
        .map_err(|e| format!("stat '{label}': {e}"))?;
    if !meta.file_type().is_file() {
        return Err(format!("not a regular file: {label}"));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "file '{label}' exceeds maximum backup size ({} > {max_bytes} bytes)",
            meta.len()
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read '{label}': {e}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "file '{label}' grew beyond maximum backup size ({max_bytes} bytes)"
        ));
    }
    Ok(bytes)
}

fn target_file_mode(rel_path: &str, executable: bool, recorded_mode: Option<u32>) -> u32 {
    let leaf = rel_path.rsplit('/').next().unwrap_or(rel_path);
    if OWNER_ONLY_CONFIG_BASENAMES.contains(&leaf) {
        return 0o600;
    }
    if let Some(m) = recorded_mode {
        if executable {
            return if m == 0o700 { 0o700 } else { 0o755 };
        }
        return if m == 0o600 { 0o600 } else { 0o644 };
    }
    if executable {
        0o700
    } else {
        0o644
    }
}

struct AdoptOutcome {
    backup_path: String,
    replaced_symlink_target: Option<String>,
}

/// Atomically replaces a conflicting target while guaranteeing the backup
/// captures the exact last replaced version:
/// - macOS (`renameatx_np(RENAME_SWAP)`) and Linux (`renameat2(RENAME_EXCHANGE)`)
///   exchange sibling temp with target in one kernel op, then persist the
///   swapped-out old file/symlink into `backup_dir_rel` before unlinking temp.
/// - Windows (`ReplaceFileW`) atomically moves the exact replaced regular file
///   directly to the backup path while installing the staged temp file.
fn adopt_replace_with_atomic_backup(
    home: &Path,
    #[cfg(unix)] home_fd: &fs::File,
    item: &PlannedRestoreEntry,
    backup_dir_rel: &Path,
    symlink_backups: &mut Vec<SymlinkBackupRecord>,
) -> Result<AdoptOutcome, String> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::fd::{AsRawFd, FromRawFd};

        let rel_path = Path::new(&item.rel_path);
        let parent_rel = rel_path.parent().unwrap_or_else(|| Path::new(""));
        let leaf = rel_path
            .file_name()
            .ok_or_else(|| format!("missing filename in '{}'", item.rel_path))?;
        let parent = open_sub_dir_at(home_fd, parent_rel, false, 0)?;
        let c_leaf = c_component(leaf)?;

        let tmp_name = format!(".tachi-bundle-swap.{}", uuid::Uuid::new_v4().as_simple());
        let c_tmp = c_component(std::ffi::OsStr::new(&tmp_name))?;
        // SAFETY: live parent fd, NUL-terminated temp name, O_CREAT|O_EXCL|O_NOFOLLOW.
        let tmp_fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                c_tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if tmp_fd < 0 {
            return Err(format!(
                "open swap temp '{tmp_name}': {}",
                std::io::Error::last_os_error()
            ));
        }
        let stage_res = (|| -> Result<(), String> {
            // SAFETY: fresh owned fd from openat.
            let mut tmp_file = unsafe { fs::File::from_raw_fd(tmp_fd) };
            tmp_file
                .write_all(&item.rendered_bytes)
                .map_err(|e| format!("write temp '{tmp_name}': {e}"))?;
            // SAFETY: valid open fd; enforce exact mode independent of umask.
            if unsafe { libc::fchmod(tmp_file.as_raw_fd(), item.desired_mode as libc::mode_t) } < 0
            {
                return Err(format!(
                    "fchmod temp '{tmp_name}': {}",
                    std::io::Error::last_os_error()
                ));
            }
            tmp_file
                .sync_all()
                .map_err(|e| format!("fsync temp '{tmp_name}': {e}"))
        })();
        if let Err(e) = stage_res {
            // SAFETY: clean up unswapped temp file.
            unsafe {
                libc::unlinkat(parent.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
            return Err(e);
        }

        if let Some(expected) = item.preflight_fingerprint {
            let current = fstat_fingerprint_at(&parent, &c_leaf)?;
            if current != Some(expected) {
                // SAFETY: clean up unswapped temp file before aborting.
                unsafe {
                    libc::unlinkat(parent.as_raw_fd(), c_tmp.as_ptr(), 0);
                }
                return Err(format!(
                    "target '{}' changed concurrently before atomic replace; aborting without overwrite",
                    item.rel_path
                ));
            }
        }

        match rename_exchange_at(&parent, &c_tmp, &c_leaf) {
            Ok(()) => {
                // Target now points to the new restored file, and `c_tmp` holds the
                // exact last replaced file or symlink at `c_leaf`. Persist `c_tmp`
                // into the backup directory before unlinking it.
                let persist_res = persist_swapped_backup(
                    home,
                    home_fd,
                    &parent,
                    &c_tmp,
                    &item.rel_path,
                    backup_dir_rel,
                    symlink_backups,
                );
                match persist_res {
                    Ok(outcome) => {
                        // SAFETY: backup is fsynced; safe to unlink swapped-out temp.
                        unsafe {
                            libc::unlinkat(parent.as_raw_fd(), c_tmp.as_ptr(), 0);
                        }
                        let _ = parent.sync_all();
                        Ok(outcome)
                    }
                    Err(err) => {
                        // Attempt atomic rollback so the original target is restored.
                        if rename_exchange_at(&parent, &c_tmp, &c_leaf).is_ok() {
                            // SAFETY: rollback restored original target; clean up our staged temp.
                            unsafe {
                                libc::unlinkat(parent.as_raw_fd(), c_tmp.as_ptr(), 0);
                            }
                            Err(format!(
                                "backup failed after atomic swap (rolled back cleanly): {err}"
                            ))
                        } else {
                            // Leave `c_tmp` on disk so the replaced file is never lost.
                            Err(format!(
                                "backup failed after atomic swap; original file preserved at '{}': {err}",
                                home.join(parent_rel).join(&tmp_name).display()
                            ))
                        }
                    }
                }
            }
            Err(err) => {
                // SAFETY: swap did not happen; clean up staged temp file and fail closed so
                // concurrent edits can never be overwritten without an atomic backup capture.
                unsafe {
                    libc::unlinkat(parent.as_raw_fd(), c_tmp.as_ptr(), 0);
                }
                Err(format!(
                    "atomic exchange (RENAME_SWAP/RENAME_EXCHANGE) failed for '{}': {err}. If this filesystem does not support atomic exchange, move the conflicting file aside manually before restoring.",
                    item.rel_path
                ))
            }
        }
    }
    #[cfg(not(unix))]
    {
        adopt_replace_non_unix(home, item, backup_dir_rel, symlink_backups)
    }
}

#[cfg(unix)]
fn persist_swapped_backup(
    home: &Path,
    home_fd: &fs::File,
    parent: &fs::File,
    c_tmp: &std::ffi::CString,
    rel_path: &str,
    backup_dir_rel: &Path,
    symlink_backups: &mut Vec<SymlinkBackupRecord>,
) -> Result<AdoptOutcome, String> {
    let Some((st, _)) = fstat_at_nofollow(parent, c_tmp)? else {
        return Err(format!("swapped backup temp disappeared for '{rel_path}'"));
    };
    let mode_type = st.st_mode & libc::S_IFMT;
    if mode_type == libc::S_IFLNK {
        let raw_bytes = readlink_at_bytes(parent, c_tmp)?;
        let link_target = String::from_utf8_lossy(&raw_bytes).into_owned();
        let link_target_b64 = base64::engine::general_purpose::STANDARD.encode(&raw_bytes);
        symlink_backups.push(SymlinkBackupRecord {
            rel_path: rel_path.to_string(),
            target: link_target.clone(),
            target_b64: link_target_b64,
        });
        let manifest_rel = backup_dir_rel.join("symlinks.json");
        let manifest_bytes = serde_json::to_vec_pretty(symlink_backups)
            .map_err(|e| format!("serialize symlink backup manifest: {e}"))?;
        write_rel_file_replace_anchored(
            home,
            home_fd,
            &manifest_rel,
            &manifest_bytes,
            0o600,
            true,
            None,
        )?;
        return Ok(AdoptOutcome {
            backup_path: home.join(manifest_rel).display().to_string(),
            replaced_symlink_target: Some(link_target),
        });
    }
    if mode_type != libc::S_IFREG {
        return Err(format!(
            "unexpected non-regular object swapped out from '{rel_path}'"
        ));
    }
    let old_bytes = read_openat_regular_capped(parent, c_tmp, rel_path, MAX_BUNDLE_TOTAL_BYTES)?;
    let backup_rel = backup_dir_rel.join("files").join(rel_path);
    write_rel_file_exclusive_anchored(home, home_fd, &backup_rel, &old_bytes, 0o600, true)?;
    Ok(AdoptOutcome {
        backup_path: home.join(backup_rel).display().to_string(),
        replaced_symlink_target: None,
    })
}

#[cfg(target_os = "macos")]
fn rename_exchange_at(
    parent: &fs::File,
    left: &std::ffi::CString,
    right: &std::ffi::CString,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: live parent directory fd and sibling NUL-terminated filenames.
    let rc = unsafe {
        libc::renameatx_np(
            parent.as_raw_fd(),
            left.as_ptr(),
            parent.as_raw_fd(),
            right.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "linux")]
fn rename_exchange_at(
    parent: &fs::File,
    left: &std::ffi::CString,
    right: &std::ffi::CString,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: live parent directory fd and sibling NUL-terminated filenames.
    let rc = unsafe {
        libc::renameat2(
            parent.as_raw_fd(),
            left.as_ptr(),
            parent.as_raw_fd(),
            right.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn rename_exchange_at(
    _parent: &fs::File,
    _left: &std::ffi::CString,
    _right: &std::ffi::CString,
) -> std::io::Result<()> {
    Err(std::io::Error::from_raw_os_error(libc::ENOTSUP))
}

#[cfg(not(unix))]
fn adopt_replace_non_unix(
    home: &Path,
    item: &PlannedRestoreEntry,
    backup_dir_rel: &Path,
    _symlink_backups: &mut Vec<SymlinkBackupRecord>,
) -> Result<AdoptOutcome, String> {
    use std::io::Write;

    let target_full = home.join(&item.rel_path);
    let current_meta = fs::symlink_metadata(&target_full)
        .map_err(|e| format!("stat '{}': {e}", target_full.display()))?;
    if let Some(expected) = item.preflight_fingerprint {
        if non_unix_fingerprint(&current_meta) != expected {
            return Err(format!(
                "target '{}' changed concurrently before replace; aborting without overwrite",
                item.rel_path
            ));
        }
    }

    if current_meta.file_type().is_symlink() {
        return Err(format!(
            "adopting symlink target '{}' on this platform is refused because atomic symlink backup-and-replace is unsupported; remove or move the symlink manually before restoring",
            item.rel_path
        ));
    }

    let backup_rel = backup_dir_rel.join("files").join(&item.rel_path);
    if let Some(backup_parent_rel) = backup_rel.parent() {
        ensure_safe_dir_under_home(home, backup_parent_rel, true)?;
    }
    let backup_full = home.join(&backup_rel);

    let tmp_path = target_full.with_file_name(format!(
        ".tachi-bundle-tmp.{}",
        uuid::Uuid::new_v4().as_simple()
    ));
    let mut tmp_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|e| format!("open temp '{}': {e}", tmp_path.display()))?;
    if let Err(e) = tmp_file
        .write_all(&item.rendered_bytes)
        .and_then(|_| tmp_file.sync_all())
    {
        drop(tmp_file);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("write temp '{}': {e}", tmp_path.display()));
    }
    drop(tmp_file);

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            ReplaceFileW, REPLACEFILE_IGNORE_ACL_ERRORS, REPLACEFILE_IGNORE_MERGE_ERRORS,
            REPLACEFILE_WRITE_THROUGH,
        };

        let to_wide = |p: &Path| -> Vec<u16> {
            p.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        };
        let w_replaced = to_wide(&target_full);
        let w_replacement = to_wide(&tmp_path);
        let w_backup = to_wide(&backup_full);
        // SAFETY: all three pointers are NUL-terminated UTF-16 paths; ReplaceFileW
        // atomically moves the exact last replaced file to w_backup and installs w_replacement.
        let ok = unsafe {
            ReplaceFileW(
                w_replaced.as_ptr(),
                w_replacement.as_ptr(),
                w_backup.as_ptr(),
                REPLACEFILE_WRITE_THROUGH
                    | REPLACEFILE_IGNORE_MERGE_ERRORS
                    | REPLACEFILE_IGNORE_ACL_ERRORS,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("ReplaceFileW '{}': {err}", item.rel_path));
        }
        return Ok(AdoptOutcome {
            backup_path: backup_full.display().to_string(),
            replaced_symlink_target: None,
        });
    }

    #[cfg(not(windows))]
    {
        let existing_bytes = read_file_capped(&target_full, MAX_BUNDLE_TOTAL_BYTES)?;
        fs::write(&backup_full, &existing_bytes)
            .map_err(|e| format!("write backup '{}': {e}", backup_full.display()))?;
        if let Err(e) = fs::rename(&tmp_path, &target_full) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("rename '{}': {e}", item.rel_path));
        }
        Ok(AdoptOutcome {
            backup_path: backup_full.display().to_string(),
            replaced_symlink_target: None,
        })
    }
}

fn write_rel_file_exclusive_anchored(
    home: &Path,
    #[cfg(unix)] home_fd: &fs::File,
    rel_path: &Path,
    bytes: &[u8],
    mode: u32,
    owner_only_dirs: bool,
) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::fd::{AsRawFd, FromRawFd};

        let _ = home;
        let parent_rel = rel_path.parent().unwrap_or_else(|| Path::new(""));
        let leaf = rel_path
            .file_name()
            .ok_or_else(|| format!("missing filename in '{}'", rel_path.display()))?;
        let dir_mode = if owner_only_dirs { 0o700 } else { 0o755 };
        let parent = open_sub_dir_at(home_fd, parent_rel, true, dir_mode)?;
        let c_leaf = c_component(leaf)?;

        let tmp_name = format!(".tachi-bundle-tmp.{}", uuid::Uuid::new_v4().as_simple());
        let c_tmp = c_component(std::ffi::OsStr::new(&tmp_name))?;
        // SAFETY: live parent fd, NUL-terminated temp name, O_CREAT|O_EXCL|O_NOFOLLOW.
        let tmp_fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                c_tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if tmp_fd < 0 {
            return Err(format!(
                "open temp '{tmp_name}': {}",
                std::io::Error::last_os_error()
            ));
        }

        let res = (|| -> Result<(), String> {
            // SAFETY: fresh owned fd from openat.
            let mut tmp_file = unsafe { fs::File::from_raw_fd(tmp_fd) };
            tmp_file
                .write_all(bytes)
                .map_err(|e| format!("write temp '{tmp_name}': {e}"))?;
            // SAFETY: valid open fd; enforce exact mode independent of umask.
            if unsafe { libc::fchmod(tmp_file.as_raw_fd(), mode as libc::mode_t) } < 0 {
                return Err(format!(
                    "fchmod temp '{tmp_name}': {}",
                    std::io::Error::last_os_error()
                ));
            }
            tmp_file
                .sync_all()
                .map_err(|e| format!("fsync temp '{tmp_name}': {e}"))?;
            drop(tmp_file);

            publish_sibling_exclusive_at(
                &parent,
                &c_tmp,
                &c_leaf,
                &rel_path.display().to_string(),
            )?;
            parent
                .sync_all()
                .map_err(|e| format!("fsync parent dir: {e}"))
        })();

        if res.is_err() {
            unsafe {
                libc::unlinkat(parent.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
        }
        res
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        let _ = mode;
        if let Some(parent_rel) = rel_path.parent() {
            if !parent_rel.as_os_str().is_empty() {
                ensure_safe_dir_under_home(home, parent_rel, owner_only_dirs)?;
            }
        }
        let full = home.join(rel_path);
        let tmp_path = full.with_file_name(format!(
            ".tachi-bundle-tmp.{}",
            uuid::Uuid::new_v4().as_simple()
        ));
        let res = (|| -> Result<(), String> {
            let mut tmp_file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .map_err(|e| format!("open temp '{}': {e}", tmp_path.display()))?;
            tmp_file
                .write_all(bytes)
                .and_then(|_| tmp_file.sync_all())
                .map_err(|e| format!("write temp '{}': {e}", tmp_path.display()))?;
            drop(tmp_file);
            publish_sibling_exclusive_non_unix(&tmp_path, &full, &full.display().to_string())
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        res
    }
}

#[allow(clippy::too_many_arguments)]
fn write_rel_file_replace_anchored(
    home: &Path,
    #[cfg(unix)] home_fd: &fs::File,
    rel_path: &Path,
    bytes: &[u8],
    mode: u32,
    owner_only_dirs: bool,
    expected_fp: Option<TargetFingerprint>,
) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::fd::{AsRawFd, FromRawFd};

        let _ = home;
        let parent_rel = rel_path.parent().unwrap_or_else(|| Path::new(""));
        let leaf = rel_path
            .file_name()
            .ok_or_else(|| format!("missing filename in '{}'", rel_path.display()))?;
        let dir_mode = if owner_only_dirs { 0o700 } else { 0o755 };
        let parent = open_sub_dir_at(home_fd, parent_rel, true, dir_mode)?;
        let c_leaf = c_component(leaf)?;

        let tmp_name = format!(".tachi-bundle-tmp.{}", uuid::Uuid::new_v4().as_simple());
        let c_tmp = c_component(std::ffi::OsStr::new(&tmp_name))?;
        // SAFETY: live parent fd, NUL-terminated temp name, O_CREAT|O_EXCL|O_NOFOLLOW.
        let tmp_fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                c_tmp.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if tmp_fd < 0 {
            return Err(format!(
                "open temp '{tmp_name}': {}",
                std::io::Error::last_os_error()
            ));
        }
        let res = (|| -> Result<(), String> {
            // SAFETY: fresh owned fd from openat.
            let mut tmp_file = unsafe { fs::File::from_raw_fd(tmp_fd) };
            tmp_file
                .write_all(bytes)
                .map_err(|e| format!("write temp '{tmp_name}': {e}"))?;
            // SAFETY: valid open fd.
            if unsafe { libc::fchmod(tmp_file.as_raw_fd(), mode as libc::mode_t) } < 0 {
                return Err(format!(
                    "fchmod temp '{tmp_name}': {}",
                    std::io::Error::last_os_error()
                ));
            }
            tmp_file
                .sync_all()
                .map_err(|e| format!("fsync temp '{tmp_name}': {e}"))?;
            drop(tmp_file);

            if let Some(expected) = expected_fp {
                let current = fstat_fingerprint_at(&parent, &c_leaf)?;
                if current != Some(expected) {
                    return Err(format!(
                        "target '{}' changed concurrently before atomic rename",
                        rel_path.display()
                    ));
                }
            }
            // SAFETY: live parent fd and sibling NUL-terminated names.
            if unsafe {
                libc::renameat(
                    parent.as_raw_fd(),
                    c_tmp.as_ptr(),
                    parent.as_raw_fd(),
                    c_leaf.as_ptr(),
                )
            } < 0
            {
                return Err(format!(
                    "renameat '{}': {}",
                    rel_path.display(),
                    std::io::Error::last_os_error()
                ));
            }
            parent
                .sync_all()
                .map_err(|e| format!("fsync parent dir: {e}"))
        })();
        if res.is_err() {
            unsafe {
                libc::unlinkat(parent.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
        }
        res
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        if let Some(parent_rel) = rel_path.parent() {
            if !parent_rel.as_os_str().is_empty() {
                ensure_safe_dir_under_home(home, parent_rel, owner_only_dirs)?;
            }
        }
        let full = home.join(rel_path);
        if let Some(expected) = expected_fp {
            let meta = fs::symlink_metadata(&full)
                .map_err(|e| format!("stat '{}': {e}", full.display()))?;
            if non_unix_fingerprint(&meta) != expected {
                return Err(format!(
                    "target '{}' changed concurrently before atomic rename",
                    rel_path.display()
                ));
            }
        }
        crate::utils::write_owner_only_file_atomic(&full, bytes)
    }
}

fn build_readiness_checks(
    planned: &[PlannedRestoreEntry],
    target_home_str: &str,
) -> Vec<ReadinessCheck> {
    let mut checks: Vec<ReadinessCheck> = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();

    for item in planned {
        let is_mcp_json = matches!(
            item.rel_path.as_str(),
            ".gemini/config/mcp_config.json"
                | ".gemini/antigravity/mcp_config.json"
                | ".claude/.mcp.json"
        );
        if is_mcp_json {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&item.rendered_bytes) {
                if let Some(servers) = val.get("mcpServers").and_then(|v| v.as_object()) {
                    for (name, cfg) in servers {
                        if let Some(cmd) = cfg.get("command").and_then(|v| v.as_str()) {
                            let ok = command_exists(cmd);
                            let status = if ok { "ready" } else { "missing_dependency" };
                            let detail = format!("MCP '{name}' command '{cmd}'");
                            if seen.insert((item.host.clone(), detail.clone())) {
                                checks.push(ReadinessCheck {
                                    host: item.host.clone(),
                                    status: status.to_string(),
                                    detail,
                                });
                            }
                        } else if let Some(url) = cfg
                            .get("serverUrl")
                            .or_else(|| cfg.get("url"))
                            .and_then(|v| v.as_str())
                        {
                            if url.contains("127.0.0.1") || url.contains("localhost") {
                                let detail = format!("MCP '{name}' expects local daemon at {url}");
                                if seen.insert((item.host.clone(), detail.clone())) {
                                    checks.push(ReadinessCheck {
                                        host: item.host.clone(),
                                        status: "info".to_string(),
                                        detail,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        } else if item.rel_path.starts_with(".gemini/config/plugins/")
            && (item.rel_path.ends_with("/plugin.json") || item.rel_path.ends_with("/hooks.json"))
        {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&item.rendered_bytes) {
                let mut referenced_cmds = Vec::new();
                collect_home_bin_refs(&val, target_home_str, &mut referenced_cmds);
                for cmd_path in referenced_cmds {
                    let ok = command_exists(&cmd_path);
                    if !ok {
                        let detail = format!(
                            "plugin '{}' references missing binary '{cmd_path}'",
                            item.rel_path
                        );
                        if seen.insert((item.host.clone(), detail.clone())) {
                            checks.push(ReadinessCheck {
                                host: item.host.clone(),
                                status: "missing_dependency".to_string(),
                                detail,
                            });
                        }
                    }
                }
            }
        }
    }

    checks.push(ReadinessCheck {
        host: "vault".to_string(),
        status: "info".to_string(),
        detail: "Credentials are excluded from harness bundles; sign in per host or manage API keys via `tachi vault`.".to_string(),
    });
    checks
}

fn collect_home_bin_refs(val: &serde_json::Value, target_home_str: &str, out: &mut Vec<String>) {
    match val {
        serde_json::Value::String(s) => {
            for token in s.split_whitespace() {
                let cleaned = token.trim_matches(['"', '\'', ',', ';']);
                if cleaned.starts_with(target_home_str)
                    && (cleaned.contains("/bin/") || cleaned.contains("/.local/bin/"))
                {
                    out.push(cleaned.to_string());
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_home_bin_refs(item, target_home_str, out);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values() {
                collect_home_bin_refs(v, target_home_str, out);
            }
        }
        _ => {}
    }
}

fn command_exists(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }
    let path = Path::new(trimmed);
    if trimmed.contains('/') || trimmed.contains('\\') {
        return is_runnable_file(path);
    }
    let Some(path_env) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_env) {
        if is_runnable_file(&dir.join(trimmed)) {
            return true;
        }
    }
    false
}

fn is_runnable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn expand_tilde_path(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn compact_utc_timestamp(rfc3339: &str) -> String {
    let prefix = rfc3339
        .split(['.', '+'])
        .next()
        .unwrap_or(rfc3339)
        .trim_end_matches('Z');
    let compact: String = prefix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if compact.is_empty() {
        "00000000T000000Z".to_string()
    } else {
        format!("{compact}Z")
    }
}

fn current_sanitized_hostname() -> String {
    #[cfg(unix)]
    let raw = {
        let mut buf = [0 as libc::c_char; 256];
        // SAFETY: valid writable buffer of length 256.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len() - 1) };
        if rc == 0 {
            // SAFETY: last byte is NUL, gethostname succeeded.
            unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
                .to_string_lossy()
                .into_owned()
        } else {
            std::env::var("HOSTNAME").unwrap_or_else(|_| "host".to_string())
        }
    };
    #[cfg(not(unix))]
    let raw = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "host".to_string());

    let short = raw.split('.').next().unwrap_or(&raw);
    let sanitized: String = short
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .take(48)
        .collect();
    let trimmed = sanitized.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "host".to_string()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_file(root: &Path, rel: &str, content: &[u8]) {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&full, content).unwrap();
    }

    #[cfg(unix)]
    fn set_mode(root: &Path, rel: &str, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.join(rel), fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn pack_and_restore_round_trips_multi_host_configs_and_rewrites_home_paths() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let src_home = src.path().canonicalize().unwrap();
        let dst_home = dst.path().canonicalize().unwrap();

        write_file(
            &src_home,
            ".gemini/config/AGENTS.md",
            format!("# Rules\nUse {}/bin/tool\n", src_home.display()).as_bytes(),
        );
        write_file(
            &src_home,
            ".gemini/config/mcp_config.json",
            format!(
                r#"{{"mcpServers":{{"tachi":{{"serverUrl":"http://127.0.0.1:6919/mcp"}},"local":{{"command":"{}/bin/local-mcp"}}}}}}"#,
                src_home.display()
            )
            .as_bytes(),
        );
        write_file(
            &src_home,
            ".gemini/config/plugins/demo/plugin.json",
            b"{\"name\":\"demo\"}\n",
        );
        write_file(
            &src_home,
            ".gemini/config/plugins/demo/scripts/run.sh",
            b"#!/bin/sh\necho ok\n",
        );
        write_file(
            &src_home,
            ".gemini/config/plugins/demo/scripts/private.sh",
            b"#!/bin/sh\necho private\n",
        );
        #[cfg(unix)]
        {
            set_mode(
                &src_home,
                ".gemini/config/plugins/demo/scripts/run.sh",
                0o755,
            );
            set_mode(
                &src_home,
                ".gemini/config/plugins/demo/scripts/private.sh",
                0o700,
            );
        }

        // Ignored debris & SQLite DBs must never enter the bundle.
        write_file(
            &src_home,
            ".gemini/config/plugins/demo/node_modules/pkg/index.js",
            b"ignored",
        );
        write_file(
            &src_home,
            ".gemini/config/plugins/demo/state.sqlite3",
            b"SQLite format 3\0dummy-db",
        );
        write_file(
            &src_home,
            ".gemini/antigravity/conversation_summaries.db",
            b"SQLite format 3\0live-db",
        );

        // Codex, Claude, ZCode configs + excluded credentials.
        write_file(
            &src_home,
            ".codex/config.toml",
            format!(
                "model = \"gpt-5\"\nworkspace = \"{}/Projects\"\n",
                src_home.display()
            )
            .as_bytes(),
        );
        write_file(
            &src_home,
            ".codex/auth.json",
            b"{\"token\":\"secret-oauth-token-12345\"}",
        );
        write_file(
            &src_home,
            ".codex/api-deepseek-v4.config.toml",
            b"api_key = \"sk-1234567890abcdefghijklmno\"\n",
        );
        write_file(&src_home, ".claude/CLAUDE.md", b"# Claude rules\n");
        write_file(
            &src_home,
            ".claude/settings.json",
            b"{\"model\":\"opus\"}\n",
        );
        write_file(&src_home, ".zcode/AGENTS.md", b"# ZCode rules\n");
        write_file(
            &src_home,
            ".zcode/v2/setting.json",
            b"{\"theme\":\"dark\"}\n",
        );
        write_file(
            &src_home,
            ".zcode/v2/provider_config.json",
            b"{\"api_key\":\"sk-1234567890abcdefghijklmno\"}\n",
        );
        write_file(
            &src_home,
            ".zcode/v2/credentials.json",
            b"{\"secret\":\"x\"}\n",
        );

        // Home-contained symlink (like ~/.codex/AGENTS.md -> ~/.agents/releases/...)
        write_file(
            &src_home,
            ".agents/releases/abc/codex/AGENTS.md",
            b"# Materialized Codex Rules\n",
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            src_home.join(".agents/releases/abc/codex/AGENTS.md"),
            src_home.join(".codex/AGENTS.md"),
        )
        .unwrap();
        #[cfg(not(unix))]
        write_file(
            &src_home,
            ".codex/AGENTS.md",
            b"# Materialized Codex Rules\n",
        );

        let bundle_file = src_home.join("out.harness-bundle.json");
        let pack_report = run_pack(&PackOptions {
            hosts: vec![],
            to: None,
            output: Some(bundle_file.clone()),
            keep: 5,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home.clone()),
        })
        .expect("pack should succeed");

        assert!(pack_report.entry_count >= 10);
        assert!(pack_report
            .skipped
            .iter()
            .any(|s| s.rel_path == ".codex/auth.json" && s.reason == "credential_file_excluded"));
        assert!(pack_report.skipped.iter().any(|s| {
            s.rel_path == ".codex/api-deepseek-v4.config.toml"
                && s.reason == "credential_file_excluded"
        }));
        assert!(pack_report.skipped.iter().any(|s| {
            s.rel_path == ".zcode/v2/provider_config.json" && s.reason == "credential_file_excluded"
        }));

        // Verify the serialized bundle contains no source home path, node_modules, or SQLite DB.
        let raw_bundle = fs::read_to_string(&bundle_file).unwrap();
        assert!(!raw_bundle.contains(&src_home.display().to_string()));
        assert!(!raw_bundle.contains("node_modules"));
        assert!(!raw_bundle.contains("state.sqlite3"));
        assert!(!raw_bundle.contains("conversation_summaries.db"));

        // Re-packing to the same explicit --output must fail closed (immutable bundle).
        let overwrite_err = run_pack(&PackOptions {
            hosts: vec!["claude".into()],
            to: None,
            output: Some(bundle_file.clone()),
            keep: 5,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home.clone()),
        })
        .expect_err("overwriting an existing explicit --output must fail closed");
        assert!(overwrite_err.contains("immutable"));

        // Dry-run restore leaves target home completely untouched.
        let dry = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: true,
            adopt: false,
        })
        .expect("dry-run restore should succeed");
        assert_eq!(dry.status, "ready");
        assert!(!dst_home.join(".gemini/config/AGENTS.md").exists());
        assert!(dry
            .readiness
            .iter()
            .any(|r| r.status == "missing_dependency" && r.detail.contains("local-mcp")));

        // Apply restore to fresh target home.
        let applied = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: false,
            adopt: false,
        })
        .expect("apply restore should succeed");
        assert_eq!(applied.status, "restored");
        assert_eq!(applied.summary.written, applied.summary.entries);

        let restored_agents =
            fs::read_to_string(dst_home.join(".gemini/config/AGENTS.md")).unwrap();
        assert!(restored_agents.contains(&format!("{}/bin/tool", dst_home.display())));
        let restored_codex_agents = fs::read_to_string(dst_home.join(".codex/AGENTS.md")).unwrap();
        assert_eq!(restored_codex_agents, "# Materialized Codex Rules\n");
        assert!(!dst_home.join(".codex/auth.json").exists());
        assert!(!dst_home.join(".zcode/v2/credentials.json").exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let public_mode =
                fs::metadata(dst_home.join(".gemini/config/plugins/demo/scripts/run.sh"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
            assert_eq!(public_mode, 0o755, "0755 script mode must be preserved");
            let private_mode =
                fs::metadata(dst_home.join(".gemini/config/plugins/demo/scripts/private.sh"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
            assert_eq!(
                private_mode, 0o700,
                "private 0700 script must not be widened to 0755"
            );
            let mcp_mode = fs::metadata(dst_home.join(".gemini/config/mcp_config.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mcp_mode, 0o600, "mcp_config.json must be owner-only");

            // Widening an owner-only config to 0644 must NOT be treated as in_sync.
            set_mode(&dst_home, ".claude/settings.json", 0o644);
            let mode_drift = run_restore(&RestoreOptions {
                from: Some(bundle_file.display().to_string()),
                hosts: vec!["claude".into()],
                excludes: vec![],
                home: Some(dst_home.clone()),
                dry_run: true,
                adopt: false,
            })
            .unwrap();
            assert_eq!(mode_drift.status, "blocked_by_conflicts");
            assert_eq!(mode_drift.summary.conflicts, 1);

            let tightened = run_restore(&RestoreOptions {
                from: Some(bundle_file.display().to_string()),
                hosts: vec!["claude".into()],
                excludes: vec![],
                home: Some(dst_home.clone()),
                dry_run: false,
                adopt: true,
            })
            .unwrap();
            assert_eq!(tightened.summary.adopted, 1);
            let settings_mode = fs::metadata(dst_home.join(".claude/settings.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(settings_mode, 0o600);
        }

        // Second restore is idempotent (`in_sync`).
        let second = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home),
            dry_run: false,
            adopt: false,
        })
        .expect("idempotent restore should succeed");
        assert_eq!(second.status, "in_sync");
        assert_eq!(second.summary.written, 0);
    }

    #[test]
    fn secret_gate_rejects_authorization_bearer_short_passwords_and_utf16_payloads() {
        let src = TempDir::new().unwrap();
        let src_home = src.path().canonicalize().unwrap();
        write_file(&src_home, ".claude/CLAUDE.md", b"# Safe rules\n");

        // 1. Opaque Bearer token in MCP headers.Authorization
        write_file(
            &src_home,
            ".claude/.mcp.json",
            b"{\"mcpServers\":{\"ext\":{\"headers\":{\"Authorization\":\"Bearer opaque-prod-tok-99\"}}}}\n",
        );
        let err = run_pack(&PackOptions {
            hosts: vec!["claude".into()],
            to: None,
            output: Some(src_home.join("b1.harness-bundle.json")),
            keep: 5,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home.clone()),
        })
        .expect_err("headers.Authorization Bearer token must be rejected");
        assert!(err.contains(".mcp.json"));
        assert!(!err.contains("opaque-prod-tok-99"));

        // 2. Short (<8 char) password on explicit password key
        write_file(
            &src_home,
            ".claude/.mcp.json",
            b"{\"mcpServers\":{\"db\":{\"env\":{\"password\":\"p@ss1\"}}}}\n",
        );
        let err = run_pack(&PackOptions {
            hosts: vec!["claude".into()],
            to: None,
            output: Some(src_home.join("b2.harness-bundle.json")),
            keep: 5,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home.clone()),
        })
        .expect_err("short literal password must be rejected");
        assert!(err.contains(".mcp.json"));
        assert!(!err.contains("p@ss1"));

        // Remove bad .mcp.json and test UTF-16LE BOM config with embedded secret (Base64 branch).
        fs::remove_file(src_home.join(".claude/.mcp.json")).unwrap();
        let utf16_text = "{\"api_key\":\"sk-ant-1234567890abcdefghijklmn\"}";
        let mut utf16_bytes = vec![0xFFu8, 0xFEu8];
        for unit in utf16_text.encode_utf16() {
            utf16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        write_file(&src_home, ".claude/skills/s1/config.json", &utf16_bytes);

        let err = run_pack(&PackOptions {
            hosts: vec!["claude".into()],
            to: None,
            output: Some(src_home.join("b3.harness-bundle.json")),
            keep: 5,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home.clone()),
        })
        .expect_err("UTF-16 secret config must be rejected");
        assert!(err.contains("config.json"));

        // With --skip-secret-files, safe files still pack and secret UTF-16 is skipped.
        let report = run_pack(&PackOptions {
            hosts: vec!["claude".into()],
            to: None,
            output: Some(src_home.join("b4.harness-bundle.json")),
            keep: 5,
            skip_secret_files: true,
            excludes: vec![],
            home: Some(src_home),
        })
        .expect("--skip-secret-files should pack safe entries");
        assert_eq!(report.entry_count, 1);
        assert!(report.skipped.iter().any(
            |s| s.rel_path == ".claude/skills/s1/config.json" && s.reason == "secret_detected"
        ));
    }

    #[test]
    fn restore_blocks_conflicts_without_adopt_and_backs_up_with_adopt() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let src_home = src.path().canonicalize().unwrap();
        let dst_home = dst.path().canonicalize().unwrap();

        write_file(&src_home, ".claude/CLAUDE.md", b"# New rules\n");
        let bundle_file = src_home.join("b.harness-bundle.json");
        run_pack(&PackOptions {
            hosts: vec!["claude".into()],
            to: None,
            output: Some(bundle_file.clone()),
            keep: 5,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home),
        })
        .unwrap();

        write_file(&dst_home, ".claude/CLAUDE.md", b"# Old local rules\n");
        let err = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: false,
            adopt: false,
        })
        .expect_err("conflict without --adopt must fail closed");
        assert!(err.contains("--adopt"));
        assert_eq!(
            fs::read_to_string(dst_home.join(".claude/CLAUDE.md")).unwrap(),
            "# Old local rules\n"
        );

        let adopted = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: false,
            adopt: true,
        })
        .expect("restore with --adopt should succeed");
        assert_eq!(adopted.summary.adopted, 1);
        assert_eq!(
            fs::read_to_string(dst_home.join(".claude/CLAUDE.md")).unwrap(),
            "# New rules\n"
        );
        let backup_dir = PathBuf::from(adopted.backup_dir.expect("backup dir recorded"));
        assert_eq!(
            fs::read_to_string(backup_dir.join("files/.claude/CLAUDE.md")).unwrap(),
            "# Old local rules\n"
        );
    }

    #[test]
    fn icloud_transport_requires_mounted_clouddocs_and_detects_evicted_placeholders() {
        let home_dir = TempDir::new().unwrap();
        let home = home_dir.path().canonicalize().unwrap();
        write_file(&home, ".claude/CLAUDE.md", b"# Rules\n");

        let err = run_pack(&PackOptions {
            hosts: vec!["claude".into()],
            to: Some("icloud".into()),
            output: None,
            keep: 2,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(home.clone()),
        })
        .expect_err("unmounted iCloud Drive must fail closed");
        assert!(err.contains("iCloud Drive"));
        assert!(!icloud_drive_root(&home).exists());

        fs::create_dir_all(icloud_drive_root(&home)).unwrap();
        let pack = run_pack(&PackOptions {
            hosts: vec!["claude".into()],
            to: Some("icloud".into()),
            output: None,
            keep: 2,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(home.clone()),
        })
        .expect("pack --to icloud should succeed when CloudDocs exists");
        assert_eq!(pack.transport, "icloud_drive");
        assert!(Path::new(&pack.bundle_path).exists());

        fs::remove_file(&pack.bundle_path).unwrap();
        let evicted = icloud_bundle_dir(&home)
            .join(".host-20261203T010101Z-abc123.harness-bundle.json.icloud");
        fs::write(&evicted, b"placeholder").unwrap();

        let err = run_restore(&RestoreOptions {
            from: Some("icloud".into()),
            hosts: vec![],
            excludes: vec![],
            home: Some(home),
            dry_run: true,
            adopt: false,
        })
        .expect_err("evicted placeholder only must surface brctl download guidance");
        assert!(err.contains("brctl download"));
    }

    #[test]
    fn restore_rejects_tampered_checksum_metadata_case_collisions_and_disallowed_paths() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let src_home = src.path().canonicalize().unwrap();
        let dst_home = dst.path().canonicalize().unwrap();

        write_file(&src_home, ".claude/CLAUDE.md", b"# Rules\n");
        let bundle_file = src_home.join("tamper.harness-bundle.json");
        run_pack(&PackOptions {
            hosts: vec!["claude".into()],
            to: None,
            output: Some(bundle_file.clone()),
            keep: 5,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home),
        })
        .unwrap();

        let orig: HarnessConfigBundle =
            serde_json::from_str(&fs::read_to_string(&bundle_file).unwrap()).unwrap();

        // 1. Metadata tampering (`created_at`) must break `bundle_sha256`.
        let mut meta_tampered = orig.clone();
        meta_tampered.created_at = "2099-01-01T00:00:00Z".to_string();
        fs::write(
            &bundle_file,
            serde_json::to_vec_pretty(&meta_tampered).unwrap(),
        )
        .unwrap();
        let err = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: true,
            adopt: false,
        })
        .expect_err("tampering created_at must fail bundle_sha256");
        assert!(err.contains("bundle_sha256"));

        // 2. Out-of-allowlist path (`.ssh/authorized_keys`) rejected even with recomputed hash.
        let mut bad_path = orig.clone();
        bad_path.entries[0].rel_path = ".ssh/authorized_keys".to_string();
        bad_path.bundle_sha256 = compute_bundle_sha256(
            &bad_path.bundle_id,
            &bad_path.created_at,
            &bad_path.source_host,
            &bad_path.credential_policy,
            &bad_path.hosts,
            &bad_path.entries,
        );
        fs::write(&bundle_file, serde_json::to_vec_pretty(&bad_path).unwrap()).unwrap();
        let err = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: true,
            adopt: false,
        })
        .expect_err("out-of-allowlist path must be rejected");
        assert!(err.contains("outside the allowlist"));

        // 3. Case-colliding paths (`.cursor/rules/Team.mdc` vs `team.mdc`) rejected before writing.
        let mut case_collision = orig.clone();
        case_collision.hosts = vec!["cursor".to_string()];
        let e1 = BundleEntry {
            host: "cursor".to_string(),
            rel_path: ".cursor/rules/Team.mdc".to_string(),
            encoding: EntryEncoding::Utf8,
            content: "# A\n".to_string(),
            sha256: sha256_hex(b"# A\n"),
            size_bytes: 4,
            executable: false,
            unix_mode: Some(0o644),
            templated_home: false,
            origin_symlink: None,
        };
        let e2 = BundleEntry {
            rel_path: ".cursor/rules/team.mdc".to_string(),
            ..e1.clone()
        };
        case_collision.entries = vec![e1, e2];
        case_collision.bundle_sha256 = compute_bundle_sha256(
            &case_collision.bundle_id,
            &case_collision.created_at,
            &case_collision.source_host,
            &case_collision.credential_policy,
            &case_collision.hosts,
            &case_collision.entries,
        );
        fs::write(
            &bundle_file,
            serde_json::to_vec_pretty(&case_collision).unwrap(),
        )
        .unwrap();
        let err = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: false,
            adopt: false,
        })
        .expect_err("case-colliding paths must fail closed before writing");
        assert!(err.contains("case-colliding"));
        assert!(!dst_home.join(".cursor").exists());

        // 4. Content checksum mismatch rejected.
        let mut bad_sha = orig.clone();
        bad_sha.entries[0].content = "# Tampered\n".to_string();
        bad_sha.entries[0].size_bytes = bad_sha.entries[0].content.len() as u64;
        fs::write(&bundle_file, serde_json::to_vec_pretty(&bad_sha).unwrap()).unwrap();
        let err = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: true,
            adopt: false,
        })
        .expect_err("checksum mismatch must be rejected");
        assert!(err.contains("checksum mismatch"));

        // 5. Base64 entry carrying UTF-16 secret rejected on restore even with valid checksums.
        let utf16_secret = "{\"Authorization\":\"Bearer secret-tok-999\"}";
        let mut raw_utf16 = vec![0xFFu8, 0xFEu8];
        for u in utf16_secret.encode_utf16() {
            raw_utf16.extend_from_slice(&u.to_le_bytes());
        }
        let mut b64_secret = orig;
        b64_secret.entries[0] = BundleEntry {
            host: "claude".to_string(),
            rel_path: ".claude/skills/s1/cfg.json".to_string(),
            encoding: EntryEncoding::Base64,
            content: base64::engine::general_purpose::STANDARD.encode(&raw_utf16),
            sha256: sha256_hex(&raw_utf16),
            size_bytes: raw_utf16.len() as u64,
            executable: false,
            unix_mode: Some(0o644),
            templated_home: false,
            origin_symlink: None,
        };
        b64_secret.bundle_sha256 = compute_bundle_sha256(
            &b64_secret.bundle_id,
            &b64_secret.created_at,
            &b64_secret.source_host,
            &b64_secret.credential_policy,
            &b64_secret.hosts,
            &b64_secret.entries,
        );
        fs::write(
            &bundle_file,
            serde_json::to_vec_pretty(&b64_secret).unwrap(),
        )
        .unwrap();
        let err = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home),
            dry_run: true,
            adopt: false,
        })
        .expect_err("Base64 UTF-16 secret must be rejected on restore");
        assert!(err.contains("rejected"));

        // 6. Relative --output resolves to an absolute path with a non-empty parent dir.
        let (resolved_rel, _, _) = resolve_pack_destination(
            &PathBuf::from("/tmp"),
            &PackOptions {
                hosts: vec![],
                to: None,
                output: Some(PathBuf::from("bundle.harness-bundle.json")),
                keep: 5,
                skip_secret_files: false,
                excludes: vec![],
                home: None,
            },
            "host",
            "2026-12-03T00:00:00Z",
            "12345678-1234-1234-1234-1234567890ab",
        )
        .unwrap();
        assert!(resolved_rel.is_absolute());
        assert!(resolved_rel
            .parent()
            .is_some_and(|p| !p.as_os_str().is_empty()));
    }

    #[cfg(unix)]
    #[test]
    fn pack_skips_symlinks_to_outside_or_excluded_targets_and_restore_adopts_symlink_safely() {
        let outside = TempDir::new().unwrap();
        let secret_outside = outside.path().join("outside.txt");
        fs::write(&secret_outside, b"outside-data").unwrap();

        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let src_home = src.path().canonicalize().unwrap();
        let dst_home = dst.path().canonicalize().unwrap();

        write_file(&src_home, ".claude/CLAUDE.md", b"# Good\n");
        write_file(&src_home, ".codex/auth.json", b"{\"token\":\"secret\"}");
        fs::create_dir_all(src_home.join(".codex")).unwrap();
        fs::create_dir_all(src_home.join(".claude/skills/sneaky")).unwrap();
        std::os::unix::fs::symlink(&secret_outside, src_home.join(".codex/AGENTS.md")).unwrap();
        // Benignly named symlink inside allowlisted skill dir pointing to excluded auth.json
        std::os::unix::fs::symlink(
            src_home.join(".codex/auth.json"),
            src_home.join(".claude/skills/sneaky/notes.md"),
        )
        .unwrap();

        let bundle_file = src_home.join("s.harness-bundle.json");
        let pack = run_pack(&PackOptions {
            hosts: vec!["claude".into(), "codex".into()],
            to: None,
            output: Some(bundle_file.clone()),
            keep: 5,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home),
        })
        .unwrap();
        assert_eq!(pack.entry_count, 1);
        assert!(pack
            .skipped
            .iter()
            .any(|s| s.rel_path == ".codex/AGENTS.md" && s.reason == "symlink_outside_home"));
        assert!(pack.skipped.iter().any(|s| {
            s.rel_path == ".claude/skills/sneaky/notes.md" && s.reason == "credential_file_excluded"
        }));

        fs::create_dir_all(dst_home.join(".claude")).unwrap();
        std::os::unix::fs::symlink(&secret_outside, dst_home.join(".claude/CLAUDE.md")).unwrap();

        let adopted = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: false,
            adopt: true,
        })
        .expect("adopt symlink should succeed");
        assert_eq!(adopted.summary.adopted, 1);
        assert_eq!(fs::read_to_string(&secret_outside).unwrap(), "outside-data");
        assert!(!fs::symlink_metadata(dst_home.join(".claude/CLAUDE.md"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            fs::read_to_string(dst_home.join(".claude/CLAUDE.md")).unwrap(),
            "# Good\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pack_materializes_sibling_skill_aliases_and_restore_preflights_tachi_receipt_parent() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let src_home = src.path().canonicalize().unwrap();
        let dst_home = dst.path().canonicalize().unwrap();

        write_file(
            &src_home,
            ".agents/releases/r1/skills/shared/SKILL.md",
            b"---\nname: shared\n---\n# Shared\n",
        );
        fs::create_dir_all(src_home.join(".claude/skills")).unwrap();
        // Two distinct sibling aliases pointing to the SAME skill directory must BOTH pack.
        std::os::unix::fs::symlink(
            src_home.join(".agents/releases/r1/skills/shared"),
            src_home.join(".claude/skills/alias-a"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            src_home.join(".agents/releases/r1/skills/shared"),
            src_home.join(".claude/skills/alias-b"),
        )
        .unwrap();

        let bundle_file = src_home.join("aliases.harness-bundle.json");
        let pack = run_pack(&PackOptions {
            hosts: vec!["claude".into()],
            to: None,
            output: Some(bundle_file.clone()),
            keep: 5,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home),
        })
        .expect("pack should materialize both sibling aliases");
        assert_eq!(pack.entry_count, 2);

        // Symlinked `.tachi` on target must fail closed in BOTH dry-run and apply
        // before writing any host config.
        std::os::unix::fs::symlink(outside.path(), dst_home.join(".tachi")).unwrap();
        let dry_err = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: true,
            adopt: false,
        })
        .expect_err("symlinked .tachi must fail dry-run preflight");
        assert!(dry_err.contains("symlink"));

        let apply_err = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: false,
            adopt: false,
        })
        .expect_err("symlinked .tachi must fail apply before writing targets");
        assert!(apply_err.contains("symlink"));
        assert!(!dst_home.join(".claude").exists());

        fs::remove_file(dst_home.join(".tachi")).unwrap();
        run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: false,
            adopt: false,
        })
        .expect("restore into clean home should succeed");
        assert!(dst_home.join(".claude/skills/alias-a/SKILL.md").exists());
        assert!(dst_home.join(".claude/skills/alias-b/SKILL.md").exists());
    }

    #[test]
    fn pruning_matches_exact_source_host_header_and_never_prunes_just_written_bundle() {
        let dir = TempDir::new().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let sync_dir = home.join("sync");
        fs::create_dir_all(&sync_dir).unwrap();

        write_file(&home, ".claude/CLAUDE.md", b"# Rules v1\n");

        let own_host = current_sanitized_hostname();
        let prefix_sibling_host = format!("{own_host}-01");
        let entry = BundleEntry {
            host: "claude".to_string(),
            rel_path: ".claude/CLAUDE.md".to_string(),
            encoding: EntryEncoding::Utf8,
            content: "# Sibling host\n".to_string(),
            sha256: sha256_hex(b"# Sibling host\n"),
            size_bytes: 15,
            executable: false,
            unix_mode: Some(0o644),
            templated_home: false,
            origin_symlink: None,
        };
        let sibling_bundle = HarnessConfigBundle {
            schema_version: BUNDLE_SCHEMA.to_string(),
            bundle_id: "sibling-1".to_string(),
            created_at: "2026-12-01T00:00:00Z".to_string(),
            tachi_version: "2.2.0".to_string(),
            source_host: prefix_sibling_host.clone(),
            hosts: vec!["claude".to_string()],
            credential_policy: CREDENTIAL_POLICY.to_string(),
            bundle_sha256: compute_bundle_sha256(
                "sibling-1",
                "2026-12-01T00:00:00Z",
                &prefix_sibling_host,
                CREDENTIAL_POLICY,
                &["claude".to_string()],
                std::slice::from_ref(&entry),
            ),
            entries: vec![entry],
            skipped: vec![],
        };
        let sibling_path = sync_dir.join(format!(
            "{prefix_sibling_host}-20261201T000000Z-ffffff{BUNDLE_SUFFIX}"
        ));
        fs::write(
            &sibling_path,
            serde_json::to_vec_pretty(&sibling_bundle).unwrap(),
        )
        .unwrap();

        // Pack 3 times rapidly (same second possible) with keep=1:
        // - sibling host (`<own>-01`) must NEVER be pruned
        // - the returned bundle_path of every pack MUST still exist after pruning
        for _ in 0..3 {
            let packed = run_pack(&PackOptions {
                hosts: vec!["claude".into()],
                to: Some(sync_dir.display().to_string()),
                output: None,
                keep: 1,
                skip_secret_files: false,
                excludes: vec![],
                home: Some(home.clone()),
            })
            .unwrap();
            assert!(
                Path::new(&packed.bundle_path).exists(),
                "just-written bundle must never be pruned by same-second sorting"
            );
        }
        assert!(
            sibling_path.exists(),
            "host '{own_host}' must not prune sibling host '{prefix_sibling_host}'"
        );
    }

    #[test]
    fn windows_home_expansion_preserves_valid_json_and_toml_and_excludes_filter_entries() {
        let json_entry = BundleEntry {
            host: "antigravity".to_string(),
            rel_path: ".gemini/config/mcp_config.json".to_string(),
            encoding: EntryEncoding::Utf8,
            content: r#"{"mcpServers":{"x":{"command":"{{TACHI_HOME}}/bin/tool"}}}"#.to_string(),
            sha256: sha256_hex(br#"{"mcpServers":{"x":{"command":"{{TACHI_HOME}}/bin/tool"}}}"#),
            size_bytes: 61,
            executable: false,
            unix_mode: Some(0o600),
            templated_home: true,
            origin_symlink: None,
        };
        let rendered_json = render_entry_bytes(&json_entry, r"C:\Users\alice").unwrap();
        let parsed_json: serde_json::Value = serde_json::from_slice(&rendered_json)
            .expect("Windows JSON path must remain valid JSON");
        assert_eq!(
            parsed_json["mcpServers"]["x"]["command"].as_str(),
            Some(r"C:\Users\alice/bin/tool")
        );

        let toml_entry = BundleEntry {
            host: "codex".to_string(),
            rel_path: ".codex/config.toml".to_string(),
            encoding: EntryEncoding::Utf8,
            content: "workspace = \"{{TACHI_HOME}}/Projects\"\nliteral = '{{TACHI_HOME}}/bin'\n"
                .to_string(),
            sha256: sha256_hex(
                b"workspace = \"{{TACHI_HOME}}/Projects\"\nliteral = '{{TACHI_HOME}}/bin'\n",
            ),
            size_bytes: 68,
            executable: false,
            unix_mode: Some(0o600),
            templated_home: true,
            origin_symlink: None,
        };
        let rendered_toml =
            String::from_utf8(render_entry_bytes(&toml_entry, r"C:\Users\alice").unwrap()).unwrap();
        assert!(
            !rendered_toml.contains(r"\Users"),
            "TOML must not contain unescaped Windows backslash Unicode escape \\U"
        );
        assert!(rendered_toml.contains("workspace = \"C:/Users/alice/Projects\""));
        assert!(rendered_toml.contains("literal = 'C:/Users/alice/bin'"));

        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let src_home = src.path().canonicalize().unwrap();
        let dst_home = dst.path().canonicalize().unwrap();
        write_file(
            &src_home,
            ".gemini/config/plugins/keep-me/plugin.json",
            b"{\"name\":\"keep\"}\n",
        );
        write_file(
            &src_home,
            ".gemini/config/plugins/drop-me/plugin.json",
            b"{\"name\":\"drop\"}\n",
        );

        let bundle_file = src_home.join("excl.harness-bundle.json");
        run_pack(&PackOptions {
            hosts: vec!["antigravity".into()],
            to: None,
            output: Some(bundle_file.clone()),
            keep: 5,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home),
        })
        .unwrap();

        let restored = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![".gemini/config/plugins/drop-me".into()],
            home: Some(dst_home.clone()),
            dry_run: false,
            adopt: false,
        })
        .unwrap();
        assert_eq!(restored.summary.excluded, 1);
        assert!(dst_home
            .join(".gemini/config/plugins/keep-me/plugin.json")
            .exists());
        assert!(!dst_home
            .join(".gemini/config/plugins/drop-me/plugin.json")
            .exists());
    }

    #[test]
    fn r2_hardening_dollar_password_base64_utf8_dir_symlink_tampered_prune_and_dir_case_collision()
    {
        // R2 #1: literal password starting with '$' (`$123456`) must be rejected, while
        // genuine env var references (`$DB_PASS`, `${DB_PASS}`) pass.
        assert!(!looks_like_placeholder_value("$123456"));
        assert!(!looks_like_placeholder_value("$p@ss!"));
        assert!(looks_like_placeholder_value("$DB_PASS"));
        assert!(looks_like_placeholder_value("${DB_PASS}"));
        assert!(looks_like_placeholder_value("Bearer ${API_TOKEN}"));

        // R2 #2: Base64-encoded valid UTF-8 JSON with literal password rejected on restore.
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let src_home = src.path().canonicalize().unwrap();
        let dst_home = dst.path().canonicalize().unwrap();
        write_file(&src_home, ".claude/CLAUDE.md", b"# Safe\n");
        let bundle_file = src_home.join("base.harness-bundle.json");
        run_pack(&PackOptions {
            hosts: vec!["claude".into()],
            to: None,
            output: Some(bundle_file.clone()),
            keep: 5,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home.clone()),
        })
        .unwrap();
        let orig: HarnessConfigBundle =
            serde_json::from_str(&fs::read_to_string(&bundle_file).unwrap()).unwrap();

        let utf8_json_secret = br#"{"password":"$123456"}"#;
        let mut b64_utf8 = orig.clone();
        b64_utf8.entries[0] = BundleEntry {
            host: "claude".to_string(),
            rel_path: ".claude/skills/s1/cfg.json".to_string(),
            encoding: EntryEncoding::Base64,
            content: base64::engine::general_purpose::STANDARD.encode(utf8_json_secret),
            sha256: sha256_hex(utf8_json_secret),
            size_bytes: utf8_json_secret.len() as u64,
            executable: false,
            unix_mode: Some(0o644),
            templated_home: false,
            origin_symlink: None,
        };
        b64_utf8.bundle_sha256 = compute_bundle_sha256(
            &b64_utf8.bundle_id,
            &b64_utf8.created_at,
            &b64_utf8.source_host,
            &b64_utf8.credential_policy,
            &b64_utf8.hosts,
            &b64_utf8.entries,
        );
        let b64_file = src_home.join("b64-utf8.harness-bundle.json");
        fs::write(&b64_file, serde_json::to_vec_pretty(&b64_utf8).unwrap()).unwrap();
        let err = run_restore(&RestoreOptions {
            from: Some(b64_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: true,
            adopt: false,
        })
        .expect_err("Base64 UTF-8 JSON carrying password must be rejected");
        assert!(err.contains("rejected"));

        // R2 #7: File vs ancestor directory case collision (`.cursor/rules/Team` vs
        // `.cursor/rules/team/readme.mdc`) rejected in both orders before touching disk.
        let mut dir_collide = orig.clone();
        dir_collide.hosts = vec!["cursor".to_string()];
        let f_entry = BundleEntry {
            host: "cursor".to_string(),
            rel_path: ".cursor/rules/Team".to_string(),
            encoding: EntryEncoding::Utf8,
            content: "# file\n".to_string(),
            sha256: sha256_hex(b"# file\n"),
            size_bytes: 7,
            executable: false,
            unix_mode: Some(0o644),
            templated_home: false,
            origin_symlink: None,
        };
        let d_entry = BundleEntry {
            rel_path: ".cursor/rules/team/readme.mdc".to_string(),
            ..f_entry.clone()
        };
        dir_collide.entries = vec![f_entry, d_entry];
        dir_collide.bundle_sha256 = compute_bundle_sha256(
            &dir_collide.bundle_id,
            &dir_collide.created_at,
            &dir_collide.source_host,
            &dir_collide.credential_policy,
            &dir_collide.hosts,
            &dir_collide.entries,
        );
        let collide_file = src_home.join("dir-collide.harness-bundle.json");
        fs::write(
            &collide_file,
            serde_json::to_vec_pretty(&dir_collide).unwrap(),
        )
        .unwrap();
        let err = run_restore(&RestoreOptions {
            from: Some(collide_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: false,
            adopt: false,
        })
        .expect_err("file vs ancestor directory case collision must be rejected");
        assert!(err.contains("case-colliding"));
        assert!(!dst_home.join(".cursor").exists());

        // R2 #4: Tampered bundle whose source_host was forged to current host (invalid digest)
        // must NEVER be pruned by `pack --keep 1`.
        let sync_dir = src_home.join("sync-tamper");
        fs::create_dir_all(&sync_dir).unwrap();
        let mut forged = orig;
        forged.bundle_id = "forged-other-host".to_string();
        forged.created_at = "2020-01-01T00:00:00Z".to_string();
        forged.source_host = current_sanitized_hostname();
        // Deliberately leave bundle_sha256 invalid!
        let forged_path = sync_dir.join(format!(
            "{}-20200101T000000Z-deadbe{BUNDLE_SUFFIX}",
            current_sanitized_hostname()
        ));
        fs::write(&forged_path, serde_json::to_vec_pretty(&forged).unwrap()).unwrap();
        run_pack(&PackOptions {
            hosts: vec!["claude".into()],
            to: Some(sync_dir.display().to_string()),
            output: None,
            keep: 1,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home.clone()),
        })
        .unwrap();
        assert!(
            forged_path.exists(),
            "pruning must never delete a file whose bundle_sha256 failed verification"
        );

        // R2 #3: Directory symlink inside allowlisted skills pointing to `.zcode/v2` must still
        // exclude regular child file `provider_config.json` via canonical-target exclusion.
        #[cfg(unix)]
        {
            write_file(
                &src_home,
                ".zcode/v2/provider_config.json",
                b"{\"provider\":\"demo\"}\n",
            );
            fs::create_dir_all(src_home.join(".claude/skills")).unwrap();
            std::os::unix::fs::symlink(
                src_home.join(".zcode/v2"),
                src_home.join(".claude/skills/zcode-v2-link"),
            )
            .unwrap();
            let dirlink_out = src_home.join("dirlink-cred.harness-bundle.json");
            let packed = run_pack(&PackOptions {
                hosts: vec!["claude".into()],
                to: None,
                output: Some(dirlink_out),
                keep: 5,
                skip_secret_files: false,
                excludes: vec![],
                home: Some(src_home),
            })
            .expect("directory symlink to .zcode/v2 must exclude provider_config.json");
            assert_eq!(packed.entry_count, 1);
            assert!(packed.skipped.iter().any(|s| {
                s.rel_path == ".claude/skills/zcode-v2-link/provider_config.json"
                    && s.reason == "credential_file_excluded"
            }));
        }

        // R3 #3: Deep path (> MAX_BUNDLE_PATH_DEPTH) rejected before CaseCollisionTracker allocation.
        let deep_path = format!(
            ".cursor/rules/{}/leaf.mdc",
            (0..MAX_BUNDLE_PATH_DEPTH)
                .map(|i| format!("d{i}"))
                .collect::<Vec<_>>()
                .join("/")
        );
        let err = validate_relative_bundle_path(&deep_path)
            .expect_err("overly deep path must be rejected");
        assert!(err.contains("maximum depth"));
    }
}
