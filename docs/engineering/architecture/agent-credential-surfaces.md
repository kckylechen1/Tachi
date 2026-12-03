# Agent credential surfaces

## Current contract

Vault is the credential source for explicitly named API and SSH connections.
Agents use `vault_connections` to discover scoped metadata and prepare a host
CLI command. The command resolves only its declared Vault references at launch.
See [Vault connections](vault-connections.md) for the schema, authorization
boundary and working examples.

| Need | Supported surface |
| --- | --- |
| Reuse an API key across tools | Named API connection with `ENV_NAME=vault:NAME` bindings |
| Start an enrolled local service | A named `local_service` connection with fixed program, arguments, directory and Vault bindings |
| Inject a project's declared credentials | `.tachi/vault.env` plus `tachi env run` |
| Explicit shell/direnv integration | `tachi env export` for project-bound references only |
| Find the right SSH destination | Named SSH connection referring to an existing OpenSSH alias |
| Pass structured configuration as an environment variable | `config_content_env` credential adapter |
| Pass a temporary configuration file | `config_overlay` within a caller-authorized run directory |
| Manage credentials and pool health | Owner `tachi vault` commands |
| Inspect or clean prior generated files | `tachi vault doctor` and scoped `cleanup` |

The consumer profile allowlists and Vault ACL still apply. An identity-less
standalone CLI cannot impersonate a bound agent. API environment values override
the declared child variables; missing values fail before spawn. The rest of the
parent environment is inherited, so this facility is not an environment sandbox.

A worker launched without the native sandbox inherits the daemon's environment,
including the provider keys the daemon was started with; in the default and
`fill_missing` modes those keys keep precedence over a Vault value of the same
name. The daemon marker `TACHI_DAEMON` is withheld from every worker, because a
process that inherits it stops forwarding its own writes to the daemon.

A Build Broker build executes the ticket's source code instead, so it inherits
none of the daemon's credentials: a variable whose name ends in `_API_KEY`,
`_TOKEN`, `_SECRET`, `_PASSWORD` or `_CREDENTIALS` is withheld unless it sits
under the `CARGO_` or `RUSTUP_` toolchain namespace. `PATH`, proxy settings and
`SSH_AUTH_SOCK` stay inherited.

## Background access and owner lock

An automatic timeout drops the session master key. A registered service can
start again using its configured noninteractive unlock source. The LLM runtime
can recover through its existing Keychain and provider configuration. The
inference broker still requires a currently unlocked daemon session for new
leases; a caller cannot unlock it by requesting a model.

`tachi vault lock` pauses new credential deliveries from this Vault, including
from other processes and after a restart. Use `tachi vault unlock` with an
owner password source to resume. The pause belongs to the local Vault database. Upgrade the daemon and other
credential consumers together. Older versions only cached session state, so
run `tachi vault lock` once after upgrading to establish a persistent pause.
A service that already received a key, or a provider request already in flight,
may continue using that credential. Revoke it at its issuer to invalidate
copies already delivered. Existing project env bindings and API connections
keep their command-based execution contract.

## Retired scope

The earlier inventory of harness login/config files was exploratory. It no
longer defines a consumer-registry expansion or a roadmap to own every harness
subscription, OAuth refresh, session blob, browser login, or personal payment
record. The broad auth-broker proposal is [retired](vault-auth-broker.md).

Generic `file_copy` and persistent `config_patch` writers are retired. Use env,
structured config env, or a temporary run-dir overlay. Existing managed records
retain their cleanup semantics; historical file metadata is not deleted during
this code change. See [adapter migration and cleanup](credential-adapters-cleanup.md).

## Encrypted portability

Live project memory databases remain local or project-scoped. The existing sync
commands carry encrypted Vault bundles; they do not silently replicate live
SQLite memory databases or synchronize SSH private keys.

Vault sync bundles are portable ciphertext, not offline-guessing-resistant
backups. The verifier/ciphertext can allow a holder to test password guesses.
Keep the default sync path local and require explicit `--allow-cloud` for
cloud-synced destinations. Prefer `--entries-only` when the import side already
has a matching Vault; entry ciphertext still permits offline guessing.

The existing #576 residual risk remains owner-accepted until recipient-key
encryption. A password-derived AEAD wrapper alone is not a fix because its tag
is itself an offline oracle. Recipient-key encryption remains separate work.
