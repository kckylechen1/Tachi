# tachi-clean

Safe cleanup utility for Tachi-managed worktrees and build artifacts.

Preferred Tachi CLI entrypoint:

```bash
tachi clean target [path]             # dry-run by default
tachi clean target [path] --force     # remove non-release build artifacts
tachi clean target [path] --json
tachi clean worktree <path>           # dry-run by default
tachi clean worktree <path> --force   # remove after safety checks
tachi clean sweep                     # dry-run stale marked worktrees
tachi clean sweep --root /tmp --json
tachi clean sweep --force             # remove candidates with git worktree remove
tachi clean tachi                     # dry-run by default
tachi clean tachi --inventory --json  # include retained artifacts, report only
tachi clean tachi --force             # remove eligible old log files after safety checks
tachi clean tachi --home /tmp/tachi --json
```

Standalone maintenance binary:

```bash
tachi-clean sweep                   # dry-run stale marked worktrees
tachi-clean sweep --root /tmp --json
tachi-clean sweep --force           # remove candidates with git worktree remove
tachi-clean tachi                   # dry-run by default
tachi-clean tachi --inventory --json
tachi-clean tachi --force           # remove eligible old log files after safety checks
tachi-clean tachi --home /tmp/tachi --json
tachi-clean target [path]            # dry-run by default
tachi-clean target [path] --force    # remove non-release build artifacts
tachi-clean target [path] --json
tachi-clean wt-register <path> --repo <repo-root> --branch <branch>
tachi-clean wt-remove <path>          # dry-run by default
tachi-clean wt-remove <path> --force  # remove after safety checks
tachi-clean wt-remove <path> --json
```

`wt-register` records a Tachi-managed worktree in `~/.tachi/worktrees.json`
and writes a `.tachi-worktree.json` marker inside the worktree. `wt-remove`
refuses to remove the repository root, checks for active processes with `lsof`
when available, and prefers `git worktree remove` over direct file deletion.

`sweep` scans temporary roots for stale Tachi-managed worktrees that contain a
`.tachi-worktree.json` marker and are older than seven days. It does not query
GitHub; merge state must be decided upstream. With `--force`, candidates are
removed through `git worktree remove --force`.

`target` removes Cargo build intermediates while keeping top-level release
outputs. It deletes `target/debug` and `target/release/{deps,build,incremental,examples,.fingerprint}`
only when `--force` is passed.

With no path, `target` checks `CARGO_TARGET_DIR` first, then the current
checkout's `target`, then `TACHI_SHARED_CARGO_TARGET_DIR` (default
`~/.cache/sigil-shared-target`). A missing output directory produces an empty
preview. Pass a repository root to select its local target explicitly.
Configured and shared directories are report-only, even when named directly
or nested inside a local build subtree.
The cleaner also refuses `--force` through a linked local target or release
directory. Discovery does not parse Cargo configuration files.

`tachi` cleans Tachi self-maintenance artifacts under `TACHI_HOME` or
`~/.tachi`. It retains `runs`, `.agent/claude-code-runs`, and every
`cleanup-backups` entry: their age or terminal status does not establish that
identity receipts, evaluation evidence, or database rollback images are disposable.

`--inventory` adds a separate `retained` list to the preview and conflicts with
`--force`. It reports broken project links, empty project directories, `runs/poke_*`
directories, `pre-recall-*` and `pre-v*-backup-*` snapshots, and migration backups
next to Tachi stores under the home, `global` or real project directories. Use
`--home <repo>/.tachi` to inspect an external project store directly. The scan
does not descend through project links. Each `observed_bytes` value counts visible
file sizes, skipping symlinks and unreadable content. No entry in this list is
automatically disposable. The command leaves the project manifest unchanged.

Only ordinary files directly inside `logs` can be removed after seven days.
Log directories, symlinks, special entries and future-dated files are retained.
When `lsof` finds open files in the logs directory, the cleaner checks each
eligible file separately. An open daemon log can coexist with closed rotated
logs. Missing or inconclusive holder evidence prevents cleanup. Before removal,
the cleaner repeats the holder check, verifies both directory identities and
checks each file's identity, modification time and size.
`--force` enables execution without bypassing those checks. On platforms without
the supported stable filesystem identity, this mode retains all files.

These checks narrow the same-user check/unlink race; they do not atomically
exclude a writer starting afterward. Holder visibility is limited to the
current OS user and namespace, as for the existing worktree cleanup guards.
