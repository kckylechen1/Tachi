use super::*;
use clap::{CommandFactory, Parser};

mod vault_doctor;

#[test]
fn memory_history_and_restore_cli_parse_without_altering_chat_history() {
    let parsed = Cli::try_parse_from([
        "tachi",
        "memory-history",
        "mem-42",
        "--project",
        "alpha",
        "--limit",
        "5",
        "--offset",
        "2",
    ])
    .expect("memory-history with project flags should parse");
    assert!(matches!(
        parsed.command,
        Some(Commands::MemoryHistory {
            ref id,
            project: Some(ref project),
            global: false,
            limit: 5,
            offset: 2,
        }) if id == "mem-42" && project == "alpha"
    ));

    let global_hist = Cli::try_parse_from(["tachi", "memory-history", "mem-42", "--global"])
        .expect("memory-history --global should parse");
    assert!(matches!(
        global_hist.command,
        Some(Commands::MemoryHistory {
            ref id,
            project: None,
            global: true,
            limit: 20,
            offset: 0,
        }) if id == "mem-42"
    ));

    assert!(
        Cli::try_parse_from([
            "tachi",
            "memory-history",
            "mem-42",
            "--project",
            "alpha",
            "--global",
        ])
        .is_err(),
        "--project and --global must conflict"
    );

    let restore = Cli::try_parse_from([
        "tachi",
        "memory-restore",
        "mem-42",
        "--expected-revision",
        "3",
        "--target-revision",
        "1",
        "--reason",
        "rollback bad edit",
        "--global",
    ])
    .expect("memory-restore should parse");
    assert!(matches!(
        restore.command,
        Some(Commands::MemoryRestore {
            ref id,
            expected_revision: 3,
            target_revision: Some(1),
            reason: Some(ref reason),
            project: None,
            global: true,
        }) if id == "mem-42" && reason == "rollback bad edit"
    ));

    assert!(
        Cli::try_parse_from(["tachi", "memory-restore", "mem-42", "--global"]).is_err(),
        "--expected-revision is required"
    );
    assert!(
        Cli::try_parse_from([
            "tachi",
            "memory-restore",
            "mem-42",
            "--expected-revision",
            "2",
            "--project",
            "alpha",
            "--global",
        ])
        .is_err(),
        "--project and --global must conflict on memory-restore"
    );

    // Existing `tachi history` external chat search remains untouched
    let chat_hist = Cli::try_parse_from(["tachi", "history", "oauth"])
        .expect("existing chat history subcommand must still parse");
    assert!(matches!(chat_hist.command, Some(Commands::History(_))));
}

#[test]
fn maintenance_cli_keeps_discovery_separate_from_plan_and_apply() {
    let candidates = Cli::try_parse_from([
        "tachi",
        "gc",
        "candidates",
        "--db",
        "/tmp/memory.db",
        "--prefix",
        "/test/%_",
        "--out",
        "/tmp/candidates.json",
    ])
    .expect("literal prefix discovery should produce only a report");
    assert!(matches!(
        candidates.command,
        Some(Commands::Gc { action: GcAction::Candidates { prefix, .. } })
        if prefix == "/test/%_"
    ));
    let gc_plan = Cli::try_parse_from([
        "tachi",
        "gc",
        "plan",
        "--db",
        "/tmp/memory.db",
        "--out",
        "/tmp/gc.plan.json",
    ])
    .expect("gc plan should require one explicit physical DB and output path");
    assert!(matches!(
        gc_plan.command,
        Some(Commands::Gc {
            action: GcAction::Plan { db, out }
        }) if db == std::path::Path::new("/tmp/memory.db")
            && out == std::path::Path::new("/tmp/gc.plan.json")
    ));

    let gc_apply = Cli::try_parse_from([
        "tachi",
        "gc",
        "apply",
        "--plan",
        "/tmp/gc.plan.json",
        "--yes",
    ])
    .expect("gc apply should parse one saved plan plus explicit confirmation");
    assert!(matches!(
        gc_apply.command,
        Some(Commands::Gc {
            action: GcAction::Apply { plan, yes: true }
        }) if plan == std::path::Path::new("/tmp/gc.plan.json")
    ));

    let delete_plan = Cli::try_parse_from([
        "tachi",
        "delete",
        "plan",
        "--db",
        "/tmp/memory.db",
        "--id",
        "memory-123",
        "--out",
        "/tmp/delete.plan.json",
    ])
    .expect("delete plan should parse one exact id on one explicit physical DB");
    assert!(matches!(
        delete_plan.command,
        Some(Commands::Delete {
            action: DeleteAction::Plan { db, id, out }
        }) if db == std::path::Path::new("/tmp/memory.db")
            && id == "memory-123"
            && out == std::path::Path::new("/tmp/delete.plan.json")
    ));

    let delete_apply = Cli::try_parse_from([
        "tachi",
        "delete",
        "apply",
        "--plan",
        "/tmp/delete.plan.json",
        "--yes",
    ])
    .expect("delete apply should parse one saved plan plus explicit confirmation");
    assert!(matches!(
        delete_apply.command,
        Some(Commands::Delete {
            action: DeleteAction::Apply { plan, yes: true }
        }) if plan == std::path::Path::new("/tmp/delete.plan.json")
    ));

    for argv in [
        vec!["tachi", "gc", "apply", "--prefix", "/test/", "--yes"],
        vec![
            "tachi",
            "gc",
            "candidates",
            "--db",
            "/tmp/memory.db",
            "--out",
            "/tmp/report.json",
            "--yes",
        ],
        vec!["tachi", "gc"],
        vec!["tachi", "delete"],
        vec!["tachi", "delete", "plan", "--db", "/tmp/memory.db"],
        vec![
            "tachi",
            "delete",
            "plan",
            "--db",
            "/tmp/memory.db",
            "--query",
            "broad authority is forbidden",
            "--out",
            "/tmp/delete.plan.json",
        ],
    ] {
        Cli::try_parse_from(argv)
            .expect_err("bare or authority-widening maintenance form must be rejected");
    }
}

/// Real CLI argument route for the summary backfill slice: repeatable `--id`,
/// positive `--limit`, `--regenerate` gated on explicit ids, and `--json`.
#[test]
fn backfill_summaries_cli_parses_repeatable_ids_limit_regenerate_json() {
    let parsed = Cli::try_parse_from([
        "tachi",
        "backfill-summaries",
        "--db",
        "/tmp/memory.db",
        "--id",
        "mem-b",
        "--id",
        "mem-a",
        "--id",
        "mem-b",
        "--limit",
        "10",
        "--regenerate",
        "--json",
        "--dry-run",
    ])
    .expect("full explicit-id summary backfill form must parse");

    assert!(matches!(
        parsed.command,
        Some(Commands::BackfillSummaries {
            db,
            dry_run: true,
            id,
            limit: Some(10),
            regenerate: true,
            json: true,
        }) if db == std::path::PathBuf::from("/tmp/memory.db").into()
            && id == vec!["mem-b".to_string(), "mem-a".to_string(), "mem-b".to_string()]
    ));

    let default_sweep = Cli::try_parse_from(["tachi", "backfill-summaries", "--db", "/tmp/x.db"])
        .expect("default missing-only sweep form must keep parsing");
    assert!(matches!(
        default_sweep.command,
        Some(Commands::BackfillSummaries {
            id,
            limit: None,
            regenerate: false,
            json: false,
            ..
        }) if id.is_empty()
    ));
}

#[test]
fn backfill_summaries_cli_rejects_regenerate_without_explicit_ids() {
    let error = Cli::try_parse_from([
        "tachi",
        "backfill-summaries",
        "--db",
        "/tmp/memory.db",
        "--regenerate",
    ])
    .expect_err("--regenerate must be refused without an explicit --id set");
    assert!(
        error.to_string().contains("--id <ID>"),
        "parse error should name the missing --id argument: {error}"
    );
}

#[test]
fn a2a_sticky_cutover_exposes_only_plan_and_confirmed_apply() {
    Cli::try_parse_from(["tachi", "a2a", "sticky-cutover", "plan"])
        .expect("the read-only sticky cutover plan command must parse");
    Cli::try_parse_from([
        "tachi",
        "a2a",
        "sticky-cutover",
        "apply",
        "--plan",
        "sticky-cutover-plan.json",
        "--confirm",
    ])
    .expect("sticky cutover apply must require an explicit plan and confirmation");

    for argv in [
        vec!["tachi", "a2a", "sticky-cutover", "apply"],
        vec![
            "tachi",
            "a2a",
            "sticky-cutover",
            "apply",
            "--plan",
            "sticky-cutover-plan.json",
        ],
    ] {
        Cli::try_parse_from(argv)
            .expect_err("sticky cutover apply without both --plan and --confirm must fail");
    }
}

#[test]
fn wiki_corpus_cli_is_nested_under_wiki_and_defaults_to_preview() {
    let preview =
        Cli::try_parse_from(["tachi", "wiki", "corpus"]).expect("wiki corpus preview should parse");
    assert!(matches!(
        preview.command,
        Some(Commands::Wiki {
            action: WikiAction::Corpus {
                apply: false,
                confirm: None,
                backup_dir: None,
                plan: None,
            }
        })
    ));

    let apply = Cli::try_parse_from([
        "tachi",
        "wiki",
        "corpus",
        "--apply",
        "--confirm",
        "MIGRATE_WIKI_CORPUS_V1",
        "--backup-dir",
        "/tmp/wiki-backups",
        "--plan",
        "/tmp/wiki-plan.json",
    ])
    .expect("wiki corpus apply flags should parse");
    assert!(matches!(
        apply.command,
        Some(Commands::Wiki {
            action: WikiAction::Corpus {
                apply: true,
                confirm: Some(confirm),
                backup_dir: Some(backup_dir),
                plan: Some(plan),
            }
        }) if confirm == "MIGRATE_WIKI_CORPUS_V1"
            && backup_dir == std::path::Path::new("/tmp/wiki-backups")
            && plan == std::path::Path::new("/tmp/wiki-plan.json")
    ));

    for retired in [
        ["tachi", "wiki", "corpus", "--repair-sibling-damage"],
        ["tachi", "wiki", "corpus", "--adopt-legacy"],
    ] {
        Cli::try_parse_from(retired)
            .expect_err("retired wiki corpus adoption/repair flags must be rejected");
    }
}

/// `tachi wiki review` is preview-by-default and requires the full apply
/// quad (flag + approver + expected revision + review digest) when it
/// mutates. The flag wiring is enforced by clap itself, so parsing is the
/// contract.
#[test]
fn wiki_review_cli_defaults_to_preview_and_requires_the_apply_quad() {
    let preview = Cli::try_parse_from([
        "tachi",
        "wiki",
        "review",
        "--id",
        "some-entry-id",
        "--source-manifest",
        "/tmp/wiki-sources.json",
    ])
    .expect("wiki review preview should parse");
    assert!(matches!(
        preview.command,
        Some(Commands::Wiki {
            action: WikiAction::Review {
                id,
                project,
                source_manifest,
                source_root: None,
                apply: false,
                approver: None,
                expected_revision: None,
                review_digest: None,
            }
        }) if id == "some-entry-id"
            && project == "wiki"
            && source_manifest == std::path::Path::new("/tmp/wiki-sources.json")
    ));

    let rooted = Cli::try_parse_from([
        "tachi",
        "wiki",
        "review",
        "--id",
        "some-entry-id",
        "--source-manifest",
        "/tmp/wiki-sources.json",
        "--source-root",
        "/work/Sigil",
    ])
    .expect("wiki review with a source root should parse");
    assert!(matches!(
        rooted.command,
        Some(Commands::Wiki {
            action: WikiAction::Review {
                ref source_root,
                apply: false,
                ..
            }
        }) if source_root.as_deref() == Some(std::path::Path::new("/work/Sigil"))
    ));

    let apply = Cli::try_parse_from([
        "tachi",
        "wiki",
        "review",
        "--id",
        "some-entry-id",
        "--source-manifest",
        "/tmp/wiki-sources.json",
        "--apply",
        "--approver",
        "ops-lead",
        "--expected-revision",
        "3",
        "--review-digest",
        &"a".repeat(64),
    ])
    .expect("wiki review apply with the full quad should parse");
    assert!(matches!(
        apply.command,
        Some(Commands::Wiki {
            action: WikiAction::Review {
                apply: true,
                ref approver,
                ref expected_revision,
                ref review_digest,
                ..
            }
        }) if approver.as_deref() == Some("ops-lead")
            && *expected_revision == Some(3)
            && review_digest.as_deref() == Some(&"a".repeat(64)[..])
    ));

    // An apply without the digest (or any other missing quad member) is a
    // parse error, not a runtime surprise.
    let incomplete = Cli::try_parse_from([
        "tachi",
        "wiki",
        "review",
        "--id",
        "some-entry-id",
        "--source-manifest",
        "/tmp/wiki-sources.json",
        "--apply",
        "--approver",
        "ops-lead",
        "--expected-revision",
        "3",
    ])
    .expect_err("apply without --review-digest must fail to parse");
    assert!(
        incomplete.to_string().contains("review-digest"),
        "the parse error must name the missing flag: {incomplete}"
    );

    // Preview invocations cannot smuggle apply-only flags.
    let smuggled = Cli::try_parse_from([
        "tachi",
        "wiki",
        "review",
        "--id",
        "some-entry-id",
        "--source-manifest",
        "/tmp/wiki-sources.json",
        "--approver",
        "ops-lead",
    ])
    .expect_err("--approver without --apply must fail to parse");
    assert!(
        smuggled.to_string().contains("apply"),
        "the parse error must name --apply: {smuggled}"
    );
}

#[test]
fn recall_coverage_cli_requires_db_and_exposes_explicit_options() {
    let parsed = Cli::try_parse_from([
        "tachi",
        "recall-coverage",
        "--db",
        "/tmp/coverage.db",
        "--top-k",
        "7",
        "--candidates-per-channel",
        "13",
        "--limit",
        "3",
        "--equivalence-file",
        "/tmp/equivalence.json",
        "--human",
    ])
    .expect("recall-coverage invocation should parse");
    assert!(matches!(
        parsed.command,
        Some(Commands::RecallCoverage(args))
            if args.db == std::path::Path::new("/tmp/coverage.db")
                && args.top_k == Some(7)
                && args.candidates_per_channel == Some(13)
                && args.limit == Some(3)
                && args.equivalence_file.as_deref()
                    == Some(std::path::Path::new("/tmp/equivalence.json"))
                && args.human
    ));

    let missing_db = Cli::try_parse_from(["tachi", "recall-coverage"])
        .expect_err("recall-coverage must not fall back to a default store");
    assert_eq!(
        missing_db.kind(),
        clap::error::ErrorKind::MissingRequiredArgument
    );

    let mut command = Cli::command();
    let help = command
        .find_subcommand_mut("recall-coverage")
        .expect("recall-coverage subcommand")
        .render_long_help()
        .to_string();
    for flag in [
        "--db",
        "--top-k",
        "--candidates-per-channel",
        "--limit",
        "--equivalence-file",
        "--human",
    ] {
        assert!(help.contains(flag), "help must advertise {flag}");
    }
}

#[test]
fn retired_implicit_vault_entrypoints_are_rejected() {
    for args in [
        vec!["tachi", "vault", "exec", "--", "true"],
        vec!["tachi", "env"],
        vec!["tachi", "env", "sync"],
    ] {
        assert!(
            Cli::try_parse_from(args).is_err(),
            "retired entrypoint must not parse"
        );
    }
    let parsed = Cli::try_parse_from(["tachi", "env", "--keychain", "run", "--", "tool", "--flag"])
        .expect("explicit project environment run");
    assert!(
        matches!(parsed.command, Some(Commands::Env { action: EnvAction::Run { command, .. }, keychain: true, .. })
        if command == ["tool", "--flag"])
    );
    let materialize = Cli::try_parse_from([
        "tachi",
        "vault",
        "materialize",
        "--profile",
        "temporary",
        "--consumer",
        "tool",
        "--run-dir",
        "/tmp/run",
    ])
    .expect("explicit temporary file boundary");
    assert!(
        matches!(materialize.command, Some(Commands::Vault { action: VaultAction::Materialize { run_dir: Some(path), .. } }) if path == std::path::Path::new("/tmp/run"))
    );
    let rotation = Cli::try_parse_from([
        "tachi",
        "vault",
        "setup-rotation",
        "POOL_API_KEY",
        "--total-keys",
        "2",
        "--strategy",
        "random",
    ])
    .expect("owner can configure an existing pool without resubmitting secrets");
    assert!(
        matches!(rotation.command, Some(Commands::Vault { action: VaultAction::SetupRotation { prefix, total_keys: 2, strategy } })
        if prefix == "POOL_API_KEY" && strategy == "random")
    );
}

#[test]
fn vault_set_cli_rebind_is_explicit_and_fail_closed_by_default() {
    let omitted = Cli::try_parse_from([
        "tachi",
        "vault",
        "set",
        "EXTRACT_API_KEY",
        "--keychain",
        "--value-stdin",
    ])
    .expect("vault set without --rebind should parse");
    assert!(matches!(
        omitted.command,
        Some(Commands::Vault {
            action: VaultAction::Set { rebind: false, .. }
        })
    ));

    let explicit = Cli::try_parse_from([
        "tachi",
        "vault",
        "set",
        "EXTRACT_API_KEY",
        "--keychain",
        "--value-stdin",
        "--rebind",
    ])
    .expect("vault set with --rebind should parse");
    assert!(matches!(
        explicit.command,
        Some(Commands::Vault {
            action: VaultAction::Set { rebind: true, .. }
        })
    ));
}

#[test]
fn vault_providers_doctor_parses_explicit_report_only_password_source() {
    let parsed = Cli::try_parse_from([
        "tachi",
        "vault",
        "doctor",
        "--providers",
        "--opencode-config",
        "/tmp/opencode-fixture.json",
        "--password-file",
        "/tmp/vault-password-fixture",
    ])
    .expect("provider doctor comparison invocation should parse");

    assert!(matches!(
        parsed.command,
        Some(Commands::Vault {
            action: VaultAction::Doctor {
                providers: true,
                opencode_config: Some(config),
                password_file: Some(password),
                ..
            }
        }) if config == std::path::Path::new("/tmp/opencode-fixture.json")
            && password == std::path::Path::new("/tmp/vault-password-fixture")
    ));
    assert!(
        Cli::try_parse_from([
            "tachi",
            "vault",
            "doctor",
            "--profile",
            "fixture",
            "--consumer",
            "fixture",
            "--stdin-password"
        ])
        .is_err(),
        "provider comparison password sources must not attach to profile doctor mode"
    );
}

#[test]
fn vault_providers_doctor_rejects_multiple_password_sources() {
    for args in [
        vec!["--stdin-password", "--keychain"],
        vec![
            "--stdin-password",
            "--password-file",
            "/tmp/vault-password-fixture",
        ],
        vec![
            "--keychain",
            "--password-file",
            "/tmp/vault-password-fixture",
        ],
    ] {
        let mut argv = vec!["tachi", "vault", "doctor", "--providers"];
        argv.extend(args);
        let err = Cli::try_parse_from(argv)
            .expect_err("provider doctor password sources must be mutually exclusive");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
}

#[test]
fn exact_dedupe_cli_is_nested_under_repair_dedupe() {
    let parsed = Cli::try_parse_from([
        "tachi",
        "repair",
        "dedupe",
        "exact",
        "--db",
        "project:test",
        "--output",
        "plan.json",
        "--limit",
        "1",
        "--path-prefix",
        "/wiki",
    ])
    .expect("nested exact-dedupe plan should parse");
    assert!(matches!(
        parsed.command,
        Some(Commands::Repair {
            action: Some(RepairAction::Dedupe {
                action: DedupeAction::Exact { db, output, limit: Some(1), path_prefix: Some(prefix) }
            }), ..
        }) if db == "project:test" && output == std::path::Path::new("plan.json") && prefix == "/wiki"
    ));
    assert!(
        Cli::try_parse_from(["tachi", "repair", "exact", "--db", "x", "--output", "p"]).is_err()
    );
    assert!(
        Cli::try_parse_from(["tachi", "repair", "apply", "--db", "x", "--plan", "p", "--yes"])
            .is_err()
    );

    let parsed = Cli::try_parse_from([
        "tachi",
        "repair",
        "dedupe",
        "apply",
        "--db",
        "project:test",
        "--plan",
        "plan.json",
        "--yes",
        "--receipt-out",
        "receipt.json",
    ])
    .expect("nested exact-dedupe apply should parse");
    assert!(matches!(
        parsed.command,
        Some(Commands::Repair {
            action: Some(RepairAction::Dedupe {
                action: DedupeAction::Apply { db, plan, yes: true, receipt_out }
            }), ..
        }) if db == "project:test"
            && plan == std::path::Path::new("plan.json")
            && receipt_out == std::path::Path::new("receipt.json")
    ));

    let parsed = Cli::try_parse_from([
        "tachi",
        "repair",
        "dedupe",
        "restore",
        "--db",
        "project:test",
        "--receipt",
        "receipt.json",
        "--yes",
    ])
    .expect("nested exact-dedupe restore should parse");
    assert!(matches!(
        parsed.command,
        Some(Commands::Repair {
            action: Some(RepairAction::Dedupe {
                action: DedupeAction::Restore { db, receipt, yes: true }
            }), ..
        }) if db == "project:test" && receipt == std::path::Path::new("receipt.json")
    ));
}

#[test]
fn lifecycle_consistency_cli_exposes_plan_apply_restore_boundaries() {
    let parsed = Cli::try_parse_from([
        "tachi",
        "repair",
        "lifecycle",
        "plan",
        "--db",
        "project:test",
        "--output",
        "plan.json",
        "--json",
    ])
    .expect("lifecycle plan should parse");
    assert!(matches!(
        parsed.command,
        Some(Commands::Repair {
            action: Some(RepairAction::Lifecycle {
                action: LifecycleConsistencyAction::Plan { db, output, json: true }
            }), ..
        }) if db == "project:test" && output == std::path::Path::new("plan.json")
    ));

    let parsed = Cli::try_parse_from([
        "tachi",
        "repair",
        "lifecycle",
        "apply",
        "--db",
        "project:test",
        "--plan",
        "plan.json",
        "--receipt-out",
        "receipt.json",
    ])
    .expect("lifecycle apply parses without confirmation for runtime refusal");
    assert!(matches!(
        parsed.command,
        Some(Commands::Repair {
            action: Some(RepairAction::Lifecycle {
                action: LifecycleConsistencyAction::Apply { db, plan, yes: false, receipt_out }
            }), ..
        }) if db == "project:test"
            && plan == std::path::Path::new("plan.json")
            && receipt_out == std::path::Path::new("receipt.json")
    ));

    let parsed = Cli::try_parse_from([
        "tachi",
        "repair",
        "lifecycle",
        "restore",
        "--db",
        "project:test",
        "--receipt",
        "receipt.json",
        "--yes",
    ])
    .expect("lifecycle restore should parse");
    assert!(matches!(
        parsed.command,
        Some(Commands::Repair {
            action: Some(RepairAction::Lifecycle {
                action: LifecycleConsistencyAction::Restore { db, receipt, yes: true }
            }), ..
        }) if db == "project:test" && receipt == std::path::Path::new("receipt.json")
    ));
}

#[test]
fn capture_archive_commands_parse_and_mutations_require_confirm() {
    let plan = Cli::try_parse_from([
        "tachi",
        "foundry",
        "capture-archive-plan",
        "--db",
        "/tmp/a.db",
        "--as-of",
        "2026-07-20T00:00:00Z",
        "--output",
        "plan.json",
    ])
    .expect("capture archive plan should parse");
    assert!(matches!(
        plan.command,
        Some(Commands::Foundry { action: FoundryAction::CaptureArchivePlan { db: Some(db), as_of: Some(as_of), output: Some(output) } })
            if db == std::path::Path::new("/tmp/a.db")
                && as_of == "2026-07-20T00:00:00Z"
                && output == std::path::Path::new("plan.json")
    ));

    let apply = Cli::try_parse_from([
        "tachi",
        "foundry",
        "capture-archive-apply",
        "--plan",
        "plan.json",
        "--confirm",
    ])
    .expect("confirmed capture archive apply should parse");
    assert!(matches!(
        apply.command,
        Some(Commands::Foundry { action: FoundryAction::CaptureArchiveApply { plan, confirm: true, .. } })
            if plan == std::path::Path::new("plan.json")
    ));
    assert!(Cli::try_parse_from([
        "tachi",
        "foundry",
        "capture-archive-apply",
        "--plan",
        "plan.json"
    ])
    .is_err());

    let restore = Cli::try_parse_from([
        "tachi",
        "foundry",
        "capture-archive-restore",
        "--receipt",
        "receipt.json",
        "--confirm",
    ])
    .expect("confirmed capture archive restore should parse");
    assert!(matches!(
        restore.command,
        Some(Commands::Foundry { action: FoundryAction::CaptureArchiveRestore { receipt, confirm: true, .. } })
            if receipt == std::path::Path::new("receipt.json")
    ));
    assert!(Cli::try_parse_from([
        "tachi",
        "foundry",
        "capture-archive-restore",
        "--receipt",
        "receipt.json"
    ])
    .is_err());
}

#[test]
fn card_cli_parses_list_and_show() {
    let list =
        Cli::try_parse_from(["tachi", "card", "list", "--json"]).expect("card list should parse");
    match list.command.expect("command") {
        Commands::Card {
            action: CardAction::List { json },
        } => assert!(json),
        other => panic!("unexpected command: {other:?}"),
    }

    let show = Cli::try_parse_from(["tachi", "card", "show", "codex_55_review"])
        .expect("card show should parse");
    match show.command.expect("command") {
        Commands::Card {
            action: CardAction::Show { id, json },
        } => {
            assert_eq!(id, "codex_55_review");
            assert!(!json);
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

/// tachi#1202: `cards` (plural, dispatch-ledger lane-card ingest) must parse
/// as a DISTINCT command from `card` (singular, static operator diagnostics)
/// above — regression guard against the two verbs colliding or clap
/// accidentally treating one as an alias of the other.
#[test]
fn cards_cli_parses_sync_and_list_distinct_from_singular_card() {
    let sync = Cli::try_parse_from([
        "tachi",
        "cards",
        "sync",
        "--dir",
        "/tmp/fixture-cards",
        "--json",
    ])
    .expect("cards sync should parse");
    match sync.command.expect("command") {
        Commands::Cards {
            action: CardsAction::Sync { dir, json },
        } => {
            assert_eq!(dir, Some(std::path::PathBuf::from("/tmp/fixture-cards")));
            assert!(json);
        }
        other => panic!("unexpected command: {other:?}"),
    }

    let list = Cli::try_parse_from(["tachi", "cards", "list"]).expect("cards list should parse");
    match list.command.expect("command") {
        Commands::Cards {
            action: CardsAction::List { json },
        } => assert!(!json),
        other => panic!("unexpected command: {other:?}"),
    }

    // The pre-existing singular `card` command must still parse unaffected.
    let card_list =
        Cli::try_parse_from(["tachi", "card", "list"]).expect("card list should still parse");
    match card_list.command.expect("command") {
        Commands::Card {
            action: CardAction::List { json },
        } => assert!(!json),
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn card_help_distinguishes_operator_diagnostics_from_plural_ledger_cards() {
    let help = Cli::command().render_long_help().to_string();
    assert!(help.contains("static operator profile/admission diagnostics"));
    assert!(help.contains("no DB access"));
    assert!(help.contains("dispatch-ledger cards"));
    assert!(help.contains("GLOBAL memory DB"));
    assert!(help.contains("singular `tachi card`"));
    assert!(help.contains("plural dispatch-ledger cards"));
}

#[test]
fn cards_governance_cli_parses_explicit_json_artifacts() {
    let draft =
        Cli::try_parse_from(["tachi", "cards", "draft", "--input", "request.json"]).unwrap();
    assert!(
        matches!(draft.command, Some(Commands::Cards { action: CardsAction::Draft { input } }) if input == std::path::Path::new("request.json"))
    );
    let apply = Cli::try_parse_from([
        "tachi",
        "cards",
        "apply",
        "--approval",
        "approval.json",
        "--evidence",
        "fresh.json",
        "--dir",
        "/cards",
    ])
    .unwrap();
    assert!(
        matches!(apply.command, Some(Commands::Cards { action: CardsAction::Apply { approval, evidence, dir } }) if approval == std::path::Path::new("approval.json") && evidence == std::path::Path::new("fresh.json") && dir.as_deref() == Some(std::path::Path::new("/cards")))
    );
}

#[test]
fn poke_cli_parses_smoke_run() {
    let parsed = Cli::try_parse_from(["tachi", "poke", "run", "--suite", "smoke", "--json"])
        .expect("poke run should parse");
    match parsed.command.expect("command") {
        Commands::Poke {
            action: PokeAction::Run { suite, json },
        } => {
            assert_eq!(suite, "smoke");
            assert!(json);
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn eval_cli_parses_recall_gate() {
    let parsed = Cli::try_parse_from([
        "tachi",
        "eval",
        "recall",
        "--top-k",
        "12",
        "--min-recall",
        "0.95",
        "--enable-rerank",
        "--json",
    ])
    .expect("eval recall should parse");
    match parsed.command.expect("command") {
        Commands::Eval {
            action:
                EvalAction::Recall {
                    cases,
                    top_k,
                    min_recall,
                    min_mrr,
                    enable_rerank,
                    reviewed_only,
                    report,
                    compare,
                    json,
                },
        } => {
            assert!(cases.is_none());
            assert_eq!(top_k, 12);
            assert_eq!(min_recall, 0.95);
            assert_eq!(min_mrr, 0.0);
            assert!(enable_rerank);
            assert!(!reviewed_only);
            assert!(report.is_none());
            assert!(compare.is_none());
            assert!(json);
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn mcp_add_and_login_are_retired_from_the_cli_grammar() {
    // The Hub upstream-MCP proxy is retired: servers are configured directly
    // in the host, so registration and OAuth login subcommands must not parse.
    for argv in [
        vec![
            "tachi",
            "mcp",
            "add",
            "context7",
            "https://mcp.context7.com/mcp",
            "--transport",
            "http",
        ],
        vec!["tachi", "mcp", "login", "context7"],
    ] {
        assert!(
            Cli::try_parse_from(&argv).is_err(),
            "retired command must not parse: {argv:?}"
        );
    }
}

#[test]
fn mcp_task_cli_requires_identity_and_exposes_only_existing_run_operations() {
    for (operation, target) in [
        ("result", "20261030T010101Z-custom-deadbeef"),
        ("get", "task-1"),
        ("cancel", "task-1"),
    ] {
        let parsed = Cli::try_parse_from([
            "tachi",
            "mcp",
            "task",
            "--project",
            "project-12345678",
            "--agent-identity",
            "agent-local",
            operation,
            target,
        ])
        .expect("explicit local task command");
        let Some(Commands::Mcp {
            action: McpAction::Task(args),
        }) = parsed.command
        else {
            panic!("expected MCP task command");
        };
        assert_eq!(args.project, "project-12345678");
        assert_eq!(args.agent_identity, "agent-local");
        assert_eq!(args.port, 6919);
        match (operation, args.action) {
            ("result", McpTaskAction::Result { dispatch_id }) => assert_eq!(dispatch_id, target),
            ("get", McpTaskAction::Get { task_id })
            | ("cancel", McpTaskAction::Cancel { task_id }) => assert_eq!(task_id, target),
            (_, other) => panic!("unexpected task action: {other:?}"),
        }
    }
    for args in [
        vec!["tachi", "mcp", "task", "get", "task-1"],
        vec![
            "tachi",
            "mcp",
            "task",
            "--project",
            "project",
            "get",
            "task-1",
        ],
        vec![
            "tachi",
            "mcp",
            "task",
            "--agent-identity",
            "agent",
            "get",
            "task-1",
        ],
        vec![
            "tachi",
            "mcp",
            "task",
            "--project",
            "project",
            "--agent-identity",
            "agent",
            "start",
            "task",
        ],
        vec![
            "tachi",
            "mcp",
            "task",
            "--project",
            "project",
            "--agent-identity",
            "agent",
            "--port",
            "0",
            "get",
            "task-1",
        ],
        vec![
            "tachi",
            "mcp",
            "task",
            "--project",
            "project",
            "--agent-identity",
            "agent",
            "--url",
            "https://elsewhere/mcp",
            "get",
            "task-1",
        ],
    ] {
        assert!(Cli::try_parse_from(args.clone()).is_err(), "{args:?}");
    }
}

#[test]
fn mcp_task_cli_preserves_keyed_update_input_and_explicit_port() {
    let input = r#"{"input-1":{"result":{"value":"答复"}}}"#;
    let parsed = Cli::try_parse_from([
        "tachi",
        "mcp",
        "task",
        "--project",
        "project",
        "--agent-identity",
        "agent",
        "--port",
        "16919",
        "update",
        "task-1",
        "--input-responses",
        input,
    ])
    .expect("keyed task input");
    let Some(Commands::Mcp {
        action: McpAction::Task(args),
    }) = parsed.command
    else {
        panic!("expected MCP task command");
    };
    assert_eq!(args.port, 16919);
    assert!(matches!(args.action,
        McpTaskAction::Update { task_id, input_responses }
            if task_id == "task-1" && input_responses == input));
    assert!(Cli::try_parse_from([
        "tachi",
        "mcp",
        "task",
        "--project",
        "project",
        "--agent-identity",
        "agent",
        "update",
        "task-1",
    ])
    .is_err());
    assert!(Cli::try_parse_from([
        "tachi",
        "mcp",
        "task",
        "--project",
        "project",
        "--agent-identity",
        "agent",
        "cancel",
        "task-1",
        "--expected-revision",
        "1",
    ])
    .is_err());
}

#[test]
fn injection_surface_cli_parses_doctor() {
    let parsed = Cli::try_parse_from([
        "tachi",
        "injection-surface",
        "doctor",
        "--registry",
        "/tmp/fleet.json",
        "--home",
        "/tmp/fixture-home",
        "--json",
    ])
    .expect("injection-surface doctor should parse");
    match parsed.command.expect("command") {
        Commands::InjectionSurface {
            action:
                InjectionSurfaceAction::Doctor {
                    registry,
                    home,
                    json,
                },
        } => {
            assert_eq!(registry, std::path::PathBuf::from("/tmp/fleet.json"));
            assert_eq!(home, Some(std::path::PathBuf::from("/tmp/fixture-home")));
            assert!(json);
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn backfill_vectors_accepts_named_project() {
    let parsed = Cli::try_parse_from([
        "tachi",
        "backfill-vectors",
        "--project",
        "sigil",
        "--dry-run",
    ])
    .expect("backfill-vectors --project should parse");
    match parsed.command.expect("command") {
        Commands::BackfillVectors {
            db,
            project,
            dry_run,
            ..
        } => {
            assert!(db.is_none());
            assert_eq!(project.as_deref(), Some("sigil"));
            assert!(dry_run);
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn backfill_vectors_all_projects_is_exclusive_and_cache_is_opt_in() {
    let parsed = Cli::try_parse_from(["tachi", "backfill-vectors", "--all-projects", "--dry-run"])
        .expect("all-projects dry run should parse");
    match parsed.command.expect("command") {
        Commands::BackfillVectors {
            db,
            project,
            all_projects,
            dry_run,
            include_cache,
            ..
        } => {
            assert!(db.is_none());
            assert!(project.is_none());
            assert!(all_projects);
            assert!(dry_run);
            assert!(!include_cache, "recall-cache rows must be explicit opt-in");
        }
        other => panic!("unexpected command: {other:?}"),
    }

    for conflicting_args in [
        vec!["--db", "/tmp/memory.db", "--all-projects"],
        vec!["--project", "sigil", "--all-projects"],
        vec!["--db", "/tmp/memory.db", "--project", "sigil"],
    ] {
        let mut args = vec!["tachi", "backfill-vectors"];
        args.extend(conflicting_args);
        assert!(Cli::try_parse_from(args).is_err());
    }
}

#[test]
fn clean_sweep_uses_cli_default_max_age() {
    let parsed =
        Cli::try_parse_from(["tachi", "clean", "sweep"]).expect("clean sweep default should parse");
    match parsed.command.expect("command") {
        Commands::Clean {
            action:
                CleanAction::Sweep {
                    max_age_days,
                    dry_run,
                    ..
                },
        } => {
            assert_eq!(max_age_days, DEFAULT_WORKTREE_SWEEP_MAX_AGE_DAYS);
            assert!(!dry_run);
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn clean_orphans_defaults_to_preview_and_the_shared_age_gate() {
    let parsed = Cli::try_parse_from(["tachi", "clean", "orphans"])
        .expect("clean orphans default should parse");
    match parsed.command.expect("command") {
        Commands::Clean {
            action:
                CleanAction::Orphans {
                    root,
                    max_age_days,
                    force,
                    ..
                },
        } => {
            assert!(
                root.is_empty(),
                "roots default to Tachi and Cargo build-target locations"
            );
            assert_eq!(max_age_days, DEFAULT_ORPHAN_REAP_MAX_AGE_DAYS);
            // Deleting gigabytes is opt-in: the default run must be a preview.
            assert!(!force, "clean orphans must not delete without --force");
        }
        other => panic!("unexpected command: {other:?}"),
    }

    let err = Cli::try_parse_from(["tachi", "clean", "orphans", "--help"])
        .expect_err("--help exits via clap DisplayHelp");
    let help = err
        .to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        help.contains("sigil-targets") && help.contains("--root /private/tmp"),
        "clean orphans --help must document narrowed defaults and explicit --root usage: {help}"
    );
}

#[test]
fn clean_orphans_rejects_force_with_dry_run() {
    let parsed = Cli::try_parse_from(["tachi", "clean", "orphans", "--force", "--dry-run"]);
    assert!(
        parsed.is_err(),
        "--force and --dry-run are contradictory and must not both parse"
    );
}

#[test]
fn worktree_open_parses_managed_flags() {
    use crate::cli::WorktreeAction;
    let parsed = Cli::try_parse_from([
        "tachi",
        "worktree",
        "open",
        "--repo",
        "/tmp/repo",
        "--task",
        "484",
        "--role",
        "executor",
        "--dry-run",
        "--json",
    ])
    .expect("worktree open should parse");
    match parsed.command.expect("command") {
        Commands::Worktree {
            action: WorktreeAction::Open(args),
        } => {
            assert_eq!(args.repo, std::path::PathBuf::from("/tmp/repo"));
            assert_eq!(args.task.as_deref(), Some("484"));
            assert_eq!(args.role.as_deref(), Some("executor"));
            assert!(args.dry_run);
            assert!(args.json);
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

/// #894 S2c: the DEFAULT provisioning class is `edit-only` — a worktree that
/// gets no build target dir. If this flips to a build class by default, every
/// dispatched lane silently starts allocating target dirs again.
#[test]
fn worktree_open_defaults_to_the_edit_only_class() {
    use crate::cli::WorktreeAction;
    let parsed = Cli::try_parse_from(["tachi", "worktree", "open", "--repo", "/tmp/repo"])
        .expect("worktree open should parse");
    match parsed.command.expect("command") {
        Commands::Worktree {
            action: WorktreeAction::Open(args),
        } => {
            assert_eq!(args.env_class, "edit-only");
            assert!(args.approve_private_target.is_none());
            assert!(args.reserve_bytes.is_none());
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

/// #894 S2c round-2: `build cancel` exists and is how a queued ticket leaves the
/// queue. Without it, a ticket the seat cannot run has no exit that is not a
/// dead letter three failures later.
#[test]
fn build_cancel_parses_and_defaults_its_reason() {
    use crate::cli::BuildAction;
    let parsed = Cli::try_parse_from(["tachi", "build", "cancel", "--ticket-id", "bt-7"])
        .expect("build cancel should parse");
    match parsed.command.expect("command") {
        Commands::Build {
            action: BuildAction::Cancel {
                ticket_id, reason, ..
            },
        } => {
            assert_eq!(ticket_id, "bt-7");
            assert!(
                !reason.is_empty(),
                "a cancellation is always recorded WITH a reason"
            );
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn build_submit_parses_a_trailing_command_and_defaults_head_to_head() {
    use crate::cli::BuildAction;
    let parsed = Cli::try_parse_from([
        "tachi",
        "build",
        "submit",
        "--repo",
        "/tmp/repo",
        "--env-id",
        "env-7",
        "--",
        "cargo",
        "test",
        "-p",
        "memcore",
    ])
    .expect("build submit should parse");
    match parsed.command.expect("command") {
        Commands::Build {
            action:
                BuildAction::Submit {
                    repo,
                    head,
                    env_id,
                    command,
                    ..
                },
        } => {
            assert_eq!(repo, std::path::PathBuf::from("/tmp/repo"));
            assert_eq!(head, "HEAD");
            assert_eq!(env_id.as_deref(), Some("env-7"));
            assert_eq!(command, vec!["cargo", "test", "-p", "memcore"]);
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn vault_sync_help_names_offline_guessing_risk() {
    let mut export_cmd = Cli::command();
    let export_help = export_cmd
        .find_subcommand_mut("vault")
        .expect("vault command")
        .find_subcommand_mut("sync-export")
        .expect("sync-export command")
        .render_long_help()
        .to_string();
    assert!(
        export_help.contains("offline password guessing"),
        "{export_help}"
    );
    assert!(export_help.contains("--allow-cloud"), "{export_help}");
    // #576 residual surface reduction path must remain discoverable.
    assert!(
        export_help.contains("--entries-only") || export_help.contains("entries-only"),
        "export help must document --entries-only: {export_help}"
    );

    let mut import_cmd = Cli::command();
    let import_help = import_cmd
        .find_subcommand_mut("vault")
        .expect("vault command")
        .find_subcommand_mut("sync-import")
        .expect("sync-import command")
        .render_long_help()
        .to_string();
    assert!(
        import_help.contains("offline password guessing"),
        "{import_help}"
    );
    assert!(import_help.contains("--allow-unsigned"), "{import_help}");
}

#[test]
fn help_reports_api_only_distill_and_canonical_db_paths() {
    let mut root_cmd = Cli::command();
    let root_help = root_cmd.render_long_help().to_string();
    assert!(
        root_help.contains("Run batch memory distill through the configured API lane"),
        "{root_help}"
    );
    assert!(
        root_help.contains("never launches Claude CLI"),
        "{root_help}"
    );
    assert!(
        !root_help.contains("Claude CLI when configured"),
        "{root_help}"
    );
    assert!(root_help.contains(".tachi/tachi-memory.db"), "{root_help}");

    let mut backfill_cmd = Cli::command();
    let backfill_help = backfill_cmd
        .find_subcommand_mut("backfill-vectors")
        .expect("backfill-vectors command")
        .render_long_help()
        .to_string();
    assert!(
        backfill_help.contains("~/.tachi/projects/<name>/tachi-memory.db"),
        "{backfill_help}"
    );
    assert!(
        !backfill_help.contains("~/.tachi/projects/<name>/memory.db"),
        "{backfill_help}"
    );
}

// Regression coverage for the `save`-alias / `--text` CLI ergonomics bug: a
// user ran `tachi save --path X --text "content"` and hit
// `error: unexpected argument '--text' found` with a misleading `-- --text`
// tip and a `Usage: tachi remember ...` line that never explained `save` is
// an alias of `remember`. `--text` is now an accepted named form of the
// positional TEXT argument, and `save` is a *visible* alias so it shows up
// in `--help` output.

fn effective_remember_text(cli: &Cli) -> Option<String> {
    match &cli.command {
        Some(Commands::Remember {
            text, text_flag, ..
        }) => text.clone().or_else(|| text_flag.clone()),
        other => panic!("expected Commands::Remember, got {other:?}"),
    }
}

#[test]
fn save_text_flag_is_equivalent_to_remember_positional_text() {
    // Exact repro from the bug report, modulo the actual note text.
    let via_save_flag = Cli::try_parse_from([
        "tachi",
        "save",
        "--path",
        "/scratch/x",
        "--text",
        "hello world",
    ])
    .expect("`tachi save --path X --text Y` must parse: --text is now an accepted named form");

    let via_remember_positional =
        Cli::try_parse_from(["tachi", "remember", "--path", "/scratch/x", "hello world"])
            .expect("`tachi remember --path X Y` positional form must still parse");

    assert_eq!(
        effective_remember_text(&via_save_flag),
        effective_remember_text(&via_remember_positional),
        "save --text and remember <TEXT> must resolve to the same effective text"
    );
    assert_eq!(
        effective_remember_text(&via_save_flag).as_deref(),
        Some("hello world")
    );

    // `save` really did resolve through the `Remember` variant (i.e. it is
    // dispatching as the alias, not some separate command), and --path
    // still parses correctly alongside --text.
    assert!(matches!(
        via_save_flag.command,
        Some(Commands::Remember { ref path, .. }) if path.as_deref() == Some("/scratch/x")
    ));
}

#[test]
fn remember_positional_still_works_without_text_flag() {
    let parsed = Cli::try_parse_from(["tachi", "remember", "plain positional note"])
        .expect("bare positional TEXT must still parse");
    assert_eq!(
        effective_remember_text(&parsed).as_deref(),
        Some("plain positional note")
    );
}

#[test]
fn remember_text_flag_alone_works_without_positional() {
    let parsed = Cli::try_parse_from(["tachi", "remember", "--text", "flag-only note"])
        .expect("`--text` alone (no positional) must parse");
    assert_eq!(
        effective_remember_text(&parsed).as_deref(),
        Some("flag-only note")
    );
}

#[test]
fn remember_rejects_both_positional_and_text_flag() {
    let err = Cli::try_parse_from([
        "tachi",
        "remember",
        "--text",
        "flag note",
        "positional note",
    ])
    .expect_err(
        "passing both the positional TEXT and --text must be a clear conflict, not a silent pick",
    );
    assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
}

#[test]
fn remember_rejects_missing_text_entirely() {
    let err = Cli::try_parse_from(["tachi", "remember"])
        .expect_err("remember with neither positional TEXT nor --text must fail clearly");
    assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
}

#[test]
fn save_is_a_discoverable_visible_alias_of_remember() {
    // Before this fix `save` was a hidden `alias`: it parsed, but nothing in
    // `--help` output told the user `save` and `remember` are the same
    // command, so the Usage line "changing name" on error looked like a bug
    // rather than a documented alias.
    //
    // Only the *parent's* subcommand list renders `[aliases: ...]`
    // (clap_builder-4.6.0 output/help_template.rs: `sc_spec_vals` is reached
    // solely from `write_subcommand`/`will_subcommands_wrap`), so the root
    // long help is the surface that discriminates `visible_alias` from a
    // hidden `alias`. Asserting on `remember --help` would NOT: a subcommand's
    // own `render_long_help()` never prints its own aliases, and the string
    // "save" appears there anyway via the `--text` arg's doc comment.
    let root_help = Cli::command().render_long_help().to_string();
    assert!(
        root_help.contains("save"),
        "top-level --help should surface the `save` alias next to `remember`: {root_help}"
    );
}

/// The whole `tachi` clap tree must be constructible — and parseable — inside a
/// small stack.
///
/// This is a tripwire for a failure mode that has already taken main down once:
/// `clap`'s derive builds each enum's command tree as a single straight-line
/// chain of by-value builder calls, so an unoptimized build gives every `Arg`
/// (600 B) and `Command` (712 B) temporary its own stack slot. That made
/// `Cli::command()` reserve ~2072 KiB, 24 KiB past the 2 MiB libtest hands a
/// test thread, and *every* test in this module died with
/// `has overflowed its stack` — naming whichever case happened to be scheduled
/// first, never the cause. `[profile.dev.package.tachi-bootstrap] opt-level = 1`
/// in the workspace `Cargo.toml` is what keeps it at ~195 KiB.
///
/// The bound is checked in a child process on purpose. A stack overflow is an
/// abort, not a catchable panic, so measuring it in-process would reproduce
/// exactly the unreadable failure this test exists to replace; here the parent
/// gets a plain assertion naming the profile override to restore.
#[test]
fn cli_command_tree_builds_within_a_bounded_stack() {
    /// 5x the ~195 KiB the tree needs today: loose enough not to red on
    /// codegen drift, tight enough to fire long before the 2 MiB thread limit.
    const STACK_BOUND: usize = 1024 * 1024;
    const CHILD_MARKER: &str = "TACHI_CLI_STACK_BOUND_CHILD";

    if std::env::var_os(CHILD_MARKER).is_some() {
        std::thread::Builder::new()
            .stack_size(STACK_BOUND)
            .spawn(|| {
                // Both surfaces, because they walk the tree differently:
                // `render_long_help` recurses over every subcommand, and a deep
                // parse path exercises the nested `Subcommand` enums.
                assert!(!Cli::command().render_long_help().to_string().is_empty());
                Cli::try_parse_from(["tachi", "vault", "reconcile", "plan", "--out", "plan.json"])
                    .expect("deep subcommand path should parse");
            })
            .expect("spawn bounded-stack thread")
            .join()
            .expect("bounded-stack thread should not panic");
        return;
    }

    let exe = std::env::current_exe().expect("current test executable");
    let status = std::process::Command::new(&exe)
        .args([
            "--exact",
            "cli::tests::cli_command_tree_builds_within_a_bounded_stack",
            "--nocapture",
        ])
        .env(CHILD_MARKER, "1")
        .status()
        .expect("re-run this test as a child process");

    assert!(
        status.success(),
        "building the clap tree overflowed a {STACK_BOUND}-byte stack (child: {status}). \
         Either the CLI grew past the bound, or \
         `[profile.dev.package.tachi-bootstrap] opt-level = 1` was dropped from the \
         workspace Cargo.toml — without it clap's derive needs >2 MiB and every \
         cli::tests case aborts the test binary."
    );
}

#[test]
fn broker_settlements_parses_filters_and_default_limit() {
    let cli = Cli::try_parse_from([
        "tachi",
        "broker",
        "settlements",
        "--agent",
        "bot",
        "--purpose",
        "chat",
        "--alias",
        "openai.default",
        "--limit",
        "3",
        "--json",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Some(Commands::Broker {
            action: BrokerAction::Settlements {
                agent: Some(agent),
                purpose: Some(purpose),
                alias: Some(alias),
                limit: 3,
                json: true,
            }
        }) if agent == "bot" && purpose == "chat" && alias == "openai.default"
    ));
    let cli = Cli::try_parse_from(["tachi", "broker", "settlements"]).unwrap();
    assert!(matches!(
        cli.command,
        Some(Commands::Broker {
            action: BrokerAction::Settlements {
                limit: 50,
                json: false,
                ..
            }
        })
    ));
}

// #1681 D2: alias governance is plan/apply, and the CLI has to make that the
// only shape available. A `broker bind` convenience verb would land a routing
// change with no artifact anyone reviewed, so its absence is part of the
// surface and is asserted here rather than left to reviewer memory.
#[test]
fn broker_is_a_plan_apply_surface_with_no_one_shot_mutation() {
    let plan = Cli::try_parse_from(["tachi", "broker", "plan", "--out", "/tmp/alias-plan.json"])
        .expect("broker plan should parse");
    assert!(matches!(
        plan.command,
        Some(Commands::Broker {
            action: BrokerAction::Plan {
                json: false,
                out: Some(path)
            }
        }) if path == *std::path::Path::new("/tmp/alias-plan.json")
    ));

    let apply = Cli::try_parse_from([
        "tachi",
        "broker",
        "apply",
        "--plan",
        "/tmp/alias-plan.json",
        "--json",
    ])
    .expect("broker apply should parse");
    assert!(matches!(
        apply.command,
        Some(Commands::Broker {
            action: BrokerAction::Apply { json: true, .. }
        })
    ));

    // Apply has no default plan path: applying "whatever was last planned" is
    // exactly the unreviewed write this surface exists to prevent.
    assert!(Cli::try_parse_from(["tachi", "broker", "apply"]).is_err());
    // And there is no verb that writes without a plan at all.
    for verb in ["bind", "unbind", "set", "retire"] {
        assert!(
            Cli::try_parse_from(["tachi", "broker", verb, "lane.reasoning"]).is_err(),
            "`broker {verb}` must not exist: an alias write goes through plan/apply"
        );
    }
}

#[test]
fn harness_status_is_read_only_and_rejects_mutation_subcommands_and_flags() {
    let status = Cli::try_parse_from(["tachi", "harness", "status"])
        .expect("`tachi harness status` should parse");
    assert!(matches!(
        status.command,
        Some(Commands::Harness {
            action: HarnessAction::Status { .. }
        })
    ));

    for verb in ["fix", "apply", "promote", "delete", "repair"] {
        assert!(
            Cli::try_parse_from(["tachi", "harness", verb]).is_err(),
            "`tachi harness {verb}` must be rejected by clap"
        );
    }
    for flag in ["--fix", "--apply", "--promote"] {
        assert!(
            Cli::try_parse_from(["tachi", "harness", "status", flag]).is_err(),
            "`tachi harness status {flag}` must be rejected by clap"
        );
    }
}

#[test]
fn harness_compare_has_only_one_source_for_the_peer() {
    let compare = |args: &[&str]| {
        Cli::try_parse_from(
            ["tachi", "harness", "compare"]
                .into_iter()
                .chain(args.iter().copied()),
        )
    };
    assert!(compare(&["base.json", "--home", "fixture", "--check"]).is_ok());
    assert!(compare(&["--json", "--", "-base.json", "-peer.json"]).is_ok());
    let err = compare(&["base.json", "peer.json", "--home", "fixture"]).unwrap_err();
    assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
}

#[test]
fn harness_plan_and_sync_parse_bounded_flags() {
    let plan = Cli::try_parse_from([
        "tachi",
        "harness",
        "plan",
        "--source-dir",
        "/tmp/bundle",
        "--machine-local",
        "/tmp/machine.local.md",
        "--host",
        "claude,codex",
        "--json",
    ])
    .expect("`tachi harness plan` should parse");
    assert!(matches!(
        plan.command,
        Some(Commands::Harness {
            action: HarnessAction::Plan { json: true, .. }
        })
    ));

    let sync = Cli::try_parse_from([
        "tachi",
        "harness",
        "sync",
        "--source-dir",
        "/tmp/bundle",
        "--adopt",
        "--json",
    ])
    .expect("`tachi harness sync --adopt` should parse");
    assert!(matches!(
        sync.command,
        Some(Commands::Harness {
            action: HarnessAction::Sync {
                adopt: true,
                json: true,
                ..
            }
        })
    ));

    assert!(
        Cli::try_parse_from(["tachi", "harness", "sync", "--fix"]).is_err(),
        "`tachi harness sync --fix` must be rejected by clap"
    );
}

#[test]
fn remember_parses_tags_and_references_flags() {
    let parsed = Cli::try_parse_from([
        "tachi",
        "remember",
        "--tags",
        "rust,cli",
        "--references",
        "owner/repo#42,https://example.com/spec",
        "decision text",
    ])
    .expect("remember with tags and references should parse");
    assert!(matches!(
        parsed.command,
        Some(Commands::Remember {
            ref tags,
            ref references,
            ..
        }) if tags == &vec!["rust".to_string(), "cli".to_string()]
            && references == &vec![
                "owner/repo#42".to_string(),
                "https://example.com/spec".to_string(),
            ]
    ));
}
