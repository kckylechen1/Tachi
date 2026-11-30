#!/usr/bin/env python3
"""Interrupt the candidate's normal migration before commit, on a disposable Product DB."""
import argparse
from contextlib import closing
import hashlib
import json
from pathlib import Path
import re
import shutil
import sqlite3
import subprocess
import tempfile


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def snapshot(db):
    with closing(sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True)) as conn:
        # Count physical storage, including FTS/vector backing tables. Python's
        # SQLite need not have the virtual-table extensions used by the candidate.
        tables = conn.execute(
            "SELECT name FROM pragma_table_list WHERE schema='main' AND type IN ('table','shadow')"
        )
        counts = {}
        for (table,) in tables:
            quoted = table.replace('"', '""')
            counts[table] = conn.execute(f'SELECT count(*) FROM "{quoted}"').fetchone()[0]
        stamp = conn.execute(
            "SELECT value_json FROM hard_state WHERE namespace='store_identity' AND key='profile'"
        ).fetchone()
        require(stamp is None or json.loads(stamp[0])["value"] == "tachi_full",
                "the staged database must have the Product profile")
        schema = conn.execute("SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY type,name").fetchall()
        markers = {
            key for (key,) in conn.execute("SELECT key FROM hard_state WHERE namespace='migrations'")
        }
        return {
            "version": conn.execute("PRAGMA user_version").fetchone()[0],
            "schema": schema, "counts": counts, "migration_markers": markers,
        }


def interrupt_before_commit(invoke, prefix, db, old, new):
    breakpoint = "breakpoint set -n '<memcore::db::schema::SchemaInitFunnel>::check_before_commit'"
    trace = invoke(["/usr/bin/lldb", "--no-lldbinit", "--batch", "-o", breakpoint, "-o", "run",
                    "-o", "thread backtrace -c 6", "-o", "process kill", "-o", "process status",
                    "--", *prefix, "migrate", "--json", "--apply"])
    # All four witnesses must describe the same child and scratch DB. An
    # unresolved symbol, unrelated stop or normal CLI exit proves nothing.
    audit = re.search(r"\[migration\] authorized by cli:migrate --apply: [^\n]*?pid=(\d+) "
                      + re.escape(f"migrating db={db} schema {old} -> {new}"), trace)
    require(audit is not None, "missing migration authorization for the staged database")
    require("stop reason = breakpoint 1.1" in trace
            and re.search(r"frame #0: [^\n]*check_before_commit", trace)
            and re.search(r"frame #1: [^\n]*init_schema_with_label_mut_inner", trace),
            "migration did not stop at the pre-commit boundary")
    require(re.search(rf"Process {audit[1]} exited with status = 9\b[^\n]*\bkilled\b", trace), "missing SIGKILL exit")


def run(binary, backup, directory, *, interrupt):
    directory = Path(directory).resolve()
    db = directory / ".tachi/global/tachi-memory.db"
    db.parent.mkdir(parents=True)
    shutil.copyfile(backup, db)
    env = {"HOME": str(directory), "TACHI_HOME": str(db.parent.parent), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin"}
    prefix = [str(binary), "--global-db", str(db), "--no-project-db"]

    def invoke(args):
        completed = subprocess.run(args, cwd=directory, env=env, text=True, capture_output=True, check=False)
        if completed.returncode:
            raise RuntimeError((completed.stdout + completed.stderr)[-3000:])
        return completed.stdout

    def migration(*args):
        findings = json.loads(invoke([*prefix, "migrate", "--json", *args]))["findings"]
        require(len(findings) == 1 and Path(findings[0]["path"]) == db, "unexpected migration target")
        return findings[0]

    plan = migration()
    require(plan["status"] == "needs_migration", "backup must require a forward Product migration")
    before = snapshot(db)
    old, new = plan["stored_version"], plan["expected_version"]
    require(before["version"] == old < new, "unexpected source or target stamp")
    # A current database with only user_version edited backwards would skip
    # the migration bodies and merely restamp. Require every crossed version
    # to leave a new catalogue sentinel on the uninterrupted and retried runs.
    pending_versions = range(old + 1, new + 1)
    prefixes = tuple(f"v{version}_" for version in pending_versions)
    require(not any(key.startswith(prefixes) for key in before["migration_markers"]),
            "backup already has a migration marker above its stored version")
    if interrupt:
        interrupt_before_commit(invoke, prefix, db, old, new)
        require(snapshot(db) == before, "version, schema, table counts or migration markers drifted after interruption")
        recovered_plan = migration()
        require(recovered_plan == plan, "the recovered DB no longer reports the original pending migration")
    result = migration("--apply")
    require(result["applied"] == "migrated" and result["stored_version"] == new, "migration retry failed")
    require(migration("--apply")["applied"] == "no_op_already_current", "second apply did not report a no-op")
    after = snapshot(db)
    require(after["version"] == new, "retry did not persist the target stamp")
    added_markers = sorted(after["migration_markers"] - before["migration_markers"])
    require(all(any(key.startswith(prefix) for key in added_markers) for prefix in prefixes),
            "a crossed version did not record a new migration marker")
    doctor = json.loads(invoke([*prefix, "doctor", "--roots", str(db.parent), "--json"]))
    findings = [row for row in doctor["findings"] if Path(row["path"]) == db]
    require(len(findings) == 1, "doctor did not inspect the staged database")
    classification = findings[0]["classification"]
    require(classification in ("healthy", "vec_extension_missing"), f"doctor reported {classification}")
    report = {
        "from": old, "to": new, "table_counts_verified": len(before["counts"]),
        "memories_before": before["counts"]["memories"], "memories_after": after["counts"]["memories"],
        "added_migration_markers": added_markers,
        "apply": result["applied"], "second_apply": "no_op_already_current", "doctor": classification,
    }
    return report, after


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tachi", required=True, type=Path, help="candidate binary with LLDB symbols")
    parser.add_argument("--backup", required=True, type=Path, help="standalone offline SQLite backup file")
    args = parser.parse_args()
    binary = args.tachi.resolve(strict=True)
    backup = args.backup.resolve(strict=True)
    # An active journal can contain pages needed to recover the main file.
    for suffix in ("-wal", "-journal"):
        sidecar = Path(str(backup) + suffix)
        require(not sidecar.exists() or sidecar.stat().st_size == 0, "supply a standalone cold backup")
    with tempfile.TemporaryDirectory(prefix="tachi-migration-rehearsal-") as temp:
        seed = Path(temp) / "seed.sqlite"
        shutil.copyfile(backup, seed)
        retry, retry_state = run(binary, seed, Path(temp) / "interrupted", interrupt=True)
        control, control_state = run(binary, seed, Path(temp) / "control", interrupt=False)
        require(retry == control and retry_state == control_state, "retry differs from uninterrupted migration")
    digest = hashlib.sha256()
    with binary.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    version = subprocess.check_output([str(binary), "--version"], text=True).strip()
    print(json.dumps(dict(retry, binary=version, binary_sha256=digest.hexdigest(),
                          precommit_exit_signal=9, rollback_verified=True, control_matches=True), indent=2))


if __name__ == "__main__":
    main()
