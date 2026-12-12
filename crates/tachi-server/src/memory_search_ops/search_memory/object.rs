//! Exact project evidence selection. No lexical search, access recording or fallback.
use super::filters;
use crate::memory_resources::is_ordinary_active_entry_at;
use crate::memory_search_ops::{auto_link::is_training_seed, routing_config::RoutingConfig};
use crate::shared_defs::evidence_references;
use crate::task_lifecycle::{parse_issue_ref, parse_pr_ref, GithubTarget};
use memcore::{MemoryEntry, MemoryStore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Reverse;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HandoffObject {
    Issue(String),
    Pr(String),
    Commit(String),
    File(String),
    Symbol(String),
    Id(String),
}

fn valid_repo(repo: &str) -> bool {
    repo.split_once('/').is_some_and(|(owner, name)| {
        [owner, name].iter().all(|part| {
            !matches!(*part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        })
    })
}

fn github_target(raw: &str, pr: bool) -> Option<GithubTarget> {
    let mut target = if pr {
        parse_pr_ref(raw)
    } else {
        parse_issue_ref(raw, None)
    }?;
    if !valid_repo(&target.repo) || target.number == 0 {
        return None;
    }
    target.repo.make_ascii_lowercase();
    Some(target)
}

fn commit_ref(raw: &str) -> Option<(Option<&str>, &str)> {
    let (repo, sha) = if let Some(path) = raw.strip_prefix("https://github.com/") {
        let (repo, sha) = path.trim_end_matches('/').split_once("/commit/")?;
        if !valid_repo(repo) {
            return None;
        }
        (Some(repo), sha)
    } else {
        (None, raw)
    };
    (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some((repo, sha))
}

enum Selector<'a> {
    Github(GithubTarget, bool),
    Commit(Option<&'a str>, &'a str),
    File(&'a str),
    Symbol(&'a str),
    Id(&'a str),
}

impl HandoffObject {
    pub(crate) fn normalize(&mut self) -> Result<(), String> {
        if let Selector::Github(target, pr) = self.selector()? {
            let key = format!("{}#{}", target.repo, target.number);
            *self = if pr { Self::Pr(key) } else { Self::Issue(key) };
        }
        Ok(())
    }

    fn selector(&self) -> Result<Selector<'_>, String> {
        match self {
            Self::Issue(raw) | Self::Pr(raw) => {
                let pr = matches!(self, Self::Pr(_));
                github_target(raw, pr)
                    .map(|target| Selector::Github(target, pr))
                    .ok_or_else(|| {
                        "expected owner/repo#N or the corresponding GitHub issue or PR URL".into()
                    })
            }
            Self::Commit(raw) => commit_ref(raw)
                .map(|(repo, sha)| Selector::Commit(repo, sha))
                .ok_or_else(|| "expected a full 40-hex SHA or GitHub commit URL".into()),
            Self::File(s) | Self::Symbol(s) | Self::Id(s)
                if s.trim().is_empty() || s.chars().any(char::is_control) =>
            {
                Err("expected a nonempty object without control characters".into())
            }
            Self::File(s) => Ok(Selector::File(s)),
            Self::Symbol(s) => Ok(Selector::Symbol(s)),
            Self::Id(s) => Ok(Selector::Id(s)),
        }
    }
}

fn contains(array: &Value, token: &str) -> bool {
    array
        .as_array()
        .is_some_and(|values| values.iter().any(|v| v.as_str() == Some(token)))
}

impl Selector<'_> {
    fn matches_metadata(&self, metadata: &Value) -> bool {
        if let Self::File(file) = self {
            if contains(&metadata["files"], file) {
                return true;
            }
        }
        evidence_references(None, metadata).any(|reference| match self {
            Self::Github(target, pr) => github_target(reference, *pr).as_ref() == Some(target),
            Self::Commit(repo, sha) => commit_ref(reference).is_some_and(|(other, hash)| {
                sha.eq_ignore_ascii_case(hash)
                    && repo
                        .zip(other)
                        .is_none_or(|(a, b)| a.eq_ignore_ascii_case(b))
            }),
            Self::File(file) => reference == *file,
            Self::Symbol(_) | Self::Id(_) => false,
        })
    }

    fn candidates(&self, conn: &rusqlite::Connection) -> rusqlite::Result<Vec<String>> {
        // This is only a cheap rejection before JSON decoding. Escaped JSON
        // may spell a key or value differently, so always inspect those rows.
        let (fields, haystack, needle) = match self {
            Self::Id(id) => return Ok(vec![id.to_string()]),
            Self::Symbol(symbol) => (
                "entities, keywords",
                "coalesce(entities, '') || coalesce(keywords, '')",
                *symbol,
            ),
            Self::File(file) => ("metadata", "metadata", *file),
            // Both source_refs and evidence_refs_v1 contain this fragment.
            Self::Github(..) | Self::Commit(..) => ("metadata", "metadata", "refs"),
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT id, timestamp, {fields} FROM memories
             WHERE archived = 0 AND superseded_by IS NULL AND revision > 0
               AND (instr({haystack}, ?1) > 0 OR instr({haystack}, char(92)) > 0)"
        ))?;
        let mut rows = stmt.query([needle])?;
        let mut matches = Vec::new();
        while let Some(row) = rows.next()? {
            let json = |index: usize| -> rusqlite::Result<Value> {
                Ok(row
                    .get_ref(index)?
                    .as_str()
                    .ok()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default())
            };
            let matched = match self {
                Self::Symbol(symbol) => contains(&json(2)?, symbol) || contains(&json(3)?, symbol),
                _ => self.matches_metadata(&json(2)?),
            };
            if matched {
                let time = crate::utils::relaxed_datetime_key(&row.get::<_, String>(1)?);
                matches.push((Reverse(time), row.get::<_, String>(0)?));
            }
        }
        matches.sort_unstable();
        Ok(matches.into_iter().map(|(_, id)| id).collect())
    }
}

pub(crate) fn handoff_entries(
    store: &MemoryStore,
    project: &str,
    object: &HandoffObject,
    limit: usize,
    config: &RoutingConfig,
) -> Result<Vec<MemoryEntry>, String> {
    let selector = object.selector()?;
    // Keep selection and body hydration on the same connection and read snapshot.
    let tx = store
        .connection()
        .unchecked_transaction()
        .map_err(|e| e.to_string())?;
    let now = jiff::Timestamp::now();
    let mut entries = Vec::new();
    for id in selector.candidates(&tx).map_err(|e| e.to_string())? {
        if entries.len() == limit {
            break;
        }
        let Some(entry) = store
            .get_active_resource_entry(&id)
            .map_err(|e| e.to_string())?
        else {
            continue;
        };
        // Resource eligibility also excludes recall cache and synthetic test rows.
        if is_ordinary_active_entry_at(&entry, now)
            && !is_training_seed(&entry)
            && !filters::is_eval_entry(&entry)
            && !filters::is_lesson_candidate_entry(&entry)
            && !filters::is_ledger_snapshot_entry(&entry)
            && filters::default_project_scope_allows(project, &entry, config)
        {
            entries.push(entry);
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn github_objects_respect_repo_kind_and_typed_precedence() {
        let issue = HandoffObject::Issue("org/app#7".into());
        let pr = HandoffObject::Pr("https://github.com/Org/App/pull/7".into());
        let typed = json!({"evidence_refs_v1":[{"ref":"https://github.com/org/app/issues/7"}],
            "source_refs":["org/app#7"]});
        assert!(issue.selector().unwrap().matches_metadata(&typed));
        assert!(!pr.selector().unwrap().matches_metadata(&typed));
        let legacy = json!({"evidence_refs_v1":[{"ref":" "}],"source_refs":["org/app#7"]});
        assert!(pr.selector().unwrap().matches_metadata(&legacy));
        assert!(!issue.selector().unwrap().matches_metadata(&json!({
            "source_refs":["org/app#70","other/app#7","https://github.com/org/app/pull/7"]
        })));
        assert!(HandoffObject::Issue("#7".into()).normalize().is_err());
        assert!(HandoffObject::Commit("123abcd".into()).normalize().is_err());
        let sha = "ab".repeat(20);
        let commit = HandoffObject::Commit(format!("https://github.com/org/app/commit/{sha}"));
        assert!(commit
            .selector()
            .unwrap()
            .matches_metadata(&json!({"source_refs":[sha.to_uppercase()]})));
        assert!(!commit.selector().unwrap().matches_metadata(&json!({
            "source_refs":[format!("https://github.com/other/app/commit/{sha}")]
        })));
    }

    #[test]
    fn structured_fields_only_and_visible_rows_before_limit() {
        let mut store = MemoryStore::open_in_memory().unwrap();
        let config = RoutingConfig {
            foreign_domains: vec!["other".into()],
            ..Default::default()
        };
        for (id, path) in [
            ("00", "/sft/x"),
            ("01", "/cards/x"),
            ("02", "/tests/x"),
            ("03", "/lesson_candidates/x"),
            ("04", "/eval/x"),
            ("05", "/notes/x"),
            ("b", "/notes/b"),
            ("a", "/notes/a"),
            ("c", "/notes/c"),
        ] {
            let entry: MemoryEntry = serde_json::from_value(json!({
                "id":id, "path":path, "scope":"project", "text":format!("org/app#7 {id}"),
                "timestamp":if id=="c" {"2021-01-01T00:00:00Z"} else {"2020-01-01T00:00:00Z"},
                "domain":if id=="05" {"other"} else {"code"},
                "metadata":{"files":["src/a.rs",r"src\archive\a.rs"]},
                "entities":["App::run"], "keywords":["run_app"]
            }))
            .unwrap();
            let reference = memcore::db::ValidatedReferenceMutation::evidence(
                "docs/b.rs".into(),
                entry.timestamp.clone(),
                None,
            )
            .unwrap();
            store
                .upsert_with_validated_reference_mutations(
                    &entry,
                    None,
                    entry.metadata.as_object().unwrap(),
                    &[reference],
                )
                .unwrap();
        }
        let ids = |object| {
            handoff_entries(&store, "Sigil", &object, 2, &config)
                .unwrap()
                .into_iter()
                .map(|e| e.id)
                .collect::<Vec<_>>()
        };
        for object in [
            HandoffObject::File("src/a.rs".into()),
            HandoffObject::File(r"src\archive\a.rs".into()),
            HandoffObject::File("docs/b.rs".into()),
            HandoffObject::Symbol("App::run".into()),
            HandoffObject::Symbol("run_app".into()),
        ] {
            assert_eq!(ids(object), ["c", "a"]);
        }
        assert_eq!(ids(HandoffObject::Id("b".into())), ["b"]);
        assert!(ids(HandoffObject::Id("00".into())).is_empty());
        assert!(ids(HandoffObject::File("a.rs".into())).is_empty());
        assert!(ids(HandoffObject::Symbol("run".into())).is_empty());
        assert!(ids(HandoffObject::Issue("org/app#7".into())).is_empty());
    }
}
