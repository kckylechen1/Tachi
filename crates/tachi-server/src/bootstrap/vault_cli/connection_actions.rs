use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use memcore::vault::{VaultEntry, VaultKeyRotation};
use tachi_bootstrap::cli::ConnectionAction;

use super::keys::{read_vault_config_for_key, read_verified_vault_key};
use super::open_cli_store;
use crate::vault_ops::connections::{
    catalog_path, context_for_cli, load_catalog, parse_connection, put_connection,
    remove_connection, select_connection, ssh_remote_command, ConnectionTarget, MAX_CATALOG_BYTES,
};

type CliResult = Result<(), Box<dyn std::error::Error>>;

/// A catalogued launch lost its reservation before the handoff.
const LAUNCH_SUPERSEDED: &str = "Vault changed before connection launch; retry";

/// Reuse the existing env-run subprocess boundary. The MCP prepare operation
/// only describes this command; it never invokes this handler or authorizes it.
pub(super) fn run_connection_action(
    global_db_path: &PathBuf,
    action: ConnectionAction,
) -> CliResult {
    execute_connection_action(
        global_db_path,
        action,
        crate::bootstrap::env_cmd::spawn_project_command,
        crate::bootstrap::env_cmd::wait_for_project_command,
    )
}

fn execute_connection_action<T>(
    global_db_path: &PathBuf,
    action: ConnectionAction,
    spawn: impl FnOnce(&Path, &[String], &[(String, String)]) -> Result<T, Box<dyn std::error::Error>>,
    finish: impl FnOnce(T) -> CliResult,
) -> CliResult {
    execute_connection_action_with_hook(global_db_path, action, spawn, finish, || {})
}

/// `after_password` runs once the owner password is verified and before the
/// catalogued launch. Production passes a no-op.
fn execute_connection_action_with_hook<T>(
    global_db_path: &PathBuf,
    action: ConnectionAction,
    spawn: impl FnOnce(&Path, &[String], &[(String, String)]) -> Result<T, Box<dyn std::error::Error>>,
    finish: impl FnOnce(T) -> CliResult,
    after_password: impl FnOnce(),
) -> CliResult {
    match action {
        ConnectionAction::List => print_json(&load_catalog(global_db_path)?),
        ConnectionAction::Show { name } => {
            let catalog = load_catalog(global_db_path)?;
            let connection = catalog
                .connections
                .iter()
                .find(|connection| connection.name == name)
                .ok_or("Connection is not registered")?;
            print_json(connection)
        }
        ConnectionAction::Put { file, replace } => {
            let mut bytes = Vec::new();
            std::fs::File::open(file)?
                .take(MAX_CATALOG_BYTES + 1)
                .read_to_end(&mut bytes)?;
            let connection = parse_connection(&bytes)?;
            print_json(&put_connection(global_db_path, connection, replace)?)
        }
        ConnectionAction::Remove { name } => print_json(&remove_connection(global_db_path, &name)?),
        ConnectionAction::Context { cwd } => {
            let cwd = resolve_cwd(cwd)?;
            let context = context_for_cli(&cwd);
            print_json(&serde_json::json!({
                "node": context.node,
                "project": context.project,
                "agent_id": context.agent_id,
                "cwd": cwd,
                "catalog_path": catalog_path(global_db_path),
            }))
        }
        ConnectionAction::Run {
            name,
            expect_revision,
            cwd,
            stdin_password,
            keychain,
            password_file,
            insecure_password_file,
            command,
        } => {
            // Read the current registration on every invocation. A prepared
            // command is neither a cached secret nor an authorization token.
            let catalog = load_catalog(global_db_path)?;
            if expect_revision.is_some_and(|revision| revision != catalog.revision) {
                return Err("Connection catalog changed; prepare the connection again".into());
            }
            let custom_cwd = cwd.is_some();
            let cwd = resolve_cwd(cwd)?;
            let context = context_for_cli(&cwd);
            let connection = select_connection(&catalog, &name, &context)?;
            connection.check_execution(&context)?;
            match &connection.target {
                ConnectionTarget::Api { .. } | ConnectionTarget::LocalService { .. } => {
                    let service =
                        matches!(&connection.target, ConnectionTarget::LocalService { .. });
                    if service && (custom_cwd || !command.is_empty()) {
                        return Err("Local service commands and working directories are fixed at registration".into());
                    }
                    if !service
                        && (command.first().is_none_or(String::is_empty)
                            || command.iter().any(|arg| arg.contains('\0')))
                    {
                        return Err("Command must contain a program and no NUL bytes".into());
                    }
                    let config = read_vault_config_for_key(global_db_path)?;
                    let store = open_cli_store(global_db_path)?;
                    let state = store.vault_access_state()?;
                    state.ensure_active()?;
                    let keychain = keychain
                        || (service
                            && cfg!(target_os = "macos")
                            && !stdin_password
                            && password_file.is_none());
                    let key = read_verified_vault_key(
                        &config,
                        stdin_password,
                        keychain,
                        password_file.as_deref(),
                        insecure_password_file,
                    )?;
                    after_password();
                    // Password entry took time. Launch only the registration this
                    // invocation selected, under the custody generation that was
                    // active before it.
                    let launch = CataloguedLaunch {
                        store: &store,
                        key: key.bytes(),
                        config: &config,
                        generation: state.generation,
                    };
                    let wait: Box<dyn FnOnce() -> CliResult> =
                        crate::vault_ops::connections::with_catalog_revision(
                            global_db_path,
                            catalog.revision,
                            |catalog| {
                                let connection = select_connection(catalog, &name, &context)?;
                                connection.check_execution(&context)?;
                                match &connection.target {
                                    ConnectionTarget::Api { env, .. } if !service => {
                                        let child = launch.deliver(
                                            &parse_api_bindings(env)?,
                                            || {},
                                            |env| spawn(&cwd, &command, env),
                                        )?;
                                        let wait: Box<dyn FnOnce() -> CliResult> =
                                            Box::new(|| finish(child));
                                        Ok(wait)
                                    }
                                    ConnectionTarget::LocalService {
                                        program,
                                        cwd,
                                        args,
                                        env,
                                        ..
                                    } if service => {
                                        let child = launch.deliver(
                                            &parse_api_bindings(env)?,
                                            || {},
                                            |env| {
                                                registered_service_command(program, cwd, args, env)
                                                    .spawn()
                                                    .map_err(Into::into)
                                            },
                                        )?;
                                        let wait: Box<dyn FnOnce() -> CliResult> = Box::new(|| {
                                            crate::bootstrap::env_cmd::wait_for_project_command(
                                                child,
                                            )
                                        });
                                        Ok(wait)
                                    }
                                    _ => Err(
                                        "Connection catalog changed; prepare the connection again"
                                            .into(),
                                    ),
                                }
                            },
                        )?;
                    drop(key);
                    drop(store);
                    wait()
                }
                ConnectionTarget::Ssh { alias, remote_cwd } => {
                    let remote_command = ssh_remote_command(&command, remote_cwd.as_deref())?;
                    // OpenSSH owns Host, IdentityFile, ProxyJump and host-key
                    // policy. Do not inspect config (ssh -G can run Match exec)
                    // or add forwarding options here.
                    let command = vec![
                        "ssh".to_string(),
                        "--".to_string(),
                        alias.clone(),
                        remote_command,
                    ];
                    finish(spawn(&cwd, &command, &[])?)
                }
            }
        }
    }
}

fn resolve_cwd(cwd: Option<PathBuf>) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let cwd = cwd.map_or_else(std::env::current_dir, Ok)?.canonicalize()?;
    if !cwd.is_dir() {
        return Err("Connection working directory must be a directory".into());
    }
    Ok(cwd)
}

fn print_json(value: &impl serde::Serialize) -> CliResult {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn parse_api_bindings(
    bindings: &BTreeMap<String, String>,
) -> Result<Vec<(String, String)>, &'static str> {
    bindings
        .iter()
        .map(|(env_name, reference)| {
            crate::provider_config::parse_vault_alias(reference)
                .map(|secret| (env_name.clone(), secret.to_string()))
                .ok_or("API bindings must contain only vault:NAME references")
        })
        .collect()
}

fn registered_service_command(
    program: &str,
    cwd: &str,
    args: &[String],
    env: &[(String, String)],
) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(name, value)| (name, value)))
        .stdin(std::process::Stdio::null());
    command
}

/// One catalogued launch. `bindings` come from a validated registration.
struct CataloguedLaunch<'a> {
    store: &'a memcore::MemoryStore,
    key: &'a [u8; 32],
    config: &'a memcore::vault::VaultConfig,
    generation: u64,
}

impl CataloguedLaunch<'_> {
    /// Resolve the bindings once. Their access accounting is committed before
    /// `publish` receives the environment, and `publish` runs inside a second
    /// fence that found the committed state unchanged. `before_handoff` runs
    /// between the two fences.
    fn deliver<T>(
        &self,
        bindings: &[(String, String)],
        before_handoff: impl FnOnce(),
        publish: impl FnOnce(&[(String, String)]) -> Result<T, Box<dyn std::error::Error>>,
    ) -> Result<T, Box<dyn std::error::Error>> {
        let (environment, committed) = {
            let transaction = self.store.begin_vault_transaction_shared()?;
            self.check(&transaction)?;
            let environment = crate::vault_ops::resolve_environment_in_transaction(
                &transaction,
                self.key,
                bindings.iter().cloned(),
                Some(self.generation),
            )?;
            let committed = observe_launch(&transaction, bindings)?;
            transaction.commit()?;
            (environment, committed)
        };
        before_handoff();
        // No writes here: the fence only keeps lock, unlock and competing
        // reservations out until the child holds the credentials.
        let fence = self.store.begin_vault_transaction_shared()?;
        self.check(&fence)?;
        if observe_launch(&fence, bindings)? != committed {
            return Err(LAUNCH_SUPERSEDED.into());
        }
        publish(environment.as_slice())
    }

    fn check(
        &self,
        transaction: &memcore::store::vault::VaultTransaction<'_>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        transaction
            .vault_access_state()?
            .ensure_same_active(self.generation)?;
        if transaction.vault_get_config()?.as_ref() != Some(self.config) {
            return Err(LAUNCH_SUPERSEDED.into());
        }
        Ok(())
    }
}

/// The rows one launch reservation read or advanced.
#[derive(PartialEq)]
struct LaunchObservation {
    entries: Vec<(String, Option<VaultEntry>)>,
    rotations: Vec<(String, Option<VaultKeyRotation>)>,
    /// The complete member set of each present rotation, sorted by name.
    members: Vec<Vec<VaultEntry>>,
}

fn observe_launch(
    transaction: &memcore::store::vault::VaultTransaction<'_>,
    bindings: &[(String, String)],
) -> Result<LaunchObservation, Box<dyn std::error::Error>> {
    let mut references: Vec<&str> = bindings
        .iter()
        .map(|(_, reference)| reference.as_str())
        .collect();
    references.sort_unstable();
    references.dedup();
    // A reference is a rotation prefix or one of its members.
    let mut prefixes = references.clone();
    for reference in &references {
        if let Some((prefix, _)) = crate::provider_config::parse_rotation_member_name(reference) {
            prefixes.push(prefix);
        }
    }
    prefixes.sort_unstable();
    prefixes.dedup();
    let entries = references
        .iter()
        .map(|name| Ok(((*name).to_string(), transaction.vault_get_entry(name)?)))
        .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
    let rotations = prefixes
        .iter()
        .map(|prefix| {
            Ok((
                (*prefix).to_string(),
                transaction.vault_get_rotation(prefix)?,
            ))
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
    let members = if rotations.iter().any(|(_, rotation)| rotation.is_some()) {
        let all = transaction.vault_list_entries()?;
        rotations
            .iter()
            .filter_map(|(prefix, rotation)| rotation.as_ref().map(|_| prefix.as_str()))
            .map(|prefix| {
                let mut set: Vec<VaultEntry> = all
                    .iter()
                    .filter(|entry| {
                        memcore::api_key_pool_member_index(&entry.name, prefix).is_some()
                    })
                    .cloned()
                    .collect();
                set.sort_by(|left, right| left.name.cmp(&right.name));
                Ok(set)
            })
            .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?
    } else {
        Vec::new()
    };
    Ok(LaunchObservation {
        entries,
        rotations,
        members,
    })
}

#[cfg(test)]
mod tests;
