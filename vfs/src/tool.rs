// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
mod args;
mod help;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Read};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use args::{ToolArgs, parse_tool_args};

use crate::{DEFAULT_BASH, MAX_TOOL_INPUT};

// Use literal shell words for paths and case patterns, including quotes.
pub(crate) fn shell_word(script: &mut Vec<u8>, bytes: &[u8]) {
    script.push(b'\'');
    for &byte in bytes {
        if byte == b'\'' {
            script.extend_from_slice(b"'\\''");
        } else {
            script.push(byte);
        }
    }
    script.push(b'\'');
}

pub(crate) fn script_shebang_len(interpreter: &Path) -> usize {
    interpreter.as_os_str().len() + b"#!\n".len()
}

pub(crate) fn script_shebang(interpreter: &Path) -> Vec<u8> {
    let mut line = Vec::with_capacity(script_shebang_len(interpreter));
    line.extend_from_slice(b"#!");
    line.extend_from_slice(interpreter.as_os_str().as_encoded_bytes());
    line.push(b'\n');
    line
}

// A shebang takes one interpreter and one argument, and the kernels cut a long line.
const HELPER_SHEBANG_ARG: &[u8] = b" script";
const SHEBANG_LIMIT: usize = 120;

// Run the helper directly when the kernel can pass its path intact, so that a call skips Bash.
// An old helper without `script` support (script_helper false) always gets the Bash wrapper.
fn helper_shebang(helper: &Path, script_helper: bool) -> Option<&[u8]> {
    if !script_helper || !cfg!(target_os = "macos") || helper.file_name()? != "oxmcp-tool" {
        return None;
    }
    let bytes = helper.as_os_str().as_encoded_bytes();
    let plain = helper.to_str().is_some()
        && bytes
            .iter()
            .all(|&byte| byte.is_ascii_graphic() || byte >= 0x80);
    let fits = b"#!\n".len() + bytes.len() + HELPER_SHEBANG_ARG.len() <= SHEBANG_LIMIT;
    (helper.is_absolute() && plain && fits).then_some(bytes)
}

pub(crate) fn tool_shebang_len(helper: &Path, interpreter: &Path, script_helper: bool) -> usize {
    helper_shebang(helper, script_helper).map_or_else(
        || script_shebang_len(interpreter),
        |bytes| b"#!\n".len() + bytes.len() + HELPER_SHEBANG_ARG.len(),
    )
}

fn tool_shebang(helper: &Path, interpreter: &Path, script_helper: bool) -> Vec<u8> {
    let Some(bytes) = helper_shebang(helper, script_helper) else {
        return script_shebang(interpreter);
    };
    let mut line = Vec::with_capacity(tool_shebang_len(helper, interpreter, script_helper));
    line.extend_from_slice(b"#!");
    line.extend_from_slice(bytes);
    line.extend_from_slice(HELPER_SHEBANG_ARG);
    line.push(b'\n');
    line
}

const HELP_LIMIT: usize = 64 * 1024;
const OPTION_LIMIT: usize = 64 * 1024;

/// Return the encoded shell-word length when it fits in the supplied space.
pub(crate) fn quoted_len(bytes: &[u8], limit: usize) -> Option<usize> {
    if bytes.len() > limit {
        return None;
    }
    let size = 2 + bytes.len() + 3 * bytes.iter().filter(|&&b| b == b'\'').count();
    (size <= limit).then_some(size)
}

fn option_table(fields: &BTreeMap<&str, String>, fallback: &str, limit: usize) -> Option<Vec<u8>> {
    let mut table = Vec::new();
    for (&key, hint) in fields {
        if !is_option_name(key) || hint == fallback {
            continue;
        }
        let remaining = limit - table.len();
        let size = quoted_len(key.as_bytes(), remaining)?
            + b") value_type=".len()
            + quoted_len(hint.as_bytes(), remaining)?
            + b" ;;\n".len();
        if size > remaining {
            return None;
        }
        shell_word(&mut table, key.as_bytes());
        table.extend_from_slice(b") value_type=");
        shell_word(&mut table, hint.as_bytes());
        table.extend_from_slice(b" ;;\n");
    }
    let remaining = limit - table.len();
    if b"*) value_type=".len() + quoted_len(fallback.as_bytes(), remaining)? + b" ;;\n".len()
        > remaining
    {
        return None;
    }
    table.extend_from_slice(b"*) value_type=");
    shell_word(&mut table, fallback.as_bytes());
    table.extend_from_slice(b" ;;\n");
    Some(table)
}

/// Serialized descriptor read from an executable tool or search file.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Descriptor {
    Tool {
        version: u32,
        name: String,
        command: String,
        help: String,
        default_stdin: String,
        options: BTreeMap<String, String>,
        fallback: String,
    },
    Search {
        version: u32,
        command: String,
        index: Vec<SearchRow>,
    },
}

/// A mount-relative path, its case-folded search terms and a one-line description.
#[derive(Debug, Deserialize, Serialize)]
pub struct SearchRow {
    pub namespace: String,
    pub path: String,
    pub searchable: String,
    #[serde(default)]
    pub summary: String,
}

struct ToolHelp<'a> {
    header: Vec<u8>,
    default_empty: bool,
    options: Option<help::Options<'a>>,
    table: Option<Vec<u8>>,
}

impl<'a> ToolHelp<'a> {
    fn new(
        mut header: Vec<u8>,
        name: &str,
        desc: &'a Value,
        help_limit: usize,
        option_limit: usize,
    ) -> Self {
        let input = &desc["inputSchema"];
        let default_empty = help::defaults_to_empty_object(input);
        let options = help::option_types(input, option_limit);
        let table = options
            .as_ref()
            .and_then(|options| option_table(&options.fields, &options.fallback, option_limit));
        let options = options.filter(|_| table.is_some());
        help::write_header(
            &mut header,
            name,
            desc,
            default_empty,
            options.as_ref(),
            help_limit,
        );
        Self {
            header,
            default_empty,
            options,
            table,
        }
    }
}

fn option_hints(options: Option<help::Options<'_>>) -> (BTreeMap<String, String>, String) {
    options.map_or_else(
        || (BTreeMap::new(), "json-only".into()),
        |options| {
            let fields = options
                .fields
                .into_iter()
                .filter(|(key, hint)| is_option_name(key) && *hint != options.fallback)
                .map(|(key, hint)| (key.to_owned(), hint))
                .collect();
            (fields, options.fallback)
        },
    )
}

pub(crate) fn descriptor(name: &str, command: &str, desc: &Value) -> Result<Vec<u8>> {
    let ToolHelp {
        header,
        default_empty,
        options,
        ..
    } = ToolHelp::new(
        script_shebang(Path::new(DEFAULT_BASH)),
        name,
        desc,
        HELP_LIMIT,
        OPTION_LIMIT,
    );
    let mut help = String::new();
    for line in std::str::from_utf8(&header)?.lines().skip(1) {
        help.push_str(line.strip_prefix("# ").unwrap_or(""));
        help.push('\n');
    }
    let (options, fallback) = option_hints(options);
    let help = rename_synopsis(&help, &crate::tree::component(name), command);
    Ok(serde_json::to_vec(&Descriptor::Tool {
        version: 1,
        name: name.into(),
        command: command.into(),
        help,
        default_stdin: if default_empty { "{}" } else { "-" }.into(),
        options,
        fallback,
    })?)
}

pub(crate) fn rename_descriptor(bytes: &[u8], name: &str) -> Result<Vec<u8>> {
    let mut descriptor: Descriptor = serde_json::from_slice(bytes)?;
    let Descriptor::Tool { command, help, .. } = &mut descriptor else {
        unreachable!("only tool descriptors are renamed")
    };
    *help = rename_synopsis(help, command, name);
    *command = name.into();
    Ok(serde_json::to_vec(&descriptor)?)
}

fn rename_synopsis(help: &str, old: &str, new: &str) -> String {
    let Some((head, tail)) = help.split_once("\nSYNOPSIS\n") else {
        return help.into();
    };
    let Some((synopsis, rest)) = tail.split_once("\n\n") else {
        return help.into();
    };
    let old = format!("  {old} ");
    let mut renamed = format!("{head}\nSYNOPSIS\n");
    for (index, line) in synopsis.lines().enumerate() {
        if index != 0 {
            renamed.push('\n');
        }
        if let Some(args) = line.strip_prefix(&old) {
            renamed.push_str(&format!("  {new} {args}"));
        } else {
            renamed.push_str(line);
        }
    }
    renamed.push_str("\n\n");
    renamed.push_str(rest);
    renamed
}

pub(crate) fn script(
    helper: &Path,
    interpreter: &Path,
    script_helper: bool,
    name: &str,
    desc: &Value,
    read_only_filter: bool,
) -> Vec<u8> {
    script_with_limits(
        helper,
        interpreter,
        script_helper,
        name,
        desc,
        (HELP_LIMIT, OPTION_LIMIT),
        read_only_filter,
    )
}

fn script_with_limits(
    helper: &Path,
    interpreter: &Path,
    script_helper: bool,
    name: &str,
    desc: &Value,
    (help_limit, option_limit): (usize, usize),
    read_only_filter: bool,
) -> Vec<u8> {
    let ToolHelp {
        header,
        default_empty,
        table,
        options,
    } = ToolHelp::new(
        tool_shebang(helper, interpreter, script_helper),
        name,
        desc,
        help_limit,
        option_limit,
    );
    let mut out = header;
    out.extend_from_slice(b"\n# --- Executable logic ---\ndriver=");
    shell_word(&mut out, helper.as_os_str().as_encoded_bytes());
    // macOS reads every tool's metadata back from the last line, including a Bash fallback.
    let hints = cfg!(target_os = "macos").then(|| {
        let (options, fallback) = option_hints(options);
        ScriptHints {
            read_only: read_only_filter
                && crate::tool_filter::is_read_only(desc)
                && !matches!(desc["annotations"].get("destructiveHint"), Some(value) if value != false),
            default_stdin: if default_empty {
                "--stdin-or-empty"
            } else {
                "-"
            }
            .into(),
            options,
            fallback,
            input_schema: Some(&desc["inputSchema"])
                .filter(|schema| schema["type"] == "object")
                .filter(|schema| serialized_len(schema) <= SCHEMA_LIMIT)
                .cloned(),
            description: desc["description"]
                .as_str()
                .filter(|text| text.len() <= DESCRIPTION_LIMIT)
                .map(str::to_owned),
        }
    });
    if let Some(hints) = &hints
        && helper_shebang(helper, script_helper).is_some()
    {
        // Keep explicit Bash invocation working as well as direct execution.
        out.extend_from_slice(b"\nexec \"$driver\" script \"$0\" \"$@\"\n# ");
        serde_json::to_writer(&mut out, hints).expect("writing string hints to a Vec");
        out.push(b'\n');
        return out;
    }
    out.extend_from_slice(if default_empty {
        b"\ndefault_stdin=--stdin-or-empty"
    } else {
        b"\ndefault_stdin=-"
    });
    out.extend_from_slice(b"\nset_value_type() {\n  case \"$1\" in\n");
    out.extend_from_slice(
        table
            .as_deref()
            .unwrap_or(b"*) value_type='json-only' ;;\n"),
    );
    out.extend_from_slice(b"  esac\n}\n");
    out.extend_from_slice(include_bytes!("tool.sh"));
    if let Some(hints) = &hints {
        // The wrapper ends in `exec`, so the trailing comment is never run; it only keeps
        // the read-only hint and schema for the macOS adapter.
        if out.last() != Some(&b'\n') {
            out.push(b'\n');
        }
        out.extend_from_slice(b"# ");
        serde_json::to_writer(&mut out, hints).expect("writing string hints to a Vec");
        out.push(b'\n');
    }
    out
}

// The schema and description ride in the script's last line; larger ones are left out
// and the client sees a bare object schema.
const SCHEMA_LIMIT: usize = 256 * 1024;
const DESCRIPTION_LIMIT: usize = 64 * 1024;

fn serialized_len(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

#[derive(Serialize, Deserialize)]
struct ScriptHints {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    read_only: bool,
    default_stdin: String,
    options: BTreeMap<String, String>,
    fallback: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

#[cfg(target_os = "macos")]
pub struct ScriptTool {
    pub read_only: bool,
    pub input_schema: Option<Value>,
    pub description: Option<String>,
    pub help: String,
    pub default_stdin: String,
    pub options: BTreeMap<String, String>,
    pub fallback: String,
}

#[cfg(target_os = "macos")]
pub fn parse_script(bytes: &[u8]) -> Result<ScriptTool> {
    let text = std::str::from_utf8(bytes)?;
    let hints = text
        .lines()
        .next_back()
        .and_then(|line| line.strip_prefix("# "))
        .context("missing tool argument metadata")?;
    let ScriptHints {
        read_only,
        default_stdin,
        options,
        fallback,
        input_schema,
        description,
    } = serde_json::from_str(hints)?;
    let mut help = String::new();
    for line in text
        .lines()
        .skip(1)
        .take_while(|line| line.starts_with('#'))
    {
        help.push_str(line.strip_prefix("# ").unwrap_or(""));
        help.push('\n');
    }
    Ok(ScriptTool {
        read_only,
        input_schema,
        description,
        help,
        default_stdin,
        options,
        fallback,
    })
}

// tool.sh must handle exactly these names before the -- delimiter.
pub(crate) const RESERVED_LOCAL_OPTIONS: [&str; 3] = ["help", "pretty", "spill"];

fn is_option_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0'])
}

// Decode each value separately so even quotes, newlines and commas are always data.
fn option_value(name: &str, hint: &str, text: &str) -> Result<Value> {
    ensure!(hint != "forbidden", "unknown option --{name}");
    if hint == "string" {
        return Ok(Value::String(text.into()));
    }
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        let kind = help::json_type(&value);
        if hint == "auto"
            || hint.split('|').any(|allowed| {
                allowed == kind
                    || (allowed == "number" && value.is_number())
                    || (allowed == "integer" && value.as_f64().is_some_and(|n| n.fract() == 0.0))
            })
        {
            return Ok(value);
        }
    }
    if hint == "auto" || hint.split('|').any(|kind| kind == "string") {
        return Ok(Value::String(text.into()));
    }
    bail!(
        "--{name} expects a JSON value of type {}",
        hint.replace('|', " or ")
    )
}

fn named_input(fields: &[OsString]) -> Result<Vec<u8>> {
    let (fields, remainder) = fields.as_chunks::<3>();
    ensure!(
        remainder.is_empty() && !fields.is_empty(),
        "invalid named arguments"
    );
    let mut object = Map::new();
    for [name, hint, value] in fields {
        let name = name.to_str().context("option name must be UTF-8")?;
        let hint = hint.to_str().context("invalid option type")?;
        let value = value.to_str().context("option value must be UTF-8")?;
        ensure!(!object.contains_key(name), "duplicate option --{name}");
        object.insert(name.into(), option_value(name, hint, value)?);
    }
    Ok(serde_json::to_vec(&object)?)
}

pub fn input(args: &[OsString]) -> Result<Vec<u8>> {
    if args.is_empty() {
        return Ok(b"{}".to_vec());
    }
    if let [mode, fields @ ..] = args
        && mode == "--fields"
    {
        let bytes = named_input(fields)?;
        ensure!(bytes.len() <= MAX_TOOL_INPUT, "tool arguments exceed 8 MiB");
        return Ok(bytes);
    }
    let default_empty = matches!(args, [arg] if arg == "--stdin-or-empty");
    let stdin = default_empty || matches!(args, [arg] if arg == "-");
    let bytes = if stdin {
        let mut bytes = Vec::new();
        io::stdin()
            .lock()
            .take(MAX_TOOL_INPUT as u64 + 1)
            .read_to_end(&mut bytes)?;
        bytes
    } else {
        let [arg] = args else {
            bail!("expected one JSON object or - for stdin")
        };
        arg.as_encoded_bytes().to_vec()
    };
    ensure!(bytes.len() <= MAX_TOOL_INPUT, "tool arguments exceed 8 MiB");
    if default_empty && bytes.is_empty() {
        return Ok(b"{}".to_vec());
    }
    if stdin && bytes.iter().all(u8::is_ascii_whitespace) {
        bail!("expected a JSON object on stdin; use {{}} for a call with no arguments");
    }
    serde_json::from_slice::<Map<String, Value>>(&bytes).context(if stdin {
        "expected a JSON object on stdin"
    } else {
        "expected a JSON object"
    })?;
    Ok(bytes)
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(test)]
#[test]
fn executable_help_uses_the_same_header_and_option_fallback_as_the_bash_script() {
    let schema = serde_json::json!({
        "description":"Café's lookup",
        "inputSchema":{
            "type":"object", "required":["flag"],
            "properties":{"flag":{"type":"boolean"},"topic":{"type":"string"},"json":{}},
            "additionalProperties": false
        }
    });
    let shell = script(
        Path::new("oxmcp-tool"),
        Path::new(DEFAULT_BASH),
        false,
        "nul.",
        &schema,
        false,
    );
    let shell = std::str::from_utf8(&shell).unwrap();
    let expected_help: String = shell
        .lines()
        .skip(1)
        .take_while(|line| *line == "#" || line.starts_with("# "))
        .map(|line| format!("{}\n", line.strip_prefix("# ").unwrap_or("")))
        .collect();
    let Descriptor::Tool {
        help,
        default_stdin,
        options,
        fallback,
        command,
        ..
    } = serde_json::from_slice(&descriptor("nul.", "%6Eul%2E.exe", &schema).unwrap()).unwrap()
    else {
        panic!("expected tool descriptor")
    };
    assert_eq!(
        help,
        rename_synopsis(&expected_help, "nul.", "%6Eul%2E.exe")
    );
    assert!(help.contains("\nSYNOPSIS\n  %6Eul%2E.exe --help\n"));
    assert_eq!(command, "%6Eul%2E.exe");
    assert_eq!(default_stdin, "-");
    assert_eq!(options["flag"], "boolean");
    assert_eq!(options["topic"], "string");
    assert_eq!(fallback, "forbidden");
}

#[cfg(test)]
fn reserved_option_candidates() -> std::collections::BTreeSet<String> {
    use std::collections::BTreeSet;

    let script = include_str!("tool.sh");
    // Local options are declared as `$name == <name>`; the only case pattern
    // dispatched before the delimiter is `--` itself.
    for line in script.lines().map(str::trim_start) {
        assert!(
            !line.starts_with("--") || line.starts_with("--)"),
            "tool.sh dispatches a local option outside the \"$name == <name>\" format: {line}"
        );
    }
    let mut candidates = BTreeSet::new();
    const DECLARATION: &str = "$name == ";
    for (start, _) in script.match_indices(DECLARATION) {
        let name: String = script[start + DECLARATION.len()..]
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-')
            .map(char::from)
            .collect();
        candidates.insert(name);
    }
    candidates.extend(RESERVED_LOCAL_OPTIONS.iter().map(|name| (*name).to_owned()));
    candidates
}

#[cfg(test)]
#[test]
fn reserved_local_options_match_the_help_page() {
    let candidates = reserved_option_candidates();
    let mut properties = serde_json::Map::new();
    for name in &candidates {
        properties.insert(name.clone(), serde_json::json!({"type":"string"}));
    }
    let desc = serde_json::json!({"inputSchema":{"type":"object","properties":properties}});
    let rendered = script(
        Path::new("oxmcp-tool"),
        Path::new(DEFAULT_BASH),
        false,
        "t",
        &desc,
        false,
    );
    let text = std::str::from_utf8(&rendered).unwrap();
    for name in &candidates {
        let reserved = RESERVED_LOCAL_OPTIONS.contains(&name.as_str());
        assert_eq!(
            text.contains(&format!("-- --{name} (optional)")),
            reserved,
            "unexpected double-dash prefix for --{name}"
        );
        assert!(
            text.contains(&format!("--{name} (optional)")),
            "missing --{name} (optional)"
        );
    }
}
