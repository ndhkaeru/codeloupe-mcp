use anyhow::Result;
use ignore::WalkBuilder;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tree_sitter::{Language, Node, Parser, Tree};

use crate::indexer::{sync_path_index, visit_indexed_paths_under};
pub use crate::limits::DEFAULT_AST_FILE_SIZE_BYTES as DEFAULT_AST_FILE_SIZE_LIMIT;

const MAX_SYMBOL_NAME_BYTES: usize = 512;
const MAX_STATEMENT_BYTES: usize = 1024;
const MAX_DECLARATOR_NODES: usize = 4096;
const CODE_EXTENSIONS: &[&str] = &[
    "c", "cc", "cpp", "cxx", "h", "hh", "hpp", "hxx", "inc", "inl", "asm", "s", "S", "rs", "js",
    "jsx", "ts", "tsx", "mjs", "cjs", "vue", "svelte", "py", "pyi", "rb", "php", "java", "kt",
    "kts", "scala", "go", "swift", "dart", "cs", "fs", "fsx", "sh", "bash", "zsh", "ps1", "bat",
    "cmd", "json", "yaml", "yml", "toml", "xml", "html", "htm", "css", "scss", "less", "sql",
    "proto", "graphql", "gql", "gn", "gni", "gyp", "gypi", "cmake", "mk", "mak", "md", "txt",
    "rst", "cfg", "ini", "conf", "lua", "r", "m", "mm", "d", "zig", "nim", "v", "ex", "exs", "elm",
    "clj",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LanguageKind {
    Rust,
    JavaScript,
    Python,
    C,
    Cpp,
    Go,
    Java,
    CSharp,
    Php,
    Ruby,
    Swift,
    ObjectiveC,
}

#[derive(Clone, Debug, Default)]
pub struct CandidateVisitStats {
    pub direct_files_considered: usize,
    pub indexed_roots_used: usize,
    pub filesystem_roots_walked: usize,
}

impl CandidateVisitStats {
    pub fn search_strategy(&self) -> &'static str {
        let strategies_used = usize::from(self.direct_files_considered > 0)
            + usize::from(self.indexed_roots_used > 0)
            + usize::from(self.filesystem_roots_walked > 0);
        if strategies_used > 1 {
            "mixed"
        } else if self.indexed_roots_used > 0 {
            "index"
        } else if self.filesystem_roots_walked > 0 {
            "filesystem_walk"
        } else if self.direct_files_considered > 0 {
            "direct_files"
        } else {
            "none"
        }
    }
}

pub struct ParsedAstFile {
    pub language_kind: LanguageKind,
    pub language_name: &'static str,
    pub source: Vec<u8>,
    pub tree: Tree,
}

#[derive(Clone)]
pub struct SymbolCandidate<'a> {
    pub strength: SymbolStrength,
    pub node: Node<'a>,
    pub name: String,
    pub qualified_name: String,
    pub parent: Option<String>,
}

/// How prominent a declaration is. When a name has several, callers prefer stronger ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SymbolStrength {
    /// Fields, enum members, macros, and variables outside functions. Listing them would
    /// bury the outline of a file, so they are found only by name.
    Detail,
    /// Aliases, constants, signatures without a body, and similar declarations.
    Declaration,
    /// Functions, types, and modules.
    Definition,
}

pub fn parse_language_filter(raw: Option<&str>) -> Result<Option<LanguageKind>> {
    let Some(raw) = raw else {
        return Ok(None);
    };

    match raw.to_ascii_lowercase().as_str() {
        "rust" | "rs" => Ok(Some(LanguageKind::Rust)),
        "python" | "py" => Ok(Some(LanguageKind::Python)),
        "javascript" | "js" | "jsx" | "ts" | "tsx" | "typescript" => {
            Ok(Some(LanguageKind::JavaScript))
        }
        "c" => Ok(Some(LanguageKind::C)),
        "cpp" | "c++" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => Ok(Some(LanguageKind::Cpp)),
        "go" | "golang" => Ok(Some(LanguageKind::Go)),
        "java" => Ok(Some(LanguageKind::Java)),
        "csharp" | "c#" | "cs" => Ok(Some(LanguageKind::CSharp)),
        "php" => Ok(Some(LanguageKind::Php)),
        "ruby" | "rb" => Ok(Some(LanguageKind::Ruby)),
        "swift" => Ok(Some(LanguageKind::Swift)),
        "objc" | "objective-c" | "objectivec" | "m" | "mm" => Ok(Some(LanguageKind::ObjectiveC)),
        other => Err(anyhow::anyhow!("Unsupported language '{}'", other)),
    }
}

pub fn detect_language(path: &Path) -> Option<(LanguageKind, &'static str, Language)> {
    let ext = path
        .extension()
        .and_then(|value| value.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "rs" => Some((
            LanguageKind::Rust,
            "Rust",
            tree_sitter_rust::LANGUAGE.into(),
        )),
        "c" => Some((LanguageKind::C, "C", tree_sitter_c::LANGUAGE.into())),
        "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp" | "hxx" | "inc" | "inl" => {
            Some((LanguageKind::Cpp, "C++", tree_sitter_cpp::LANGUAGE.into()))
        }
        "go" => Some((LanguageKind::Go, "Go", tree_sitter_go::LANGUAGE.into())),
        "java" => Some((
            LanguageKind::Java,
            "Java",
            tree_sitter_java::LANGUAGE.into(),
        )),
        "cs" => Some((
            LanguageKind::CSharp,
            "C#",
            tree_sitter_c_sharp::LANGUAGE.into(),
        )),
        "php" => Some((
            LanguageKind::Php,
            "PHP",
            tree_sitter_php::LANGUAGE_PHP.into(),
        )),
        "rb" => Some((
            LanguageKind::Ruby,
            "Ruby",
            tree_sitter_ruby::LANGUAGE.into(),
        )),
        "js" | "jsx" | "mjs" | "cjs" => Some((
            LanguageKind::JavaScript,
            "JavaScript",
            tree_sitter_javascript::LANGUAGE.into(),
        )),
        "ts" => Some((
            LanguageKind::JavaScript,
            "TypeScript",
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        )),
        "tsx" => Some((
            LanguageKind::JavaScript,
            "TypeScript",
            tree_sitter_typescript::LANGUAGE_TSX.into(),
        )),
        "py" => Some((
            LanguageKind::Python,
            "Python",
            tree_sitter_python::LANGUAGE.into(),
        )),
        "swift" => Some((
            LanguageKind::Swift,
            "Swift",
            tree_sitter_swift::LANGUAGE.into(),
        )),
        "m" | "mm" => Some((
            LanguageKind::ObjectiveC,
            "Objective-C",
            tree_sitter_objc::LANGUAGE.into(),
        )),
        _ => None,
    }
}

pub fn parse_supported_file(
    path: &Path,
    max_bytes: u64,
    language_filter: Option<LanguageKind>,
) -> Result<Option<ParsedAstFile>> {
    if !path.exists() || !path.is_file() {
        return Ok(None);
    }

    let meta = std::fs::metadata(path)?;
    if meta.len() > max_bytes {
        return Ok(None);
    }

    let (language_kind, language_name, language) = match detect_language(path) {
        Some(language) => language,
        None => return Ok(None),
    };

    if let Some(filter) = language_filter
        && filter != language_kind
    {
        return Ok(None);
    }

    let source = read_source(path)?;
    parse_with(language, source).map(|(source, tree)| {
        Some(ParsedAstFile {
            language_kind,
            language_name,
            source,
            tree,
        })
    })
}

/// Reads a source file as the parsers expect it: without a byte order mark, and with UTF-16
/// converted to UTF-8.
pub fn read_source(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut source = Vec::new();
    crate::cancellation::open_file(path)?.read_to_end(&mut source)?;
    if super::read_file::has_utf16_bom(&source) {
        return Ok(super::read_file::decode_fuzzy(&source).0.into_bytes());
    }
    if super::read_file::has_utf8_bom(&source) {
        source.drain(..3);
    }
    Ok(source)
}

/// Parses the content of a file that is already in memory. Returns `None` if the language
/// is not supported.
pub fn parse_source(path: &Path, source: Vec<u8>) -> Result<Option<ParsedAstFile>> {
    let Some((language_kind, language_name, language)) = detect_language(path) else {
        return Ok(None);
    };
    let (source, tree) = parse_with(language, source)?;
    Ok(Some(ParsedAstFile {
        language_kind,
        language_name,
        source,
        tree,
    }))
}

fn parse_with(language: Language, source: Vec<u8>) -> Result<(Vec<u8>, Tree)> {
    let mut parser = Parser::new();
    parser.set_language(&language)?;
    let tree = parse_bounded(&mut parser, &source, crate::cancellation::stop_requested)?;
    crate::cancellation::check()?;
    Ok((source, tree.ok_or(ParseLimitExceeded)?))
}

/// The parser needed far more steps than a file of this size normally takes.
#[derive(Debug)]
pub struct ParseLimitExceeded;

impl std::fmt::Display for ParseLimitExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "Parsing this file exceeds the work limit for its size; use text_search or read_file_range instead",
        )
    }
}

impl std::error::Error for ParseLimitExceeded {}

/// Tells whether a file can declare `symbol`. The last segment of a declared name is copied
/// from the source, so a file that does not contain it need not be parsed.
pub fn can_declare_symbol(source: &[u8], symbol: &str) -> bool {
    symbol_segments(symbol)
        .last()
        .is_some_and(|name| memchr::memmem::find(source, name.as_bytes()).is_some())
}

/// Files handed to the worker threads at once. A search that finds enough results does at
/// most this much unneeded work.
const SCAN_BATCH: usize = 256;

/// Applies `work` to each item on several threads and returns the results in item order.
pub fn map_ordered<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = crate::common::bounded_walk_threads().min(items.len());
    if threads <= 1 {
        return items.iter().map(work).collect();
    }
    let token = crate::cancellation::current();
    let next = AtomicUsize::new(0);
    let mut results = std::thread::scope(|scope| {
        let workers = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let _scope = crate::cancellation::enter(token.clone());
                    let mut results = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(index) else {
                            return results;
                        };
                        results.push((index, work(item)));
                    }
                })
            })
            .collect::<Vec<_>>();
        workers
            .into_iter()
            .flat_map(|worker| {
                worker
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect::<Vec<_>>()
    });
    results.sort_unstable_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

/// Applies `work` to the candidate files on several threads and passes the results to
/// `accept` in file order, until it returns false.
#[allow(clippy::too_many_arguments)]
pub fn scan_candidate_code_files<R: Send>(
    search_paths: &[PathBuf],
    file_hint: Option<&Path>,
    language_filter: Option<LanguageKind>,
    include_ignored: bool,
    include_hidden: bool,
    work: impl Fn(&Path) -> R + Sync,
    mut accept: impl FnMut(&Path, R) -> Result<bool>,
) -> Result<CandidateVisitStats> {
    let mut finish_batch = |batch: &mut Vec<PathBuf>| {
        let results = map_ordered(batch, |file| work(file));
        for (file, result) in batch.drain(..).zip(results) {
            if !accept(&file, result)? {
                return Ok(false);
            }
        }
        Ok::<bool, anyhow::Error>(true)
    };
    let mut batch = Vec::with_capacity(SCAN_BATCH);
    let stats = visit_candidate_code_files_with_stats_and_options(
        search_paths,
        file_hint,
        language_filter,
        include_ignored,
        include_hidden,
        |file| {
            batch.push(file.to_path_buf());
            // The hinted file comes first and often makes all others unnecessary.
            if batch.len() < SCAN_BATCH && Some(file) != file_hint {
                return Ok(true);
            }
            finish_batch(&mut batch)
        },
    )?;
    finish_batch(&mut batch)?;
    Ok(stats)
}

/// Tree-sitter reports its progress every 100 steps. In about 4,700 real source files, no
/// file needed more than 76 reports plus 38 per 1,000 bytes. Input that makes a grammar try
/// many readings at once needs hundreds per 1,000 bytes, and memory that grows with them.
fn parse_report_limit(source_bytes: usize) -> usize {
    200 + source_bytes / 10
}

/// The parser receives the source in pieces of this size, so that the number of pieces shows
/// how much it reads.
const PARSE_CHUNK_BYTES: usize = 4096;

/// Some scanners read to the end of an unterminated comment and then start again at the next
/// character. In 6,156 real source files, no file needed more than 20 pieces, or four times
/// its own number of pieces.
fn parse_chunk_limit(source_bytes: usize) -> usize {
    200 + 40 * source_bytes.div_ceil(PARSE_CHUNK_BYTES)
}

/// Returns `None` if `stop` ended the parse or the file needs too much work for its size.
fn parse_bounded(
    parser: &mut Parser,
    source: &[u8],
    stop: impl Fn() -> bool,
) -> Result<Option<Tree>> {
    let limit = parse_report_limit(source.len());
    let chunk_limit = parse_chunk_limit(source.len());
    let mut reports = 0usize;
    let chunks_read = std::cell::Cell::new(0usize);
    let mut stopped = false;
    let mut progress = |_: &tree_sitter::ParseState| {
        reports += 1;
        stopped = reports > limit || chunks_read.get() > chunk_limit || stop();
        match stopped {
            true => std::ops::ControlFlow::Break(()),
            false => std::ops::ControlFlow::Continue(()),
        }
    };
    let tree = parser.parse_with_options(
        &mut |offset, _| {
            chunks_read.set(chunks_read.get() + 1);
            let end = source.len().min(offset + PARSE_CHUNK_BYTES);
            source.get(offset..end).unwrap_or_default()
        },
        None,
        Some(tree_sitter::ParseOptions::new().progress_callback(&mut progress)),
    );
    if tree.is_none() && !stopped {
        return Err(anyhow::anyhow!("Tree-sitter parse failed"));
    }
    Ok(tree)
}

/// Visits `root` and its descendants in source order.
///
/// Keeps its position on the heap: source files choose how deeply they nest, and a
/// recursive walk would let one of them overflow the stack and end the process. Returns
/// early when the current operation is cancelled.
pub fn visit_tree<'a>(root: Node<'a>, named_only: bool, mut visit: impl FnMut(Node<'a>, usize)) {
    let mut cursor = root.walk();
    let mut depth = 0usize;
    let mut visited = 0usize;
    loop {
        let node = cursor.node();
        let included = depth == 0 || !named_only || node.is_named();
        if included {
            visit(node, depth);
        }
        visited += 1;
        if visited.is_multiple_of(256) && crate::cancellation::stop_requested() {
            return;
        }
        if included && cursor.goto_first_child() {
            depth += 1;
            continue;
        }
        loop {
            if depth == 0 {
                return;
            }
            if cursor.goto_next_sibling() {
                break;
            }
            cursor.goto_parent();
            depth -= 1;
        }
    }
}

/// Returns `None` if the language is not supported or the file needs too many parse steps.
pub(crate) fn source_has_parse_error(path: &Path, source: &[u8]) -> Result<Option<bool>> {
    let Some((_, _, language)) = detect_language(path) else {
        return Ok(None);
    };
    let mut parser = Parser::new();
    parser.set_language(&language)?;
    let tree = parse_bounded(&mut parser, source, || false)?;
    Ok(tree.map(|tree| tree.root_node().has_error()))
}

pub fn visit_candidate_code_files<F>(
    search_paths: &[PathBuf],
    file_hint: Option<&Path>,
    language_filter: Option<LanguageKind>,
    visitor: F,
) -> Result<()>
where
    F: FnMut(&Path) -> Result<bool>,
{
    visit_candidate_code_files_with_stats(search_paths, file_hint, language_filter, visitor)
        .map(|_| ())
}

pub fn visit_candidate_code_files_with_stats<F>(
    search_paths: &[PathBuf],
    file_hint: Option<&Path>,
    language_filter: Option<LanguageKind>,
    visitor: F,
) -> Result<CandidateVisitStats>
where
    F: FnMut(&Path) -> Result<bool>,
{
    visit_candidate_code_files_with_stats_and_options(
        search_paths,
        file_hint,
        language_filter,
        false,
        false,
        visitor,
    )
}

pub fn visit_candidate_code_files_with_stats_and_options<F>(
    search_paths: &[PathBuf],
    file_hint: Option<&Path>,
    language_filter: Option<LanguageKind>,
    include_ignored: bool,
    include_hidden: bool,
    mut visitor: F,
) -> Result<CandidateVisitStats>
where
    F: FnMut(&Path) -> Result<bool>,
{
    let mut seen = HashSet::new();
    let mut stats = CandidateVisitStats::default();

    if let Some(file_hint) = file_hint {
        stats.direct_files_considered += 1;
        if !visit_candidate(file_hint, language_filter, &mut seen, &mut visitor)? {
            return Ok(stats);
        }
    }

    for search_path in search_paths {
        if !search_path.exists() {
            continue;
        }

        let canonical_search_path = search_path
            .canonicalize()
            .unwrap_or_else(|_| search_path.to_path_buf());

        if canonical_search_path.is_file() {
            stats.direct_files_considered += 1;
            if !visit_candidate(
                &canonical_search_path,
                language_filter,
                &mut seen,
                &mut visitor,
            )? {
                return Ok(stats);
            }
            continue;
        }

        if !canonical_search_path.is_dir() {
            continue;
        }

        if !include_ignored && !include_hidden && sync_path_index(&canonical_search_path) {
            stats.indexed_roots_used += 1;
            // Visiting reads files, during which the index must stay available to others.
            let mut files = Vec::new();
            visit_indexed_paths_under(&canonical_search_path, |entry| {
                if !entry.is_dir && is_code_file(entry.path) {
                    files.push(entry.path.to_path_buf());
                }
                true
            });
            for file in files {
                if !visit_candidate(&file, language_filter, &mut seen, &mut visitor)? {
                    return Ok(stats);
                }
            }
            if crate::indexer::indexed_workspace_file_count(&canonical_search_path)
                .is_some_and(|count| count > crate::indexer::LARGE_WORKSPACE_FILE_THRESHOLD)
            {
                continue;
            }
        }

        stats.filesystem_roots_walked += 1;
        let candidates = collect_code_candidates_parallel(
            &canonical_search_path,
            language_filter,
            include_ignored,
            include_hidden,
        )?;
        for path in candidates {
            if !visit_candidate(&path, language_filter, &mut seen, &mut visitor)? {
                return Ok(stats);
            }
        }
    }

    Ok(stats)
}

fn collect_code_candidates_parallel(
    root: &Path,
    language_filter: Option<LanguageKind>,
    include_ignored: bool,
    include_hidden: bool,
) -> Result<Vec<PathBuf>> {
    let candidates = Arc::new(Mutex::new(Vec::new()));
    let mut walk = WalkBuilder::new(root);
    super::path_filters::configure_walk_filters(&mut walk, include_ignored, include_hidden);
    walk.threads(crate::common::bounded_walk_threads());
    let ignore_rules = super::ignore_rules::IgnoreRulesGuard::new(root, !include_ignored)?;
    let filter_rules = ignore_rules.clone();
    let filter_root = root.to_path_buf();
    walk.filter_entry(move |entry| {
        !entry
            .file_type()
            .is_some_and(|file_type| file_type.is_dir())
            || !super::path_filters::is_vcs_metadata_dir(entry.path(), &filter_root)
                && filter_rules.allows(entry)
    });
    walk.build_parallel().run(|| {
        let candidates = Arc::clone(&candidates);
        Box::new(move |entry| {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => return ignore::WalkState::Continue,
            };
            if !entry
                .file_type()
                .is_some_and(|file_type| file_type.is_file())
            {
                return ignore::WalkState::Continue;
            }
            let path = entry.path();
            if !is_code_file(path) {
                return ignore::WalkState::Continue;
            }
            if let Some(filter) = language_filter {
                match detect_language(path) {
                    Some((kind, _, _)) if kind == filter => {}
                    _ => return ignore::WalkState::Continue,
                }
            }
            if let Ok(mut guard) = candidates.lock() {
                guard.push(path.to_path_buf());
            }
            ignore::WalkState::Continue
        })
    });

    ignore_rules.finish()?;

    let mut candidates = Arc::try_unwrap(candidates)
        .map_err(|_| anyhow::anyhow!("AST candidate collector still shared"))?
        .into_inner()
        .map_err(|_| anyhow::anyhow!("AST candidate collector unavailable"))?;
    candidates.sort();
    candidates.dedup();
    Ok(candidates)
}

fn visit_candidate<F>(
    path: &Path,
    language_filter: Option<LanguageKind>,
    seen: &mut HashSet<String>,
    visitor: &mut F,
) -> Result<bool>
where
    F: FnMut(&Path) -> Result<bool>,
{
    if !is_code_file(path) {
        return Ok(true);
    }

    if let Some(filter) = language_filter {
        match detect_language(path) {
            Some((kind, _, _)) if kind == filter => {}
            _ => return Ok(true),
        }
    }

    let normalized = normalize_path(path);
    if seen.insert(normalized) {
        return visitor(path);
    }

    Ok(true)
}

pub fn is_code_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| CODE_EXTENSIONS.contains(&ext.to_lowercase().as_str()))
        .unwrap_or(false)
}

pub fn normalize_path(path: &Path) -> String {
    crate::common::normalize_display_path(path)
}

pub fn node_text<'a>(node: Node<'a>, source: &'a [u8]) -> Option<&'a str> {
    std::str::from_utf8(&source[node.byte_range()]).ok()
}

/// Returns at most `max_bytes` of the node's text, cut at a character boundary.
pub fn node_text_prefix<'a>(node: Node<'_>, source: &'a [u8], max_bytes: usize) -> &'a str {
    let start = node.start_byte();
    let end = node.end_byte().min(start.saturating_add(max_bytes));
    let bytes = &source[start..end];
    match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => std::str::from_utf8(&bytes[..error.valid_up_to()]).unwrap_or_default(),
    }
}

/// Returns the first line of a declaration, bounded so that nested one-line declarations
/// cannot multiply the size of the file in the output.
pub fn statement_preview<'a>(node: Node<'_>, source: &'a [u8]) -> &'a str {
    node_text_prefix(node, source, MAX_STATEMENT_BYTES)
        .trim()
        .lines()
        .next()
        .unwrap_or("")
}

pub fn child_field_text<'a>(node: &Node<'a>, field: &str, source: &'a [u8]) -> Option<&'a str> {
    let field_node = node.child_by_field_name(field)?;
    node_text(field_node, source)
}

pub fn declaration_name<'a>(node: &Node<'a>, source: &'a [u8]) -> Option<&'a str> {
    declaration_name_node(node).and_then(|name| node_text(name, source))
}

fn declaration_name_node<'a>(node: &Node<'a>) -> Option<Node<'a>> {
    if matches!(node.kind(), "arrow_function" | "function_expression")
        && let Some(declarator) = node.parent()
        && declarator.kind() == "variable_declarator"
        && declarator.child_by_field_name("value") == Some(*node)
    {
        return declarator.child_by_field_name("name");
    }
    node.child_by_field_name("name")
        .or_else(|| node.child_by_field_name("function"))
        .or_else(|| node.child_by_field_name("method"))
        .or_else(|| {
            node.child_by_field_name("declarator")
                .and_then(declarator_name_node)
        })
        .or_else(|| first_identifier_child_node(node))
}

fn first_identifier_child_node<'a>(node: &Node<'a>) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find(|child| is_identifier_like_node(child.kind()))
}

/// Finds the declared name, preferring the declarator fields at each level.
fn declarator_name_node(node: Node<'_>) -> Option<Node<'_>> {
    let mut pending = vec![node];
    let mut seen = HashSet::new();
    while let Some(node) = pending.pop() {
        if is_identifier_like_node(node.kind()) {
            return Some(node);
        }
        // A real name is close to its declaration. Stop on contrived declarators, because
        // this runs once for every declaration in the file.
        if !seen.insert(node.id()) {
            continue;
        }
        if seen.len() > MAX_DECLARATOR_NODES {
            return None;
        }
        let mut cursor = node.walk();
        let first_child = pending.len();
        pending.extend(node.named_children(&mut cursor));
        pending[first_child..].reverse();
        pending.extend(
            ["method", "function", "name", "declarator"]
                .into_iter()
                .filter_map(|field| node.child_by_field_name(field)),
        );
    }
    None
}

fn is_identifier_like_node(kind: &str) -> bool {
    matches!(
        kind,
        "identifier"
            | "field_identifier"
            | "type_identifier"
            | "namespace_identifier"
            | "qualified_identifier"
            | "qualified_name"
            | "scoped_identifier"
            | "scoped_type_identifier"
            | "generic_name"
            | "constant"
            | "name"
            | "variable_name"
            | "property_identifier"
            | "destructor_name"
            | "operator_name"
            | "operator"
            | "simple_identifier"
    )
}

pub fn symbol_basename(name: &str) -> &str {
    name.rsplit([':', '.', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(name)
        .trim_start_matches('~')
}

pub fn symbol_segments(name: &str) -> Vec<String> {
    name.split([':', '.', '\\'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| part.trim_start_matches('~').to_string())
        .collect()
}

pub fn call_expression_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    // Chained calls contain every earlier call, so unbounded text would grow quadratically.
    let field_text = |field: &str| {
        node.child_by_field_name(field)
            .map(|child| node_text_prefix(child, source, MAX_SYMBOL_NAME_BYTES))
    };
    if let Some(function) = field_text("function") {
        return Some(normalize_call_target(function));
    }

    if let Some(method) = field_text("method") {
        if let Some(receiver) = field_text("receiver") {
            return Some(format!(
                "{}.{}",
                normalize_call_target(receiver),
                normalize_call_target(method)
            ));
        }
        return Some(normalize_call_target(method));
    }

    if let Some(name) = field_text("name") {
        if let Some(object) = field_text("object") {
            return Some(format!(
                "{}.{}",
                normalize_call_target(object),
                normalize_call_target(name)
            ));
        }
        return Some(normalize_call_target(name));
    }

    Some(normalize_call_target(node_text_prefix(
        node,
        source,
        MAX_SYMBOL_NAME_BYTES,
    )))
}

pub fn is_call_node(kind: &str) -> bool {
    matches!(
        kind,
        "call_expression"
            | "call"
            | "invocation"
            | "invocation_expression"
            | "method_invocation"
            | "function_call_expression"
            | "member_call_expression"
            | "nullsafe_member_call_expression"
            | "scoped_call_expression"
            | "object_creation_expression"
            | "explicit_constructor_invocation"
            | "message_expression"
    )
}

fn normalize_call_target(raw: &str) -> String {
    raw.trim()
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches('(')
        .to_string()
}

pub fn first_line_preview(node: Node<'_>, source: &[u8], max_bytes: usize) -> String {
    let end_byte = std::cmp::min(node.start_byte() + max_bytes, source.len());
    std::str::from_utf8(&source[node.start_byte()..end_byte])
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("")
        .to_string()
}

pub fn symbol_declaration_node(node: Node<'_>) -> Node<'_> {
    if matches!(node.kind(), "arrow_function" | "function_expression")
        && let Some(declarator) = node.parent()
        && declarator.kind() == "variable_declarator"
        && declarator.child_by_field_name("value") == Some(node)
        && let Some(declaration) = declarator.parent()
        && matches!(
            declaration.kind(),
            "lexical_declaration" | "variable_declaration"
        )
    {
        if let Some(export) = declaration.parent()
            && export.kind() == "export_statement"
        {
            return export;
        }
        return declaration;
    }
    // `a = 1` alone is not readable without the declaration around it.
    let mut declaration = node;
    if node.kind() == "variable_declarator" {
        while let Some(parent) = declaration.parent().filter(|parent| {
            matches!(
                parent.kind(),
                "lexical_declaration"
                    | "variable_declaration"
                    | "field_declaration"
                    | "constant_declaration"
                    | "event_field_declaration"
                    | "export_statement"
            )
        }) {
            declaration = parent;
        }
    }
    declaration
}

/// Declarations of a node with their name nodes. One node can declare several names.
fn declarations<'a>(node: Node<'a>) -> Option<(SymbolStrength, Vec<(Node<'a>, Node<'a>)>)> {
    use SymbolStrength::{Declaration, Definition, Detail};
    let kind = node.kind();
    let named = |field: &str| {
        let mut cursor = node.walk();
        // Some grammars put the separating commas into the field as well.
        node.children_by_field_name(field, &mut cursor)
            .filter(Node::is_named)
            .collect::<Vec<_>>()
    };
    let own = |names: Vec<Node<'a>>| names.into_iter().map(|name| (node, name)).collect();
    let single = |name: Option<Node<'a>>| own(name.into_iter().collect());
    let (strength, found): (_, Vec<_>) = match kind {
        "enum_entry" => (Definition, own(named("name"))),
        // Objective-C: the name is inside the declaration of the property.
        "property_declaration" if node.child_by_field_name("name").is_none() => {
            let mut cursor = node.walk();
            let property = node
                .named_children(&mut cursor)
                .find(|child| child.kind() == "struct_declaration");
            let name = match property {
                Some(property) => {
                    let mut cursor = property.walk();
                    property
                        .named_children(&mut cursor)
                        .filter(|child| child.kind() == "struct_declarator")
                        .find_map(declarator_name_node)
                }
                None => declaration_name_node(&node),
            };
            (Definition, single(name))
        }
        _ if is_symbol_node(kind) => (Definition, single(declaration_name_node(&node))),
        "type_alias_declaration"
        | "abstract_class_declaration"
        | "generator_function_declaration"
        | "function_signature"
        | "abstract_method_signature"
        | "method_signature"
        | "internal_module"
        | "method_elem"
        | "alias_declaration"
        | "concept_definition"
        | "macro_definition"
        | "union_item"
        | "function_signature_item"
        | "associated_type"
        | "file_scoped_namespace_declaration" => {
            (Declaration, single(declaration_name_node(&node)))
        }
        "typealias_declaration" => (
            Declaration,
            own(named("name").into_iter().take(1).collect()),
        ),
        "type_alias_statement" => {
            let name = node
                .child_by_field_name("left")
                .and_then(|left| left.named_child(0));
            (Declaration, single(name))
        }
        "const_spec" | "var_spec" => (Declaration, own(named("name"))),
        "type_definition" => (Declaration, own(declarator_names(&named("declarator")))),
        // C and C++: prototypes, member functions, variables, and fields.
        "declaration" | "field_declaration" if node.child_by_field_name("declarator").is_some() => {
            let declarators = named("declarator");
            if declarators
                .iter()
                .any(|child| child.kind() == "variable_declarator")
            {
                return None; // Java: each declarator is visited by itself.
            }
            let is_function = declarators.iter().any(|child| declares_function(*child));
            let strength = if is_function { Declaration } else { Detail };
            (strength, own(declarator_names(&declarators)))
        }
        "field_declaration" => (Detail, own(named("name"))),
        "preproc_def"
        | "preproc_function_def"
        | "enumerator"
        | "enum_variant"
        | "enum_constant"
        | "enum_member_declaration"
        | "enum_case"
        | "enum_assignment"
        | "public_field_definition"
        | "property_signature" => (Detail, single(node.child_by_field_name("name"))),
        // TypeScript members without a value are plain names in the body.
        "enum_body" => (
            Detail,
            named("name").into_iter().map(|name| (name, name)).collect(),
        ),
        "field_definition" => (Detail, single(node.child_by_field_name("property"))),
        "const_element" => (Detail, single(node.named_child(0))),
        "property_element" => (Detail, single(node.child_by_field_name("name"))),
        "variable_declarator" => {
            let is_function = node.child_by_field_name("value").is_some_and(|value| {
                matches!(value.kind(), "arrow_function" | "function_expression")
            });
            let name = node
                .child_by_field_name("name")
                .filter(|name| name.kind() == "identifier" && !is_function);
            (Detail, single(name))
        }
        // Python variables and Ruby constants.
        "assignment" => {
            let targets = match node.child_by_field_name("left") {
                Some(left) if matches!(left.kind(), "identifier" | "constant") => vec![left],
                Some(left) if left.kind() == "pattern_list" => {
                    let mut cursor = left.walk();
                    left.named_children(&mut cursor)
                        .filter(|child| child.kind() == "identifier")
                        .collect()
                }
                _ => Vec::new(),
            };
            (Detail, own(targets))
        }
        _ => return None,
    };
    (!found.is_empty()).then_some((strength, found))
}

fn declarator_names<'a>(declarators: &[Node<'a>]) -> Vec<Node<'a>> {
    declarators
        .iter()
        .filter_map(|declarator| declarator_name_node(*declarator))
        .collect()
}

/// Whether a C declarator declares a function and not a pointer to one.
fn declares_function(declarator: Node<'_>) -> bool {
    let mut current = declarator;
    for _ in 0..MAX_DECLARATOR_NODES {
        if current.kind() == "function_declarator" {
            return current
                .child_by_field_name("declarator")
                .is_some_and(|inner| inner.kind() != "parenthesized_declarator");
        }
        let Some(inner) = current.child_by_field_name("declarator").or_else(|| {
            // References have no field for the declarator inside.
            (current.kind() == "reference_declarator")
                .then(|| current.named_child(0))
                .flatten()
        }) else {
            return false;
        };
        current = inner;
    }
    false
}

/// Whether names inside such a [`SymbolStrength::Declaration`] are qualified with its name.
/// A typedef or variable does not qualify the type that it contains.
fn qualifies_members(kind: &str) -> bool {
    matches!(
        kind,
        "abstract_class_declaration"
            | "generator_function_declaration"
            | "internal_module"
            | "type_alias_declaration"
            | "union_item"
    )
}

/// Whether variables below the node are local to a function.
fn has_local_scope(kind: &str) -> bool {
    is_function_like_node(kind)
        || matches!(
            kind,
            "generator_function_declaration"
                | "generator_function"
                | "lambda"
                | "lambda_expression"
                | "anonymous_method_expression"
                | "func_literal"
                | "closure_expression"
                | "lambda_literal"
                | "static_initializer"
                | "block_literal_expression"
                | "accessor_declaration"
                | "class_static_block"
        )
}

/// Whether the declaration is an ordinary local variable when it is inside a function.
fn can_be_local(kind: &str) -> bool {
    matches!(
        kind,
        "const_spec" | "var_spec" | "declaration" | "variable_declarator" | "assignment"
    )
}

pub fn is_symbol_node(kind: &str) -> bool {
    matches!(
        kind,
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
            | "function_definition"
            | "method_declaration"
            | "constructor_declaration"
            | "destructor_declaration"
            | "class_definition"
            | "function_declaration"
            | "class_declaration"
            | "interface_declaration"
            | "record_declaration"
            | "annotation_type_declaration"
            | "enum_declaration"
            | "namespace_declaration"
            | "namespace_definition"
            | "class_specifier"
            | "struct_specifier"
            | "union_specifier"
            | "enum_specifier"
            | "type_spec"
            | "delegate_declaration"
            | "trait_declaration"
            | "property_declaration"
            | "method_definition"
            | "method"
            | "singleton_method"
            | "class"
            | "module"
            | "arrow_function"
            | "function_expression"
            | "init_declaration"
            | "protocol_declaration"
            | "protocol_function_declaration"
            | "enum_entry"
            | "class_interface"
            | "class_implementation"
            | "implementation_definition"
            | "struct_declaration"
            | "category_interface"
            | "category_implementation"
    )
}

pub fn is_function_like_node(kind: &str) -> bool {
    matches!(
        kind,
        "function_item"
            | "function_definition"
            | "function_declaration"
            | "arrow_function"
            | "function_expression"
            | "method_definition"
            | "method_declaration"
            | "constructor_declaration"
            | "destructor_declaration"
            | "method"
            | "singleton_method"
            | "init_declaration"
            | "protocol_function_declaration"
    )
}

pub fn find_symbol_candidates<'a>(
    root: Node<'a>,
    source: &[u8],
    symbol: &str,
    line: Option<usize>,
) -> Vec<SymbolCandidate<'a>> {
    let candidates = collect_candidates(root, source, SymbolStrength::Detail)
        .into_iter()
        .filter(|candidate| {
            symbol_query_matches(symbol, &candidate.qualified_name)
                && line.is_none_or(|line| {
                    symbol_declaration_node(candidate.node).start_position().row + 1 == line
                })
        })
        .collect::<Vec<_>>();
    if line.is_some() {
        candidates
    } else {
        prefer_definitions_over_declarations(candidates)
    }
}

pub fn find_function_candidates<'a>(
    root: Node<'a>,
    source: &[u8],
    symbol: &str,
    line: Option<usize>,
) -> Vec<SymbolCandidate<'a>> {
    find_symbol_candidates(root, source, symbol, line)
        .into_iter()
        .filter(|candidate| is_function_like_node(candidate.node.kind()))
        .collect()
}

/// Returns the nodes that contain the byte, innermost first.
///
/// Descends once from the root. `Node::parent` searches from the root on every call, so
/// climbing with it takes quadratic time in deeply nested sources.
fn nodes_at_byte<'a>(root: Node<'a>, byte_offset: usize) -> Vec<Node<'a>> {
    let mut cursor = root.walk();
    let mut nodes = vec![root];
    while cursor.goto_first_child_for_byte(byte_offset).is_some() {
        let node = cursor.node();
        if node.start_byte() > byte_offset || node.end_byte() <= byte_offset {
            break;
        }
        nodes.push(node);
        if nodes.len().is_multiple_of(1024) && crate::cancellation::stop_requested() {
            break;
        }
    }
    nodes.reverse();
    nodes
}

pub fn classify_reference_match(root: Node<'_>, byte_offset: usize) -> &'static str {
    if byte_offset >= root.end_byte() {
        return "code";
    }
    for node in nodes_at_byte(root, byte_offset) {
        let kind = node.kind();
        if kind.contains("comment") {
            return "comment";
        }
        if kind.contains("interpolation") {
            return "code";
        }
        if kind.contains("string")
            || kind.contains("character_literal")
            || matches!(kind, "char_literal" | "template_literal")
        {
            return "string";
        }
    }
    "code"
}

pub fn is_symbol_definition_match(
    root: Node<'_>,
    source: &[u8],
    symbol: &str,
    byte_offset: usize,
) -> bool {
    if byte_offset >= root.end_byte() {
        return false;
    }
    let nodes = nodes_at_byte(root, byte_offset);
    let is_local = nodes.iter().any(|node| has_local_scope(node.kind()));
    nodes.into_iter().any(|node| {
        (!is_local || !can_be_local(node.kind()))
            && declarations(node).is_some_and(|(_, found)| {
                found.into_iter().any(|(_, name_node)| {
                    byte_offset >= name_node.start_byte()
                        && byte_offset < name_node.end_byte()
                        && node_text(name_node, source)
                            .is_some_and(|name| symbol_query_matches(symbol, name))
                })
            })
    })
}

pub fn collect_symbols(root: Node<'_>, source: &[u8]) -> Vec<Value> {
    collect_symbol_candidates(root, source)
        .into_iter()
        .map(|candidate| {
            let declaration = symbol_declaration_node(candidate.node);
            let start_pos = declaration.start_position();
            let end_pos = declaration.end_position();
            json!({
                "name": candidate.name,
                "qualified_name": candidate.qualified_name,
                "kind": candidate.node.kind(),
                "start_line": start_pos.row + 1,
                "end_line": end_pos.row + 1,
                "signature": first_line_preview(declaration, source, 160),
                "parent": candidate.parent
            })
        })
        .collect()
}

/// Collects the outline of a file, without fields and other details.
pub fn collect_symbol_candidates<'a>(root: Node<'a>, source: &[u8]) -> Vec<SymbolCandidate<'a>> {
    collect_candidates(root, source, SymbolStrength::Declaration)
}

fn collect_candidates<'a>(
    root: Node<'a>,
    source: &[u8],
    minimum: SymbolStrength,
) -> Vec<SymbolCandidate<'a>> {
    let mut candidates = Vec::<SymbolCandidate<'a>>::new();
    // Depth and candidate index of each declaration that encloses the current node.
    let mut enclosing = Vec::<(usize, usize)>::new();
    let mut local_scope = None::<usize>;
    let mut assigned = HashSet::<String>::new();
    visit_tree(root, true, |node, depth| {
        while enclosing.last().is_some_and(|(outer, _)| *outer >= depth) {
            enclosing.pop();
        }
        if local_scope.is_some_and(|outer| outer >= depth) {
            local_scope = None;
        }
        let is_local = local_scope.is_some() && can_be_local(node.kind());
        if local_scope.is_none() && has_local_scope(node.kind()) {
            local_scope = Some(depth);
        }
        if is_local {
            return;
        }
        let Some((strength, found)) = declarations(node) else {
            return;
        };
        if strength < minimum {
            return;
        }
        let outer = enclosing.last().map(|(_, index)| *index);
        for (declaration, name_node) in found {
            let Some(name) = node_text(name_node, source) else {
                continue;
            };
            let name = bounded_suffix(name, MAX_SYMBOL_NAME_BYTES);
            let mut parent = outer
                .map(|index| symbol_segments(&candidates[index].qualified_name))
                .unwrap_or_default();
            if node.kind() == "method_declaration"
                && let Some(receiver) = go_receiver_name(node, source)
            {
                parent.push(receiver);
            }
            let qualified = append_qualified_segments(&parent, &symbol_segments(name));
            let qualified_name = join_innermost_segments(&qualified);
            // Only the first assignment introduces a variable.
            if node.kind() == "assignment" && !assigned.insert(qualified_name.clone()) {
                continue;
            }
            if (strength == SymbolStrength::Definition || qualifies_members(node.kind()))
                && enclosing.last().is_none_or(|(outer, _)| *outer < depth)
            {
                enclosing.push((depth, candidates.len()));
            }
            candidates.push(SymbolCandidate {
                strength,
                node: declaration,
                name: name.to_string(),
                qualified_name,
                parent: parent.pop(),
            });
        }
    });
    candidates
}

fn go_receiver_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    let receiver_type = node
        .child_by_field_name("receiver")?
        .named_child(0)?
        .child_by_field_name("type")?;
    let name =
        node_text_prefix(receiver_type, source, MAX_SYMBOL_NAME_BYTES).trim_start_matches('*');
    Some(name.split('[').next().unwrap_or(name).to_string())
}

fn bounded_suffix(text: &str, max_bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Joins as many innermost segments as fit. Each nested declaration repeats its parents, so
/// an unbounded name would make a small file use gigabytes.
fn join_innermost_segments(segments: &[String]) -> String {
    let mut length = 0usize;
    let kept = segments
        .iter()
        .rev()
        .take_while(|segment| {
            length += segment.len() + 1;
            length <= MAX_SYMBOL_NAME_BYTES + 1
        })
        .count();
    segments[segments.len() - kept..].join(".")
}

/// Builds a pattern that matches the symbol as a whole identifier. `\\b` needs a word
/// character at the edge, so names such as `$store` and `ok?` need half boundaries.
pub fn whole_symbol_pattern(symbol: &str, pattern: &str) -> String {
    let is_word = |ch: Option<char>| ch.is_some_and(|ch| ch.is_alphanumeric() || ch == '_');
    let start = if is_word(symbol.chars().next()) {
        r"\b"
    } else {
        r"\b{start-half}"
    };
    let end = if is_word(symbol.chars().next_back()) {
        r"\b"
    } else {
        r"\b{end-half}"
    };
    format!("{start}(?:{pattern}){end}")
}

fn symbol_query_matches(symbol: &str, qualified_name: &str) -> bool {
    let query_segments = symbol_segments(symbol);
    let candidate_segments = symbol_segments(qualified_name);
    !query_segments.is_empty() && candidate_segments.ends_with(&query_segments)
}

fn append_qualified_segments(parent: &[String], name: &[String]) -> Vec<String> {
    let overlap = (0..=parent.len().min(name.len()))
        .rev()
        .find(|&size| parent[parent.len() - size..] == name[..size])
        .unwrap_or(0);
    let mut qualified = parent.to_vec();
    qualified.extend_from_slice(&name[overlap..]);
    qualified
}

fn prefer_definitions_over_declarations<'a>(
    candidates: Vec<SymbolCandidate<'a>>,
) -> Vec<SymbolCandidate<'a>> {
    let has_body =
        |candidate: &SymbolCandidate<'_>| candidate.node.child_by_field_name("body").is_some();
    // An `impl` block has a body but does not declare the type whose name it carries.
    let defined = candidates
        .iter()
        .filter(|candidate| has_body(candidate) && candidate.node.kind() != "impl_item")
        .map(|candidate| candidate.qualified_name.clone())
        .collect::<HashSet<_>>();
    candidates
        .into_iter()
        .filter(|candidate| !defined.contains(&candidate.qualified_name) || has_body(candidate))
        .collect()
}

pub fn normalized_string_literal(raw: &str) -> String {
    raw.trim()
        .trim_start_matches(['"', '\'', '`'])
        .trim_end_matches(['"', '\'', '`'])
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_work_keeps_the_order_and_the_cancellation_scope() {
        let key = format!("map-ordered-{}", std::process::id());
        let token = crate::cancellation::register(key.clone());
        let _scope = crate::cancellation::enter(Some(token));
        let items = (0..1_000).collect::<Vec<usize>>();
        let doubled = map_ordered(&items, |item| item * 2);
        assert_eq!(
            doubled,
            items.iter().map(|item| item * 2).collect::<Vec<_>>()
        );
        assert!(crate::cancellation::cancel(&key));
        let stopped = map_ordered(&items, |_| crate::cancellation::stop_requested());
        crate::cancellation::remove(&key);
        assert!(stopped.into_iter().all(|stopped| stopped));
    }
}
