use super::gate::evaluate_verification_gate;
use super::storage::read_json;
use super::*;
use crate::shared_defs::markup_status;
use std::cmp::Reverse;

fn parse_updated_at(value: &Value) -> Option<(i64, u32)> {
    value
        .get("updated_at")
        .and_then(Value::as_str)
        .and_then(crate::utils::Rfc3339Stamp::order_key)
}

/// Board rows publish the claim-bound gate verdict, never the raw ledger
/// `overall`. Missing or invalid claim authority is rendered `unverified`
/// (fail-closed). Ledger counts stay visible as detail rows; a gate evaluation
/// error also degrades to `unverified` so the board cannot fabricate readiness.
///
/// #1454 F6-adjudication: the gate verdict stays PRIMARY, but a caller-
/// asserted ledger `overall` that EXISTS and diverges from it is real signal
/// and must not be erased from the display. Each row therefore also carries
/// `overall_display` — the gate verdict alone when the caller-asserted value
/// is absent or agrees, else `"{gate} (caller-asserted: {ledger_overall})"`
/// (e.g. `unverified (caller-asserted: failed)`). Renderers use
/// `overall_display`; JSON consumers keep `overall` as the machine verdict.
pub(crate) fn recent_verification_summaries(server: &MemoryServer, limit: usize) -> Value {
    recent_summaries_in(&flow_runs_root(), limit, |flow_id| {
        evaluate_verification_gate(server, Some(flow_id))
    })
}

fn recent_summaries_in(
    root: &Path,
    limit: usize,
    mut evaluate_gate: impl FnMut(&str) -> Result<Option<Value>, String>,
) -> Value {
    let Ok(read_dir) = std::fs::read_dir(root) else {
        return json!([]);
    };
    let scan_cap = limit.saturating_mul(4).clamp(32, RECENT_SCAN_MAX);
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in read_dir.flatten() {
        if crate::task_lifecycle::ownership::legacy_verification_preflight(&entry.path()).is_err() {
            continue;
        }
        let ledger_path = entry.path().join(LEDGER_FILE);
        if !ledger_path.exists() {
            continue;
        }
        let modified = ledger_path
            .metadata()
            .and_then(|m| m.modified())
            .or_else(|_| entry.metadata().and_then(|m| m.modified()))
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        candidates.push((modified, ledger_path));
    }
    candidates.sort_by_key(|b| std::cmp::Reverse(b.0));
    candidates.truncate(scan_cap);

    let mut summaries = Vec::new();
    for (_, path) in candidates {
        let Ok(Some(ledger)) = read_json(&path) else {
            continue;
        };
        let items = ledger
            .get("items")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let failed = items
            .iter()
            .filter(|i| i.get("status").and_then(Value::as_str) == Some("failed"))
            .count();
        let pending = items
            .iter()
            .filter(|i| {
                i.get("status")
                    .and_then(Value::as_str)
                    .is_some_and(|s| matches!(s, "pending" | "running" | "stale"))
            })
            .count();
        let flow_id = ledger.get("flow_id").and_then(Value::as_str).unwrap_or("?");
        // F6-adjudication: a caller-asserted ledger `overall` that EXISTS and
        // diverges from the gate verdict is surfaced as a marker on the
        // display string (never folded into the machine `overall`).
        //
        // #1454 H2: the caller-asserted value is normalized against the
        // closed vocabulary at the READ boundary — a crafted ledger
        // `overall` (e.g. `]\n- [passed] ...`) renders as the fixed
        // `invalid` marker and can never mint a new board line.
        let ledger_overall = ledger
            .get("overall")
            .and_then(Value::as_str)
            .map(markup_status);
        let row = json!({
            "flow_id": flow_id,
            "pr_ref": ledger.get("pr_ref").cloned().unwrap_or(Value::Null),
            "head_sha": ledger.get("head_sha").cloned().unwrap_or(Value::Null),
            "updated_at": ledger.get("updated_at").cloned().unwrap_or(Value::Null),
            "total": items.len(),
            "failed": failed,
            "pending": pending,
        });
        summaries.push((Reverse(parse_updated_at(&ledger)), ledger_overall, row));
    }
    // Preserve mtime order on equal logical timestamps. Only visible rows
    // need another ledger read and the claim/receipt checks of the gate.
    summaries.sort_by_key(|(recency, _, _)| *recency);
    let mut rows = Vec::new();
    for (_, ledger_overall, mut row) in summaries.into_iter().take(limit) {
        // Authority verdict (F6/#1112): active WorkClaim → gate. Missing,
        // ambiguous, or malformed claim authority stays fail-closed here.
        let verdict = evaluate_gate(row["flow_id"].as_str().unwrap_or("?"))
            .ok()
            .flatten()
            .and_then(|gate| {
                gate.get("overall")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "unverified".to_string());
        let overall_display = match ledger_overall.as_deref() {
            Some(caller) if caller != verdict.as_str() => {
                format!("{verdict} (caller-asserted: {caller})")
            }
            _ => verdict.clone(),
        };
        row["overall"] = Value::String(verdict);
        row["overall_display"] = Value::String(overall_display);
        row["ledger_overall"] = Value::String(ledger_overall.unwrap_or_else(|| "pending".into()));
        rows.push(row);
    }
    Value::Array(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn recent_gate_only_checks_visible_rows_in_ledger_order() {
        let root = tempfile::tempdir().unwrap();
        for n in 0..35 {
            let flow_id = format!("flow-{n:02}");
            let directory = root.path().join(&flow_id);
            std::fs::create_dir(&directory).unwrap();
            let path = directory.join(LEDGER_FILE);
            let updated_at = match n {
                0..=2 => "2027-01-01T00:00:00Z".to_owned(), // outside the mtime scan
                4 | 5 => "2026-12-01T00:00:00Z".to_owned(), // stable tie uses mtime
                32 | 33 => "invalid-date".to_owned(),
                _ => format!("2026-11-01T00:00:{n:02}Z"),
            };
            let mut ledger = json!({
                "flow_id": flow_id,
                "updated_at": updated_at,
                "items": [{"status":"failed"}, {"status":"running"}],
            });
            if n == 4 {
                ledger["overall"] = json!("failed");
            }
            let data = if n == 34 {
                "{".into()
            } else {
                ledger.to_string()
            };
            std::fs::write(&path, data).unwrap();
            let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + n);
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
        }
        for limit in [3, 6] {
            let mut calls = Vec::new();
            let rows = recent_summaries_in(root.path(), limit, |flow_id| {
                calls.push(flow_id.to_owned());
                if flow_id == "flow-05" {
                    return Err("claim unavailable".into());
                }
                Ok(Some(json!({"overall":"passed"})))
            });
            let expected = &[
                "flow-05", "flow-04", "flow-31", "flow-30", "flow-29", "flow-28",
            ][..limit];
            assert_eq!(calls, expected);
            let ids: Vec<_> = rows
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["flow_id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, expected);
            assert_eq!(rows[0]["overall"], "unverified");
            assert_eq!(rows[0]["overall_display"], "unverified");
            assert_eq!(rows[0]["ledger_overall"], "pending");
            assert_eq!(
                rows[1]["overall_display"],
                "passed (caller-asserted: failed)"
            );
            assert_eq!(rows[1]["total"], 2);
            assert_eq!(rows[1]["failed"], 1);
            assert_eq!(rows[1]["pending"], 1);
        }
    }
}
