# Changelog

All notable changes to `codeloupe-mcp` are documented in this file.

## [Unreleased]

## [1.2.1] - 2026-12-27

### Changed

- `edit_files` accepts up to 50 paths in one call (previously 20).
- A call with several invalid arguments reports all of them at once, up to ten.
- `text_search` is faster in deeply nested directories. One file 500 levels deep took about 11 seconds.

### Security

- Ignore files in an untrusted repository can no longer exhaust memory. Tools that apply `.gitignore`, `.ignore`, and `.git/info/exclude` return an error if these files are not regular files, for example a link to `/dev/zero`, or if those that apply in one directory exceed 512 KiB in total. `include_ignored=true` or an exclude for that directory avoids the error.
- On Windows, searches no longer open the target of an ignore file or a project marker, such as `Cargo.toml`, that links to a share of another computer.
- The parser stops when it reads a file far more often than usual. A 100 KB Swift file with unterminated nested comments took more than 20 seconds.
- More program directories in the home directory are critical-risk and require `acknowledge_risk=true`: global packages of npm, pnpm, Yarn, Bun, and Volta, `.nvm`, `.dotnet/tools`, `go/bin`, `.deno/bin`, `WindowsApps`, and the settings and plugins of Neovim below `AppData/Local` and `.local/share`.

## [1.2.0] - 2026-12-27

### Added

- `get_symbols` and `find_references` accept `output_format="compact"`, which needs roughly half the space of JSON. `find_references` accepts `max_results` (1 to 1,000, default 200).
- `get_symbols`, `list_exports`, and `list_imports` accept `start_line` to continue a limited result.
- `read_file_range`, `read_snippets`, and `read_symbol_body` accept `output_format="compact"`, which returns contents as plain text without JSON escapes.
- `read_symbol_body` reads up to 20 symbols in one call with `symbols`.
- `read_snippets` and `edit_files` accept `base_path` for the relative paths of a call.
- `edit_files` operations can replace, insert, and delete whole lines by number with `replace_lines`. Several steps on one file use the line numbers of the version that was read. `expected_hash` is required.
- When `edit_file` or `edit_files` does not find a text, the error contains `nearest_match` with the most similar lines, if there are any. In one line, up to a quarter of the characters may differ. When other occurrences remain after a single replacement, the result contains their number as `other_matches`.

### Changed

- Write tools, and batches that contain one, reject unknown arguments and change nothing. They previously ignored them with a warning, so that `delete_file` with `dry_run=true` deleted the file.
- On Windows, writes to network (UNC) or device paths outside declared write roots are now critical-risk and require `acknowledge_risk=true`. They previously proceeded with a low-risk warning. To write to a share without confirmation, open it as a client workspace or add it to `CODELOUPE_MCP_WRITE_ROOTS`.
- Tools reject an empty `paths` list and negative limits, which they previously ignored, and `0` for `max_files` of `compare_directories` and `max_children_per_dir` of `project_map`.
- The write tools for one path return the absolute path, also for a relative argument. `edit_files` returns paths relative to `root`, now also with `operations`, which previously returned absolute paths.
- Responses are now limited so that one call cannot fill an agent's context window. Content and result items stop at 256 KiB, report the limit, and say where to continue. This includes explicit `max_bytes` values above the limit. `project_map` returns at most 2,000 entries (previously 20,000), `batch_tool_call` defaults to 128 KiB in total and allows 256 KiB (previously 1 and 8 MiB), and `compare_directories` diffs default to 128 KiB and allow 256 KiB (previously 256 KiB and 4 MiB). Any other result above 512 KiB returns `output_too_large`; completed writes are never reported as failed for this reason.
- Responses omit values that carry no information: ordinary encoding and truncation fields of reads; scores, times, and file types of `fuzzy_find` unless `verbose=true`; modification times, UTF-8 encodings, and the `general` risk category of `compare_directories`; and `text_search` diagnostics when only the result limit was reached.
- The server instructions are shorter.
- `text_search` without an index took 40% to 95% less time for 14 queries over 40 Rust crates, with the same matches.
- `find_definition`, `find_references`, and `read_symbol_body` read files on several threads and parse only those that contain the name. `text_search` opens each file up to 512 KiB once, and `workspace_stats` and `compare_directories` read files in parallel.
- npm packages are published with provenance statements. A release requires passing tests on `main` and a successful run of every native binary on its own platform.
- Updated Tantivy to 0.27.0 and Tree-sitter to 0.27.3. Existing content indexes remain usable.
- `compare_directories` pairs identical files before similar ones. Similar-content rename detection has a five-second budget; when it runs out, the response contains `rename_detection_complete: false` and a warning. Line diffs of very different files are approximate after 500 ms.
- `list_exports` limits one-line statement previews to 1 KiB, and returns only the first line of a JavaScript or TypeScript declaration instead of its whole body.
- A write to several paths outside the write roots returns one low-risk warning instead of one for each path. `edit_file` reports `replacements` only in `find_replace` mode, and `read_snippets` reports `batch_limit_applied` only on results that the limit cut.

### Security

- Files in an untrusted repository can no longer crash the server or exhaust its memory in these ways. Some short, invalid C, Java, and Objective-C files still make the parser use several hundred megabytes or more.
  - Symbol tools no longer overflow the stack on deeply nested source files. Symbol names are limited to 512 bytes, and qualified names keep their innermost segments within that limit.
  - `text_search` keeps only the matches it can return, instead of every match in scope.
  - `peek_archive` rejects tar entries with more than 4 MiB of long-name or PAX metadata.
  - Symbol tools stop parsing a file that needs far more steps than files of its size normally do. `find_definition`, `find_references`, and `read_symbol_body` then search it as text.
  - Nested glob alternates in ignore files and filters no longer overflow the stack, which the `globset` update resolves.
- Calls that time out or are cancelled now stop their file reads, archive scans, parsing, and comparisons. At most 32 tool calls run at the same time, and later calls wait. After the client disconnects, the server finishes the running calls, which their timeouts limit, and then exits within seconds even if work is stuck in a system call. Write tools still finish or roll back.
- On Windows, tools reject device and named-pipe paths, which could block a read forever.
- On Windows, read tools no longer open shares of other computers unless they belong to a declared workspace or write root. Opening one could send the user's credentials to a host named by repository content, also through a link in the repository. Previews with `dry_run=true` and the `reference_hints` of `move_file` follow the same rule. Shares of the same computer and of WSL are not affected.
- More files in the home directory are now critical-risk and require `acknowledge_risk=true`: credentials (for example `.npmrc`, `.netrc`, `.kube`, `.docker/config.json`), further shell, session, and login startup files, program directories (`.local/bin`, `.cargo/bin`), and settings that can start commands (for example `.gitconfig`, `.cargo/config.toml`, `.claude.json`, `.cursor/mcp.json`, and editor settings). The README lists the categories.
- The README now recommends a global installation or the native binary. `npx` can run code from a malicious project's `.npmrc` or `node_modules` before the server starts.
- Closed path spellings that let write tools change critical-risk targets, such as `.git`, `.ssh`, and shell profiles, without `acknowledge_risk=true`: whitespace around the path; relative paths when the server runs in the home directory without a write root; and, on Windows, trailing dots or spaces, `name::$INDEX_ALLOCATION` stream syntax, and local administrative shares such as `\\localhost\C$`. The risk check and the write now use the same resolved path.

### Fixed

- `find_definition` and `read_symbol_body` find declarations that they previously reported as missing with `complete: true`: TypeScript type aliases, abstract classes, generators, signatures, and namespaces; Go package constants, variables, and interface methods; C and C++ typedefs, prototypes, macros, globals, and aliases; Rust macros, unions, enum variants, and signatures; Swift type aliases; and fields, enum members, and constants in all languages that have them. `get_symbols` lists the new declarations but not the fields, members, and macros.
- `find_definition` no longer hides a Rust tuple or unit struct that has an `impl` block.
- Symbol tools read UTF-16 files, and `find_references` classifies matches correctly in files that start with a UTF-8 byte order mark. `find_references` searches source files past a NUL byte.
- `read_snippets` reports `complete: false` for a cut line that cannot be continued, and `workspace_stats` reports `line_counts_complete: false` when it cannot read a file.
- `find_references` finds names that start or end with punctuation, such as `$store`, `#private`, and `ok?`, and rejects an empty name.
- On Windows, replacing a file keeps its access control list, encryption, and named streams; previously the file took over the access rights of its directory. If the list cannot be kept, the file is not changed. On Unix, undoing a deletion and moving a file with `edit_files` keep the file's mode. Failures are reported as `permissions_preserved=false` or `streams_preserved=false`.
- Edits no longer damage bytes elsewhere in a file. Files that are not valid UTF-8 but start with a UTF-8 byte order mark are edited byte-exactly, malformed UTF-16 is refused with `lossy_encoding`, and an existing UTF-8 byte order mark stays at the start of the file.
- `convert_file_format` no longer records a history entry when the conversion fails, and stops if the file changed in the meantime.
- A damaged index no longer ends the server at every start. The server detects that an earlier process ended while it used the index, or that the file is invalid, and builds the index again.
- Servers that run at the same time no longer overwrite each other's index decisions in `workspaces.json`, and an automatic decision no longer replaces a decline.
- Refreshing a content zone removes the text of files that were deleted, renamed, or ignored since the last refresh. A file that cannot be read no longer blocks the zone.
- `workspace_index(action="enable")` reports insufficient disk space instead of `scheduled`. The free space that must remain is now 5 GiB (`CODELOUPE_MCP_INDEX_MIN_FREE_BYTES`) without the additional limit of 10% of the volume, which disabled indexing on large disks.
- `workspace_index(action="disable")` waits up to five seconds for a running refresh before it deletes the index, and index garbage collection deletes only directories that contain an index.
- `text_search` reports `index_complete: false` when it did not use an index.
- In `text_search`, `$` matches at the end of CRLF lines, spaces at the end of a query are kept, and a query that contains a line break returns an error instead of no matches. `files_skipped_binary` counts files that were not searched past a NUL byte.
- `text_search` and `find_references` return the same matches on every call for a file with a NUL byte after its first 64 KiB. They previously depended on the files searched before it.
- The `transfer` operation of `edit_files` rejects files with CR characters without LF, in which it could move other lines than `read_file_range` showed.
- File names with line breaks or backticks no longer change the structure of `compare_directories` Markdown reports.
- `workspace_stats` no longer misses some of the largest files, and orders equal entries by name.
- `text_search` with a content index leaves out files that became ignored after they were indexed.
- `read_file_range` with `start_byte` no longer drops characters of Windows-1252 files or adds an empty line where a range ends inside a CRLF line break. With `json_pointer`, large numbers keep all of their digits.
- `read_symbol_body` returns at most 100 candidates for an ambiguous name.
- `copy_file` keeps named NTFS streams, for example the mark of downloaded files. Undoing a deletion reports `streams_preserved=false` if the file had such streams.
- A timeout suggests directories inside the requested scope, and for write tools says that the change may still be completed. Values above a limit return `invalid_argument` instead of `too_large`.
- `list_exports` finds CommonJS exports, Swift declarations with attributes on earlier lines, and Swift type aliases. It names every variable of a JavaScript or TypeScript declaration, including destructured ones, and qualifies the exports of a namespace.
- `list_exports` and `list_imports` report a missing file as missing instead of as an unsupported extension.
- `edit_files` names the missing or mismatched hash field of an operation.
- `edit_files` returns paths relative to `root` also for paths below a directory link or with a short Windows name such as `RUNNER~1`.
- Search tools accept paths that contain brackets, such as `app/[id]`, and Windows paths that start with `\\?\`.
- Writing through a symbolic link to a file changes the file instead of replacing the link.
- Files whose names have nearly the maximum length can be written, and on Windows also files whose paths are longer than 260 characters.
- A line of input that is neither JSON nor a message header, such as `error: x` or `my-app: started`, no longer makes the server wait for the rest of a message.
- Reading a long `tail` no longer keeps all of its lines in memory.
- A line on standard input that is not a message no longer swallows the next message.
- Compact and Markdown `text_search` output now includes the lines requested with `context_lines`, and Markdown `compare_directories` output includes the diffs requested with `include_content_diff`. Control characters in search results no longer reach plain-text output.
- Tools no longer return outdated results from the path index as complete. Before each use, the index compares directory times with the file system and reads changed directories again, including after changes to `.gitignore` or `.ignore` and after one directory was replaced by another with the same time. If it cannot catch up within ten seconds, the tool reads the file system instead. This affects `fuzzy_find`, `project_map`, `workspace_stats`, and, in workspaces with more than 50,000 files, the symbol tools.
- `fuzzy_find` globs such as `foo*` now also match `foobar` when an index exists, and ignored or hidden search paths are read from the file system.
- Workspaces approved with `--workspace` or an environment variable are now scanned again when their index is older than one hour. Previously this happened only at startup.
- On Linux and macOS, standard file URIs such as `file:///home/user/project` now resolve to absolute paths. Previously the leading `/` was lost, so workspace roots sent by MCP clients were ignored and tools given a file URI used a path relative to the workspace, where write tools could create files.
- Updated `zip` to 9.10.1 and refreshed locked dependencies to resolve published RustSec advisories, including those affecting `serde_json`, `tokio`, `url`, `ctutils`, and `zstd`. `peek_archive` still lists ZIP entries with CP437 or invalid UTF-8 names.

## [1.1.3] - 2026-10-14

### Added

- Added `copy_file` and `move_file` for regular files, with no-overwrite defaults, hash preconditions, dry-run previews, and undo history. `move_file` can return bounded lexical reference hints within an explicit search scope, including in dry-run.
- Added `diff_files` to compare text files, supplied content, or the before/after snapshots of a history entry, with bounded output and explicit truncation.
- Extended `edit_files` with ordered `edit`, `create`, `delete`, `copy`, `move`, `transfer`, and `mkdir` operations. Virtual preflight supports creating a directory, moving a file into it, and editing that file in one change set.

### Changed

- CI explicitly executes the three Linux integration tests requiring cross-device storage or seccomp syscall failures, including combined permission/fallback cases and negative controls. Audit warnings now fail CI.
- Release metadata now uses `Cargo.toml` as its version source. `npm --prefix packages/npm run version:sync` synchronizes Rust, npm, native packages, and MCP metadata; CI checks drift without modifying files.
- Added `dry_run` previews and `change_set_id` for multi-file edits. Grouped undo checks every tracked path before restoring any path, removes tracked directory children first, and rejects directories containing entries outside the group. History remains bounded and process-local.
- Undoing one entry from a multi-entry group now requires `allow_partial=true`; use `change_set_id` to undo the complete group.
- Added `expected_hash` for `create_file overwrite=true` and documented a preview/apply/grouped-undo workflow for lexical symbol renames. Reconnect MCP clients after upgrading to load the new tools and extended schemas.

### Fixed

- Removed unmaintained `bincode` from the metadata cache, updated `memmap2` to 0.9.11, and selected the maintained LRU 0.18.5 implementation through a compatibility adapter for Tantivy 0.26.2. LMDB metadata rebuilds as JSON in separate versioned databases while preserving legacy records for older servers.
- Prevented new-file publication from overwriting a destination created by another process after preflight. Native no-replace rename and hard links fall back to exclusive creation on Unix filesystems that do not support them; non-atomic new-file publication is reported.
- Create Unix replacement and transfer files with the desired permission mode before writing bytes, so a denied chmod retains that mode or a narrower mode rather than broader default permissions. Permission restoration remains best-effort and reports `permissions_preserved=false` when it fails.
- Preserve the source syntax baseline through copy/move operations, allowing unchanged JSONC and files with preexisting parse errors. Fixed Unicode case-only file renames on case-insensitive filesystems and structured transfer error reporting.

## [1.1.2] - 2026-10-01

### Fixed

- The Windows npm launcher now runs a versioned copy of the native binary from `%LOCALAPPDATA%\codeloupe-mcp\runtime`, so `npx -y @ndhkaeru/codeloupe-mcp@latest` upgrades no longer fail with `EBUSY` or leave npm temp directories behind while another MCP session is still running the server. Unused copies are pruned after a day; `CODELOUPE_MCP_RUNTIME_COPY=0` restores direct execution and `CODELOUPE_MCP_RUNTIME_DIR` relocates the copies.
- Report index-budget rejections (`too_large` and `disk_budget`) before a metadata refresh becomes idle, so health checks cannot observe a stale `indexing` candidate after the scan fails. Regression tests now wait for both states to settle and include server diagnostics on timeout.

## [1.1.1] - 2026-09-30

### Security

- Critical-risk writes now stop before mutation and return `risk_confirmation_required`; callers must retry with `acknowledge_risk=true`. Low, medium, and high-risk writes still proceed with warnings.
- Junction/symlink warnings include the canonical target, and critical-path hash mismatch errors no longer expose `actual_hash`.

### Fixed

- Bounded default line/tail reads to 64 KiB with byte continuations for oversized lines, and reject byte limits too small to advance a UTF-8 continuation.
- Added a validated singular `path` alias for plural-path tools, immediate CLI `--help`/`--version`, definition marking in `find_references`, correct directory-link representation in `project_map`, and source-checkout gating for the npm launcher fallback.
- Reject binary files in single-file editing/conversion, require an explicit whole-file replace mode, and bound JSON-pointer reads to 64 KiB.
- Restore declaration prefixes for JavaScript/TypeScript variable functions in symbol signatures and bodies, expand import/export support, and clarify invalid-argument errors and search diagnostics.

### Distribution

- Split npm native binaries into six OS/CPU-specific optional packages so the launcher installation downloads only the current platform, with a packed-install E2E check for launcher resolution.
- Switched Linux release targets from glibc-linked GNU binaries to static musl binaries for older distributions and Alpine compatibility.

## [1.1.0] - 2026-09-29

### Breaking Changes

- Compact tool responses now omit redundant success flags, messages, aliases, default-valued metadata, and repeated absolute roots. Consumers that parsed the previous verbose payloads must use the documented compact fields instead.
- Search, symbol, comparison, history, batch, and write responses use consistent root-relative paths and nested diagnostics. Several legacy top-level counters and path aliases were removed.
- Successful file mutations use a shared compact contract built around `path`, `history_entry_id`, and `sha256_after`, plus operation-specific fields.
- Failed write-tool responses use the canonical nested `error` object and omit legacy top-level `success`, `error_code`, `message`, and `reason` fields.
- `tools/list` schemas are compact but retain validation constraints. MCP clients must reconnect after upgrading to load new parameters such as `include_hidden` and `include_ignored`.

### Added

- Added `search_workspace` for concurrent path, symbol-definition, and text search with independent completeness and strategy metadata.
- Added consistent `include_ignored` and `include_hidden` support across discovery, search, symbol, and workspace-stat tools, with zero-result guidance and bounded excluded-file counts.
- Added MCP client Roots support: the server sends `roots/list` after initialization, refreshes on `notifications/roots/list_changed`, and replaces only the dynamic roots from that capability.
- Added warning-only write classification with short `low`, `medium`, `high`, and `critical` risk messages based on the target path.
- Added resumable byte-window reads for oversized lines, expanded AST-aware symbol support, transactional multi-file edits, bounded undo history, hash preconditions, JSON validation, and workspace index lifecycle controls.

### Security

- Separated indexing approval from write authorization and restricted implicit write roots to project-like directories rather than home or filesystem roots.
- Replaced path-policy blocks and write elicitation with the `warning_only` scope. `.git`, sensitive home paths, operating-system directories, configured sensitive patterns, and canonical symlink/junction escapes now emit high or critical warnings instead of `path_blocked`; filesystem permissions still apply.
- Hardened JSON-RPC framing, initialization lifecycle, cancellation, archive reads, scan budgets, disk budgets, path normalization, and workspace boundary enforcement.

### Fixed

- Corrected stale fuzzy-find metadata, long-line continuations, root-search thresholds, index-advice telemetry, ignored/hidden coverage reporting, Windows index removal, UTF-16 preservation, glob consistency, content-index refresh behavior, and large-file search/read correctness.
- Reduced repeated response data while preserving completeness, truncation, fallback, and error evidence needed by agents.

## [1.0.0] - 2026-07-09

- Initial public release.
