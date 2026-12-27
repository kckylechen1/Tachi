use crate::DbScope;
use memcore::MemoryEntry;
use serde_json::{json, Value};
use std::collections::{hash_map::Entry, HashMap};

pub(crate) trait ScopedSearchRow {
    fn result(&self) -> &memcore::SearchResult;
    fn result_mut(&mut self) -> &mut memcore::SearchResult;
    fn scope(&self) -> DbScope;
}

impl ScopedSearchRow for (memcore::SearchResult, DbScope) {
    fn result(&self) -> &memcore::SearchResult {
        &self.0
    }

    fn result_mut(&mut self) -> &mut memcore::SearchResult {
        &mut self.0
    }

    fn scope(&self) -> DbScope {
        self.1
    }
}

impl ScopedSearchRow for (memcore::SearchResult, DbScope, usize) {
    fn result(&self) -> &memcore::SearchResult {
        &self.0
    }

    fn result_mut(&mut self) -> &mut memcore::SearchResult {
        &mut self.0
    }

    fn scope(&self) -> DbScope {
        self.1
    }
}

pub(crate) fn normalize_search_relevance<R: ScopedSearchRow>(results: &mut [R]) {
    let max_score = results
        .iter()
        .map(|row| row.result().score.final_score)
        .filter(|score: &f64| score.is_finite() && *score > 0.0)
        .fold(0.0_f64, f64::max);
    if max_score <= f64::EPSILON {
        return;
    }
    for row in results.iter_mut() {
        let result = row.result_mut();
        result.score.final_score = (result.score.final_score / max_score).clamp(0.0, 1.0);
    }
}

pub(crate) fn dedup_search_results<R: ScopedSearchRow>(
    mut results: Vec<R>,
    top_k: usize,
) -> Vec<R> {
    // Preserve the caller's tie-breaks, including each winner's own input position.
    let mut by_subject: HashMap<String, usize> = HashMap::new();
    let mut keep = vec![true; results.len()];

    for (index, row) in results.iter().enumerate() {
        let result = row.result();
        let Some(key) = dedup_subject_key(&result.entry) else {
            continue;
        };
        match by_subject.entry(key) {
            Entry::Vacant(slot) => {
                slot.insert(index);
            }
            Entry::Occupied(mut slot) => {
                let current = *slot.get();
                if should_replace_dedup_result(result, results[current].result()) {
                    keep[current] = false;
                    slot.insert(index);
                } else {
                    keep[index] = false;
                }
            }
        }
    }

    let mut keep = keep.into_iter();
    results.retain(|_| keep.next().expect("one flag per search result"));
    results.sort_by(|a, b| {
        b.result()
            .score
            .final_score
            .partial_cmp(&a.result().score.final_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    results.truncate(top_k.saturating_mul(3).max(top_k).max(1));
    results
}

pub(crate) fn should_replace_dedup_result(
    candidate: &memcore::SearchResult,
    current: &memcore::SearchResult,
) -> bool {
    (!candidate.graph_injected)
        .cmp(&(!current.graph_injected))
        .then_with(|| canonical_rank(&candidate.entry).cmp(&canonical_rank(&current.entry)))
        .then_with(|| candidate.entry.timestamp.cmp(&current.entry.timestamp))
        .then_with(|| {
            candidate
                .score
                .final_score
                .partial_cmp(&current.score.final_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .is_gt()
}

pub(crate) fn canonical_rank(entry: &MemoryEntry) -> u8 {
    if entry.source.eq_ignore_ascii_case("foundry_distill") {
        return 2;
    }
    if entry
        .metadata
        .get("wiki")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || entry.domain.as_deref() == Some("wiki")
        || entry.category.eq_ignore_ascii_case("wiki")
    {
        4
    } else if entry.is_guide() {
        3
    } else {
        1
    }
}

pub(crate) fn dedup_subject_key(entry: &MemoryEntry) -> Option<String> {
    let path = entry.path.trim();
    if path == "/wiki/_log" {
        return Some("wiki-log".to_string());
    }
    if path.starts_with("/wiki/") {
        return Some(format!("wiki:path:{}", path));
    }
    let topic = entry.topic.trim().to_ascii_lowercase();
    if !topic.is_empty()
        && (entry.source.eq_ignore_ascii_case("foundry_distill") || entry.is_guide())
    {
        return Some(format!(
            "distill:{topic}:{}:{}",
            path,
            entry.entities.join("|")
        ));
    }
    None
}

pub(crate) fn search_score(row: &serde_json::Value) -> f64 {
    row.get("score")
        .and_then(|score| score.get("final"))
        .and_then(serde_json::Value::as_f64)
        .or_else(|| row.get("relevance").and_then(serde_json::Value::as_f64))
        .unwrap_or(0.0)
}

pub(crate) fn apply_guide_context_boosts<R: ScopedSearchRow>(
    results: &mut [R],
    file_context: Option<&str>,
    error_context: Option<&str>,
) {
    if file_context.is_none() && error_context.is_none() {
        return;
    }
    for row in results.iter_mut() {
        let result = row.result_mut();
        let boost = guide_context_boost(&result.entry, file_context, error_context);
        if boost > 0.0 {
            result.score.final_score = (result.score.final_score + boost).min(1.0);
        }
    }
}

pub(crate) fn guide_context_boost(
    entry: &MemoryEntry,
    file_context: Option<&str>,
    error_context: Option<&str>,
) -> f64 {
    if !entry.is_guide() {
        return 0.0;
    }
    let mut boost = 0.0;
    if let Some(context) = file_context {
        if context_matches_patterns(context, &entry.file_patterns()) {
            boost += 0.25;
        }
    }
    if let Some(context) = error_context {
        if context_matches_patterns(context, &entry.error_patterns()) {
            boost += 0.35;
        }
    }
    boost
}

pub(crate) fn context_matches_patterns(context: &str, patterns: &[String]) -> bool {
    let context = context.trim().to_ascii_lowercase();
    if context.is_empty() {
        return false;
    }
    patterns
        .iter()
        .map(|pattern| pattern.trim().to_ascii_lowercase())
        .filter(|pattern| !pattern.is_empty())
        .any(|pattern| pattern_matches_context(&pattern, &context))
}

pub(crate) fn pattern_matches_context(pattern: &str, context: &str) -> bool {
    if pattern.contains('*') {
        let mut cursor = 0usize;
        for segment in pattern.split('*').filter(|segment| !segment.is_empty()) {
            let Some(pos) = context[cursor..].find(segment) else {
                return false;
            };
            cursor += pos + segment.len();
        }
        true
    } else {
        context.contains(pattern) || pattern.contains(context)
    }
}

/// Rescale ranked rows for presentation. `score.final` is the fused rank score
/// divided by the best rank score in *this result set*, so the top hit is
/// always `1.0` regardless of absolute quality;
/// `relevance` is instead the strongest direct evidence (vector/fts/symbolic or
/// rerank) for the row. Order by `score.final`; read `relevance` for "how good
/// is this match in absolute terms".
pub(crate) fn normalize_json_relevance(rows: &mut [serde_json::Value]) {
    let max_rank_score = rows
        .iter()
        .map(search_score)
        .filter(|score| score.is_finite() && *score > 0.0)
        .fold(0.0_f64, f64::max);
    for row in rows.iter_mut() {
        let existing_relevance = row.get("relevance").and_then(serde_json::Value::as_f64);
        let rank_score = search_score(row);
        let score = row.get("score");
        let graph_only = score.is_some_and(|score| {
            ["vector", "fts", "symbolic", "decay"]
                .into_iter()
                .all(|key| {
                    score
                        .get(key)
                        .and_then(serde_json::Value::as_f64)
                        .is_some_and(|value| value.is_finite() && value.abs() <= f64::EPSILON)
                })
        }) && row
            .get("rerank_score")
            .and_then(serde_json::Value::as_f64)
            .is_none_or(|value| !value.is_finite() || value <= 0.0)
            && rank_score.is_finite()
            && rank_score > 0.0;
        let direct_evidence = ["vector", "fts", "symbolic"]
            .into_iter()
            .filter_map(|key| score?.get(key).and_then(serde_json::Value::as_f64))
            .chain(row.get("rerank_score").and_then(serde_json::Value::as_f64))
            .filter(|score| score.is_finite())
            .map(|score| score.clamp(0.0, 1.0))
            .reduce(f64::max);
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        let relevance = if graph_only && max_rank_score > f64::EPSILON {
            Some((rank_score / max_rank_score).clamp(0.0, 1.0))
        } else {
            direct_evidence.or_else(|| existing_relevance.map(|value| value.clamp(0.0, 1.0)))
        };
        if let Some(relevance) = relevance {
            obj.insert("relevance".into(), json!(round_score(relevance)));
        }
        if max_rank_score > f64::EPSILON {
            if let Some(score) = obj
                .get_mut("score")
                .and_then(serde_json::Value::as_object_mut)
            {
                score.insert(
                    "final".into(),
                    json!(round_score((rank_score / max_rank_score).clamp(0.0, 1.0))),
                );
            }
        }
    }
}

pub(crate) fn round_score(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub(crate) struct NamedProjectAmbiguity {
    pub kind: &'static str,
    pub prefix: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_project: Option<String>,
    pub projects: Vec<String>,
    pub db_paths: Vec<String>,
    pub warning: String,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct NamedProjectCatalog {
    pub available_projects: Vec<String>,
    pub ambiguities: Vec<NamedProjectAmbiguity>,
}

/// Strip a Plan C machine-generated hash suffix (`-<8 lowercase hex>` for
/// gen-2/3 FNV-8 or `-<24 lowercase hex>` for gen-4 BLAKE2s) from a project
/// name, returning `(base_prefix, Some(hash_len))` or `(name, None)`. Only
/// used to group names for ambiguity warnings: a hand-named project that
/// happens to end in such a suffix is indistinguishable from a generated one
/// and gets grouped with its prefix peers, which can only yield a spurious
/// warning, never a wrong resolution.
pub(crate) fn strip_plan_c_hash_suffix(name: &str) -> (&str, Option<usize>) {
    if let Some((prefix, suffix)) = name.rsplit_once('-') {
        if !prefix.is_empty()
            && (suffix.len() == 8 || suffix.len() == 24)
            && suffix
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return (prefix, Some(suffix.len()));
        }
    }
    (name, None)
}

/// A store's registered manifest name, when exactly one is registered for it.
/// Two registrations under different names leave no canonical alias.
fn registered_store_name(manifest_names: &std::collections::BTreeSet<String>) -> Option<&str> {
    let mut registered = manifest_names.iter();
    match (registered.next(), registered.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

/// The one name a project store answers to. The catalog
/// (`available_projects`) and the save receipt (`store.project`) both start
/// from the registered manifest name, so a store is never listed under one
/// name and reported under another; then the gen-4 name derived from its
/// repository root; then the most canonical-looking name (gen-4, plain,
/// gen-2/3) in stable order.
///
/// `registered` is the store's settled name: its single registration, and only
/// while that name opens it.
fn choose_canonical_store_project_name(
    names: &std::collections::BTreeSet<String>,
    registered: Option<&str>,
    repo_root: Option<&std::path::Path>,
) -> String {
    if let Some(registered) = registered {
        return registered.to_string();
    }
    if let Some(root) = repo_root {
        if let Some(gen4) = crate::path_utils::plan_c_dir_name_from_root(root) {
            if names.contains(&gen4) {
                return gen4;
            }
        }
    }
    let rank = |name: &str| match strip_plan_c_hash_suffix(name).1 {
        Some(24) => 0u8,
        None => 1u8,
        Some(_) => 2u8,
    };
    names
        .iter()
        .min_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)))
        .cloned()
        .unwrap_or_default()
}

/// Every name known for one project database file.
struct StoreNames {
    names: std::collections::BTreeSet<String>,
    manifest_names: std::collections::BTreeSet<String>,
    repo_root: Option<std::path::PathBuf>,
}

impl StoreNames {
    /// The names a caller can pass to open exactly `db`. The names derived
    /// from its repository count only when no listed name does.
    fn opening(
        &self,
        db: &std::path::Path,
        home: &std::path::Path,
    ) -> std::collections::BTreeSet<String> {
        let opening = |names: &mut dyn Iterator<Item = String>| {
            names
                .filter(|name| named_project_opens(name, db, home))
                .collect::<std::collections::BTreeSet<_>>()
        };
        let listed = opening(&mut self.names.iter().cloned());
        match &self.repo_root {
            Some(root) if listed.is_empty() => {
                opening(&mut crate::path_utils::plan_c_root_derived_names(root).into_iter())
            }
            _ => listed,
        }
    }

    /// The name among `opening` this store is listed and reported under.
    fn canonical(&self, opening: &std::collections::BTreeSet<String>) -> String {
        choose_canonical_store_project_name(
            opening,
            registered_store_name(&self.manifest_names).filter(|name| opening.contains(*name)),
            self.repo_root.as_deref(),
        )
    }
}

/// The project databases under `home` by physical file, with the names their
/// directories and the manifest give them. What a name opens is not decided
/// here; see [`named_project_opens`].
fn project_stores(
    home: &std::path::Path,
) -> std::collections::BTreeMap<std::path::PathBuf, StoreNames> {
    use std::collections::{BTreeMap, BTreeSet};

    let mut raw_candidates: Vec<(String, std::path::PathBuf, bool, bool)> = Vec::new();
    if let Ok(read_dir) = std::fs::read_dir(home.join("projects")) {
        for entry in read_dir.filter_map(Result::ok) {
            if !entry.path().is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.')
                || name.contains("..")
                || !crate::path_utils::is_canonical_project_identity(&name)
            {
                continue;
            }
            let db_candidate = [
                memcore::MEMORY_DB_FILENAME,
                memcore::LEGACY_MEMORY_DB_FILENAME,
            ]
            .into_iter()
            .map(|db_name| entry.path().join(db_name))
            .find(|candidate| candidate.exists());
            if let Some(db_path) = db_candidate {
                let is_symlink = std::fs::symlink_metadata(&db_path)
                    .map(|meta| meta.file_type().is_symlink())
                    .unwrap_or(false);
                raw_candidates.push((name, db_path, false, is_symlink));
            }
        }
    }

    if let Ok(manifest) = crate::manifest::Manifest::load(&home.join("manifest.json")) {
        for entry in manifest.dbs {
            let Some(name) = entry.scope_hint.strip_prefix("project:") else {
                continue;
            };
            if !crate::path_utils::is_canonical_project_identity(name) {
                continue;
            }
            let db_path = std::path::PathBuf::from(&entry.path);
            if db_path.exists() {
                raw_candidates.push((name.to_string(), db_path, true, false));
            }
        }
    }

    let mut by_db: BTreeMap<std::path::PathBuf, StoreNames> = BTreeMap::new();
    for (name, raw_db_path, from_manifest, is_named_symlink) in raw_candidates {
        let Ok(canonical_db) = std::fs::canonicalize(&raw_db_path) else {
            continue;
        };
        let derived_root = crate::path_utils::plan_c_project_root_from_local_db(&canonical_db)
            .or_else(|| {
                if !from_manifest && !is_named_symlink {
                    return None;
                }
                let root = crate::utils::find_git_root_from(&canonical_db)?;
                crate::path_utils::plan_c_root_derived_names(&root)
                    .iter()
                    .any(|candidate| candidate == &name)
                    .then_some(root)
            });
        let group = by_db.entry(canonical_db).or_insert_with(|| StoreNames {
            names: BTreeSet::new(),
            manifest_names: BTreeSet::new(),
            repo_root: None,
        });
        group.names.insert(name.clone());
        if from_manifest {
            group.manifest_names.insert(name);
        }
        if group.repo_root.is_none() {
            group.repo_root = derived_root;
        }
    }
    by_db
}

/// The one name `db` is listed under, if any name opens it. The catalog and
/// the save receipt share this rule, so they cannot disagree.
pub(crate) fn project_name_of_store(
    db: &std::path::Path,
    home: &std::path::Path,
) -> Option<String> {
    let db = std::fs::canonicalize(db).ok()?;
    let store = project_stores(home).remove(&db)?;
    let opening = store.opening(&db, home);
    (!opening.is_empty()).then(|| store.canonical(&opening))
}

pub(crate) fn inspect_named_projects_in_home(home: &std::path::Path) -> NamedProjectCatalog {
    use std::collections::{BTreeMap, BTreeSet};

    struct ResolvedStore {
        canonical_db: std::path::PathBuf,
        canonical_name: String,
        all_names: Vec<String>,
        /// The names a caller can pass to open exactly this store.
        addressable: BTreeSet<String>,
        /// Names derived from its repository that open it too, one for each
        /// prefix its listed names do not have.
        derived: BTreeSet<String>,
        manifest_names: BTreeSet<String>,
        repo_root: Option<std::path::PathBuf>,
        prefix: String,
        /// Its single registered name opens it: its other names are expected
        /// aliases, not a naming ambiguity.
        registered: bool,
    }

    let prefix_key = |name: &str| strip_plan_c_hash_suffix(name).0.to_ascii_lowercase();

    // A name counts for a store only when it opens that store through the
    // resolver; every statement below about what a name opens rests on that.
    let mut stores: Vec<ResolvedStore> = Vec::new();
    for (canonical_db, group) in project_stores(home) {
        let addressable = group.opening(&canonical_db, home);
        let mut prefixes: BTreeSet<String> =
            addressable.iter().map(|name| prefix_key(name)).collect();
        let derived: BTreeSet<String> = group
            .repo_root
            .as_deref()
            .map(crate::path_utils::plan_c_root_derived_names)
            .unwrap_or_default()
            .into_iter()
            .filter(|name| {
                !prefixes.contains(&prefix_key(name))
                    && named_project_opens(name, &canonical_db, home)
                    && prefixes.insert(prefix_key(name))
            })
            .collect();
        let registered = registered_store_name(&group.manifest_names)
            .is_some_and(|name| addressable.contains(name));
        let canonical_name = group.canonical(&addressable);
        let all_names: Vec<String> = group.names.iter().cloned().collect();
        let prefix = strip_plan_c_hash_suffix(if canonical_name.is_empty() {
            all_names.first().map(String::as_str).unwrap_or_default()
        } else {
            &canonical_name
        })
        .0
        .to_string();
        stores.push(ResolvedStore {
            canonical_db,
            canonical_name,
            all_names,
            addressable,
            derived,
            manifest_names: group.manifest_names,
            repo_root: group.repo_root,
            prefix,
            registered,
        });
    }

    let mut available_projects: Vec<String> = stores
        .iter()
        .filter(|store| !store.addressable.is_empty())
        .map(|store| store.canonical_name.clone())
        .collect();
    available_projects.sort();
    available_projects.dedup();

    let mut ambiguities = Vec::new();
    // Each kind states a different fact, so one never stands in for another:
    // the same stores can appear in several warnings.
    let mut name_owners: BTreeMap<&str, Vec<&ResolvedStore>> = BTreeMap::new();
    for store in &stores {
        for name in &store.all_names {
            name_owners.entry(name.as_str()).or_default().push(store);
        }
    }

    // How a caller reaches a store: by its listed name, if any name opens it.
    // The other names that open it follow, so a warning that lists several
    // names also says which store each of them opens.
    let reach = |store: &ResolvedStore| {
        if store.addressable.is_empty() {
            format!("no name opens {}", store.canonical_db.display())
        } else {
            let others: Vec<&str> = store
                .addressable
                .iter()
                .chain(&store.derived)
                .filter(|name| **name != store.canonical_name)
                .map(String::as_str)
                .collect();
            let mut reached = format!(
                "{} ({})",
                store.canonical_name,
                store.canonical_db.display()
            );
            if !others.is_empty() {
                reached.push_str(&format!(", also as {}", others.join(", ")));
            }
            reached
        }
    };
    let reach_advice = |group: &[&ResolvedStore]| {
        if group.iter().all(|store| store.addressable.is_empty()) {
            "none of them can be opened by name".to_string()
        } else {
            format!(
                "reach a store by a name that opens it: {}",
                group
                    .iter()
                    .map(|store| reach(store))
                    .collect::<Vec<_>>()
                    .join("; ")
            )
        }
    };

    // 1. Multiple distinct physical DBs claiming the same repository root.
    let mut by_repo: BTreeMap<std::path::PathBuf, Vec<&ResolvedStore>> = BTreeMap::new();
    for store in &stores {
        if let Some(root) = &store.repo_root {
            by_repo.entry(root.clone()).or_default().push(store);
        }
    }
    for (root, group) in by_repo {
        if group.len() < 2 {
            continue;
        }
        let mut projects = BTreeSet::new();
        let mut db_paths = Vec::new();
        for &store in &group {
            projects.extend(store.all_names.iter().cloned());
            db_paths.push(store.canonical_db.display().to_string());
        }
        let projects_vec: Vec<String> = projects.into_iter().collect();
        let prefix = group[0].prefix.clone();
        let root_str = root.display().to_string();
        // The workspace path yields the repository name, and that name is
        // what is ambiguous here; a store is reached by a name that opens it.
        let advice = reach_advice(&group);
        let warning = format!(
            "ambiguous named projects for repository {root_str}: [{}] belong to {} distinct databases ({}) — the workspace path names the repository, not a store; {advice}",
            projects_vec.join(", "),
            db_paths.len(),
            db_paths.join(", ")
        );
        ambiguities.push(NamedProjectAmbiguity {
            kind: "same_repo_multiple_stores",
            prefix,
            repo_root: Some(root_str),
            canonical_project: None,
            projects: projects_vec,
            db_paths,
            warning,
        });
    }

    // 2. Multiple distinct physical DBs sharing the same base prefix (e.g. gen-2/3 vs gen-4 standalone/moved DBs).
    let mut by_prefix: BTreeMap<String, Vec<&ResolvedStore>> = BTreeMap::new();
    // Every name that opens a store counts, not only the one it is listed
    // under: a store registered as `trading` is still confusable through its
    // directory name, or the name derived from its repository, that opens it
    // too. A name that opens nothing reaches no wrong store and does not count.
    let mut prefix_names: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for store in &stores {
        let mut keys = BTreeSet::new();
        for name in store.addressable.iter().chain(&store.derived) {
            let key = prefix_key(name);
            prefix_names
                .entry(key.clone())
                .or_default()
                .insert(name.clone());
            if keys.insert(key.clone()) {
                by_prefix.entry(key).or_default().push(store);
            }
        }
    }
    for (key, group) in by_prefix {
        if group.len() < 2 {
            continue;
        }
        let mut projects = BTreeSet::new();
        let mut db_paths = Vec::new();
        let mut shared_roots: BTreeSet<String> = BTreeSet::new();
        for store in &group {
            projects.extend(store.all_names.iter().cloned());
            db_paths.push(store.canonical_db.display().to_string());
            if let Some(root) = &store.repo_root {
                shared_roots.insert(root.display().to_string());
            }
        }
        projects.extend(prefix_names[&key].iter().cloned());
        let projects_vec: Vec<String> = projects.into_iter().collect();
        let opening = &prefix_names[&key];
        let display_prefix = opening
            .first()
            .map(|name| strip_plan_c_hash_suffix(name).0.to_string())
            .unwrap_or(key);
        let repo_root = (shared_roots.len() == 1)
            .then(|| shared_roots.into_iter().next())
            .flatten();
        let advice = reach_advice(&group);
        let warning = format!(
            "ambiguous named projects sharing prefix '{display_prefix}': [{}] belong to {} distinct databases ({}) — {advice}",
            projects_vec.join(", "),
            db_paths.len(),
            db_paths.join(", ")
        );
        ambiguities.push(NamedProjectAmbiguity {
            kind: "same_prefix_multiple_stores",
            prefix: display_prefix,
            repo_root,
            canonical_project: None,
            projects: projects_vec,
            db_paths,
            warning,
        });
    }

    // 3. Names carried by several stores. One warning per group of stores
    //    carries every name they share: who carries it comes from the manifest
    //    and the directories, what it opens from the resolver.
    let mut shared: BTreeMap<Vec<std::path::PathBuf>, (Vec<&ResolvedStore>, Vec<&str>)> =
        BTreeMap::new();
    for (name, carriers) in &name_owners {
        if carriers.len() < 2 {
            continue;
        }
        let key: Vec<std::path::PathBuf> = carriers
            .iter()
            .map(|store| store.canonical_db.clone())
            .collect();
        shared
            .entry(key)
            .or_insert_with(|| (carriers.clone(), Vec::new()))
            .1
            .push(*name);
    }
    for (group, mut names) in shared.into_values() {
        names.sort_unstable();
        let paths = |picked: Vec<&ResolvedStore>| {
            picked
                .iter()
                .map(|store| store.canonical_db.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let opened = |name: &str| {
            group
                .iter()
                .copied()
                .find(|store| store.addressable.contains(name))
        };
        let describe = |name: &str| {
            let registered: Vec<&ResolvedStore> = group
                .iter()
                .copied()
                .filter(|store| store.manifest_names.contains(name))
                .collect();
            let others: Vec<&ResolvedStore> = group
                .iter()
                .copied()
                .filter(|store| !store.manifest_names.contains(name))
                .collect();
            let opens = match opened(name) {
                Some(store) if registered.len() == 1 && store.manifest_names.contains(name) => {
                    "opens the registered one".to_string()
                }
                Some(store) => format!("opens {}", store.canonical_db.display()),
                None if group.len() == 2 => "opens neither".to_string(),
                None => "opens none of them".to_string(),
            };
            let mut carried = match registered.len() {
                0 => format!("names several databases ({})", paths(others.clone())),
                1 => format!(
                    "is registered for one database ({})",
                    paths(registered.clone())
                ),
                2 if others.is_empty() => {
                    format!(
                        "is registered for both databases ({})",
                        paths(registered.clone())
                    )
                }
                count => format!(
                    "is registered for {count} databases ({})",
                    paths(registered.clone())
                ),
            };
            if !registered.is_empty() && !others.is_empty() {
                carried.push_str(&format!(
                    " and is also a name of another ({})",
                    paths(others)
                ));
            }
            format!("'{name}' {carried} — project={name} {opens}")
        };
        let db_paths: Vec<String> = group
            .iter()
            .map(|store| store.canonical_db.display().to_string())
            .collect();
        let warning = format!(
            "ambiguous project names across {} distinct databases — {}; {}",
            db_paths.len(),
            names
                .iter()
                .map(|name| describe(name))
                .collect::<Vec<_>>()
                .join("; "),
            reach_advice(&group)
        );
        ambiguities.push(NamedProjectAmbiguity {
            kind: "same_name_multiple_stores",
            prefix: strip_plan_c_hash_suffix(names[0]).0.to_string(),
            repo_root: None,
            canonical_project: match names.as_slice() {
                [only] if opened(only).is_some() => Some(only.to_string()),
                _ => None,
            },
            projects: names.iter().map(|name| name.to_string()).collect(),
            db_paths,
            warning,
        });
    }

    // 4. Several names a caller can use for one and the same physical DB.
    //    Not reported for a registered store, whose registration settles its
    //    name and makes its leftover alias directories expected.
    for store in &stores {
        if store.addressable.len() < 2 || store.registered {
            continue;
        }
        let names: Vec<String> = store.addressable.iter().cloned().collect();
        let db_str = store.canonical_db.display().to_string();
        let repo_str = store.repo_root.as_ref().map(|p| p.display().to_string());
        let target_label = repo_str
            .as_deref()
            .map(|r| format!("repository {r}"))
            .unwrap_or_else(|| format!("prefix '{}'", store.prefix));
        let warning = format!(
            "multiple named project aliases for {target_label}: [{}] map to the same database ({db_str}); canonical project is '{}'",
            names.join(", "),
            store.canonical_name
        );
        ambiguities.push(NamedProjectAmbiguity {
            kind: "same_store_multiple_names",
            prefix: store.prefix.clone(),
            repo_root: repo_str,
            canonical_project: Some(store.canonical_name.clone()),
            projects: names,
            db_paths: vec![db_str],
            warning,
        });
    }

    NamedProjectCatalog {
        available_projects,
        ambiguities,
    }
}

pub(crate) fn list_available_named_projects(home: &std::path::Path) -> Vec<String> {
    let projects_dir = home.join("projects");
    let Ok(read_dir) = std::fs::read_dir(projects_dir) else {
        return Vec::new();
    };
    read_dir
        .filter_map(Result::ok)
        .filter_map(|entry| {
            if !entry.path().is_dir() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name.contains("..") {
                return None;
            }
            let has_db = [
                memcore::MEMORY_DB_FILENAME,
                memcore::LEGACY_MEMORY_DB_FILENAME,
            ]
            .into_iter()
            .any(|db_name| entry.path().join(db_name).exists());
            has_db.then_some(name)
        })
        .collect()
}

pub(crate) fn named_project_db_exists(server: &crate::MemoryServer, name: &str) -> bool {
    server
        .resolve_server_named_project_db_path(name)
        .map(|path| path.exists())
        .unwrap_or(false)
}

pub(crate) fn named_project_from_db_path_in_home(
    path: &std::path::Path,
    tachi_home: &std::path::Path,
) -> Option<String> {
    crate::path_utils::named_project_from_path_in_home(path, tachi_home).or_else(|| {
        crate::path_utils::plan_c_project_root_from_local_db(path)
            .and_then(|root| crate::path_utils::plan_c_dir_name_from_root(&root))
    })
}

/// Whether passing `name` as `project` really opens `db`: it goes through the
/// entry every named read and write uses, so an ambiguous name, one that opens
/// another library, and one the library's own role refuses are all "no". So is
/// a file the store's filename check refuses to open, such as a
/// `tachi-memory.db` beside an independent `memory.db`; that check writes
/// nothing. Only such a name may be offered for a store or reported for a save.
///
/// This is about which library a name selects, not about the library's state:
/// one that still needs `tachi migrate` keeps its name and stays listed, and a
/// read says what it needs.
pub(crate) fn named_project_opens(
    name: &str,
    db: &std::path::Path,
    home: &std::path::Path,
) -> bool {
    let physical = |path: &std::path::Path| std::fs::canonicalize(path).ok();
    crate::MemoryServer::resolve_named_project_store_binding_in_home(name, home).is_ok_and(
        |opened| {
            physical(&opened.db_path).is_some_and(|it| Some(it) == physical(db))
                && memcore::migrate_legacy_filename_if_present(&opened.db_path).is_ok()
        },
    )
}

/// Resolve the default workspace project library when the caller omitted `project`.
///
/// Honors an explicit pin (`TACHI_PROJECT`, set by the operator in the
/// environment or in the operator's own `config.env`) FIRST, so a repo whose
/// memories live in an explicitly-named library (e.g. `trading`) is the default
/// target without passing `project=` on every call. A checkout's env files do
/// not set it: they are not applied to the daemon. On a daemon that serves
/// several checkouts the pin is the operator's default for all of them, not a
/// binding for one project; that is the registered project or workspace
/// binding. Falls back to the git-derived Plan C folder name
/// (`~/.tachi/projects/<name>/tachi-memory.db`) when no pin is set — which is what a
/// repo without an explicit library relies on.
pub(crate) fn resolve_workspace_named_project() -> Option<String> {
    if let Some(pinned) = explicit_workspace_project() {
        return Some(pinned);
    }
    let git_root = crate::utils::find_project_git_root()?;
    crate::path_utils::plan_c_dir_name_from_root(&git_root)
}

/// Explicit project pin from the `TACHI_PROJECT` env var. Returns `None` when
/// unset/blank/unsafe so resolution falls back to the git-derived name.
pub(crate) fn explicit_workspace_project() -> Option<String> {
    static CACHED: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| normalize_pinned_project(&std::env::var("TACHI_PROJECT").ok()?))
        .clone()
}

/// Normalize a raw project pin. Mirrors the `project=` guard in
/// `resolve_named_project_db_path`: reject names that could escape the
/// `projects/` directory; return the trimmed name (downstream resolution
/// applies the same sanitization the `project=` param path does).
fn normalize_pinned_project(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.starts_with('.')
    {
        return None;
    }
    Some(trimmed.to_string())
}

/// Precedence for the daemon's client project label that the stdio proxy
/// injects into project-aware tools (reads AND writes): an explicit
/// `TACHI_PROJECT` pin wins over the path-derived name, which wins over the
/// git-workspace fallback. Kept pure so `serve.rs` supplies the three
/// candidates and this stays unit-testable without touching process env.
/// Aligning the WRITE label with the pin here is what prevents a
/// read-from-pin / write-to-git-hash split.
#[cfg(test)]
pub(crate) fn client_project_precedence(
    pin: Option<String>,
    named_from_path: Option<String>,
    workspace_fallback: Option<String>,
) -> Option<String> {
    pin.or(named_from_path).or(workspace_fallback)
}

/// Resolve the named project DB to use when the caller omitted `project` but
/// requested project-scoped behavior.
///
/// READ-ONLY surfaces only (briefing/recall). Never use this for writes
/// (save/complete/eval): workspace detection depends on machine state and would
/// silently reroute writes away from the server's own bound stores.
pub(crate) fn resolve_effective_named_project(
    server: &crate::MemoryServer,
    explicit: Option<&str>,
) -> Option<String> {
    if let Some(name) = explicit.map(str::trim).filter(|name| !name.is_empty()) {
        if named_project_db_exists(server, name) {
            return Some(name.to_string());
        }
    }
    if server.has_project_db() {
        return server
            .project_db_path_buf()
            .and_then(|path| {
                named_project_from_db_path_in_home(path.as_path(), &server.tachi_home_dir())
            })
            .filter(|name| named_project_db_exists(server, name));
    }
    if let Some(name) =
        resolve_workspace_named_project().filter(|name| named_project_db_exists(server, name))
    {
        return Some(name);
    }
    None
}

/// Validate an explicit, caller-named `project=` request against the same
/// existence check the non-`project_only` search path already enforces
/// (`search_memory/rows.rs`'s `Project '<name>' not found (expected DB at …)`
/// branch). `project_only` searches skip that branch entirely (rows.rs falls
/// through to workspace-derived resolution instead of erroring), so any
/// `project_only` caller that resolves a caller-supplied project name must
/// call this FIRST — at the resolution seam, before the name is handed to
/// [`resolve_effective_named_project`] or a `project_only` search — so an
/// explicit nonexistent project fails loudly instead of silently answering
/// from the workspace/bound store (tachi#1575, child of #1539's invariant:
/// store/project resolution fails loud, no surface silently answers from the
/// wrong store).
///
/// Centralized here rather than re-derived per surface because
/// `project_only` is a targeted mode (today: `tachi_memory(action='briefing')`
/// via `facade_memory_ops::briefing_ops::handle_memory_briefing`, and
/// `tachi_task(action='brief')` via `copilot_ops::
/// feature_briefing::handlers::handle_tachi_feature_briefing` — both route
/// through here) whose whole point is to skip the ordinary error branch for
/// the *inferred* case (no project named — fall back to workspace) while
/// still needing to reject the *named-but-missing* case the same way the
/// ordinary path does. `name` must already be trimmed/non-empty (callers
/// gate on that before invoking this, mirroring
/// [`resolve_effective_named_project`]'s own `explicit` handling).
pub(crate) fn require_named_project_exists(
    server: &crate::MemoryServer,
    name: &str,
) -> Result<(), String> {
    if named_project_db_exists(server, name) {
        return Ok(());
    }
    Err(format!(
        "Project '{name}' not found (expected DB at {})",
        server
            .resolve_server_named_project_db_path(name)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|e| e)
    ))
}

/// The daemon's currently-bound project store label, with NO workspace/CWD
/// inference (unlike [`resolve_effective_named_project`], which is
/// READ-ONLY-surfaces-only for exactly this reason). Safe to call from a
/// write path: it only reports what this daemon process actually has open
/// (`has_project_db` / `project_db_path_buf`), never what the caller's CWD
/// or git root *would* resolve to. `None` when no project DB is bound, or
/// when the bound path doesn't map to a recognized named-project convention.
///
/// Used by `save_memory`'s domain-store write-affinity gate (#1041 S1) to
/// tell whether an unqualified `scope=project` save is already landing in
/// the store its (explicit-or-classified) domain is registered to.
pub(crate) fn bound_project_label(server: &crate::MemoryServer) -> Option<String> {
    if !server.has_project_db() {
        return None;
    }
    server.project_db_path_buf().and_then(|path| {
        named_project_from_db_path_in_home(path.as_path(), &server.tachi_home_dir())
    })
}

pub(crate) fn infer_search_project(
    home: &std::path::Path,
    query: &str,
    domain: Option<&str>,
    config: &super::routing_config::RoutingConfig,
) -> Option<String> {
    infer_search_project_with(home, query, domain, config)
}

/// Config-injectable core. Domain-specific routing is supplied by
/// [`RoutingConfig`] rather than hardcoded here; the engine itself stays
/// domain-agnostic.
fn infer_search_project_with(
    home: &std::path::Path,
    query: &str,
    domain: Option<&str>,
    config: &super::routing_config::RoutingConfig,
) -> Option<String> {
    infer_search_project_with_available(
        query,
        domain,
        config,
        |name| crate::MemoryServer::resolve_named_project_db_path_in_home(name, home).is_ok(),
        list_available_named_projects(home),
    )
}

fn infer_search_project_with_available<F>(
    query: &str,
    domain: Option<&str>,
    config: &super::routing_config::RoutingConfig,
    project_exists: F,
    available_projects: Vec<String>,
) -> Option<String>
where
    F: Fn(&str) -> bool,
{
    if let Some(domain) = domain.map(str::trim).filter(|d| !d.is_empty()) {
        for route in &config.domain_routes {
            if route.domains.iter().any(|d| d.eq_ignore_ascii_case(domain))
                && project_exists(&route.project)
            {
                return Some(route.project.clone());
            }
        }
    }

    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    let q_lower = q.to_lowercase();

    if let Some(project) = config.ticker_route_project.as_deref() {
        static TICKER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let ticker_re = TICKER_RE.get_or_init(|| regex::Regex::new(r"\b\d{6}\b").unwrap());
        if ticker_re.is_match(q) && project_exists(project) {
            return Some(project.to_string());
        }
    }

    for project in available_projects {
        if q_lower.contains(&project.to_lowercase()) {
            return Some(project);
        }
    }

    for route in &config.project_routes {
        // Check the cheap term match before the disk-I/O project-exists lookup.
        if route.terms.iter().any(|term| q_lower.contains(term)) && project_exists(&route.project) {
            return Some(route.project.clone());
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    use crate::test_support::EnvRestore;

    // #485: explicit TACHI_PROJECT pin normalization. Pure function — no process
    // env is mutated, so these do not race with parallel tests that resolve the
    // workspace project.
    #[test]
    fn normalize_pinned_project_accepts_plain_name() {
        assert_eq!(
            normalize_pinned_project("trading"),
            Some("trading".to_string())
        );
    }

    #[test]
    fn normalize_pinned_project_trims_whitespace() {
        assert_eq!(
            normalize_pinned_project("  trading  "),
            Some("trading".to_string())
        );
    }

    #[test]
    fn normalize_pinned_project_rejects_blank() {
        assert_eq!(normalize_pinned_project(""), None);
        assert_eq!(normalize_pinned_project("   "), None);
    }

    #[test]
    fn normalize_pinned_project_rejects_path_escape() {
        assert_eq!(normalize_pinned_project("../evil"), None);
        assert_eq!(normalize_pinned_project("a/b"), None);
        assert_eq!(normalize_pinned_project("a\\b"), None);
        assert_eq!(normalize_pinned_project(".hidden"), None);
    }

    // #485 review fix: the pin must win over the path-derived (git-hash) name for
    // the daemon's client project label, so proxied WRITES align with reads.
    #[test]
    fn client_project_precedence_prefers_pin_then_path_then_workspace() {
        // Pin present -> pin wins over the git-hash path name and workspace.
        assert_eq!(
            client_project_precedence(
                Some("trading".to_string()),
                Some("Quant_Analyzer_2026-b4773587".to_string()),
                Some("ws".to_string()),
            ),
            Some("trading".to_string())
        );
        // No pin -> path-derived name wins (prior behavior, unchanged).
        assert_eq!(
            client_project_precedence(
                None,
                Some("Quant_Analyzer_2026-b4773587".to_string()),
                Some("ws".to_string()),
            ),
            Some("Quant_Analyzer_2026-b4773587".to_string())
        );
        // No pin, no path name -> workspace fallback.
        assert_eq!(
            client_project_precedence(None, None, Some("ws".to_string())),
            Some("ws".to_string())
        );
        assert_eq!(client_project_precedence(None, None, None), None);
    }

    fn test_entry(id: &str, text: &str) -> MemoryEntry {
        MemoryEntry {
            id: id.into(),
            path: "/test".into(),
            summary: text[..text.len().min(30)].into(),
            text: text.into(),
            importance: 0.7,
            timestamp: memcore::time_compat::rfc3339_compat(jiff::Timestamp::now()),
            valid_from: String::new(),
            valid_until: None,
            category: "fact".into(),
            topic: "".into(),
            keywords: vec![],
            persons: vec![],
            entities: vec![],
            location: "".into(),
            source: "test".into(),
            scope: "general".into(),
            archived: false,
            access_count: 0,
            scored_count: 0,
            last_access: None,
            last_use_at: None,
            revision: 1,
            metadata: json!({}),
            vector: None,
            retention_policy: None,
            domain: None,
            recall_count: 0,
            query_diversity: 0,
            tier: "raw".to_string(),
        }
    }

    #[test]
    fn resolve_effective_named_project_does_not_pick_single_available_project() {
        let _lock = crate::utils::global_test_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let temp_home = tempfile::tempdir().expect("temp tachi home");
        let _home = EnvRestore::set_path("TACHI_HOME", temp_home.path());
        let lonely_project = temp_home.path().join("projects").join("lonely");
        std::fs::create_dir_all(&lonely_project).expect("project dir");
        std::fs::write(lonely_project.join("memory.db"), b"").expect("project db marker");

        let db_path = temp_home.path().join("global.sqlite");
        let server = crate::MemoryServer::new(PathBuf::from(&db_path), None).expect("server");

        assert_eq!(
            list_available_named_projects(temp_home.path()),
            vec!["lonely".to_string()]
        );
        assert_eq!(resolve_effective_named_project(&server, None), None);
    }

    fn manifest_entry(name: &str, db: &std::path::Path) -> serde_json::Value {
        json!({
            "path": db,
            "role": "project",
            "owner": "test",
            "schema_kind": "tachi",
            "vec_enabled": false,
            "allow_write": true,
            "last_doctor_at": "",
            "last_classification": "",
            "scope_hint": format!("project:{name}"),
        })
    }

    fn write_manifest(home: &std::path::Path, dbs: Vec<serde_json::Value>) {
        std::fs::write(
            home.join("manifest.json"),
            json!({ "schema_version": 1, "generated_at": "", "dbs": dbs }).to_string(),
        )
        .expect("manifest.json");
    }

    /// Discrimination (#2586): one repository backed by two distinct stores is
    /// the ambiguity an unbound session cannot see from the names alone, so it
    /// is reported with the repository root. Side by side the two files are also
    /// a half-done rename, so the store refuses to open the current one: only
    /// the name that really opens a library may be offered.
    #[test]
    fn catalog_reports_one_repository_backed_by_distinct_stores() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        std::fs::create_dir_all(home.join("projects")).expect("projects dir");
        let repo = temp.path().join("work").join("Hyperion");
        std::fs::create_dir_all(repo.join(".tachi")).expect("repo .tachi dir");
        let first = repo.join(".tachi").join(memcore::MEMORY_DB_FILENAME);
        let second = repo.join(".tachi").join(memcore::LEGACY_MEMORY_DB_FILENAME);
        for db in [&first, &second] {
            drop(memcore::MemoryStore::open(db.to_str().expect("utf8 db")).expect("open store"));
        }
        let names = ["Hyperion-11111111", "Hyperion-222222222222222222222222"];
        write_manifest(
            &home,
            vec![
                manifest_entry(names[0], &first),
                manifest_entry(names[1], &second),
            ],
        );

        let catalog = inspect_named_projects_in_home(&home);

        let repo = std::fs::canonicalize(&repo).expect("canonical repo");
        assert_eq!(catalog.ambiguities.len(), 1, "{:?}", catalog.ambiguities);
        let ambiguity = &catalog.ambiguities[0];
        assert_eq!(ambiguity.kind, "same_repo_multiple_stores");
        assert_eq!(ambiguity.repo_root.as_deref(), repo.to_str());
        assert_eq!(ambiguity.projects, names);
        assert_eq!(ambiguity.db_paths.len(), 2);
        // Both stores take the same name from the repository, so neither that
        // name nor the workspace path chooses between them; only a name
        // registered for one store alone opens it.
        let derived = crate::path_utils::plan_c_dir_name_from_root(&repo).expect("gen-4 name");
        let ambiguous = crate::MemoryServer::resolve_named_project_db_path_in_home(&derived, &home)
            .expect_err("the repository name is ambiguous");
        assert!(
            ambiguous.contains("ambiguous across 2 repo-local databases"),
            "{ambiguous}"
        );
        let first = std::fs::canonicalize(&first).expect("canonical first store");
        assert_eq!(
            crate::MemoryServer::resolve_named_project_db_path_in_home(names[0], &home).as_deref(),
            Ok(first.as_path())
        );
        assert!(
            ambiguity
                .warning
                .contains("the workspace path names the repository, not a store"),
            "{}",
            ambiguity.warning
        );
        assert!(
            ambiguity
                .warning
                .contains(&format!("no name opens {}", first.display())),
            "{}",
            ambiguity.warning
        );
        for (name, db, opens) in [(names[0], &first, false), (names[1], &second, true)] {
            assert_eq!(
                memcore::MemoryStore::open(db.to_str().expect("utf8 db")).is_ok(),
                opens,
                "{name}"
            );
            assert_eq!(named_project_opens(name, db, &home), opens, "{name}");
            assert_eq!(
                catalog.available_projects.contains(&name.to_string()),
                opens,
                "{name}: {:?}",
                catalog.available_projects
            );
        }
    }

    /// Registering two look-alike stores under distinct names does not stop
    /// their generated directory names from opening them, so they are still
    /// confusable and still reported.
    #[test]
    fn registered_names_do_not_hide_look_alike_directory_names() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let first = crate::tests::create_named_project_db(&home, "Hyperion-11111111");
        let second = crate::tests::create_named_project_db(&home, "Hyperion-22222222");
        write_manifest(
            &home,
            vec![
                manifest_entry("trading", &first),
                manifest_entry("reports", &second),
            ],
        );
        assert!(named_project_opens("Hyperion-11111111", &first, &home));
        assert!(named_project_opens("Hyperion-22222222", &second, &home));

        let catalog = inspect_named_projects_in_home(&home);

        assert_eq!(catalog.available_projects, vec!["reports", "trading"]);
        assert_eq!(catalog.ambiguities.len(), 1, "{:?}", catalog.ambiguities);
        let ambiguity = &catalog.ambiguities[0];
        assert_eq!(ambiguity.kind, "same_prefix_multiple_stores");
        assert_eq!(ambiguity.prefix, "Hyperion");
        assert_eq!(ambiguity.db_paths.len(), 2);
    }

    /// `store.project` in a save receipt and `available_projects` in a briefing
    /// must agree on a store's name.
    #[test]
    fn db_path_answers_to_its_single_registered_name() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let db = crate::tests::create_named_project_db(&home, "Quant_Analyzer_2026-11111111");
        let other = crate::tests::create_named_project_db(&home, "other-22222222");

        assert_eq!(
            project_name_of_store(&db, &home).as_deref(),
            Some("Quant_Analyzer_2026-11111111"),
            "unregistered: the directory name"
        );

        write_manifest(&home, vec![manifest_entry("trading", &db)]);
        assert_eq!(
            project_name_of_store(&db, &home).as_deref(),
            Some("trading"),
            "registered once: the registered name outranks the directory name"
        );

        write_manifest(
            &home,
            vec![
                manifest_entry("trading", &db),
                manifest_entry("ledger", &db),
                manifest_entry("other", &other),
            ],
        );
        assert_eq!(
            project_name_of_store(&db, &home).as_deref(),
            Some("ledger"),
            "registered twice: neither settles it, so the catalog's order decides"
        );
        assert_eq!(
            inspect_named_projects_in_home(&home).available_projects,
            vec!["ledger", "other"],
            "and the catalog lists it under the same name"
        );
    }

    #[cfg(unix)]
    #[test]
    fn catalog_lists_a_store_under_its_registered_name_not_its_generated_one() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let repo = temp.path().join("work").join("Repo");
        std::fs::create_dir_all(repo.join(".tachi")).expect("repo .tachi dir");
        let db = repo.join(".tachi").join(memcore::MEMORY_DB_FILENAME);
        drop(memcore::MemoryStore::open(db.to_str().expect("utf8 db")).expect("open store"));
        let generated =
            crate::path_utils::plan_c_dir_name_from_root(&repo).expect("gen-4 name for repo");
        let alias_dir = home.join("projects").join(&generated);
        std::fs::create_dir_all(&alias_dir).expect("alias dir");
        std::os::unix::fs::symlink(&db, alias_dir.join(memcore::MEMORY_DB_FILENAME))
            .expect("alias db link");

        let unregistered = inspect_named_projects_in_home(&home);
        assert_eq!(unregistered.available_projects, vec![generated.clone()]);
        assert!(unregistered.ambiguities.is_empty());

        // A single registration renames the store everywhere it is listed, and
        // makes the leftover generated-name alias an expected one.
        write_manifest(&home, vec![manifest_entry("repo-main", &db)]);
        let registered = inspect_named_projects_in_home(&home);
        assert_eq!(
            registered.available_projects,
            vec!["repo-main".to_string()],
            "registered name must replace the generated one: {:?}",
            registered.available_projects
        );
        assert!(registered.ambiguities.is_empty());
    }

    /// A name registered for two stores addresses neither: it is offered
    /// nowhere, and neither store starts answering to it.
    #[test]
    fn a_name_registered_for_two_stores_addresses_neither() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let first = crate::tests::create_named_project_db(&home, "alpha-11111111");
        let second = crate::tests::create_named_project_db(&home, "beta-22222222");
        write_manifest(
            &home,
            vec![
                manifest_entry("ledger", &first),
                manifest_entry("ledger", &second),
            ],
        );

        let catalog = inspect_named_projects_in_home(&home);

        assert_eq!(
            catalog.available_projects,
            vec!["alpha-11111111".to_string(), "beta-22222222".to_string()]
        );
        assert_eq!(catalog.ambiguities.len(), 1, "{:?}", catalog.ambiguities);
        let ambiguity = &catalog.ambiguities[0];
        assert_eq!(ambiguity.kind, "same_name_multiple_stores");
        assert_eq!(ambiguity.projects, vec!["ledger".to_string()]);
        assert_eq!(ambiguity.db_paths.len(), 2);
        assert!(
            ambiguity.warning.contains("project=ledger opens neither"),
            "{}",
            ambiguity.warning
        );
        assert_eq!(
            project_name_of_store(&first, &home).as_deref(),
            Some("alpha-11111111"),
            "'ledger' does not open this store"
        );
    }

    /// A registered store's leftover alias is expected only while no other
    /// store answers to that name.
    #[test]
    fn registered_store_alias_that_names_another_store_is_reported() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let shadowed = crate::tests::create_named_project_db(&home, "Widget");
        let registered = crate::tests::create_named_project_db(&home, "vault-33333333");
        write_manifest(
            &home,
            vec![
                manifest_entry("trading", &shadowed),
                manifest_entry("Widget", &registered),
            ],
        );

        let catalog = inspect_named_projects_in_home(&home);

        assert_eq!(
            catalog.available_projects,
            vec!["Widget".to_string(), "trading".to_string()]
        );
        assert_eq!(catalog.ambiguities.len(), 1, "{:?}", catalog.ambiguities);
        let ambiguity = &catalog.ambiguities[0];
        assert_eq!(ambiguity.kind, "same_name_multiple_stores");
        assert_eq!(ambiguity.canonical_project.as_deref(), Some("Widget"));
        assert!(
            ambiguity
                .warning
                .contains("project=Widget opens the registered one"),
            "{}",
            ambiguity.warning
        );
    }

    /// A store whose registration is contested must not borrow a directory
    /// name registered for another store.
    #[test]
    fn a_contested_registration_lends_no_name_owned_by_another_store() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let a = crate::tests::create_named_project_db(&home, "ledger");
        let b = crate::tests::create_named_project_db(&home, "beta");
        let c = crate::tests::create_named_project_db(&home, "gamma");
        write_manifest(
            &home,
            vec![
                manifest_entry("team", &a),
                manifest_entry("team", &b),
                manifest_entry("ledger", &c),
            ],
        );

        assert_eq!(
            project_name_of_store(&a, &home),
            None,
            "'team' opens neither store and 'ledger' opens gamma"
        );
        assert_eq!(
            project_name_of_store(&b, &home).as_deref(),
            Some("beta"),
            "a directory name that opens the store is still its name"
        );
        assert_eq!(project_name_of_store(&c, &home).as_deref(), Some("ledger"));

        // The same store registered under its own directory's name, which
        // another store is registered under too: still no name for it.
        write_manifest(
            &home,
            vec![manifest_entry("ledger", &a), manifest_entry("ledger", &b)],
        );
        assert_eq!(
            project_name_of_store(&a, &home),
            None,
            "'ledger' opens neither store, whatever the directory is called"
        );
        assert_eq!(project_name_of_store(&b, &home).as_deref(), Some("beta"));
    }

    /// A name the resolver refuses is not offered, however it is registered. Here the repository's own name is
    /// registered for one of its two stores and derived from the other.
    #[test]
    fn a_registered_name_the_resolver_refuses_is_not_offered() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        let repo = temp.path().join("work").join("Hyperion");
        std::fs::create_dir_all(repo.join(".tachi")).expect("repo .tachi dir");
        let current = repo.join(".tachi").join(memcore::MEMORY_DB_FILENAME);
        let legacy = repo.join(".tachi").join(memcore::LEGACY_MEMORY_DB_FILENAME);
        for db in [&current, &legacy] {
            drop(memcore::MemoryStore::open(db.to_str().expect("utf8 db")).expect("open store"));
        }
        let derived =
            crate::path_utils::plan_c_dir_name_from_root(&repo).expect("gen-4 name for repo");
        write_manifest(
            &home,
            vec![
                manifest_entry(&derived, &current),
                manifest_entry("team", &legacy),
            ],
        );

        assert!(
            crate::MemoryServer::resolve_named_project_db_path_in_home(&derived, &home).is_err(),
            "the repository name is refused by the resolver"
        );
        let catalog = inspect_named_projects_in_home(&home);
        assert_eq!(
            catalog.available_projects,
            vec!["team".to_string()],
            "{:?}",
            catalog.ambiguities
        );
    }

    /// Round-2 review, finding 3: a second name the same two stores share is
    /// reported with the first, not swallowed by it.
    #[test]
    fn every_shared_name_is_reported_once_per_pair_of_stores() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let a = crate::tests::create_named_project_db(&home, "alpha");
        let b = crate::tests::create_named_project_db(&home, "beta");
        write_manifest(
            &home,
            vec![
                manifest_entry("ledger", &a),
                manifest_entry("reports", &a),
                manifest_entry("ledger", &b),
                manifest_entry("reports", &b),
            ],
        );

        let catalog = inspect_named_projects_in_home(&home);

        assert_eq!(catalog.available_projects, vec!["alpha", "beta"]);
        assert_eq!(catalog.ambiguities.len(), 1, "{:?}", catalog.ambiguities);
        let ambiguity = &catalog.ambiguities[0];
        assert_eq!(ambiguity.kind, "same_name_multiple_stores");
        assert_eq!(ambiguity.projects, vec!["ledger", "reports"]);
        assert_eq!(ambiguity.db_paths.len(), 2);
        for name in ["ledger", "reports"] {
            assert!(
                ambiguity
                    .warning
                    .contains(&format!("'{name}' is registered for both databases")),
                "{}",
                ambiguity.warning
            );
        }
    }

    /// Round-2 review, finding 3: explaining one shared name must not hide
    /// the other aliases of the store it names.
    #[cfg(unix)]
    #[test]
    fn a_shared_name_does_not_hide_the_other_aliases_of_the_same_store() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let a = crate::tests::create_named_project_db(&home, "alias-a");
        let b = crate::tests::create_named_project_db(&home, "vault-33333333");
        for alias in ["legacy-a", "widget"] {
            let dir = home.join("projects").join(alias);
            std::fs::create_dir_all(&dir).expect("alias dir");
            std::os::unix::fs::symlink(&a, dir.join(memcore::MEMORY_DB_FILENAME))
                .expect("alias db link");
        }
        write_manifest(&home, vec![manifest_entry("widget", &b)]);

        let catalog = inspect_named_projects_in_home(&home);

        assert_eq!(catalog.available_projects, vec!["alias-a", "widget"]);
        let kinds: Vec<&str> = catalog.ambiguities.iter().map(|item| item.kind).collect();
        assert_eq!(
            kinds,
            ["same_name_multiple_stores", "same_store_multiple_names"],
            "{:?}",
            catalog.ambiguities
        );
        assert_eq!(catalog.ambiguities[0].projects, vec!["widget"]);
        assert_eq!(
            catalog.ambiguities[1].projects,
            vec!["alias-a", "legacy-a"],
            "only names that open the store are listed as its aliases"
        );
    }

    /// What a warning says a name opens comes from the resolver, which also
    /// refuses a name with a registration whose file is gone.
    #[test]
    fn a_shared_name_with_a_missing_registration_is_said_to_open_nothing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let alpha = crate::tests::create_named_project_db(&home, "alpha");
        crate::tests::create_named_project_db(&home, "ledger");
        let gone = temp.path().join("gone").join(memcore::MEMORY_DB_FILENAME);
        write_manifest(
            &home,
            vec![
                manifest_entry("ledger", &alpha),
                manifest_entry("ledger", &gone),
            ],
        );
        assert!(
            crate::MemoryServer::resolve_named_project_db_path_in_home("ledger", &home).is_err()
        );

        let catalog = inspect_named_projects_in_home(&home);

        assert_eq!(catalog.available_projects, vec!["alpha"]);
        assert_eq!(catalog.ambiguities.len(), 1, "{:?}", catalog.ambiguities);
        let ambiguity = &catalog.ambiguities[0];
        assert_eq!(ambiguity.canonical_project, None);
        assert!(
            ambiguity.warning.contains("project=ledger opens neither"),
            "{}",
            ambiguity.warning
        );
    }

    /// Two repositories with the same directory name stay confusable through
    /// the names derived from them, however distinct their registrations.
    #[test]
    fn registered_names_do_not_hide_look_alike_repositories() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        let mut entries = Vec::new();
        for (parent, name) in [("one", "trading"), ("two", "reports"), ("two", "vault")] {
            let repo = temp.path().join(parent).join(if name == "vault" {
                "Unrelated"
            } else {
                "Hyperion"
            });
            std::fs::create_dir_all(repo.join(".tachi")).expect("repo .tachi dir");
            let db = repo.join(".tachi").join(memcore::MEMORY_DB_FILENAME);
            drop(memcore::MemoryStore::open(db.to_str().expect("utf8 db")).expect("open store"));
            entries.push(manifest_entry(name, &db));
        }
        write_manifest(&home, entries);

        let catalog = inspect_named_projects_in_home(&home);

        assert_eq!(
            catalog.available_projects,
            vec!["reports", "trading", "vault"]
        );
        assert_eq!(catalog.ambiguities.len(), 1, "{:?}", catalog.ambiguities);
        let ambiguity = &catalog.ambiguities[0];
        assert_eq!(ambiguity.kind, "same_prefix_multiple_stores");
        assert_eq!(ambiguity.prefix, "Hyperion");
        assert_eq!(ambiguity.db_paths.len(), 2);
        let look_alikes: Vec<_> = ambiguity
            .projects
            .iter()
            .filter(|name| name.starts_with("Hyperion"))
            .collect();
        assert_eq!(look_alikes.len(), 2, "{:?}", ambiguity.projects);
    }

    /// A look-alike warning lists every name of its stores, but only the
    /// shared-name warning says that one of them opens nothing.
    #[test]
    fn a_look_alike_warning_does_not_replace_the_shared_name_warning() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).expect("home");
        let mut entries = Vec::new();
        for (parent, name) in [("one", "trading"), ("two", "reports")] {
            let repo = temp.path().join(parent).join("Hyperion");
            std::fs::create_dir_all(repo.join(".tachi")).expect("repo .tachi dir");
            let db = repo.join(".tachi").join(memcore::MEMORY_DB_FILENAME);
            drop(memcore::MemoryStore::open(db.to_str().expect("utf8 db")).expect("open store"));
            entries.push(manifest_entry(name, &db));
            entries.push(manifest_entry("ledger", &db));
        }
        write_manifest(&home, entries);
        assert!(
            crate::MemoryServer::resolve_named_project_db_path_in_home("ledger", &home).is_err()
        );

        let catalog = inspect_named_projects_in_home(&home);

        let shared = catalog
            .ambiguities
            .iter()
            .find(|item| item.kind == "same_name_multiple_stores")
            .unwrap_or_else(|| panic!("{:?}", catalog.ambiguities));
        assert_eq!(shared.projects, vec!["ledger"]);
        assert!(
            shared.warning.contains("project=ledger opens neither"),
            "{}",
            shared.warning
        );
        assert!(catalog
            .ambiguities
            .iter()
            .any(|item| item.kind == "same_prefix_multiple_stores" && item.prefix == "Hyperion"));
    }

    /// A repository directory can itself end in a hash-like suffix. Its plain
    /// derived name is then the one that looks like the other store's.
    #[test]
    fn every_derived_name_that_opens_a_store_counts_as_a_look_alike() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let other = crate::tests::create_named_project_db(&home, "Hyperion-22222222");
        let repo = temp.path().join("work").join("Hyperion-11111111");
        std::fs::create_dir_all(repo.join(".tachi")).expect("repo .tachi dir");
        let db = repo.join(".tachi").join(memcore::MEMORY_DB_FILENAME);
        drop(memcore::MemoryStore::open(db.to_str().expect("utf8 db")).expect("open store"));
        write_manifest(
            &home,
            vec![
                manifest_entry("trading", &db),
                manifest_entry("reports", &other),
            ],
        );
        assert!(named_project_opens("Hyperion-11111111", &db, &home));

        let catalog = inspect_named_projects_in_home(&home);

        assert_eq!(catalog.ambiguities.len(), 1, "{:?}", catalog.ambiguities);
        assert_eq!(catalog.ambiguities[0].kind, "same_prefix_multiple_stores");
        assert_eq!(catalog.ambiguities[0].prefix, "Hyperion");
    }

    /// Every fact about a set of stores is reported, whatever other warning
    /// covers the same stores, and each listed name is tied to its store.
    #[test]
    fn warnings_about_the_same_stores_do_not_hide_each_other() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let nested = "Hyperion-11111111-33333333";
        let other = crate::tests::create_named_project_db(&home, "Hyperion-22222222");
        let repo = temp.path().join("work").join("Hyperion-11111111");
        std::fs::create_dir_all(repo.join(".tachi")).expect("repo .tachi dir");
        let db = repo.join(".tachi").join(memcore::MEMORY_DB_FILENAME);
        drop(memcore::MemoryStore::open(db.to_str().expect("utf8 db")).expect("open store"));
        write_manifest(
            &home,
            vec![
                manifest_entry("trading", &db),
                manifest_entry("journal", &db),
                manifest_entry(nested, &other),
            ],
        );

        let catalog = inspect_named_projects_in_home(&home);

        let found: Vec<(&str, &str)> = catalog
            .ambiguities
            .iter()
            .map(|item| (item.kind, item.prefix.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("same_prefix_multiple_stores", "Hyperion"),
                ("same_prefix_multiple_stores", "Hyperion-11111111"),
                ("same_store_multiple_names", "journal"),
            ],
            "{:?}",
            catalog.ambiguities
        );
        let db = std::fs::canonicalize(&db).expect("canonical store");
        let other = std::fs::canonicalize(&other).expect("canonical other store");
        for ambiguity in &catalog.ambiguities[..2] {
            for (canonical, path, also) in [
                ("journal", &db, "trading"),
                (nested, &other, "Hyperion-22222222"),
            ] {
                let advice = format!("{canonical} ({}), also as ", path.display());
                let names = ambiguity
                    .warning
                    .split_once(&advice)
                    .and_then(|(_, rest)| rest.split(';').next())
                    .unwrap_or_else(|| panic!("{}", ambiguity.warning));
                assert!(names.split(", ").any(|name| name == also), "{names}");
            }
        }
    }

    /// A directory name whose registration is gone opens nothing, so it cannot
    /// be mistaken for the look-alike name that does open a library.
    #[test]
    fn a_name_that_opens_nothing_is_no_look_alike() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        crate::tests::create_named_project_db(&home, "Hyperion-11111111");
        let live = crate::tests::create_named_project_db(&home, "Hyperion-22222222");
        let gone = temp.path().join("gone").join(memcore::MEMORY_DB_FILENAME);
        write_manifest(
            &home,
            vec![
                manifest_entry("Hyperion-11111111", &gone),
                manifest_entry("reports", &live),
            ],
        );

        let catalog = inspect_named_projects_in_home(&home);

        assert_eq!(catalog.available_projects, vec!["reports"]);
        assert!(catalog.ambiguities.is_empty(), "{:?}", catalog.ambiguities);
    }

    /// Stores without a repository cannot be told apart by a workspace path:
    /// the advice names what opens each of them.
    #[test]
    fn same_prefix_stores_are_reached_by_the_names_that_open_them() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let names = ["Hyperion-11111111", "Hyperion-222222222222222222222222"];
        for name in names {
            crate::tests::create_named_project_db(&home, name);
        }

        let catalog = inspect_named_projects_in_home(&home);

        assert_eq!(catalog.ambiguities.len(), 1, "{:?}", catalog.ambiguities);
        let warning = &catalog.ambiguities[0].warning;
        assert!(!warning.contains("workspace path"), "{warning}");
        for name in names {
            assert!(warning.contains(&format!("{name} (")), "{warning}");
        }
    }

    /// Two prefix warnings that cover the carriers of a shared name between
    /// them do not explain the conflict across the two groups.
    #[test]
    fn a_name_shared_across_two_prefix_groups_is_reported() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let alpha = crate::tests::create_named_project_db(&home, "alpha-11111111");
        crate::tests::create_named_project_db(&home, "alpha-22222222");
        let beta = crate::tests::create_named_project_db(&home, "beta-11111111");
        crate::tests::create_named_project_db(&home, "beta-22222222");
        write_manifest(
            &home,
            vec![
                manifest_entry("ledger", &alpha),
                manifest_entry("ledger", &beta),
            ],
        );

        let catalog = inspect_named_projects_in_home(&home);

        let kinds: Vec<&str> = catalog.ambiguities.iter().map(|item| item.kind).collect();
        assert_eq!(
            kinds,
            [
                "same_prefix_multiple_stores",
                "same_prefix_multiple_stores",
                "same_name_multiple_stores"
            ],
            "{:?}",
            catalog.ambiguities
        );
        assert_eq!(catalog.ambiguities[2].projects, vec!["ledger"]);
        assert_eq!(catalog.ambiguities[2].canonical_project, None);
    }

    /// A library keeps the role it was first opened under. An alias leading to
    /// the same file is refused by every named read and write, so it is no
    /// name for the store, neither in the catalog nor in a receipt.
    #[cfg(unix)]
    #[test]
    fn an_alias_the_library_refuses_is_no_name_for_it() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let owner = home.join("projects").join("owner");
        std::fs::create_dir_all(&owner).expect("owner dir");
        let db = owner.join(memcore::MEMORY_DB_FILENAME);
        drop(
            memcore::MemoryStore::open_with_label(db.to_str().expect("utf8 db"), "owner")
                .expect("stamped store"),
        );
        // Sorts before "owner", so a wrong rule would pick it.
        let alias = home.join("projects").join("linked");
        std::os::unix::fs::symlink(&owner, &alias).expect("alias dir link");
        let through_alias = alias.join(memcore::MEMORY_DB_FILENAME);
        assert!(
            crate::MemoryServer::resolve_named_project_db_path_in_home("linked", &home).is_ok(),
            "the alias resolves to a path; only opening it is refused"
        );

        assert_eq!(
            project_name_of_store(&through_alias, &home).as_deref(),
            Some("owner")
        );
        let catalog = inspect_named_projects_in_home(&home);
        assert_eq!(catalog.available_projects, vec!["owner"]);
        assert!(catalog.ambiguities.is_empty(), "{:?}", catalog.ambiguities);
    }

    /// When no listed name opens a repository's store, the name derived from
    /// the repository may still: the catalog must not call it unreachable.
    #[test]
    fn a_repository_store_is_reached_by_its_derived_name() {
        let temp = tempfile::tempdir().expect("tempdir");
        let home = temp.path().join("home");
        let other = crate::tests::create_named_project_db(&home, "vault");
        let repo = temp.path().join("work").join("Hyperion");
        std::fs::create_dir_all(repo.join(".tachi")).expect("repo .tachi dir");
        let db = repo.join(".tachi").join(memcore::MEMORY_DB_FILENAME);
        drop(memcore::MemoryStore::open(db.to_str().expect("utf8 db")).expect("open store"));
        write_manifest(
            &home,
            vec![
                manifest_entry("ledger", &db),
                manifest_entry("ledger", &other),
            ],
        );
        let derived = crate::path_utils::plan_c_dir_name_from_root(&repo).expect("derived name");
        assert!(named_project_opens(&derived, &db, &home));

        assert_eq!(
            project_name_of_store(&db, &home).as_deref(),
            Some(derived.as_str())
        );
        let mut expected = vec![derived, "vault".to_string()];
        expected.sort();
        assert_eq!(
            inspect_named_projects_in_home(&home).available_projects,
            expected
        );
    }

    #[test]
    fn infer_search_project_defaults_do_not_route_domain_terms() {
        let config = crate::memory_search_ops::routing_config::RoutingConfig::default();
        assert_eq!(
            infer_search_project_with_available(
                "123456 stop rule",
                None,
                &config,
                |_| true,
                Vec::new()
            ),
            None
        );
        assert_eq!(
            infer_search_project_with_available(
                "portfolio risk",
                Some("domain_pack"),
                &config,
                |_| true,
                Vec::new()
            ),
            None
        );
    }

    #[test]
    fn explicit_routing_config_can_route_domain_pack_terms() {
        let config = crate::memory_search_ops::routing_config::RoutingConfig {
            fallback_projects: Vec::new(),
            fallback_workspaces: Vec::new(),

            domain_routes: vec![crate::memory_search_ops::routing_config::DomainRoute {
                project: "domain_pack".into(),
                domains: vec!["domain_pack".into()],
            }],
            ticker_route_project: Some("domain_pack".into()),
            project_routes: vec![crate::memory_search_ops::routing_config::ProjectRoute {
                project: "domain_pack".into(),
                terms: vec!["domain-specific-term".into()],
            }],
            foreign_domain_word_terms: Vec::new(),
            foreign_domain_substring_terms: Vec::new(),
            foreign_domains: Vec::new(),
            foreign_path_prefixes: Vec::new(),
        };
        let exists = |name: &str| name == "domain_pack";
        assert_eq!(
            infer_search_project_with_available("123456 notes", None, &config, exists, Vec::new())
                .as_deref(),
            Some("domain_pack")
        );
        assert_eq!(
            infer_search_project_with_available(
                "portfolio risk",
                Some("domain_pack"),
                &config,
                exists,
                Vec::new()
            )
            .as_deref(),
            Some("domain_pack")
        );
        assert_eq!(
            infer_search_project_with_available(
                "domain-specific-term recall",
                None,
                &config,
                exists,
                Vec::new()
            )
            .as_deref(),
            Some("domain_pack")
        );
    }

    #[test]
    fn normalize_search_relevance_scales_top_hit_to_one() {
        let mut results = vec![
            (
                memcore::SearchResult {
                    entry: test_entry("a", "alpha"),
                    score: memcore::HybridScore {
                        vector: 0.2,
                        fts: 0.1,
                        symbolic: 0.0,
                        decay: 0.0,
                        final_score: 0.03,
                    },
                    superseded_by: None,
                    graph_injected: false,
                    graph_provenance: None,
                },
                DbScope::Project,
            ),
            (
                memcore::SearchResult {
                    entry: test_entry("b", "beta"),
                    score: memcore::HybridScore {
                        vector: 0.1,
                        fts: 0.05,
                        symbolic: 0.0,
                        decay: 0.0,
                        final_score: 0.015,
                    },
                    superseded_by: None,
                    graph_injected: false,
                    graph_provenance: None,
                },
                DbScope::Project,
            ),
        ];
        normalize_search_relevance(&mut results);
        assert!((results[0].0.score.final_score - 1.0).abs() < f64::EPSILON);
        assert!((results[1].0.score.final_score - 0.5).abs() < 0.01);
    }

    #[test]
    fn normalize_json_relevance_uses_absolute_evidence_and_preserves_relative_final() {
        let mut rows = vec![
            json!({
                "id": "weak-vector",
                "relevance": 1.0,
                "score": {"vector": 0.36, "fts": 0.0, "symbolic": 0.0, "final": 1.0}
            }),
            json!({
                "id": "reranked",
                "relevance": 1.167,
                "rerank_score": 0.92,
                "score": {"vector": 0.20, "fts": 0.10, "symbolic": 0.30, "final": 1.167}
            }),
            json!({
                "id": "graph-only",
                "relevance": 0.0,
                "score": {"vector": 0.0, "fts": 0.0, "symbolic": 0.0, "decay": 0.0, "final": 0.5}
            }),
            json!({"id": "legacy-scoreless", "relevance": 0.42}),
            json!({"id": "l0-rule"}),
        ];

        normalize_json_relevance(&mut rows);

        assert_eq!(rows[0]["relevance"], json!(0.36));
        assert_eq!(rows[0]["score"]["final"], json!(0.857));
        assert_eq!(rows[1]["relevance"], json!(0.92));
        assert_eq!(
            rows[1]["score"]["final"],
            json!(1.0),
            "rerank blend final remains the response-relative ranking key"
        );
        assert_eq!(
            rows[2]["relevance"],
            json!(0.428),
            "graph-only rows need response-relative relevance instead of a false zero"
        );
        assert_eq!(rows[2]["score"]["final"], json!(0.428));
        assert_eq!(rows[3]["relevance"], json!(0.42));
        assert!(rows[4].get("relevance").is_none());
    }

    #[test]
    fn dedup_search_results_never_replaces_direct_hit_with_graph_injected_neighbor() {
        let mut direct = test_entry("direct-seed", "Direct query match");
        direct.path = "/wiki/agent/shared".to_string();
        direct.domain = Some("wiki".to_string());
        direct.timestamp = "2026-01-01T00:00:00Z".to_string();

        let mut injected = test_entry("graph-neighbor", "Newer neighbor without query match");
        injected.path = "/wiki/agent/shared".to_string();
        injected.domain = Some("wiki".to_string());
        injected.timestamp = "2026-06-01T00:00:00Z".to_string();

        let deduped = dedup_search_results(
            vec![
                (
                    memcore::SearchResult {
                        entry: direct,
                        score: memcore::HybridScore {
                            vector: 0.0,
                            fts: 0.45,
                            symbolic: 0.5,
                            decay: 0.25,
                            final_score: 0.8,
                        },
                        superseded_by: None,
                        graph_injected: false,
                        graph_provenance: None,
                    },
                    DbScope::Global,
                ),
                (
                    memcore::SearchResult {
                        entry: injected,
                        score: memcore::HybridScore {
                            vector: 0.0,
                            fts: 0.0,
                            symbolic: 0.0,
                            decay: 0.0,
                            final_score: 0.1,
                        },
                        superseded_by: None,
                        graph_injected: true,
                        graph_provenance: Some(memcore::GraphInjectionProvenance {
                            via_edge: "related_to".to_string(),
                            from_id: "direct-seed".to_string(),
                            activation: 0.3,
                            distance: 1,
                        }),
                    },
                    DbScope::Global,
                ),
            ],
            5,
        );
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].0.entry.id, "direct-seed");
        assert!(!deduped[0].0.graph_injected);
    }
}
