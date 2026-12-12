//! One bounded log per audience. Only Entry crosses the feed's public boundary.
use memcore::{db::a2a::require_project_actor, A2aTransitionActor, MemoryError, MemoryStore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const NAMESPACE: &str = "a2a_feed_v1";
const MAX_ENTRIES: usize = 128;
const MAX_THREAD: usize = 32;

pub(super) struct NewPost<'a> {
    pub(super) key: &'a str,
    pub(super) text: &'a str,
    pub(super) subject_ref: Option<&'a str>,
    pub(super) thread_id: Option<&'a str>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    seq: u64,
    thread_id: String,
    author: String,
    text: String,
    created_at: String,
    subject_ref: Option<String>,
    kind: String,
}

#[derive(Serialize, Deserialize)]
struct Record {
    entry: Entry,
    replay_key: String,
    request_digest: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Feed {
    records: Vec<Record>,
    // Replies interleave with other roots. The oldest retained seq cannot reveal every gap.
    evicted_through: u64,
}

fn scope(project: &str, shared: bool) -> &str {
    if shared {
        "commons"
    } else {
        project
    }
}

fn digest(value: impl Serialize) -> Result<String, MemoryError> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&value)?)))
}

impl Feed {
    fn load(row: Option<(String, u32)>) -> Result<Self, MemoryError> {
        match row {
            Some((raw, _)) => Ok(serde_json::from_str(&raw)?),
            None => Ok(Self::default()),
        }
    }

    fn root(&self, id: &str) -> Result<&Entry, MemoryError> {
        self.records
            .iter()
            .map(|r| &r.entry)
            .find(|e| e.thread_id == id && e.kind == "post")
            .ok_or_else(|| MemoryError::InvalidArg("feed thread unavailable".into()))
    }

    fn append(
        &mut self,
        author: &str,
        project: &str,
        shared: bool,
        input: NewPost<'_>,
    ) -> Result<(&Entry, bool), MemoryError> {
        let replay_key = digest((author, project, shared, input.key))?;
        let request_digest = digest((input.thread_id, input.subject_ref, input.text))?;
        if let Some(index) = self.records.iter().position(|r| r.replay_key == replay_key) {
            let record = &self.records[index];
            if record.request_digest != request_digest {
                return Err(MemoryError::InvalidArg(
                    "feed idempotency key conflict".into(),
                ));
            }
            return Ok((&record.entry, true));
        }

        let (kind, thread_id, subject_ref) = if let Some(id) = input.thread_id {
            let root = self.root(id)?;
            if input.subject_ref.is_some() && input.subject_ref != root.subject_ref.as_deref() {
                return Err(MemoryError::InvalidArg(
                    "reply must retain the root subject_ref".into(),
                ));
            }
            if self
                .records
                .iter()
                .filter(|r| r.entry.thread_id == id)
                .count()
                >= MAX_THREAD
            {
                return Err(MemoryError::InvalidArg("feed thread full".into()));
            }
            ("reply", id.to_owned(), root.subject_ref.clone())
        } else {
            (
                "post",
                Uuid::new_v4().to_string(),
                input.subject_ref.map(str::to_owned),
            )
        };
        let seq = self
            .records
            .last()
            .map_or(0, |r| r.entry.seq)
            .checked_add(1)
            .ok_or_else(|| MemoryError::InvalidArg("feed sequence exhausted".into()))?;
        // Preserve the thread being extended, even when it has the oldest root.
        if self.records.len() >= MAX_ENTRIES {
            let oldest = self
                .records
                .iter()
                .find(|r| r.entry.thread_id != thread_id)
                .ok_or_else(|| MemoryError::InvalidArg("feed full".into()))?
                .entry
                .thread_id
                .clone();
            self.records.retain(|r| {
                if r.entry.thread_id == oldest {
                    self.evicted_through = self.evicted_through.max(r.entry.seq);
                    false
                } else {
                    true
                }
            });
        }
        let entry = Entry {
            seq,
            thread_id,
            author: author.to_owned(),
            text: input.text.to_owned(),
            created_at: memcore::now_utc_iso(),
            subject_ref,
            kind: kind.into(),
        };
        self.records.push(Record {
            entry,
            replay_key,
            request_digest,
        });
        Ok((&self.records.last().expect("just appended").entry, false))
    }

    fn page(
        &self,
        thread_id: Option<&str>,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Value, MemoryError> {
        if let Some(id) = thread_id {
            self.root(id)?;
        }
        let matching: Vec<_> = self
            .records
            .iter()
            .map(|r| &r.entry)
            .filter(|e| thread_id.is_none_or(|id| e.thread_id == id) && e.seq > after.unwrap_or(0))
            .collect();
        let start = if after.is_none() {
            matching.len().saturating_sub(limit)
        } else {
            0
        };
        let end = start.saturating_add(limit).min(matching.len());
        let posts = &matching[start..end];
        Ok(json!({
            "posts":posts,
            "next_after":posts.last().map_or(after.unwrap_or(0),|e|e.seq),
            "has_earlier":start > 0,
            "more":end < matching.len(),
            "gap":thread_id.is_none() && after.is_some_and(|seq|seq < self.evicted_through)
        }))
    }
}

pub(super) fn publish(
    store: &MemoryStore,
    actor: &A2aTransitionActor,
    project: &str,
    shared: bool,
    input: NewPost<'_>,
) -> Result<Value, String> {
    let key = scope(project, shared);
    store
        .with_state_transaction(|tx| {
            require_project_actor(
                store.connection(),
                &actor.agent_identity_id,
                &actor.connection_id,
                project,
            )?;
            let mut feed = Feed::load(tx.get_state(NAMESPACE, key)?)?;
            let (post, replayed) = feed.append(&actor.agent_identity_id, project, shared, input)?;
            let result = json!({"post":post,"replayed":replayed});
            if !replayed {
                tx.set_state(NAMESPACE, key, &serde_json::to_string(&feed)?)?;
            }
            Ok(result)
        })
        .map_err(|e| e.to_string())
}

pub(super) fn read(
    store: &MemoryStore,
    actor: &A2aTransitionActor,
    project: &str,
    shared: bool,
    thread_id: Option<&str>,
    after: Option<u64>,
    limit: usize,
) -> Result<Value, String> {
    // Read-pool connections are read-only. A deferred transaction pins admission and log together.
    let tx = store
        .connection()
        .unchecked_transaction()
        .map_err(|e| e.to_string())?;
    require_project_actor(&tx, &actor.agent_identity_id, &actor.connection_id, project)
        .map_err(|e| e.to_string())?;
    let feed = memcore::db::get_state(&tx, NAMESPACE, scope(project, shared))
        .and_then(Feed::load)
        .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    feed.page(thread_id, after, limit)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post<'a>(key: &'a str, thread_id: Option<&'a str>) -> NewPost<'a> {
        NewPost {
            key,
            text: "hello",
            subject_ref: None,
            thread_id,
        }
    }

    #[test]
    fn pruning_whole_threads_reports_interleaved_losses_and_keeps_active_root() {
        let mut feed = Feed::default();
        for i in 1..128 {
            feed.append("a", "p", false, post(&i.to_string(), None))
                .unwrap();
        }
        let first = feed.records[0].entry.thread_id.clone();
        let second = feed.records[1].entry.thread_id.clone();
        feed.append("a", "p", false, post("128", Some(&second)))
            .unwrap();
        feed.append("a", "p", false, post("129", Some(&first)))
            .unwrap();
        assert!(feed.root(&second).is_err());
        assert_eq!(feed.records.len(), 127);
        let latest = feed.page(None, None, 2).unwrap();
        assert_eq!(latest["has_earlier"], true);
        assert_eq!(latest["posts"][0]["seq"], 127);
        assert_eq!(latest["next_after"], 129);
        let page = feed.page(None, Some(126), 1).unwrap();
        assert_eq!(page["gap"], true);
        assert_eq!(page["more"], true);
        assert_eq!(page["next_after"], 127);
        assert_eq!(feed.page(None, Some(128), 1).unwrap()["gap"], false);
        let replies = feed.page(Some(&first), Some(1), 1).unwrap();
        assert_eq!(replies["posts"][0]["seq"], 129);
        assert_eq!(replies["gap"], false);
    }

    #[test]
    fn full_thread_still_replays_and_conflicting_parent_fails() {
        let mut feed = Feed::default();
        let root = NewPost {
            subject_ref: Some("coordination:test"),
            ..post("root", None)
        };
        let id = feed
            .append("a", "p", false, root)
            .unwrap()
            .0
            .thread_id
            .clone();
        for i in 1..32 {
            let (reply, _) = feed
                .append("a", "p", false, post(&i.to_string(), Some(&id)))
                .unwrap();
            assert_eq!(reply.subject_ref.as_deref(), Some("coordination:test"));
        }
        assert!(feed.append("a", "p", false, post("32", Some(&id))).is_err());
        assert!(
            feed.append("a", "p", false, post("31", Some(&id)))
                .unwrap()
                .1
        );
        assert!(feed.append("a", "p", false, post("31", None)).is_err());
    }

    #[test]
    fn commons_requires_current_project_but_replay_survives_reconnection() {
        let store = MemoryStore::open_in_memory().unwrap();
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        memcore::insert_agent_identity(
            store.connection(),
            &memcore::AgentIdentity {
                agent_identity_id: "writer".into(),
                display_name: None,
                seat: None,
                capability_json: None,
                created_at: memcore::now_utc_iso(),
            },
        )
        .unwrap();
        let admit = |conn: &str, project: &str| {
            memcore::db::a2a::record_a2a_project_admission(
                store.connection(),
                &format!("id-{conn}"),
                "writer",
                conn,
                project,
            )
            .unwrap();
            A2aTransitionActor {
                agent_identity_id: "writer".into(),
                connection_id: conn.into(),
            }
        };
        let first = admit("first", &a);
        let next = admit("next", &a);
        let other = admit("other", &b);
        let send =
            |actor, project: &str| publish(&store, actor, project, true, post("private-key", None));
        let original = send(&first, &a).unwrap();
        let replay = send(&next, &a).unwrap();
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["post"], original["post"]);
        assert!(send(&first, &b).is_err());
        assert!(read(&store, &first, &b, true, None, None, 2).is_err());
        assert_eq!(send(&other, &b).unwrap()["post"]["seq"], 2);
        let page = read(&store, &other, &b, true, None, None, 2).unwrap();
        assert_eq!(page["posts"][0], original["post"]);
        assert!(!page.to_string().contains("private-key"));
        assert!(!page.to_string().contains(&a));
        let id = original["post"]["thread_id"].as_str().unwrap();
        assert!(publish(&store, &first, &a, false, post("reply", Some(id))).is_err());
    }
}
