"""Discriminators for same-run CI aggregation and executable workflow steps."""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import textwrap
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("ci_acceptance", Path(__file__).with_name("ci_acceptance.py"))
ci = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(ci)
PLAN = json.loads((ROOT / ".github/acceptance-plan.json").read_text())
ALL_JOBS = PLAN["required_jobs"] + PLAN["observational_jobs"]
WINDOWS = "physical-db-identity-windows"


def green(plan=PLAN):
    jobs = plan["required_jobs"] + plan["observational_jobs"]
    needs = {job: {"result": "success", "outputs": {}} for job in jobs}
    needs['build-seat-setup']['outputs'] = {'profile': 'full', 'checkout_tree': ''}
    return needs


def plan_with_windows_observer():
    return dict(PLAN, observational_jobs=[WINDOWS])


class AcceptanceTests(unittest.TestCase):
    def test_all_required_jobs_pass(self):
        self.assertEqual(PLAN["observational_jobs"], [])
        passed, rows = ci.evaluate(PLAN, green())
        self.assertTrue(passed)
        self.assertEqual({rows[job] for job in PLAN["required_jobs"]}, {"passed"})

    def test_each_non_success_is_blocking_for_every_required_job(self):
        for job in PLAN["required_jobs"]:
            for result in ("failure", "cancelled", "skipped", "neutral", "pending", "", None, 0, True, [], {}):
                with self.subTest(job=job, result=result):
                    needs = green()
                    needs[job]["result"] = result
                    self.assertFalse(ci.evaluate(PLAN, needs)[0])

    def test_skipped_and_neutral_cannot_hide_behind_green(self):
        for result in ("skipped", "neutral"):
            needs = green()
            needs["rust"]["result"] = result
            self.assertFalse(ci.evaluate(PLAN, needs)[0])

    def test_windows_failure_or_nonexecution_never_blocks_but_stays_excluded(self):
        plan = plan_with_windows_observer()
        expected = {
            "failure": "observational_failed_excluded",
            "cancelled": "observational_cancelled_excluded",
            "skipped": "observational_not_run_excluded",
        }
        for result in ("failure", "cancelled", "skipped", "neutral", "pending", "", None, 0, True, [], {}):
            with self.subTest(result=result):
                needs = green(plan)
                needs[WINDOWS]["result"] = result
                passed, rows = ci.evaluate(plan, needs)
                self.assertTrue(passed)
                self.assertTrue(rows[WINDOWS].startswith("observational_"))
                self.assertIn("excluded", rows[WINDOWS])
                if isinstance(result, str) and result in expected:
                    self.assertEqual(rows[WINDOWS], expected[result])

    def test_windows_row_malformed_stays_loud_not_blocking(self):
        plan = plan_with_windows_observer()
        for row in (None, [], "success", {}, {"conclusion": "success"}):
            with self.subTest(row=row):
                needs = green(plan)
                needs[WINDOWS] = row
                passed, rows = ci.evaluate(plan, needs)
                self.assertTrue(passed)
                self.assertEqual(rows[WINDOWS], "observational_unknown_excluded")

    def test_required_failure_still_blocks_alongside_excluded_windows(self):
        plan = plan_with_windows_observer()
        baseline = green(plan)
        baseline[WINDOWS]["result"] = "failure"
        for job in plan["required_jobs"]:
            with self.subTest(job=job):
                needs = {name: dict(row) for name, row in baseline.items()}
                needs[job]["result"] = "failure"
                self.assertFalse(ci.evaluate(plan, needs)[0])

    def test_failure_cause_is_not_invented(self):
        needs = green()
        needs["gitleaks"]["result"] = "failure"
        self.assertEqual(ci.evaluate(PLAN, needs)[1]["gitleaks"], "failed_cause_unclassified")

    def test_cancelled_and_skipped_are_distinct(self):
        needs = green()
        needs["rust"]["result"] = "cancelled"
        needs["gitleaks"]["result"] = "skipped"
        rows = ci.evaluate(PLAN, needs)[1]
        self.assertEqual((rows["rust"], rows["gitleaks"]), ("cancelled", "not_run"))

    def test_missing_extra_empty_and_wrong_shaped_inventory_refuse(self):
        for needs in ({}, [], None, True):
            with self.assertRaises(ci.InvalidEvidence):
                ci.evaluate(PLAN, needs)
        for job in ALL_JOBS:
            needs = green()
            del needs[job]
            with self.assertRaises(ci.InvalidEvidence):
                ci.evaluate(PLAN, needs)
        for extra in ("extra", "node"):
            needs = green()
            needs[extra] = {"result": "success"}
            with self.assertRaises(ci.InvalidEvidence):
                ci.evaluate(PLAN, needs)

    def test_missing_or_malformed_job_rows_are_unknown(self):
        for row in (None, [], "success", {}, {"conclusion": "success"}):
            needs = green()
            needs["rust"] = row
            passed, results = ci.evaluate(PLAN, needs)
            self.assertFalse(passed)
            self.assertEqual(results["rust"], "unknown")

    def test_plan_is_nonempty_unique_and_nonrecursive(self):
        for jobs in ([], ["rust", "rust"], ["acceptance"], [""], ["a\nb"], [0], "rust"):
            with self.assertRaises(ci.InvalidEvidence):
                ci.evaluate(dict(PLAN, required_jobs=jobs), green())
        for jobs in (["rust", "rust"], ["acceptance"], [""], ["a\nb"], [0], "rust"):
            with self.assertRaises(ci.InvalidEvidence):
                ci.evaluate(dict(PLAN, observational_jobs=jobs), green())
        with self.assertRaises(ci.InvalidEvidence):
            ci.evaluate(dict(PLAN, observational_jobs=list(PLAN["required_jobs"])), green())

    def test_empty_observational_list_can_restore_windows_as_required(self):
        # The exclusion is a narrow, reversible plan entry: moving the job
        # into required_jobs reinstates blocking without schema change.
        plan = dict(PLAN, required_jobs=PLAN["required_jobs"] + [WINDOWS],
                    observational_jobs=[])
        self.assertTrue(ci.evaluate(plan, green(plan))[0])
        needs = green(plan)
        needs[WINDOWS]["result"] = "failure"
        self.assertFalse(ci.evaluate(plan, needs)[0])
        needs.pop(WINDOWS)
        with self.assertRaises(ci.InvalidEvidence):
            ci.evaluate(plan, needs)

    def test_plan_version_scope_and_shape_are_closed(self):
        schema_v1 = {key: value for key, value in PLAN.items()
                     if key != "observational_jobs"}
        for plan in (None, [], {}, dict(PLAN, schema_version=True),
                     dict(PLAN, schema_version=1), dict(PLAN, schema_version=5),
                     dict(PLAN, scope="merge_approved"),
                     dict(PLAN, optional_jobs=["rust"]), schema_v1):
            with self.assertRaises(ci.InvalidEvidence):
                ci.evaluate(plan, green())

    def test_duplicate_json_fields_are_rejected_not_collapsed(self):
        for raw in ('{"rust":{},"rust":{}}', '{"result":"failure","result":"success"}',
                    '{"schema_version":1,"schema_version":1}'):
            with self.assertRaises(ci.InvalidEvidence):
                ci.decode(raw)

    def test_raw_job_outputs_and_error_payloads_never_print(self):
        sentinel = "DO_NOT_PRINT_PRIVATE_OUTPUT"
        accepted = green()
        accepted["gitleaks"]["outputs"] = {sentinel: True}
        for value in (json.dumps(dict(green(), rust={"result": {sentinel: True}})),
                      json.dumps(accepted),
                      '{"broken": "' + sentinel):
            output = io.StringIO()
            with patch.dict(os.environ, {"CI_NEEDS_JSON": value}), contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
                self.assertIn(ci.main(), (0, 1))
            self.assertNotIn(sentinel, output.getvalue())

    def test_real_cli_exit_status(self):
        for result, code in (("success", 0), ("skipped", 1), ("failure", 1), ("neutral", 1)):
            needs = green()
            needs["rust"]["result"] = result
            env = {"CI_NEEDS_JSON": json.dumps(needs)}
            run = subprocess.run([sys.executable, str(ROOT / ".github/scripts/ci_acceptance.py")], env=env, capture_output=True, text=True, timeout=10)
            self.assertEqual(run.returncode, code, run.stderr)
            self.assertEqual(json.loads(run.stdout)["accepted"], code == 0)

    def test_cli_accepts_current_delivery_with_standalone_observational_workflows(self):
        # Required lanes green -> aggregate accepts, no in-workflow observational
        # jobs remain in ci.yml, and the dated Windows policy stays recorded.
        needs = green()
        env = {"CI_NEEDS_JSON": json.dumps(needs)}
        run = subprocess.run([sys.executable, str(ROOT / ".github/scripts/ci_acceptance.py")], env=env, capture_output=True, text=True, timeout=10)
        self.assertEqual(run.returncode, 0, run.stderr)
        report = json.loads(run.stdout)
        self.assertTrue(report["accepted"])
        self.assertEqual(report["required_jobs"],
                         {job: "passed" for job in PLAN["required_jobs"]})
        self.assertEqual(report["observational_jobs"], {})
        self.assertEqual(report["observational_exclusions"], {})
        self.assertIn("2026-09-23", report["policy"])
        self.assertIn("#1963", report["policy"])


class WorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.workflow = (ROOT / ".github/workflows/ci.yml").read_text()
        cls.rust = cls.workflow.split("  rust:\n", 1)[1].split("  gitleaks:\n", 1)[0]
        cls.windows_workflow = (ROOT / ".github/workflows/windows-identity.yml").read_text()
        cls.windows = cls.windows_workflow.split("  physical-db-identity-windows:\n", 1)[1]

    @staticmethod
    def parsed_workflow(name="ci.yml"):
        return json.loads(subprocess.check_output([
            "ruby", "-rjson", "-ryaml", "-e", "puts JSON.generate(YAML.load_file(ARGV[0]))",
            str(ROOT / ".github/workflows" / name)], text=True))

    def test_only_the_macos_gate_can_leave_hosted_runners(self):
        # Owner decision 2026-12-24: one job, one repository variable, hosted
        # fallback. PR admission stays owner-only (see the shared `if`).
        jobs = self.parsed_workflow()["jobs"]
        self.assertEqual({job: data["runs-on"] for job, data in jobs.items()},
                         {"build-seat-setup": "ubuntu-24.04", "rust": "${{ vars.MACOS_RUST_RUNNER || 'macos-15' }}",
                          "gitleaks": "ubuntu-24.04",
                          "acceptance": "ubuntu-24.04"})
        self.assertNotIn("self-hosted", self.workflow)
        self.assertIn("github.event.pull_request.head.repo.full_name == github.repository",
                      jobs["rust"]["if"])
        self.assertIn("github.actor == github.repository_owner", jobs["rust"]["if"])

    def test_hosted_rust_job_bounds_parallelism_and_preserves_assertions(self):
        env = self.parsed_workflow()["jobs"]["rust"]["env"]
        for name, local, hosted in (("CARGO_BUILD_JOBS", 12, 2), ("NEXTEST_TEST_THREADS", 8, 4),
                                    ("RUST_TEST_THREADS", 8, 4)):
            self.assertEqual(env[name], f"${{{{ vars.MACOS_RUST_RUNNER && '{local}' || '{hosted}' }}}}")
        self.assertEqual(env["CARGO_PROFILE_DEV_DEBUG"], "0")
        self.assertEqual(env["CARGO_PROFILE_TEST_DEBUG"], "0")
        self.assertNotIn("RUSTFLAGS", env)
        self.assertNotIn("CARGO_PROFILE_TEST_DEBUG_ASSERTIONS", env)
        self.assertNotIn("CARGO_PROFILE_DEV_DEBUG_ASSERTIONS", env)

    def test_hosted_rust_job_runs_every_compiling_command(self):
        self.assertIn("CARGO_TARGET_DIR: ${{ github.workspace }}/target", self.rust)
        self.assertIn("timeout-minutes: 50", self.rust)
        commands = [line.strip().removeprefix("run: ") for line in self.rust.splitlines()]
        for command in ("cargo clippy --workspace --all-targets --locked -- -D warnings",
                        "cargo clippy -p portable-kernel --all-targets --features remote-retrieval,portable-contract-test --locked -- -D warnings",
                        "cargo clippy -p portable-server --all-targets --features remote-retrieval --locked -- -D warnings",
                        "cargo clippy -p memcore --all-targets --features broker-fixtures --locked -- -D warnings",
                        '"${AUDITED_NEXTEST:?}" nextest run --workspace --locked --profile ci',
                        "cargo test -p portable-kernel --features portable-contract-test --locked",
                        "cargo test --workspace --locked --doc"):
            self.assertEqual(commands.count(command), 1, command)
        self.assertLess(self.rust.index("Setup Rust"), self.rust.index("Run clippy"))

    def test_plan_needs_and_workflow_job_inventory_agree(self):
        jobs = self.workflow.split("jobs:\n", 1)[1]
        identities = re.findall(r"^  ([A-Za-z_][A-Za-z0-9_-]*):$", jobs, re.M)
        self.assertEqual(set(identities), set(ALL_JOBS) | {"acceptance"})
        needs = re.search(r"^    needs: \[([^\]]+)\]$", jobs, re.M).group(1)
        self.assertEqual([name.strip() for name in needs.split(",")], ALL_JOBS)

    def test_linux_rust_job_runs_the_suite_under_the_gate_job_admission(self):
        # The macOS `rust` job stays the gate: Linux is observational and runs
        # in its own standalone workflow so `acceptance` does not wait on it.
        self.assertNotIn("rust-linux", PLAN["observational_jobs"])
        self.assertNotIn("rust-linux", PLAN["required_jobs"])
        jobs = self.parsed_workflow()["jobs"]
        self.assertNotIn("rust-linux", jobs)
        self.assertTrue(jobs["rust"]["runs-on"].endswith("|| 'macos-15' }}"))
        linux_workflow_text = (ROOT / ".github/workflows/rust-linux.yml").read_text()
        linux_jobs = self.parsed_workflow("rust-linux.yml")["jobs"]
        self.assertEqual({job: data["runs-on"] for job, data in linux_jobs.items()},
                         {"scope": "ubuntu-24.04", "rust-linux": "ubuntu-24.04"})
        self.assertEqual(linux_jobs["scope"]["if"], jobs["build-seat-setup"]["if"])
        self.assertEqual(
            linux_jobs["rust-linux"]["if"].replace(
                "needs.scope.outputs.run_rust",
                "needs.build-seat-setup.outputs.run_rust",
            ),
            jobs["rust"]["if"],
        )
        self.assertEqual(linux_jobs["rust-linux"]["needs"], "scope")
        self.assertGreaterEqual(linux_jobs["rust-linux"]["timeout-minutes"], jobs["rust"]["timeout-minutes"])
        linux = linux_workflow_text.split("  rust-linux:\n", 1)[1]
        commands = [line.strip().removeprefix("run: ") for line in linux.splitlines()]
        for command in ("cargo clippy --workspace --all-targets --locked -- -D warnings",
                        "cargo clippy -p portable-kernel --all-targets --features remote-retrieval,portable-contract-test --locked -- -D warnings",
                        "cargo clippy -p portable-server --all-targets --features remote-retrieval --locked -- -D warnings",
                        "cargo clippy -p memcore --all-targets --features broker-fixtures --locked -- -D warnings",
                        '"${AUDITED_NEXTEST:?}" nextest run "${scope_args[@]}" --locked --profile ci',
                        '"${AUDITED_NEXTEST:?}" nextest run --workspace --locked --profile ci',
                        "cargo test --workspace --locked --doc"):
            self.assertEqual(commands.count(command), 1, command)
        self.assertLess(linux.index("Setup Rust"), linux.index("Run clippy"))
        self.assertLess(linux.index("Run clippy"), linux.index("Run workspace tests"))

    def test_macos_rust_cache_skips_local_vm_runner(self):
        steps = {
            step["name"]: step
            for step in self.parsed_workflow()["jobs"]["rust"]["steps"]
            if "name" in step
        }
        for name in (
            "Identify runner image for Rust cache",
            "Restore Rust dependencies and build outputs",
            "Save Rust cache",
        ):
            self.assertIn("vars.MACOS_RUST_RUNNER == ''", steps[name]["if"], name)

    def test_windows_matrix_runs_standalone_under_gate_admission_and_dated(self):
        self.assertNotIn(WINDOWS, PLAN["observational_jobs"])
        self.assertNotIn(WINDOWS, PLAN["required_jobs"])
        jobs = self.parsed_workflow()["jobs"]
        self.assertNotIn(WINDOWS, jobs)
        win_jobs = self.parsed_workflow("windows-identity.yml")["jobs"]
        self.assertEqual({job: data["runs-on"] for job, data in win_jobs.items()},
                         {"scope": "ubuntu-24.04", WINDOWS: "windows-latest"})
        self.assertEqual(win_jobs["scope"]["if"], jobs["build-seat-setup"]["if"])
        self.assertEqual(
            win_jobs[WINDOWS]["if"].replace(
                "needs.scope.outputs.run_rust",
                "needs.build-seat-setup.outputs.run_rust",
            ),
            jobs["rust"]["if"],
        )
        self.assertEqual(win_jobs[WINDOWS]["needs"], "scope")
        self.assertIn("runs-on: windows-latest", self.windows)
        self.assertIn("fail-fast: false", self.windows)
        self.assertEqual(re.search(r"crate: \[([^\]]+)\]", self.windows).group(1),
                         "tachi-server, memcore, tachi-clean")
        self.assertIn("2026-09-23", self.windows)
        self.assertIn("#1963", self.windows)

    def test_aggregate_runs_after_failure_but_retains_owner_guard(self):
        job = self.workflow.split("  acceptance:\n", 1)[1]
        self.assertIn("always() && (", job)
        for gate in ("github.actor == github.repository_owner", "github.triggering_actor == github.repository_owner",
                     "github.event.pull_request.head.repo.full_name == github.repository",
                     "github.event.pull_request.user.login == github.repository_owner"):
            self.assertIn(gate, job)
        self.assertIn("CI_NEEDS_JSON: ${{ toJSON(needs) }}", job)
        self.assertIn("python3 .github/scripts/ci_acceptance.py", job)
        self.assertNotIn("continue-on-error:", self.workflow)

    def test_independent_rust_checks_do_not_depend_on_audit_or_fmt_success(self):
        for name in ("Run clippy", "Check formatting", "Install cargo-audit", "Install cargo-nextest",
                     "Verify portable-kernel feature boundary", "Run doc tests"):
            body = self.rust.split("      - name: " + name + "\n", 1)[1].split("\n      - ", 1)[0]
            self.assertIn("if: ${{ !cancelled() && steps.rust_setup.outcome == 'success' }}", body)
        tests = self.rust.split("      - name: Run workspace tests\n", 1)[1].split("\n      - ", 1)[0]
        self.assertIn("steps.nextest_install.outcome == 'success'", tests)
        self.assertNotIn("steps.audit", tests)
        self.assertNotIn("steps.fmt", tests)

    def test_audit_installer_is_a_real_prerequisite(self):
        body = self.rust.split("      - name: Run cargo audit\n", 1)[1].split("\n      - ", 1)[0]
        self.assertIn("steps.audit_install.outcome == 'success'", body)
        # #1998 (astra r2): the bound path exists only after the bind step
        # succeeded; without it "${AUDITED_CARGO_AUDIT:?}" is unset.
        self.assertIn("steps.audit_bind.outcome == 'success'", body)
        self.assertIn('"${AUDITED_CARGO_AUDIT:?}" audit --deny warnings', body)

    def test_workspace_step_runs_full_suite_and_propagates_failure(self):
        body = self.rust.split("      - name: Run workspace tests\n", 1)[1].split("\n      - ", 1)[0]
        script = textwrap.dedent(body.split("        run: |\n", 1)[1])
        full_args = ['nextest', 'run', '--workspace', '--locked', '--profile', 'ci']
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            stub = root / 'audited-nextest'
            calls = root / 'calls.jsonl'
            stub.write_text(f'#!{sys.executable}\n' + textwrap.dedent('''\
                import json, os, sys
                with open(os.environ['CI_FIXTURE_CALLS'], 'a') as output:
                    output.write(json.dumps(sys.argv[1:]) + '\\n')
                sys.exit(int(os.environ['CI_FIXTURE_EXIT']))
            '''))
            stub.chmod(0o755)
            for exit_code in (0, 4, 12):
                with self.subTest(exit_code=exit_code):
                    calls.unlink(missing_ok=True)
                    env = {'AUDITED_NEXTEST': str(stub),
                           'CI_FIXTURE_CALLS': str(calls), 'CI_FIXTURE_EXIT': str(exit_code)}
                    result = subprocess.run(['bash', '-e', '-c', script], env=env,
                                            capture_output=True, text=True, timeout=10)
                    self.assertEqual(result.returncode, exit_code, result.stderr)
                    self.assertEqual([json.loads(line) for line in calls.read_text().splitlines()],
                                     [full_args])
            calls.unlink(missing_ok=True)
            env = {'CI_FIXTURE_CALLS': str(calls), 'CI_FIXTURE_EXIT': '0'}
            result = subprocess.run(['bash', '-e', '-c', script], env=env,
                                    capture_output=True, text=True, timeout=10)
            self.assertNotEqual(result.returncode, 0)
            self.assertFalse(calls.exists())

    def test_workspace_step_scopes_pr_or_fails_closed_to_workspace(self):
        body = self.rust.split("      - name: Run workspace tests\n", 1)[1].split("\n      - ", 1)[0]
        script = textwrap.dedent(body.split("        run: |\n", 1)[1])
        portable = self.rust.split("      - name: Verify portable-kernel feature boundary\n", 1)[1].split("\n      - ", 1)[0]
        self.assertIn("python3 .github/scripts/ci_affected_crates.py --includes portable-kernel", portable)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            stub = root / 'audited-nextest'
            calls = root / 'calls.jsonl'
            stub.write_text(f'#!{sys.executable}\n' + textwrap.dedent('''\
                import json, os, sys
                with open(os.environ['CI_FIXTURE_CALLS'], 'a') as output:
                    output.write(json.dumps(sys.argv[1:]) + '\\n')
                sys.exit(int(os.environ['CI_FIXTURE_EXIT']))
            '''))
            stub.chmod(0o755)
            # Fail-closed fallback on unproven PR SHAs runs --workspace
            env = {
                'PATH': os.environ.get('PATH', ''),
                'AUDITED_NEXTEST': str(stub),
                'CI_FIXTURE_CALLS': str(calls),
                'CI_FIXTURE_EXIT': '0',
                'GITHUB_EVENT_NAME': 'pull_request',
                'PR_HEAD_SHA': '',
                'PR_BASE_SHA': '',
            }
            result = subprocess.run(['bash', '-e', '-c', script], cwd=str(ROOT), env=env,
                                    capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual([json.loads(line) for line in calls.read_text().splitlines()],
                             [['nextest', 'run', '--workspace', '--locked', '--profile', 'ci']])
            # Scoped PR passes -p <pkg> ... flags cleanly
            calls.unlink()
            fake_repo = root / 'repo'
            (fake_repo / '.github/scripts').mkdir(parents=True)
            (fake_repo / '.github/scripts/ci_affected_crates.py').write_text(
                'import sys\nfor a in ("-p", "tachi-contract-tests", "-p", "tachi-server"): print(a)\n'
            )
            result = subprocess.run(['bash', '-e', '-c', script], cwd=str(fake_repo), env=env,
                                    capture_output=True, text=True, timeout=10)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual([json.loads(line) for line in calls.read_text().splitlines()],
                             [['nextest', 'run', '-p', 'tachi-contract-tests', '-p', 'tachi-server',
                               '--locked', '--profile', 'ci']])

    def test_success_requires_junit_but_unstarted_tests_do_not(self):
        body = self.rust.split("      - name: Archive nextest JUnit timing report\n", 1)[1].split("\n      - ", 1)[0]
        self.assertIn("steps.workspace_tests.outcome == 'success'", body)
        self.assertIn("steps.workspace_tests.outcome == 'failure' && hashFiles(", body)
        self.assertIn("uses: ./.github/actions/upload-junit", body)
        uploader = (ROOT / ".github/actions/upload-junit/action.yml").read_text()
        self.assertEqual(uploader.count("if-no-files-found: error"), 3)
        self.assertNotIn("if-no-files-found: warn", uploader)
        self.assertNotIn("if-no-files-found: ignore", uploader)
        self.assertNotIn("if: always()", body)

    def test_execution_identity_and_regression_suite_are_wired(self):
        self.assertIn('python3 -m unittest scripts.test_candidate_identity', self.workflow)
        for name in ('ci.yml',):
            text = (ROOT / '.github/workflows' / name).read_text()
            self.assertIn('fetch-depth: 2', text)
            self.assertIn("PR_BASE_SHA: ${{ github.event.pull_request.base.sha || '' }}", text)
            self.assertIn('python3 scripts/candidate_identity.py --requested-head "$PR_HEAD_SHA" --base "$PR_BASE_SHA"', text)
        self.assertIn("git rev-parse HEAD", self.rust)
        self.assertIn("git rev-parse 'HEAD^{tree}'", self.rust)
        self.assertIn('python3 -m unittest discover -s .github/scripts -p "test_ci_acceptance.py" -v', self.workflow)

    def test_execution_identity_opts_in_to_exact_missing_object_fetch(self):
        for name in ('ci.yml',):
            text = (ROOT / '.github/workflows' / name).read_text()
            body = text.split('      - name: Record executed candidate identity\n', 1)[1].split('\n      - ', 1)[0]
            self.assertIn('python3 scripts/candidate_identity.py --requested-head "$PR_HEAD_SHA" --base "$PR_BASE_SHA" --fetch-missing', body)

    def test_scope_producers_and_consumers_fetch_the_same_immutable_inputs(self):
        prepare = 'python3 scripts/candidate_identity.py --requested-head "$PR_HEAD_SHA" --base "$PR_BASE_SHA" --fetch-missing'
        for workflow, aggregate in [('ci.yml', 'ci_acceptance.py')]:
            text = (ROOT / '.github/workflows' / workflow).read_text()
            for command in ('python3 .github/scripts/ci_scope.py --github-output',
                            'python3 .github/scripts/' + aggregate):
                self.assertIn('        run: |\n          ' + prepare + '\n          ' + command, text)

    def test_dated_platform_policy_stays_visible_in_script_and_docs(self):
        script = (ROOT / ".github/scripts/ci_acceptance.py").read_text()
        self.assertIn("2026-09-23", script)
        self.assertIn("#1963", script)
        for doc in ("docs/engineering/operations/ci-scheduling.md",):
            text = (ROOT / doc).read_text()
            self.assertIn("2026-09-23", text)
            self.assertIn("#1963", text)


if __name__ == "__main__":
    unittest.main()
