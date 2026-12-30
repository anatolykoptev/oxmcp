// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use oxmcp_vfs::{MAX_TOOL_INPUT, ToolStatus};
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// An error in the portable argument and result exchange.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolError {
    InvalidFrame,
    BudgetExceeded,
    InputTooLarge,
    AlreadyRun,
    NotReady,
}

/// The status a RUN reports. Only a caller that asked for the extended statuses
/// (RUN_EXT) is told that a result is an MCP content array; any other caller
/// sees it as the JSON success it has always been.
pub(crate) fn status_code(status: ToolStatus, extended: bool) -> i32 {
    match status {
        ToolStatus::Json => RUN_SUCCEEDED,
        ToolStatus::Content if extended => RUN_CONTENT,
        ToolStatus::Content => RUN_SUCCEEDED,
        ToolStatus::Error => RUN_FAILED,
        ToolStatus::Text => RUN_TEXT,
    }
}

pub const FRAME: usize = 4096;
const HEADER: usize = 4;
pub(crate) const PAYLOAD: usize = FRAME - HEADER;
// A zero RUN result comes from a daemon that does not report tool status.
pub const RUN_SUCCEEDED: i32 = 1;
pub const RUN_FAILED: i32 = 2;
// NEXT still returns compact JSON. Decode the string before printing it.
pub const RUN_TEXT: i32 = 3;
// The JSON result is the `content` array of an MCP result. Only RUN_EXT reports it.
pub const RUN_CONTENT: i32 = 4;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
pub(crate) fn is_final_status(status: i32) -> bool {
    matches!(status, RUN_SUCCEEDED | RUN_FAILED | RUN_TEXT | RUN_CONTENT)
}
// A successful result larger than this is saved to a file instead of stdout.
pub const SPILL_BYTES: usize = 16 * 1024;
const SPILL_HEAD: usize = 1024;
// An image or audio block keeps its base64 data inline up to this many characters.
const MEDIA_DATA_MAX: usize = 1024;
// Available even when all buffered bytes are reserved.
pub(crate) const INVALID_ARGUMENTS: &[u8] = br#"{"error":{"message":"expected a JSON object"}}"#;

fn fill_frame(frame: &mut [u8], data: &[u8]) {
    frame[..HEADER].copy_from_slice(&(data.len() as u32).to_le_bytes());
    frame[HEADER..HEADER + data.len()].copy_from_slice(data);
}

pub(crate) fn frame(data: &[u8]) -> [u8; FRAME] {
    let mut frame = [0; FRAME];
    fill_frame(&mut frame, data);
    frame
}

pub(crate) fn payload(frame: &[u8]) -> Result<&[u8], ProtocolError> {
    let header = frame.get(..HEADER).ok_or(ProtocolError::InvalidFrame)?;
    let len = u32::from_le_bytes(header.try_into().unwrap()) as usize;
    if len > PAYLOAD {
        return Err(ProtocolError::InvalidFrame);
    }
    frame[HEADER..]
        .get(..len)
        .ok_or(ProtocolError::InvalidFrame)
}

#[derive(Clone, Debug, Default)]
pub struct ByteBudget(Option<Arc<Semaphore>>);

impl ByteBudget {
    /// Share a byte limit across buffered arguments and results on multiple opens.
    pub fn with_byte_limit(limit: usize) -> Self {
        Self(Some(Arc::new(Semaphore::new(limit))))
    }

    pub(crate) fn reserve(
        &self,
        bytes: usize,
    ) -> Result<Option<OwnedSemaphorePermit>, ProtocolError> {
        self.0
            .as_ref()
            .map(|budget| {
                budget
                    .clone()
                    .try_acquire_many_owned(
                        bytes
                            .try_into()
                            .map_err(|_| ProtocolError::BudgetExceeded)?,
                    )
                    .map_err(|_| ProtocolError::BudgetExceeded)
            })
            .transpose()
    }
}

#[derive(Debug, Default)]
pub(crate) struct BufferedInput {
    bytes: Box<[u8]>,
    len: usize,
    permit: Option<OwnedSemaphorePermit>,
}

fn input_layout(
    len: usize,
    capacity: usize,
    added: usize,
) -> Result<(usize, usize), ProtocolError> {
    let end = len + added;
    if end > MAX_TOOL_INPUT {
        return Err(ProtocolError::InputTooLarge);
    }
    let capacity = if end > capacity {
        end.max(capacity * 2).min(MAX_TOOL_INPUT)
    } else {
        capacity
    };
    Ok((end, capacity))
}

impl BufferedInput {
    pub(crate) fn append(
        &mut self,
        bytes: &[u8],
        budget: &ByteBudget,
    ) -> Result<(), ProtocolError> {
        let (end, capacity) = input_layout(self.len, self.bytes.len(), bytes.len())?;
        if capacity > self.bytes.len() {
            // Account for both buffers while copying into the larger allocation.
            let permit = budget.reserve(capacity)?;
            let mut buffer = vec![0; capacity].into_boxed_slice();
            buffer[..self.len].copy_from_slice(self.as_slice());
            self.bytes = buffer;
            self.permit = permit;
        }
        self.bytes[self.len..end].copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// State belongs to a single open file description. Only RUN may dispatch a remote call.
#[derive(Debug)]
pub(crate) enum Call {
    Input(BufferedInput),
    Running,
    Output {
        bytes: Vec<u8>,
        offset: usize,
        _permit: Option<OwnedSemaphorePermit>,
    },
    Done,
}

impl Call {
    pub(crate) fn append(&mut self, data: &[u8], budget: &ByteBudget) -> Result<(), ProtocolError> {
        let Self::Input(input) = self else {
            return Err(ProtocolError::AlreadyRun);
        };
        input.append(payload(data)?, budget)
    }

    pub(crate) fn begin(&mut self) -> Result<BufferedInput, ProtocolError> {
        let Self::Input(input) = self else {
            return Err(ProtocolError::AlreadyRun);
        };
        let bytes = std::mem::take(input);
        *self = Self::Running;
        Ok(bytes)
    }

    pub(crate) fn finish(
        &mut self,
        bytes: Vec<u8>,
        budget: &ByteBudget,
    ) -> Result<(), ProtocolError> {
        // The remote call has already run, even if there is no room for its output.
        *self = Self::Done;
        let permit = budget.reserve(bytes.capacity())?;
        *self = Self::Output {
            bytes,
            offset: 0,
            _permit: permit,
        };
        Ok(())
    }

    pub(crate) fn next(&mut self) -> Result<Vec<u8>, ProtocolError> {
        let (bytes, offset) = match self {
            Self::Output { bytes, offset, .. } => (bytes, offset),
            Self::Done => return Ok(vec![0; FRAME]),
            _ => return Err(ProtocolError::NotReady),
        };
        let end = (*offset + PAYLOAD).min(bytes.len());
        let mut result = vec![0; FRAME];
        fill_frame(&mut result, &bytes[*offset..end]);
        if end == bytes.len() {
            *self = Self::Done;
        } else {
            *offset = end;
        }
        Ok(result)
    }
}

// Peel the leading output flags off the helper arguments a generated script passes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn split_output_flags(mut args: &[OsString]) -> (bool, bool, &[OsString]) {
    let mut pretty = false;
    let mut spill = true;
    while let Some((flag, rest)) = args.split_first() {
        if flag == "--pretty" {
            pretty = true;
            args = rest;
        } else if flag == "--no-spill" {
            spill = false;
            args = rest;
        } else {
            break;
        }
    }
    (pretty, spill, args)
}

/// Write a result using the common CLI format and return its success status.
/// A failed call writes its result to `err`, so `out` stays empty and a pipeline
/// cannot mistake the error for data. A failed result whose content holds only
/// text blocks prints those texts on `err`. With `spill` set, image and audio
/// blocks whose base64 data is longer than MEDIA_DATA_MAX go to files and are
/// replaced by their path and size. A successful result larger than SPILL_BYTES
/// is saved to a file in the temporary directory and only its path, size and
/// first SPILL_HEAD bytes go to `out`, when `spill` is set.
pub fn write_result(
    bytes: &[u8],
    pretty: bool,
    spill: bool,
    status: i32,
    out: impl Write,
    err: impl Write,
) -> Result<bool> {
    let (delivered, saved) = write_result_searching(bytes, pretty, spill, status, None, out, err)?;
    saved.keep();
    Ok(delivered)
}

// Without `spill`, a large result stays inline and no file is written.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
pub(crate) fn render_with_spill(
    bytes: &[u8],
    status: i32,
    search: Option<Search>,
    spill: bool,
) -> Result<(Vec<u8>, Saved)> {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let (delivered, saved) =
        write_result_searching(bytes, false, spill, status, search, &mut out, &mut err)?;
    if !delivered {
        let message = String::from_utf8_lossy(&err);
        bail!("{}", message.strip_suffix('\n').unwrap_or(&message));
    }
    if status == RUN_TEXT {
        return Ok((out, saved));
    }
    out.truncate(out.strip_suffix(b"\n").map_or(out.len(), <[u8]>::len));
    Ok((out, saved))
}

pub(crate) struct Search {
    pub(crate) terms: String,
    pub(crate) explicit: bool,
}

// Empty terms select section excerpts. Only explicit searches may shorten inline text.
// The caller keeps the returned files once the result reaches its reader.
pub(crate) fn write_result_searching(
    bytes: &[u8],
    pretty: bool,
    spill: bool,
    status: i32,
    query: Option<Search>,
    out: impl Write,
    err: impl Write,
) -> Result<(bool, Saved)> {
    static NEXT_SUFFIX: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir();
    let mut files = SpillFiles::new(&dir, &NEXT_SUFFIX);
    files.query = query;
    write_result_in(files, bytes, pretty, spill, status, out, err)
}

fn write_result_in(
    mut files: SpillFiles,
    bytes: &[u8],
    pretty: bool,
    spill: bool,
    status: i32,
    out: impl Write,
    err: impl Write,
) -> Result<(bool, Saved)> {
    // The files are removed on any early return and handed back once the result is rendered.
    let delivered = render_result(&mut files, bytes, pretty, spill, status, out, err)?;
    Ok((delivered, files.keep()))
}

fn render_result(
    files: &mut SpillFiles,
    bytes: &[u8],
    pretty: bool,
    spill: bool,
    status: i32,
    mut out: impl Write,
    mut err: impl Write,
) -> Result<bool> {
    if status == RUN_TEXT {
        let text: String = serde_json::from_slice(bytes).context("invalid text tool result")?;
        return print_or_spill(files, text.as_bytes(), "txt", spill, &mut out);
    }
    let success = match status {
        RUN_SUCCEEDED | RUN_CONTENT => Some(true),
        RUN_FAILED => Some(false),
        _ => None,
    };
    let media = spill && status == RUN_CONTENT;
    if let (false, Some(success)) = (pretty, success) {
        // A daemon that reports status has already serialized compact JSON.
        let mut rendered = Vec::with_capacity(bytes.len() + 1);
        rendered.extend_from_slice(bytes);
        rendered.push(b'\n');
        if success {
            if media {
                let mut result: Value =
                    serde_json::from_slice(bytes).context("invalid tool result")?;
                if spill_media_blocks(files, &mut result)? {
                    rendered.clear();
                    serde_json::to_writer(&mut rendered, &result)?;
                    rendered.push(b'\n');
                }
            }
            return print_or_spill(files, &rendered, "json", spill, &mut out);
        }
        // Parsing only classifies the failure; bytes that do not parse, or that
        // are not a text-only error, print exactly as the daemon serialized them.
        if let Ok(result) = serde_json::from_slice::<Value>(bytes)
            && let Some(text) = text_only_error(&result)
        {
            err.write_all(text.as_bytes())?;
            err.write_all(b"\n")?;
            err.flush()?;
            return Ok(false);
        }
        err.write_all(&rendered)?;
        err.flush()?;
        return Ok(false);
    }
    let mut result: Value = serde_json::from_slice(bytes).context("invalid tool result")?;
    if success.is_none() {
        ensure!(result.is_object(), "expected a result object");
    }
    let success =
        success.unwrap_or_else(|| result["isError"] != true && result.get("error").is_none());
    if media {
        spill_media_blocks(files, &mut result)?;
    }
    let mut rendered = Vec::new();
    if pretty {
        serde_json::to_writer_pretty(&mut rendered, &result)?;
    } else {
        serde_json::to_writer(&mut rendered, &result)?;
    }
    rendered.push(b'\n');
    if success {
        print_or_spill(files, &rendered, "json", spill, &mut out)
    } else if let Some(text) = text_only_error(&result) {
        err.write_all(text.as_bytes())?;
        err.write_all(b"\n")?;
        err.flush()?;
        Ok(false)
    } else {
        err.write_all(&rendered)?;
        err.flush()?;
        Ok(false)
    }
}

fn media_extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        _ => "bin",
    }
}

// Replace the large image and audio blocks of an MCP content array by their file
// path and size. The caller knows from the daemon's status that the value is a
// content array. Every block is decoded before the first file is written, so a
// bad block leaves no file behind. Returns whether a block was replaced.
fn spill_media_blocks(files: &mut SpillFiles, result: &mut Value) -> Result<bool> {
    let Some(items) = result.as_array_mut() else {
        return Ok(false);
    };
    let mut decoded = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if !matches!(
            item.get("type").and_then(Value::as_str),
            Some("image" | "audio")
        ) {
            continue;
        }
        let (Some(data), Some(mime)) = (
            item.get("data").and_then(Value::as_str),
            item.get("mimeType").and_then(Value::as_str),
        ) else {
            continue;
        };
        if data.len() <= MEDIA_DATA_MAX {
            continue;
        }
        let bytes = STANDARD
            .decode(data)
            .with_context(|| format!("decoding the base64 data of content block {index}"))?;
        decoded.push((index, media_extension(mime), bytes));
    }
    let mut next = files.start;
    for (index, extension, bytes) in &decoded {
        let path = files.save(extension, &mut next, bytes)?;
        let block = items[*index]
            .as_object_mut()
            .expect("an image or audio block is an object");
        block.remove("data");
        block.insert("path".into(), Value::String(path.display().to_string()));
        block.insert("bytes".into(), Value::from(bytes.len()));
    }
    Ok(!decoded.is_empty())
}

// The text of a failed result whose content is only unannotated text blocks and
// that carries no structured content, joined by one newline.
fn text_only_error(result: &Value) -> Option<String> {
    if result["isError"] != true {
        return None;
    }
    if result
        .get("structuredContent")
        .is_some_and(|value| !value.is_null())
    {
        return None;
    }
    let content = result.get("content")?.as_array()?;
    if content.is_empty() {
        return None;
    }
    let mut texts = Vec::with_capacity(content.len());
    for block in content {
        let block = block.as_object()?;
        if block.get("type").and_then(Value::as_str) != Some("text")
            || block.contains_key("annotations")
        {
            return None;
        }
        texts.push(block.get("text")?.as_str()?);
    }
    Some(texts.join("\n"))
}

/// Saved files whose paths have not reached their reader yet. Dropping them
/// removes them; `keep` ends their ownership once the result is delivered.
#[derive(Debug, Default)]
pub(crate) struct Saved(Vec<PathBuf>);

// The response writer owns the final list, even when a group used worker threads.
// Tests must never derive a path to delete by parsing a human-readable preview.
#[cfg(test)]
thread_local! {
    static DELIVERED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn check_delivery<'a>(notice: &'a str, expected: &str) -> &'a str {
    let (path, rest) = DELIVERED.with_borrow_mut(|paths| {
        let (index, rest) = paths
            .iter()
            .enumerate()
            .find_map(|(i, path)| {
                let prefix = format!(
                    "result saved to {} ({} bytes). ",
                    path.display(),
                    expected.len()
                );
                notice.strip_prefix(&prefix).map(|rest| (i, rest))
            })
            .expect("the reply must refer to a file delivered by this test");
        (paths.swap_remove(index), rest)
    });
    assert!(path.symlink_metadata().unwrap().is_file());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    std::fs::remove_file(path).unwrap();
    rest
}

#[cfg(test)]
pub(crate) fn check_discard(notice: &str, bytes: usize) {
    let (path, _) = notice
        .strip_prefix("result saved to ")
        .unwrap()
        .split_once(&format!(" ({bytes} bytes). "))
        .unwrap();
    assert!(!Path::new(path).try_exists().unwrap());
}

impl Saved {
    #[cfg(any(target_os = "linux", target_os = "macos", test))]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn keep(mut self) {
        #[cfg(test)]
        DELIVERED.with_borrow_mut(|paths| paths.extend(self.0.iter().cloned()));
        self.0.clear();
    }

    #[cfg(any(target_os = "linux", target_os = "macos", test))]
    pub(crate) fn absorb(&mut self, mut other: Saved) {
        self.0.append(&mut other.0);
    }
}

impl Drop for Saved {
    fn drop(&mut self) {
        for path in &self.0 {
            // The call has already failed and reports its own error.
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The files one result writes. They are removed unless the result is
/// delivered, so a result that fails on any step leaves no file whose path
/// was never printed; `keep` hands them to the caller for that decision.
/// The files of earlier results stay, so a result starts its names at `counter`,
/// past the names they used, and `keep` leaves `counter` past its own.
struct SpillFiles<'a> {
    dir: &'a Path,
    created: Saved,
    counter: &'a AtomicU32,
    start: u32,
    used: u32,
    query: Option<Search>,
    #[cfg(windows)]
    volume_flags: fn(&std::fs::File) -> io::Result<u32>,
}

impl<'a> SpillFiles<'a> {
    fn new(dir: &'a Path, counter: &'a AtomicU32) -> Self {
        let start = counter.load(Ordering::Relaxed);
        Self {
            dir,
            created: Saved::default(),
            counter,
            start,
            used: start,
            query: None,
            #[cfg(windows)]
            volume_flags: crate::windows::security::volume_flags,
        }
    }

    /// A finished helper leaves its file behind, so a reused process id finds the
    /// name taken; the next free suffix is used instead of failing the call. `next`
    /// is the first suffix to try and moves past the one used, so the files of one
    /// result never search from the start again; only a run of taken names fails.
    fn save(&mut self, extension: &str, next: &mut u32, bytes: &[u8]) -> Result<PathBuf> {
        const TAKEN_LIMIT: u32 = 64;
        #[cfg(windows)]
        let options = crate::windows::security::SpillOptions::new()?;
        #[cfg(not(windows))]
        let options = {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            options
        };
        let pid = std::process::id();
        for _ in 0..TAKEN_LIMIT {
            let path = self
                .dir
                .join(format!("oxmcp-result-{pid}-{next}.{extension}"));
            *next += 1;
            self.used = self.used.max(*next);
            match options.open(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                result => {
                    let mut file =
                        result.with_context(|| format!("creating {}", path.display()))?;
                    self.created.0.push(path.clone());
                    // Register the empty file for cleanup before checking the
                    // actual volume, which may ignore security descriptors.
                    #[cfg(windows)]
                    crate::windows::security::require_persistent_acls((self.volume_flags)(&file)?)?;
                    file.write_all(bytes)
                        .with_context(|| format!("writing {}", path.display()))?;
                    return Ok(path);
                }
            }
        }
        bail!("no free oxmcp-result-{pid}-N.{extension} name in the temporary directory")
    }

    fn keep(self) -> Saved {
        self.counter.fetch_max(self.used, Ordering::Relaxed);
        self.created
    }
}

#[derive(Debug)]
pub enum Request {
    Eof,
    TooLong,
    Line(Vec<u8>),
}

/// One request line without its newline. A line over `limit` is skipped as it
/// is read, so it never takes more memory than the limit.
pub fn read_request(input: &mut impl BufRead, limit: usize) -> io::Result<Request> {
    let mut line = Vec::new();
    let mut too_long = false;
    let mut started = false;
    loop {
        let buffer = match input.fill_buf() {
            Ok(buffer) => buffer,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if buffer.is_empty() {
            return Ok(match (started, too_long) {
                (false, _) => Request::Eof,
                (true, true) => Request::TooLong,
                (true, false) => Request::Line(line),
            });
        }
        started = true;
        let newline = buffer.iter().position(|&byte| byte == b'\n');
        let chunk = &buffer[..newline.unwrap_or(buffer.len())];
        if too_long || chunk.len() > limit - line.len() {
            too_long = true;
            line = Vec::new();
        } else {
            line.extend_from_slice(chunk);
        }
        let used = newline.map_or(buffer.len(), |index| index + 1);
        input.consume(used);
        if newline.is_some() {
            return Ok(if too_long {
                Request::TooLong
            } else {
                Request::Line(line)
            });
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn document_preview(bytes: &[u8]) -> Option<String> {
    if bytes.len() > crate::bm25::AUTO_LIMIT
        || crate::lookup::parse_allocation(bytes)? > MAX_TOOL_INPUT
    {
        return None;
    }
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let mut documents = value.as_object()?.iter().filter_map(|(key, value)| {
        let text = value.as_str()?;
        (text.len() > SPILL_BYTES && text.contains('\n')).then_some((key, text))
    });
    let (key, text) = documents.next()?;
    if documents.next().is_some() || key.len() > SPILL_HEAD {
        return None;
    }
    let mut preview = format!("Field {}\n", serde_json::to_string(key).ok()?);
    let header = preview.len();
    // Keep unsolicited context short, allowing a longer opening paragraph.
    const PREFIX_BYTES: usize = 192;
    for (index, line) in text.lines().enumerate() {
        let limit = if index < 3 { SPILL_HEAD } else { PREFIX_BYTES };
        if preview.len() + line.len() > limit {
            break;
        }
        let row = format!("{index}: {}\n", serde_json::to_string(line).ok()?);
        if preview.len() + row.len() > limit {
            break;
        }
        preview.push_str(&row);
    }
    (preview.len() > header).then_some(preview)
}

fn print_or_spill(
    files: &mut SpillFiles,
    rendered: &[u8],
    extension: &str,
    spill: bool,
    out: &mut impl Write,
) -> Result<bool> {
    let inline = rendered.len() <= SPILL_BYTES;
    let targeted = extension == "txt"
        && files.query.as_ref().is_some_and(|search| search.explicit)
        && rendered.len() > 2 * SPILL_HEAD;
    let preview = match files.query.as_ref().map(|search| search.terms.as_str()) {
        _ if !spill || (inline && !targeted) => None,
        #[cfg(any(target_os = "linux", target_os = "macos", test))]
        Some("") if extension == "json" => document_preview(rendered).map(|text| {
            (
                "Document preview (partial, zero-based JSON strings without line endings):",
                text,
            )
        }),
        Some("") if extension == "txt" => crate::bm25::sections(rendered).map(|text| {
            (
                "Section excerpts (partial, with line numbers). Search the file if needed.",
                text,
            )
        }),
        Some(query) if !query.is_empty() => crate::bm25::relevant(rendered, query)
            .map(|text| ("Matching passages (line ranges refer to the file):", text)),
        _ => None,
    };
    let compact = preview
        .as_ref()
        .is_some_and(|(_, text)| text.len() * 2 < rendered.len());
    if !spill || (inline && !compact) {
        out.write_all(rendered)?;
        out.flush()?;
        return Ok(true);
    }
    let mut next = files.start;
    let path = files.save(extension, &mut next, rendered)?;
    if let Some((label, found)) = preview {
        writeln!(
            out,
            "result saved to {} ({} bytes). {label}\n{found}",
            path.display(),
            rendered.len()
        )?;
        out.flush()?;
        return Ok(true);
    }
    writeln!(
        out,
        "result saved to {} ({} bytes). Search first with oxmcp result-search -- FILE TERM...\nPreview",
        path.display(),
        rendered.len()
    )?;
    let mut end = SPILL_HEAD;
    while end > 0 && rendered[end] & 0xc0 == 0x80 {
        end -= 1;
    }
    out.write_all(&rendered[..end])?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(true)
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    fn frame_accepts_exactly_the_declared_payload() {
        // One extra byte separates the wire limit from the available data.
        let bytes: [u8; FRAME + 1] = kani::any();
        let available: usize = kani::any();
        kani::assume(available <= bytes.len());
        let declared = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        let valid = declared <= PAYLOAD && available >= 4 + declared;

        match payload(&bytes[..available]) {
            Ok(body) => {
                assert!(valid);
                assert!(std::ptr::eq(body, &bytes[4..4 + declared]));
                kani::cover!(declared == PAYLOAD, "full payload");
                kani::cover!(declared == 0, "end of stream");
            }
            Err(error) => {
                assert!(!valid);
                assert!(error == ProtocolError::InvalidFrame);
                kani::cover!(available < 4, "short header");
                kani::cover!(
                    available == FRAME - 1 && declared == PAYLOAD,
                    "truncated payload"
                );
                kani::cover!(
                    available > FRAME && declared == PAYLOAD + 1,
                    "oversized payload"
                );
            }
        }
    }

    #[kani::proof]
    fn input_growth_respects_the_tool_limit() {
        let len: usize = kani::any();
        let capacity: usize = kani::any();
        let added: usize = kani::any();
        kani::assume(len <= capacity && capacity <= MAX_TOOL_INPUT);
        // Rust byte slices cannot exceed isize::MAX bytes.
        kani::assume(added <= isize::MAX as usize);

        let fits = added <= MAX_TOOL_INPUT - len;
        match input_layout(len, capacity, added) {
            Ok((end, new_capacity)) => {
                assert!(fits);
                assert!(end == len + added);
                assert!(end <= new_capacity && new_capacity <= MAX_TOOL_INPUT);
                if end <= capacity {
                    assert!(new_capacity == capacity);
                }
                kani::cover!(
                    end == MAX_TOOL_INPUT && capacity < end,
                    "growth to the limit"
                );
            }
            Err(error) => {
                assert!(!fits);
                assert!(error == ProtocolError::InputTooLarge);
                kani::cover!(added == MAX_TOOL_INPUT - len + 1, "one byte over the limit");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A delivered result keeps its files, as write_result does.
    fn write_result_in(
        files: SpillFiles,
        bytes: &[u8],
        pretty: bool,
        spill: bool,
        status: i32,
        out: impl Write,
        err: impl Write,
    ) -> Result<bool> {
        let (delivered, saved) =
            super::write_result_in(files, bytes, pretty, spill, status, out, err)?;
        saved.keep();
        Ok(delivered)
    }

    #[test]
    fn saved_files_are_removed_unless_kept() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let text = serde_json::to_vec(&"x".repeat(SPILL_BYTES + 1)).unwrap();
        for keep in [false, true] {
            let counter = AtomicU32::new(0);
            let files = SpillFiles::new(dir, &counter);
            let (_, saved) =
                super::write_result_in(files, &text, false, true, RUN_TEXT, Vec::new(), io::sink())
                    .unwrap();
            assert_eq!(file_count(dir), 1);
            if keep {
                saved.keep();
            } else {
                drop(saved);
            }
            assert_eq!(file_count(dir), usize::from(keep));
        }
    }

    #[test]
    fn a_request_read_retries_an_interrupted_read() {
        struct Once(bool, &'static [u8]);

        impl io::Read for Once {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if !std::mem::replace(&mut self.0, true) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                io::Read::read(&mut self.1, buf)
            }
        }

        let mut input = io::BufReader::new(Once(false, b"{}\n"));
        assert!(matches!(
            read_request(&mut input, 16),
            Ok(Request::Line(line)) if line == b"{}"
        ));
    }

    #[test]
    fn buffered_output_reports_a_broken_pipe() {
        use std::io;

        struct BrokenPipe;

        impl Write for BrokenPipe {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        for (input, pretty, status) in [
            (br#""short text""#.as_slice(), false, RUN_TEXT),
            (b"{}", false, RUN_SUCCEEDED),
            (b"{}", true, RUN_SUCCEEDED),
        ] {
            let output = io::BufWriter::new(BrokenPipe);
            let result =
                write_result(input, pretty, false, status, output, io::sink()).unwrap_err();
            assert_eq!(
                result.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::BrokenPipe
            );
        }
    }

    #[test]
    fn compact_and_pretty_json_preserve_newlines_inside_strings() {
        let input = br#"["one\ntwo\r\n","literal\\n"]"#;
        let cases: &[(bool, &[u8])] = &[
            (false, b"[\"one\\ntwo\\r\\n\",\"literal\\\\n\"]\n"),
            (true, b"[\n  \"one\\ntwo\\r\\n\",\n  \"literal\\\\n\"\n]\n"),
        ];
        for &(pretty, expected) in cases {
            let mut output = Vec::new();
            assert!(
                write_result(
                    input,
                    pretty,
                    false,
                    RUN_SUCCEEDED,
                    &mut output,
                    std::io::sink()
                )
                .unwrap()
            );
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn failed_results_go_to_err_and_leave_out_empty() {
        let input = br#"{"resultType":"complete","content":[],"isError":true}"#;
        let rpc_error = br#"{"error":{"message":"boom"}}"#;
        let cases: &[(&[u8], bool, i32)] = &[
            // Compact daemon output keeps its bytes.
            (input, false, RUN_FAILED),
            (input, true, RUN_FAILED),
            // A daemon without status reports failure through the result itself.
            (input, false, 0),
            (rpc_error, false, 0),
        ];
        for &(bytes, pretty, status) in cases {
            let (mut output, mut errors) = (Vec::new(), Vec::new());
            assert!(!write_result(bytes, pretty, false, status, &mut output, &mut errors).unwrap());
            assert!(output.is_empty());
            let printed: Value = serde_json::from_slice(&errors).unwrap();
            assert_eq!(printed, serde_json::from_slice::<Value>(bytes).unwrap());
            if !pretty && status == RUN_FAILED {
                assert_eq!(errors.strip_suffix(b"\n"), Some(bytes));
            }
        }
    }

    fn spill_parts(out: &[u8]) -> (std::path::PathBuf, usize, &[u8]) {
        let marker = b" bytes). Search first with oxmcp result-search -- FILE TERM...\nPreview\n";
        let end = out
            .windows(marker.len())
            .position(|window| window == marker)
            .unwrap()
            + marker.len();
        let header = std::str::from_utf8(&out[..end - marker.len()]).unwrap();
        let rest = header.strip_prefix("result saved to ").unwrap();
        let (path, size) = rest.rsplit_once(" (").unwrap();
        (path.into(), size.parse().unwrap(), &out[end..out.len() - 1])
    }

    // Every file a test creates, or pre-creates, lives in its own directory.
    fn run(dir: &Path, bytes: &[u8], pretty: bool, spill: bool, status: i32) -> Vec<u8> {
        let mut out = Vec::new();
        assert!(
            write_result_in(
                SpillFiles::new(dir, &AtomicU32::new(0)),
                bytes,
                pretty,
                spill,
                status,
                &mut out,
                std::io::sink()
            )
            .unwrap()
        );
        out
    }

    fn named(dir: &Path, suffix: &str) -> PathBuf {
        dir.join(format!("oxmcp-result-{}-{suffix}", std::process::id()))
    }

    fn file_count(dir: &Path) -> usize {
        std::fs::read_dir(dir).unwrap().count()
    }

    #[cfg(unix)]
    fn assert_owner_only(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(windows)]
    use crate::windows::security::assert_owner_only;

    #[cfg(windows)]
    #[test]
    fn a_volume_without_persistent_acls_gets_no_result() {
        let scratch = tempfile::tempdir().unwrap();
        let counter = AtomicU32::new(0);
        let mut files = SpillFiles::new(scratch.path(), &counter);
        files.volume_flags = |file| {
            assert_eq!(file.metadata()?.len(), 0);
            Ok(windows_sys::Win32::System::SystemServices::FILE_CASE_PRESERVED_NAMES)
        };
        let text = serde_json::to_vec(&"x".repeat(SPILL_BYTES + 1)).unwrap();
        let mut notice = Vec::new();
        let error = write_result_in(files, &text, false, true, RUN_TEXT, &mut notice, io::sink())
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::Unsupported
        );
        assert!(notice.is_empty());
        assert_eq!(file_count(scratch.path()), 0);
    }

    #[cfg(windows)]
    #[test]
    fn a_long_temporary_path_preserves_the_result_and_its_acl() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path().join("a".repeat(130)).join("b".repeat(130));
        std::fs::create_dir_all(&dir).unwrap();
        let text = "x".repeat(SPILL_BYTES + 1);
        let input = serde_json::to_vec(&text).unwrap();
        let notice = run(&dir, &input, false, true, RUN_TEXT);
        let (path, _, _) = spill_parts(&notice);
        assert_eq!(path, named(&dir, "0.txt"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_owner_only(&path);
    }

    #[test]
    fn large_success_results_spill_to_a_file() {
        #[derive(Default)]
        struct Reader {
            notice: Vec<u8>,
            contents: Vec<u8>,
        }

        impl Write for Reader {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.notice.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                // A caller can read the path before the helper exits.
                self.contents = std::fs::read(spill_parts(&self.notice).0)?;
                Ok(())
            }
        }

        let big = "x".repeat(64 * 1024);
        let text_bytes = serde_json::to_vec(&big).unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();

        // A RUN_TEXT result spills to a .txt file and prints the notice and head.
        let mut reader = Reader::default();
        assert!(
            write_result_in(
                SpillFiles::new(dir, &AtomicU32::new(0)),
                &text_bytes,
                false,
                true,
                RUN_TEXT,
                &mut reader,
                io::sink(),
            )
            .unwrap()
        );
        assert!(reader.notice.starts_with(b"result saved to "));
        let (path, size, head) = spill_parts(&reader.notice);
        assert_eq!(path, named(dir, "0.txt"));
        assert_eq!(size, big.len());
        assert_eq!(head, &big.as_bytes()[..1024]);
        assert_eq!(reader.contents, big.as_bytes());
        #[cfg(any(unix, windows))]
        assert_owner_only(&path);

        // A JSON result spills to a .json file holding exactly the printed bytes.
        let out = run(dir, &text_bytes, false, true, RUN_SUCCEEDED);
        let expected: Vec<u8> = [text_bytes.as_slice(), b"\n"].concat();
        let (path, size, head) = spill_parts(&out);
        assert_eq!(path, named(dir, "0.json"));
        assert_eq!(size, expected.len());
        assert_eq!(head, &expected[..1024]);
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        #[cfg(any(unix, windows))]
        assert_owner_only(&path);

        // The indented format spills the same JSON value.
        let out = run(dir, &text_bytes, true, true, RUN_SUCCEEDED);
        let (path, size, _) = spill_parts(&out);
        assert_eq!(path, named(dir, "1.json"));
        assert_eq!(size, expected.len());

        // Without spilling the full text prints and no file is added.
        let before = file_count(dir);
        assert_eq!(
            run(dir, &text_bytes, false, false, RUN_TEXT),
            big.as_bytes()
        );
        assert_eq!(file_count(dir), before);

        // A name left by an earlier helper with the same process id is skipped.
        let taken = named(dir, "1.txt");
        std::fs::write(&taken, b"old").unwrap();
        let out = run(dir, &text_bytes, false, true, RUN_TEXT);
        let (path, _, _) = spill_parts(&out);
        assert_eq!(path, named(dir, "2.txt"));
        assert_eq!(std::fs::read(&taken).unwrap(), b"old");

        // A failure larger than the threshold never spills.
        let empty = tempfile::tempdir().unwrap();
        let (mut out, mut errors) = (Vec::new(), Vec::new());
        let failure = serde_json::to_vec(&serde_json::json!({"error": {"message": big}})).unwrap();
        assert!(
            !write_result_in(
                SpillFiles::new(empty.path(), &AtomicU32::new(0)),
                &failure,
                false,
                true,
                RUN_FAILED,
                &mut out,
                &mut errors
            )
            .unwrap()
        );
        assert!(out.is_empty());
        assert_eq!(errors.strip_suffix(b"\n"), Some(failure.as_slice()));
        assert!(errors.len() > SPILL_BYTES);
        assert_eq!(file_count(empty.path()), 0);

        // Exactly 16384 rendered bytes print whole; one more byte spills.
        let whole = "x".repeat(16384);
        let out = run(
            empty.path(),
            &serde_json::to_vec(&whole).unwrap(),
            false,
            true,
            RUN_TEXT,
        );
        assert_eq!(out, whole.as_bytes());
        let spilled = "x".repeat(16385);
        let out = run(
            empty.path(),
            &serde_json::to_vec(&spilled).unwrap(),
            false,
            true,
            RUN_TEXT,
        );
        let (path, size, head) = spill_parts(&out);
        assert_eq!(size, spilled.len());
        assert_eq!(head, &spilled.as_bytes()[..1024]);
        assert_eq!(std::fs::read(&path).unwrap(), spilled.as_bytes());

        // A head that would cut a multi-byte character is cut back to the boundary.
        let wide = format!("{}\u{e9}{}", "a".repeat(1023), "x".repeat(16385));
        let out = run(
            empty.path(),
            &serde_json::to_vec(&wide).unwrap(),
            false,
            true,
            RUN_TEXT,
        );
        let (_, size, head) = spill_parts(&out);
        assert_eq!(size, wide.len());
        assert_eq!(head, "a".repeat(1023).as_bytes());
    }

    fn png_block(encoded: &str) -> Value {
        serde_json::json!({"type": "image", "mimeType": "image/png", "data": encoded})
    }

    // A destination that fails on the first write, as a closed pipe does.
    struct ClosedPipe;

    impl Write for ClosedPipe {
        fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn only_the_status_of_a_content_array_selects_media_spilling() {
        for (status, extended, expected) in [
            (ToolStatus::Content, true, RUN_CONTENT),
            (ToolStatus::Content, false, RUN_SUCCEEDED),
            (ToolStatus::Json, true, RUN_SUCCEEDED),
            (ToolStatus::Json, false, RUN_SUCCEEDED),
            (ToolStatus::Text, true, RUN_TEXT),
            (ToolStatus::Error, true, RUN_FAILED),
        ] {
            assert_eq!(status_code(status, extended), expected, "{status:?}");
        }
    }

    #[test]
    fn large_image_blocks_go_to_files() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let data: Vec<u8> = (0..2000u32).map(|i| (i % 251) as u8).collect();
        let encoded = STANDARD.encode(&data);
        let input = serde_json::to_vec(&serde_json::json!([
            {"type": "text", "text": "a"},
            png_block(&encoded),
        ]))
        .unwrap();
        let path = named(dir, "0.png");

        let out = run(dir, &input, false, true, RUN_CONTENT);
        let printed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(printed[0], serde_json::json!({"type": "text", "text": "a"}));
        assert!(printed[1].get("data").is_none());
        assert_eq!(printed[1]["bytes"], 2000);
        assert_eq!(printed[1]["path"].as_str(), Some(path.to_str().unwrap()));
        assert_eq!(std::fs::read(&path).unwrap(), data);
        #[cfg(any(unix, windows))]
        assert_owner_only(&path);

        // The indented format spills the same way, under the next free name.
        let out = run(dir, &input, true, true, RUN_CONTENT);
        let printed: Value = serde_json::from_slice(&out).unwrap();
        assert!(printed[1].get("data").is_none());
        assert_eq!(
            printed[1]["path"].as_str(),
            Some(named(dir, "1.png").to_str().unwrap())
        );

        // Exactly 1024 characters of data stay inline.
        let small = STANDARD.encode([7u8; 768]);
        assert_eq!(small.len(), 1024);
        let small_input = serde_json::to_vec(&serde_json::json!([
            {"type": "text", "text": "a"},
            png_block(&small),
        ]))
        .unwrap();
        let before = file_count(dir);
        let out = run(dir, &small_input, false, true, RUN_CONTENT);
        assert_eq!(out, [small_input.as_slice(), b"\n"].concat());
        assert_eq!(file_count(dir), before);

        // Without spilling, the large block stays inline.
        let out = run(dir, &input, false, false, RUN_CONTENT);
        assert_eq!(out, [input.as_slice(), b"\n"].concat());
        assert_eq!(file_count(dir), before);
    }

    #[test]
    fn one_process_saves_more_results_than_the_taken_name_limit() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let text = format!(r#"{{"data":"{}"}}"#, "x".repeat(SPILL_BYTES));
        let counter = AtomicU32::new(0);
        for suffix in 0..70 {
            let mut out = Vec::new();
            let files = SpillFiles::new(dir, &counter);
            let status = RUN_SUCCEEDED;
            let sink = std::io::sink();
            write_result_in(files, text.as_bytes(), false, true, status, &mut out, sink).unwrap();
            let notice = String::from_utf8(out).unwrap();
            let path = named(dir, &format!("{suffix}.json"));
            assert!(
                notice.starts_with(&format!("result saved to {} (", path.display())),
                "{notice}"
            );
        }
        assert_eq!(file_count(dir), 70);
    }

    #[test]
    fn media_files_take_the_next_free_name_and_their_extension() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let data = vec![9u8; 900];
        let encoded = STANDARD.encode(&data);
        let taken = named(dir, "0.wav");
        std::fs::write(&taken, b"old").unwrap();
        let input = serde_json::to_vec(&serde_json::json!([
            {"type": "audio", "mimeType": "audio/wav", "data": encoded},
            {"type": "audio", "mimeType": "audio/wav", "data": encoded},
            {"type": "image", "mimeType": "image/jpeg", "data": encoded},
        ]))
        .unwrap();
        let out = run(dir, &input, false, true, RUN_CONTENT);
        let printed: Value = serde_json::from_slice(&out).unwrap();
        let paths: Vec<_> = (0..3)
            .map(|i| PathBuf::from(printed[i]["path"].as_str().unwrap()))
            .collect();
        assert_eq!(
            paths,
            [
                named(dir, "1.wav"),
                named(dir, "2.wav"),
                named(dir, "3.jpg")
            ]
        );
        assert_eq!(std::fs::read(&taken).unwrap(), b"old");
        for path in &paths {
            assert_eq!(std::fs::read(path).unwrap(), data);
        }
    }

    #[test]
    fn more_media_blocks_than_the_taken_name_limit_all_get_files() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let data = vec![5u8; 900];
        let encoded = STANDARD.encode(&data);
        let blocks: Vec<Value> = (0..70).map(|_| png_block(&encoded)).collect();
        let input = serde_json::to_vec(&blocks).unwrap();
        let out = run(dir, &input, false, true, RUN_CONTENT);
        let printed: Value = serde_json::from_slice(&out).unwrap();
        for (index, block) in printed.as_array().unwrap().iter().enumerate() {
            let path = PathBuf::from(block["path"].as_str().unwrap());
            assert_eq!(path, named(dir, &format!("{index}.png")));
            assert_eq!(std::fs::read(&path).unwrap(), data);
        }
        assert_eq!(file_count(dir), 70);
    }

    #[test]
    fn a_failed_media_call_leaves_no_file_behind() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let encoded = STANDARD.encode(vec![5u8; 900]);
        let call = |bytes: &[u8], pretty: bool, out: Box<dyn Write>| {
            let next = AtomicU32::new(0);
            write_result_in(
                SpillFiles::new(dir, &next),
                bytes,
                pretty,
                true,
                RUN_CONTENT,
                out,
                std::io::sink(),
            )
            .unwrap_err()
        };

        // Invalid base64 fails with the block index before any file is written.
        let bad = serde_json::to_vec(&serde_json::json!([
            png_block(&encoded),
            {"type": "audio", "mimeType": "audio/wav", "data": "!".repeat(1025)},
        ]))
        .unwrap();
        let error = call(&bad, false, Box::new(std::io::sink()));
        assert!(format!("{error:#}").contains("content block 1"));
        assert_eq!(file_count(dir), 0);

        // The result cannot be written, so the file of its image is removed.
        let small = serde_json::to_vec(&serde_json::json!([png_block(&encoded)])).unwrap();
        for pretty in [false, true] {
            let error = call(&small, pretty, Box::new(ClosedPipe));
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::BrokenPipe
            );
            assert_eq!(file_count(dir), 0);
        }

        // The same when the printed JSON is itself saved to a file.
        let large = serde_json::to_vec(&serde_json::json!([
            png_block(&encoded),
            {"type": "text", "text": "t".repeat(20 * 1024)},
        ]))
        .unwrap();
        for pretty in [false, true] {
            call(&large, pretty, Box::new(ClosedPipe));
            assert_eq!(file_count(dir), 0);
        }

        // A delivered result keeps both files.
        let out = run(dir, &large, false, true, RUN_CONTENT);
        let (json, _, _) = spill_parts(&out);
        assert_eq!(json, named(dir, "0.json"));
        assert!(named(dir, "0.png").exists());
        assert_eq!(file_count(dir), 2);

        // The second file cannot be created, so the first one is removed.
        let blocked = tempfile::tempdir().unwrap();
        let names: Vec<_> = (1..=64)
            .map(|n| named(blocked.path(), &format!("{n}.png")))
            .collect();
        for path in &names {
            std::fs::write(path, b"old").unwrap();
        }
        let two = serde_json::to_vec(&serde_json::json!([
            png_block(&encoded),
            png_block(&encoded)
        ]))
        .unwrap();
        let error = write_result_in(
            SpillFiles::new(blocked.path(), &AtomicU32::new(0)),
            &two,
            false,
            true,
            RUN_CONTENT,
            Vec::new(),
            std::io::sink(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("no free"));
        assert!(!named(blocked.path(), "0.png").exists());
        assert_eq!(file_count(blocked.path()), names.len());
        for path in &names {
            assert_eq!(std::fs::read(path).unwrap(), b"old");
        }
    }

    #[test]
    fn results_not_reported_as_content_arrays_never_spill_media() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = scratch.path();
        let encoded = STANDARD.encode(vec![3u8; 1500]);
        let image = png_block(&encoded);
        let inline = |value: Value, pretty: bool, spill: bool, status: i32| {
            let bytes = serde_json::to_vec(&value).unwrap();
            let expected = if pretty {
                [serde_json::to_vec_pretty(&value).unwrap(), b"\n".to_vec()].concat()
            } else {
                [bytes.as_slice(), b"\n"].concat()
            };
            assert_eq!(run(dir, &bytes, pretty, spill, status), expected);
            assert_eq!(file_count(dir), 0);
        };

        // Structured content is plain JSON, whatever its elements look like, and so is
        // the content array of a caller that did not ask for the extended statuses.
        let lookalikes = [
            serde_json::json!([image]),
            serde_json::json!([{"type": "image", "mimeType": "image/png", "data": "!".repeat(2000)}]),
            serde_json::json!([
                {"type": "image", "mimeType": "image/png", "data": encoded, "path": "p", "bytes": 3}
            ]),
        ];
        for value in &lookalikes {
            for pretty in [false, true] {
                inline(value.clone(), pretty, true, RUN_SUCCEEDED);
            }
        }
        // A content array is left alone when spilling is off, and a value that is not
        // an array has nothing to replace.
        inline(serde_json::json!([image]), false, false, RUN_CONTENT);
        inline(
            serde_json::json!({"data": encoded}),
            false,
            true,
            RUN_CONTENT,
        );
    }

    #[test]
    fn text_only_errors_print_their_text() {
        let input = br#"{"isError":true,"content":[{"type":"text","text":"boom\nsecond"}]}"#;
        for status in [RUN_FAILED, 0] {
            let (mut out, mut errors) = (Vec::new(), Vec::new());
            assert!(!write_result(input, false, true, status, &mut out, &mut errors).unwrap());
            assert!(out.is_empty());
            assert_eq!(errors, b"boom\nsecond\n");
        }
        let variants: &[&[u8]] = &[
            br#"{"isError":true,"content":[{"type":"text","text":"boom"}],"structuredContent":{"code":7}}"#,
            br#"{"isError":true,"content":[{"type":"text","text":"boom","annotations":{}}]}"#,
        ];
        for variant in variants {
            let (mut out, mut errors) = (Vec::new(), Vec::new());
            assert!(
                !write_result(variant, false, true, RUN_FAILED, &mut out, &mut errors).unwrap()
            );
            assert!(out.is_empty());
            assert_eq!(errors.strip_suffix(b"\n"), Some(*variant));
        }
    }

    #[test]
    fn frame_state_machine() {
        let budget = ByteBudget::default();
        let mut call = Call::Input(BufferedInput::default());
        assert!(matches!(call.next(), Err(ProtocolError::NotReady)));
        assert!(call.append(&[0xff; FRAME], &budget).is_err());
        call.append(&frame(b"{"), &budget).unwrap();
        call.append(&frame(b"}"), &budget).unwrap();
        assert_eq!(call.begin().unwrap().as_slice(), b"{}");
        assert!(matches!(call.begin(), Err(ProtocolError::AlreadyRun)));
        assert_eq!(
            call.append(&frame(b"x"), &budget),
            Err(ProtocolError::AlreadyRun)
        );
        let expected = vec![0xab; FRAME * 3];
        call.finish(expected.clone(), &budget).unwrap();
        let mut bytes = Vec::new();
        loop {
            let buf = call.next().unwrap();
            let chunk = payload(&buf).unwrap();
            if chunk.is_empty() {
                break;
            }
            bytes.extend_from_slice(chunk);
        }
        assert_eq!(bytes, expected);
    }

    #[test]
    fn buffered_inputs_share_the_budget_across_handles_and_running_calls() {
        let budget = ByteBudget::with_byte_limit(12);
        let mut first = Call::Input(BufferedInput::default());
        let mut second = Call::Input(BufferedInput::default());
        first.append(&frame(b"one "), &budget).unwrap();
        second.append(&frame(b"other"), &budget).unwrap();
        assert_eq!(
            first.append(&frame(b"two"), &budget),
            Err(ProtocolError::BudgetExceeded)
        );

        let running_input = second.begin().unwrap();
        drop(second);
        assert_eq!(
            first.append(&frame(b"two"), &budget),
            Err(ProtocolError::BudgetExceeded)
        );
        drop(running_input);
        first.append(&frame(b"two"), &budget).unwrap();
        assert_eq!(first.begin().unwrap().as_slice(), b"one two");
    }

    #[test]
    fn last_output_frame_releases_the_budget_before_close() {
        let budget = ByteBudget::with_byte_limit(PAYLOAD + 1);
        let mut first = Call::Running;
        first.finish(vec![1; PAYLOAD + 1], &budget).unwrap();
        let mut second = Call::Input(BufferedInput::default());
        assert_eq!(
            second.append(&frame(b"x"), &budget),
            Err(ProtocolError::BudgetExceeded)
        );
        assert_eq!(payload(&first.next().unwrap()).unwrap().len(), PAYLOAD);
        let mut completed_call = Call::Running;
        assert_eq!(
            completed_call.finish(vec![1], &budget),
            Err(ProtocolError::BudgetExceeded)
        );
        assert!(matches!(
            completed_call.begin(),
            Err(ProtocolError::AlreadyRun)
        ));

        assert_eq!(payload(&first.next().unwrap()).unwrap(), &[1]);
        second.append(&frame(b"x"), &budget).unwrap();
        assert!(payload(&first.next().unwrap()).unwrap().is_empty());
        assert!(matches!(first.begin(), Err(ProtocolError::AlreadyRun)));
    }
}
