//! Project-routing and cross-domain filter rules, as data.
//!
//! The generic Tachi package must not ship product-specific recall routes.
//! Domain packs or forks can opt into routes by writing `~/.tachi/routing.json`;
//! the built-in defaults stay empty so coding-agent recall is domain-agnostic.

use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// #1041 F4: a REAL routing-config load failure (file exists but is
/// unreadable, or contains invalid JSON) — distinct from "no override file",
/// which is the documented, behavior-preserving empty-table default (see
/// module doc). Surfaced so the write-affinity gate can refuse a write
/// rather than silently treat a broken config as "no routes registered"
/// (that used to fail OPEN: a corrupt `routing.json` disabled the S1 gate
/// entirely, permissively, with only a `tracing::warn!`).
#[derive(Debug, Clone)]
pub(crate) enum RoutingConfigError {
    Unreadable { path: PathBuf, detail: String },
    Invalid { path: PathBuf, detail: String },
}

impl std::fmt::Display for RoutingConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RoutingConfigError::Unreadable { path, detail } => write!(
                f,
                "routing config {} is unreadable: {detail}",
                path.display()
            ),
            RoutingConfigError::Invalid { path, detail } => write!(
                f,
                "routing config {} is invalid JSON: {detail}",
                path.display()
            ),
        }
    }
}

/// Route a query to `project` when it contains one of `terms` (lowercased
/// substrings), provided that project's DB exists.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub(crate) struct ProjectRoute {
    pub project: String,
    pub terms: Vec<String>,
}

/// Route a query to `project` when the caller-supplied `domain` matches one of
/// `domains` (case-insensitive).
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub(crate) struct DomainRoute {
    pub project: String,
    pub domains: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, serde::Serialize)]
#[serde(default)]
pub(crate) struct RoutingConfig {
    /// Additional project libraries to search, in order, only after the workspace
    /// and global/shared library have no visible matches.
    pub fallback_projects: Vec<String>,
    /// Existing registered workspace directories, searched after fallback_projects.
    pub fallback_workspaces: Vec<String>,
    /// Domain -> project routing (e.g. `domain_pack` -> `domain_pack_project`).
    pub domain_routes: Vec<DomainRoute>,
    /// When set, a bare 6-digit token in the query routes to this project
    /// (the A-share ticker heuristic). `None` disables ticker routing entirely.
    pub ticker_route_project: Option<String>,
    /// Term → project routing for query text.
    pub project_routes: Vec<ProjectRoute>,
    /// Whole-word terms that opt a query INTO foreign-domain recall for the
    /// sigil project (otherwise foreign-domain rows are filtered out of sigil
    /// searches). Matched against alphanumeric word splits.
    pub foreign_domain_word_terms: Vec<String>,
    /// CJK / numeric substrings that opt a query into foreign-domain recall
    /// (CJK is not whitespace-delimited, so these match as raw substrings).
    pub foreign_domain_substring_terms: Vec<String>,
    /// `entry.domain` values that mark a memory as foreign to the sigil project.
    pub foreign_domains: Vec<String>,
    /// `entry.path` prefixes that mark a memory as foreign to the sigil project.
    pub foreign_path_prefixes: Vec<String>,
}

/// A source is admitted only when reached. Failed identity or store reads are
/// errors, while aliases of an already searched physical DB are skipped.
pub(crate) struct WorkspaceRecallPlan {
    current: Option<crate::tool_params::StoreRef>,
    last_stage: u8,
    memory: bool,
    wiki: bool,
    stage: u8,
    fallback: Option<std::vec::IntoIter<RecallFallback>>,
    record_global_access: bool,
    seen: Vec<PathBuf>,
}

enum RecallFallback {
    Project(String),
    Workspace(String),
}

#[derive(Clone)]
pub(crate) struct RecallSource {
    pub(crate) store: crate::tool_params::StoreRef,
    pub(crate) memory: bool,
    pub(crate) wiki: bool,
    pub(crate) record_access: bool,
    pub(crate) lexical_only: bool,
}

impl WorkspaceRecallPlan {
    pub(crate) fn new(
        server: &crate::MemoryServer,
        project: Option<&str>,
        project_explicit: bool,
        memory: bool,
        wiki: bool,
    ) -> Self {
        let current = project
            .map(str::to_owned)
            .or_else(|| server.session_project())
            .map(crate::tool_params::StoreRef::named)
            .or_else(|| {
                server
                    .has_project_db()
                    .then_some(crate::tool_params::StoreRef::BoundProject)
            });
        Self {
            record_global_access: current.is_none(),
            current,
            last_stage: if project.is_some() && project_explicit {
                0
            } else {
                3
            },
            memory,
            wiki,
            stage: 0,
            fallback: None,
            seen: Vec::new(),
        }
    }

    /// True only after selecting the current workspace and before trying
    /// the global layer. Never probe the next store to describe a stop.
    pub(crate) fn global_memory_pending(&self) -> bool {
        self.memory && self.stage == 1 && self.last_stage >= 1
    }

    /// A weak workspace hit permits one read-only lexical lookup. Even if
    /// global memory aliases the project, never advance to Wiki or fallbacks.
    pub(crate) fn take_global_supplement(
        &mut self,
        server: &crate::MemoryServer,
    ) -> Result<Option<RecallSource>, String> {
        if !self.global_memory_pending() {
            return Ok(None);
        }
        self.last_stage = self.stage;
        let mut next = self.next_source(server, false)?;
        if let Some(source) = &mut next {
            source.record_access = false;
            source.lexical_only = true;
        }
        Ok(next)
    }

    /// Select only the read-only global memory/shared Wiki layer, skipping
    /// the workspace and configured fallbacks.
    pub(crate) fn select_global_layer(&mut self) {
        self.stage = 1;
        self.last_stage = 2;
        self.record_global_access = false;
    }

    pub(crate) fn next(
        &mut self,
        server: &crate::MemoryServer,
    ) -> Result<Option<RecallSource>, String> {
        self.next_source(server, true)
    }

    /// Global memory and shared Wiki form one logical layer. Resolve only that
    /// layer's sources before the caller decides whether a lower library is needed.
    pub(crate) fn next_layer(
        &mut self,
        server: &crate::MemoryServer,
    ) -> Result<Option<Vec<RecallSource>>, String> {
        let Some(source) = self.next(server)? else {
            return Ok(None);
        };
        let mut sources = vec![source];
        // Stage 2 is shared Wiki, immediately after global memory.
        if self.stage == 2 {
            sources.extend(self.next_source(server, false)?);
        }
        Ok(Some(sources))
    }

    fn next_source(
        &mut self,
        server: &crate::MemoryServer,
        include_configured_fallback: bool,
    ) -> Result<Option<RecallSource>, String> {
        use crate::tool_params::{StoreRef, LOGICAL_SHARED_WIKI_PROJECT};
        loop {
            if self.stage > self.last_stage {
                return Ok(None);
            }
            let (store, memory, wiki, record_access) = match self.stage {
                0 => {
                    self.stage = 1;
                    let Some(current) = self.current.take() else {
                        continue;
                    };
                    (current, self.memory, self.wiki, true)
                }
                1 => {
                    self.stage = 2;
                    if !self.memory {
                        continue;
                    }
                    (
                        StoreRef::LegacyGlobal,
                        true,
                        false,
                        self.record_global_access,
                    )
                }
                2 => {
                    self.stage = 3;
                    if !self.wiki {
                        continue;
                    }
                    // Absence of the optional shared store is distinct from
                    // a broken manifest, inaccessible DB, or conflicting alias.
                    if crate::MemoryServer::resolve_existing_named_project_db_path_in_home(
                        LOGICAL_SHARED_WIKI_PROJECT,
                        &server.tachi_home_dir(),
                    )?
                    .is_none()
                    {
                        continue;
                    }
                    (
                        StoreRef::named(LOGICAL_SHARED_WIKI_PROJECT),
                        false,
                        true,
                        false,
                    )
                }
                _ if !include_configured_fallback => return Ok(None),
                _ => {
                    if self.fallback.is_none() {
                        let config = server
                            .routing_config()
                            .get_checked()
                            .map_err(|error| error.to_string())?;
                        self.fallback = Some(
                            config
                                .fallback_projects
                                .iter()
                                .cloned()
                                .map(RecallFallback::Project)
                                .chain(
                                    config
                                        .fallback_workspaces
                                        .iter()
                                        .cloned()
                                        .map(RecallFallback::Workspace),
                                )
                                .collect::<Vec<_>>()
                                .into_iter(),
                        );
                    }
                    let Some(target) = self.fallback.as_mut().and_then(Iterator::next) else {
                        return Ok(None);
                    };
                    let project = match target {
                        RecallFallback::Project(project) => project,
                        RecallFallback::Workspace(root) => {
                            server.resolve_existing_workspace_project(&root)?
                        }
                    };
                    (StoreRef::named(project), self.memory, self.wiki, false)
                }
            };
            let path = match &store {
                StoreRef::BoundProject => server
                    .project_db_path_buf()
                    .ok_or_else(|| "Recall workspace has no bound project DB".to_string())?,
                StoreRef::NamedProject { project } => {
                    // A duplicate physical file can still claim an incompatible
                    // role. Admit the named identity before deciding to skip it.
                    server.resolve_named_project_store_binding(project)?.db_path
                }
                StoreRef::LegacyGlobal => server.global_db_path_buf(),
            };
            let physical = std::fs::canonicalize(&path).map_err(|error| {
                format!("Cannot resolve recall store {}: {error}", path.display())
            })?;
            if !self
                .seen
                .iter()
                .any(|seen| crate::physical_db_identity::same_physical_file(seen, &physical))
            {
                self.seen.push(physical);
                return Ok(Some(RecallSource {
                    store,
                    memory,
                    wiki,
                    record_access,
                    lexical_only: false,
                }));
            }
        }
    }
}

/// #1041 B4 (codex round-4): `get()` and `get_checked()` used to hold
/// SEPARATE `OnceLock`s. Both permanently cache a SUCCESSFUL load, but only
/// `get_checked()` retried on failure — `get()` permanently cached
/// `RoutingConfig::default()` the first time it observed a broken file. If a
/// write happened while the file was broken (via `get_checked()`, which
/// doesn't cache the failure) and then the file got fixed, the NEXT write
/// picked up the fix immediately (through `get_checked()`'s own cache) and
/// started correctly rerouting content to its registered domain store — but
/// every READ (`get()`, used by search/recall routing) stayed stuck on the
/// empty-defaults snapshot cached during the broken window, for the rest of
/// the process lifetime. Content silently became unfindable: written to the
/// correct store, searched for in the wrong one, with no daemon restart able
/// to fix it short of a full process restart.
///
/// The fix: ONE shared cache for both callers. Only a SUCCESSFUL load is
/// ever written to it (matching `get_checked()`'s pre-B4 contract); an error
/// is never cached, by either caller, so the very next call — whichever side
/// makes it — retries the load and, on success, becomes the fixed value both
/// sides see from then on. `get()` (read-side) always falls back to
/// `last_good` on a still-broken file (there is no "last good" until the
/// first success, so that's `RoutingConfig::default()` until then);
/// `get_checked()` (write-side) surfaces the error instead, per the #1041 F4
/// fail-loud contract.
fn cached_or_reload_with(
    cache: &OnceLock<Arc<RoutingConfig>>,
    load: impl FnOnce() -> Result<RoutingConfig, RoutingConfigError>,
) -> Result<Arc<RoutingConfig>, RoutingConfigError> {
    if let Some(cfg) = cache.get() {
        return Ok(cfg.clone());
    }
    let cfg = Arc::new(load()?);
    // Another thread may have raced us and already set it — that's a
    // harmless double-read of the identical file, not a correctness issue.
    // Either way, use whatever actually landed in the cache.
    let _ = cache.set(cfg.clone());
    Ok(cache.get().cloned().unwrap_or(cfg))
}

/// Lazy, identity-bound routing-config provider. A `MemoryServer` resolves its
/// canonical home once and every clone shares this provider, so routing can
/// never be loaded from a different environment-derived home.
///
/// A success is cached for this identity only. Invalid or unreadable input is
/// deliberately never cached: reads receive a one-call empty fallback while
/// writes fail typed, and either side retries after the file is repaired.
pub(crate) struct RoutingConfigProvider {
    home: PathBuf,
    cache: OnceLock<Arc<RoutingConfig>>,
}

impl RoutingConfigProvider {
    pub(crate) fn new(home: PathBuf) -> Self {
        Self {
            home,
            cache: OnceLock::new(),
        }
    }

    pub(crate) fn get(&self) -> Arc<RoutingConfig> {
        cached_or_reload_with(&self.cache, || RoutingConfig::load_from_home(&self.home))
            .unwrap_or_else(|err| {
                tracing::warn!("{err}; using defaults (not cached — retried on the next call)");
                Arc::new(RoutingConfig::default())
            })
    }

    pub(crate) fn get_checked(&self) -> Result<Arc<RoutingConfig>, RoutingConfigError> {
        cached_or_reload_with(&self.cache, || RoutingConfig::load_from_home(&self.home))
    }
}

impl RoutingConfig {
    fn load_from_home(home: &Path) -> Result<RoutingConfig, RoutingConfigError> {
        let path = home.join("routing.json");
        match std::fs::read_to_string(&path) {
            Ok(body) => serde_json::from_str(&body).map_err(|err| RoutingConfigError::Invalid {
                path,
                detail: err.to_string(),
            }),
            // No override file -> generic, domain-agnostic defaults. This is
            // the ONLY io::Error kind treated as "nothing configured" —
            // every other error (permission denied, I/O failure) is a real
            // problem the caller must know about, not silence.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(RoutingConfigError::Unreadable {
                path,
                detail: err.to_string(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_domain_agnostic() {
        let config = RoutingConfig::default();
        assert!(config.domain_routes.is_empty());
        assert!(config.ticker_route_project.is_none());
        assert!(config.project_routes.is_empty());
        assert!(config.foreign_domain_word_terms.is_empty());
        assert!(config.foreign_domain_substring_terms.is_empty());
        assert!(config.foreign_domains.is_empty());
        assert!(config.foreign_path_prefixes.is_empty());
    }

    #[test]
    fn empty_config_disables_domain_routing() {
        let json = r#"{"ticker_route_project": null}"#;
        let config: RoutingConfig = serde_json::from_str(json).unwrap();
        // serde(default) fills the rest, but an explicit override here proves the
        // ticker heuristic can be turned off entirely via config.
        assert!(config.ticker_route_project.is_none());
    }

    // #1096 leaf-2a: local `with_test_tachi_home` replaced by the shared,
    // panic-safe `crate::test_support::with_tachi_home`.
    use crate::test_support::with_tachi_home as with_test_tachi_home;

    // #1041 F4 regression: `load()` must distinguish "no override file" (a
    // legitimate empty table) from a REAL load failure (unreadable /
    // invalid JSON) — the write-affinity gate refuses on the latter instead
    // of silently treating a broken config as "no routes registered".
    #[test]
    fn load_missing_file_is_not_an_error() {
        with_test_tachi_home(|home| {
            let config = RoutingConfigProvider::new(home.to_path_buf())
                .get_checked()
                .expect("missing file must be Ok(default)");
            assert!(config.domain_routes.is_empty());
        });
    }

    #[test]
    fn load_invalid_json_is_a_loud_error() {
        with_test_tachi_home(|home| {
            std::fs::write(home.join("routing.json"), b"{ not valid json").expect("write");
            let err = RoutingConfigProvider::new(home.to_path_buf())
                .get_checked()
                .expect_err("invalid JSON must be Err, not defaults");
            assert!(matches!(err, RoutingConfigError::Invalid { .. }));
        });
    }

    #[cfg(unix)]
    #[test]
    fn load_unreadable_file_is_a_loud_error() {
        use std::os::unix::fs::PermissionsExt;
        with_test_tachi_home(|home| {
            let path = home.join("routing.json");
            std::fs::write(&path, br#"{"domain_routes": []}"#).expect("write");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
            // Root (common in CI containers) ignores unix perm bits entirely —
            // skip rather than false-fail on a permission model that can't
            // reproduce the unreadable case at all.
            let is_root = std::fs::read_to_string(&path).is_ok();
            if !is_root {
                let err = RoutingConfigProvider::new(home.to_path_buf())
                    .get_checked()
                    .expect_err("unreadable file must be Err, not defaults");
                assert!(matches!(err, RoutingConfigError::Unreadable { .. }));
            }
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644));
        });
    }

    #[test]
    fn load_valid_config_succeeds() {
        with_test_tachi_home(|home| {
            std::fs::write(
                home.join("routing.json"),
                br#"{"domain_routes": [{"project": "hapi", "domains": ["equity_trading"]}]}"#,
            )
            .expect("write");
            let config = RoutingConfigProvider::new(home.to_path_buf())
                .get_checked()
                .expect("valid JSON must load");
            assert_eq!(config.domain_routes.len(), 1);
            assert_eq!(config.domain_routes[0].project, "hapi");
        });
    }

    // ── #1041 B4: shared read/write cache consistency ───────────────────────
    //
    // These exercise `cached_or_reload_with` directly against a local
    // `OnceLock`. The production surface is a `RoutingConfigProvider` bound
    // to one server home; its two-home outer-wrapper regression lives beside
    // `apply_write_affinity`, where it can prove the actual server wiring.

    #[test]
    fn error_is_never_cached_and_retries_next_call() {
        let cache: OnceLock<Arc<RoutingConfig>> = OnceLock::new();
        let bad = || {
            Err(RoutingConfigError::Invalid {
                path: PathBuf::from("/fake/routing.json"),
                detail: "still broken".to_string(),
            })
        };
        assert!(cached_or_reload_with(&cache, bad).is_err());
        assert!(
            cache.get().is_none(),
            "a failed load must not be cached — the next call must retry"
        );
        assert!(
            cached_or_reload_with(&cache, bad).is_err(),
            "still broken -> still an error on the very next call"
        );
    }

    /// #1041 B4 core regression: a bad file, then a fix, must be visible to
    /// BOTH a `get()`-shaped caller (never errors, falls back to defaults
    /// while broken) and a `get_checked()`-shaped caller (surfaces the
    /// error while broken) — and once fixed, both must see the IDENTICAL
    /// repaired config, with no restart, because they share one cache.
    #[test]
    fn bad_file_then_fixed_file_is_visible_to_both_read_and_write_without_restart() {
        let cache: OnceLock<Arc<RoutingConfig>> = OnceLock::new();
        let bad = || {
            Err(RoutingConfigError::Invalid {
                path: PathBuf::from("/fake/routing.json"),
                detail: "broken".to_string(),
            })
        };
        let fixed = || {
            Ok(RoutingConfig {
                domain_routes: vec![DomainRoute {
                    project: "hapi".to_string(),
                    domains: vec!["equity_trading".to_string()],
                }],
                ..RoutingConfig::default()
            })
        };

        // While broken: the write-side shape (get_checked) sees the error...
        assert!(cached_or_reload_with(&cache, bad).is_err());
        // ...and the read-side shape falls back to defaults, exactly like a
        // provider's `get()` call.
        let read_during_break = cached_or_reload_with(&cache, bad)
            .unwrap_or_else(|_| Arc::new(RoutingConfig::default()));
        assert!(read_during_break.domain_routes.is_empty());

        // File gets fixed. The next call from EITHER side reloads and caches
        // the fix — simulate the write-side calling first.
        let write_after_fix = cached_or_reload_with(&cache, fixed).expect("fixed file must load");
        assert_eq!(write_after_fix.domain_routes.len(), 1);
        assert_eq!(write_after_fix.domain_routes[0].project, "hapi");

        // The read-side, calling AFTER, must see the SAME cached fix — not
        // re-read (this closure would panic if called: `unreachable!()`),
        // proving it came from the shared cache, not a fresh load.
        let read_after_fix = cached_or_reload_with(&cache, || {
            unreachable!("cache must already be populated by the write-side's successful load")
        })
        .expect("shared cache must already hold the fixed config");
        assert_eq!(read_after_fix.domain_routes.len(), 1);
        assert_eq!(read_after_fix.domain_routes[0].project, "hapi");
        assert!(
            Arc::ptr_eq(&write_after_fix, &read_after_fix),
            "read and write must observe the literal same cached Arc, not \
             two independently-loaded copies"
        );
    }

    #[test]
    fn provider_retries_after_repair_without_reconstruction() {
        with_test_tachi_home(|home| {
            let path = home.join("routing.json");
            std::fs::write(&path, b"{ broken").expect("write broken config");
            let provider = RoutingConfigProvider::new(home.to_path_buf());

            assert!(matches!(
                provider.get_checked(),
                Err(RoutingConfigError::Invalid { .. })
            ));
            assert!(
                provider.get().domain_routes.is_empty(),
                "reads use only an ephemeral default while the file is broken"
            );

            std::fs::write(
                &path,
                br#"{"domain_routes": [{"project": "repaired", "domains": ["engineering"]}]}"#,
            )
            .expect("repair config");

            let repaired = provider
                .get_checked()
                .expect("the next write must reload the repaired file");
            assert_eq!(repaired.domain_routes[0].project, "repaired");
            assert!(Arc::ptr_eq(&repaired, &provider.get(),));
        });
    }
}
