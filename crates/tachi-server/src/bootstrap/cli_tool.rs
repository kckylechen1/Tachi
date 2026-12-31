mod cards;
mod cards_governance;
mod cards_ledger;
mod hub;
mod tool_dispatch;

pub(super) use hub::{preflight_hub_action, preflight_hub_action_with_home, run_mcp_task_command};

use super::{open_cli_store_read_only, print_pretty_json};
use crate::server_state::MemoryServer;
use crate::tool_params::{
    ExtractFactsParams, GetMemoryParams, ListMemoriesParams, RememberParams, SearchMemoryParams,
    WikiSearchParams, WikiWriteParams,
};
use serde_json::json;
use std::path::PathBuf;
use tachi_bootstrap::cli::Commands;

use self::tool_dispatch::{
    dispatch_cli_owner_tool_with_migration_authority, dispatch_cli_tool,
    dispatch_cli_tool_with_migration_authority, print_cli_tool_result,
};

pub(super) async fn run_cli_command(
    command: Commands,
    db_path: &PathBuf,
    project_db_path: Option<&PathBuf>,
    app_home: &PathBuf,
    schema_migration: &memcore::MigrationAuthority,
) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        Commands::Serve => Ok(()),
        Commands::History(_) => Err("history must run before Tachi initialization".into()),
        Commands::RecallCoverage(_) => Err(
            "recall coverage invariant: recall-coverage must run through the explicit in-process read-only route before generic CLI tool dispatch"
                .into(),
        ),
        Commands::A2a { .. } => {
            unreachable!("A2a administration is handled before generic CLI tool dispatch")
        }
        Commands::AgentAcp { .. } => {
            unreachable!("Agent ACP administration is handled before generic CLI tool dispatch")
        }
        Commands::Search {
            query,
            path,
            top_k,
            project,
        } => {
            let mut args = serde_json::Map::new();
            args.insert("query".into(), json!(query));
            if let Some(v) = &path {
                args.insert("path_prefix".into(), json!(v));
            }
            args.insert("top_k".into(), json!(top_k));
            if let Some(v) = &project {
                args.insert("project".into(), json!(v));
            }
            // tachi#1201 k3 flipped search_memory's *tool-default* format to
            // markdown, but the `tachi search-memory` CLI subcommand is a
            // separate, pre-existing external contract (scripts pipe its
            // stdout and parse JSON) that k3 does not target — pin the
            // explicit JSON format here so this subcommand's output stays
            // byte-identical to its pre-k3 behavior.
            args.insert("format".into(), json!("json"));

            let body = dispatch_cli_tool(
                "search_memory",
                args,
                db_path,
                project_db_path,
                app_home,
                |server, args_map| {
                    Box::pin(async move {
                        let params: SearchMemoryParams =
                            serde_json::from_value(serde_json::Value::Object(args_map))
                                .map_err(|e| format!("invalid search_memory args: {e}"))?;
                        crate::memory_search_ops::handle_search_memory_with_access(
                            &server, params, false, true,
                        )
                        .await
                    })
                },
            )
            .await?;
            print_cli_tool_result(&body)
        }
        // `Commands::Save` was removed in favor of `Commands::Remember` which
        // carries `#[command(alias = "save")]`. The dispatcher therefore only
        // sees `Remember`, even when the user typed `tachi save TEXT`.
        Commands::Stats => {
            // Respect `--project-db` when supplied so `tachi --project-db X stats`
            // actually reports on DB X instead of silently falling back to global.
            let target_path = project_db_path.unwrap_or(db_path);
            let store = open_cli_store_read_only(target_path)?;
            let stats = store.stats(false)?;
            print_pretty_json(&json!({
                "total": stats.total,
                "by_scope": stats.by_scope,
                "by_category": stats.by_category,
                "by_root_path": stats.by_root_path,
                "warnings": ["stats opened database read-only; no maintenance writes attempted"],
                "database": {
                    "path": target_path.display().to_string(),
                    "vec_available": store.vec_available,
                }
            }))
        }
        Commands::Gc { .. } | Commands::Delete { .. } => {
            Err("maintenance plan/apply command escaped the pre-serve dispatcher".into())
        }
        Commands::BackfillVectors { .. } => {
            unreachable!("BackfillVectors is handled in async context before this point")
        }
        Commands::BackfillSummaries { .. } => {
            unreachable!("BackfillSummaries is handled in async context before this point")
        }
        Commands::BackfillMetadata { .. } => {
            unreachable!("BackfillMetadata is handled in async context before this point")
        }
        Commands::BackfillFts { .. } => {
            unreachable!("BackfillFts is handled before generic CLI dispatch")
        }
        Commands::Distill { .. } => {
            unreachable!("Distill is handled in async context before generic CLI dispatch")
        }
        Commands::Broker { .. } => {
            unreachable!("Broker is handled in async context before generic CLI dispatch")
        }
        Commands::Vault { .. } => {
            unreachable!("Vault is handled in async context before generic CLI dispatch")
        }
        Commands::Env { .. } => {
            unreachable!("Env is handled in async context before generic CLI dispatch")
        }
        Commands::Setup { .. } => {
            unreachable!("Setup is handled in async context before generic CLI dispatch")
        }
        Commands::Tidy { .. } => {
            unreachable!("Tidy is handled in async context before generic CLI dispatch")
        }
        Commands::Clean { .. } => {
            unreachable!("Clean is handled in async context before generic CLI dispatch")
        }
        Commands::Worktree { .. } => {
            unreachable!("Worktree is handled in async context before generic CLI dispatch")
        }
        Commands::Build { .. } => {
            unreachable!("Build is handled in async context before generic CLI dispatch")
        }
        Commands::Harness { .. } => {
            unreachable!("Harness is handled in async context before generic CLI dispatch")
        }
        Commands::Host { .. } => {
            unreachable!("Host is handled in async context before generic CLI dispatch")
        }
        Commands::InjectionSurface { .. } => {
            unreachable!("InjectionSurface is handled in async context before generic CLI dispatch")
        }
        Commands::Poke { .. } => {
            unreachable!("Poke is handled in async context before generic CLI dispatch")
        }
        Commands::Eval { .. } => {
            unreachable!("Eval is handled in async context before generic CLI dispatch")
        }
        Commands::Card { action } => {
            cards::run_card_command(action, db_path, project_db_path, app_home).await
        }
        Commands::Cards { action } => {
            cards_ledger::run_cards_command(action, db_path, app_home, schema_migration).await
        }
        Commands::Hub { action } => hub::run_hub_command(action, app_home).await,
        Commands::Mcp { action } => hub::run_mcp_command(action, app_home).await,
        Commands::Doctor { .. } => {
            // Pre-handled above before run_cli_command dispatch.
            Ok(())
        }
        Commands::Manifest { .. } => {
            // Pre-handled above before run_cli_command dispatch.
            Ok(())
        }
        Commands::Migrate { .. } => {
            // Pre-handled above before run_cli_command dispatch (kckylechen1/tachi#1223).
            Ok(())
        }
        Commands::Rescue { .. } => {
            // Pre-handled above before run_cli_command dispatch.
            Ok(())
        }
        Commands::Status { .. } => {
            // Pre-handled above before run_cli_command dispatch.
            Ok(())
        }
        Commands::Daemon { .. } => {
            // Pre-handled above before run_cli_command dispatch.
            Ok(())
        }
        Commands::Watcher { .. } => {
            // Pre-handled above before run_cli_command dispatch.
            Ok(())
        }
        Commands::Foundry { .. } => {
            // Pre-handled above before run_cli_command dispatch.
            Ok(())
        }
        Commands::Repair { .. } => {
            // Pre-handled above before run_cli_command dispatch.
            Ok(())
        }
        Commands::Wiki { action } => match action {
            tachi_bootstrap::cli::WikiAction::Export {
                format,
                output,
                project,
            } => {
                if !format.eq_ignore_ascii_case("obsidian") {
                    return Err(format!(
                        "unsupported wiki export format '{format}' (expected obsidian)"
                    )
                    .into());
                }
                #[cfg(not(unix))]
                crate::wiki_ops::ensure_wiki_export_supported()?;

                let output = if output == std::path::Path::new("~") {
                    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
                } else if let Some(rest) = output.to_string_lossy().strip_prefix("~/") {
                    dirs::home_dir()
                        .unwrap_or_else(|| PathBuf::from("."))
                        .join(rest)
                } else {
                    output
                };
                let server = MemoryServer::new(db_path.clone(), project_db_path.cloned())?;
                let result = crate::wiki_ops::export_wiki_obsidian(&server, &project, &output)
                    .map_err(std::io::Error::other)?;
                print_pretty_json(&result)
            }
            tachi_bootstrap::cli::WikiAction::Corpus {
                apply,
                confirm,
                backup_dir,
                plan,
            } => {
                let report = super::wiki_corpus::run_wiki_corpus_command(
                    apply,
                    confirm,
                    backup_dir,
                    plan,
                    db_path,
                    project_db_path.map(PathBuf::as_path),
                    app_home,
                )
                .map_err(std::io::Error::other)?;
                let report = serde_json::to_value(report).map_err(std::io::Error::other)?;
                print_pretty_json(&report)
            }
            tachi_bootstrap::cli::WikiAction::Review {
                id,
                project,
                source_manifest,
                source_root,
                apply,
                approver,
                expected_revision,
                review_digest,
            } => {
                if apply {
                    // clap's `requires` wiring already refuses an
                    // incomplete apply invocation; the explicit checks keep
                    // library callers of the same entry point honest.
                    let approver = approver
                        .filter(|value| !value.trim().is_empty())
                        .ok_or_else(|| {
                            std::io::Error::other("wiki review apply requires --approver")
                        })?;
                    let expected_revision = expected_revision.ok_or_else(|| {
                        std::io::Error::other("wiki review apply requires --expected-revision")
                    })?;
                    let review_digest = review_digest.ok_or_else(|| {
                        std::io::Error::other("wiki review apply requires --review-digest")
                    })?;
                    let server = MemoryServer::new_with_migration_authority(
                        db_path.clone(),
                        project_db_path.cloned(),
                        schema_migration.clone(),
                    )?;
                    let receipt = crate::wiki_ops::apply_wiki_review(
                        &server,
                        &crate::wiki_ops::WikiReviewApply {
                            project,
                            id,
                            approver,
                            expected_revision,
                            expected_review_digest: review_digest,
                            manifest_path: source_manifest,
                            source_root,
                        },
                    )
                    .map_err(std::io::Error::other)?;
                    print_pretty_json(&receipt)
                } else {
                    // Read-only preview: resolves the named Wiki store
                    // directly and opens it read-only. No MemoryServer is
                    // constructed, so no DB is created or migrated.
                    let preview = crate::wiki_ops::preview_wiki_review(
                        &project,
                        &id,
                        &source_manifest,
                        source_root.as_deref(),
                    )
                    .map_err(std::io::Error::other)?;
                    print_pretty_json(&preview)
                }
            }
        },
        Commands::Remember {
            text,
            text_flag,
            tags,
            scope,
            project,
            path,
            importance,
            category,
            topic,
            domain,
            retention_policy,
            summary,
            force,
            supersedes,
            references,
        } => {
            // clap enforces exactly one of `text` (positional) / `text_flag`
            // (`--text`) is present via `required_unless_present` +
            // `conflicts_with`; `unwrap_or_default` is unreachable defensive
            // fallback, not a silent-empty path.
            let text = text.or(text_flag).unwrap_or_default();
            let mut args = serde_json::Map::new();
            args.insert("text".into(), json!(text));
            if !tags.is_empty() {
                args.insert("tags".into(), json!(tags));
            }
            if let Some(v) = &scope {
                args.insert("scope".into(), json!(v));
            }
            if let Some(v) = &project {
                args.insert("project".into(), json!(v));
            }
            if let Some(v) = &path {
                args.insert("path".into(), json!(v));
            }
            if let Some(v) = importance {
                args.insert("importance".into(), json!(v));
            }
            if let Some(v) = &category {
                args.insert("category".into(), json!(v));
            }
            if let Some(v) = &topic {
                args.insert("topic".into(), json!(v));
            }
            if let Some(v) = &domain {
                args.insert("domain".into(), json!(v));
            }
            if let Some(v) = &retention_policy {
                args.insert("retention_policy".into(), json!(v));
            }
            if let Some(v) = &summary {
                args.insert("summary".into(), json!(v));
            }
            if force {
                args.insert("force".into(), json!(true));
            }
            if !supersedes.is_empty() {
                args.insert("supersedes".into(), json!(supersedes));
            }
            if !references.is_empty() {
                args.insert("references".into(), json!(references));
            }

            let body = dispatch_cli_tool_with_migration_authority(
                "remember",
                args,
                db_path,
                project_db_path,
                app_home,
                schema_migration,
                |server, args_map| {
                    Box::pin(async move {
                        let params: RememberParams =
                            serde_json::from_value(serde_json::Value::Object(args_map))
                                .map_err(|e| format!("invalid remember args: {e}"))?;
                        crate::memory_search_ops::handle_remember(&server, params).await
                    })
                },
            )
            .await?;
            print_cli_tool_result(&body)
        }
        Commands::WikiSearch {
            query,
            category,
            top_k,
            project,
        } => {
            let mut args = serde_json::Map::new();
            args.insert("query".into(), json!(query));
            args.insert("top_k".into(), json!(top_k));
            if let Some(v) = &category {
                args.insert("category".into(), json!(v));
            }
            if let Some(v) = &project {
                args.insert("project".into(), json!(v));
            }

            let body = dispatch_cli_owner_tool_with_migration_authority(
                "tachi_wiki_search",
                args,
                db_path,
                project_db_path,
                app_home,
                &memcore::MigrationAuthority::Deny,
                |server, args_map| {
                    Box::pin(async move {
                        let params: WikiSearchParams =
                            serde_json::from_value(serde_json::Value::Object(args_map))
                                .map_err(|e| format!("invalid wiki_search args: {e}"))?;
                        crate::wiki_ops::handle_wiki_search(&server, params).await
                    })
                },
            )
            .await?;
            print_cli_tool_result(&body)
        }
        Commands::WikiWrite {
            title,
            text,
            path,
            topic,
            summary,
            keywords,
            entities,
            importance,
            scope,
            project,
            domain,
            force,
        } => {
            let mut args = serde_json::Map::new();
            args.insert("title".into(), json!(title));
            args.insert("text".into(), json!(text));
            if let Some(v) = &path {
                args.insert("path".into(), json!(v));
            }
            if let Some(v) = &topic {
                args.insert("topic".into(), json!(v));
            }
            if let Some(v) = &summary {
                args.insert("summary".into(), json!(v));
            }
            if !keywords.is_empty() {
                args.insert("keywords".into(), json!(keywords));
            }
            if !entities.is_empty() {
                args.insert("entities".into(), json!(entities));
            }
            if let Some(v) = importance {
                args.insert("importance".into(), json!(v));
            }
            if let Some(v) = &scope {
                args.insert("scope".into(), json!(v));
            }
            if let Some(v) = &project {
                args.insert("project".into(), json!(v));
            }
            if let Some(v) = &domain {
                args.insert("domain".into(), json!(v));
            }
            if force {
                args.insert("force".into(), json!(true));
            }

            let body = dispatch_cli_owner_tool_with_migration_authority(
                "tachi_wiki_write",
                args,
                db_path,
                project_db_path,
                app_home,
                &memcore::MigrationAuthority::Deny,
                |server, args_map| {
                    Box::pin(async move {
                        let params: WikiWriteParams =
                            serde_json::from_value(serde_json::Value::Object(args_map))
                                .map_err(|e| format!("invalid wiki_write args: {e}"))?;
                        crate::copilot_ops::handle_tachi_wiki_write(&server, params).await
                    })
                },
            )
            .await?;
            print_cli_tool_result(&body)
        }
        Commands::List {
            path_prefix,
            limit,
            include_archived,
        } => {
            let mut args = serde_json::Map::new();
            args.insert("path_prefix".into(), json!(path_prefix));
            args.insert("limit".into(), json!(limit));
            if include_archived {
                args.insert("include_archived".into(), json!(true));
            }

            let body = dispatch_cli_owner_tool_with_migration_authority(
                "list_memories",
                args,
                db_path,
                project_db_path,
                app_home,
                &memcore::MigrationAuthority::Deny,
                |server, args_map| {
                    Box::pin(async move {
                        let params: ListMemoriesParams =
                            serde_json::from_value(serde_json::Value::Object(args_map))
                                .map_err(|e| format!("invalid list_memories args: {e}"))?;
                        crate::memory_ops::handle_list_memories(&server, params).await
                    })
                },
            )
            .await?;
            print_cli_tool_result(&body)
        }
        Commands::Get {
            id,
            project,
            include_archived,
        } => {
            let mut args = serde_json::Map::new();
            args.insert("id".into(), json!(id));
            if let Some(v) = &project {
                args.insert("project".into(), json!(v));
            }
            if include_archived {
                args.insert("include_archived".into(), json!(true));
            }

            let body = dispatch_cli_tool(
                "get_memory",
                args,
                db_path,
                project_db_path,
                app_home,
                |server, args_map| {
                    Box::pin(async move {
                        let params: GetMemoryParams =
                            serde_json::from_value(serde_json::Value::Object(args_map))
                                .map_err(|e| format!("invalid get_memory args: {e}"))?;
                        crate::memory_ops::handle_get_memory(&server, params).await
                    })
                },
            )
            .await?;
            print_cli_tool_result(&body)
        }
        Commands::MemoryHistory {
            id,
            project,
            global,
            limit,
            offset,
        } => {
            let mut args = serde_json::Map::new();
            args.insert("action".into(), json!("history"));
            args.insert("id".into(), json!(id));
            args.insert("limit".into(), json!(limit));
            args.insert("offset".into(), json!(offset));
            if global {
                args.insert("storage_scope".into(), json!("global"));
            } else if let Some(v) = &project {
                args.insert("project".into(), json!(v));
            }
            let bound_project = if global {
                None
            } else {
                project.clone().or_else(|| {
                    project_db_path
                        .and_then(|p| crate::path_utils::named_project_for_db_path(p.as_path()))
                })
            };

            let body = dispatch_cli_tool(
                "tachi_memory",
                args,
                db_path,
                project_db_path,
                app_home,
                move |server, args_map| {
                    Box::pin(async move {
                        if let Some(bound) = bound_project {
                            server.set_session_identity(None, Some(bound), None);
                        }
                        let result = crate::facade_memory_ops::edit::call(&server, args_map)
                            .map_err(|e| e.message.to_string())?;
                        Ok(result
                            .content
                            .iter()
                            .find_map(|block| block.as_text().map(|t| t.text.clone()))
                            .unwrap_or_else(|| "{}".to_string()))
                    })
                },
            )
            .await?;
            print_cli_tool_result(&body)
        }
        Commands::MemoryRestore {
            id,
            expected_revision,
            target_revision,
            reason,
            project,
            global,
        } => {
            let mut args = serde_json::Map::new();
            args.insert("action".into(), json!("restore"));
            args.insert("id".into(), json!(id));
            args.insert("expected_revision".into(), json!(expected_revision));
            if let Some(target_rev) = target_revision {
                args.insert("target_revision".into(), json!(target_rev));
            }
            if let Some(r) = &reason {
                args.insert("reason".into(), json!(r));
            }
            if global {
                args.insert("storage_scope".into(), json!("global"));
            } else if let Some(v) = &project {
                args.insert("project".into(), json!(v));
            }
            let bound_project = if global {
                None
            } else {
                project.clone().or_else(|| {
                    project_db_path
                        .and_then(|p| crate::path_utils::named_project_for_db_path(p.as_path()))
                })
            };

            let body = dispatch_cli_tool_with_migration_authority(
                "tachi_memory",
                args,
                db_path,
                project_db_path,
                app_home,
                schema_migration,
                move |server, args_map| {
                    Box::pin(async move {
                        if let Some(bound) = bound_project {
                            server.set_session_identity(None, Some(bound), None);
                        }
                        let result = crate::facade_memory_ops::edit::call(&server, args_map)
                            .map_err(|e| e.message.to_string())?;
                        Ok(result
                            .content
                            .iter()
                            .find_map(|block| block.as_text().map(|t| t.text.clone()))
                            .unwrap_or_else(|| "{}".to_string()))
                    })
                },
            )
            .await?;
            print_cli_tool_result(&body)
        }
        Commands::Extract { text, source } => {
            let mut args = serde_json::Map::new();
            args.insert("action".into(), json!("extract_facts"));
            args.insert("text".into(), json!(text));
            args.insert("source".into(), json!(source));

            let body = dispatch_cli_tool(
                "tachi_memory",
                args,
                db_path,
                project_db_path,
                app_home,
                |server, args_map| {
                    Box::pin(async move {
                        let params: ExtractFactsParams =
                            serde_json::from_value(serde_json::Value::Object(args_map))
                                .map_err(|e| format!("invalid extract_facts args: {e}"))?;
                        crate::pipeline_ops::handle_extract_facts(&server, params).await
                    })
                },
            )
            .await?;
            print_cli_tool_result(&body)
        }
    }
}

#[cfg(test)]
mod memory_revision_cli_tests {
    use super::*;

    #[tokio::test]
    async fn memory_history_and_restore_cli_execute_against_global_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_home = dir.path().join("home");
        std::fs::create_dir_all(&app_home).expect("home dir");
        let db_path = app_home.join("global.db");

        // Seed a global memory, update it, and archive it
        let mut store = memcore::MemoryStore::open(db_path.to_str().unwrap()).expect("open store");
        let entry = memcore::MemoryEntry {
            id: "cli-rev-1".to_string(),
            path: "/notes/cli".to_string(),
            summary: "cli summary".to_string(),
            text: "Original CLI note body for revision history.".to_string(),
            importance: 0.7,
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            valid_from: "2026-01-01T00:00:00Z".to_string(),
            valid_until: None,
            category: "note".to_string(),
            topic: "cli".to_string(),
            keywords: vec!["cli".to_string()],
            entities: vec![],
            persons: vec![],
            location: String::new(),
            source: "mcp".to_string(),
            scope: "global".to_string(),
            archived: false,
            access_count: 0,
            last_access: None,
            scored_count: 0,
            last_use_at: None,
            vector: None,
            revision: 1,
            metadata: serde_json::json!({}),
            retention_policy: Some("durable".to_string()),
            domain: None,
            recall_count: 0,
            query_diversity: 0,
            tier: "active".to_string(),
        };
        store.upsert(&entry).unwrap();
        store
            .edit_active_memory_with_meta(
                "cli-rev-1",
                1,
                Some("Updated CLI note body v2."),
                "mcp",
                "edit v2",
                |_, _| Ok(()),
            )
            .unwrap();
        store
            .edit_active_memory_with_meta("cli-rev-1", 2, None, "mcp", "archive", |_, _| Ok(()))
            .unwrap();
        drop(store);

        // Run memory-history --global
        run_cli_command(
            Commands::MemoryHistory {
                id: "cli-rev-1".to_string(),
                project: None,
                global: true,
                limit: 20,
                offset: 0,
            },
            &db_path,
            None,
            &app_home,
            &memcore::MigrationAuthority::Deny,
        )
        .await
        .expect("memory-history --global should succeed");

        // Stale expected_revision must fail
        let conflict = run_cli_command(
            Commands::MemoryRestore {
                id: "cli-rev-1".to_string(),
                expected_revision: 1,
                target_revision: None,
                reason: None,
                project: None,
                global: true,
            },
            &db_path,
            None,
            &app_home,
            &memcore::MigrationAuthority::Deny,
        )
        .await
        .expect_err("stale revision must fail");
        assert!(conflict.to_string().contains("revision"), "{conflict}");

        // Restore with target_revision=1 rolls back and unarchives
        run_cli_command(
            Commands::MemoryRestore {
                id: "cli-rev-1".to_string(),
                expected_revision: 3,
                target_revision: Some(1),
                reason: Some("cli rollback".to_string()),
                project: None,
                global: true,
            },
            &db_path,
            None,
            &app_home,
            &memcore::MigrationAuthority::Deny,
        )
        .await
        .expect("memory-restore --global should succeed");

        let store = memcore::MemoryStore::open(db_path.to_str().unwrap()).expect("reopen store");
        let restored = store
            .get("cli-rev-1")
            .unwrap()
            .expect("restored note is active");
        assert_eq!(restored.revision, 4);
        assert!(!restored.archived);
        assert_eq!(
            restored.text,
            "Original CLI note body for revision history."
        );
        let (revs, total) = store.list_memory_revisions("cli-rev-1", 10, 0).unwrap();
        assert_eq!(total, 3);
        assert_eq!(revs[0].event_type, "rollback");
        assert_eq!(revs[0].reason, "cli rollback");
    }
}

#[cfg(all(test, not(unix)))]
mod platform_tests {
    use super::*;

    #[tokio::test]
    async fn platform_refusal_wiki_cli_preserves_source_and_output() {
        let root = tempfile::tempdir().expect("temporary root");
        let app_home = root.path().join("absent-home");
        let db = app_home.join("memory.db");
        let project_db = root.path().join("absent-project/memory.db");
        let output = root.path().join("output");
        std::fs::create_dir(&output).expect("output directory");
        let sentinel = output.join("sentinel.md");
        std::fs::write(&sentinel, b"existing output").expect("sentinel");
        let error = run_cli_command(
            Commands::Wiki {
                action: tachi_bootstrap::cli::WikiAction::Export {
                    format: "obsidian".into(),
                    output: output.clone(),
                    project: "wiki".into(),
                },
            },
            &db,
            Some(&project_db),
            &app_home,
            &memcore::MigrationAuthority::Deny,
        )
        .await
        .expect_err("unsupported export");
        assert!(error.to_string().contains("unsupported on this platform"));
        assert!(!app_home.exists());
        assert!(!project_db.parent().expect("project parent").exists());
        assert_eq!(
            std::fs::read(&sentinel).expect("sentinel after"),
            b"existing output"
        );
        assert_eq!(
            std::fs::read_dir(&output).expect("output entries").count(),
            1
        );
    }
}
