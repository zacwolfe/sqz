/// Schema-Aware JSON Projection — strips JSON to only the fields
/// relevant to the current context.
///
/// Unlike `strip_nulls` (removes null values) or `keep_fields` (requires
/// an explicit field list), projection automatically removes low-value
/// fields by default:
///
/// - Bookkeeping fields by exact name: `__v`, `etag`, request and
///   correlation ids
/// - Empty collections and strings: `[]`, `{}`, `""`
///
/// Prefix rules, same-day timestamp dedup, and depth summaries are opt-in.
/// Names like `_id`, `_source`, `_embedded`, `_links`, `cursor`, or
/// `traceback` carry the payload, the record id, or the next page in real
/// APIs, so the defaults leave them alone.

use crate::error::Result;

/// Parse a string as a truthy value, supporting common formats like "1", "true", "yes", "on".
fn parse_truthy(value: &str) -> bool {
    matches!(value.trim(), "1" | "true" | "yes" | "on")
}

/// Configuration for JSON projection.
#[derive(Debug, Clone)]
pub struct ProjectionConfig {
    /// Remove fields matching these prefixes (case-insensitive).
    pub strip_prefixes: Vec<String>,
    /// Remove fields matching these exact names (case-insensitive).
    pub strip_names: Vec<String>,
    /// Maximum nesting depth to preserve. Objects deeper than this
    /// are replaced with `{...N keys}` — but only when `summarize_deep`
    /// is true. Default: 64.
    pub max_depth: usize,
    /// Replace objects deeper than `max_depth` with a lossy
    /// `{...N keys}` summary. This DELETES the real subtree, so it is
    /// off by default — deeply nested API payloads (e.g. cohort
    /// definitions) lose their actual values otherwise. Default: false.
    pub summarize_deep: bool,
    /// Remove empty arrays and objects. Default: true.
    pub strip_empty: bool,
    /// Deduplicate timestamp fields that have the same date (e.g., created_at, updated_at).
    /// Only keeps the first one if multiple fields with the same date prefix.
    /// Default: false.
    pub dedup_timestamps: bool,
    /// Master switch. When false, `project_json` returns the input
    /// unchanged and reports zero savings. Default: true.
    pub enabled: bool,
    /// Name the removed fields in a `_sqz_omitted` marker on the root
    /// object, so a caller can re-request what projection dropped instead
    /// of guessing why a value vanished. Default: true.
    pub hint_omitted_fields: bool,
}

impl Default for ProjectionConfig {
    fn default() -> Self {
        Self {
            strip_prefixes: Vec::new(),
            strip_names: vec![
                "__v".to_string(),
                "etag".to_string(),
                "request_id".to_string(),
                "x_request_id".to_string(),
                "correlation_id".to_string(),
            ],
            // Guards pathological nesting only; real payloads go deeper than 5.
            max_depth: 64,
            summarize_deep: false,
            strip_empty: true,
            dedup_timestamps: false,
            enabled: true,
            hint_omitted_fields: true,
        }
    }
}

impl ProjectionConfig {
    /// Apply environment-variable overrides, mirroring the `SQZ_NO_DEDUP`
    /// escape-hatch pattern. End users tune projection without touching
    /// any config file:
    ///
    /// - `SQZ_JSON_SUMMARIZE_DEEP=1` — opt back into the lossy
    ///   `{...N keys}` truncation of deeply nested objects (off by default).
    /// - `SQZ_JSON_MAX_DEPTH=12` — depth at which that truncation kicks in.
    /// - `SQZ_NO_JSON=1` — disable JSON projection entirely (off by default).
    /// - `SQZ_DEDUP_TIMESTAMPS=1` — enable timestamp deduplication (off by default).
    /// - `SQZ_NO_JSON_HINT=1` — keep the `_sqz_omitted` recovery hint off.
    ///
    /// Unset or unparseable vars leave the field untouched.
    pub fn with_env_overrides(mut self) -> Self {
        if let Ok(v) = std::env::var("SQZ_JSON_SUMMARIZE_DEEP") {
            self.summarize_deep = parse_truthy(&v);
        }
        if let Ok(v) = std::env::var("SQZ_JSON_MAX_DEPTH") {
            if let Ok(d) = v.trim().parse::<usize>() {
                self.max_depth = d;
            }
        }
        // Disable projection entirely via SQZ_NO_JSON
        if let Ok(v) = std::env::var("SQZ_NO_JSON") {
            self.enabled = !parse_truthy(&v);
        }
        // Keep the recovery hint off via SQZ_NO_JSON_HINT
        if let Ok(v) = std::env::var("SQZ_NO_JSON_HINT") {
            self.hint_omitted_fields = !parse_truthy(&v);
        }
        // Enable timestamp deduplication via SQZ_DEDUP_TIMESTAMPS
        if let Ok(v) = std::env::var("SQZ_DEDUP_TIMESTAMPS") {
            self.dedup_timestamps = parse_truthy(&v);
        }
        self
    }
}

/// Result of JSON projection.
#[derive(Debug, Clone)]
pub struct ProjectionResult {
    /// The projected JSON string.
    pub data: String,
    /// Number of fields removed.
    pub fields_removed: usize,
    /// Estimated tokens saved.
    pub tokens_saved: u32,
}

/// Apply schema-aware projection to a JSON string.
///
/// Returns the projected JSON and stats, or the original string unchanged
/// if it's not valid JSON or projection doesn't help.
pub fn project_json(input: &str, config: &ProjectionConfig) -> Result<ProjectionResult> {
    // Master kill switch: SQZ_NO_JSON=1 sets `enabled = false`, and a
    // disabled projection must be a byte-exact passthrough, not a partial one.
    if !config.enabled {
        return Ok(ProjectionResult {
            data: input.to_string(),
            fields_removed: 0,
            tokens_saved: 0,
        });
    }

    let trimmed = input.trim();
    let mut value: serde_json::Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => {
            return Ok(ProjectionResult {
                data: input.to_string(),
                fields_removed: 0,
                tokens_saved: 0,
            });
        }
    };

    let original_tokens = estimate_tokens(input);
    let mut fields_removed = 0;
    let mut omitted_names: Vec<String> = Vec::new();

    project_value(&mut value, config, 0, &mut fields_removed, &mut omitted_names);

    note_omitted_fields(&mut value, &omitted_names, fields_removed, config);

    let projected = serde_json::to_string(&value)
        .unwrap_or_else(|_| input.to_string());

    let projected_tokens = estimate_tokens(&projected);
    let tokens_saved = original_tokens.saturating_sub(projected_tokens);

    // Only return projected version if it's actually smaller or fields were removed
    if projected.len() < input.len() || fields_removed > 0 {
        Ok(ProjectionResult {
            data: projected,
            fields_removed,
            tokens_saved,
        })
    } else {
        Ok(ProjectionResult {
            data: input.to_string(),
            fields_removed: 0,
            tokens_saved: 0,
        })
    }
}

/// Name the removed fields once, on the root object, so a caller can ask
/// for them again instead of guessing why a value vanished. Controlled by
/// `hint_omitted_fields` (and `SQZ_NO_JSON_HINT=1`), and never added when
/// nothing was removed.
fn note_omitted_fields(
    value: &mut serde_json::Value,
    omitted: &[String],
    fields_removed: usize,
    config: &ProjectionConfig,
) {
    if !config.hint_omitted_fields || fields_removed == 0 || omitted.is_empty() {
        return;
    }
    let Some(map) = value.as_object_mut() else {
        return;
    };
    let mut names = omitted.to_vec();
    names.sort();
    // A pathological payload can drop dozens of keys; name a sample so the
    // hint itself stays cheaper than the fields it replaced.
    const MAX_NAMES: usize = 12;
    let shown = names.len().min(MAX_NAMES);
    let mut hint = names[..shown].join(", ");
    if names.len() > shown {
        hint.push_str(&format!(" (+{} more)", names.len() - shown));
    }
    map.insert(
        "_sqz_omitted".to_string(),
        serde_json::Value::String(format!("fields dropped by sqz projection: {hint}")),
    );
}

/// Recursively project a JSON value, removing low-value fields.
fn project_value(
    value: &mut serde_json::Value,
    config: &ProjectionConfig,
    depth: usize,
    removed: &mut usize,
    omitted: &mut Vec<String>,
) {
    match value {
        serde_json::Value::Object(map) => {
            // At max depth, replace deep objects with a summary. Lossy —
            // gated behind `summarize_deep` so structured payloads keep
            // their real values by default.
            if config.summarize_deep && depth >= config.max_depth {
                let key_count = map.len();
                if key_count > 0 {
                    map.clear();
                    map.insert(
                        "_sqz_summary".to_string(),
                        serde_json::Value::String(format!("{{...{key_count} keys}}")),
                    );
                    *removed += key_count;
                }
                return;
            }

            let keys_to_remove: Vec<String> = map
                .keys()
                .filter(|k| should_strip_field(k, config))
                .cloned()
                .collect();

            for key in &keys_to_remove {
                map.remove(key);
                if !omitted.iter().any(|seen| seen == key) {
                    omitted.push(key.clone());
                }
                *removed += 1;
            }

            // Strip empty collections
            if config.strip_empty {
                let empty_keys: Vec<String> = map
                    .iter()
                    .filter(|(_, v)| is_empty_collection(v))
                    .map(|(k, _)| k.clone())
                    .collect();
                for key in &empty_keys {
                    map.remove(key);
                    if !omitted.iter().any(|seen| seen == key) {
                        omitted.push(key.clone());
                    }
                    *removed += 1;
                }
            }

            // Dedup timestamps: if multiple timestamp fields exist on the same
            // day, keep only the most descriptive one
            if config.dedup_timestamps {
                dedup_timestamps(map, removed);
            }

            // Recurse into remaining values
            for v in map.values_mut() {
                project_value(v, config, depth + 1, removed, omitted);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr.iter_mut() {
                project_value(item, config, depth + 1, removed, omitted);
            }
        }
        _ => {}
    }
}

/// Check if a field name should be stripped based on the config.
fn should_strip_field(name: &str, config: &ProjectionConfig) -> bool {
    let lower = name.to_lowercase();

    // Check exact name matches
    for strip_name in &config.strip_names {
        if lower == strip_name.to_lowercase() {
            return true;
        }
    }

    // Check prefix matches
    for prefix in &config.strip_prefixes {
        let prefix_lower = prefix.to_lowercase();
        if lower.starts_with(&prefix_lower) && lower != prefix_lower {
            // Don't strip if the field IS the prefix (e.g., don't strip "id" for prefix "_")
            // But DO strip "_id", "debug_info", etc.
            return true;
        }
    }

    false
}

/// Check if a value is an empty collection.
fn is_empty_collection(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Array(arr) => arr.is_empty(),
        serde_json::Value::Object(map) => map.is_empty(),
        serde_json::Value::String(s) => s.is_empty(),
        _ => false,
    }
}

/// Remove redundant timestamp fields. If multiple fields end in `_at` or `_date` or `_time` and have the same date prefix (YYYY-MM-DD), keep only the first one.
///
/// This feature is disabled by default — set `ProjectionConfig::dedup_timestamps = true` to enable it.
/// It can also be enabled via the environment variable `SQZ_DEDUP_TIMESTAMPS=1`.
fn dedup_timestamps(
    map: &mut serde_json::Map<String, serde_json::Value>,
    removed: &mut usize,
) {
    let timestamp_fields: Vec<(String, String)> = map
        .iter()
        .filter_map(|(k, v)| {
            if (k.ends_with("_at") || k.ends_with("_date") || k.ends_with("_time"))
                && v.is_string()
            {
                let date_prefix = v.as_str().unwrap_or("").chars().take(10).collect::<String>();
                if date_prefix.len() == 10 && date_prefix.contains('-') {
                    return Some((k.clone(), date_prefix));
                }
            }
            None
        })
        .collect();

    if timestamp_fields.len() <= 1 {
        return;
    }

    // Group by date prefix
    let mut seen_dates: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut first_field_per_date: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut to_remove = Vec::new();

    for (field, date) in &timestamp_fields {
        if seen_dates.contains(date) {
            // This date was already seen — remove this field unless it's the "primary" one
            let primary = first_field_per_date.get(date).unwrap();
            // Keep the more descriptive field (created_at > updated_at > modified_at)
            let dominated = if field.contains("created") {
                // created_at is more important — remove the previous one
                to_remove.push(primary.clone());
                false
            } else {
                true
            };
            if dominated {
                to_remove.push(field.clone());
            }
        } else {
            seen_dates.insert(date.clone());
            first_field_per_date.insert(date.clone(), field.clone());
        }
    }

    for field in &to_remove {
        map.remove(field);
        *removed += 1;
    }
}

fn estimate_tokens(text: &str) -> u32 {
    ((text.len() as f64) / 4.0).ceil() as u32
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn project_default(input: serde_json::Value) -> (serde_json::Value, usize) {
        let result =
            project_json(&serde_json::to_string(&input).unwrap(), &ProjectionConfig::default()).unwrap();
        (serde_json::from_str(&result.data).unwrap(), result.fields_removed)
    }

    #[test]
    fn test_disabled_config() {
        let input = json!({
            "name": "Alice",
            "debug_info": "verbose stuff",
            "etag": "W/\"1\""
        });
        let config = ProjectionConfig {
            enabled: false,
            ..Default::default()
        };
        let result = project_json(&serde_json::to_string(&input).unwrap(), &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result.data).unwrap();
        // With enabled=false, the input should be returned unchanged
        assert_eq!(parsed["name"], "Alice");
        assert_eq!(parsed["debug_info"], "verbose stuff");
        assert_eq!(parsed["etag"], "W/\"1\"");
        assert_eq!(result.fields_removed, 0);
        assert_eq!(result.tokens_saved, 0);
    }

    #[test]
    fn test_strips_bookkeeping_fields_only() {
        let (parsed, removed) = project_default(json!({
            "id": 1,
            "name": "Alice",
            "_id": "abc123",
            "__v": 3,
            "etag": "W/\"1\"",
            "debug_info": "verbose stuff",
            "internal_state": "hidden"
        }));
        assert!(parsed.get("id").is_some(), "id should be kept");
        assert!(parsed.get("_id").is_some(), "a Mongo _id is the record id");
        assert!(parsed.get("debug_info").is_some(), "no prefix guessing by default");
        assert!(parsed.get("internal_state").is_some());
        assert!(parsed.get("__v").is_none(), "__v should be stripped");
        assert!(parsed.get("etag").is_none(), "etag should be stripped");
        assert_eq!(removed, 2);
    }

    #[test]
    fn test_keeps_payload_fields_real_apis_put_behind_underscores() {
        let (parsed, _) = project_default(json!({
            "hits": {"hits": [{"_id": "doc-1", "_score": 9.5, "_source": {"title": "Runbook"}}]},
            "_embedded": {"orders": [{"id": 7}]},
            "_links": {"next": {"href": "/orders?page=2"}},
            "cursor": "c2",
            "traceback": "File \"app.py\", line 3",
            "__typename": "Issue"
        }));
        assert_eq!(parsed["hits"]["hits"][0]["_source"]["title"], "Runbook");
        assert_eq!(parsed["_embedded"]["orders"][0]["id"], 7);
        assert_eq!(parsed["_links"]["next"]["href"], "/orders?page=2");
        assert_eq!(parsed["cursor"], "c2");
        assert!(parsed.get("traceback").is_some());
        assert_eq!(parsed["__typename"], "Issue");
    }

    #[test]
    fn test_keeps_deeply_nested_text() {
        // Notion search: the title is six levels down.
        let (parsed, _) = project_default(json!({
            "results": [{"properties": {"title": {"title": [{"plain_text": "Design note"}]}}}]
        }));
        assert_eq!(
            parsed["results"][0]["properties"]["title"]["title"][0]["plain_text"],
            "Design note"
        );
    }

    #[test]
    fn test_keeps_same_day_timestamps_by_default() {
        let (parsed, removed) = project_default(json!({
            "created_at": "2024-01-15T10:00:00Z",
            "closed_at": "2024-01-15T14:30:00Z"
        }));
        assert!(parsed.get("closed_at").is_some());
        assert_eq!(removed, 0);
    }

    #[test]
    fn test_strips_empty_collections() {
        let input = json!({
            "name": "Bob",
            "tags": [],
            "metadata": {},
            "bio": ""
        });
        let config = ProjectionConfig::default();
        let result = project_json(&serde_json::to_string(&input).unwrap(), &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result.data).unwrap();
        assert!(parsed.get("name").is_some());
        assert!(parsed.get("tags").is_none(), "empty array should be stripped");
        assert!(parsed.get("metadata").is_none(), "empty object should be stripped");
        assert!(parsed.get("bio").is_none(), "empty string should be stripped");
    }

    #[test]
    fn test_max_depth_truncation() {
        let input = json!({
            "a": {"b": {"c": {"d": {"e": {"f": "deep"}}}}}
        });
        let config = ProjectionConfig {
            max_depth: 3,
            summarize_deep: true,
            ..Default::default()
        };
        let result = project_json(&serde_json::to_string(&input).unwrap(), &config).unwrap();
        // At depth 3, the nested object should be replaced with a summary
        let parsed: serde_json::Value = serde_json::from_str(&result.data).unwrap();
        // Navigate to depth 3: a -> b -> c (this is where truncation happens)
        let at_depth = &parsed["a"]["b"]["c"];
        assert!(
            at_depth.get("_sqz_summary").is_some() || result.fields_removed > 0,
            "deep nesting should be truncated at max_depth: {:?}", parsed
        );
    }

    #[test]
    fn test_deep_values_preserved_by_default() {
        // Regression: anypipe cohort definitions nest deeper than the old
        // max_depth=5 and were being replaced with `{...N keys}`, deleting
        // the real resolver values. Default config must keep them.
        let input = json!({
            "definition": {
                "params": [
                    {"resolver": "GiftCard", "params": {
                        "credit_type": {"combinator": "OR", "values": [
                            {"resolver": "Now", "params": {"credit": "PROMO_X"}}
                        ]}
                    }}
                ],
                "resolver": "AND"
            }
        });
        let config = ProjectionConfig::default();
        let result = project_json(&serde_json::to_string(&input).unwrap(), &config).unwrap();
        // The leaf value must survive — no lossy summary token.
        assert!(!result.data.contains("_sqz_summary"), "deep subtree was summarized away: {}", result.data);
        assert!(result.data.contains("PROMO_X"), "leaf value lost: {}", result.data);
    }

    #[test]
    fn test_env_override_parsing() {
        // Drive the parsing logic directly rather than touching process env
        // (which would race other tests). Mirror with_env_overrides' rules.
        let parse_bool = |v: &str| matches!(v.trim(), "1" | "true" | "yes" | "on");
        assert!(parse_bool("1"));
        assert!(parse_bool(" true "));
        assert!(parse_bool("on"));
        assert!(!parse_bool("0"));
        assert!(!parse_bool("false"));
        assert!(!parse_bool(""));
        assert_eq!("12".trim().parse::<usize>().ok(), Some(12));
        assert_eq!("garbage".trim().parse::<usize>().ok(), None);
    }

    #[test]
    fn test_dedup_timestamps() {
        let input = json!({
            "name": "Alice",
            "created_at": "2024-01-15T10:00:00Z",
            "updated_at": "2024-01-15T14:30:00Z",
            "modified_at": "2024-01-15T14:30:00Z"
        });
        let config = ProjectionConfig {
            dedup_timestamps: true,
            ..Default::default()
        };
        let result = project_json(&serde_json::to_string(&input).unwrap(), &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result.data).unwrap();
        // Should keep created_at, drop one of the redundant same-day timestamps
        assert!(parsed.get("created_at").is_some(), "created_at should be kept");
        assert!(result.fields_removed > 0, "redundant timestamps should be removed");
    }

    #[test]
    fn test_non_json_passthrough() {
        let input = "not json at all";
        let config = ProjectionConfig::default();
        let result = project_json(input, &config).unwrap();
        assert_eq!(result.data, input);
        assert_eq!(result.fields_removed, 0);
    }

    #[test]
    fn test_preserves_important_fields() {
        let input = json!({
            "id": 42,
            "name": "Alice",
            "email": "alice@example.com",
            "role": "admin",
            "status": "active"
        });
        let config = ProjectionConfig::default();
        let result = project_json(&serde_json::to_string(&input).unwrap(), &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result.data).unwrap();
        assert_eq!(parsed["id"], 42);
        assert_eq!(parsed["name"], "Alice");
        assert_eq!(parsed["role"], "admin");
    }

    #[test]
    fn test_custom_strip_prefixes() {
        let input = json!({
            "name": "Alice",
            "tmp_cache": "data",
            "tmp_buffer": "more data"
        });
        let config = ProjectionConfig {
            strip_prefixes: vec!["tmp_".to_string()],
            ..Default::default()
        };
        let result = project_json(&serde_json::to_string(&input).unwrap(), &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result.data).unwrap();
        assert!(parsed.get("name").is_some());
        assert!(parsed.get("tmp_cache").is_none());
        assert!(parsed.get("tmp_buffer").is_none());
    }

    #[test]
    fn test_nested_projection() {
        let input = json!({
            "user": {
                "id": 1,
                "name": "Alice",
                "_internal_id": "xyz",
                "debug_flags": [1, 2, 3]
            }
        });
        let config = ProjectionConfig {
            strip_prefixes: vec!["_".to_string(), "debug".to_string()],
            ..Default::default()
        };
        let result = project_json(&serde_json::to_string(&input).unwrap(), &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&result.data).unwrap();
        assert!(parsed["user"].get("id").is_some());
        assert!(parsed["user"].get("_internal_id").is_none());
        assert!(parsed["user"].get("debug_flags").is_none());
    }

    use proptest::prelude::*;

    proptest! {
        /// Projection never produces invalid JSON from valid JSON input.
        #[test]
        fn prop_projection_produces_valid_json(
            key1 in "[a-z]{3,10}",
            key2 in "[a-z]{3,10}",
            val in "[a-z0-9 ]{1,50}",
        ) {
            let input = format!(r#"{{"{key1}":"{val}","{key2}":42}}"#);
            let config = ProjectionConfig::default();
            let result = project_json(&input, &config).unwrap();
            let parsed: std::result::Result<serde_json::Value, _> = serde_json::from_str(&result.data);
            prop_assert!(parsed.is_ok(), "projection output must be valid JSON");
        }

        /// Fields removed count is non-negative.
        #[test]
        fn prop_fields_removed_non_negative(
            val in "[a-z]{1,20}",
        ) {
            let input = format!(r#"{{"name":"{val}","_debug":"x","__v":1}}"#);
            let config = ProjectionConfig::default();
            let result = project_json(&input, &config).unwrap();
            // fields_removed is usize, always >= 0
            let _ = result.fields_removed;
        }
    }

#[test]
fn test_hint_names_the_omitted_fields() {
    let input = json!({
        "name": "Alice",
        "etag": "W/1",
        "__v": 3
    });
    let config = ProjectionConfig::default();
    let result = project_json(&serde_json::to_string(&input).unwrap(), &config).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&result.data).unwrap();

    assert!(parsed.get("__v").is_none());
    assert!(parsed.get("etag").is_none());
    assert_eq!(parsed["name"], "Alice");

    let hint = parsed["_sqz_omitted"].as_str().unwrap();
    assert!(hint.contains("__v"));
    assert!(hint.contains("etag"));
}

#[test]
fn test_hint_can_be_switched_off() {
    let input = json!({
        "name": "Alice",
        "etag": "W/1",
        "__v": 3
    });
    let config = ProjectionConfig {
        hint_omitted_fields: false,
        ..Default::default()
    };
    let result = project_json(&serde_json::to_string(&input).unwrap(), &config).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&result.data).unwrap();

    assert!(parsed.get("__v").is_none());
    assert!(parsed.get("etag").is_none());
    assert!(parsed.get("_sqz_omitted").is_none());
}
}
