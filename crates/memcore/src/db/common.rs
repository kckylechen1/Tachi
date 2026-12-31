use std::str::FromStr;

use jiff::Timestamp;
use rusqlite::{Connection, Result as SqlResult};

use crate::error::MemoryError;
use crate::time_compat::millis_z;
use crate::types::MemoryEntry;

// ─── Row mapping ──────────────────────────────────────────────────────────────

/// The one sanctioned renderer for "now" as an RFC3339 UTC timestamp:
/// millisecond precision, `Z` suffix (`...123Z`). Every writer that stamps
/// `created_at`/`updated_at`/`valid_until` must go through this (or
/// [`normalize_utc_iso`]/[`normalize_utc_iso_or_now`]) — several of those
/// columns are compared **lexically** (no `datetime()` wrapper) by the as-of
/// search predicates, so a bare `Timestamp::now().to_string()` (auto-precision
/// fraction, trimmed) or any numeric-offset form sorts wrong against this
/// format. The bytes are chrono's `to_rfc3339_opts(SecondsFormat::Millis,
/// true)` normal form; see [`crate::time_compat`].
#[inline]
pub fn now_utc_iso() -> String {
    millis_z(Timestamp::now())
}

#[inline]
pub fn normalize_utc_iso(ts: &str) -> Result<String, MemoryError> {
    let raw = ts.trim();
    if raw.is_empty() {
        return Err(MemoryError::InvalidArg("empty timestamp".to_string()));
    }

    // Parses both `Z` and numeric-offset RFC3339 (the two shapes every
    // writer and importer has ever produced) and folds them into the
    // canonical millis form. Parser-parity drift vs the retired chrono
    // chain is pinned in `time_compat::parser_parity_drift_is_pinned`.
    //
    // chrono accepted a fractional-seconds field longer than nine digits and
    // silently ignored the excess; jiff refuses the whole string, which would
    // turn a previously-normalizable timestamp into the caller's "now"
    // fallback. The truncation retry preserves the old outcome (astra
    // review, C1).
    let parsed = Timestamp::from_str(raw)
        .ok()
        .or_else(|| truncate_excess_fraction(raw).and_then(|t| Timestamp::from_str(&t).ok()));
    match parsed {
        Some(ts) => Ok(millis_z(ts)),
        None => Err(MemoryError::InvalidArg(format!(
            "invalid timestamp format: {ts}"
        ))),
    }
}

/// `….1234567890Z` → `….123456789Z` — keep at most nine fraction digits.
/// `None` when `raw` has no over-long fraction (nothing to retry).
fn truncate_excess_fraction(raw: &str) -> Option<String> {
    let (head, tail) = raw.split_once('.')?;
    let digit_len = tail.bytes().take_while(u8::is_ascii_digit).count();
    // Seconds fractions precede a zone designator. An excess fraction on
    // the offset itself ends the offset and must remain a parse error.
    let zone = &tail[digit_len..];
    if digit_len <= 9 || !zone.starts_with(['Z', 'z', '+', '-']) {
        return None;
    }
    Some(format!("{head}.{}{zone}", &tail[..9]))
}

/// Escape `\`, `%` and `_` so a caller-supplied value matches only itself in
/// a `LIKE` pattern that carries `ESCAPE '\'`.
pub(crate) fn escape_like_pattern(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

pub(crate) fn normalize_sqlite_as_of(conn: &Connection, ts: &str) -> Result<String, MemoryError> {
    let canonical = normalize_utc_iso(ts)?;
    let anchored: Option<f64> = conn
        .prepare_cached("SELECT julianday(?1)")?
        .query_row([&canonical], |row| row.get::<_, Option<f64>>(0))?;
    if anchored.is_none() {
        return Err(MemoryError::InvalidArg(format!(
            "as_of instant {canonical} is outside the SQLite julianday range"
        )));
    }
    Ok(canonical)
}

#[inline]
pub fn normalize_utc_iso_or_now(ts: &str) -> String {
    normalize_utc_iso(ts).unwrap_or_else(|_| now_utc_iso())
}

/// Tag-matching mode for structured memory filtering (`any` = OR, `all` = AND).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TagMatch {
    #[default]
    Any,
    All,
}

/// Structured filter options for path-based visible memory listing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryListFilter {
    pub category: Option<String>,
    pub tags: Vec<String>,
    pub tag_match: TagMatch,
    pub after: Option<String>,
    pub before: Option<String>,
    pub offset: usize,
    pub domain: Option<String>,
}

/// Parse an ISO-8601 timestamp or `YYYY-MM-DD` calendar date into canonical
/// UTC millis format (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
///
/// Date-only inputs expand to `00:00:00.000Z` when `is_upper` is false (`after`)
/// and `23:59:59.999Z` when `is_upper` is true (`before`).
pub fn parse_iso_bound(raw: &str, is_upper: bool) -> Result<String, MemoryError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MemoryError::InvalidArg("empty timestamp".to_string()));
    }
    if trimmed.len() == 10
        && trimmed.as_bytes()[4] == b'-'
        && trimmed.as_bytes()[7] == b'-'
        && jiff::civil::Date::from_str(trimmed).is_ok()
    {
        return Ok(if is_upper {
            format!("{trimmed}T23:59:59.999Z")
        } else {
            format!("{trimmed}T00:00:00.000Z")
        });
    }
    normalize_utc_iso(trimmed)
}

/// Validate optional ISO-8601 `after` and `before` bounds and reject inverted
/// ranges (`after > before`).
pub fn validate_iso_date_range(
    after: Option<&str>,
    before: Option<&str>,
) -> Result<(Option<String>, Option<String>), MemoryError> {
    let after_utc = after
        .map(|value| parse_iso_bound(value, false))
        .transpose()?;
    let before_utc = before
        .map(|value| parse_iso_bound(value, true))
        .transpose()?;
    if let (Some(a), Some(b)) = (after_utc.as_deref(), before_utc.as_deref()) {
        if a > b {
            return Err(MemoryError::InvalidArg(format!(
                "invalid date range: after ({}) must not be later than before ({})",
                after.unwrap_or_default(),
                before.unwrap_or_default()
            )));
        }
    }
    Ok((after_utc, before_utc))
}

pub fn matches_category_filter(entry_category: &str, filter_category: Option<&str>) -> bool {
    let Some(wanted) = filter_category.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    entry_category.trim().eq_ignore_ascii_case(wanted)
}

pub fn matches_tag_filter(
    entry_keywords: &[String],
    filter_tags: &[String],
    tag_match: TagMatch,
) -> bool {
    let wanted: Vec<&str> = filter_tags
        .iter()
        .map(|t| t.trim())
        .filter(|t| !t.is_empty())
        .collect();
    if wanted.is_empty() {
        return true;
    }
    let has_tag = |tag: &str| {
        entry_keywords
            .iter()
            .any(|kw| kw.trim().eq_ignore_ascii_case(tag))
    };
    match tag_match {
        TagMatch::Any => wanted.iter().any(|tag| has_tag(tag)),
        TagMatch::All => wanted.iter().all(|tag| has_tag(tag)),
    }
}

pub fn matches_date_range(
    entry_timestamp: &str,
    after_utc: Option<&str>,
    before_utc: Option<&str>,
) -> bool {
    if after_utc.is_none() && before_utc.is_none() {
        return true;
    }
    let normalized = normalize_utc_iso(entry_timestamp);
    let ts = normalized.as_deref().unwrap_or(entry_timestamp);
    if let Some(after) = after_utc {
        if ts < after {
            return false;
        }
    }
    if let Some(before) = before_utc {
        if ts > before {
            return false;
        }
    }
    true
}

/// Run one write atomically, composing with a transaction the caller already
/// owns. A top-level call takes the SQLite write lock before its first read;
/// a nested call uses a savepoint and leaves the caller's transaction open.
#[cfg(feature = "admin")]
pub(crate) fn with_composable_write<T>(
    conn: &Connection,
    write: impl FnOnce(&Connection) -> Result<T, MemoryError>,
) -> Result<T, MemoryError> {
    const SAVEPOINT: &str = "memcore_composable_write";
    let owns_transaction = conn.is_autocommit();
    if owns_transaction {
        conn.execute_batch("BEGIN IMMEDIATE")?;
    }
    if let Err(error) = conn.execute_batch(&format!("SAVEPOINT {SAVEPOINT}")) {
        if owns_transaction {
            let _ = conn.execute_batch("ROLLBACK");
        }
        return Err(error.into());
    }

    let result = write(conn);
    match result {
        Ok(value) => {
            if let Err(error) = conn.execute_batch(&format!("RELEASE {SAVEPOINT}")) {
                let _ = conn.execute_batch(&format!("ROLLBACK TO {SAVEPOINT}"));
                let _ = conn.execute_batch(&format!("RELEASE {SAVEPOINT}"));
                if owns_transaction {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Err(error.into());
            }
            if owns_transaction {
                if let Err(error) = conn.execute_batch("COMMIT") {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(error.into());
                }
            }
            Ok(value)
        }
        Err(error) => {
            let _ = conn.execute_batch(&format!("ROLLBACK TO {SAVEPOINT}"));
            let _ = conn.execute_batch(&format!("RELEASE {SAVEPOINT}"));
            if owns_transaction {
                let _ = conn.execute_batch("ROLLBACK");
            }
            Err(error)
        }
    }
}

// `column` names the value for the fallback log; `at` is where it is read.

fn json_string_array_column<I: rusqlite::RowIndex>(
    row: &rusqlite::Row<'_>,
    entry_id: &str,
    column: &str,
    at: I,
) -> Vec<String> {
    let raw = match row.get::<_, String>(at) {
        Ok(raw) => raw,
        Err(err) => {
            tracing::warn!(entry_id, column, error = %err, "memory row text column fallback");
            return Vec::new();
        }
    };
    match serde_json::from_str(&raw) {
        Ok(values) => values,
        Err(err) => {
            tracing::warn!(entry_id, column, error = %err, "memory row JSON array fallback");
            Vec::new()
        }
    }
}

fn optional_text_column<I: rusqlite::RowIndex>(
    row: &rusqlite::Row<'_>,
    entry_id: &str,
    column: &str,
    at: I,
) -> String {
    row.get::<_, String>(at).unwrap_or_else(|err| {
        tracing::warn!(entry_id, column, error = %err, "memory row text column fallback");
        String::new()
    })
}

pub(super) fn decode_memory_metadata(id: &str, raw: &str) -> serde_json::Value {
    serde_json::from_str(raw).unwrap_or_else(|err| {
        tracing::warn!(entry_id = %id, column = "metadata", error = %err, "memory row JSON object fallback");
        serde_json::json!({})
    })
}

/// Builds the entry from `row`, reading each column through `at`. The reads
/// marked tolerant fall back on a NULL or a value of another type; addressed
/// by name, also on a statement that does not project the column.
fn entry_from_row<I: rusqlite::RowIndex>(
    row: &rusqlite::Row<'_>,
    at: impl Fn(&'static str) -> I,
) -> SqlResult<MemoryEntry> {
    let id: String = row.get(at("id"))?;
    let metadata_str: String = row.get(at("metadata"))?;
    let metadata = decode_memory_metadata(&id, &metadata_str);

    let last_access = row.get(at("last_access")).unwrap_or(None);

    Ok(MemoryEntry {
        id: id.clone(),
        path: row.get(at("path"))?,
        summary: row.get(at("summary"))?,
        text: row.get(at("text"))?,
        importance: row.get(at("importance"))?,
        timestamp: row.get(at("timestamp"))?,
        valid_from: {
            let vf: Option<String> = row.get(at("valid_from")).unwrap_or(None);
            match vf {
                Some(s) if !s.trim().is_empty() => s,
                _ => row.get(at("timestamp")).unwrap_or_default(),
            }
        },
        valid_until: row.get(at("valid_until")).unwrap_or(None),
        category: row.get(at("category"))?,
        topic: row.get(at("topic"))?,
        keywords: json_string_array_column(row, &id, "keywords", at("keywords")),
        persons: json_string_array_column(row, &id, "persons", at("persons")),
        entities: json_string_array_column(row, &id, "entities", at("entities")),
        location: optional_text_column(row, &id, "location", at("location")),
        source: row.get(at("source"))?,
        scope: row.get(at("scope"))?,
        archived: row.get(at("archived"))?,
        access_count: row.get(at("access_count"))?,
        scored_count: row.get(at("scored_count")).unwrap_or(0),
        last_access,
        // tachi#1446. Same tolerant read as `last_access` above: a SELECT that
        // does not project the column (or a DB opened before `ensure_column`
        // ran) yields None rather than failing the whole row.
        last_use_at: row.get(at("last_use_at")).unwrap_or(None),
        revision: row.get(at("revision")).unwrap_or(1),
        retention_policy: row.get(at("retention_policy")).unwrap_or(None),
        domain: row.get(at("domain")).unwrap_or(None),
        metadata,
        vector: None,
        recall_count: row.get(at("recall_count")).unwrap_or(0),
        query_diversity: row.get(at("query_diversity")).unwrap_or(0),
        tier: row
            .get::<_, String>(at("tier"))
            .unwrap_or_else(|_| "raw".to_string()),
    })
}

pub fn row_to_entry(row: &rusqlite::Row<'_>) -> SqlResult<MemoryEntry> {
    entry_from_row(row, |column| column)
}

/// [`row_to_entry`] for a statement that projects
/// [`super::memory_crud::MEMORY_SELECT_COLUMNS`]. rusqlite finds a column
/// named in `get` by scanning the statement's column names, which costs more
/// than reading the value does.
pub(crate) fn row_to_entry_indexed(row: &rusqlite::Row<'_>) -> SqlResult<MemoryEntry> {
    entry_from_row(row, select_column)
}

/// Position of a column in [`super::memory_crud::MEMORY_SELECT_COLUMNS`];
/// `select_column_matches_the_projection` holds the two together.
fn select_column(column: &str) -> usize {
    match column {
        "id" => 0,
        "path" => 1,
        "summary" => 2,
        "text" => 3,
        "importance" => 4,
        "timestamp" => 5,
        "valid_from" => 6,
        "valid_until" => 7,
        "category" => 8,
        "topic" => 9,
        "keywords" => 10,
        "persons" => 11,
        "entities" => 12,
        "location" => 13,
        "source" => 14,
        "scope" => 15,
        "archived" => 16,
        "access_count" => 17,
        "scored_count" => 18,
        "last_access" => 19,
        "last_use_at" => 20,
        "revision" => 21,
        "metadata" => 22,
        "retention_policy" => 23,
        "domain" => 24,
        "recall_count" => 25,
        "query_diversity" => 26,
        "tier" => 27,
        _ => unreachable!("{column} is not a column row_to_entry reads"),
    }
}

/// Sets boolean client-data flag `key` on `conn`. What is stored is the
/// address of a static byte; only its presence is ever read.
pub(crate) fn set_connection_flag(conn: &Connection, key: &'static std::ffi::CStr) {
    static SENTINEL: u8 = 1;
    // SAFETY: `conn.handle()` is this live connection's `sqlite3*`. The key is
    // a NUL-terminated static string and the value the address of a `'static`
    // byte with no destructor, so SQLite only ever reads them. A failed set
    // (SQLITE_NOMEM) leaves the flag unset, which callers have to tolerate.
    let _ = unsafe {
        rusqlite::ffi::sqlite3_set_clientdata(
            conn.handle(),
            key.as_ptr(),
            std::ptr::addr_of!(SENTINEL).cast_mut().cast(),
            None,
        )
    };
}

/// Whether [`set_connection_flag`] set `key` on `conn`.
pub(crate) fn connection_flag_set(conn: &Connection, key: &std::ffi::CStr) -> bool {
    // SAFETY: as above for the handle and the key; SQLite only reads the key.
    !unsafe { rusqlite::ffi::sqlite3_get_clientdata(conn.handle(), key.as_ptr()) }.is_null()
}

// ─── tachi#1432: canonical timestamp shape contracts ───────────────────────
//
// The doc comment on `now_utc_iso` above states the invariant every writer in
// this crate must uphold: millisecond precision, `Z` suffix, because the
// as-of validity predicates in `db/memory_crud/search.rs` compare
// `valid_until` lexically, not with a SQL `datetime()` wrapper. These tests
// pin the renderer contract itself; the real-search-path demonstration of
// *why* it matters (a legacy bare-shape row surviving alongside canonical
// `as_of` parameters) lives in `db/tests/search_ops.rs`, next to the other
// as-of validity-window tests.
#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;

    fn canonical_shape() -> Regex {
        Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$").unwrap()
    }

    fn assert_canonical(ts: &str) {
        assert!(
            canonical_shape().is_match(ts),
            "not canonical Millis+Z shape: {ts:?}"
        );
    }

    // ── (a) shape lock ──────────────────────────────────────────────────

    #[test]
    fn now_utc_iso_matches_canonical_shape() {
        assert_canonical(&now_utc_iso());
    }

    // ── (c) writer conformance ──────────────────────────────────────────

    #[test]
    fn normalize_utc_iso_canonicalizes_z_suffix() {
        let out = normalize_utc_iso("2026-01-01T00:00:00Z").unwrap();
        assert_canonical(&out);
        assert_eq!(out, "2026-01-01T00:00:00.000Z");
    }

    #[test]
    fn normalize_utc_iso_canonicalizes_numeric_utc_offset() {
        let out = normalize_utc_iso("2026-01-01T00:00:00+00:00").unwrap();
        assert_canonical(&out);
        assert_eq!(out, "2026-01-01T00:00:00.000Z");
    }

    #[test]
    fn normalize_utc_iso_converts_non_utc_offset_to_utc() {
        let out = normalize_utc_iso("2026-01-01T05:00:00+05:00").unwrap();
        assert_canonical(&out);
        assert_eq!(out, "2026-01-01T00:00:00.000Z");
    }

    #[test]
    fn normalize_utc_iso_pads_zero_digit_fraction_to_millis() {
        // No fractional seconds at all in the input (`Z` right after `:00`).
        let out = normalize_utc_iso("2026-01-01T00:00:00Z").unwrap();
        assert_canonical(&out);
        assert_eq!(out, "2026-01-01T00:00:00.000Z");
    }

    #[test]
    fn normalize_utc_iso_preserves_three_digit_fraction() {
        let out = normalize_utc_iso("2026-01-01T00:00:00.123Z").unwrap();
        assert_canonical(&out);
        assert_eq!(out, "2026-01-01T00:00:00.123Z");
    }

    #[test]
    fn normalize_utc_iso_truncates_six_digit_fraction_to_millis() {
        // chrono's `SecondsFormat::Millis` truncates (integer-divides), it
        // does not round: 123_456us -> 123ms, not 124ms.
        let out = normalize_utc_iso("2026-01-01T00:00:00.123456Z").unwrap();
        assert_canonical(&out);
        assert_eq!(out, "2026-01-01T00:00:00.123Z");
    }

    #[test]
    fn normalize_utc_iso_truncates_nine_digit_fraction_to_millis() {
        let out = normalize_utc_iso("2026-01-01T00:00:00.123456789Z").unwrap();
        assert_canonical(&out);
        assert_eq!(out, "2026-01-01T00:00:00.123Z");
    }

    #[test]
    fn normalize_utc_iso_ignores_fraction_digits_beyond_nine_like_chrono() {
        // chrono's parser consumed at most nine fraction digits and ignored
        // the excess; bare jiff refuses the whole string, which would flip a
        // previously-normalizable timestamp into the caller's "now"
        // fallback. The truncation retry keeps the old outcome (astra
        // review of #2372, C1).
        let out = normalize_utc_iso("2020-01-01T00:00:00.1234567890Z").unwrap();
        assert_canonical(&out);
        assert_eq!(out, "2020-01-01T00:00:00.123Z");
        for equivalent in [
            "2020-01-01T00:00:00.1234567890z",
            "2020-01-01T08:00:00.1234567890+08:00",
            "2019-12-31T16:00:00.1234567890-08:00",
        ] {
            assert_eq!(normalize_utc_iso(equivalent).unwrap(), out, "{equivalent}");
        }
        // Garbage still fails; only excess DIGITS are truncated away.
        assert!(normalize_utc_iso("2020-01-01T00:00:00.1234567890XZ").is_err());
        // A fractional OFFSET was invalid under chrono and stays invalid:
        // truncation only applies to a seconds fraction that runs into the
        // zone designator or numeric offset (astra re-review of #2372).
        assert!(normalize_utc_iso("2020-01-01T00:00:00+00:00:00.5000000000").is_err());
    }

    #[test]
    fn normalize_utc_iso_declared_drift_relaxed_chrono_forms_rejected() {
        // DECLARED DRIFT (astra re-review of #2372): chrono's relaxed
        // `DateTime::from_str` fallback accepted named-zone suffixes
        // (`… UTC`) and unpadded date fields (`2014-5-7`); jiff's RFC3339
        // grammar refuses both. Callers with a legacy ` UTC`-suffixed
        // created_at fall to their "now" stamp instead of normalizing —
        // pinned here so the drift is visible, not silent.
        assert!(normalize_utc_iso("2020-01-01T00:00:00 UTC").is_err());
        assert!(normalize_utc_iso("2014-5-7T00:00:00Z").is_err());
    }

    #[test]
    fn normalize_utc_iso_equality_boundary_same_instant_identical_bytes() {
        // Same instant, four legal RFC3339 renderings; every one must
        // normalize to byte-identical output. If this regresses, the lexical
        // `valid_until > ?` predicates in db/memory_crud/search.rs start
        // comparing apples to oranges again.
        let z = normalize_utc_iso("2026-06-15T12:30:00Z").unwrap();
        let offset = normalize_utc_iso("2026-06-15T12:30:00+00:00").unwrap();
        let zero_fraction = normalize_utc_iso("2026-06-15T12:30:00.000Z").unwrap();
        let non_utc_offset = normalize_utc_iso("2026-06-15T20:30:00+08:00").unwrap();
        assert_canonical(&z);
        assert_eq!(z, "2026-06-15T12:30:00.000Z");
        assert_eq!(z, offset);
        assert_eq!(z, zero_fraction);
        assert_eq!(z, non_utc_offset);
    }

    #[test]
    fn normalize_utc_iso_or_now_preserves_canonical_shape_on_valid_input() {
        let out = normalize_utc_iso_or_now("2026-01-01T00:00:00+00:00");
        assert_canonical(&out);
        assert_eq!(out, "2026-01-01T00:00:00.000Z");
    }

    #[test]
    fn normalize_utc_iso_or_now_falls_back_to_canonical_shape_on_invalid_input() {
        // The fallback path (`now_utc_iso()`) must land in the same shape as
        // the primary path -- a caller cannot tell from the string alone
        // whether the input was garbage or a real timestamp.
        let out = normalize_utc_iso_or_now("not-a-timestamp");
        assert_canonical(&out);
    }

    // ── supports (b): why the shape is load-bearing, not cosmetic ──────
    //
    // Two renderings of the identical instant sort in the OPPOSITE order
    // lexically ('.' is 0x2E, '+' is 0x2B, so '.' > '+') from how they sort
    // temporally (equal). A legacy bare `+00:00` row sitting next to a
    // canonical `as_of` search parameter at a near-identical instant is
    // exactly the boundary case tachi#1432's writer migration does not
    // reach (it rewrites self-consistent bare families at write time, it
    // does not touch the comparison). The real-search-path demonstration of
    // the residual risk (a well-separated legacy bare row still resolving
    // correctly, and where the boundary actually lives) is in
    // db/tests/search_ops.rs.
    #[test]
    fn same_instant_bare_offset_and_canonical_forms_are_lexically_unordered() {
        let canonical = normalize_utc_iso("2026-06-15T12:30:00Z").unwrap();
        let bare = "2026-06-15T12:30:00+00:00";
        assert_eq!(
            normalize_utc_iso(bare).unwrap(),
            canonical,
            "both renderings must resolve to the identical instant"
        );
        assert!(
            canonical.as_str() > bare,
            "canonical Millis+Z form must lexically sort AFTER the bare \
             +00:00 form of the identical instant ('.' > '+'), proving a raw \
             string compare cannot treat them as equal: canonical={canonical:?} bare={bare:?}"
        );
    }

    /// `select_column` addresses columns by position, so every column of the
    /// projection has to sit where it says.
    #[test]
    fn select_column_matches_the_projection() {
        for (position, column) in super::super::memory_crud::MEMORY_SELECT_COLUMNS
            .split(',')
            .enumerate()
        {
            let name = column.rsplit(" AS ").next().unwrap().trim();
            assert_eq!(select_column(name), position, "{name}");
        }
    }

    /// The two readers must produce the same entry, column for column, on a
    /// row where every column holds a distinct value and on one where the
    /// tolerant columns hold NULL or malformed text.
    #[test]
    fn indexed_reader_matches_named_reader() {
        let conn = Connection::open_in_memory().expect("open memory db");
        conn.execute_batch(
            "CREATE TABLE memories (
                id TEXT, path TEXT, summary TEXT, text TEXT, importance REAL, timestamp TEXT,
                valid_from TEXT, valid_until TEXT, category TEXT, topic TEXT, keywords TEXT,
                entities TEXT, source TEXT, scope TEXT, archived INTEGER, access_count INTEGER,
                scored_count INTEGER, last_access TEXT, last_use_at TEXT, revision INTEGER,
                metadata TEXT, retention_policy TEXT, domain TEXT, recall_count INTEGER,
                query_diversity INTEGER, tier TEXT
            );
            INSERT INTO memories VALUES (
                'id-set', '/p/set', 'summary set', 'text set', 0.25, '2026-01-02T03:04:05.000Z',
                '2026-01-01T00:00:00.000Z', '2027-01-01T00:00:00.000Z', 'category set', 'topic set',
                '[\"keyword set\"]', '[\"entity set\"]', 'source set', 'scope set', 1, 7, 9,
                '2026-02-02T00:00:00.000Z', '2026-03-03T00:00:00.000Z', 4, '{\"set\":true}',
                'policy set', 'domain set', 5, 6, 'consolidated');
            INSERT INTO memories VALUES (
                'id-defaults', '/p/defaults', '', '', 1.0, '2026-01-02T03:04:05.000Z',
                '', NULL, 'category defaults', 'topic defaults',
                NULL, 'not json', 'source defaults', 'scope defaults', 0, 3, NULL,
                NULL, NULL, NULL, 'not json', NULL, NULL, NULL, NULL, NULL);",
        )
        .expect("create fixture");
        super::super::memory_crud::assert_memories_fixture_matches_select_columns(
            &conn,
            "row readers",
        );
        let sql = format!(
            "SELECT {} FROM memories ORDER BY id",
            super::super::memory_crud::MEMORY_SELECT_COLUMNS
        );
        let entries = conn
            .prepare(&sql)
            .expect("prepare")
            .query_map([], |row| {
                Ok((row_to_entry(row)?, row_to_entry_indexed(row)?))
            })
            .expect("query")
            .collect::<SqlResult<Vec<_>>>()
            .expect("rows");
        assert_eq!(entries.len(), 2);
        for (named, indexed) in entries {
            assert_eq!(
                serde_json::to_value(&named).unwrap(),
                serde_json::to_value(&indexed).unwrap(),
                "{named:?}"
            );
        }
    }
}
