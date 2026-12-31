import contextlib
import io
import subprocess
import unittest
from unittest.mock import patch

from scripts import setup_agent_mcp as setup


class SetupAgentMcpWrapperTests(unittest.TestCase):
    def run_wrapper(self, *args):
        out = io.StringIO()
        err = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = setup.main(list(args))
        return code, out.getvalue(), err.getvalue()

    def test_build_tachi_args_inserts_explicit_agent_all_when_omitted(self):
        self.assertEqual(
            setup.build_tachi_args(["--url", "http://127.0.0.1:6919/mcp"]),
            ["--agent", "all", "--url", "http://127.0.0.1:6919/mcp"],
        )
        self.assertEqual(
            setup.build_tachi_args(["--agent", "claude-code", "--apply"]),
            ["--agent", "claude-code", "--apply"],
        )
        self.assertEqual(
            setup.build_tachi_args(["--agent=codex"]),
            ["--agent=codex"],
        )
        self.assertEqual(setup.build_tachi_args(["--help"]), ["--help"])

    def test_delegates_to_tachi_when_found_on_path(self):
        completed = subprocess.CompletedProcess(
            args=["/usr/local/bin/tachi", "mcp", "install", "--agent", "claude-code"],
            returncode=0,
        )
        with patch.object(setup.shutil, "which", return_value="/usr/local/bin/tachi"), \
             patch.object(setup.subprocess, "run", return_value=completed) as run_mock:
            code, _out, err = self.run_wrapper("--agent", "claude-code")

        self.assertEqual(code, 0)
        self.assertIn("deprecated", err)
        self.assertIn("tachi mcp install --agent claude-code", err)
        run_mock.assert_called_once_with(
            ["/usr/local/bin/tachi", "mcp", "install", "--agent", "claude-code"],
            check=False,
        )

    def test_prints_equivalent_command_when_tachi_is_not_on_path(self):
        with patch.object(setup.shutil, "which", return_value=None):
            code, out, err = self.run_wrapper("--agent", "cursor")
            self.assertEqual(code, 0)
            self.assertEqual(out.strip(), "tachi mcp install --agent cursor")
            self.assertIn("deprecated", err)

            apply_code, apply_out, apply_err = self.run_wrapper("--agent", "cursor", "--apply")
            self.assertEqual(apply_code, 1)
            self.assertEqual(apply_out.strip(), "tachi mcp install --agent cursor --apply")
            self.assertIn("deprecated", apply_err)


if __name__ == "__main__":
    unittest.main()
