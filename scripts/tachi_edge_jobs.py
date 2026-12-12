"""Local operator grants and byte-level checks for the fixed edge job templates."""
import base64
import hashlib
import json
from pathlib import Path
import re

JOBS = ("sha256", "sort-lines", "c-check")
MAX_BYTES = 65536


def _matches(pattern, value):
    return isinstance(value, str) and re.fullmatch(pattern, value) is not None


def _unique_fields(pairs):
    fields = dict(pairs)
    if len(fields) != len(pairs):
        raise ValueError("duplicate node profile field")
    return fields


def _validate_grant(grant):
    if not (
        isinstance(grant, dict)
        and grant.keys() == {"node", "host", "image"}
        and _matches(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,47}", grant["node"])
        and _matches(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", grant["host"])
        and _matches(r"sha256:[0-9a-f]{64}", grant["image"])
    ):
        raise ValueError("invalid edge node, SSH alias or image ID")


def load_node(path, job):
    profile = json.loads(Path(path).read_text(encoding="utf-8"), object_pairs_hook=_unique_fields)
    if not (
        isinstance(profile, dict)
        and profile.keys() == {"schema", "node", "host", "enabled", "role", "jobs"}
        and profile["schema"] == "tachi.edge.node.v1"
        and profile["enabled"] is True
        and profile["role"] == "verifier"
        and isinstance(profile["jobs"], dict)
        and profile["jobs"].keys() <= set(JOBS)
        and job in JOBS and job in profile["jobs"]
    ):
        raise ValueError("node profile does not authorize this verifier job")
    grants = {}
    for key, image in profile["jobs"].items():
        grant = {"node": profile["node"], "host": profile["host"], "image": image}
        _validate_grant(grant)
        grants[key] = grant
    return grants[job]


def validate_input(job, payload):
    if job not in JOBS or not isinstance(payload, bytes) or not 1 <= len(payload) <= MAX_BYTES:
        raise ValueError("expected a fixed job and 1..65536 input bytes")
    if job == "sort-lines" and (b"\0" in payload or not payload.endswith(b"\n")):
        raise ValueError("sort-lines requires LF-terminated records without NUL")
    if job == "c-check":
        source = payload.decode("utf-8")
        # Reject directive markers, digraphs, trigraphs and line splices even in comments.
        if any(token in source for token in ("\0", "#", "%:", "??")) or re.search(
            r"\\[ \t\v\f]*[\r\n]", source
        ):
            raise ValueError("unsupported preprocessing or escape syntax in C input")


def make_manifest(grant, job, payload, head, claim_id, job_id):
    _validate_grant(grant)
    validate_input(job, payload)
    if not (
        _matches(r"[0-9a-f]{32}", job_id)
        and _matches(r"[0-9a-f]{40}", head)
        and _matches(r"claim-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", claim_id)
    ):
        raise ValueError("invalid job ID, head or claim ID")
    return {
        "schema": "tachi.edge.v1", "job_id": job_id, **grant, "job": job,
        "input_sha256": hashlib.sha256(payload).hexdigest(), "byte_size": len(payload),
        "head": head, "claim_id": claim_id, "transition_version": 1,
    }


def verify_result(manifest, payload, receipt):
    if not isinstance(manifest, dict):
        raise ValueError("invalid manifest")
    expected = make_manifest(
        {key: manifest.get(key) for key in ("node", "host", "image")},
        manifest.get("job"), payload, manifest.get("head"),
        manifest.get("claim_id"), manifest.get("job_id"),
    )
    if not (
        isinstance(receipt, dict)
        and receipt.keys() == {"manifest", "output_b64", "output_sha256", "output_size", "exit_code"}
        and isinstance(receipt["manifest"], dict)
        and manifest == expected == receipt["manifest"]
        # Python compares True, 1 and 1.0 equal.
        and all(type(m[k]) is int for m in (manifest, receipt["manifest"])
                for k in ("byte_size", "transition_version"))
        and type(receipt["exit_code"]) is int
        and type(receipt["output_size"]) is int
        and isinstance(receipt["output_b64"], str)
        and len(receipt["output_b64"]) <= 4 * ((MAX_BYTES + 2) // 3)
    ):
        raise ValueError("invalid receipt or manifest binding")
    output = base64.b64decode(receipt["output_b64"], validate=True)
    if (
        base64.b64encode(output).decode("ascii") != receipt["output_b64"]
        or len(output) != receipt["output_size"]
        or hashlib.sha256(output).hexdigest() != receipt["output_sha256"]
    ):
        raise ValueError("invalid output encoding, size or digest")

    job = expected["job"]
    if job == "c-check":
        # Only an observed compiler verdict. The hub does not compile the source.
        if output or receipt["exit_code"] not in (0, 1):
            raise ValueError("invalid compiler verdict")
    else:
        if job == "sha256":
            stdout = (expected["input_sha256"] + "  -\n").encode("ascii")
        else:
            stdout = b"\n".join(sorted(payload[:-1].split(b"\n"))) + b"\n"
        if receipt["exit_code"] != 0 or output != stdout:
            raise ValueError("edge result differs from local computation")
    return output
