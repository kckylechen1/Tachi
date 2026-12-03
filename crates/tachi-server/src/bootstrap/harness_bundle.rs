//! Portable multi-harness configuration bundle (`tachi.harness_bundle.v1`).
//!
//! Captures non-secret configuration assets across supported agent hosts
//! (`antigravity`, `codex`, `claude`, `zcode`, `agents`, `cursor`) into a single
//! immutable, integrity-checked JSON bundle that can cross machines via iCloud
//! Drive (`--to icloud` / `--from icloud`), AirDrop, SCP, or local directories.
//!
//! Credentials, OAuth tokens, and live SQLite databases are never packed;
//! allowlisted files pass a fail-closed secret screen on both export and
//! restore, and restore performs a full no-clobber preflight with backup
//! snapshots under `<home>/.tachi/backups/harness-bundle/<run_id>/`.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use super::instruction_sync::{
    check_existing_target_parents_no_symlink, is_sha256_hex, resolve_and_validate_home,
    screen_secrets, sha256_hex, FileFingerprint,
};

#[cfg(unix)]
use super::instruction_sync::{
    c_component, create_unique_dir_under_fd, fstat_at_nofollow, fstat_fingerprint_at,
    open_dir_nofollow, open_existing_sub_dir_at, open_sub_dir_at, readlink_at_bytes,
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
    ".db",
    ".db-wal",
    ".db-shm",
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

#[derive(Debug, Clone)]
struct PlannedRestoreEntry {
    host: String,
    rel_path: String,
    target_path: PathBuf,
    rendered_bytes: Vec<u8>,
    rendered_sha256: String,
    executable: bool,
    condition: RestoreCondition,
    preflight_fingerprint: Option<FileFingerprint>,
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

pub(super) fn run_pack(options: &PackOptions) -> Result<HarnessPackReport, String> {
    let home = resolve_and_validate_home(options.home.clone())?;
    let selected_hosts = normalize_hosts(&options.hosts)?;
    let excludes = normalize_excludes(&options.excludes)?;
    let home_aliases = home_path_aliases(&home);

    let mut entries: Vec<BundleEntry> = Vec::new();
    let mut seen_rel_paths: BTreeSet<String> = BTreeSet::new();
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
                &home_aliases,
                host_name,
                file_rel,
                options.skip_secret_files,
                &mut seen_rel_paths,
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
            let mut visited_dirs = BTreeSet::new();
            collect_directory(
                &home,
                &home_aliases,
                host_name,
                dir_rel,
                &excludes,
                options.skip_secret_files,
                0,
                &mut visited_dirs,
                &mut seen_rel_paths,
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
    let bundle_sha256 = compute_bundle_sha256(&selected_hosts, &entries);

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

    if let Ok(meta) = fs::symlink_metadata(&bundle_path) {
        if meta.file_type().is_symlink() || meta.file_type().is_dir() {
            return Err(format!(
                "refusing to overwrite symlink or directory at '{}'",
                bundle_path.display()
            ));
        }
    }
    crate::utils::write_owner_only_file_atomic(&bundle_path, &body)?;

    let pruned_bundles = if let Some(dir) = managed_dir {
        if options.keep > 0 {
            prune_old_bundles(&dir, &source_host, options.keep)?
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
        let (condition, fingerprint) = inspect_restore_target(
            &home,
            #[cfg(unix)]
            &home_fd,
            &entry.rel_path,
            &rendered_bytes,
            entry.executable,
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

    let mut backup_dir_rel: Option<PathBuf> = None;
    let mut backup_paths: BTreeMap<String, String> = BTreeMap::new();
    let mut symlink_backups: Vec<SymlinkBackupRecord> = Vec::new();

    if summary.conflicts > 0 {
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

        for item in &planned {
            match &item.condition {
                RestoreCondition::ConflictExisting => {
                    let existing_bytes = read_target_file_bytes_capped(
                        &home,
                        #[cfg(unix)]
                        &home_fd,
                        &item.rel_path,
                    )?;
                    let backup_rel = rel_dir.join("files").join(&item.rel_path);
                    write_rel_file_with_mode_anchored(
                        &home,
                        #[cfg(unix)]
                        &home_fd,
                        &backup_rel,
                        &existing_bytes,
                        0o600,
                        true,
                        true,
                        None,
                    )?;
                    backup_paths.insert(
                        item.rel_path.clone(),
                        home.join(&backup_rel).display().to_string(),
                    );
                }
                RestoreCondition::ConflictSymlink {
                    link_target,
                    link_target_b64,
                } => {
                    symlink_backups.push(SymlinkBackupRecord {
                        rel_path: item.rel_path.clone(),
                        target: link_target.clone(),
                        target_b64: link_target_b64.clone(),
                    });
                    backup_paths.insert(
                        item.rel_path.clone(),
                        home.join(rel_dir.join("symlinks.json"))
                            .display()
                            .to_string(),
                    );
                }
                RestoreCondition::InSync | RestoreCondition::Create => {}
            }
        }

        if !symlink_backups.is_empty() {
            let symlinks_json = serde_json::to_vec_pretty(&symlink_backups)
                .map_err(|e| format!("serialize symlink backup manifest: {e}"))?;
            let manifest_rel = rel_dir.join("symlinks.json");
            write_rel_file_with_mode_anchored(
                &home,
                #[cfg(unix)]
                &home_fd,
                &manifest_rel,
                &symlinks_json,
                0o600,
                true,
                true,
                None,
            )?;
        }

        backup_dir_rel = Some(rel_dir);
    }

    let mut written_files: Vec<String> = Vec::new();
    let mut entry_reports: Vec<RestoreEntryReport> = Vec::with_capacity(planned.len());

    for item in planned {
        let previous_symlink_target = match &item.condition {
            RestoreCondition::ConflictSymlink { link_target, .. } => Some(link_target.clone()),
            _ => None,
        };
        let backup_path = backup_paths.get(&item.rel_path).cloned();

        let action = match item.condition {
            RestoreCondition::InSync => "unchanged",
            RestoreCondition::Create => {
                let mode = target_file_mode(&item.rel_path, item.executable);
                write_rel_file_with_mode_anchored(
                    &home,
                    #[cfg(unix)]
                    &home_fd,
                    Path::new(&item.rel_path),
                    &item.rendered_bytes,
                    mode,
                    false,
                    true,
                    None,
                )?;
                summary.written += 1;
                written_files.push(item.rel_path.clone());
                "created"
            }
            RestoreCondition::ConflictExisting | RestoreCondition::ConflictSymlink { .. } => {
                let mode = target_file_mode(&item.rel_path, item.executable);
                write_rel_file_with_mode_anchored(
                    &home,
                    #[cfg(unix)]
                    &home_fd,
                    Path::new(&item.rel_path),
                    &item.rendered_bytes,
                    mode,
                    false,
                    false,
                    item.preflight_fingerprint,
                )?;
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
    write_rel_file_with_mode_anchored(
        &home,
        #[cfg(unix)]
        &home_fd,
        receipt_rel,
        &receipt_bytes,
        0o600,
        true,
        false,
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

#[allow(clippy::too_many_arguments)]
fn collect_single_file(
    home: &Path,
    home_aliases: &[String],
    host: &str,
    rel_path: &str,
    skip_secret_files: bool,
    seen_rel_paths: &mut BTreeSet<String>,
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

    let (read_path, file_meta, origin_symlink) = if meta.file_type().is_symlink() {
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
        let target_meta = fs::metadata(&canonical)
            .map_err(|e| format!("stat symlink target '{}': {e}", canonical.display()))?;
        if !target_meta.file_type().is_file() {
            skipped.push(SkippedItem {
                host: host.to_string(),
                rel_path: rel_path.to_string(),
                reason: "non_regular_target".to_string(),
            });
            return Ok(());
        }
        let link_display = template_home_in_text(&raw_link.to_string_lossy(), home_aliases).0;
        (canonical, target_meta, Some(link_display))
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
        (canonical, meta, None)
    } else {
        skipped.push(SkippedItem {
            host: host.to_string(),
            rel_path: rel_path.to_string(),
            reason: "non_regular_target".to_string(),
        });
        return Ok(());
    };

    ingest_regular_file(
        &read_path,
        &file_meta,
        home_aliases,
        host,
        rel_path,
        origin_symlink,
        skip_secret_files,
        seen_rel_paths,
        entries,
        skipped,
        total_bytes,
    )
}

#[allow(clippy::too_many_arguments)]
fn collect_directory(
    home: &Path,
    home_aliases: &[String],
    host: &str,
    dir_rel: &str,
    excludes: &[String],
    skip_secret_files: bool,
    depth: usize,
    visited_dirs: &mut BTreeSet<PathBuf>,
    seen_rel_paths: &mut BTreeSet<String>,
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

    if !visited_dirs.insert(real_dir.clone()) {
        return Ok(());
    }

    let mut children: Vec<(String, PathBuf)> = Vec::new();
    for item in
        fs::read_dir(&real_dir).map_err(|e| format!("read dir '{}': {e}", real_dir.display()))?
    {
        let item = item.map_err(|e| format!("read dir entry in '{}': {e}", real_dir.display()))?;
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
                home_aliases,
                host,
                &child_rel,
                excludes,
                skip_secret_files,
                depth + 1,
                visited_dirs,
                seen_rel_paths,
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
                    home_aliases,
                    host,
                    &child_rel,
                    excludes,
                    skip_secret_files,
                    depth + 1,
                    visited_dirs,
                    seen_rel_paths,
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
                let raw_link = fs::read_link(&child_path)
                    .ok()
                    .map(|p| template_home_in_text(&p.to_string_lossy(), home_aliases).0);
                ingest_regular_file(
                    &canonical,
                    &target_meta,
                    home_aliases,
                    host,
                    &child_rel,
                    raw_link,
                    skip_secret_files,
                    seen_rel_paths,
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
        ingest_regular_file(
            &child_path,
            &child_meta,
            home_aliases,
            host,
            &child_rel,
            None,
            skip_secret_files,
            seen_rel_paths,
            entries,
            skipped,
            total_bytes,
        )?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn ingest_regular_file(
    read_path: &Path,
    meta: &fs::Metadata,
    home_aliases: &[String],
    host: &str,
    rel_path: &str,
    origin_symlink: Option<String>,
    skip_secret_files: bool,
    seen_rel_paths: &mut BTreeSet<String>,
    entries: &mut Vec<BundleEntry>,
    skipped: &mut Vec<SkippedItem>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    if seen_rel_paths.contains(rel_path) {
        return Ok(());
    }
    if meta.len() > MAX_BUNDLE_FILE_BYTES {
        skipped.push(SkippedItem {
            host: host.to_string(),
            rel_path: rel_path.to_string(),
            reason: "exceeds_max_file_bytes".to_string(),
        });
        return Ok(());
    }
    if entries.len() >= MAX_BUNDLE_ENTRIES {
        return Err(format!(
            "bundle entry limit exceeded ({MAX_BUNDLE_ENTRIES} files); narrow with --host or --exclude"
        ));
    }

    let raw_bytes = read_file_capped(read_path, MAX_BUNDLE_FILE_BYTES)?;
    if *total_bytes + raw_bytes.len() as u64 > MAX_BUNDLE_TOTAL_BYTES {
        return Err(format!(
            "bundle payload size limit exceeded ({MAX_BUNDLE_TOTAL_BYTES} bytes); narrow with --host or --exclude"
        ));
    }

    let executable = is_executable_metadata(meta);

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
            let digest = sha256_hex(&bytes);
            let sz = bytes.len() as u64;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            (EntryEncoding::Base64, b64, digest, sz, false)
        }
    };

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
        templated_home,
        origin_symlink,
    });
    Ok(())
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

fn is_executable_metadata(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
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
    IGNORED_FILE_SUFFIXES.iter().any(|suf| name.ends_with(suf))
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
    // Longest alias first so more specific prefixes match before shorter ones.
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

    if contains_prefixed_token(content, "sk-", 20) || contains_prefixed_token(content, "pa-", 20) {
        return Err(format!(
            "secret token pattern rejected in '{rel_path}' (redacted)"
        ));
    }

    if is_structured_config_path(rel_path) {
        if rel_path.ends_with(".json") {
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
    matches!(
        normalized.as_str(),
        "apikey"
            | "apisecret"
            | "authtoken"
            | "accesstoken"
            | "refreshtoken"
            | "clientsecret"
            | "privatekey"
            | "secretkey"
            | "password"
            | "bearertoken"
            | "bottoken"
    )
}

fn looks_like_placeholder_value(val: &str) -> bool {
    let trimmed = val.trim();
    if trimmed.len() < 8 {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    trimmed.starts_with('$')
        || trimmed.starts_with("vault:")
        || trimmed.starts_with("env:")
        || trimmed.starts_with("op://")
        || trimmed.starts_with('<')
        || trimmed.starts_with("{{")
        || lower.starts_with("your_")
        || lower.starts_with("your-")
        || lower.contains("placeholder")
        || lower.contains("redacted")
        || lower.contains("example")
        || lower.contains("changeme")
        || lower.contains("dummy")
        || trimmed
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
        return Ok((output.clone(), "explicit_file".to_string(), None));
    }

    match options.to.as_deref() {
        Some(target) if target.eq_ignore_ascii_case("icloud") => {
            let dir = ensure_icloud_drive_mounted(home)?;
            Ok((dir.join(filename), "icloud_drive".to_string(), Some(dir)))
        }
        Some(target) => {
            let dir = expand_tilde_path(target, home);
            if let Ok(meta) = fs::symlink_metadata(&dir) {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(format!(
                        "--to expects 'icloud' or a directory path, got '{}'; use --output for an explicit file path",
                        dir.display()
                    ));
                }
            }
            Ok((dir.join(filename), "directory".to_string(), Some(dir)))
        }
        None => {
            let dir = default_local_bundle_dir(home);
            Ok((dir.join(filename), "local_default".to_string(), Some(dir)))
        }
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
    let mut candidates: Vec<(i64, String, PathBuf)> = Vec::new();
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
        let Some(sort_ts) = probe_bundle_timestamp(&path) else {
            continue;
        };
        candidates.push((sort_ts, name, path));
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
            "no '*{BUNDLE_SUFFIX}' bundle found in '{}'",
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

fn probe_bundle_timestamp(path: &Path) -> Option<i64> {
    let bytes = read_file_capped(path, MAX_BUNDLE_JSON_BYTES).ok()?;
    let header: BundleHeaderProbe = serde_json::from_slice(&bytes).ok()?;
    if header.schema_version != BUNDLE_SCHEMA || header.bundle_id.is_empty() {
        return None;
    }
    header
        .created_at
        .parse::<jiff::Timestamp>()
        .ok()
        .map(|ts| ts.as_nanosecond().clamp(i64::MIN as i128, i64::MAX as i128) as i64)
}

fn prune_old_bundles(dir: &Path, source_host: &str, keep: usize) -> Result<Vec<String>, String> {
    let prefix = format!("{source_host}-");
    let mut matching: Vec<(String, PathBuf)> = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return Ok(Vec::new());
    };
    for entry in rd.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !name.starts_with(&prefix) || !name.ends_with(BUNDLE_SUFFIX) {
            continue;
        }
        let path = entry.path();
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
            matching.push((name, path));
        }
    }
    matching.sort_by(|a, b| a.0.cmp(&b.0));
    if matching.len() <= keep {
        return Ok(Vec::new());
    }
    let remove_count = matching.len() - keep;
    let mut pruned = Vec::with_capacity(remove_count);
    for (_, path) in matching.into_iter().take(remove_count) {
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
        if !is_sha256_hex(&entry.sha256) {
            return Err(format!("invalid entry sha256 for '{}'", entry.rel_path));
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
                base64::engine::general_purpose::STANDARD
                    .decode(&entry.content)
                    .map_err(|e| format!("decode base64 entry '{}': {e}", entry.rel_path))?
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

    let expected_bundle_sha = compute_bundle_sha256(&bundle.hosts, &bundle.entries);
    if expected_bundle_sha != bundle.bundle_sha256 {
        return Err("bundle_sha256 integrity verification failed".to_string());
    }

    Ok(bundle)
}

fn validate_relative_bundle_path(rel: &str) -> Result<(), String> {
    if rel.is_empty()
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

fn compute_bundle_sha256(hosts: &[String], entries: &[BundleEntry]) -> String {
    let mut sorted_entries: Vec<&BundleEntry> = entries.iter().collect();
    sorted_entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let mut hasher = Sha256::new();
    hasher.update(BUNDLE_SCHEMA.as_bytes());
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
        hasher.update(if e.templated_home { b"1" } else { b"0" });
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

fn render_entry_bytes(entry: &BundleEntry, target_home_str: &str) -> Result<Vec<u8>, String> {
    match entry.encoding {
        EntryEncoding::Utf8 => {
            if entry.templated_home {
                let replacement =
                    if target_home_str.contains('\\') && entry.rel_path.ends_with(".json") {
                        target_home_str.replace('\\', "\\\\")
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

fn inspect_restore_target(
    home: &Path,
    #[cfg(unix)] home_fd: &fs::File,
    rel_path: &str,
    rendered_bytes: &[u8],
    desired_executable: bool,
) -> Result<(RestoreCondition, Option<FileFingerprint>), String> {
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
        let existing = read_file_under_dir_fd_capped(home_fd, rel_path, MAX_BUNDLE_FILE_BYTES)?;
        let current_executable = (st.st_mode & 0o111) != 0;
        if existing == rendered_bytes && current_executable == desired_executable {
            Ok((RestoreCondition::InSync, Some(fp)))
        } else {
            Ok((RestoreCondition::ConflictExisting, Some(fp)))
        }
    }
    #[cfg(not(unix))]
    {
        let _ = desired_executable;
        let target_path = home.join(rel_path);
        let meta = match fs::symlink_metadata(&target_path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((RestoreCondition::Create, None))
            }
            Err(e) => return Err(format!("inspect target '{}': {e}", target_path.display())),
        };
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
                None,
            ));
        }
        if !meta.file_type().is_file() {
            return Err(format!(
                "unsupported non-file target at '{}'",
                target_path.display()
            ));
        }
        let existing = read_file_capped(&target_path, MAX_BUNDLE_FILE_BYTES)?;
        if existing == rendered_bytes {
            Ok((RestoreCondition::InSync, None))
        } else {
            Ok((RestoreCondition::ConflictExisting, None))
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

fn read_target_file_bytes_capped(
    home: &Path,
    #[cfg(unix)] home_fd: &fs::File,
    rel_path: &str,
) -> Result<Vec<u8>, String> {
    #[cfg(unix)]
    {
        let _ = home;
        read_file_under_dir_fd_capped(home_fd, rel_path, MAX_BUNDLE_FILE_BYTES)
    }
    #[cfg(not(unix))]
    {
        read_file_capped(&home.join(rel_path), MAX_BUNDLE_FILE_BYTES)
    }
}

fn target_file_mode(rel_path: &str, executable: bool) -> u32 {
    if executable {
        return 0o755;
    }
    let leaf = rel_path.rsplit('/').next().unwrap_or(rel_path);
    if OWNER_ONLY_CONFIG_BASENAMES.contains(&leaf) {
        0o600
    } else {
        0o644
    }
}

#[allow(clippy::too_many_arguments)]
fn write_rel_file_with_mode_anchored(
    home: &Path,
    #[cfg(unix)] home_fd: &fs::File,
    rel_path: &Path,
    bytes: &[u8],
    mode: u32,
    owner_only_dirs: bool,
    exclusive: bool,
    expected_fp: Option<FileFingerprint>,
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

        let write_res = (|| -> Result<(), String> {
            // SAFETY: fresh exclusively owned fd from openat.
            let mut tmp_file = unsafe { fs::File::from_raw_fd(tmp_fd) };
            tmp_file
                .write_all(bytes)
                .map_err(|e| format!("write temp '{tmp_name}': {e}"))?;
            // SAFETY: valid open file descriptor; apply desired mode independent of umask.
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

            if exclusive {
                // SAFETY: live parent fd and NUL-terminated sibling names.
                if unsafe {
                    libc::linkat(
                        parent.as_raw_fd(),
                        c_tmp.as_ptr(),
                        parent.as_raw_fd(),
                        c_leaf.as_ptr(),
                        0,
                    )
                } < 0
                {
                    return Err(format!(
                        "exclusive linkat '{}': {}",
                        rel_path.display(),
                        std::io::Error::last_os_error()
                    ));
                }
                // SAFETY: remove sibling temp link after atomic publish.
                unsafe {
                    libc::unlinkat(parent.as_raw_fd(), c_tmp.as_ptr(), 0);
                }
                return parent
                    .sync_all()
                    .map_err(|e| format!("fsync parent dir: {e}"));
            }

            if let Some(expected) = expected_fp {
                let current = fstat_fingerprint_at(&parent, &c_leaf)?;
                if current != Some(expected) {
                    return Err(format!(
                        "target '{}' changed concurrently before atomic rename; aborting without overwrite",
                        rel_path.display()
                    ));
                }
            }

            // SAFETY: live parent fd and NUL-terminated sibling names.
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

        if write_res.is_err() {
            // SAFETY: best-effort cleanup of temp sibling in pinned parent fd.
            unsafe {
                libc::unlinkat(parent.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
        }
        write_res
    }
    #[cfg(not(unix))]
    {
        let _ = (mode, expected_fp);
        if let Some(parent_rel) = rel_path.parent() {
            if !parent_rel.as_os_str().is_empty() {
                ensure_safe_dir_under_home(home, parent_rel, owner_only_dirs)?;
            }
        }
        let full = home.join(rel_path);
        if exclusive {
            use std::io::Write;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&full)
                .map_err(|e| format!("create exclusive '{}': {e}", full.display()))?;
            file.write_all(bytes)
                .and_then(|_| file.sync_all())
                .map_err(|e| format!("write '{}': {e}", full.display()))?;
            Ok(())
        } else {
            crate::utils::write_owner_only_file_atomic(&full, bytes)
        }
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
    fn make_executable(root: &Path, rel: &str) {
        use std::os::unix::fs::PermissionsExt;
        let full = root.join(rel);
        fs::set_permissions(&full, fs::Permissions::from_mode(0o755)).unwrap();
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
        #[cfg(unix)]
        make_executable(&src_home, ".gemini/config/plugins/demo/scripts/run.sh");

        // Ignored debris & SQLite DBs must never enter the bundle.
        write_file(
            &src_home,
            ".gemini/config/plugins/demo/node_modules/pkg/index.js",
            b"ignored",
        );
        write_file(
            &src_home,
            ".gemini/antigravity/conversation_summaries.db",
            b"sqlite-bytes",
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

        assert!(pack_report.entry_count >= 9);
        assert!(pack_report
            .skipped
            .iter()
            .any(|s| s.rel_path == ".codex/auth.json" && s.reason == "credential_file_excluded"));
        assert!(pack_report
            .skipped
            .iter()
            .any(|s| s.rel_path == ".codex/api-deepseek-v4.config.toml"
                && s.reason == "credential_file_excluded"));
        assert!(pack_report
            .skipped
            .iter()
            .any(|s| s.rel_path == ".zcode/v2/provider_config.json"
                && s.reason == "credential_file_excluded"));

        // Verify the serialized bundle contains no source home path and no SQLite/node_modules.
        let raw_bundle = fs::read_to_string(&bundle_file).unwrap();
        assert!(!raw_bundle.contains(&src_home.display().to_string()));
        assert!(!raw_bundle.contains("node_modules"));
        assert!(!raw_bundle.contains("conversation_summaries.db"));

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
            let script_mode =
                fs::metadata(dst_home.join(".gemini/config/plugins/demo/scripts/run.sh"))
                    .unwrap()
                    .permissions()
                    .mode();
            assert_ne!(script_mode & 0o111, 0, "executable bit must be preserved");
            let mcp_mode = fs::metadata(dst_home.join(".gemini/config/mcp_config.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mcp_mode, 0o600, "mcp_config.json must be owner-only");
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
    fn pack_fails_closed_on_secret_in_allowlisted_config_unless_skip_flag_passed() {
        let src = TempDir::new().unwrap();
        let src_home = src.path().canonicalize().unwrap();
        write_file(&src_home, ".claude/CLAUDE.md", b"# Safe rules\n");
        write_file(
            &src_home,
            ".gemini/config/mcp_config.json",
            b"{\"mcpServers\":{\"bad\":{\"env\":{\"api_key\":\"sk-ant-1234567890abcdefghijklmn\"}}}}\n",
        );

        let err = run_pack(&PackOptions {
            hosts: vec!["antigravity".into(), "claude".into()],
            to: None,
            output: Some(src_home.join("bundle.harness-bundle.json")),
            keep: 5,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home.clone()),
        })
        .expect_err("secret in allowlisted config must fail closed");
        assert!(err.contains("mcp_config.json"));
        assert!(!err.contains("1234567890"));

        let report = run_pack(&PackOptions {
            hosts: vec!["antigravity".into(), "claude".into()],
            to: None,
            output: Some(src_home.join("bundle.harness-bundle.json")),
            keep: 5,
            skip_secret_files: true,
            excludes: vec![],
            home: Some(src_home),
        })
        .expect("--skip-secret-files should skip secret file and pack safe entries");
        assert_eq!(report.entry_count, 1);
        assert!(report.skipped.iter().any(
            |s| s.rel_path == ".gemini/config/mcp_config.json" && s.reason == "secret_detected"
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

        // Without Library/Mobile Documents/com~apple~CloudDocs, --to icloud must fail cleanly
        // without fabricating a fake local iCloud directory.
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

        // Simulate mounted iCloud Drive root.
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

        // Remove the hydrated file and leave only an evicted .icloud placeholder.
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
    fn restore_rejects_tampered_checksum_and_disallowed_paths() {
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

        // Tamper entry path to escape host allowlist (e.g. .ssh/authorized_keys) and recompute hashes.
        let mut bundle: HarnessConfigBundle =
            serde_json::from_str(&fs::read_to_string(&bundle_file).unwrap()).unwrap();
        bundle.entries[0].rel_path = ".ssh/authorized_keys".to_string();
        bundle.bundle_sha256 = compute_bundle_sha256(&bundle.hosts, &bundle.entries);
        fs::write(&bundle_file, serde_json::to_vec_pretty(&bundle).unwrap()).unwrap();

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

        // Restore valid path, tamper content without updating checksum.
        bundle.entries[0].rel_path = ".claude/CLAUDE.md".to_string();
        bundle.entries[0].content = "# Tampered\n".to_string();
        bundle.entries[0].size_bytes = bundle.entries[0].content.len() as u64;
        fs::write(&bundle_file, serde_json::to_vec_pretty(&bundle).unwrap()).unwrap();

        let err = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home),
            dry_run: true,
            adopt: false,
        })
        .expect_err("checksum mismatch must be rejected");
        assert!(err.contains("checksum mismatch"));
    }

    #[cfg(unix)]
    #[test]
    fn pack_skips_symlinks_escaping_home_and_restore_adopts_target_symlink_without_deref() {
        let outside = TempDir::new().unwrap();
        let secret_outside = outside.path().join("outside.txt");
        fs::write(&secret_outside, b"outside-data").unwrap();

        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let src_home = src.path().canonicalize().unwrap();
        let dst_home = dst.path().canonicalize().unwrap();

        write_file(&src_home, ".claude/CLAUDE.md", b"# Good\n");
        fs::create_dir_all(src_home.join(".codex")).unwrap();
        std::os::unix::fs::symlink(&secret_outside, src_home.join(".codex/AGENTS.md")).unwrap();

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

        // Target has a symlink pointing outside; adopting must replace the symlink itself
        // without touching the external file.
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
    fn pack_materializes_home_contained_dir_symlink_and_restore_rejects_symlink_parent() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let src_home = src.path().canonicalize().unwrap();
        let dst_home = dst.path().canonicalize().unwrap();

        write_file(
            &src_home,
            ".agents/releases/r1/skills/dispatch/SKILL.md",
            b"---\nname: dispatch\n---\n# Dispatch\n",
        );
        fs::create_dir_all(src_home.join(".claude/skills")).unwrap();
        std::os::unix::fs::symlink(
            src_home.join(".agents/releases/r1/skills/dispatch"),
            src_home.join(".claude/skills/dispatch"),
        )
        .unwrap();

        let bundle_file = src_home.join("dirlink.harness-bundle.json");
        let pack = run_pack(&PackOptions {
            hosts: vec!["claude".into()],
            to: None,
            output: Some(bundle_file.clone()),
            keep: 5,
            skip_secret_files: false,
            excludes: vec![],
            home: Some(src_home),
        })
        .expect("pack should materialize home-contained dir symlink");
        assert_eq!(pack.entry_count, 1);

        // Symlink parent `.claude` on target must be rejected even with --adopt.
        std::os::unix::fs::symlink(outside.path(), dst_home.join(".claude")).unwrap();
        let err = run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: false,
            adopt: true,
        })
        .expect_err("symlink parent directory must fail closed");
        assert!(err.contains("symlink"));
        assert!(!outside.path().join("skills/dispatch/SKILL.md").exists());

        // Remove symlink parent and restore cleanly.
        fs::remove_file(dst_home.join(".claude")).unwrap();
        run_restore(&RestoreOptions {
            from: Some(bundle_file.display().to_string()),
            hosts: vec![],
            excludes: vec![],
            home: Some(dst_home.clone()),
            dry_run: false,
            adopt: false,
        })
        .expect("restore into clean home should succeed");
        assert_eq!(
            fs::read_to_string(dst_home.join(".claude/skills/dispatch/SKILL.md")).unwrap(),
            "---\nname: dispatch\n---\n# Dispatch\n"
        );
    }

    #[test]
    fn directory_selection_picks_newest_timestamp_across_hosts_and_prunes_only_own_host() {
        let dir = TempDir::new().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let sync_dir = home.join("sync");
        fs::create_dir_all(&sync_dir).unwrap();

        write_file(&home, ".claude/CLAUDE.md", b"# Rules v1\n");

        // Place an older bundle from a lexically-larger hostname ("zeta") and a newer bundle
        // from a lexically-smaller hostname ("alpha").
        let entry_old = BundleEntry {
            host: "claude".to_string(),
            rel_path: ".claude/CLAUDE.md".to_string(),
            encoding: EntryEncoding::Utf8,
            content: "# Older zeta\n".to_string(),
            sha256: sha256_hex(b"# Older zeta\n"),
            size_bytes: 13,
            executable: false,
            templated_home: false,
            origin_symlink: None,
        };
        let zeta = HarnessConfigBundle {
            schema_version: BUNDLE_SCHEMA.to_string(),
            bundle_id: "zeta-1".to_string(),
            created_at: "2026-12-01T00:00:00Z".to_string(),
            tachi_version: "2.2.0".to_string(),
            source_host: "zeta".to_string(),
            hosts: vec!["claude".to_string()],
            credential_policy: CREDENTIAL_POLICY.to_string(),
            bundle_sha256: compute_bundle_sha256(
                &["claude".to_string()],
                std::slice::from_ref(&entry_old),
            ),
            entries: vec![entry_old],
            skipped: vec![],
        };
        let zeta_path = sync_dir.join("zeta-20261201T000000Z-111111.harness-bundle.json");
        fs::write(&zeta_path, serde_json::to_vec_pretty(&zeta).unwrap()).unwrap();

        let entry_new = BundleEntry {
            host: "claude".to_string(),
            rel_path: ".claude/CLAUDE.md".to_string(),
            encoding: EntryEncoding::Utf8,
            content: "# Newer alpha\n".to_string(),
            sha256: sha256_hex(b"# Newer alpha\n"),
            size_bytes: 14,
            executable: false,
            templated_home: false,
            origin_symlink: None,
        };
        let alpha = HarnessConfigBundle {
            schema_version: BUNDLE_SCHEMA.to_string(),
            bundle_id: "alpha-1".to_string(),
            created_at: "2026-12-02T12:00:00Z".to_string(),
            tachi_version: "2.2.0".to_string(),
            source_host: "alpha".to_string(),
            hosts: vec!["claude".to_string()],
            credential_policy: CREDENTIAL_POLICY.to_string(),
            bundle_sha256: compute_bundle_sha256(
                &["claude".to_string()],
                std::slice::from_ref(&entry_new),
            ),
            entries: vec![entry_new],
            skipped: vec![],
        };
        let alpha_path = sync_dir.join("alpha-20261202T120000Z-222222.harness-bundle.json");
        fs::write(&alpha_path, serde_json::to_vec_pretty(&alpha).unwrap()).unwrap();

        let (selected, _) = select_newest_bundle_in_dir(&sync_dir).unwrap();
        assert_eq!(selected, alpha_path);

        // Packing 3 times with keep=1 must prune older bundles for current host ONLY,
        // leaving zeta and alpha untouched.
        for _ in 0..3 {
            run_pack(&PackOptions {
                hosts: vec!["claude".into()],
                to: Some(sync_dir.display().to_string()),
                output: None,
                keep: 1,
                skip_secret_files: false,
                excludes: vec![],
                home: Some(home.clone()),
            })
            .unwrap();
        }
        assert!(zeta_path.exists(), "other host bundle must not be pruned");
        assert!(alpha_path.exists(), "other host bundle must not be pruned");
        let own_prefix = format!("{}-", current_sanitized_hostname());
        let own_count = fs::read_dir(&sync_dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(&own_prefix) && n.ends_with(BUNDLE_SUFFIX))
            })
            .count();
        assert_eq!(own_count, 1);
    }

    #[test]
    fn excludes_filter_entries_and_windows_json_home_expansion_stays_valid_json() {
        let entry = BundleEntry {
            host: "antigravity".to_string(),
            rel_path: ".gemini/config/mcp_config.json".to_string(),
            encoding: EntryEncoding::Utf8,
            content: r#"{"mcpServers":{"x":{"command":"{{TACHI_HOME}}/bin/tool"}}}"#.to_string(),
            sha256: sha256_hex(br#"{"mcpServers":{"x":{"command":"{{TACHI_HOME}}/bin/tool"}}}"#),
            size_bytes: 61,
            executable: false,
            templated_home: true,
            origin_symlink: None,
        };
        let rendered = render_entry_bytes(&entry, r"C:\Users\alice").unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(&rendered).expect("Windows JSON path must remain valid JSON");
        assert_eq!(
            parsed["mcpServers"]["x"]["command"].as_str(),
            Some(r"C:\Users\alice/bin/tool")
        );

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
}
