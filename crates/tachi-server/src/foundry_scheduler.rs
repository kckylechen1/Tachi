//! Multi-DB foundry scheduler (PR-4 reduced scope).
//!
//! ### What this owns
//! The scheduler is a single tokio task spawned by the daemon at startup that
//! periodically rescans `~/.tachi/manifest.json` and, for every DB it lists,
//! runs a per-DB **safety-net poll** every [`POLL_INTERVAL`]. Each poll first
//! probes the DB read-only ([`memcore::probe_pending_foundry_jobs`]); only
//! when that finds work (a pending row this worker has not sent recently, or
//! a due retry) does it take the full open and call
//! [`memcore::load_pending_foundry_jobs_batch`] to find queued or stale `running`
//! jobs, and (for DBs the existing
//! single-process foundry worker can route to) re-injects them into the
//! shared `foundry_tx` mpsc channel for execution. For DBs the existing
//! worker does **not** know how to route to (agents/, hub/, vault/, anything
//! outside global + project + named-projects), jobs are treated as orphans
//! and logged with structured `tracing` warnings.
//!
//! ### What this does NOT own
//! - Job execution: the existing `run_foundry_maintenance_worker` in
//!   `foundry_runtime_ops::maintenance` keeps that role unchanged.
//! - Channel-driven low-latency enrichment: the existing 500 ms enrichment
//!   batcher → foundry_tx fast path is untouched. Sub-millisecond enqueue
//!   latency is preserved for in-process writes.
//! - Daemon singleton enforcement: that lives in [`crate::daemon_lock`].
//!
//! ### Cadences (per-design, see PR-4 spec)
//! - Manifest re-read: [`MANIFEST_REFRESH_INTERVAL`] (60 s).
//! - Per-DB safety-net poll: [`POLL_INTERVAL`] (30 s).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::{interval, Instant, MissedTickBehavior};

use memcore::{
    load_pending_foundry_jobs_batch, probe_pending_foundry_jobs, FoundryPendingProbe, MemoryStore,
    PendingFoundryJobMarker, PersistedFoundryJob,
};
use tachi_foundry::FoundryRoute as Route;

use crate::foundry_runtime_ops::FoundryMaintenanceItem;
use crate::manifest::DbRole;
use crate::path_utils::CheckedDb;
use crate::server_methods::{BackgroundBinding, BackgroundRound};
use crate::DbScope;

mod routing;
mod scheduler;
mod types;
mod worker;

use routing::{classify_route_in_home, manifest_label_for, path_hash};
pub use scheduler::FoundryScheduler;
use types::{WorkerHandle, WorkerTarget};
pub use types::{MANIFEST_REFRESH_INTERVAL, POLL_INTERVAL};
use worker::run_db_worker;

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn entry(role: DbRole, scope_hint: &str) -> crate::manifest::DbEntry {
        crate::manifest::DbEntry {
            path: "/tmp/sched-test/memory.db".to_string(),
            role,
            owner: "test".to_string(),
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

    fn classify_fixture(
        entry: crate::manifest::DbEntry,
        target: &str,
        own: Option<DbScope>,
    ) -> Route {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join(target);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute_batch("CREATE TABLE fixture(id INTEGER)")
            .unwrap();
        let round = BackgroundRound::load(&home.path().join("manifest.json")).unwrap();
        let mut binding = round.configured(&db).unwrap();
        let own_binding = binding.clone();
        classify_route_in_home(
            &entry,
            &mut binding,
            (own == Some(DbScope::Global)).then_some(&own_binding),
            (own == Some(DbScope::Project)).then_some(&own_binding),
            &round,
        )
        .unwrap()
    }

    #[test]
    fn classify_route_routes_own_global() {
        assert!(matches!(
            classify_fixture(
                entry(DbRole::Global, "global"),
                "global.db",
                Some(DbScope::Global)
            ),
            Route::Global
        ));
    }

    #[test]
    fn classify_route_routes_own_project() {
        assert!(matches!(
            classify_fixture(
                entry(DbRole::Project, "project"),
                "project.db",
                Some(DbScope::Project)
            ),
            Route::Project
        ));
    }

    #[test]
    fn classify_route_recognizes_named_project() {
        let db = format!("projects/sigil/{}", memcore::LEGACY_MEMORY_DB_FILENAME);
        assert!(
            matches!(classify_fixture(entry(DbRole::Project,""),&db,None), Route::NamedProject(n) if n == "sigil")
        );
    }

    #[cfg(unix)]
    #[test]
    fn classify_route_recognizes_plan_c_symlink_target() {
        let tmp = tempfile::tempdir().unwrap();
        let tachi_home = tmp.path().join("home");
        let repo = tmp.path().join("Quant Analyzer");
        let local_db = repo.join(".sigil").join(memcore::MEMORY_DB_FILENAME);
        std::fs::create_dir_all(local_db.parent().unwrap()).unwrap();
        drop(MemoryStore::open(local_db.to_str().unwrap()).unwrap());
        crate::path_utils::ensure_plan_c_symlink_in_home(&local_db, &repo, &tachi_home);
        let manifest_path = tachi_home.join("manifest.json");
        let mut record = entry(DbRole::Project, "project:Quant_Analyzer");
        record.path = local_db.display().to_string();
        let mut manifest = crate::manifest::Manifest::empty();
        manifest.dbs.push(record.clone());
        manifest.save(&manifest_path).unwrap();
        let round = BackgroundRound::load(&manifest_path).unwrap();
        let mut binding = round.manifest(&record).unwrap();
        let route = classify_route_in_home(&record, &mut binding, None, None, &round).unwrap();
        let expected = crate::path_utils::plan_c_dir_name_from_root(&repo).expect("name");
        assert!(expected.starts_with("Quant_Analyzer-"), "{expected}");
        match route {
            Route::NamedProject(n) => assert_eq!(n, expected),
            other => panic!("expected NamedProject({expected}), got {other:?}"),
        }
    }

    #[test]
    fn classify_route_path_for_agent_db() {
        assert!(matches!(
            classify_fixture(entry(DbRole::Agent, "agent"), "agent/library.db", None),
            Route::Path
        ));
    }

    #[test]
    fn classify_route_orphan_default_reason_when_no_hint() {
        let mut entry = entry(DbRole::Unknown, "");
        entry.allow_write = false;
        assert!(
            matches!(classify_fixture(entry,"unscoped.db",None), Route::Orphan(reason) if reason == "unscoped")
        );
    }

    #[test]
    fn manifest_label_prefers_scope_hint() {
        let p = PathBuf::from("/x/y/z.db");
        assert_eq!(manifest_label_for(&p, "global"), "global");
    }

    #[test]
    fn manifest_label_falls_back_to_parent_filename() {
        let p = PathBuf::from("/x/agents/main/memory.db");
        assert_eq!(manifest_label_for(&p, ""), "main/memory.db");
    }

    #[test]
    fn named_project_extracted_from_canonical_layout() {
        let tachi_home = Path::new("/tmp/sched-tachi-home");
        let p = tachi_home.join("projects/myproj/memory.db");
        assert_eq!(
            crate::path_utils::named_project_from_path_in_home(&p, tachi_home).as_deref(),
            Some("myproj")
        );
    }

    #[test]
    fn named_project_rejects_non_canonical_layout() {
        let p = PathBuf::from("/x/y/notprojects/foo/memory.db");
        assert!(crate::path_utils::named_project_from_path_in_home(
            &p,
            Path::new("/tmp/sched-tachi-home")
        )
        .is_none());
    }

    #[test]
    fn named_project_rejects_external_projects_dir() {
        let p = PathBuf::from("/home/u/work/data/tachi/projects/hyperion/memory.db");
        assert!(crate::path_utils::named_project_from_path_in_home(
            &p,
            Path::new("/tmp/sched-tachi-home")
        )
        .is_none());
    }
}
