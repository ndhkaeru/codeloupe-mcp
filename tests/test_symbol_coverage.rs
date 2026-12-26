//! `find_definition` and `find_references` must not report an empty result as complete when
//! the name is declared or used in a supported language.

use codeloupe_mcp::tools;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use tempfile::tempdir;

async fn call(name: &str, arguments: Value) -> Value {
    let response = tools::call_tool(json!({"name": name, "arguments": arguments}))
        .await
        .unwrap();
    serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap()
}

/// File name, source, symbols with the line that declares them, and names that are only
/// local or are not declared.
type Source = (
    &'static str,
    &'static str,
    &'static [(&'static str, u64)],
    &'static [&'static str],
);

const SOURCES: &[Source] = &[
    (
        "a.ts",
        "type Alias = string;
abstract class Base { abstract run(): void; count = 1; }
declare function decl(a: number): void;
function* gen() { const inside = 1; }
namespace Ns { export const nested = 1; }
enum Color { Red, Green = 2 }
interface Shape { area: number; draw(): void }
export const limit = 1, other = 2;
const arrow = () => { let hidden = 1; };
",
        &[
            ("Alias", 1),
            ("Base", 2),
            ("Base.run", 2),
            ("count", 2),
            ("decl", 3),
            ("gen", 4),
            ("Ns", 5),
            ("nested", 5),
            ("Color", 6),
            ("Color.Red", 6),
            ("Green", 6),
            ("area", 7),
            ("Shape.draw", 7),
            ("limit", 8),
            ("other", 8),
            ("arrow", 9),
        ],
        &["inside", "hidden", "a"],
    ),
    (
        "b.go",
        "package p
const Single = 1
const (
\tFirst, Second = 1, 2
)
var Global int
type Al = int
type S struct { Field int }
type I interface { Method() }
func f() { var local int; _ = local }
",
        &[
            ("Single", 2),
            ("First", 4),
            ("Second", 4),
            ("Global", 6),
            ("Al", 7),
            ("S.Field", 8),
            ("I.Method", 9),
            ("f", 10),
        ],
        &["local"],
    ),
    (
        "c.c",
        "#define MAX_SIZE 1
#define SQUARE(x) x
typedef struct { int inner; } Named;
typedef int (*Callback)(int);
int prototype(int argument);
int global = 1, *second;
enum Kind { KIND_A, KIND_B };
int run(void) { int local = 1; return local; }
",
        &[
            ("MAX_SIZE", 1),
            ("SQUARE", 2),
            ("Named", 3),
            ("inner", 3),
            ("Callback", 4),
            ("prototype", 5),
            ("global", 6),
            ("second", 6),
            ("KIND_B", 7),
            ("run", 8),
        ],
        &["local", "argument"],
    ),
    (
        "d.cpp",
        "using Al = int;
struct Point { int length() const; int x; int& ref(); };
",
        &[("Al", 1), ("Point.length", 2), ("x", 2), ("Point.ref", 2)],
        &[],
    ),
    (
        "e.rs",
        "macro_rules! shout { () => {} }
union Bits { a: u8 }
enum Level { Low, High(u8) }
trait Speak { fn say(&self); type Word; }
struct Holder { inside: u8 }
extern \"C\" { fn foreign(); }
fn body() { let local = 1; }
",
        &[
            ("shout", 1),
            ("Bits", 2),
            ("Level.High", 3),
            ("Speak.say", 4),
            ("Word", 4),
            ("Holder.inside", 5),
            ("foreign", 6),
        ],
        &["local"],
    ),
    (
        "F.java",
        "class F {
  static final int LIMIT = 1, OTHER = 2;
  enum Mode { FAST, SLOW }
  void run() { int local = 1; }
}
",
        &[("LIMIT", 2), ("F.OTHER", 2), ("Mode.SLOW", 3), ("run", 4)],
        &["local"],
    ),
    (
        "g.cs",
        "class G {
  const int Limit = 1; int field;
  enum Mode { Fast }
  int Prop { get { var local = 1; return local; } }
}
",
        &[("Limit", 2), ("G.field", 2), ("Fast", 3), ("Prop", 4)],
        &["local"],
    ),
    (
        "h.py",
        "CONSTANT = 1
CONSTANT = 2
left, right = 1, 2
class H:
    attribute = 1
    def run(self):
        local = 1
",
        &[
            ("CONSTANT", 1),
            ("right", 3),
            ("H.attribute", 5),
            ("run", 6),
        ],
        &["local"],
    ),
    (
        "i.swift",
        "typealias Al = Int
enum Mode { case fast, slow }
",
        &[("Al", 1), ("fast", 2), ("slow", 2)],
        &["Int"],
    ),
    (
        "j.php",
        "<?php const TOP = 1;
class J { const INNER = 1; public $prop = 1; }
enum Suit { case Hearts; }
",
        &[("TOP", 1), ("INNER", 2), ("Hearts", 3)],
        &[],
    ),
    (
        "k.rb",
        "LIMIT = 1\nclass K\n  def ok?; end\nend\n",
        &[("LIMIT", 1), ("ok?", 3)],
        &[],
    ),
];

#[tokio::test]
async fn declarations_are_found_and_local_variables_are_not() {
    let directory = tempdir().unwrap();
    for (name, source, declared, absent) in SOURCES {
        let path = directory.path().join(name);
        fs::write(&path, source).unwrap();
        for (symbol, line) in *declared {
            let result = call(
                "find_definition",
                json!({"symbol": symbol, "paths": [path]}),
            )
            .await;
            let lines = result["definitions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|definition| definition["line"].as_u64().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(lines, [*line], "{name} {symbol}: {result:#}");
            let body = call(
                "read_symbol_body",
                json!({"symbol": symbol, "paths": [path]}),
            )
            .await;
            let simple = symbol.rsplit('.').next().unwrap();
            assert!(
                body["content"]
                    .as_str()
                    .is_some_and(|content| content.contains(simple)),
                "{name} {symbol}: {body:#}"
            );
        }
        for symbol in *absent {
            let result = call(
                "find_definition",
                json!({"symbol": symbol, "paths": [path]}),
            )
            .await;
            assert_eq!(result["total_returned"], 0, "{name} {symbol}: {result:#}");
        }
    }
}

async fn outline(path: &Path) -> Vec<String> {
    let result = call("get_symbols", json!({"path": path})).await;
    result["symbols"]
        .as_array()
        .unwrap()
        .iter()
        .map(|symbol| symbol["qualified_name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn the_outline_lists_declarations_without_details() {
    let directory = tempdir().unwrap();
    for (name, expected) in [
        (
            "a.ts",
            &[
                "Alias",
                "Base",
                "Base.run",
                "decl",
                "gen",
                "Ns",
                "Color",
                "Shape",
                "Shape.draw",
                "arrow",
            ][..],
        ),
        (
            "b.go",
            &[
                "Single", "First", "Second", "Global", "Al", "S", "I", "I.Method", "f",
            ],
        ),
        ("c.c", &["Named", "Callback", "prototype", "Kind", "run"]),
    ] {
        let source = SOURCES.iter().find(|(file, ..)| *file == name).unwrap().1;
        let path = directory.path().join(name);
        fs::write(&path, source).unwrap();
        assert_eq!(outline(&path).await, expected, "{name}");
    }
}

#[tokio::test]
async fn a_typedef_does_not_qualify_the_type_inside() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("a.h");
    fs::write(
        &path,
        "typedef struct node_s { int value; } node_t;\nstruct node_s *head;\n",
    )
    .unwrap();
    assert_eq!(outline(&path).await, ["node_t", "node_s", "node_s"]);
    let result = call(
        "find_definition",
        json!({"symbol": "node_s.value", "paths": [path]}),
    )
    .await;
    assert_eq!(result["total_returned"], 1, "{result:#}");
}

#[tokio::test]
async fn a_prototype_or_field_does_not_make_a_function_ambiguous() {
    let directory = tempdir().unwrap();
    let write = |name: &str, text: &str| fs::write(directory.path().join(name), text).unwrap();
    write("api.h", "int start(void);\n");
    write("api.c", "int start(void) { return 1; }\n");
    write("other.c", "struct Options { int start; };\n");
    let arguments = json!({"symbol": "start", "paths": [directory.path()]});
    let body = call("read_symbol_body", arguments.clone()).await;
    assert_eq!(body["content"], "int start(void) { return 1; }", "{body:#}");
    let definitions = call("find_definition", arguments).await;
    let kinds = definitions["definitions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|definition| definition["kind"].as_str().unwrap())
        .collect::<Vec<_>>();
    // Fields come last.
    assert_eq!(
        kinds,
        ["function_definition", "declaration", "field_declaration"]
    );
}

#[tokio::test]
async fn many_fields_do_not_hide_a_definition() {
    let directory = tempdir().unwrap();
    for index in 0..30 {
        let source = format!("struct A{index} {{ target: u8 }}\n");
        fs::write(directory.path().join(format!("a{index:02}.rs")), source).unwrap();
    }
    fs::write(directory.path().join("z.rs"), "fn target() {}\n").unwrap();
    let arguments = json!({"symbol": "target", "paths": [directory.path()]});
    let result = call("find_definition", arguments).await;
    assert_eq!(result["definitions"][0]["kind"], "function_item");
    assert_eq!(result["definitions"].as_array().unwrap().len(), 20);
    assert_eq!(result["complete"], false);
}

#[tokio::test]
async fn references_to_names_with_punctuation_are_found() {
    let directory = tempdir().unwrap();
    for (name, source, symbol, expected) in [
        (
            "a.js",
            "let $store = 1;\nuse($store, a$store, $stores);\n",
            "$store",
            2,
        ),
        ("b.js", "let foo$ = 1;\nuse(foo$, foo$bar);\n", "foo$", 2),
        (
            "c.js",
            "class K { #priv = 1;\n get() { return this.#priv; } }\n",
            "#priv",
            2,
        ),
        ("d.rb", "def ok?; end\nok?\nok\n", "ok?", 2),
        (
            "e.php",
            "<?php $anon = 1;\necho $anon; echo $anonymous;\n",
            "$anon",
            2,
        ),
        (
            "f.cpp",
            "P operator+(P a);\nauto f = &P::operator+;\n",
            "operator+",
            2,
        ),
        ("g.rs", "fn word() {\n word(); words(); }\n", "word", 2),
    ] {
        let path = directory.path().join(name);
        fs::write(&path, source).unwrap();
        let result = call(
            "find_references",
            json!({"symbol": symbol, "paths": [path]}),
        )
        .await;
        assert_eq!(result["total_returned"], expected, "{symbol}: {result:#}");
    }
    let empty = call(
        "find_references",
        json!({"symbol": " ", "paths": [directory.path()]}),
    )
    .await;
    assert!(empty["error"].is_object(), "{empty:#}");
}

#[tokio::test]
async fn references_mark_new_kinds_of_definitions() {
    let directory = tempdir().unwrap();
    let path = directory.path().join("a.ts");
    fs::write(
        &path,
        "type Id = string;\nfunction f(id: Id) { const Id2 = 1; return Id2; }\n",
    )
    .unwrap();
    for (symbol, expected) in [("Id", 1), ("Id2", 0)] {
        let result = call(
            "find_references",
            json!({"symbol": symbol, "paths": [path]}),
        )
        .await;
        let marked = result["references"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|reference| reference["is_definition"] == true)
            .count();
        assert_eq!(marked, expected, "{symbol}: {result:#}");
    }
}

#[tokio::test]
async fn ambiguous_symbols_return_a_bounded_list() {
    let directory = tempdir().unwrap();
    let source = "class C { void common() {} }\n".repeat(150);
    fs::write(directory.path().join("a.java"), source).unwrap();
    let arguments = json!({"symbol": "common", "paths": [directory.path()]});
    let result = call("read_symbol_body", arguments).await;
    assert_eq!(result["ambiguous"], true, "{result:#}");
    assert_eq!(result["total_candidates"], 150);
    assert_eq!(result["candidates"].as_array().unwrap().len(), 100);
}
