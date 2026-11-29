//! One baseline inventory for #1995 presence admission and D7's complete
//! Portable shape admission. The latter follows frozen maintenance in the
//! authoritative transaction; it never repairs the input.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

use crate::db::{ProfileRequirement, StoreProfile};
use crate::error::MemoryError;

#[cfg(test)]
mod historical;
#[cfg(test)]
pub(crate) use historical::{with_historical_d7, with_historical_portable_inventory};

struct RequiredObject {
    kind: String,
    name: String,
    columns: Vec<String>,
}

pub(crate) struct RequiredInventory {
    required: BTreeMap<String, RequiredObject>,
    portable_shapes: BTreeMap<String, ObjectShape>,
    absence_optional: BTreeSet<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct ObjectShape {
    kind: String,
    name: String,
    owner: String,
    sql: Option<String>,
    columns: Vec<Vec<String>>,
    indexes: BTreeMap<String, Vec<Vec<String>>>,
}

static PORTABLE: OnceLock<RequiredInventory> = OnceLock::new();
static FULL: OnceLock<RequiredInventory> = OnceLock::new();

/// Reuse the version-keyed inventory pinned by fresh/reopened initializer
/// tests. Columns come from a separate fresh in-memory reference, never by
/// parsing the snapshot's diagnostic SQLite value representations. No census
/// or initialization runs against the input connection.
pub(crate) fn required_inventory(
    profile: StoreProfile,
) -> Result<&'static RequiredInventory, MemoryError> {
    #[cfg(test)]
    if profile == StoreProfile::PortableKernel {
        if let Some(version) = historical::version() {
            return historical::inventory(version);
        }
    }
    let cache = match profile {
        StoreProfile::PortableKernel => &PORTABLE,
        StoreProfile::TachiFull => &FULL,
    };
    if let Some(inventory) = cache.get() {
        return Ok(inventory);
    }
    let built = build_shipped_inventory(profile)?;
    // Concurrent first callers may build independent references. Only complete
    // inventories are cached; an initialization error is retryable, not poison.
    let _ = cache.set(built);
    Ok(cache.get().expect("complete required inventory installed"))
}

/// The process-wide cache must describe the shipped catalogue. Build it on a
/// fresh thread so no caller-thread scoped state (test catalogue overrides,
/// pinned policy fixtures, failure seams) can shape the cached reference.
fn build_shipped_inventory(profile: StoreProfile) -> Result<RequiredInventory, MemoryError> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                build_required_inventory(profile, crate::db::migrations::EXPECTED_SCHEMA_VERSION)
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

pub(crate) fn pinned_inventory(version: u32) -> Result<Value, MemoryError> {
    let source = match version {
        39 => include_str!("goldens/required-v39.json"),
        40 => include_str!("goldens/required-v40.json"),
        41 => include_str!("goldens/required-v41.json"),
        42 => include_str!("goldens/required-v42.json"),
        43 => include_str!("goldens/required-v43.json"),
        44 => include_str!("goldens/required-v44.json"),
        45 => include_str!("goldens/required-v45.json"),
        46 => include_str!("goldens/required-v46.json"),
        47 => include_str!("goldens/required-v47.json"),
        48 => include_str!("goldens/required-v48.json"),
        _ => {
            return Err(MemoryError::InvalidArg(format!(
                "required schema inventory is missing version {version}"
            )))
        }
    };
    Ok(serde_json::from_str(source)?)
}

fn build_required_inventory(
    profile: StoreProfile,
    version: u32,
) -> Result<RequiredInventory, MemoryError> {
    // The reference is independent; never initialize the input connection.
    // Registration affects connections opened after it (here, the private
    // reference), never the caller's already-open connection. `register_once`
    // coalesces concurrent registrations, and SQLite serializes the
    // auto-extension list against concurrent opens.
    crate::db::enable_simple_auto_extension()?;
    if profile == StoreProfile::PortableKernel {
        crate::db::register_sqlite_vec();
    }
    let reference = Connection::open_in_memory()?;
    crate::db::configure_connection(&reference)?;
    super::init_schema_for_profile(&reference, profile)?;
    let pinned = pinned_inventory(version)?;
    let profile_key = match profile {
        StoreProfile::PortableKernel => "PortableKernel",
        StoreProfile::TachiFull => "TachiFull",
    };
    let version = version.to_string();
    #[cfg(test)]
    if matches!(version.as_str(), "39" | "43") && profile == StoreProfile::PortableKernel {
        assert_eq!(
            super::inventory::classified_inventory(&reference).required,
            pinned[&version][profile_key]["required"],
            "the historical reader must retain the complete frozen historical shape",
        );
    }
    let required = pinned[&version][profile_key]["required"]
        .as_object()
        .ok_or_else(|| {
            MemoryError::InvalidArg(format!(
                "required schema inventory is missing version {version}, profile {profile_key}"
            ))
        })?;
    let mut objects = BTreeMap::new();
    for key in required.keys() {
        let (kind, name) = key.split_once(':').ok_or_else(|| {
            MemoryError::InvalidArg(format!("invalid required schema inventory key: {key}"))
        })?;
        let present: bool = reference.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type=?1 AND name=?2)",
            [kind, name],
            |row| row.get(0),
        )?;
        if !present {
            return Err(MemoryError::InvalidArg(format!(
                "initializer is missing pinned required object {key}"
            )));
        }
        let columns = if kind == "table" {
            let mut stmt = reference.prepare("SELECT name FROM pragma_table_xinfo(?1, 'main')")?;
            let columns = stmt
                .query_map([name], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            columns
        } else {
            Vec::new()
        };
        objects.insert(
            key.clone(),
            RequiredObject {
                kind: kind.into(),
                name: name.into(),
                columns,
            },
        );
    }
    let (portable_shapes, absence_optional) = if profile == StoreProfile::PortableKernel {
        // Optional vector capability is provisioned only in the reference.
        // Its absence on an input is allowed; a present definition is checked.
        let without_vec = capture_shapes(&reference)?;
        crate::db::try_load_sqlite_vec(&reference);
        let with_vec = capture_shapes(&reference)?;
        // Derive the actual capability family from the reference's creation,
        // including SQLite shadow objects and indexes. No input-name prefix
        // receives a waiver.
        let mut optional: BTreeSet<_> = with_vec
            .keys()
            .filter(|key| !without_vec.contains_key(*key))
            .cloned()
            .collect();
        optional.insert("index:idx_memories_path_active_ts".to_string());
        (with_vec, optional)
    } else {
        (BTreeMap::new(), BTreeSet::new())
    };
    Ok(RequiredInventory {
        required: objects,
        portable_shapes,
        absence_optional,
    })
}

/// The integrity validator admission applies to this header: a Portable band
/// store is checked at its own stamp, every other store at the Product head.
pub(crate) fn validate_header_schema_integrity(
    conn: &Connection,
    header: crate::db::version_policy::VersionHeader,
) -> Result<(), MemoryError> {
    if header.portable_band() {
        crate::db::migrations::validate_portable_schema_integrity(conn, header.stored)
    } else {
        crate::db::migrations::validate_current_schema_integrity(conn)
    }
}

/// Admission's integrity selection for callers holding only a connection.
#[cfg(test)]
pub(crate) fn validate_admission_schema_integrity(conn: &Connection) -> Result<(), MemoryError> {
    validate_header_schema_integrity(conn, crate::db::version_policy::VersionHeader::read(conn)?)
}

/// Without a decodable profile stamp or Product schema, a stamp a Portable
/// store can carry does not establish a Product identity. Select the baseline
/// before the migration gate and integrity checks, including when both heads
/// coincide. Product stores retain their own strict admission path.
pub(crate) fn admit_profile_before_gate(
    conn: &Connection,
    path: &Path,
    ctx: &crate::db::DbOpenContext,
    header: crate::db::version_policy::VersionHeader,
) -> Result<(), MemoryError> {
    let band = crate::db::version_policy::portable_output_stamp(0)
        ..=crate::db::migrations::supported_schema_version();
    if header.probe == crate::db::version_policy::ProfileProbe::Portable
        || !band.contains(&header.stored)
    {
        return Ok(());
    }
    let table = |name: &str| -> Result<bool, MemoryError> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name=?1)",
            [name],
            |row| row.get(0),
        )?)
    };
    // The same Product marker the integrity validators use.
    if table("identity_admissions")? {
        return Ok(());
    }
    // Both baselines require the identity table; without it no profile can
    // be selected and the store is incomplete under either.
    if !table("hard_state")? {
        return Err(MemoryError::CurrentSchemaIncomplete {
            missing: vec!["table:hard_state".into()],
            db_path: path.display().to_string(),
        });
    }
    if header.current() {
        validate_identity_columns(conn, path)?;
    }
    select_baseline_profile(conn, path, ctx.required_profile).map(|_| ())
}

/// Profile selection reads no role and performs no adoption writes. A valid
/// stored profile chooses the baseline before later requirement admission.
/// On an undecodable/unadmitted unstamped profile, preserve the original
/// role-decode-before-profile error ordering rather than guessing Full.
fn select_baseline_profile(
    conn: &Connection,
    path: &Path,
    required: ProfileRequirement,
) -> Result<StoreProfile, MemoryError> {
    let profile = (|| {
        let stamp = crate::db::store_identity::read_stamp(conn, crate::db::STORE_PROFILE_KEY)?;
        match stamp {
            Some(token) => crate::db::store_profile::parse_stored_profile(&token, path),
            None => crate::db::store_identity::resolve_profile(None, false, required, path),
        }
    })();
    profile.or_else(|error| {
        // In particular, malformed role + malformed profile keeps its
        // existing role error. No baseline means no repair permission.
        crate::db::store_identity::read_identity(conn, path)?;
        Err(error)
    })
}

pub(crate) fn validate_current_schema_presence(
    conn: &Connection,
    path: &Path,
    required: ProfileRequirement,
) -> Result<(), MemoryError> {
    if !crate::db::version_policy::VersionHeader::read(conn)?.current() {
        return Ok(());
    }
    validate_identity_columns(conn, path)?;
    let profile = select_baseline_profile(conn, path, required)?;
    validate_current_schema_presence_for_profile(conn, path, profile)
}

/// Columns the identity stamp read projects. Profile selection reads the
/// stamp before the profile-specific census, so a current store missing one
/// of these must be named as incomplete here rather than surfacing a generic
/// `no such column` error. An absent `hard_state` keeps its existing
/// unstamped handling; the census reports the missing table.
const IDENTITY_COLUMNS: [&str; 4] = ["namespace", "key", "value_json", "version"];

fn validate_identity_columns(conn: &Connection, path: &Path) -> Result<(), MemoryError> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_xinfo('hard_state', 'main')")?;
    let actual: BTreeSet<String> = stmt
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if actual.is_empty() {
        return Ok(());
    }
    let missing: Vec<String> = IDENTITY_COLUMNS
        .iter()
        .filter(|column| !actual.contains(**column))
        .map(|column| format!("column:hard_state.{column}"))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(MemoryError::CurrentSchemaIncomplete {
            missing,
            db_path: path.display().to_string(),
        })
    }
}

/// The identity-bound fresh reopen carries its committed profile, so it must
/// not rederive identity from a later stamp while checking schema presence.
pub(crate) fn validate_current_schema_presence_for_profile(
    conn: &Connection,
    path: &Path,
    profile: StoreProfile,
) -> Result<(), MemoryError> {
    let stored = crate::db::migrations::read_schema_version(conn)?;
    let projection = if profile == StoreProfile::PortableKernel {
        crate::db::migrations::portable_schema_version()
    } else {
        crate::db::migrations::supported_schema_version()
    };
    if !(projection..=crate::db::migrations::supported_schema_version()).contains(&stored) {
        return Ok(());
    }
    // The Full baseline is the shipped head's; a test-scoped catalogue (pre-B
    // prefix or synthetic future) carries different Product objects.
    if profile == StoreProfile::TachiFull && !crate::db::migrations::catalogue::is_shipped() {
        return Ok(());
    }
    let inventory = required_inventory(profile)?;
    let mut stmt = conn.prepare("SELECT type,name FROM main.sqlite_schema")?;
    let present: BTreeSet<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut columns = conn.prepare("SELECT name FROM pragma_table_xinfo(?1, 'main')")?;
    let mut missing = BTreeSet::new();
    for (key, object) in &inventory.required {
        if !present.contains(&(object.kind.clone(), object.name.clone())) {
            missing.insert(key.clone());
            continue;
        }
        if object.kind == "table" {
            let actual: BTreeSet<String> = columns
                .query_map([&object.name], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for column in &object.columns {
                if !actual.contains(column) {
                    missing.insert(format!("column:{}.{}", object.name, column));
                }
            }
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(MemoryError::CurrentSchemaIncomplete {
            missing: missing.into_iter().collect(),
            db_path: path.display().to_string(),
        })
    }
}

/// Complete Portable baseline after frozen maintenance, inside the schema
/// transaction. Presence admission and shape admission share this inventory;
/// no initializer or repair is executed against the input by this validator.
pub(crate) fn validate_portable_schema_shape(
    conn: &Connection,
    path: &Path,
) -> Result<(), MemoryError> {
    let inventory = required_inventory(StoreProfile::PortableKernel)?;
    let actual = capture_shapes(conn)?;
    let mut defects = BTreeSet::new();
    for (key, expected) in &inventory.portable_shapes {
        let optional = inventory.absence_optional.contains(key);
        match actual.get(key) {
            None if optional => {}
            None => {
                defects.insert(key.clone());
            }
            Some(found) if !same_shape(expected, found) => {
                defects.insert(format!("shape:{key}"));
            }
            Some(_) => {}
        }
    }
    if defects.is_empty() {
        Ok(())
    } else {
        Err(MemoryError::CurrentSchemaIncomplete {
            missing: defects.into_iter().collect(),
            db_path: path.display().to_string(),
        })
    }
}

/// Snapshot's INSERT-only projection path needs these two standalone FTS
/// definitions, not a new full-store admission or any input-schema repair.
pub(crate) fn has_canonical_snapshot_fts(conn: &Connection) -> Result<bool, MemoryError> {
    let inventory = required_inventory(StoreProfile::PortableKernel)?;
    for name in ["memories_fts", "memories_symbolic_fts"] {
        let expected = inventory
            .portable_shapes
            .get(&format!("table:{name}"))
            .ok_or_else(|| MemoryError::Internal(format!("missing canonical FTS shape: {name}")))?;
        let sql: Option<Option<String>> = conn
            .query_row(
                "SELECT sql FROM main.sqlite_schema WHERE type = 'table' AND name = ?1",
                [name],
                |row| row.get(0),
            )
            .optional()?;
        let Some(sql) = sql.flatten() else {
            return Ok(false);
        };
        if Some(normalize_sql(&sql, Some(&expected.columns))) != expected.sql {
            return Ok(false);
        }
    }
    Ok(true)
}

fn same_shape(expected: &ObjectShape, actual: &ObjectShape) -> bool {
    if expected.kind != actual.kind
        || expected.owner != actual.owner
        || expected.sql != actual.sql
        || expected.columns != actual.columns
    {
        return false;
    }
    let indexes = actual.indexes.clone();
    let mut required_indexes = expected.indexes.clone();
    // The optimization index is an absence exception, never a wrong-shape
    // exception. If present its own object check and index metadata must match.
    if !indexes.contains_key("idx_memories_path_active_ts") {
        required_indexes.remove("idx_memories_path_active_ts");
    }
    // sqlite-vec's shadow indexes are associated with its optional tables,
    // rather than with the required memories table.
    indexes == required_indexes
}

fn capture_shapes(conn: &Connection) -> Result<BTreeMap<String, ObjectShape>, MemoryError> {
    let mut stmt = conn.prepare("SELECT type,name,tbl_name,sql FROM main.sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY type,name")?;
    let objects = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut shapes = BTreeMap::new();
    for (kind, name, owner, sql) in objects {
        let columns = if kind == "table" {
            shape_rows(conn, &format!("PRAGMA main.table_xinfo({})", quote(&name)))?
        } else {
            Vec::new()
        };
        let mut indexes = BTreeMap::new();
        if kind == "table" {
            let mut stmt = conn.prepare(r#"SELECT name,"unique",origin,partial FROM pragma_index_list(?1, 'main') ORDER BY name"#)?;
            let definitions = stmt
                .query_map([&name], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (index, unique, origin, partial) in definitions {
                let mut definition = vec![vec![unique.to_string(), origin, partial.to_string()]];
                definition.extend(shape_rows(
                    conn,
                    &format!("PRAGMA main.index_xinfo({})", quote(&index)),
                )?);
                indexes.insert(index, definition);
            }
        }
        let normalized_sql = sql.as_deref().map(|sql| {
            normalize_sql(
                sql,
                if kind == "table" {
                    Some(columns.as_slice())
                } else {
                    None
                },
            )
        });
        shapes.insert(
            format!("{kind}:{name}"),
            ObjectShape {
                kind,
                name,
                owner,
                sql: normalized_sql,
                columns,
                indexes,
            },
        );
    }
    Ok(shapes)
}

fn shape_rows(conn: &Connection, sql: &str) -> Result<Vec<Vec<String>>, MemoryError> {
    let mut stmt = conn.prepare(sql)?;
    let width = stmt.column_count();
    let rows = stmt
        .query_map([], |row| {
            (0..width)
                .map(|index| row.get_ref(index).map(|value| format!("{value:?}")))
                .collect::<rusqlite::Result<Vec<_>>>()
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Compare SQL tokens, retaining literal bytes and semantic constraints.
/// A quoted column DECLARATION may normalize to its verified metadata name;
/// quoted defaults, CHECK expressions and partial predicates remain opaque.
#[cfg(test)]
fn normalize_definition(sql: &str) -> String {
    normalize_sql(sql, None)
}

fn normalize_sql(sql: &str, columns: Option<&[Vec<String>]>) -> String {
    let mut output = String::new();
    let mut chars = sql.chars().peekable();
    let mut previous_word = false;
    let mut depth = 0usize;
    let mut declaration = false;
    while let Some(ch) = chars.next() {
        if ch.is_whitespace() {
            continue;
        }
        if ch == '-' && chars.peek() == Some(&'-') {
            chars.next();
            for c in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
            continue;
        }
        if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(c) = chars.next() {
                if c == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    break;
                }
            }
            continue;
        }
        let mut token = String::new();
        let word;
        if matches!(ch, '\'' | '"' | '`' | '[') {
            let end = if ch == '[' { ']' } else { ch };
            token.push(ch);
            let mut name = String::new();
            while let Some(c) = chars.next() {
                token.push(c);
                if c == end {
                    if chars.peek() == Some(&end) {
                        token.push(chars.next().unwrap());
                        name.push(c);
                    } else {
                        break;
                    }
                } else {
                    name.push(c);
                }
            }
            let verified = columns.is_some_and(|columns| {
                columns.iter().any(|column| {
                    column.get(1).is_some_and(|value| {
                        *value == format!("{:?}", rusqlite::types::ValueRef::Text(name.as_bytes()))
                    })
                })
            });
            let plain = name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if ch != '\'' && declaration && depth == 1 && verified && plain {
                token = name.to_ascii_lowercase();
                word = true;
            } else {
                word = false;
            }
            declaration = false;
        } else if ch.is_alphanumeric() || ch == '_' {
            token.extend(ch.to_lowercase());
            while chars
                .peek()
                .is_some_and(|c| c.is_alphanumeric() || *c == '_')
            {
                token.extend(chars.next().unwrap().to_lowercase());
            }
            word = true;
            declaration = false;
        } else {
            if ch == ';' {
                continue;
            }
            token.push(ch);
            word = false;
            match ch {
                '(' => {
                    depth += 1;
                    declaration = depth == 1;
                }
                ')' => {
                    depth = depth.saturating_sub(1);
                    declaration = false;
                }
                ',' => declaration = depth == 1,
                _ => declaration = false,
            }
        }
        if previous_word && word {
            output.push(' ');
        }
        output.push_str(&token);
        previous_word = word;
    }
    output
}

#[cfg(test)]
impl RequiredInventory {
    pub(crate) fn object_keys(&self) -> Vec<String> {
        self.required.keys().cloned().collect()
    }

    pub(crate) fn table_columns(&self) -> BTreeMap<String, Vec<String>> {
        self.required
            .values()
            .filter(|object| object.kind == "table")
            .map(|object| (object.name.clone(), object.columns.clone()))
            .collect()
    }
}

#[cfg(test)]
mod shape_tests {
    use super::*;

    /// #2041 review: whichever thread first fills the process-wide cache must
    /// not leak its scoped catalogue into the shipped reference.
    #[test]
    fn shipped_reference_ignores_caller_thread_catalogue_overrides() {
        use crate::db::migrations::catalogue::test_support::{with_future_migration, with_prefix};

        let shipped = build_shipped_inventory(StoreProfile::PortableKernel).unwrap();
        assert!(
            !shipped.portable_shapes.is_empty(),
            "the shipped Portable reference captures shapes"
        );
        let future = with_future_migration(
            true,
            |conn| {
                conn.execute_batch("CREATE TABLE d7_future_effect(value TEXT);")?;
                Ok(())
            },
            || build_shipped_inventory(StoreProfile::PortableKernel).unwrap(),
        );
        assert!(!future
            .portable_shapes
            .contains_key("table:d7_future_effect"));
        assert_eq!(
            future.portable_shapes.keys().collect::<Vec<_>>(),
            shipped.portable_shapes.keys().collect::<Vec<_>>()
        );
        let prefix = with_prefix(40, || build_shipped_inventory(StoreProfile::PortableKernel))
            .expect("a shortened caller catalogue cannot break the shipped reference");
        assert_eq!(
            prefix.portable_shapes.keys().collect::<Vec<_>>(),
            shipped.portable_shapes.keys().collect::<Vec<_>>()
        );
    }

    /// Wiring guard for the process cache itself. nextest runs each test in
    /// its own process, so this call is the first cache fill and happens under
    /// the override; under a shared-process runner it still must hold.
    #[test]
    fn process_cache_first_filled_under_override_holds_the_shipped_reference() {
        use crate::db::migrations::catalogue::test_support::with_future_migration;

        let cached = with_future_migration(
            true,
            |conn| {
                conn.execute_batch("CREATE TABLE d7_future_effect(value TEXT);")?;
                Ok(())
            },
            || required_inventory(StoreProfile::PortableKernel).unwrap(),
        );
        assert!(!cached
            .portable_shapes
            .contains_key("table:d7_future_effect"));
        assert_eq!(
            cached.portable_shapes.keys().collect::<Vec<_>>(),
            build_shipped_inventory(StoreProfile::PortableKernel)
                .unwrap()
                .portable_shapes
                .keys()
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn historical_column_declaration_quotes_are_equivalent_but_literals_are_not() {
        let columns = vec![vec![
            String::new(),
            format!("{:?}", rusqlite::types::ValueRef::Text(b"valid_from")),
        ]];
        assert_eq!(
            normalize_sql(
                "CREATE TABLE t(\"valid_from\" TEXT DEFAULT '' CHECK(valid_from != 'different'))",
                Some(&columns)
            ),
            normalize_sql(
                "create table t(valid_from TEXT DEFAULT '' CHECK(valid_from != 'different'))",
                Some(&columns)
            )
        );
        assert_ne!(
            normalize_sql(
                "CREATE TABLE t(\"valid_from\" TEXT DEFAULT \"valid_from\")",
                Some(&columns)
            ),
            normalize_sql(
                "CREATE TABLE t(valid_from TEXT DEFAULT valid_from)",
                Some(&columns)
            ),
            "default quote is not a column declaration"
        );
        assert_eq!(
            normalize_definition(
                "CREATE /* format */ TABLE t(c TEXT -- format\n CHECK(c='--literal/*kept*/'))"
            ),
            normalize_definition("create table t(c text CHECK(c='--literal/*kept*/'))")
        );
        assert_ne!(
            normalize_definition("CHECK(c='--literal')"),
            normalize_definition("CHECK(c='literal')")
        );
    }

    #[test]
    fn definition_normalization_retains_literal_constraint_and_predicate_semantics() {
        assert_eq!(
            normalize_definition("CREATE INDEX i ON t (c) WHERE c = 'A  B'"),
            normalize_definition("create  index i on t(c) where c='A  B';")
        );
        for (left, right) in [
            ("CHECK(c='A  B')", "CHECK(c='A B')"),
            ("DEFAULT 'CURRENT_TIMESTAMP'", "DEFAULT CURRENT_TIMESTAMP"),
            ("CREATE UNIQUE INDEX i ON t(c)", "CREATE INDEX i ON t(c)"),
            (
                "CREATE INDEX i ON t(c) WHERE archived=0",
                "CREATE INDEX i ON t(c) WHERE archived=1",
            ),
            (
                "CHECK(c IN ('Raw','processed'))",
                "CHECK(c IN ('raw','processed'))",
            ),
        ] {
            assert_ne!(
                normalize_definition(left),
                normalize_definition(right),
                "{left} vs {right}"
            );
        }
    }
}
