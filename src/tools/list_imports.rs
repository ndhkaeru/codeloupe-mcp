use anyhow::{Context, Result};
use serde_json::{Value, json};
use tree_sitter::Node;

use crate::tools::ast_support::{
    DEFAULT_AST_FILE_SIZE_LIMIT, LanguageKind, child_field_text, node_text,
    normalized_string_literal, parse_supported_file, visit_tree,
};

pub fn schema() -> Value {
    json!({
        "name": "list_imports",
        "title": "List imports",
        "description": "List imports from one supported Rust, JavaScript/TypeScript, Swift, Objective-C, Python, Go, Java, or C# file.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "start_line": { "type": "integer", "minimum": 1, "description": "Return only entries at or after this line. Use next_start_line to continue a limited result." }
            },
            "required": ["path"]
        }
    })
}

pub async fn execute(args: &Value) -> Result<Value> {
    let path_str = args
        .get("path")
        .and_then(|v| v.as_str())
        .context("Missing path")?;
    let path = crate::common::resolve_tool_path(path_str);

    if !path.is_file() {
        return Err(anyhow::anyhow!(
            "File does not exist or is not a file: {path_str}"
        ));
    }

    let parsed = parse_supported_file(&path, DEFAULT_AST_FILE_SIZE_LIMIT, None)?
        .context("Unsupported extension for list_imports")?;

    if !matches!(
        parsed.language_kind,
        LanguageKind::Rust
            | LanguageKind::JavaScript
            | LanguageKind::Swift
            | LanguageKind::ObjectiveC
            | LanguageKind::Python
            | LanguageKind::Go
            | LanguageKind::Java
            | LanguageKind::CSharp
    ) {
        return Err(anyhow::anyhow!(
            "list_imports does not support this language"
        ));
    }

    let mut imports = Vec::new();
    visit_tree(parsed.tree.root_node(), false, |node, _| {
        collect_import(node, parsed.language_kind, &parsed.source, &mut imports);
    });

    let total_imports = imports.len();
    crate::tools::output_limit::retain_from_line(&mut imports, "line", args.get("start_line"));
    Ok(json!({
        "path": crate::common::normalize_display_path(&path),
        "language": parsed.language_name,
        "imports": imports,
        "total_imports": total_imports
    }))
}

fn collect_import(
    node: Node<'_>,
    language_kind: LanguageKind,
    source: &[u8],
    imports: &mut Vec<Value>,
) {
    match language_kind {
        LanguageKind::Rust if node.kind() == "use_declaration" => {
            if let Some(statement) = node_text(node, source) {
                let trimmed = statement.trim();
                let is_public = trimmed.starts_with("pub use ");
                let clause = trimmed
                    .trim_start_matches("pub ")
                    .trim_start_matches("use ")
                    .trim_end_matches(';')
                    .trim()
                    .to_string();

                // `clause` and `statement` would only repeat `source` here.
                imports.push(json!({
                    "line": node.start_position().row + 1,
                    "kind": if is_public { "pub_use" } else { "use" },
                    "source": clause
                }));
            }
        }
        LanguageKind::JavaScript if node.kind() == "import_statement" => {
            if let Some(statement) = node_text(node, source) {
                let trimmed = statement.trim();
                let source_value = child_field_text(&node, "source", source)
                    .map(normalized_string_literal)
                    .unwrap_or_default();
                let clause = parse_js_import_clause(trimmed);
                let kind = if trimmed.starts_with("import type ") {
                    "type_import"
                } else if clause.is_empty() {
                    "side_effect"
                } else {
                    "import"
                };

                imports.push(json!({
                    "line": node.start_position().row + 1,
                    "kind": kind,
                    "source": source_value,
                    "clause": clause,
                    "statement": trimmed
                }));
            }
        }
        LanguageKind::Swift if node.kind() == "import_declaration" => {
            if let Some(statement) = node_text(node, source) {
                let trimmed = statement.trim();
                let clause = trimmed.trim_start_matches("import ").trim().to_string();
                imports.push(json!({
                    "line": node.start_position().row + 1,
                    "kind": "import",
                    "source": clause
                }));
            }
        }
        LanguageKind::ObjectiveC if node.kind() == "preproc_include" => {
            if let Some(statement) = node_text(node, source) {
                let trimmed = statement.trim();
                let is_import = trimmed.starts_with("#import");
                let directive = if is_import { "#import" } else { "#include" };
                let path_value = trimmed
                    .trim_start_matches(directive)
                    .trim()
                    .trim_matches(|c| c == '"' || c == '<' || c == '>')
                    .to_string();
                // `statement` stays: it tells `<system>` from `"local"` includes.
                imports.push(json!({
                    "line": node.start_position().row + 1,
                    "kind": if is_import { "import" } else { "include" },
                    "source": path_value,
                    "statement": trimmed
                }));
            }
        }
        LanguageKind::Python
            if matches!(node.kind(), "import_statement" | "import_from_statement") =>
        {
            if let Some(statement) = node_text(node, source) {
                imports.push(json!({
                    "line": node.start_position().row + 1,
                    "kind": if node.kind() == "import_from_statement" { "from" } else { "import" },
                    "source": statement.trim(),
                }));
            }
        }
        LanguageKind::Go if node.kind() == "import_spec" => {
            if let Some(statement) = node_text(node, source) {
                let source_value = child_field_text(&node, "path", source)
                    .map(normalized_string_literal)
                    .unwrap_or_else(|| statement.trim().trim_matches('"').to_string());
                imports.push(json!({
                    "line": node.start_position().row + 1,
                    "kind": "import",
                    "source": source_value,
                }));
            }
        }
        LanguageKind::Java if node.kind() == "import_declaration" => {
            if let Some(statement) = node_text(node, source) {
                imports.push(json!({
                    "line": node.start_position().row + 1,
                    "kind": "import",
                    "source": statement.trim().trim_start_matches("import ").trim_end_matches(';'),
                }));
            }
        }
        LanguageKind::CSharp if node.kind() == "using_directive" => {
            if let Some(statement) = node_text(node, source) {
                imports.push(json!({
                    "line": node.start_position().row + 1,
                    "kind": "using",
                    "source": statement.trim().trim_start_matches("using ").trim_end_matches(';'),
                }));
            }
        }
        _ => {}
    }
}

fn parse_js_import_clause(statement: &str) -> String {
    let trimmed = statement.trim_end_matches(';').trim();
    if !trimmed.starts_with("import ") {
        return String::new();
    }

    if let Some(index) = trimmed.rfind(" from ") {
        trimmed["import ".len()..index].trim().to_string()
    } else {
        String::new()
    }
}
