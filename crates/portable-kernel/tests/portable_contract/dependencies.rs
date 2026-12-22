use serde_json::Value;
use std::process::Command;

const PRODUCT: [&str; 4] = ["tachi-llm", "tachi-server", "tachi-hub", "tachi-foundry"];

fn cargo(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(args)
        .arg("--frozen")
        .output()
        .expect("run Cargo");
    assert!(
        output.status.success(),
        "cargo {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn portable_manifests_exclude_product_dependencies() {
    // Cargo expands workspace inheritance and exposes the real name behind aliases.
    let metadata: Value = serde_json::from_str(&cargo(&[
        "metadata",
        "--format-version",
        "1",
        "--no-deps",
        "--manifest-path",
        "Cargo.toml",
    ]))
    .unwrap();
    for root in ["portable-kernel", "portable-server"] {
        let package = metadata["packages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == root)
            .expect("portable workspace member");
        let deps = package["dependencies"].as_array().unwrap();
        let mut has_memcore = false;
        for dep in deps {
            let name = dep["name"].as_str().unwrap();
            assert!(
                !PRODUCT.contains(&name),
                "{root} directly depends on {name}"
            );
            if name == "memcore" {
                has_memcore = true;
                assert_eq!(dep["uses_default_features"], false, "{root}");
                assert!(
                    !dep["features"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|f| f == "admin" || f == "default"),
                    "{root}: {dep}"
                );
            }
        }
        if root == "portable-kernel" {
            assert!(has_memcore);
        }
    }
}

#[test]
fn isolated_portable_graphs_resolve_without_product_or_admin() {
    // Resolve each root separately so feature unification cannot hide a server-only edge.
    for root in ["portable-kernel", "portable-server"] {
        let mut args = vec![
            "tree", "-p", root, "--prefix", "none", "--format", "{p}|{f}",
        ];
        if cfg!(feature = "remote-retrieval") {
            args.extend(["--features", "remote-retrieval"]);
        }
        let tree = cargo(&args);
        let mut found = false;
        for line in tree.lines() {
            let (package, features) = line.split_once('|').expect("package and features");
            let name = package.split_whitespace().next().unwrap();
            assert!(!PRODUCT.contains(&name), "{root} resolves {line}");
            if !cfg!(feature = "remote-retrieval") {
                assert!(
                    !matches!(
                        name,
                        "tachi-retrieval" | "tachi-model-api" | "tachi-model-http"
                    ),
                    "{root} resolves {line}"
                );
            }
            if root == "portable-kernel" {
                assert!(
                    !matches!(name, "reqwest" | "tachi-model-http"),
                    "{root} resolves {line}"
                );
            }
            if name == "memcore" {
                found = true;
                assert!(
                    !features.split([',', ' ']).any(|f| f == "admin"),
                    "{root} resolves {line}"
                );
            }
        }
        assert!(found, "{root} must resolve memcore");
    }
}
