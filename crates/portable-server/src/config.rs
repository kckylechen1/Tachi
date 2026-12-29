//! Boot configuration for the portable server.
//!
//! Flags win over env; env wins over defaults. Kept to a hand-rolled parser so
//! the crate pulls no CLI framework — the surface is intentionally tiny.
//!
//! | flag | env | default | meaning |
//! | :- | :- | :- | :- |
//! | `--global-db <path>` | `PORTABLE_MEMORY_DB` | in-memory | kernel DB file |
//! | `--decay-policy <name>` | `PORTABLE_DECAY_POLICY` | `default` | #791 scorer hook |
//! | `--allowed-domains <csv>` | `PORTABLE_ALLOWED_DOMAINS` | unrestricted | permit only named domains, excluding untagged rows |
//! | `--agent-domain <name>` | `PORTABLE_AGENT_DOMAIN` | unset | bind the agent selector within the allowlist |
//! | `--allow-delete` | `PORTABLE_ALLOW_DELETE=true` | off | enable permanent deletion |
//! | `--daemon` | `PORTABLE_DAEMON=true` | off (stdio) | serve streamable HTTP on loopback instead of stdio (tachi #938) |
//! | `--port <n>` | `PORTABLE_PORT` | `7919` | loopback port for `--daemon` mode; ignored in stdio mode |
//! | `--allow-schema-migration` | `PORTABLE_ALLOW_SCHEMA_MIGRATION=true` | off (refuse) | #1119: authorize migrating an EXISTING older-schema persistent DB forward in place; translated into a typed `memcore::MigrationAuthority`, never a process env var read by the gate itself |
//! | `--typed-records-config <path>` | none | off | trusted private-stdio kind registry, exact store role and per-kind writer grant |

//!
//! With `remote-retrieval`, `VOYAGE_API_KEY` enables document and query embedding
//! and reranking in the default `auto` mode. `PORTABLE_RETRIEVAL_MODE=offline`
//! disables all provider calls. `required` propagates query embedding failures.
//! Set `PORTABLE_EMBED_ON_SAVE` or `PORTABLE_RERANK` to false to opt out.
//! `--adaptive-rerank` or `PORTABLE_ADAPTIVE_RERANK=true` skips reranking
//! for single hits and confident lexical leaders when all results fit.
//! `--backfill-embeddings` processes the global database by default. Select
//! the first project database with `--backfill-scope project`. Use
//! `--reembed-mismatched` to also replace outdated embeddings,
//! `--backfill-dry-run` for counts only, `--backfill-limit N` for the worklist
//! and `--backfill-batch-size N` for the maximum documents per request.

use std::sync::Arc;

#[cfg(feature = "remote-retrieval")]
use portable_kernel::retrieval::{
    BackfillRequest, RetrievalMode, RetrievalPolicy, RetrievalProviders, RetrievalService,
    NATIVE_DIMENSIONS,
};
use portable_kernel::{
    DecayPolicy, DomainFilter, KernelPolicy, RecordKind, RecordKindId, RecordRegistry, RecordWriter,
};
use serde::Deserialize;

#[cfg(feature = "remote-retrieval")]
fn retrieval(
    env: impl Fn(&str) -> Option<String>,
    adaptive_rerank: bool,
) -> Result<RetrievalService, String> {
    use tachi_model_http::{SecretString, VoyageClient, VoyageConfig};
    let value = |key: &str| {
        env(key)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let mode = match value("PORTABLE_RETRIEVAL_MODE").as_deref() {
        None | Some("auto") => RetrievalMode::Auto,
        Some("offline") => RetrievalMode::Offline,
        Some("required") => RetrievalMode::Required,
        _ => return Err("expected offline, auto or required for PORTABLE_RETRIEVAL_MODE".into()),
    };
    let mut policy = RetrievalPolicy {
        mode,
        embed_on_save: value("PORTABLE_EMBED_ON_SAVE").is_none_or(|s| is_truthy(&s)),
        adaptive_rerank: adaptive_rerank
            || value("PORTABLE_ADAPTIVE_RERANK").is_some_and(|s| is_truthy(&s)),
        rerank_enabled: value("PORTABLE_RERANK").is_none_or(|s| is_truthy(&s)),
        ..Default::default()
    };
    if let Some(ms) = value("PORTABLE_REMOTE_TIMEOUT_MS") {
        policy.remote_timeout_ms = ms
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or("invalid PORTABLE_REMOTE_TIMEOUT_MS")?;
    }
    let mut providers = RetrievalProviders::default();
    if mode != RetrievalMode::Offline {
        if let Some(key) = value("VOYAGE_API_KEY") {
            let config = VoyageConfig {
                base_url: value("VOYAGE_BASE_URL")
                    .unwrap_or_else(|| "https://api.voyageai.com".into()),
                embedding_model: value("VOYAGE_EMBEDDING_MODEL")
                    .unwrap_or_else(|| "voyage-4".into()),
                rerank_model: value("VOYAGE_RERANK_MODEL").unwrap_or_else(|| "rerank-3".into()),
                dimensions: NATIVE_DIMENSIONS,
                timeout_ms: policy.remote_timeout_ms,
            };
            let client = Arc::new(
                VoyageClient::new(config, SecretString::new(key)).map_err(|e| e.to_string())?,
            );
            providers.embedder = Some(client.clone());
            providers.reranker = Some(client);
        }
    }
    Ok(RetrievalService {
        providers,
        policy,
        ..Default::default()
    })
}

/// Loaded only from an owner-supplied startup file, never from MCP input.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TypedRecordsConfig {
    pub role: String,
    pub actor: String,
    pub allowed: Vec<RecordKindId>,
    pub kinds: Vec<RecordKind>,
}

impl TypedRecordsConfig {
    fn read(path: &str) -> Result<Self, String> {
        let contents = std::fs::read_to_string(path)
            .map_err(|error| format!("read typed-records startup config {path}: {error}"))?;
        serde_json::from_str(&contents)
            .map_err(|error| format!("invalid typed-records startup config: {error}"))
    }

    pub fn bind(&self) -> Result<(KernelPolicy, RecordWriter), String> {
        let registry =
            RecordRegistry::new(self.kinds.clone()).map_err(|error| error.to_string())?;
        if self
            .allowed
            .iter()
            .any(|id| !registry.definitions().any(|kind| &kind.id == id))
        {
            return Err(
                "typed writer grant names a kind/version absent from the startup registry"
                    .to_string(),
            );
        }
        let writer = RecordWriter::from_host_config(&self.actor, &self.role, self.allowed.clone())
            .map_err(|error| error.to_string())?;
        let policy = KernelPolicy {
            record_registry: Some(Arc::new(registry)),
            ..KernelPolicy::default()
        };
        Ok((policy, writer))
    }
}

/// Sentinel db path meaning "open an ephemeral in-memory store".
pub const IN_MEMORY: &str = ":memory:";

/// Default `--daemon` loopback port. Deliberately not the full tachi-server
/// daemon's port (6919, see `tachi-server`'s bootstrap) — the two daemons are
/// meant to run side by side on one workstation without a port collision.
pub const DEFAULT_PORT: u16 = 7919;

#[derive(Clone, Default)]
pub struct HostPolicy {
    pub allowed: DomainFilter,
    pub agent_domain: Option<String>,
    pub allow_delete: bool,
}
impl HostPolicy {
    pub(crate) fn resolve(&self, name: String) -> Result<String, String> {
        let name = if name == "agent" {
            self.agent_domain
                .clone()
                .ok_or("agent domain is not configured")?
        } else {
            name
        };
        if !self.allowed.allows(Some(&name)) {
            return Err("Forbidden domain".into());
        }
        Ok(name)
    }
    pub(crate) fn filter(
        &self,
        domain: Option<String>,
        domains: Option<Vec<String>>,
    ) -> Result<DomainFilter, String> {
        match (domain, domains) {
            (Some(_), Some(_)) => return Err("domain and domains are mutually exclusive".into()),
            (None, None) => return Ok(self.allowed.clone()),
            (Some(name), None) => DomainFilter::One(self.resolve(name)?),
            (None, Some(names)) => DomainFilter::AnyOf(
                names
                    .into_iter()
                    .map(|name| self.resolve(name))
                    .collect::<Result<_, _>>()?,
            ),
        }
        .normalized()
        .map_err(|e| e.to_string())
    }
}

fn supported_flags(separator: &str) -> String {
    let flags = [
        "-h, --help",
        "-V, --version",
        "--global-db <path>",
        "--project-db <path>",
        "--decay-policy <name>",
        "--allowed-domains <csv>",
        "--agent-domain <name>",
        "--allow-delete",
        "--daemon",
        "--port <n>",
        "--allow-schema-migration",
        "--typed-records-config <path>",
    ];
    #[cfg(feature = "remote-retrieval")]
    let flags = [
        &flags[..],
        &[
            "--adaptive-rerank",
            "--backfill-embeddings",
            "--backfill-dry-run",
            "--backfill-limit <n>",
            "--backfill-batch-size <n>",
            "--reembed-mismatched",
            "--backfill-scope <global|project>",
        ],
    ]
    .concat();
    flags.join(separator)
}

pub fn cli_info(arg: &str) -> Option<String> {
    match arg {
        "--help" | "-h" => Some(format!(
            "Usage: portable-server [OPTIONS]\n\nServe MCP over stdio or loopback HTTP (--daemon).\n\nOptions:\n  {}",
            supported_flags("\n  ")
        )),
        "--version" | "-V" => Some(format!(
            "portable-server {}+git-{} (built {})",
            env!("CARGO_PKG_VERSION"), env!("GIT_SHA"), env!("BUILD_TIME")
        )),
        _ => None,
    }
}

#[cfg(feature = "remote-retrieval")]
#[derive(Clone, Copy, Default)]
pub enum BackfillScope {
    #[default]
    Global,
    Project,
}

pub struct Config {
    pub host: HostPolicy,
    #[cfg(feature = "remote-retrieval")]
    pub retrieval: RetrievalService,
    #[cfg(feature = "remote-retrieval")]
    pub backfill: Option<BackfillRequest>,
    #[cfg(feature = "remote-retrieval")]
    pub backfill_scope: BackfillScope,
    /// DB path, or [`IN_MEMORY`] for an ephemeral store.
    pub db_path: String,
    /// Project databases attached to the global kernel store. The runtime keeps
    /// a collection so future store classes do not force a two-slot redesign.
    pub project_db_paths: Vec<String>,
    /// Name of the selected decay policy (for status/reporting).
    pub decay_policy_name: String,
    /// Resolved policy; `None` = kernel default (current behavior).
    pub decay_policy: Option<Arc<dyn DecayPolicy>>,
    /// `true` selects `--daemon` (streamable HTTP on loopback) instead of the
    /// default stdio transport.
    pub daemon: bool,
    /// Loopback port for `--daemon` mode. Ignored in stdio mode.
    pub port: u16,
    /// #1119: explicit opt-in to migrate an EXISTING older-schema persistent
    /// DB forward in place (both `db_path` and every `project_db_paths`
    /// entry). Default `false` (fail-closed): `main.rs` translates this into
    /// a typed `memcore::MigrationAuthority::Allow` / `Deny` at the DB-open
    /// call site — never a process env var read by the gate itself. Has no
    /// effect on in-memory stores (always fresh, never gated).
    pub allow_schema_migration: bool,
    pub typed_records: Option<TypedRecordsConfig>,
}

impl Config {
    #[cfg(feature = "remote-retrieval")]
    pub fn backfill_path(&self) -> Result<&str, String> {
        let (path, flag) = match self.backfill_scope {
            BackfillScope::Global => (Some(&self.db_path), "--global-db"),
            BackfillScope::Project => (self.project_db_paths.first(), "--project-db"),
        };
        path.map(String::as_str)
            .filter(|p| !p.trim().is_empty() && *p != IN_MEMORY && self.typed_records.is_none())
            .ok_or_else(|| format!("backfill requires a persistent ordinary {flag}"))
    }

    /// Build from process args + environment. Returns a human-readable error
    /// string on malformed flags or an unknown decay policy.
    pub fn from_args_and_env() -> Result<Self, String> {
        Self::parse(std::env::args().skip(1), |k| std::env::var(k).ok())
    }

    /// Testable core: parse an arbitrary arg iterator with an env lookup fn.
    pub fn parse<I, F>(args: I, env: F) -> Result<Self, String>
    where
        I: IntoIterator<Item = String>,
        F: Fn(&str) -> Option<String>,
    {
        let mut db_path: Option<String> = None;
        let mut project_db_paths = Vec::new();
        let mut decay_policy_name: Option<String> = None;
        let mut daemon = false;
        let mut port: Option<u16> = None;
        let mut allow_schema_migration = false;
        let mut typed_records_path = None;
        let mut allowed = env("PORTABLE_ALLOWED_DOMAINS");
        let mut agent_domain = env("PORTABLE_AGENT_DOMAIN");
        let mut allow_delete = env("PORTABLE_ALLOW_DELETE").is_some_and(|s| is_truthy(&s));

        #[cfg(feature = "remote-retrieval")]
        let mut adaptive_rerank = false;
        #[cfg(feature = "remote-retrieval")]
        let mut backfill = false;
        #[cfg(feature = "remote-retrieval")]
        let mut request = BackfillRequest::default();
        #[cfg(feature = "remote-retrieval")]
        let mut backfill_scope = BackfillScope::Global;
        let mut it = args.into_iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--allow-delete" => allow_delete = true,
                "--allowed-domains" | "--agent-domain" => {
                    let value = it
                        .next()
                        .filter(|v| !v.starts_with("--"))
                        .ok_or_else(|| format!("{arg} requires a value"))?;
                    if arg == "--allowed-domains" {
                        allowed = Some(value)
                    } else {
                        agent_domain = Some(value)
                    }
                }
                other if other.starts_with("--allowed-domains=") => {
                    allowed = Some(other["--allowed-domains=".len()..].into())
                }
                other if other.starts_with("--agent-domain=") => {
                    agent_domain = Some(other["--agent-domain=".len()..].into())
                }
                #[cfg(feature = "remote-retrieval")]
                "--adaptive-rerank" => adaptive_rerank = true,
                #[cfg(feature = "remote-retrieval")]
                "--backfill-embeddings" | "--backfill-dry-run" | "--reembed-mismatched" => {
                    request.reembed_mismatched |= arg == "--reembed-mismatched";
                    request.dry_run |= arg == "--backfill-dry-run";
                    backfill = true;
                }
                #[cfg(feature = "remote-retrieval")]
                other if other == "--backfill-scope" || other.starts_with("--backfill-scope=") => {
                    let value = other
                        .strip_prefix("--backfill-scope=")
                        .map(str::to_owned)
                        .or_else(|| it.next());
                    backfill_scope = match value.as_deref() {
                        Some("global") => BackfillScope::Global,
                        Some("project") => BackfillScope::Project,
                        _ => return Err("--backfill-scope requires global or project".into()),
                    };
                }
                #[cfg(feature = "remote-retrieval")]
                "--backfill-limit" | "--backfill-batch-size" => {
                    let n = it
                        .next()
                        .and_then(|v| v.parse::<usize>().ok())
                        .filter(|n| *n > 0)
                        .ok_or_else(|| format!("{arg} requires a positive integer"))?;
                    if arg == "--backfill-limit" {
                        request.limit = n
                    } else {
                        request.batch_size = n
                    }
                }
                "--global-db" => {
                    db_path = Some(
                        it.next()
                            .ok_or_else(|| "--global-db requires a path".to_string())?,
                    );
                }
                "--project-db" => {
                    project_db_paths.push(
                        it.next()
                            .ok_or_else(|| "--project-db requires a path".to_string())?,
                    );
                }
                "--decay-policy" => {
                    decay_policy_name = Some(
                        it.next()
                            .ok_or_else(|| "--decay-policy requires a name".to_string())?,
                    );
                }
                "--daemon" => {
                    daemon = true;
                }
                "--allow-schema-migration" => {
                    allow_schema_migration = true;
                }
                "--typed-records-config" if typed_records_path.is_none() => {
                    typed_records_path = Some(
                        it.next()
                            .filter(|path| !path.trim().is_empty() && !path.starts_with('-'))
                            .ok_or_else(|| "--typed-records-config requires a path".to_string())?,
                    );
                }
                "--port" => {
                    let raw = it
                        .next()
                        .ok_or_else(|| "--port requires a number".to_string())?;
                    port = Some(parse_port(&raw)?);
                }
                other if other.starts_with("--global-db=") => {
                    db_path = Some(other["--global-db=".len()..].to_string());
                }
                other if other.starts_with("--project-db=") => {
                    project_db_paths.push(other["--project-db=".len()..].to_string());
                }
                other if other.starts_with("--decay-policy=") => {
                    decay_policy_name = Some(other["--decay-policy=".len()..].to_string());
                }
                other if other.starts_with("--port=") => {
                    port = Some(parse_port(&other["--port=".len()..])?);
                }
                other
                    if other.starts_with("--typed-records-config=")
                        && typed_records_path.is_none() =>
                {
                    let path = &other["--typed-records-config=".len()..];
                    if path.trim().is_empty() {
                        return Err("--typed-records-config requires a path".to_string());
                    }
                    typed_records_path = Some(path.to_string());
                }
                other => {
                    return Err(format!(
                        "unknown argument '{other}' (supported: {})",
                        supported_flags(", ")
                    ));
                }
            }
        }

        let db_path = db_path
            .or_else(|| env("PORTABLE_MEMORY_DB"))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| IN_MEMORY.to_string());

        if project_db_paths.is_empty() {
            if let Some(path) = env("PORTABLE_PROJECT_DB").filter(|path| !path.trim().is_empty()) {
                project_db_paths.push(path);
            }
        }

        let decay_policy_name = decay_policy_name
            .or_else(|| env("PORTABLE_DECAY_POLICY"))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "default".to_string());

        let decay_policy = crate::decay::resolve(&decay_policy_name)?;

        let daemon = daemon
            || env("PORTABLE_DAEMON")
                .map(|v| is_truthy(&v))
                .unwrap_or(false);

        let port = match port {
            Some(p) => p,
            None => match env("PORTABLE_PORT") {
                Some(v) if !v.trim().is_empty() => parse_port(&v)?,
                _ => DEFAULT_PORT,
            },
        };

        let allow_schema_migration = allow_schema_migration
            || env("PORTABLE_ALLOW_SCHEMA_MIGRATION")
                .map(|v| is_truthy(&v))
                .unwrap_or(false);

        if daemon && typed_records_path.is_some() {
            return Err("typed-records writer configuration is private-stdio-only; HTTP typed writes are disabled".to_string());
        }
        if typed_records_path.is_some() && (db_path == IN_MEMORY || db_path.is_empty()) {
            return Err("typed records require a persistent --global-db path".to_string());
        }
        let typed_records = typed_records_path
            .as_deref()
            .map(TypedRecordsConfig::read)
            .transpose()?;

        let allowed = match allowed {
            None => DomainFilter::AllAuthorized,
            Some(csv) => DomainFilter::AnyOf(csv.split(',').map(|s| s.trim().to_owned()).collect())
                .normalized()
                .map_err(|e| e.to_string())?,
        };
        let agent_domain = agent_domain.map(|s| s.trim().to_owned());
        if agent_domain.as_deref() == Some("") {
            return Err("empty agent domain".into());
        }
        #[cfg(feature = "remote-retrieval")]
        {
            request.domains = allowed.clone();
        }
        let config = Self {
            host: HostPolicy {
                allowed,
                agent_domain,
                allow_delete,
            },
            #[cfg(feature = "remote-retrieval")]
            retrieval: retrieval(env, adaptive_rerank)?,
            #[cfg(feature = "remote-retrieval")]
            backfill: backfill.then_some(request),
            #[cfg(feature = "remote-retrieval")]
            backfill_scope,
            db_path,
            project_db_paths,
            decay_policy_name,
            decay_policy,
            daemon,
            port,
            allow_schema_migration,
            typed_records,
        };
        #[cfg(feature = "remote-retrieval")]
        if backfill || matches!(backfill_scope, BackfillScope::Project) {
            config.backfill_path()?;
        }
        Ok(config)
    }
}

/// Parse a `--port` / `PORTABLE_PORT` value into a `u16`, erroring on
/// anything that isn't a plain non-negative integer in `0..=65535`.
fn parse_port(raw: &str) -> Result<u16, String> {
    raw.trim()
        .parse::<u16>()
        .map_err(|_| format!("invalid port '{raw}' (expected a number in 0-65535)"))
}

/// Truthy env-var parsing for `PORTABLE_DAEMON`, matching the boolean-flag
/// convention already used by `TACHI_TRADING_HOURS_GUARD` elsewhere in this
/// workspace: `1`/`true`/`yes`/`on` (case-insensitive) enable, anything else
/// (including unset) does not.
fn is_truthy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[cfg(test)]
pub(crate) fn typed_fixture_value() -> serde_json::Value {
    let kinds = ["user.preference", "user.episode"].into_iter().map(|name| serde_json::json!({
        "id":{"name":name,"version":1},
        "key_schema":{
            "$schema":"https://json-schema.org/draft/2020-12/schema",
            "type":"object","additionalProperties":false,
            "properties":{"id":{"type":"string","minLength":1},"revision":{"type":"string","minLength":1}},
            "required":["id","revision"]
        },
        "payload_schema":{
            "$schema":"https://json-schema.org/draft/2020-12/schema",
            "type":"object","additionalProperties":false,
            "properties":{"text":{"type":"string","minLength":1}},"required":["text"]
        }
    })).collect::<Vec<_>>();
    serde_json::json!({
        "role":"assistant", "actor":"private-stdio-host",
        "allowed":[{"name":"user.preference","version":1}], "kinds":kinds
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "remote-retrieval")]
    #[test]
    fn adaptive_rerank_is_opt_in_via_flag_or_env() {
        for (args, value, expected) in [
            (vec![], None, false),
            (vec![], Some("YeS"), true),
            (vec!["--adaptive-rerank".into()], Some("off"), true),
        ] {
            let config = Config::parse(args, |key| match key {
                "PORTABLE_ADAPTIVE_RERANK" => value.map(str::to_owned),
                _ => None,
            })
            .unwrap();
            assert_eq!(config.retrieval.policy.adaptive_rerank, expected);
        }
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn typed_startup_config_is_strict_and_has_no_request_driven_grants() {
        let fixture = typed_fixture_value();
        let typed: TypedRecordsConfig = serde_json::from_value(fixture.clone()).unwrap();
        assert!(typed.bind().is_ok());
        let mut unexpected = fixture.clone();
        unexpected["writer_override"] = serde_json::json!("client");
        assert!(serde_json::from_value::<TypedRecordsConfig>(unexpected).is_err());
        let mut undeclared = fixture;
        undeclared["allowed"][0]["name"] = serde_json::json!("undeclared.kind");
        let typed: TypedRecordsConfig = serde_json::from_value(undeclared).unwrap();
        assert!(typed.bind().is_err());
    }

    #[test]
    fn typed_config_file_loads_only_by_explicit_flag_and_daemon_refuses_it() {
        let path = std::env::temp_dir().join(format!(
            "portable-typed-config-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, typed_fixture_value().to_string()).unwrap();
        let mut args = vec![
            "--typed-records-config".to_string(),
            path.to_string_lossy().to_string(),
        ];
        assert!(Config::parse(args.clone(), no_env)
            .err()
            .expect("typed config without persistent storage must refuse")
            .contains("persistent --global-db"));
        args.extend([
            "--global-db".to_string(),
            path.with_extension("db").to_string_lossy().into_owned(),
        ]);
        let configured = Config::parse(args.clone(), no_env).unwrap();
        assert_eq!(configured.typed_records.unwrap().role, "assistant");
        let mut daemon_args = args.clone();
        daemon_args.push("--daemon".to_string());
        assert!(Config::parse(daemon_args, no_env).is_err());
        assert!(Config::parse(args, |key| (key == "PORTABLE_DAEMON")
            .then(|| "true".to_string()))
        .is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn defaults_to_in_memory_and_default_policy() {
        let c = Config::parse(Vec::<String>::new(), no_env).expect("parse");
        assert_eq!(c.db_path, IN_MEMORY);
        assert!(c.project_db_paths.is_empty());
        assert_eq!(c.decay_policy_name, "default");
        assert!(c.decay_policy.is_none());
        assert!(c.typed_records.is_none(), "typed records must default off");
        assert!(!c.daemon, "daemon mode must default off (stdio)");
        assert_eq!(c.port, DEFAULT_PORT);
        assert_eq!(
            DEFAULT_PORT, 7919,
            "must not default to the full daemon's 6919"
        );
        assert!(
            !c.allow_schema_migration,
            "schema-migration authority must default off (fail-closed, #1119)"
        );
    }

    /// #1119 discriminating test 1: the flag parses into `Config`.
    #[test]
    fn allow_schema_migration_flag_sets_config_field() {
        let args = vec!["--allow-schema-migration".to_string()];
        let c = Config::parse(args, no_env).expect("parse");
        assert!(c.allow_schema_migration);
    }

    #[test]
    fn allow_schema_migration_env_fallback_is_truthy_parsed() {
        let env = |k: &str| match k {
            "PORTABLE_ALLOW_SCHEMA_MIGRATION" => Some("true".to_string()),
            _ => None,
        };
        let c = Config::parse(Vec::<String>::new(), env).expect("parse");
        assert!(c.allow_schema_migration);

        let env_off = |k: &str| match k {
            "PORTABLE_ALLOW_SCHEMA_MIGRATION" => Some("nah".to_string()),
            _ => None,
        };
        let c_off = Config::parse(Vec::<String>::new(), env_off).expect("parse");
        assert!(
            !c_off.allow_schema_migration,
            "non-truthy PORTABLE_ALLOW_SCHEMA_MIGRATION must not enable migration authority"
        );
    }

    #[test]
    fn flags_win_and_flat_policy_resolves() {
        let args = vec![
            "--global-db".to_string(),
            "/tmp/mem.db".to_string(),
            "--decay-policy".to_string(),
            "flat".to_string(),
        ];
        let env = |k: &str| match k {
            "PORTABLE_MEMORY_DB" | "PORTABLE_DECAY_POLICY" => Some("ignored".to_string()),
            _ => None,
        };
        let c = Config::parse(args, env).expect("parse");
        assert_eq!(c.db_path, "/tmp/mem.db");
        assert!(c.project_db_paths.is_empty());
        assert_eq!(c.decay_policy_name, "flat");
        assert!(c.decay_policy.is_some());
    }

    #[test]
    fn env_fallback_applies_when_no_flags() {
        let env = |k: &str| match k {
            "PORTABLE_MEMORY_DB" => Some("/var/mem.db".to_string()),
            "PORTABLE_DECAY_POLICY" => Some("default".to_string()),
            _ => None,
        };
        let c = Config::parse(Vec::<String>::new(), env).expect("parse");
        assert_eq!(c.db_path, "/var/mem.db");
        assert_eq!(c.decay_policy_name, "default");
    }

    #[test]
    fn unknown_policy_errors() {
        let args = vec!["--decay-policy".to_string(), "bogus".to_string()];
        assert!(Config::parse(args, no_env).is_err());
    }

    #[cfg(feature = "remote-retrieval")]
    #[test]
    fn reembed_mismatched_selects_a_persistent_project() {
        let parse = |args: &[&str]| Config::parse(args.iter().map(|v| v.to_string()), no_env);
        let config = parse(&[
            "--reembed-mismatched",
            "--backfill-scope",
            "project",
            "--project-db=notes.db",
        ])
        .unwrap();
        assert_eq!(config.backfill_path().unwrap(), "notes.db");
        assert!(config.backfill.unwrap().reembed_mismatched);
        for value in [
            "--project-db=:memory:",
            "--project-db=",
            "--global-db=global.db",
        ] {
            assert!(parse(&["--backfill-embeddings", "--backfill-scope=project", value]).is_err());
        }
        assert!(parse(&["--backfill-scope=user", "--global-db=global.db"]).is_err());
    }

    #[test]
    fn unknown_flag_errors() {
        let args = vec!["--bogus-flag".to_string()];
        assert!(Config::parse(args, no_env).is_err());
    }

    #[test]
    fn project_db_flag_is_accepted_for_downstream_dual_store_clients() {
        let args = vec![
            "--global-db".to_string(),
            "/tmp/global.db".to_string(),
            "--project-db".to_string(),
            "/tmp/trading.db".to_string(),
        ];

        let config = Config::parse(args, no_env).expect("project db must parse");
        assert_eq!(config.project_db_paths, vec!["/tmp/trading.db"]);
    }

    #[test]
    fn daemon_flag_switches_mode_and_accepts_port_flag() {
        let args = vec![
            "--daemon".to_string(),
            "--port".to_string(),
            "9001".to_string(),
        ];
        let c = Config::parse(args, no_env).expect("parse");
        assert!(c.daemon);
        assert_eq!(c.port, 9001);
    }

    #[test]
    fn port_equals_form_parses() {
        let args = vec!["--port=4242".to_string()];
        let c = Config::parse(args, no_env).expect("parse");
        assert_eq!(c.port, 4242);
        assert!(!c.daemon, "--port alone must not imply --daemon");
    }

    #[test]
    fn daemon_env_fallback_is_truthy_parsed() {
        let env = |k: &str| match k {
            "PORTABLE_DAEMON" => Some("true".to_string()),
            _ => None,
        };
        let c = Config::parse(Vec::<String>::new(), env).expect("parse");
        assert!(c.daemon);

        let env_off = |k: &str| match k {
            "PORTABLE_DAEMON" => Some("nah".to_string()),
            _ => None,
        };
        let c_off = Config::parse(Vec::<String>::new(), env_off).expect("parse");
        assert!(
            !c_off.daemon,
            "non-truthy PORTABLE_DAEMON must not enable daemon mode"
        );
    }

    #[test]
    fn port_env_fallback_applies_when_no_flag() {
        let env = |k: &str| match k {
            "PORTABLE_PORT" => Some("5555".to_string()),
            _ => None,
        };
        let c = Config::parse(Vec::<String>::new(), env).expect("parse");
        assert_eq!(c.port, 5555);
    }

    #[test]
    fn port_flag_wins_over_env() {
        let args = vec!["--port".to_string(), "1234".to_string()];
        let env = |k: &str| match k {
            "PORTABLE_PORT" => Some("9999".to_string()),
            _ => None,
        };
        let c = Config::parse(args, env).expect("parse");
        assert_eq!(c.port, 1234);
    }

    #[test]
    fn bad_port_flag_errors() {
        let args = vec!["--port".to_string(), "not-a-number".to_string()];
        assert!(Config::parse(args, no_env).is_err());

        let args_overflow = vec!["--port".to_string(), "70000".to_string()];
        assert!(
            Config::parse(args_overflow, no_env).is_err(),
            "port above u16::MAX must error"
        );
    }

    #[test]
    fn bad_port_env_errors() {
        let env = |k: &str| match k {
            "PORTABLE_PORT" => Some("nope".to_string()),
            _ => None,
        };
        assert!(Config::parse(Vec::<String>::new(), env).is_err());
    }

    #[test]
    fn port_missing_value_errors() {
        let args = vec!["--port".to_string()];
        assert!(Config::parse(args, no_env).is_err());
    }
}
