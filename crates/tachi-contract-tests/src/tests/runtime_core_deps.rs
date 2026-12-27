//! `tachi-runtime-core` dependency allowlist (#2077 PR C).
//!
//! The crate may depend only on `memcore`, `tachi-params`,
//! `vault-kit`, and third-party crates already in the workspace lock.
//! A dependency on `tachi-server` or on any other workspace crate must
//! RED here — that would break the "leaf utilities only" contract.
//!
//! Dependencies come from `cargo metadata`, so every manifest form
//! (dotted tables, target tables, `package` renames, comments, quoting)
//! resolves exactly as Cargo resolves it.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use serde_json::Value;

const ALLOWED_WORKSPACE_DEPS: &[&str] = &["memcore", "tachi-params", "vault-kit"];
const CRATE: &str = "tachi-runtime-core";

fn workspace_metadata() -> Value {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .arg("--manifest-path")
        .arg(&manifest)
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("cargo metadata emits JSON")
}

#[test]
fn runtime_core_dependencies_stay_within_allowlist() {
    let metadata = workspace_metadata();
    let packages = metadata["packages"].as_array().expect("packages array");
    let workspace_names: BTreeSet<&str> = packages
        .iter()
        .filter_map(|package| package["name"].as_str())
        .collect();
    assert!(
        workspace_names.contains(CRATE),
        "{CRATE} is not a workspace member"
    );
    let core = packages
        .iter()
        .find(|package| package["name"] == CRATE)
        .expect("tachi-runtime-core package");

    // `name` is the real package name even when the manifest renames it.
    for dep in core["dependencies"].as_array().expect("dependencies array") {
        let name = dep["name"].as_str().expect("dependency name");
        assert_ne!(name, CRATE, "{CRATE} declares a self-dependency");
        if workspace_names.contains(name) {
            assert!(
                ALLOWED_WORKSPACE_DEPS.contains(&name),
                "{CRATE} depends on workspace crate '{name}' (kind {}, target {}), outside \
                 the #2077 allowlist {ALLOWED_WORKSPACE_DEPS:?}",
                dep["kind"],
                dep["target"]
            );
        }
    }
}

/// Architectural tier of a workspace crate (`core < domain < server_shell`).
/// Returns `None` for test-only crates that are not depended on by product crates.
fn crate_layer_tier(name: &str) -> Option<u8> {
    match name {
        // Tier 0: core (storage, leaf crypto/utilities, wire params, bootstrap)
        "tachi-model-api" | "tachi-model-http" | "vault-kit" | "memcore" | "tachi-runtime-core"
        | "tachi-params" | "tachi-bootstrap" => Some(0),
        // Tier 1: domain (portable kernel, runtime, hub, dispatch, foundry, llm, reaper/cleaner)
        "portable-kernel"
        | "tachi-retrieval"
        | "memory-server-runtime"
        | "tachi-hub"
        | "tachi-dispatch"
        | "tachi-foundry"
        | "tachi-llm"
        | "tachi-credential-profile"
        | "tachi-build-broker"
        | "tachi-clean"
        | "tachi-exec-env-reaper" => Some(1),
        // Tier 2: server shells (CLI, router, binaries)
        "portable-server" | "tachi-server" => Some(2),
        // Standalone test-only workspace crates
        "tachi-contract-tests"
        | "tachi-bootstrap-tests"
        | "tachi-delivery-tests"
        | "tachi-vault-tests" => None,
        _ => panic!(
            "Unclassified workspace crate '{name}'. Classify it in \
             crates/tachi-contract-tests/src/tests/runtime_core_deps.rs::crate_layer_tier() \
             (core=0 < domain=1 < server_shell=2)."
        ),
    }
}

/// Every dependency kind of a product crate counts, dev-dependencies included,
/// like `runtime_core_dependencies_stay_within_allowlist` above.
#[test]
fn workspace_dependency_direction_has_no_upward_edges() {
    let metadata = workspace_metadata();
    let packages = metadata["packages"].as_array().expect("packages array");
    let workspace_names: BTreeSet<&str> = packages
        .iter()
        .filter_map(|package| package["name"].as_str())
        .collect();

    for package in packages {
        let pkg_name = package["name"].as_str().expect("package name");
        let Some(pkg_tier) = crate_layer_tier(pkg_name) else {
            continue;
        };
        for dep in package["dependencies"]
            .as_array()
            .expect("dependencies array")
        {
            let dep_name = dep["name"].as_str().expect("dependency name");
            if !workspace_names.contains(dep_name) {
                continue;
            }
            let dep_tier = crate_layer_tier(dep_name).unwrap_or_else(|| {
                panic!(
                    "Product crate '{pkg_name}' must not depend on test-only workspace crate '{dep_name}'"
                )
            });
            assert!(
                dep_tier <= pkg_tier,
                "Upward architectural dependency forbidden: '{pkg_name}' (tier {pkg_tier}) \
                 depends on '{dep_name}' (tier {dep_tier}). Keep dependencies flowing downward \
                 (core=0 < domain=1 < server_shell=2); move shared logic to a lower-tier crate."
            );
        }
    }
}
