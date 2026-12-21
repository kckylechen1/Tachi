use super::SnapshotError;
use crate::{DomainFilter, PortableImportEntry};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReferencePolicy {
    #[default]
    RejectDangling,
    IncludeAuthorizedClosure,
    ExplicitlyDetach,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportSelection {
    pub domains: DomainFilter,
    /// Literal, case-sensitive prefix. Include a trailing slash for descendants.
    pub path_prefix: Option<String>,
    pub include_archived: bool,
    pub include_vectors: bool,
    pub include_typed_records: bool,
    pub reference_policy: ReferencePolicy,
}

impl ExportSelection {
    pub(super) fn select(
        &self,
        mut rows: BTreeMap<String, PortableImportEntry>,
        excluded: HashSet<String>,
    ) -> Result<Vec<PortableImportEntry>, SnapshotError> {
        let mut pending: Vec<_> = rows
            .values()
            .filter(|r| {
                (self.include_archived || !r.entry.archived)
                    && self
                        .path_prefix
                        .as_ref()
                        .is_none_or(|p| r.entry.path.starts_with(p))
            })
            .map(|r| r.entry.id.clone())
            .collect();
        let mut selected: HashSet<_> = pending.iter().cloned().collect();
        let mut output = BTreeMap::new();
        while let Some(id) = pending.pop() {
            let mut row = rows.remove(&id).expect("queued once from authorized rows");
            let mut keep = |target: &str| -> Result<bool, SnapshotError> {
                if selected.contains(target) {
                    return Ok(true);
                }
                match self.reference_policy {
                    ReferencePolicy::ExplicitlyDetach => Ok(false),
                    ReferencePolicy::IncludeAuthorizedClosure if excluded.contains(target) => {
                        Err(SnapshotError::UnauthorizedReference(id.clone()))
                    }
                    ReferencePolicy::IncludeAuthorizedClosure if rows.contains_key(target) => {
                        selected.insert(target.to_owned());
                        pending.push(target.to_owned());
                        Ok(true)
                    }
                    _ => Err(SnapshotError::DanglingReference(id.clone(), target.into())),
                }
            };
            if let Some(target) = &row.superseded_by {
                if !keep(target)? {
                    row.superseded_by = None;
                }
            }
            if let Some(meta) = row.entry.metadata.as_object_mut() {
                for key in ["superseded_by", "supersedes", "source_memory_id"] {
                    if let Some(target) = meta.get(key).and_then(|v| v.as_str()) {
                        if !keep(target)? {
                            meta.remove(key);
                        }
                    }
                }
                if let Some(ids) = meta.get_mut("source_memory_ids") {
                    let invalid = || {
                        SnapshotError::InvalidSchema(format!("invalid source_memory_ids on {id}"))
                    };
                    let list = ids.as_array_mut().ok_or_else(invalid)?;
                    for index in (0..list.len()).rev() {
                        if !keep(list[index].as_str().ok_or_else(invalid)?)? {
                            list.remove(index);
                        }
                    }
                }
            }
            output.insert(id, row);
        }
        Ok(output.into_values().collect())
    }
}
