mod coerce;
/// CurrentTruth v1 (#1696, first executable slice of #1297): the
/// append-only assertion authority for typed GitHub-object facts, the
/// deterministic `current | superseded | conflicted | unknown` reducer,
/// stale-handoff evaluation, the derived open-action projection, and the
/// #1693 consumer read surface. Exposed as a named module for the same
/// reason as `taskintent` — its item names (`AssertionV1`, `PredicateV1`,
/// …) are truth-shaped, not param-shaped.
#[cfg(feature = "admin")]
pub mod current_truth;
#[cfg(feature = "admin")]
mod dlq;
#[cfg(feature = "admin")]
mod facade;
#[cfg(feature = "admin")]
mod foundry;
#[cfg(feature = "admin")]
mod hub;
#[cfg(feature = "admin")]
mod knowledge_artifact;
#[cfg(feature = "admin")]
mod lane_card_governance;
mod memory;
#[cfg(feature = "admin")]
mod peer;
pub mod portable;
mod project_db;
#[cfg(feature = "admin")]
mod recall_evidence;
#[cfg(feature = "admin")]
mod refinery;
#[cfg(feature = "admin")]
mod sandbox;
#[cfg(feature = "admin")]
mod status;
/// Host TaskIntent bridge (tachi#1840): the V2a vertical over existing
/// staffing/dispatch/eval truth — wire types + golden, TB-7 idempotency,
/// three-dimension projections, intervention/stop law, result projection.
/// Exposed as a named module (its item names — `TaskRef`, `Capability`,
/// … — are bridge-shaped, not param-shaped; callers read better
/// qualified).
#[cfg(feature = "admin")]
pub mod taskintent;
/// chrono-parity timestamp strings during the jiff migration (#2361):
/// persisted/wire-visible formats keep chrono's to_rfc3339 normal form.
#[cfg(feature = "admin")]
mod time_compat;
pub mod util;
/// Unified Work Read Model (#1693): the rebuildable projection over
/// CurrentTruth consumer views, WorkClaim leases, staffing run receipts,
/// ExecEnv identity, verification/adjudication facts, and (once #1679
/// lands) delivery. Exposed as a named module for the same reason as
/// `current_truth` — its item names (`WorkReadModelV1`, `WorkKey`, …) are
/// projection-shaped, not param-shaped.
#[cfg(feature = "admin")]
pub mod work_read_model;

#[cfg(feature = "admin")]
pub use dlq::*;
#[cfg(feature = "admin")]
pub use facade::*;
#[cfg(feature = "admin")]
pub use foundry::*;
#[cfg(feature = "admin")]
pub use hub::{
    AuditLogParams, ExportSkillsParams, HubDiscoverParams, HubFeedbackParams, HubGetParams,
    HubRegisterParams, HubReviewParams, HubSetEnabledParams,
};
#[cfg(feature = "admin")]
pub use knowledge_artifact::*;
#[cfg(feature = "admin")]
pub use lane_card_governance::*;
pub use memory::*;
#[cfg(feature = "admin")]
pub use peer::*;
pub use project_db::*;
#[cfg(feature = "admin")]
pub use recall_evidence::*;
#[cfg(feature = "admin")]
pub use refinery::*;
#[cfg(feature = "admin")]
pub use sandbox::*;
#[cfg(feature = "admin")]
pub use status::*;

/// Public value-level coercion helpers shared with callers outside this
/// crate (e.g. the RPC transport layer, see #970) that need the same
/// lenient Null/Number/String coercion `TachiTaskParams` and friends use
/// via `deserialize_with`, but as a plain function on a `&serde_json::Value`
/// rather than a serde deserializer. Only the lenient, non-erroring helper
/// is exported; the strict `deserialize_with` functions stay crate-private
/// since they're serde plumbing, not a public API surface.
pub use coerce::opt_u64_from_value;
