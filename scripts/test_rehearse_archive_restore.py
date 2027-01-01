import os
from pathlib import Path
import signal
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import rehearse_archive_restore as restore


class ArchiveRestoreTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.source = Path(scratch.name) / "archive.db"
        self.destination = self.source.with_name("restored.db")
        db = sqlite3.connect(self.source)
        db.execute("CREATE TABLE evidence(value)")
        db.execute("INSERT INTO evidence VALUES (42)")
        db.commit()
        db.close()

    def stall_workers(self, *, always):
        original = subprocess.Popen
        children = []

        def launch(*args, **kwargs):
            if children:
                self.assertIsNotNone(children[-1].returncode)
                with self.assertRaises(ChildProcessError):
                    os.waitpid(children[-1].pid, os.WNOHANG)
            child = original(*args, **kwargs)
            if always or not children:
                os.kill(child.pid, signal.SIGSTOP)
                with self.assertRaises(BlockingIOError):
                    restore.stage_archive(self.source, self.destination)
            children.append(child)
            return child

        return children, patch.object(subprocess, "Popen", side_effect=launch)

    def test_retry_reaps_stalled_worker_before_copying(self):
        children, launch = self.stall_workers(always=False)
        with launch:
            restore.stage_archive(self.source, self.destination, timeout=1)
        self.assertEqual(len(children), 2)
        self.assertEqual(self.destination.read_bytes(), self.source.read_bytes())

    def test_second_timeout_leaves_no_writer_or_partial_copy(self):
        children, launch = self.stall_workers(always=True)
        with launch, self.assertRaises(subprocess.TimeoutExpired):
            restore.stage_archive(self.source, self.destination, timeout=1)
        self.assertEqual(len(children), 2)
        with self.assertRaises(ChildProcessError):
            os.waitpid(children[-1].pid, os.WNOHANG)
        self.assertEqual(list(self.source.parent.iterdir()), [self.source])


if __name__ == "__main__":
    unittest.main()
