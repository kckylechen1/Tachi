use serde_json::{json, Value};

pub(in crate::copilot_ops) fn compact_layer_rows(
    rows: Vec<Value>,
    limit: usize,
    default_layer: Option<&str>,
    default_authority: Option<&str>,
) -> Vec<Value> {
    rows.into_iter()
        .take(limit)
        .map(|row| {
            let metadata = row.get("metadata").unwrap_or(&Value::Null);
            let mut out = serde_json::Map::new();
            for key in ["id", "db", "path", "topic", "summary", "excerpt"] {
                out.insert(
                    key.to_string(),
                    row.get(key).cloned().unwrap_or(Value::Null),
                );
            }
            for key in [
                "store",
                "revision",
                "timestamp",
                "valid_from",
                "valid_until",
                "archived",
                "superseded_by",
                "references_truncated",
            ] {
                if let Some(value) = row.get(key).filter(|value| !value.is_null()) {
                    out.insert(key.to_string(), value.clone());
                }
            }
            out.insert(
                "score".to_string(),
                row.get("score")
                    .or_else(|| row.get("relevance"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );

            for key in ["layer", "scope", "authority", "status", "source_ref"] {
                let value = metadata
                    .get(key)
                    .or_else(|| row.get(key))
                    .cloned()
                    .unwrap_or_else(|| match key {
                        "layer" => default_layer.map_or(Value::Null, |value| json!(value)),
                        "authority" => default_authority.map_or(Value::Null, |value| json!(value)),
                        "scope" => row.get("db").cloned().unwrap_or(Value::Null),
                        _ => Value::Null,
                    });
                if !value.is_null() {
                    out.insert(key.to_string(), value);
                }
            }

            for key in ["source_refs", "applies_to"] {
                if let Some(value) = metadata.get(key).or_else(|| row.get(key)) {
                    out.insert(key.to_string(), value.clone());
                }
            }

            let references: Vec<_> =
                crate::shared_defs::evidence_references(row.get("references"), metadata).collect();
            if !references.is_empty() {
                out.insert("references".to_string(), json!(references));
            }

            Value::Object(out)
        })
        .collect()
}
