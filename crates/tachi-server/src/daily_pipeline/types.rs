use crate::path_utils::{BackgroundPaths, CheckedDb};
use crate::server_state::DbScope;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DailyPipelineReport {
    pub date: String,
    pub database_stats: DailyStageReport,
    pub truth_maintenance: DailyStageReport,
    pub routing_stats: DailyStageReport,
}

impl DailyPipelineReport {
    pub(crate) fn summary(&self) -> String {
        format!(
            "date={} database_stats={} truth_maintenance={} routing_stats={}",
            self.date,
            self.database_stats.status,
            self.truth_maintenance.status,
            self.routing_stats.status
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DailyStageReport {
    pub status: String,
    pub summary: String,
    pub details: Value,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DailyHealthPayload {
    pub(crate) date: String,
    pub(crate) generated_at: String,
    pub(crate) manifest_path: String,
    pub(crate) databases: Vec<DatabaseStats>,
}

#[derive(Debug, Clone)]
pub(crate) enum DailySource {
    Configured(PathBuf),
    Manifest(crate::manifest::DbEntry),
}

#[derive(Debug, Clone)]
pub(crate) struct ManifestDbTarget {
    pub(crate) source: DailySource,
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) db: DailyTargetDb,
    pub(crate) role: String,
    pub(crate) owner: String,
    pub(crate) schema_kind: String,
    pub(crate) allow_write: bool,
    pub(crate) last_classification: String,
}

/// Preserve a target-specific selection failure for health and maintenance accounting.
#[derive(Debug, Clone)]
pub(crate) enum DailyTargetDb {
    Checked(CheckedDb),
    Unavailable { path: PathBuf, error: String },
}

impl DailyTargetDb {
    pub(super) fn path(&self) -> &std::path::Path {
        match self {
            Self::Checked(db) => &db.path,
            Self::Unavailable { path, .. } => path,
        }
    }

    pub(super) fn for_open(&self, app_home: &std::path::Path) -> Result<&CheckedDb, String> {
        match self {
            Self::Checked(db) => {
                BackgroundPaths::new(app_home)
                    .and_then(|paths| paths.recheck(db))
                    .map_err(|e| e.to_string())?;
                Ok(db)
            }
            Self::Unavailable { error, .. } => Err(error.clone()),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TruthMaintenanceRoute {
    pub(crate) target_db: DbScope,
    pub(crate) binding: crate::server_methods::BackgroundBinding,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DatabaseStats {
    pub(crate) name: String,
    pub(crate) path: String,
    pub(crate) role: String,
    pub(crate) owner: String,
    pub(crate) schema_kind: String,
    pub(crate) allow_write: bool,
    pub(crate) last_classification: String,
    pub(crate) total_entries: i64,
    pub(crate) new_today: i64,
    pub(crate) duplicate_count: i64,
    pub(crate) stale_days: i64,
    pub(crate) groups: Vec<CategorySourceCount>,
    pub(crate) duplicate_summaries: Vec<DuplicateSummary>,
    pub(crate) error: Option<String>,
}

pub(crate) use memcore::{
    CategorySourceGroup as CategorySourceCount, DuplicateSummaryRow as DuplicateSummary,
    EvalEvidenceRow,
};
