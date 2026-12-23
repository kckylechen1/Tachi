//! `save_memory` response contract (tachi#1435 slice 3 / #2059).
//!
//! A bare-text `save_memory` call returns lexical visibility immediately: the
//! FTS/keyword index a plain `search_memory` reads is populated synchronously
//! by the same upsert the receipt reports as `"saved"`, and (when the recall
//! cache is enabled) the write-side invalidation in `handler::handle_save_memory`
//! has already run before this response is built, so a cached search result
//! cannot mask the row that was just written. Semantic (vector-similarity)
//! visibility trails behind until embedding enrichment finishes — poll
//! `get_memory` on the returned `confirm.id` (scoped by `confirm.project` when
//! present) until its `enrichment.embedding_pending` (mirrored here as
//! `visibility.semantic == "immediate"`) reads false. Any caller re-querying
//! this entry must target the same `read_target.scope`/`read_target.project`
//! this receipt reports, not the scope it originally requested — write-affinity
//! routing may have placed the row somewhere else.

use crate::{DbScope, MemoryServer};
use memcore::MemoryEntry;
use serde_json::json;

pub(in crate::memory_search_ops::save_memory) struct SaveStoreTarget {
    pub scope: &'static str,
    pub project: Option<String>,
    pub db_path: Option<String>,
}

impl SaveStoreTarget {
    /// `opened` is the database file the save actually opened; every persist
    /// reports it. The project is the one name the catalog lists that store
    /// under, however the save addressed it: a session bound through an older
    /// alias has that alias injected here. An unlisted store keeps the name it
    /// was addressed by, and only while that name still opens it, so
    /// `read_target` and `confirm` never send the caller to another library.
    pub fn resolve(
        server: &MemoryServer,
        target_db: DbScope,
        named_project: Option<&str>,
        opened: Option<&std::path::Path>,
    ) -> Self {
        let canonical_display = |raw: std::path::PathBuf| {
            std::fs::canonicalize(&raw)
                .unwrap_or(raw)
                .display()
                .to_string()
        };
        // The store that was written: the one the persist opened, else
        // wherever this target leads.
        let written =
            opened
                .map(std::path::Path::to_path_buf)
                .or_else(|| match (target_db, named_project) {
                    (DbScope::Global, _) => Some(server.global_db_path_buf()),
                    (DbScope::Project, Some(name)) => {
                        server.resolve_server_named_project_db_path(name).ok()
                    }
                    (DbScope::Project, None) => server.project_db_path_buf(),
                });
        let home = server.tachi_home_dir();
        let opens = |name: &String| {
            written.as_deref().is_some_and(|written| {
                crate::memory_search_ops::named_project_opens(name, written, &home)
            })
        };
        let project = match (target_db, named_project) {
            (DbScope::Global, _) => None,
            (DbScope::Project, addressed) => written
                .as_deref()
                .and_then(|db| crate::memory_search_ops::project_name_of_store(db, &home))
                .or_else(|| {
                    addressed
                        .map(str::to_string)
                        .or_else(|| server.session_project())
                        .filter(opens)
                }),
        };
        Self {
            scope: target_db.as_str(),
            project,
            db_path: written.map(canonical_display),
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        let mut store = serde_json::Map::new();
        store.insert("scope".into(), json!(self.scope));
        if let Some(project) = &self.project {
            store.insert("project".into(), json!(project));
        }
        if let Some(db_path) = &self.db_path {
            store.insert("db_path".into(), json!(db_path));
        }
        serde_json::Value::Object(store)
    }
}

pub(in crate::memory_search_ops::save_memory) fn build_save_response(
    server: &MemoryServer,
    entry: &MemoryEntry,
    timestamp: &str,
    target_db: DbScope,
    named_project: Option<&str>,
    opened: Option<&std::path::Path>,
    enrichment_enqueued: bool,
    needs_embedding: bool,
    needs_summary: bool,
    warning: Option<String>,
    gate_warnings: Option<serde_json::Value>,
    secret_redactions: usize,
    requested_scope: &str,
    scope_warning: Option<String>,
    recall_fence: &str,
) -> serde_json::Map<String, serde_json::Value> {
    let store_target = SaveStoreTarget::resolve(server, target_db, named_project, opened);
    let mut response = serde_json::Map::new();
    response.insert("id".into(), json!(entry.id.clone()));
    response.insert("path".into(), json!(entry.path.clone()));
    response.insert("timestamp".into(), json!(timestamp));
    response.insert("db".into(), json!(target_db.as_str()));
    response.insert("store".into(), store_target.to_json());
    response.insert("status".into(), json!("saved"));
    // #1435 slice 3 / #2059: the save-visibility contract. `lexical` is
    // always "immediate" — the FTS/keyword index a plain-text `search_memory`
    // call reads is populated synchronously by the same upsert that just
    // committed. `semantic` mirrors the existing `embedding_pending` signal
    // below: embedding enrichment runs async, so vector-similarity recall
    // only catches up once that finishes.
    let embedding_pending = needs_embedding && entry.vector.is_none();
    response.insert(
        "visibility".into(),
        json!({
            "lexical": "immediate",
            "semantic": if embedding_pending { "pending" } else { "immediate" },
        }),
    );
    // `read_target`: exactly where this entry landed, so a caller doesn't
    // have to reverse-engineer write-affinity routing to know which
    // scope/project a follow-up search or `get_memory` must target.
    let mut read_target = serde_json::Map::new();
    read_target.insert("scope".into(), json!(target_db.as_str()));
    if let Some(project) = store_target.project.as_deref() {
        read_target.insert("project".into(), json!(project));
    }
    response.insert("read_target".into(), serde_json::Value::Object(read_target));
    // `recall_fence`: whether the recall-cache write-side invalidation that
    // just ran (see `handler::handle_save_memory`) actually cleared any stale
    // cached search result that could otherwise mask this save. "disabled"
    // when the recall cache itself is off (nothing to clear); "unconfirmed"
    // is a loud degrade, never a silent one, when the DELETE failed after the
    // save had already committed.
    response.insert("recall_fence".into(), json!(recall_fence));
    // `confirm`: a ready-made pointer at the one endpoint that authoritatively
    // answers "is this row visible yet" — reuses `get_memory` rather than
    // minting a new one.
    let mut confirm = serde_json::Map::new();
    confirm.insert("tool".into(), json!("get_memory"));
    confirm.insert("id".into(), json!(entry.id.clone()));
    if let Some(project) = store_target.project.as_deref() {
        confirm.insert("project".into(), json!(project));
    }
    response.insert("confirm".into(), serde_json::Value::Object(confirm));
    let mut enrichment = serde_json::Map::new();
    enrichment.insert("queued".into(), json!(enrichment_enqueued));
    enrichment.insert(
        "embedding_pending".into(),
        json!(needs_embedding && entry.vector.is_none()),
    );
    enrichment.insert(
        "summary_pending".into(),
        json!(needs_summary && entry.summary.is_empty()),
    );
    // Outside the embedding-only policy, extraction is owed unless the caller supplied BOTH
    // `keywords` and `entities` (supplying only one still triggers it; caller
    // values are kept and extraction only fills what is empty). `false`
    // therefore means the extract lane was skipped for this row (#2241).
    enrichment.insert(
        "metadata_pending".into(),
        json!(crate::enrichment::needs_metadata_enrichment(entry)),
    );
    // Write-side keyword enrichment status (#921). Only surface when the
    // feature flag is on so flag-off remains zero behavior change.
    if crate::enrichment::write_keyword_enrichment_enabled() {
        let keywords_status = entry
            .metadata
            .get("enrichment")
            .and_then(|value| value.get("keywords_status"))
            .and_then(|value| value.as_str())
            .unwrap_or(
                if enrichment_enqueued && crate::enrichment::needs_keyword_enrichment(entry) {
                    "pending"
                } else {
                    "skipped"
                },
            );
        enrichment.insert("keywords_status".into(), json!(keywords_status));
        enrichment.insert(
            "keywords_pending".into(),
            json!(keywords_status == "pending"),
        );
    }
    response.insert("enrichment".into(), json!(enrichment));
    if let Some(warning) = warning {
        response.insert("warning".into(), json!(warning));
    }
    // #925: loud, dedicated fallback signal — only present when the
    // effective scope differs from what was requested (e.g. `scope=project`
    // silently downgraded to global on a single-DB daemon). Absent entirely
    // when the requested scope was honored, so callers can treat presence
    // of `scope_warning` as the mismatch signal.
    if let Some(scope_warning) = scope_warning {
        response.insert("scope".into(), json!(requested_scope));
        response.insert("scope_warning".into(), json!(scope_warning));
    }
    if let Some(violations) = gate_warnings {
        response.insert("capture_gate_warnings".into(), violations);
    }
    if secret_redactions > 0 {
        response.insert("secret_redactions".into(), json!(secret_redactions));
        response.insert(
            "secret_redaction_warning".into(),
            json!("Potential secrets were redacted before persistence."),
        );
    }
    response
}

/// Name the detector class behind each redacted span (`secret_redaction_categories`:
/// category -> span count). Additive to `secret_redactions`; the category is the
/// pattern class that fired (e.g. `labeled_credential` for `token: <value>`),
/// never the matched text. No-op when nothing was redacted.
pub(in crate::memory_search_ops::save_memory) fn insert_secret_redaction_categories(
    response: &mut serde_json::Map<String, serde_json::Value>,
    categories: &crate::memory_search_ops::text_scrub::SecretRedactionCategories,
) {
    if categories.is_empty() {
        return;
    }
    response.insert("secret_redaction_categories".into(), json!(categories));
}

pub(in crate::memory_search_ops::save_memory) fn build_duplicate_save_response(
    server: &MemoryServer,
    existing_id: &str,
    path: &str,
    target_db: DbScope,
    named_project: Option<&str>,
    opened: Option<&std::path::Path>,
) -> serde_json::Map<String, serde_json::Value> {
    let store_target = SaveStoreTarget::resolve(server, target_db, named_project, opened);
    let mut response = serde_json::Map::new();
    response.insert("saved".into(), json!(false));
    response.insert("status".into(), json!("duplicate"));
    response.insert("id".into(), json!(existing_id));
    response.insert("path".into(), json!(path));
    response.insert("db".into(), json!(target_db.as_str()));
    response.insert("store".into(), store_target.to_json());
    // Use the resolved post-affinity target for both duplicate return paths.
    let mut read_target = json!({ "scope": target_db.as_str() });
    let mut confirm = json!({ "tool": "get_memory", "id": existing_id });
    if let Some(project) = store_target.project.as_deref() {
        read_target["project"] = json!(project);
        confirm["project"] = json!(project);
    }
    response.insert("read_target".into(), read_target);
    response.insert("confirm".into(), confirm);
    // #1041 F6: this used to say "Pass force=true to write anyway", which
    // stopped being true once S3 decoupled dedup from the noise/capture-gate
    // bypass — `force` skips content-quality gates only, never this
    // path+text identity check. The only way to force a second, distinct
    // row is a caller-supplied `id` (the dedup check only runs when `id` is
    // absent in the first place).
    response.insert(
        "hint".into(),
        json!(
            "Identical text already saved at this path. force=true does NOT bypass this — pass your own explicit id= to create a second, distinct row anyway."
        ),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn canonical(path: &std::path::Path) -> String {
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .display()
            .to_string()
    }

    fn entry(path: &std::path::Path, name: &str) -> crate::manifest::DbEntry {
        crate::manifest::DbEntry {
            path: path.display().to_string(),
            role: crate::manifest::DbRole::Project,
            owner: "test".to_string(),
            schema_kind: "tachi".to_string(),
            vec_enabled: true,
            allow_write: true,
            last_doctor_at: String::new(),
            last_classification: String::new(),
            scope_hint: format!("project:{name}"),
            notes: String::new(),
            aliases: Vec::new(),
        }
    }

    /// The receipt describes the store that was written. A name derived from
    /// that store's directory is offered only while it opens that store, not
    /// a different one registered under the same name.
    #[test]
    fn store_target_never_names_a_database_the_write_did_not_reach() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        let global = temp.path().join("global").join(memcore::MEMORY_DB_FILENAME);
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();
        drop(memcore::MemoryStore::open(global.to_str().unwrap()).unwrap());
        let written = crate::tests::create_named_project_db(&home, "widget");
        let server =
            MemoryServer::new_with_home_for_test(global, Some(written.clone()), home.clone())
                .unwrap();
        let other = crate::tests::create_named_project_db(&home, "vault-33333333");

        let target = SaveStoreTarget::resolve(&server, DbScope::Project, None, None);
        assert_eq!(target.project.as_deref(), Some("widget"));
        assert_eq!(
            target.db_path.as_deref(),
            Some(canonical(&written).as_str())
        );

        let manifest_path = home.join("manifest.json");
        let mut manifest = crate::manifest::Manifest::load_or_empty(&manifest_path);
        manifest.dbs.push(entry(&other, "widget"));
        manifest.save(&manifest_path).unwrap();
        let target = SaveStoreTarget::resolve(&server, DbScope::Project, None, None);
        assert_eq!(
            target.project, None,
            "a name that opens another library is withheld"
        );
        assert_eq!(
            target.db_path.as_deref(),
            Some(canonical(&written).as_str())
        );
        assert!(target.to_json().get("project").is_none());

        let named = SaveStoreTarget::resolve(&server, DbScope::Project, Some("widget"), None);
        assert_eq!(named.project.as_deref(), Some("widget"));
        assert_eq!(named.db_path.as_deref(), Some(canonical(&other).as_str()));
    }

    /// SQLite reports an absolute physical path. The store keeps the name of
    /// its directory under a relative home, and when that directory is a link.
    #[cfg(unix)]
    #[test]
    fn implicit_receipt_keeps_the_directory_name_of_the_opened_store() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().expect("tempdir");
        let _cwd = crate::test_support::CwdRestore::set(temp.path());
        let home = std::path::PathBuf::from("state");
        let global = home.join("global").join(memcore::MEMORY_DB_FILENAME);
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();
        let widget = crate::tests::create_named_project_db(&home, "widget");
        let physical = temp.path().join("elsewhere");
        std::fs::create_dir_all(&physical).unwrap();
        drop(
            memcore::MemoryStore::open(
                physical.join(memcore::MEMORY_DB_FILENAME).to_str().unwrap(),
            )
            .unwrap(),
        );
        let link = home.join("projects").join("linked");
        std::os::unix::fs::symlink(&physical, &link).unwrap();
        let linked = link.join(memcore::MEMORY_DB_FILENAME);

        for (bound, name) in [
            (widget.clone(), "widget"),
            // The store is configured absolutely, the home is not.
            (std::fs::canonicalize(&widget).unwrap(), "widget"),
            (linked, "linked"),
            // Both at once: only the directory's place under home names it.
            (
                std::path::absolute(&link)
                    .unwrap()
                    .join(memcore::MEMORY_DB_FILENAME),
                "linked",
            ),
        ] {
            let server = MemoryServer::new_with_home_for_test(
                global.clone(),
                Some(bound.clone()),
                home.clone(),
            )
            .unwrap();
            let opened = std::fs::canonicalize(&bound).unwrap();
            let target = SaveStoreTarget::resolve(&server, DbScope::Project, None, Some(&opened));
            assert_eq!(target.project.as_deref(), Some(name), "{}", bound.display());
        }
    }

    /// A session may stay bound through a store's older directory name, which
    /// is then injected into its saves. The receipt still uses the name the
    /// briefing catalog lists.
    #[test]
    fn receipt_and_catalog_agree_when_the_save_used_an_alias() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        let global = temp.path().join("global").join(memcore::MEMORY_DB_FILENAME);
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();
        drop(memcore::MemoryStore::open(global.to_str().unwrap()).unwrap());
        let db = crate::tests::create_named_project_db(&home, "legacy");
        let manifest_path = home.join("manifest.json");
        let mut manifest = crate::manifest::Manifest::load_or_empty(&manifest_path);
        manifest.dbs.push(entry(&db, "ledger"));
        manifest.save(&manifest_path).unwrap();
        let server = MemoryServer::new_with_home_for_test(global, None, home.clone()).unwrap();
        assert!(crate::memory_search_ops::named_project_opens(
            "legacy", &db, &home
        ));

        let target = SaveStoreTarget::resolve(&server, DbScope::Project, Some("legacy"), Some(&db));

        assert_eq!(target.project.as_deref(), Some("ledger"));
        assert_eq!(
            crate::memory_search_ops::inspect_named_projects_in_home(&home).available_projects,
            vec!["ledger"]
        );
    }

    /// A named save reports the store its persist opened. Re-pointing the
    /// name between the write and the receipt changes neither that path nor
    /// the rule that a name opening another library is withheld: the receipt
    /// falls back to the name that opens the written one.
    #[test]
    fn named_receipt_keeps_the_store_the_persist_opened() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        let global = temp.path().join("global").join(memcore::MEMORY_DB_FILENAME);
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();
        drop(memcore::MemoryStore::open(global.to_str().unwrap()).unwrap());
        let written = crate::tests::create_named_project_db(&home, "first");
        let other = crate::tests::create_named_project_db(&home, "second");
        let server =
            MemoryServer::new_with_home_for_test(global, Some(written.clone()), home.clone())
                .unwrap();
        let manifest_path = home.join("manifest.json");
        let mut manifest = crate::manifest::Manifest::load_or_empty(&manifest_path);
        manifest.dbs.push(entry(&written, "ledger"));
        manifest.save(&manifest_path).unwrap();

        let target =
            SaveStoreTarget::resolve(&server, DbScope::Project, Some("ledger"), Some(&written));
        assert_eq!(target.project.as_deref(), Some("ledger"));
        assert_eq!(
            target.db_path.as_deref(),
            Some(canonical(&written).as_str())
        );

        let mut manifest = crate::manifest::Manifest::load_or_empty(&manifest_path);
        manifest.dbs.clear();
        manifest.dbs.push(entry(&other, "ledger"));
        manifest.save(&manifest_path).unwrap();
        let target =
            SaveStoreTarget::resolve(&server, DbScope::Project, Some("ledger"), Some(&written));
        assert_eq!(
            target.project.as_deref(),
            Some("first"),
            "the used name now opens another library"
        );
        assert_eq!(
            target.db_path.as_deref(),
            Some(canonical(&written).as_str()),
            "the receipt still names the store that was written"
        );
    }
}
