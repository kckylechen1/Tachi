# macOS Release, Native Adapter, and Dogfood Verification

Hosted CI is the merge gate, not the user's platform. Use this runbook for release candidates and changes to macOS platform paths, native Staff adapters, the worker prompt, MCP injection, sandbox profiles, or HTTP MCP workflows.

## 1. Release candidates & macOS platform paths

Changes to macOS platform paths (file copy/IO, locking, process lifecycle, `launchd`) and release candidates require verification on a real owner Mac:

- Run the built candidate binary directly and exercise the affected path (for releases: migration and `doctor`) against a copy of real data—never the live store.
- For releases, also run:
  ```bash
  python3 scripts/dogfood_e2e.py --tachi <candidate> --baseline <deployed>
  ```
- Install the candidate and switch the deployed daemon only with zero regressions.
- Report the macOS version and results in the PR or release handoff.

## 2. Native Staff adapters, worker prompt, MCP injection, and sandbox profile

Changes to these surfaces also require real-account verification on the owner Mac (temporary Tachi home; host credentials are only snapshotted):

```bash
python3 scripts/native_acceptance.py --tachi <candidate>
```

- Report adapter versions and results in the PR.
- A defect found there lands first as a deterministic-peer dogfood check, then the fix.

## 3. HTTP MCP dogfood workflows

- Dogfood verifies user- and agent-visible workflows over HTTP MCP.
- Reuse an existing scenario when it covers the changed behavior; add or update one when coverage is missing. Report the affected candidate run.
- A bug found in dogfood gets a discriminating regression scenario before the fix.
