//! Dispatch policy and invocation boundary shared by the memory server adapter.
//!
//! Policy, host capability probes and confined command construction live here.
//! Runtime orchestration, MCP config generation, run artifacts, and database
//! writes stay in `tachi-server`.

pub mod authority;
#[cfg(unix)]
mod bounded_probe;
pub mod certification;
mod dsh;
pub mod failure_tail;
pub mod identity;
mod launcher;
mod model_registry;
mod native_sandbox;
mod native_skill_ids;
pub mod path_gate;
pub mod policy;
pub mod predicate;
mod profiles;
mod registry;
mod routing;
pub mod signatures;
mod staff_config;

pub mod eval;
pub use authority::{
    compile_effective_contract, native_skill_requires_workspace_write, probe_provider_version,
    provider_has_sandbox_primitive, qualify_provider, transport_kind, Certification, ContractError,
    ContractInputs, EffectiveContract, Enforcement, ExcludedSkill, NetworkAuthority,
    ProviderQualification, SkillRequest, ToolAuthority, TransportKind, WorkspaceAuthority,
    CALLER_SANDBOX, CEILING_PROFILE, OPERATOR_BYPASS, PROVIDER_QUALIFICATIONS,
    SANDBOX_PRIMITIVE_PROVIDERS,
};
pub use certification::{
    parse_version_output, probe_backend_version, versions_match, CertificationReceipt,
    CertificationResult, CODEX_CLI_RECEIPT, CODEX_KILL_TEST_MATRIX, RECEIPTS,
};
pub use dsh::build_dsh_launch;
pub use identity::{
    lineages_compatible, model_lineage_id, provider_model_parts, DispatchAcknowledgement,
    DispatchIdentityEffective, DispatchIdentityObserved, DispatchIdentityReceipt,
    DispatchIdentityRequest, IdentityAttributionBasis, DISPATCH_IDENTITY_CONTRACT_ID,
    UNKNOWN_IDENTITY,
};
pub use launcher::{
    apply_codex_mcp_config, apply_codex_mcp_config_with_spawn, build_claude_launch,
    build_codex_launch, build_custom_launch, build_grok_launch, build_kimi_launch,
    is_trusted_dispatch_command, reject_unsupported_sandbox, resolve_permission_profile,
    tail_chars, validate_codex_sandbox, DispatchLaunchParams, LaunchCommand, PermissionProfile,
    CODEX_SANDBOX_VALUES,
};
pub use model_registry::{
    dispatch_model_card, resolve_dispatch_model, resolve_dispatch_model_card,
    resolve_dispatch_model_with_config, DispatchModelCard, DISPATCH_MODEL_CARDS,
    GLM_CODING_DEFAULT_MODEL, GLM_CODING_ENV_OVERRIDE, GLM_CODING_MODEL_ALIAS,
};
#[cfg(unix)]
pub use native_sandbox::mark_native_inherited_fds_cloexec;
pub use native_sandbox::{
    native_sandbox_available, native_sandbox_command, native_sandbox_command_with_options,
    native_sandbox_probe_error, native_sandbox_provider, NativeSandboxCommand,
    NativeSandboxOptions,
};
pub use native_skill_ids::{
    is_native_skill_id, NativeSkillId, CODING_ARCHITECTURE_DECISION, CODING_REFACTOR_CHECKLIST,
    CODING_SKILL_IDS, CODING_TEST_STRATEGY, SUPERPOWER_BRAINSTORMING, SUPERPOWER_EXECUTING_PLANS,
    SUPERPOWER_FINISHING_BRANCH, SUPERPOWER_REQUESTING_CODE_REVIEW, SUPERPOWER_SKILL_IDS,
    SUPERPOWER_SUBAGENT_DRIVEN_DEVELOPMENT, SUPERPOWER_VERIFICATION_BEFORE_COMPLETION,
    SUPERPOWER_WRITING_PLANS, WAZA_CHECK, WAZA_DESIGN, WAZA_HEALTH, WAZA_HUNT, WAZA_LEARN,
    WAZA_READ, WAZA_SKILL_IDS, WAZA_TACHI, WAZA_THINK, WAZA_WRITE,
};
pub use profiles::{
    dispatch_profile_alias, native_session_profile, profile_deprecated_aliases,
    profile_evidence_contract_json, profile_evidence_contract_json_with_overlay,
    profile_evidence_required, profile_evidence_required_with_overlay, profile_json,
    profile_json_with_loadout_and_evidence_contract, profile_json_with_overlay,
    profile_matches_agent, profile_projected_evidence_required_from_overlay,
    profile_required_skill_ids, profile_resolved_model, profile_skill_loadout_json,
    profile_uses_opencode_adapter, profile_weak_against, recommendation_identity_receipt,
    recommendation_identity_receipt_with_model, resolve_and_apply_dispatch_profile,
    resolve_and_apply_staff_assignment_profile,
    resolve_and_apply_staff_assignment_profile_with_config, resolve_dispatch_profile,
    resolved_profile_model_with_config, retired_dispatch_profile,
    seat_model_comes_from_staff_config, DispatchProfileAlias, DispatchProfileDef,
    NativeSessionPolicy, NativeSessionProfile, ResolvedDispatchProfile, DISPATCH_PROFILES,
    DISPATCH_PROFILE_ALIASES, MIN_ROUTE_POLICY_RULE_SAMPLES, PROFILE_CARD_OVERLAY_NS,
    ROUTE_POLICY_RULE_NS, ROUTE_POLICY_RULE_SCORE_BONUS,
};
pub use registry::{
    dispatch_agent_help_list, fallback_chain, mcp_inject_supported,
    native_session_adapter_available, native_session_command, normalize_dispatch_agent_name,
    resolve_dispatch_agent, DispatchAgentDef, DispatchMcpSupport, DISPATCH_AGENTS,
};
pub use routing::{
    build_dispatch_recommendation_response, build_profile_fallback_chain,
    build_route_policy_rule_loadout, build_route_policy_rule_loadout_for_models,
    classify_dispatch_risk, profile_role_matches, recommend_dispatch_profile_candidates,
    recommend_dispatch_profile_candidates_with_models, route_eval_rows, AppliedRoutePolicyRule,
    DispatchRisk, ProfileCandidate, RecommendationProfilePayload, RouteEvalRow,
    RouteEvidenceSource, RoutePerformanceRow, RoutePolicyRuleLoadout, RoutePolicyRuleRecord,
    RouteSubagentScore, SkippedRoutePolicyRule, NO_LEDGER_EVIDENCE_REASON,
    RETIRED_EVIDENCE_SOURCE_SKIP_REASON, ROUTE_EVIDENCE_SOURCE_DECISION_FACT_LEDGER,
};
pub use signatures::{
    dispatch_role_class, normalize_vendor, project_counter_clauses, resolve_signature_id,
    self_report_trust, signature_def, ProjectedCounterClause, Severity, SignatureDef,
    SignatureEvidenceRow, SignatureRowKind, ACT_R_ACTIVATION_FLOOR, ACT_R_DECAY_RATE,
    ACT_R_MIN_AGE_DAYS, COUNTER_CLAUSE_TOP_N, ERROR_SIGNATURE_TAXONOMY, SIGNATURE_ALIASES,
};
pub use staff_config::{load_staff_config, OpencodeStaffConfig, SeatModelConfig, StaffConfig};
pub use tachi_params::{
    ExecutionGrant, LaunchSpec, ResolvedStaffAssignment, StaffAssignmentRequest, StaffRunReceipt,
};
