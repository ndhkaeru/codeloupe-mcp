use anyhow::{Context, Result};
use serde_json::{Value, json};
use tree_sitter::Node;

use crate::tools::ast_support::{
    DEFAULT_AST_FILE_SIZE_LIMIT, LanguageKind, child_field_text, collect_symbol_candidates,
    declaration_name, node_text, node_text_prefix, normalized_string_literal, parse_supported_file,
    statement_preview, visit_tree,
};

/// Enough for the modifiers and annotations before a declaration's body.
const MAX_DECLARATION_HEAD_BYTES: usize = 64 * 1024;
/// Longer assignment targets and lines are not useful as an export's name or statement.
const MAX_TARGET_BYTES: usize = 1024;
/// The innermost namespaces shown in an export's name.
const MAX_NAMESPACE_SEGMENTS: usize = 8;
const MAX_CHAINED_ASSIGNMENTS: usize = 8;

pub fn schema() -> Value {
    json!({
        "name": "list_exports",
        "title": "List exports",
        "description": "List public declarations from supported Rust, JavaScript/TypeScript, Swift, Objective-C, Python, Go, Java, or C# files. Python uses the public-name convention; Go uses exported identifiers.",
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
        .context("Unsupported extension for list_exports")?;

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
            "list_exports does not support this language"
        ));
    }

    let mut exports = Vec::new();
    if matches!(
        parsed.language_kind,
        LanguageKind::Python | LanguageKind::Go | LanguageKind::Java | LanguageKind::CSharp
    ) {
        collect_public_symbols(
            parsed.tree.root_node(),
            parsed.language_kind,
            &parsed.source,
            &mut exports,
        );
    } else {
        // The namespaces around the current node, with their depth.
        let mut namespaces: Vec<(usize, &str)> = Vec::new();
        visit_tree(parsed.tree.root_node(), false, |node, depth| {
            while namespaces.last().is_some_and(|(outer, _)| *outer >= depth) {
                namespaces.pop();
            }
            // Only a statement of the program itself, which is the root, is an export.
            if depth == 1
                && parsed.language_kind == LanguageKind::JavaScript
                && node.kind() == "expression_statement"
            {
                collect_commonjs_export(node, &parsed.source, &mut exports);
            }
            collect_export(
                node,
                parsed.language_kind,
                &parsed.source,
                &namespaces,
                &mut exports,
            );
            if matches!(node.kind(), "internal_module" | "module")
                && let Some(name) = child_field_text(&node, "name", &parsed.source)
            {
                namespaces.push((depth, name));
            }
        });
    }

    let total_exports = exports.len();
    crate::tools::output_limit::retain_from_line(&mut exports, "line", args.get("start_line"));
    Ok(json!({
        "path": crate::common::normalize_display_path(&path),
        "language": parsed.language_name,
        "exports": exports,
        "export_defaults": if parsed.language_kind == LanguageKind::Rust {
            Some(json!({"kind": "pub_item"}))
        } else {
            None
        },
        "total_exports": total_exports
    }))
}

fn collect_public_symbols(
    root: Node<'_>,
    language_kind: LanguageKind,
    source: &[u8],
    exports: &mut Vec<Value>,
) {
    for candidate in collect_symbol_candidates(root, source) {
        let name = candidate.name.as_str();
        let statement = statement_preview(candidate.node, source);
        let declaration = node_text_prefix(candidate.node, source, MAX_DECLARATION_HEAD_BYTES);
        let is_public = match language_kind {
            LanguageKind::Python => {
                let parent = candidate.node.parent();
                let module_level = parent.is_some_and(|node| node.kind() == "module")
                    || parent.is_some_and(|node| {
                        node.kind() == "decorated_definition"
                            && node
                                .parent()
                                .is_some_and(|grandparent| grandparent.kind() == "module")
                    });
                module_level && !name.starts_with('_')
            }
            LanguageKind::Go => name.chars().next().is_some_and(char::is_uppercase),
            LanguageKind::Java | LanguageKind::CSharp => declaration
                .split(['{', ';'])
                .next()
                .unwrap_or("")
                .split_whitespace()
                .any(|word| word == "public"),
            _ => false,
        };
        if is_public {
            exports.push(json!({
                "line": candidate.node.start_position().row + 1,
                "kind": candidate.node.kind(),
                "name": name,
                "statement": statement,
            }));
        }
    }
}

fn collect_export(
    node: Node<'_>,
    language_kind: LanguageKind,
    source: &[u8],
    namespaces: &[(usize, &str)],
    exports: &mut Vec<Value>,
) {
    match language_kind {
        LanguageKind::Rust => collect_rust_export(node, source, exports),
        LanguageKind::JavaScript => collect_js_export(node, source, namespaces, exports),
        LanguageKind::Swift => collect_swift_export(node, source, exports),
        LanguageKind::ObjectiveC => collect_objc_export(node, source, exports),
        _ => {}
    }
}

fn collect_rust_export(node: Node<'_>, source: &[u8], exports: &mut Vec<Value>) {
    let interesting_kind = matches!(
        node.kind(),
        "function_item"
            | "struct_item"
            | "enum_item"
            | "trait_item"
            | "impl_item"
            | "mod_item"
            | "const_item"
            | "static_item"
            | "type_item"
            | "type_alias"
    );
    // Check the kind first: reading the text of every nested node is quadratic.
    if !interesting_kind && node.kind() != "use_declaration" {
        return;
    }
    if let Some(statement) = node_text(node, source) {
        let trimmed = statement.trim();

        if node.kind() == "use_declaration" && trimmed.starts_with("pub use ") {
            exports.push(json!({
                "line": node.start_position().row + 1,
                "kind": "reexport",
                "name": Value::Null,
                "source": trimmed
                    .trim_start_matches("pub use ")
                    .trim_end_matches(';')
                    .trim(),
                "statement": trimmed
            }));
            return;
        }

        if !trimmed.starts_with("pub ") && !trimmed.starts_with("pub(") {
            return;
        }

        if !interesting_kind {
            return;
        }

        exports.push(json!({
            "line": node.start_position().row + 1,
            "name": declaration_name(&node, source),
            "source": Value::Null,
            "statement": statement_preview(node, source)
        }));
    }
}

fn collect_js_export(
    node: Node<'_>,
    source: &[u8],
    namespaces: &[(usize, &str)],
    exports: &mut Vec<Value>,
) {
    if node.kind() != "export_statement" {
        return;
    }

    let mut cursor = node.walk();
    let parts = node
        .children(&mut cursor)
        .map(|child| child.kind())
        .collect::<Vec<_>>();
    let source_value = child_field_text(&node, "source", source).map(normalized_string_literal);
    let declaration = node
        .child_by_field_name("declaration")
        .or_else(|| node.child_by_field_name("value"));
    let kind = if parts.contains(&"default") {
        "default"
    } else if source_value.is_some() {
        "reexport"
    } else if parts.contains(&"export_clause") {
        "named"
    } else {
        "declaration"
    };
    // A clause such as `export { a, b as c }` can span lines, and a body is not needed.
    let statement = if declaration.is_some() {
        statement_preview(node, source)
    } else {
        node_text_prefix(node, source, MAX_DECLARATION_HEAD_BYTES).trim()
    };

    let names = declaration.map_or_else(Vec::new, |node| declared_js_names(node, source));
    let outer = namespaces
        .iter()
        .skip(namespaces.len().saturating_sub(MAX_NAMESPACE_SEGMENTS))
        .map(|(_, name)| format!("{name}."))
        .collect::<String>();
    let names = if names.is_empty() {
        vec![Value::Null]
    } else {
        names
            .into_iter()
            .map(|name| json!(format!("{outer}{name}")))
            .collect()
    };
    for name in names {
        exports.push(json!({
            "line": node.start_position().row + 1,
            "kind": kind,
            "name": name,
            "source": source_value,
            "statement": statement
        }));
    }
}

/// The names that a JavaScript or TypeScript declaration introduces.
fn declared_js_names<'a>(declaration: Node<'a>, source: &'a [u8]) -> Vec<&'a str> {
    let mut names = Vec::new();
    let mut pending = vec![declaration];
    while let Some(node) = pending.pop() {
        let mut cursor = node.walk();
        match node.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                names.extend(node_text(node, source));
            }
            // `export declare function name(): void`, and `const a = 1, b = 2`.
            "ambient_declaration" | "lexical_declaration" | "variable_declaration" => {
                let children = node.named_children(&mut cursor).collect::<Vec<_>>();
                pending.extend(children.into_iter().rev());
            }
            // The name can be a pattern, as in `const { a, b: [c] } = value`.
            "variable_declarator" => pending.extend(node.child_by_field_name("name")),
            "object_pattern" | "array_pattern" | "rest_pattern" => {
                let children = node.named_children(&mut cursor).collect::<Vec<_>>();
                pending.extend(children.into_iter().rev());
            }
            "pair_pattern" => pending.extend(node.child_by_field_name("value")),
            "assignment_pattern" | "object_assignment_pattern" => {
                pending.extend(node.child_by_field_name("left"));
            }
            _ if node == declaration || declaration.kind() == "ambient_declaration" => {
                names.extend(child_field_text(&node, "name", source));
            }
            _ => {}
        }
    }
    // `export default value` exports the value, not a name.
    if declaration.kind() == "identifier" {
        names.clear();
    }
    names
}

/// `module.exports = value`, `module.exports.name = value`, and `exports.name = value`.
fn collect_commonjs_export(statement: Node<'_>, source: &[u8], exports: &mut Vec<Value>) {
    let mut value = statement.named_child(0);
    // Several targets can share a value: `exports = module.exports = value`.
    for _ in 0..MAX_CHAINED_ASSIGNMENTS {
        let Some(assignment) = value.filter(|node| node.kind() == "assignment_expression") else {
            return;
        };
        value = assignment.child_by_field_name("right");
        let Some(target) = assignment
            .child_by_field_name("left")
            .filter(|left| left.kind() == "member_expression")
        else {
            continue;
        };
        let target = node_text_prefix(target, source, MAX_TARGET_BYTES);
        let names = if target == "module.exports" {
            match value.filter(|value| value.kind() == "object") {
                Some(object) => exported_properties(object, source),
                None => vec![None],
            }
        } else {
            match target
                .strip_prefix("module.exports.")
                .or_else(|| target.strip_prefix("exports."))
            {
                Some(name) if !name.contains('.') => vec![Some(name)],
                _ => continue,
            }
        };
        for name in names {
            exports.push(json!({
                "line": statement.start_position().row + 1,
                "kind": "commonjs",
                "name": name,
                "source": Value::Null,
                "statement": statement_preview(statement, source)
            }));
        }
    }
}

fn exported_properties<'a>(object: Node<'a>, source: &'a [u8]) -> Vec<Option<&'a str>> {
    let mut cursor = object.walk();
    let names = object
        .named_children(&mut cursor)
        .filter_map(|property| match property.kind() {
            "shorthand_property_identifier" => node_text(property, source),
            "pair" => child_field_text(&property, "key", source),
            "method_definition" => child_field_text(&property, "name", source),
            _ => None,
        })
        .map(Some)
        .collect::<Vec<_>>();
    if names.is_empty() { vec![None] } else { names }
}

fn collect_swift_export(node: Node<'_>, source: &[u8], exports: &mut Vec<Value>) {
    let interesting_kind = matches!(
        node.kind(),
        "class_declaration"
            | "protocol_declaration"
            | "function_declaration"
            | "property_declaration"
            | "typealias_declaration"
            | "init_declaration"
    );
    if !interesting_kind {
        return;
    }

    // Attributes such as `@available(iOS 13, *)` can stand on lines of their own.
    let mut cursor = node.walk();
    let Some(modifiers) = node
        .children(&mut cursor)
        .find(|child| child.kind() == "modifiers")
        .map(|modifiers| node_text_prefix(modifiers, source, MAX_DECLARATION_HEAD_BYTES))
    else {
        return;
    };
    let visibility = if has_swift_visibility(modifiers, "open") {
        "open"
    } else if has_swift_visibility(modifiers, "public") {
        "public"
    } else {
        return;
    };
    let statement = node_text_prefix(node, source, MAX_DECLARATION_HEAD_BYTES)
        .lines()
        .find(|line| has_swift_visibility(line, visibility))
        .filter(|line| line.len() <= MAX_TARGET_BYTES)
        .unwrap_or_else(|| statement_preview(node, source))
        .trim();

    exports.push(json!({
        "line": node.start_position().row + 1,
        "kind": swift_export_kind(node.kind(), visibility),
        "name": declaration_name(&node, source),
        "source": Value::Null,
        "statement": statement
    }));
}

fn has_swift_visibility(first_line: &str, visibility: &str) -> bool {
    first_line.split_whitespace().any(|token| {
        token == visibility
            || token
                .strip_prefix(visibility)
                .is_some_and(|suffix| suffix.starts_with('('))
    })
}

fn swift_export_kind(node_kind: &str, visibility: &str) -> String {
    let item = match node_kind {
        "class_declaration" => "class",
        "protocol_declaration" => "protocol",
        "function_declaration" => "function",
        "property_declaration" => "property",
        "typealias_declaration" => "typealias",
        "init_declaration" => "init",
        other => other,
    };
    format!("{visibility}_{item}")
}

fn collect_objc_export(node: Node<'_>, source: &[u8], exports: &mut Vec<Value>) {
    let kind = match node.kind() {
        "class_interface" => "interface",
        "protocol_declaration" => "protocol",
        "category_interface" => "category",
        _ => return,
    };

    exports.push(json!({
        "line": node.start_position().row + 1,
        "kind": kind,
        "name": declaration_name(&node, source),
        "source": Value::Null,
        "statement": statement_preview(node, source)
    }));
}
