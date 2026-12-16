// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
use std::ffi::OsString;
use std::io::Write;
use std::sync::Arc;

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

pub(crate) fn status_code(status: ToolStatus) -> i32 {
    match status {
        ToolStatus::Json => RUN_SUCCEEDED,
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

impl BufferedInput {
    pub(crate) fn append(
        &mut self,
        bytes: &[u8],
        budget: &ByteBudget,
    ) -> Result<(), ProtocolError> {
        let end = self.len + bytes.len();
        if end > MAX_TOOL_INPUT {
            return Err(ProtocolError::InputTooLarge);
        }
        if end > self.bytes.len() {
            let capacity = end.max(self.bytes.len() * 2).min(MAX_TOOL_INPUT);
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
    mut out: impl Write,
    mut err: impl Write,
) -> Result<bool> {
    if status == RUN_TEXT {
        let text: String = serde_json::from_slice(bytes).context("invalid text tool result")?;
        return print_or_spill(text.as_bytes(), "txt", spill, &mut out);
    }
    let success = match status {
        RUN_SUCCEEDED => Some(true),
        RUN_FAILED => Some(false),
        _ => None,
    };
    if let (false, Some(success)) = (pretty, success) {
        // A daemon that reports status has already serialized compact JSON.
        let mut rendered = Vec::with_capacity(bytes.len() + 1);
        rendered.extend_from_slice(bytes);
        rendered.push(b'\n');
        if success {
            if spill {
                let mut result: Value =
                    serde_json::from_slice(bytes).context("invalid tool result")?;
                if spill_media_blocks(&mut result)? {
                    let mut shrunk = Vec::new();
                    serde_json::to_writer(&mut shrunk, &result)?;
                    shrunk.push(b'\n');
                    return print_or_spill(&shrunk, "json", spill, &mut out);
                }
            }
            return print_or_spill(&rendered, "json", spill, &mut out);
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
    if success && spill {
        spill_media_blocks(&mut result)?;
    }
    let mut rendered = Vec::new();
    if pretty {
        serde_json::to_writer_pretty(&mut rendered, &result)?;
    } else {
        serde_json::to_writer(&mut rendered, &result)?;
    }
    rendered.push(b'\n');
    if success {
        print_or_spill(&rendered, "json", spill, &mut out)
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

// Replace a content array's large image and audio blocks by their file path and
// size. A content array is a JSON array whose every element is an object with a
// string "type"; any other value is left alone. Every block is decoded before
// the first file is written, so a bad block leaves no file behind. Returns
// whether a block was replaced.
fn spill_media_blocks(result: &mut Value) -> Result<bool> {
    let Some(items) = result.as_array_mut() else {
        return Ok(false);
    };
    if !items
        .iter()
        .all(|item| item.get("type").and_then(Value::as_str).is_some())
    {
        return Ok(false);
    }
    let mut decoded = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let kind = item.get("type").and_then(Value::as_str);
        if kind != Some("image") && kind != Some("audio") {
            continue;
        }
        let Some(mime) = item.get("mimeType").and_then(Value::as_str) else {
            continue;
        };
        let Some(data) = item.get("data").and_then(Value::as_str) else {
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
    for (index, extension, bytes) in &decoded {
        let (path, mut file) = create_spill_file(extension)?;
        file.write_all(bytes)
            .with_context(|| format!("writing {}", path.display()))?;
        let block = items[*index]
            .as_object_mut()
            .expect("an element with a string type key is an object");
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

/// A finished helper leaves its file behind, so a reused process id finds the
/// name taken; the next free suffix is used instead of failing the call.
fn create_spill_file(extension: &str) -> Result<(std::path::PathBuf, std::fs::File)> {
    const ATTEMPTS: u32 = 64;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let pid = std::process::id();
    for attempt in 0..ATTEMPTS {
        let path = std::env::temp_dir().join(format!("oxmcp-result-{pid}-{attempt}.{extension}"));
        match options.open(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            result => {
                return result
                    .map(|file| (path.clone(), file))
                    .with_context(|| format!("creating {}", path.display()));
            }
        }
    }
    bail!("no free oxmcp-result-{pid}-N.{extension} name in the temporary directory")
}

fn print_or_spill(
    rendered: &[u8],
    extension: &str,
    spill: bool,
    out: &mut impl Write,
) -> Result<bool> {
    if !spill || rendered.len() <= SPILL_BYTES {
        out.write_all(rendered)?;
        out.flush()?;
        return Ok(true);
    }
    let (path, mut file) = create_spill_file(extension)?;
    file.write_all(rendered)
        .with_context(|| format!("writing {}", path.display()))?;
    writeln!(
        out,
        "result saved to {} ({} bytes). Start of the file:",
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let marker = b" bytes). Start of the file:\n";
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

    #[test]
    fn large_success_results_spill_to_a_file() {
        let big = "x".repeat(64 * 1024);
        let text_bytes = serde_json::to_vec(&big).unwrap();
        let pid = std::process::id();
        let temp = std::env::temp_dir();

        // A RUN_TEXT result spills to a .txt file and prints the notice and head.
        let mut out = Vec::new();
        assert!(
            write_result(
                &text_bytes,
                false,
                true,
                RUN_TEXT,
                &mut out,
                std::io::sink()
            )
            .unwrap()
        );
        assert!(out.starts_with(b"result saved to "));
        let (path, size, head) = spill_parts(&out);
        assert_eq!(path, temp.join(format!("oxmcp-result-{pid}-0.txt")));
        assert_eq!(size, big.len());
        assert_eq!(head, &big.as_bytes()[..1024]);
        assert_eq!(std::fs::read(&path).unwrap(), big.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_file(&path).unwrap();

        // A JSON result spills to a .json file holding exactly the printed bytes.
        let mut out = Vec::new();
        assert!(
            write_result(
                &text_bytes,
                false,
                true,
                RUN_SUCCEEDED,
                &mut out,
                std::io::sink()
            )
            .unwrap()
        );
        let expected: Vec<u8> = [text_bytes.as_slice(), b"\n"].concat();
        let (path, size, head) = spill_parts(&out);
        assert_eq!(path, temp.join(format!("oxmcp-result-{pid}-0.json")));
        assert_eq!(size, expected.len());
        assert_eq!(head, &expected[..1024]);
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        std::fs::remove_file(&path).unwrap();

        // Without spilling the full text prints and no file exists.
        let mut out = Vec::new();
        assert!(
            write_result(
                &text_bytes,
                false,
                false,
                RUN_TEXT,
                &mut out,
                std::io::sink()
            )
            .unwrap()
        );
        assert_eq!(out, big.as_bytes());
        assert!(!temp.join(format!("oxmcp-result-{pid}-0.txt")).exists());

        // A name left by an earlier helper with the same process id is skipped.
        let taken = temp.join(format!("oxmcp-result-{pid}-0.txt"));
        std::fs::write(&taken, b"old").unwrap();
        let mut out = Vec::new();
        write_result(
            &text_bytes,
            false,
            true,
            RUN_TEXT,
            &mut out,
            std::io::sink(),
        )
        .unwrap();
        let (path, _, _) = spill_parts(&out);
        assert_eq!(path, temp.join(format!("oxmcp-result-{pid}-1.txt")));
        assert_eq!(std::fs::read(&taken).unwrap(), b"old");
        std::fs::remove_file(&taken).unwrap();
        std::fs::remove_file(&path).unwrap();

        // A failure larger than the threshold never spills.
        let (mut out, mut errors) = (Vec::new(), Vec::new());
        let failure = serde_json::to_vec(&serde_json::json!({"error": {"message": big}})).unwrap();
        assert!(!write_result(&failure, false, true, RUN_FAILED, &mut out, &mut errors).unwrap());
        assert!(out.is_empty());
        assert_eq!(errors.strip_suffix(b"\n"), Some(failure.as_slice()));
        assert!(errors.len() > SPILL_BYTES);
        assert!(!temp.join(format!("oxmcp-result-{pid}-0.txt")).exists());
        assert!(!temp.join(format!("oxmcp-result-{pid}-0.json")).exists());

        // Exactly 16384 rendered bytes print whole; one more byte spills.
        let whole = "x".repeat(16384);
        let mut out = Vec::new();
        write_result(
            &serde_json::to_vec(&whole).unwrap(),
            false,
            true,
            RUN_TEXT,
            &mut out,
            std::io::sink(),
        )
        .unwrap();
        assert_eq!(out, whole.as_bytes());
        let spilled = "x".repeat(16385);
        let mut out = Vec::new();
        write_result(
            &serde_json::to_vec(&spilled).unwrap(),
            false,
            true,
            RUN_TEXT,
            &mut out,
            std::io::sink(),
        )
        .unwrap();
        let (path, size, head) = spill_parts(&out);
        assert_eq!(size, spilled.len());
        assert_eq!(head, &spilled.as_bytes()[..1024]);
        assert_eq!(std::fs::read(&path).unwrap(), spilled.as_bytes());
        std::fs::remove_file(&path).unwrap();

        // A head that would cut a multi-byte character is cut back to the boundary.
        let wide = format!("{}\u{e9}{}", "a".repeat(1023), "x".repeat(16385));
        let mut out = Vec::new();
        write_result(
            &serde_json::to_vec(&wide).unwrap(),
            false,
            true,
            RUN_TEXT,
            &mut out,
            std::io::sink(),
        )
        .unwrap();
        let (path, size, head) = spill_parts(&out);
        assert_eq!(size, wide.len());
        assert_eq!(head, "a".repeat(1023).as_bytes());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn large_image_blocks_go_to_files() {
        let pid = std::process::id();
        let temp = std::env::temp_dir();
        let data: Vec<u8> = (0..2000u32).map(|i| (i % 251) as u8).collect();
        let encoded = STANDARD.encode(&data);
        let input = serde_json::to_vec(&serde_json::json!([
            {"type": "text", "text": "a"},
            {"type": "image", "mimeType": "image/png", "data": encoded},
        ]))
        .unwrap();
        let path = temp.join(format!("oxmcp-result-{pid}-0.png"));

        let mut out = Vec::new();
        assert!(
            write_result(
                &input,
                false,
                true,
                RUN_SUCCEEDED,
                &mut out,
                std::io::sink()
            )
            .unwrap()
        );
        let printed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(printed[0], serde_json::json!({"type": "text", "text": "a"}));
        assert!(printed[1].get("data").is_none());
        assert_eq!(printed[1]["bytes"], 2000);
        assert_eq!(printed[1]["path"].as_str(), Some(path.to_str().unwrap()));
        assert_eq!(std::fs::read(&path).unwrap(), data);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::fs::remove_file(&path).unwrap();

        // Exactly 1024 characters of data stay inline.
        let small = STANDARD.encode([7u8; 768]);
        assert_eq!(small.len(), 1024);
        let small_input = serde_json::to_vec(&serde_json::json!([
            {"type": "text", "text": "a"},
            {"type": "image", "mimeType": "image/png", "data": small},
        ]))
        .unwrap();
        let mut out = Vec::new();
        assert!(
            write_result(
                &small_input,
                false,
                true,
                RUN_SUCCEEDED,
                &mut out,
                std::io::sink()
            )
            .unwrap()
        );
        assert_eq!(out, [small_input.as_slice(), b"\n"].concat());
        assert!(!path.exists());

        // Without spilling, the large block stays inline.
        let mut out = Vec::new();
        assert!(
            write_result(
                &input,
                false,
                false,
                RUN_SUCCEEDED,
                &mut out,
                std::io::sink()
            )
            .unwrap()
        );
        assert_eq!(out, [input.as_slice(), b"\n"].concat());
        assert!(!path.exists());

        // The indented format spills the same way.
        let mut out = Vec::new();
        assert!(
            write_result(&input, true, true, RUN_SUCCEEDED, &mut out, std::io::sink()).unwrap()
        );
        let printed: Value = serde_json::from_slice(&out).unwrap();
        assert!(printed[1].get("data").is_none());
        assert_eq!(printed[1]["bytes"], 2000);
        assert_eq!(printed[1]["path"].as_str(), Some(path.to_str().unwrap()));
        assert_eq!(std::fs::read(&path).unwrap(), data);
        std::fs::remove_file(&path).unwrap();

        // A name left by an earlier helper is skipped, and each block gets its extension.
        let taken = temp.join(format!("oxmcp-result-{pid}-0.wav"));
        std::fs::write(&taken, b"old").unwrap();
        let two = serde_json::to_vec(&serde_json::json!([
            {"type": "audio", "mimeType": "audio/wav", "data": encoded},
            {"type": "audio", "mimeType": "audio/wav", "data": encoded},
            {"type": "image", "mimeType": "image/jpeg", "data": encoded},
        ]))
        .unwrap();
        let mut out = Vec::new();
        write_result(&two, false, true, RUN_SUCCEEDED, &mut out, std::io::sink()).unwrap();
        let printed: Value = serde_json::from_slice(&out).unwrap();
        let paths: Vec<_> = (0..3)
            .map(|i| std::path::PathBuf::from(printed[i]["path"].as_str().unwrap()))
            .collect();
        assert_eq!(
            paths,
            [
                temp.join(format!("oxmcp-result-{pid}-1.wav")),
                temp.join(format!("oxmcp-result-{pid}-2.wav")),
                temp.join(format!("oxmcp-result-{pid}-0.jpg")),
            ]
        );
        assert_eq!(std::fs::read(&taken).unwrap(), b"old");
        for spilled in &paths {
            assert_eq!(std::fs::read(spilled).unwrap(), data);
            std::fs::remove_file(spilled).unwrap();
        }
        std::fs::remove_file(&taken).unwrap();

        // Invalid base64 fails with the block index and leaves no file behind.
        let bad = serde_json::to_vec(&serde_json::json!([
            {"type": "image", "mimeType": "image/png", "data": encoded},
            {"type": "audio", "mimeType": "audio/wav", "data": "!".repeat(1025)},
        ]))
        .unwrap();
        let error = write_result(
            &bad,
            false,
            true,
            RUN_SUCCEEDED,
            Vec::new(),
            std::io::sink(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("content block 1"));
        assert!(!path.exists());
        assert!(!temp.join(format!("oxmcp-result-{pid}-0.wav")).exists());
    }

    #[test]
    fn results_that_are_not_content_arrays_stay_inline() {
        let data = "e".repeat(2000);
        let object = serde_json::to_vec(&serde_json::json!({"data": data})).unwrap();
        let mut out = Vec::new();
        assert!(
            write_result(
                &object,
                false,
                true,
                RUN_SUCCEEDED,
                &mut out,
                std::io::sink()
            )
            .unwrap()
        );
        assert_eq!(out, [object.as_slice(), b"\n"].concat());

        let array = serde_json::to_vec(&serde_json::json!([{"data": data}, {"zz": 1}])).unwrap();
        let mut out = Vec::new();
        assert!(
            write_result(
                &array,
                false,
                true,
                RUN_SUCCEEDED,
                &mut out,
                std::io::sink()
            )
            .unwrap()
        );
        assert_eq!(out, [array.as_slice(), b"\n"].concat());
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
