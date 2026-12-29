use clap::Subcommand;
use std::path::PathBuf;

/// `tachi broker …` — model-broker alias governance (tachi#1681 D2).
///
/// Existing alias bindings change through plan and apply.
#[derive(Subcommand, Debug, Clone)]
pub enum BrokerAction {
    /// Enroll an official OpenAI Responses profile using an existing Vault account.
    #[cfg(unix)]
    EnrollResponses {
        #[arg(long)]
        account_id: String,
        #[arg(long)]
        model: String,
        /// Published maximum context tokens for this exact model, used as the spend ceiling.
        #[arg(long)]
        context_tokens: u32,
        #[arg(long)]
        prompt_micros_per_mtok: u64,
        #[arg(long)]
        completion_micros_per_mtok: u64,
        /// Optional cached input rate, at most the regular prompt rate.
        #[arg(long)]
        cached_prompt_micros_per_mtok: Option<u64>,
        /// Model alias name to enroll (defaults to `openai.default`).
        #[arg(long)]
        alias: Option<String>,
        /// Permitted caller agent scope (or `*` for any; defaults to `default`).
        #[arg(long)]
        agent: Option<String>,
        /// Permitted caller purpose scope (or `*` for any; defaults to `chat`).
        #[arg(long)]
        purpose: Option<String>,
    },
    /// Inspect durable ReiClaw inference broker settlements and usage totals. Read-only.
    Settlements {
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        purpose: Option<String>,
        #[arg(long)]
        alias: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Show the recorded alias set and its policy revision. Read-only.
    Aliases {
        /// Emit JSON instead of the human table.
        #[arg(long)]
        json: bool,
    },
    /// Build a bound alias plan from the catalog. Read-only: writes nothing to
    /// the database, and writes a file only with --out.
    Plan {
        /// Emit the plan artifact as JSON on stdout.
        #[arg(long)]
        json: bool,
        /// Also write the plan artifact to this path, for review and later
        /// `broker apply --plan`.
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
    },
    /// Apply a previously written plan. Every binding the plan recorded is
    /// re-verified inside one write transaction; any drift writes nothing.
    Apply {
        /// Plan artifact written by `broker plan --out`.
        #[arg(long, value_name = "PATH")]
        plan: PathBuf,
        /// Emit the apply report as JSON.
        #[arg(long)]
        json: bool,
    },
}
