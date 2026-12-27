use serde_json::Value;

pub fn rerank_body(model: &str, query: &str, documents: &[&String], top_k: usize) -> Value {
    serde_json::json!({"model":model,"query":query,"documents":documents,"top_k":top_k})
}

pub fn decode_rerank(text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|e| format!("Failed to parse Voyage rerank response: {e}"))
}

pub fn parse_rerank(json: &Value, index_map: &[usize]) -> Result<Vec<(usize, f64)>, String> {
    let data = json["data"]
        .as_array()
        .ok_or("Invalid Voyage rerank response: missing data array")?;
    let mut pairs = Vec::with_capacity(data.len());
    for item in data {
        let filtered_index = usize::try_from(
            item["index"]
                .as_u64()
                .ok_or("Invalid Voyage rerank response: missing index")?,
        )
        .map_err(|_| "Invalid Voyage rerank response: index out of range")?;
        let relevance = item["relevance_score"]
            .as_f64()
            .ok_or("Invalid Voyage rerank response: missing relevance_score")?;
        pairs.push((filtered_index, relevance));
    }
    remap_filtered_indices(pairs, index_map)
}

pub fn non_empty_rerank_documents(documents: &[String]) -> (Vec<&String>, Vec<usize>) {
    documents
        .iter()
        .enumerate()
        .filter(|(_, doc)| !doc.trim().is_empty())
        .map(|(idx, doc)| (doc, idx))
        .unzip()
}

pub fn remap_filtered_indices(
    pairs: Vec<(usize, f64)>,
    index_map: &[usize],
) -> Result<Vec<(usize, f64)>, String> {
    if pairs.is_empty() {
        return Err("Invalid rerank response: no results".to_string());
    }
    pairs
        .into_iter()
        .map(|(filtered_index, relevance)| {
            // Indices refer to the submitted, non-empty documents. Falling
            // back to the filtered index can silently score a different row.
            index_map
                .get(filtered_index)
                .map(|&orig_index| (orig_index, relevance))
                .ok_or_else(|| "Invalid rerank response: index out of range".to_string())
        })
        .collect()
}
