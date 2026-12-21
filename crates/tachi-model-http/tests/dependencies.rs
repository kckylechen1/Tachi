use std::process::Command;

#[test]
fn model_crates_are_independent_of_product_and_storage() {
    for package in ["tachi-model-api", "tachi-model-http"] {
        let tree = Command::new(env!("CARGO"))
            .args([
                "tree",
                "--offline",
                "--locked",
                "--prefix",
                "none",
                "-p",
                package,
            ])
            .output()
            .unwrap();
        assert!(
            tree.status.success(),
            "{}",
            String::from_utf8_lossy(&tree.stderr)
        );
        for line in std::str::from_utf8(&tree.stdout).unwrap().lines() {
            let name = line.split_whitespace().next().unwrap();
            assert!(
                !matches!(
                    name,
                    "memcore" | "rusqlite" | "vault-kit" | "tachi-llm" | "tachi-server"
                ),
                "{package} pulls in {name}"
            );
            if package == "tachi-model-api" {
                assert!(
                    !matches!(name, "reqwest" | "tokio")
                        && (!name.starts_with("tachi-") || name == package),
                    "{package} pulls in {name}"
                );
            }
        }
    }
}
