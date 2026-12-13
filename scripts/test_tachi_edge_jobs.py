"""Offline checks of the operator profile and Hub receipt contract."""
import base64
import gzip
import hashlib
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from tachi_edge_jobs import (
    FILE_JOBS, MAX_FILE_BYTES, MAX_OUTPUT_BYTES, load_node, make_file_manifest,
    make_manifest, snapshot_file, validate_input, validate_profile, verify_file_result, verify_result,
)

IMAGE = "sha256:" + "a" * 64
GRANT = {"node": "dgx2", "host": "dgx2-local", "image": IMAGE}
HEAD = "b" * 40
CLAIM = "claim-4bc5eeca-b3aa-4e74-9005-dc5abcfc7213"
JOB_ID = "c" * 32
ABC = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"


def receipt(manifest, output, code=0):
    return {
        "manifest": manifest.copy(), "exit_code": code,
        "output_b64": base64.b64encode(output).decode("ascii"),
        "output_sha256": hashlib.sha256(output).hexdigest(), "output_size": len(output),
    }


class EdgeJobsTests(unittest.TestCase):
    def test_profile_grants_only_named_templates(self):
        profile = {
            "schema": "tachi.edge.node.v1", "node": "dgx2", "host": "dgx2-local",
            "enabled": True, "role": "verifier", "jobs": {"sha256": IMAGE},
        }
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "node.json"
            path.write_text(json.dumps(profile))
            self.assertEqual(load_node(path, "sha256"), GRANT)
            with self.assertRaises(ValueError):
                load_node(path, "c-check")
            for override in (
                {"enabled": 1}, {"role": "worker"}, {"host": "-v"}, {"node": "a/b"},
                {"command": "custom"}, {"jobs": {"sha256": IMAGE, "custom": IMAGE}},
                {"jobs": {"sha256": IMAGE, "c-check": "gcc:latest"}},
            ):
                with self.subTest(override=override), self.assertRaises(ValueError):
                    path.write_text(json.dumps({**profile, **override}))
                    load_node(path, "sha256")
            path.write_text('{"enabled": false, ' + json.dumps(profile)[1:])
            with self.assertRaises(ValueError):
                load_node(path, "sha256")

    def test_disabled_file_grants_can_be_registered_but_not_run(self):
        profile = dict(schema="tachi.edge.node.v1", node="dgx2", host="dgx2-local",
                       enabled=False, role="verifier", jobs=dict.fromkeys(FILE_JOBS, IMAGE))
        validate_profile(profile)
        with self.assertRaises(ValueError):
            validate_profile(dict(profile, jobs={}))
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "node.json"
            path.write_text(json.dumps(profile))
            with self.assertRaises(ValueError):
                load_node(path, "gzip")
            path.write_text(json.dumps(dict(profile, enabled=True)))
            for job in FILE_JOBS:
                self.assertEqual(load_node(path, job), GRANT)
                with self.assertRaises(ValueError):
                    make_manifest(GRANT, job, b"abc", HEAD, CLAIM, JOB_ID)

    def test_input_contract(self):
        validate_input("sha256", b"\0\xff" * 32768)
        validate_input("c-check", b'const char *s = "hello\\n";\n')
        for job, payload in (
            ("sha256", b"x" * 65537), ("custom", b"x"),
            ("sort-lines", b"a\0b\n"), ("sort-lines", b"unterminated"),
            ("c-check", b"#include <stdio.h>"), ("c-check", b"%:include <stdio.h>"),
            ("c-check", b"??=include <stdio.h>"), ("c-check", b"%\\ \r\n:include <stdio.h>"),
            ("c-check", b"\xff"),
        ):
            with self.subTest(job=job, prefix=payload[:20]), self.assertRaises(ValueError):
                validate_input(job, payload)

    def test_sha256_recomputed_and_bound_to_request(self):
        manifest = make_manifest(GRANT, "sha256", b"abc", HEAD, CLAIM, JOB_ID)
        self.assertEqual(manifest, {
            **GRANT, "schema": "tachi.edge.v1", "job_id": JOB_ID, "job": "sha256",
            "input_sha256": ABC, "byte_size": 3, "head": HEAD,
            "claim_id": CLAIM, "transition_version": 1,
        })
        stdout = (ABC + "  -\n").encode()
        valid = receipt(manifest, stdout)
        self.assertEqual(verify_result(manifest, b"abc", valid), stdout)
        with self.assertRaises(ValueError):
            verify_result(manifest, b"abd", valid)
        for change in (
            {"job_id": "d" * 32}, {"claim_id": CLAIM[:-1] + "0"}, {"head": "0" * 40},
            {"image": "sha256:" + "0" * 64}, {"node": "other"}, {"transition_version": True},
            {"byte_size": 3.0}, {"extra": True},
        ):
            with self.subTest(change=change), self.assertRaises(ValueError):
                verify_result(manifest, b"abc", {**valid, "manifest": {**manifest, **change}})
        for change in (
            {"output_size": 68.0}, {"output_size": 67}, {"output_sha256": ABC},
            {"exit_code": False}, {"extra": True}, receipt(manifest, b"wrong\n"),
        ):
            with self.subTest(fields=list(change)), self.assertRaises(ValueError):
                verify_result(manifest, b"abc", {**valid, **change})

    def test_byte_sort_preserves_duplicate_and_blank_lines(self):
        data = b"\xff\nZ\n\nA\r\nZ\n"
        manifest = make_manifest(GRANT, "sort-lines", data, HEAD, CLAIM, JOB_ID)
        stdout = b"\nA\r\nZ\nZ\n\xff\n"
        self.assertEqual(verify_result(manifest, data, receipt(manifest, stdout)), stdout)
        with self.assertRaises(ValueError):
            verify_result(manifest, data, receipt(manifest, b"\nA\r\nZ\n\xff\n"))

    def test_noncanonical_base64_with_correct_bytes(self):
        manifest = make_manifest(GRANT, "sort-lines", b"\n", HEAD, CLAIM, JOB_ID)
        with self.assertRaises(ValueError):
            verify_result(manifest, b"\n", {**receipt(manifest, b"\n"), "output_b64": "Ch=="})

    def test_compiler_verdict_is_observed_only(self):
        data = b"int main(void) { return 0; }\n"
        manifest = make_manifest(GRANT, "c-check", data, HEAD, CLAIM, JOB_ID)
        for code in (0, 1):
            self.assertEqual(verify_result(manifest, data, receipt(manifest, b"", code)), b"")
        for invalid in (receipt(manifest, b"", 127), receipt(manifest, b"ok")):
            with self.assertRaises(ValueError):
                verify_result(manifest, data, invalid)


class FileJobsTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.source = Path(directory.name) / "source"
        self.snapshot = Path(directory.name) / "snapshot"
        self.output = Path(directory.name) / "output"

    def result(self, manifest, data):
        self.output.write_bytes(data)
        return dict(manifest=manifest.copy(), exit_code=0, output_size=len(data),
                    output_sha256=hashlib.sha256(data).hexdigest())

    def test_hash_verifies_snapshot_and_exact_stdout(self):
        self.source.write_bytes(b"abc")
        snapshot_file(self.source, self.snapshot)
        self.source.write_bytes(b"abd")
        self.assertEqual(self.snapshot.stat().st_mode & 0o777, 0o600)
        with self.assertRaises(FileExistsError):
            snapshot_file(self.source, self.snapshot)
        manifest = make_file_manifest(GRANT, "hash-file", self.snapshot, HEAD, CLAIM, JOB_ID)
        self.assertEqual(manifest, {
            **GRANT, "schema": "tachi.edge.file.v1", "job_id": JOB_ID, "job": "hash-file",
            "input_sha256": ABC, "byte_size": 3, "head": HEAD,
            "claim_id": CLAIM, "transition_version": 1,
        })
        valid = self.result(manifest, (ABC + "  -\n").encode())
        verify_file_result(manifest, self.snapshot, valid, self.output)
        with self.assertRaises(ValueError):
            verify_file_result(manifest, self.source, valid, self.output)
        for change in (
            {"output_size": 68.0}, {"output_size": 67}, {"output_sha256": ABC},
            {"exit_code": False}, {"exit_code": 1}, {"output_b64": ""},
            {"manifest": dict(manifest, transition_version=True)},
            {"manifest": dict(manifest, claim_id=CLAIM[:-1] + "0")},
        ):
            with self.subTest(change=change), self.assertRaises(ValueError):
                verify_file_result(manifest, self.snapshot, {**valid, **change}, self.output)
        wrong = self.result(manifest, (ABC + " *-\n").encode())
        with self.assertRaises(ValueError):
            verify_file_result(manifest, self.snapshot, wrong, self.output)

    def test_snapshot_and_output_limits(self):
        with self.source.open("wb") as stream:
            stream.truncate(MAX_FILE_BYTES + 1)
        with self.assertRaises(ValueError):
            snapshot_file(self.source, self.snapshot)
        self.assertFalse(self.snapshot.exists())
        self.source.write_bytes(b"abc")
        manifest = make_file_manifest(GRANT, "gzip", self.source, HEAD, CLAIM, JOB_ID)
        valid = self.result(manifest, gzip.compress(b"abc"))
        with self.output.open("ab") as stream:
            stream.truncate(MAX_OUTPUT_BYTES + 1)
        with self.assertRaises(ValueError):
            verify_file_result(manifest, self.source, valid, self.output)

    def test_multichunk_gzip_and_corrupt_results_with_matching_digests(self):
        block = bytes(range(256)) * 4096
        with self.source.open("wb") as stream, gzip.open(self.output, "wb") as compressed:
            for _ in range(9):
                stream.write(block)
                compressed.write(block)
            stream.write(b"end")
            compressed.write(b"end")
        snapshot_file(self.source, self.snapshot)
        manifest = make_file_manifest(GRANT, "gzip", self.snapshot, HEAD, CLAIM, JOB_ID)
        self.assertEqual(manifest["byte_size"], len(block) * 9 + 3)
        data = self.output.read_bytes()
        valid = self.result(manifest, data)
        verify_file_result(manifest, self.snapshot, valid, self.output)
        for bad in (data[:-1], data[:-8] + bytes(8), data + gzip.compress(block),
                    gzip.compress(block + b"wrong"), b"plain"):
            with self.subTest(size=len(bad)), self.assertRaises(ValueError):
                verify_file_result(manifest, self.snapshot, self.result(manifest, bad), self.output)


if __name__ == "__main__":
    unittest.main()
