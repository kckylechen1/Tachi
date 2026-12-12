"""Local operator grants and byte-level checks for the fixed edge job templates."""
import base64
from datetime import datetime, timezone
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import zlib

INLINE_JOBS = ("sha256", "sort-lines", "c-check")
FILE_JOBS = ("hash-file", "gzip")
JOBS = INLINE_JOBS + FILE_JOBS
_CHUNK = 1024 * 1024
MAX_FILE_BYTES = 512 * _CHUNK
MAX_OUTPUT_BYTES = 513 * _CHUNK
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


def _deadline(profile):
    stamp = profile["expires_at"]
    if not _matches(r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z", stamp):
        raise ValueError("expected a UTC node deadline in YYYY-MM-DDTHH:MM:SSZ format")
    return datetime.strptime(stamp, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=timezone.utc)


def profile_expired(profile):
    return "expires_at" in profile and _deadline(profile) <= datetime.now(timezone.utc)


def validate_profile(profile):
    fields = {"schema", "node", "host", "enabled", "role", "jobs"}
    if isinstance(profile, dict) and profile.get("schema") == "tachi.edge.node.v2":
        fields.add("expires_at")
    if not (
        isinstance(profile, dict)
        and profile.keys() == fields
        and profile["schema"] in ("tachi.edge.node.v1", "tachi.edge.node.v2")
        and type(profile["enabled"]) is bool
        and profile["role"] == "verifier"
        and isinstance(profile["jobs"], dict)
        and profile["jobs"].keys() <= set(JOBS)
        and profile["jobs"]
    ):
        raise ValueError("node profile does not authorize this verifier job")
    if "expires_at" in profile:
        _deadline(profile)  # Expired nodes must remain listable and revocable.
    grants = {}
    for key, image in profile["jobs"].items():
        grant = {"node": profile["node"], "host": profile["host"], "image": image}
        _validate_grant(grant)
        grants[key] = grant
    return grants


def load_node(path, job):
    profile = json.loads(Path(path).read_text(encoding="utf-8"), object_pairs_hook=_unique_fields)
    grants = validate_profile(profile)
    if profile_expired(profile):
        raise ValueError("Edge node profile expired")
    if not profile["enabled"] or job not in JOBS or job not in grants:
        raise ValueError("node profile does not authorize this verifier job")
    return grants[job]


def validate_input(job, payload):
    # The SSH runner ships this function alone with JOBS and MAX_BYTES.
    if (job not in JOBS or job not in ("sha256", "sort-lines", "c-check")
            or not isinstance(payload, bytes) or not 1 <= len(payload) <= MAX_BYTES):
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
    validate_input(job, payload)
    return _manifest(grant, job, head, claim_id, job_id, "tachi.edge.v1",
                     hashlib.sha256(payload).hexdigest(), len(payload))


def job_facts(grant, job, head, digest, size):
    _validate_grant(grant)
    if not _matches(r"[0-9a-f]{40}", head):
        raise ValueError("invalid Edge Git revision")
    return {**grant, "job": job, "input_sha256": digest, "byte_size": size, "head": head}


def _manifest(grant, job, head, claim_id, job_id, schema, digest, size):
    facts = job_facts(grant, job, head, digest, size)
    if not (
        _matches(r"[0-9a-f]{32}", job_id)
        and _matches(r"claim-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", claim_id)
    ):
        raise ValueError("invalid job ID or claim ID")
    return {
        "schema": schema, "job_id": job_id, **facts,
        "claim_id": claim_id, "transition_version": 1,
    }


def _check_binding(manifest, payload, receipt, build, fields):
    if not isinstance(manifest, dict):
        raise ValueError("invalid manifest")
    expected = build(
        {key: manifest.get(key) for key in ("node", "host", "image")},
        manifest.get("job"), payload, manifest.get("head"),
        manifest.get("claim_id"), manifest.get("job_id"),
    )
    if not (
        isinstance(receipt, dict)
        and receipt.keys() == {"manifest", "output_sha256", "output_size", "exit_code"} | fields
        and isinstance(receipt["manifest"], dict)
        and manifest == expected == receipt["manifest"]
        # Python compares True, 1 and 1.0 equal.
        and all(type(m[k]) is int for m in (manifest, receipt["manifest"])
                for k in ("byte_size", "transition_version"))
        and type(receipt["exit_code"]) is int
        and type(receipt["output_size"]) is int
    ):
        raise ValueError("invalid receipt or manifest binding")
    return expected


def verify_result(manifest, payload, receipt):
    expected = _check_binding(manifest, payload, receipt, make_manifest, {"output_b64"})
    if not (
        isinstance(receipt["output_b64"], str)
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


def _chunks(path, limit):
    if not path.is_file() or not 1 <= path.stat().st_size <= limit:
        raise ValueError(f"expected a regular file of 1..{limit} bytes")
    size = 0
    with path.open("rb") as stream:
        while chunk := stream.read(_CHUNK):
            size += len(chunk)
            if size > limit:
                raise ValueError("edge file exceeds byte limit")
            yield chunk
    if not size:
        raise ValueError("empty edge file")


def file_digest(path: Path, limit=MAX_FILE_BYTES):
    digest = hashlib.sha256()
    size = 0
    for chunk in _chunks(path, limit):
        digest.update(chunk)
        size += len(chunk)
    return digest.hexdigest(), size


def snapshot_file(source: Path, destination: Path):
    with open(destination, "xb", opener=lambda path, flags: os.open(path, flags, 0o600)) as target:
        try:
            for chunk in _chunks(source, MAX_FILE_BYTES):
                target.write(chunk)
            target.flush()
            os.fsync(target.fileno())
        except BaseException:
            destination.unlink()
            raise


def make_file_manifest(grant, job, source: Path, head, claim_id, job_id):
    if job not in FILE_JOBS:
        raise ValueError("expected a file job")
    digest, size = file_digest(source)
    return _manifest(grant, job, head, claim_id, job_id, "tachi.edge.file.v1", digest, size)


def verify_file_result(manifest, source: Path, receipt, output: Path):
    expected = _check_binding(manifest, source, receipt, make_file_manifest, set())
    if receipt["exit_code"] != 0 or not 1 <= receipt["output_size"] <= MAX_OUTPUT_BYTES:
        raise ValueError("invalid file verdict or output size")
    if file_digest(output, MAX_OUTPUT_BYTES) != (receipt["output_sha256"], receipt["output_size"]):
        raise ValueError("invalid file size or digest")
    if expected["job"] == "hash-file":
        stdout = (expected["input_sha256"] + "  -\n").encode("ascii")
        with output.open("rb") as stream:
            if stream.read(len(stdout) + 1) != stdout:
                raise ValueError("edge hash differs from local computation")
        return

    try:
        with gzip.open(output, "rb") as decoded:
            for chunk in _chunks(source, MAX_FILE_BYTES):
                if decoded.read(len(chunk)) != chunk:
                    raise ValueError("gzip content differs from input")
            # Force trailer validation and reject expansion beyond the input.
            if decoded.read(1):
                raise ValueError("gzip content exceeds input")
    except (gzip.BadGzipFile, EOFError, zlib.error) as error:
        raise ValueError("invalid gzip stream") from error
