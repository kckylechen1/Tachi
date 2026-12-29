//! Project only conversation metadata from the local settlement ledger.
use super::activity::{sanitize_activity_title, ActivityCandidate, ActivityScan};
use super::consent::ActivityHarness;
use super::settlements::read_existing;
use jiff::Timestamp;
use std::collections::HashMap;
use std::path::Path;
use uuid::Uuid;

const MAX_SESSIONS: usize = 512;

pub(super) fn scan_activity(
    tachi_home: &Path,
    _observed_at: Timestamp,
) -> Result<ActivityScan, String> {
    let records = read_existing(tachi_home).map_err(|_| "reiclaw_unavailable".to_string())?;
    let mut sessions = HashMap::new();
    for record in records {
        let conversation = record.conversation;
        let (Ok(id), Ok(start), Ok(end)) = (
            Uuid::parse_str(&conversation),
            record.admitted_at.parse::<Timestamp>(),
            record.settled_at.parse::<Timestamp>(),
        ) else {
            continue;
        };
        if id.to_string() != conversation {
            continue;
        }
        let session = sessions.entry(id).or_insert_with(|| ActivityCandidate {
            harness: ActivityHarness::Reiclaw,
            open_ref: format!("reiclaw://conversation/{conversation}"),
            session_id: conversation,
            title: None,
            project: None,
            workspace: None,
            started_at: Some(start),
            last_activity_at: None,
            unavailable_reason: None,
        });
        session.started_at = session.started_at.min(Some(start));
        if session.last_activity_at <= Some(end) {
            session.last_activity_at = Some(end);
            session.title = sanitize_activity_title(&format!(
                "{}/{} ({})",
                record.agent, record.purpose, record.alias
            ));
        }
    }
    let mut items: Vec<_> = sessions.into_values().collect();
    items.sort_unstable_by(|a, b| {
        b.last_activity_at
            .cmp(&a.last_activity_at)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    let truncated = items.len() > MAX_SESSIONS;
    items.truncate(MAX_SESSIONS);
    Ok(ActivityScan {
        sessions: items.len(),
        truncated,
        items,
        ..Default::default()
    })
}
