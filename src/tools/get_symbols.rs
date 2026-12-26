use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::tools::ast_support::{
    DEFAULT_AST_FILE_SIZE_LIMIT, collect_symbols, parse_supported_file,
};
use crate::tools::output_format::{OutputFormat, parse_compact_format};
use crate::tools::output_limit::{limit_output, retain_from_line, single_line};

pub fn schema() -> Value {
    json!({
        "name": "get_symbols",
        "title": "List symbols",
        "description": "Extract the symbols of one source file using Tree-sitter. Use after locating a file to choose exact symbols for read_symbol_body or call graph inspection.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "start_line": { "type": "integer", "minimum": 1, "description": "Return only symbols that start at or after this line. Use next_start_line to continue a limited result." },
                "output_format": { "type": "string", "enum": ["json", "compact"], "description": "compact returns one line per symbol. Defaults to json." }
            },
            "required": ["path"]
        }
    })
}

pub async fn execute(args: &Value) -> Result<Value> {
    let path_str = args
        .get("path")
        .and_then(|v| v.as_str())
        .context("Missing/empty path")?;
    let output_format = parse_compact_format(args.get("output_format"))?;
    let path = crate::common::resolve_tool_path(path_str);

    if !path.exists() || !path.is_file() {
        return Err(anyhow::anyhow!(
            "File does not exist or is not a file: {}",
            path_str
        ));
    }

    let parsed = parse_supported_file(&path, DEFAULT_AST_FILE_SIZE_LIMIT, None)?
        .ok_or_else(|| anyhow::anyhow!("Unsupported extension for get_symbols"))?;
    let mut symbols = collect_symbols(parsed.tree.root_node(), &parsed.source);
    let total_symbols = symbols.len();
    retain_from_line(&mut symbols, "start_line", args.get("start_line"));

    let mut response = json!({
        "path": crate::common::normalize_display_path(&path),
        "language": parsed.language_name,
        "total_symbols": total_symbols,
        "symbols": symbols
    });
    if output_format == OutputFormat::Compact {
        limit_output("get_symbols", &mut response);
        return Ok(json!({ "__mcp_raw_text": render_compact(&response) }));
    }
    Ok(response)
}

/// Renders `start-end name: signature`. The name is left out for top-level symbols, whose
/// signature already contains it.
fn render_compact(response: &Value) -> String {
    let text = |value: &Value, key: &str| single_line(value[key].as_str().unwrap_or_default());
    let mut lines = vec![
        format!("path: {}", text(response, "path")),
        format!("total_symbols: {}", response["total_symbols"]),
    ];
    for field in ["complete", "limit_reason", "next_start_line"] {
        if let Some(value) = response.get(field) {
            lines.push(format!(
                "{field}: {}",
                single_line(value.as_str().unwrap_or(&value.to_string()))
            ));
        }
    }
    for symbol in response["symbols"].as_array().into_iter().flatten() {
        let range = format!("{}-{}", symbol["start_line"], symbol["end_line"]);
        let signature = text(symbol, "signature");
        lines.push(
            if symbol["parent"].is_string() || signature.trim().is_empty() {
                format!(
                    "{range} {}: {}",
                    text(symbol, "qualified_name"),
                    signature.trim()
                )
            } else {
                format!("{range} {}", signature.trim())
            },
        );
    }
    lines.join("\n")
}
