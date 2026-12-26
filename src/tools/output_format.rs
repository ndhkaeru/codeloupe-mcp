use anyhow::Result;
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputFormat {
    Json,
    Markdown,
    Compact,
}

pub(crate) fn parse_output_format(
    value: Option<&Value>,
    compact_supported: bool,
) -> Result<OutputFormat> {
    match value.and_then(Value::as_str).unwrap_or("json") {
        "json" => Ok(OutputFormat::Json),
        "markdown" => Ok(OutputFormat::Markdown),
        "compact" if compact_supported => Ok(OutputFormat::Compact),
        other => Err(anyhow::anyhow!("Unsupported output_format: {}", other)),
    }
}

/// Parses the format of tools that offer `json` and `compact` but no Markdown.
pub(crate) fn parse_compact_format(value: Option<&Value>) -> Result<OutputFormat> {
    match parse_output_format(value, true)? {
        OutputFormat::Markdown => Err(anyhow::anyhow!("Unsupported output_format: markdown")),
        format => Ok(format),
    }
}

pub(crate) fn read_format_schema() -> Value {
    json!({ "type": "string", "enum": ["json", "compact"], "description": "compact returns contents as plain text after one line of metadata. Defaults to json." })
}

pub(crate) fn is_compact_read(tool_name: &str, arguments: &Value) -> bool {
    matches!(
        tool_name,
        "read_file_range" | "read_snippets" | "read_symbol_body"
    ) && arguments.get("output_format").and_then(Value::as_str) == Some("compact")
}

/// Fields that can be derived from others, or that matter only to a program.
const COUNTERS: &[&str] = &[
    "batch_limits",
    "completed_requests",
    "continuation",
    "continuations",
    "request_index",
    "result_defaults",
    "returned_lines",
    "size_bytes",
    "total_requests",
];

/// Renders the result of a read tool as text. Each item starts with a line `=== {metadata}`,
/// followed by its contents without escapes. Contents that contain such a line themselves
/// make the mark longer, so that they cannot imitate another item.
pub(crate) fn render_compact_read(mut data: Value) -> String {
    let mut items = match data.get_mut("results").map(Value::take) {
        Some(Value::Array(results)) => results,
        _ => Vec::new(),
    };
    items.insert(0, data);

    let mut file = None;
    let sections = items
        .into_iter()
        .map(|mut item| {
            let Some(object) = item.as_object_mut() else {
                return (item.to_string(), None);
            };
            object.remove("results");
            object.retain(|field, value| {
                !COUNTERS.contains(&field.as_str())
                    && !(field.ends_with("_requests") && *value == 0)
                    && !(field == "truncated_results" && *value == 0)
            });
            let content = match object.remove("content") {
                Some(Value::String(content)) => Some(content),
                Some(other) => {
                    object.insert("content".into(), other);
                    None
                }
                None => None,
            };
            // The hash and length of a file appear with its first range only.
            let current = (object.get("path").cloned(), object.get("sha256").cloned());
            if current.1.is_some() {
                if file.as_ref() == Some(&current) {
                    object.remove("sha256");
                    object.remove("total_lines");
                }
                file = Some(current);
            }
            (super::output_limit::single_line(&item.to_string()), content)
        })
        .collect::<Vec<_>>();

    let used_marks = sections
        .iter()
        .filter_map(|(_, content)| content.as_deref())
        .flat_map(|content| content.split(['\n', '\r', '\u{2028}', '\u{2029}']))
        .filter_map(|line| {
            let mark = line.bytes().take_while(|byte| *byte == b'=').count();
            line[mark..].starts_with(" {").then_some(mark)
        })
        .collect::<HashSet<_>>();
    let mark = (3..).find(|length| !used_marks.contains(length));
    let mark = "=".repeat(mark.unwrap_or(3));

    let mut text = String::new();
    for (metadata, content) in sections {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&format!("{mark} {metadata}"));
        if let Some(content) = content {
            text.push('\n');
            text.push_str(&content);
        }
    }
    text
}
