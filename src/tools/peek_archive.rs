use anyhow::{Context, Result};
use flate2::read::GzDecoder;
use serde_json::{Value, json};
use std::cell::Cell;
use std::io::Read;
use std::rc::Rc;

use crate::limits::MAX_IN_MEMORY_TEXT_FILE_BYTES;

const MAX_INNER_FILE_BYTES: usize = MAX_IN_MEMORY_TEXT_FILE_BYTES as usize;
const MAX_LISTED_ENTRIES: usize = 1_000;
const MAX_ENTRY_METADATA_BYTES: u64 = 4 * 1024 * 1024;

/// Limits how far a tar archive may read before the next entry is returned.
///
/// The tar crate loads long names and PAX records into memory without a limit, so a small
/// compressed archive could otherwise request gigabytes. File data that is only skipped
/// does not count, because [`TarLimit::allow_entry`] adds the size of each entry.
#[derive(Clone)]
struct TarLimit {
    position: Rc<Cell<u64>>,
    limit: Rc<Cell<u64>>,
}

struct LimitedTarReader<R> {
    inner: R,
    bounds: TarLimit,
}

impl TarLimit {
    fn new() -> Self {
        Self {
            position: Rc::new(Cell::new(0)),
            limit: Rc::new(Cell::new(MAX_ENTRY_METADATA_BYTES)),
        }
    }

    fn allow_entry<R: Read>(&self, entry: &tar::Entry<'_, R>) -> std::io::Result<()> {
        // The size of a sparse entry includes holes that are not stored in the archive.
        let stored = if entry.header().entry_type().is_gnu_sparse() {
            entry.header().entry_size()?
        } else {
            entry.size()
        };
        self.limit.set(
            self.position
                .get()
                .saturating_add(stored)
                .saturating_add(MAX_ENTRY_METADATA_BYTES),
        );
        Ok(())
    }
}

impl<R: Read> Read for LimitedTarReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        crate::cancellation::check()?;
        let remaining = self
            .bounds
            .limit
            .get()
            .saturating_sub(self.bounds.position.get());
        if remaining == 0 && !buffer.is_empty() {
            return Err(std::io::Error::other(format!(
                "archive entry metadata is larger than {MAX_ENTRY_METADATA_BYTES} bytes"
            )));
        }
        let length = buffer
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        let read = self.inner.read(&mut buffer[..length])?;
        self.bounds
            .position
            .set(self.bounds.position.get().saturating_add(read as u64));
        Ok(read)
    }
}

fn normalize_archive_entry_path(raw: &str) -> String {
    raw.replace('\\', "/").trim_start_matches("./").to_string()
}

fn zip_entry_name<R: Read>(file: &zip::read::ZipFile<'_, R>) -> String {
    // `name` decodes UTF-8 or CP437 and fails on invalid data; keep such entries listable.
    match file.name() {
        Ok(name) => normalize_archive_entry_path(&name),
        Err(_) => normalize_archive_entry_path(&String::from_utf8_lossy(file.name_raw())),
    }
}

pub fn schema() -> Value {
    json!({
        "name": "peek_archive",
        "title": "Peek archive",
        "description": "List up to 1000 archive entries or read one file of at most 10 MiB without extracting it. Use for source bundles or release artifacts; prefer inner_path for targeted reads.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "archive_path": { "type": "string" },
                "path": { "type": "string", "description": "Alias for archive_path; do not pass both." },
                "inner_path": { "type": "string" }
            },
            "oneOf": [{ "required": ["archive_path"] }, { "required": ["path"] }]
        }
    })
}

pub async fn execute(args: &Value) -> Result<Value> {
    let archive_path_str = args
        .get("archive_path")
        .and_then(|v| v.as_str())
        .context("Missing archive_path")?;
    let inner_path_opt = args
        .get("inner_path")
        .and_then(|v| v.as_str())
        .map(normalize_archive_entry_path);

    let archive_path = crate::common::resolve_tool_path(archive_path_str);
    if !archive_path.exists() || !archive_path.is_file() {
        return Err(anyhow::anyhow!(
            "Archive file does not exist: {}",
            archive_path_str
        ));
    }

    let ext = archive_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let is_zip = ext == "zip" || ext == "jar" || ext == "apk";
    let is_tar_gz = archive_path_str.ends_with(".tar.gz") || archive_path_str.ends_with(".tgz");
    let is_tar = ext == "tar";

    if is_zip {
        let file = crate::cancellation::open_file(&archive_path)?;
        let mut archive = zip::ZipArchive::new(file)?;

        if let Some(inner_path) = inner_path_opt {
            let mut file_in_zip = if let Ok(file) = archive.by_name(&inner_path) {
                file
            } else {
                let mut matched_index = None;
                for i in 0..archive.len() {
                    if let Ok(file) = archive.by_index(i)
                        && zip_entry_name(&file) == inner_path
                    {
                        matched_index = Some(i);
                        break;
                    }
                }

                let index = matched_index
                    .context(format!("File {} not found inside archive", inner_path))?;
                archive.by_index(index)?
            };
            let buffer = read_limited_entry(&mut file_in_zip)?;

            let (content, enc) = crate::tools::read_file::decode_fuzzy(&buffer);

            Ok(json!({
                "archive": archive_path_str,
                "inner_file": inner_path,
                "encoding": enc,
                "content": content
            }))
        } else {
            let total_entries = archive.len();
            let mut entries = Vec::new();
            for i in 0..total_entries.min(MAX_LISTED_ENTRIES) {
                if let Ok(file) = archive.by_index(i) {
                    entries.push(json!({
                        "name": zip_entry_name(&file),
                        "size_bytes": file.size(),
                        "is_dir": file.is_dir()
                    }));
                }
            }
            Ok(json!({
                "archive": archive_path_str,
                "entries": entries,
                "entries_returned": entries.len(),
                "entries_complete": total_entries <= MAX_LISTED_ENTRIES,
                "total_entries": total_entries
            }))
        }
    } else if is_tar || is_tar_gz {
        let file = crate::cancellation::open_file(&archive_path)?;

        // Box the streams so the match arms return a single type.
        let reader: Box<dyn Read> = if is_tar_gz {
            Box::new(GzDecoder::new(file))
        } else {
            Box::new(file)
        };

        let bounds = TarLimit::new();
        let mut archive = tar::Archive::new(LimitedTarReader {
            inner: reader,
            bounds: bounds.clone(),
        });

        if let Some(inner_path) = inner_path_opt {
            let mut buf = Vec::new();
            let mut found = false;

            for entry in archive.entries()? {
                let mut entry = entry?;
                bounds.allow_entry(&entry)?;
                let entry_name = normalize_archive_entry_path(&entry.path()?.to_string_lossy());
                if entry_name == inner_path {
                    buf = read_limited_entry(&mut entry)?;
                    found = true;
                    break;
                }
            }

            if !found {
                return Err(anyhow::anyhow!(
                    "File {} not found inside archive",
                    inner_path
                ));
            }

            let (content, enc) = crate::tools::read_file::decode_fuzzy(&buf);

            Ok(json!({
                "archive": archive_path_str,
                "inner_file": inner_path,
                "encoding": enc,
                "content": content
            }))
        } else {
            let mut entries = Vec::new();
            let mut entries_complete = true;
            for entry in archive.entries()? {
                if entries.len() >= MAX_LISTED_ENTRIES {
                    entries_complete = false;
                    break;
                }
                let entry = entry?;
                bounds.allow_entry(&entry)?;
                entries.push(json!({
                    "name": normalize_archive_entry_path(&entry.path()?.to_string_lossy()),
                    "size_bytes": entry.header().size()?,
                    "is_dir": entry.header().entry_type().is_dir()
                }));
            }
            Ok(json!({
                "archive": archive_path_str,
                "entries": entries,
                "entries_returned": entries.len(),
                "entries_complete": entries_complete,
                "total_entries": if entries_complete { json!(entries.len()) } else { Value::Null }
            }))
        }
    } else {
        Err(anyhow::anyhow!(
            "Unsupported archive format. Supported formats: .zip, .tar, .tar.gz"
        ))
    }
}

fn read_limited_entry(reader: &mut impl Read) -> Result<Vec<u8>> {
    let mut buffer = Vec::new();
    reader
        .take((MAX_INNER_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buffer)?;
    if buffer.len() > MAX_INNER_FILE_BYTES {
        return Err(anyhow::anyhow!("Inner file is too large (> 10 MiB)"));
    }
    Ok(buffer)
}
