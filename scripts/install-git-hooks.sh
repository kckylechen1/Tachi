#!/usr/bin/env bash
# Configure this repository (and its git worktrees) to use tracked hooks in .githooks.
set -euo pipefail

fail() {
  printf 'install-git-hooks: FAILED -- %s\n' "$1" >&2
  if [[ -n "${2:-}" ]]; then
    printf 'install-git-hooks: remediation: %s\n' "$2" >&2
  fi
  exit 1
}

REPO_ROOT="$(git rev-parse --show-toplevel 2>/dev/null)" || fail \
  "not inside a git working tree" \
  "run this script from inside a Tachi clone or worktree"

HOOK_PATH="${REPO_ROOT}/.githooks/pre-commit"
if [[ ! -f "${HOOK_PATH}" ]]; then
  fail "missing hook file: ${HOOK_PATH}" \
    "restore .githooks/pre-commit from the repository before installing hooks"
fi

if [[ ! -x "${HOOK_PATH}" ]]; then
  fail "hook file is not executable: ${HOOK_PATH}" \
    "run 'chmod +x .githooks/pre-commit' and re-run scripts/install-git-hooks.sh"
fi

git -C "${REPO_ROOT}" config core.hooksPath .githooks

configured_path="$(git -C "${REPO_ROOT}" config --get core.hooksPath || true)"
if [[ "${configured_path}" != ".githooks" ]]; then
  fail "core.hooksPath resolved to '${configured_path}' instead of '.githooks'" \
    "check worktree or global git config overrides for core.hooksPath"
fi

printf 'install-git-hooks: configured core.hooksPath=.githooks for %s\n' "${REPO_ROOT}"
