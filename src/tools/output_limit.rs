//! Keeps single responses small enough for an agent's context window.

use serde_json::{Map, Value, json};

use crate::limits::{MAX_OUTPUT_BYTES, MAX_RESPONSE_BYTES};

const LONG_LINE_HINT: &str = "The first line exceeds the output limit. Call read_file_range with this start_line and continue with the next_start_byte it returns.";

/// Shortens oversized results and says how to get the rest.
pub(crate) fn limit_output(tool_name: &str, data: &mut Value) {
    let Some(object) = data.as_object_mut() else {
        return;
    };
    match tool_name {
        "get_symbols" => limit_items(object, "symbols", "start_line"),
        "list_exports" => limit_items(object, "exports", "line"),
        "list_imports" => limit_items(object, "imports", "line"),
        "get_call_graph" => limit_items(object, "outbound_calls", ""),
        "read_symbol_body" => {
            let Some(results) = object.get_mut("results").and_then(Value::as_array_mut) else {
                limit_symbol_body(object, MAX_OUTPUT_BYTES);
                return;
            };
            // Each body can use what the ones before it have left of their shares.
            let mut remaining = MAX_OUTPUT_BYTES;
            let mut shortened = false;
            let count = results.len();
            for (index, result) in results.iter_mut().enumerate() {
                let Some(result) = result.as_object_mut() else {
                    continue;
                };
                shortened |= limit_symbol_body(result, remaining / (count - index));
                let used = result.get("content").and_then(Value::as_str);
                remaining = remaining.saturating_sub(used.map_or(0, str::len));
            }
            if shortened {
                object.insert("complete".into(), json!(false));
            }
        }
        "peek_archive" => {
            limit_text(object, "content", MAX_OUTPUT_BYTES);
        }
        "compare_symbols" => {
            limit_text(object, "unified_diff", MAX_OUTPUT_BYTES);
        }
        _ => {}
    }
}

/// Shortens the body of one symbol and returns whether that was necessary.
fn limit_symbol_body(object: &mut Map<String, Value>, max_bytes: usize) -> bool {
    let first_line = object.get("start_line").and_then(Value::as_u64);
    let Some(kept_lines) = limit_text(object, "content", max_bytes) else {
        return false;
    };
    if let Some(first_line) = first_line {
        if kept_lines > 0 {
            // `read_file_range` continues at this line of the same file.
            object.insert("next_start_line".into(), json!(first_line + kept_lines));
        } else {
            // The same line again would return the same text.
            object.insert("retry_hint".into(), json!(LONG_LINE_HINT));
        }
    }
    true
}

/// Drops the items that do not fit. `line_field` names the line number of each item, from
/// which the caller can continue.
fn limit_items(object: &mut Map<String, Value>, field: &str, line_field: &str) {
    let Some(items) = object.get_mut(field).and_then(Value::as_array_mut) else {
        return;
    };
    let mut kept = items_that_fit(items, MAX_OUTPUT_BYTES);
    if kept == items.len() {
        return;
    }
    let line = |item: &Value| item.get(line_field).and_then(Value::as_u64);
    let next_line = line(&items[kept]);
    // Continue at the start of a line, unless the first line alone is too long. Repeating
    // that line would never make progress.
    let on_next_line = |item: &Value| next_line.is_some() && line(item) == next_line;
    let can_continue = next_line.is_some() && items.first().is_some_and(|item| !on_next_line(item));
    while can_continue && kept > 0 && on_next_line(&items[kept - 1]) {
        kept -= 1;
    }
    items.truncate(kept);
    object.insert("total_returned".into(), json!(kept));
    object.insert("complete".into(), json!(false));
    object.insert("limit_reached".into(), json!(true));
    object.insert("limit_reason".into(), json!("max_output_bytes"));
    if can_continue {
        object.insert("next_start_line".into(), json!(next_line));
    }
}

/// Keeps the items whose line number is at least `start_line`, if the caller gave one.
pub(crate) fn retain_from_line(
    items: &mut Vec<Value>,
    line_field: &str,
    start_line: Option<&Value>,
) {
    if let Some(start_line) = start_line.and_then(Value::as_u64) {
        items.retain(|item| {
            item.get(line_field)
                .and_then(Value::as_u64)
                .is_some_and(|line| line >= start_line)
        });
    }
}

/// Returns how many items at the start serialize to at most `max_bytes`.
pub(crate) fn items_that_fit<T: serde::Serialize>(items: &[T], max_bytes: usize) -> usize {
    let mut used = 0usize;
    items
        .iter()
        .take_while(|item| {
            used += serde_json::to_vec(item).map_or(0, |bytes| bytes.len() + 1);
            used <= max_bytes
        })
        .count()
}

/// Cuts a text at the last line break that fits and returns the number of whole lines
/// kept, or nothing if the text was short enough.
fn limit_text(object: &mut Map<String, Value>, field: &str, max_bytes: usize) -> Option<u64> {
    let text = object.get(field)?.as_str()?;
    if text.len() <= max_bytes {
        return None;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if let Some(line_break) = text[..end].rfind('\n') {
        end = line_break + 1;
    }
    let kept = text[..end].to_string();
    let omitted = text.len() - end;
    let lines = kept.matches('\n').count() as u64;
    object.insert(field.into(), Value::String(kept));
    object.insert("truncated".into(), json!(true));
    object.insert("omitted_bytes".into(), json!(omitted));
    Some(lines)
}

/// Returns the error that replaces a response which is still too large.
pub(crate) fn oversized_response_error(output_bytes: usize) -> Option<Value> {
    (output_bytes > MAX_RESPONSE_BYTES).then(|| {
        json!({
            "error": {
                "code": "output_too_large",
                "message": "The result is too large to return. Narrow the paths or range, or lower the result and context limits."
            },
            "output_bytes": output_bytes,
            "limit_bytes": MAX_RESPONSE_BYTES
        })
    })
}

/// Puts text from a repository on one line of a plain-text report, where a line break or
/// terminal control character could imitate report fields.
pub(crate) fn single_line(text: &str) -> String {
    text.chars()
        .map(|ch| match ch {
            '\t' => '\t',
            '\u{2028}' | '\u{2029}' => ' ',
            ch if ch.is_control() => ' ',
            ch => ch,
        })
        .collect()
}

/// Puts a file name between the backticks of a Markdown code span.
pub(crate) fn code_span(name: Option<&Value>) -> String {
    let name = single_line(name.and_then(Value::as_str).unwrap_or_default());
    format!("`{}`", name.replace('`', "\\`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_cannot_leave_their_code_span() {
        let name = json!("a`b\n- `fake`: 1\u{1b}[2J");
        assert_eq!(code_span(Some(&name)), "`a\\`b - \\`fake\\`: 1 [2J`");
        assert_eq!(code_span(None), "``");
    }

    fn symbols(lines: impl Iterator<Item = u64>) -> Value {
        let signature = "x".repeat(1000);
        let items = lines
            .map(|line| json!({"start_line": line, "signature": signature}))
            .collect::<Vec<_>>();
        json!({"symbols": items})
    }

    #[test]
    fn oversized_lists_continue_at_a_new_line() {
        // Two symbols share each line, so the limit can fall between them.
        let mut data = symbols((0..2000).map(|index| index / 2 + 1));
        limit_output("get_symbols", &mut data);
        let kept = data["symbols"].as_array().unwrap();
        let next = data["next_start_line"].as_u64().unwrap();
        assert_eq!(data["limit_reason"], "max_output_bytes");
        assert_eq!(data["complete"], false);
        assert_eq!(kept.len() % 2, 0);
        assert_eq!(kept.last().unwrap()["start_line"], next - 1);
        assert!(data.to_string().len() <= MAX_OUTPUT_BYTES + 1024);

        let mut small = symbols(1..=3);
        let before = small.clone();
        limit_output("get_symbols", &mut small);
        assert_eq!(small, before);
    }

    #[test]
    fn one_overlong_line_offers_no_endless_continuation() {
        let mut data = symbols((0..2000).map(|_| 1));
        limit_output("get_symbols", &mut data);
        assert_eq!(data["complete"], false);
        assert!(data.get("next_start_line").is_none());
    }

    #[test]
    fn symbol_bodies_are_cut_between_lines() {
        let line = "é".repeat(50) + "\n";
        let mut data = json!({"start_line": 11, "content": line.repeat(5000)});
        limit_output("read_symbol_body", &mut data);
        let content = data["content"].as_str().unwrap();
        assert!(content.len() <= MAX_OUTPUT_BYTES && content.ends_with('\n'));
        let lines = content.lines().count() as u64;
        assert_eq!(data["next_start_line"], 11 + lines);
        assert_eq!(data["truncated"], true);

        let mut data = json!({"start_line": 11, "content": "x".repeat(300_000)});
        limit_output("read_symbol_body", &mut data);
        assert_eq!(data["truncated"], true);
        assert!(data.get("next_start_line").is_none());
        assert!(data["retry_hint"].is_string());
    }
}
