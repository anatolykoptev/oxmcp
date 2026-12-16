use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use oxmcp_vfs::SERVER_FLAG;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use url::Url;
use zeroize::{Zeroize, Zeroizing};

const USAGE: &str = "\
oxmcp import claude-code --file PATH [--file PATH]...

Reads the mcpServers of Claude Code configuration files and prints the OxMCP --server arguments
each one maps to. It changes nothing: it starts no program, makes no network request, reads no
environment variable and writes no file. Only the files named with --file are read, and secrets,
URL paths and queries, and argument strings are never printed.

The first --file has the highest precedence: a name defined in an earlier file shadows the same
name in a later one. List the local scope first, then the project scope, then the user scope.";

const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SHOWN_CHARS: usize = 64;
const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
const TOKEN_SOURCE: &str = if cfg!(windows) {
    "--bearer-token-command"
} else {
    "a 0600 token file with --bearer-token-file"
};
const SERVER_FLAG_NOTE: &str =
    "the value --server cannot be passed: a named mount reads it as the start of the next server";

/// Runs `oxmcp import ARGS`.
pub fn run(args: &[OsString]) -> ExitCode {
    let files = match parse(args) {
        Ok(Parsed::Help) => return print(USAGE),
        Ok(Parsed::Files(files)) => files,
        Err(message) => return fail(&message),
    };
    match preview(&files) {
        Ok(report) => print(&report),
        Err(message) => fail(&message),
    }
}

fn print(text: &str) -> ExitCode {
    match writeln!(io::stdout().lock(), "{text}") {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => fail(&format!("cannot write the preview: {}", error.kind())),
    }
}

fn fail(message: &str) -> ExitCode {
    // stderr can belong to a reader that has gone; the exit status still reports the failure.
    let _ = writeln!(io::stderr().lock(), "oxmcp: import: {message}");
    ExitCode::FAILURE
}

enum Parsed {
    Help,
    Files(Vec<PathBuf>),
}

fn parse(args: &[OsString]) -> Result<Parsed, String> {
    let help = |arg: &OsString| arg == "--help" || arg == "-h";
    let [client, options @ ..] = args else {
        return Err("expected a client; see oxmcp import --help".into());
    };
    if help(client) && options.is_empty() {
        return Ok(Parsed::Help);
    }
    if client != "claude-code" {
        return Err("only claude-code is supported; see oxmcp import --help".into());
    }
    let mut files = Vec::new();
    let mut options = options;
    while let [option, tail @ ..] = options {
        if help(option) {
            return Ok(Parsed::Help);
        }
        if option != "--file" {
            return Err("unknown option; see oxmcp import --help".into());
        }
        let [value, tail @ ..] = tail else {
            return Err("--file requires a path".into());
        };
        if value.is_empty() {
            return Err("--file requires a path".into());
        }
        files.push(PathBuf::from(value));
        options = tail;
    }
    if files.is_empty() {
        return Err("no file given: this command reads only the files named with --file".into());
    }
    Ok(Parsed::Files(files))
}

// A configuration can hold literal tokens. The file buffer and every string value of the parsed
// document are overwritten when the file is done. Copies that the JSON and URL parsers make while
// they work, and the object keys, are only freed.
struct Document(Value);

impl Drop for Document {
    fn drop(&mut self) {
        scrub(&mut self.0);
    }
}

fn scrub(value: &mut Value) {
    match value {
        Value::String(text) => text.zeroize(),
        Value::Array(items) => items.iter_mut().for_each(scrub),
        Value::Object(fields) => fields.values_mut().for_each(scrub),
        _ => {}
    }
}

fn read_config(path: &Path) -> Result<Document, String> {
    let shown = path.display();
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("cannot read {shown}: {}", error.kind()))?;
    if !metadata.is_file() {
        return Err(format!("{shown} is not a regular file"));
    }
    let file =
        File::open(path).map_err(|error| format!("cannot read {shown}: {}", error.kind()))?;
    // Sized up front so that reading never reallocates and leaves an unscrubbed copy behind.
    let capacity = metadata.len().min(MAX_FILE_BYTES) as usize + 1;
    let mut bytes = Zeroizing::new(Vec::<u8>::with_capacity(capacity));
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {shown}: {}", error.kind()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(format!("{shown} is larger than {MAX_FILE_BYTES} bytes"));
    }
    let json = bytes.strip_prefix(&UTF8_BOM).unwrap_or(bytes.as_slice());
    serde_json::from_slice(json).map(Document).map_err(|error| {
        format!(
            "{shown} is not valid JSON ({:?} error at line {} column {})",
            error.classify(),
            error.line(),
            error.column()
        )
    })
}

fn label(path: &Path) -> String {
    path.file_name()
        .map_or_else(|| "?".into(), |name| plain(&name.to_string_lossy()))
}

fn plain(text: &str) -> String {
    text.chars()
        .take(MAX_SHOWN_CHARS)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

// A program or header name is printed only when it looks like a name, not like a command line.
fn identifier(text: &str) -> String {
    let name = !text.is_empty()
        && text.len() <= MAX_SHOWN_CHARS
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-'));
    if name {
        text.into()
    } else {
        "<redacted>".into()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Importable,
    NeedsReview,
    Unsupported,
    Invalid,
    Shadowed,
}

impl Status {
    const ALL: [Self; 5] = [
        Self::Importable,
        Self::NeedsReview,
        Self::Unsupported,
        Self::Invalid,
        Self::Shadowed,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Importable => "importable",
            Self::NeedsReview => "needs-review",
            Self::Unsupported => "unsupported",
            Self::Invalid => "invalid",
            Self::Shadowed => "shadowed",
        }
    }
}

struct Row {
    name: String,
    file: usize,
    transport: String,
    target: String,
    mount: Option<String>,
    status: Status,
    notes: Vec<String>,
    endpoint: Option<Vec<u8>>,
}

impl Row {
    fn new(name: &str, file: usize) -> Self {
        Self {
            name: plain(name),
            file,
            transport: "-".into(),
            target: "-".into(),
            mount: None,
            status: Status::Importable,
            notes: Vec::new(),
            endpoint: None,
        }
    }

    fn raise(&mut self, status: Status, note: impl Into<String>) {
        self.status = self.status.max(status);
        self.notes.push(note.into());
    }
}

enum Placeholder {
    Named { name: String, default: bool },
    Unrecognised,
}

fn placeholders(text: &str) -> Vec<Placeholder> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            found.push(Placeholder::Unrecognised);
            break;
        };
        let (name, default) = match after[..end].split_once(":-") {
            Some((name, _)) => (name, true),
            None => (&after[..end], false),
        };
        let valid = name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        found.push(if valid {
            Placeholder::Named {
                name: name.into(),
                default,
            }
        } else {
            Placeholder::Unrecognised
        });
        rest = &after[end + 1..];
    }
    found
}

fn note_variables<'a>(row: &mut Row, field: &str, texts: impl IntoIterator<Item = &'a str>) {
    let mut names: Vec<String> = Vec::new();
    let mut unrecognised = false;
    for text in texts {
        for placeholder in placeholders(text) {
            match placeholder {
                Placeholder::Named { name, .. } => {
                    let name = identifier(&name);
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
                Placeholder::Unrecognised => unrecognised = true,
            }
        }
    }
    if !names.is_empty() {
        row.raise(
            Status::NeedsReview,
            format!(
                "{field}: variables {} are not expanded by OxMCP",
                names.join(", ")
            ),
        );
    }
    if unrecognised {
        row.raise(
            Status::NeedsReview,
            format!("{field}: unrecognised placeholder syntax is left unexpanded"),
        );
    }
}

fn unmapped(row: &mut Row, fields: &Map<String, Value>, handled: &[&str]) {
    for key in fields.keys().filter(|key| !handled.contains(&key.as_str())) {
        row.raise(
            Status::NeedsReview,
            format!("field {} is not carried over", identifier(key)),
        );
    }
}

fn analyse(name: &str, entry: &Value, file: usize) -> Row {
    let mut row = Row::new(name, file);
    if name.is_empty() {
        row.raise(Status::Invalid, "server name is empty");
    }
    let naming = if cfg!(windows) {
        oxmcp_vfs::NamingPolicy::Windows
    } else {
        oxmcp_vfs::NamingPolicy::Posix
    };
    if naming.reserves_server_name(name) {
        row.notes.push(
            "the name is reserved at the mount root; the mount publishes it under a ~server- prefix"
                .into(),
        );
    }
    if name == SERVER_FLAG {
        row.raise(Status::Unsupported, SERVER_FLAG_NOTE);
    }
    let Some(fields) = entry.as_object() else {
        row.raise(Status::Invalid, "the entry is not a JSON object");
        return row;
    };
    let kind = match fields.get("type") {
        None => None,
        Some(Value::String(kind)) => Some(kind.as_str()),
        Some(_) => {
            row.raise(Status::Invalid, "\"type\" is not a string");
            return row;
        }
    };
    match kind {
        Some("http" | "streamable-http") => http(&mut row, fields),
        Some("stdio") => stdio(&mut row, fields),
        None if fields.contains_key("command") => stdio(&mut row, fields),
        None if fields.contains_key("url") => row.raise(
            Status::Invalid,
            "\"url\" without \"type\": Claude Code reads this as stdio and skips it",
        ),
        None => row.raise(Status::Invalid, "neither \"type\" nor \"command\" is set"),
        Some(other) => unsupported_type(&mut row, fields, other),
    }
    if row.status > Status::NeedsReview {
        row.mount = None;
    }
    row
}

fn unsupported_type(row: &mut Row, fields: &Map<String, Value>, kind: &str) {
    row.transport = identifier(kind);
    match fields.get("url").and_then(Value::as_str) {
        Some(raw) if !placeholders(raw).is_empty() => {
            row.target = "<url with variables>".into();
            note_variables(row, "url", [raw]);
        }
        Some(raw) => {
            if let Some(url) = Url::parse(raw).ok().filter(|url| url.host_str().is_some()) {
                row.target = describe(&url);
            }
        }
        None => {}
    }
    let reason = match kind {
        "sse" => {
            "sse is not an OxMCP transport; the URL may also answer as http, which was not probed"
        }
        "ws" => "ws is not an OxMCP transport",
        "sdk" => "sdk servers are skipped by Claude Code itself",
        _ => "this type is not an OxMCP transport",
    };
    row.raise(Status::Unsupported, reason);
}

enum Bearer {
    Env(String),
    Literal,
}

fn http(row: &mut Row, fields: &Map<String, Value>) {
    row.transport = "http".into();
    unmapped(
        row,
        fields,
        &["type", "url", "headers", "headersHelper", "oauth"],
    );
    let bearer = headers(row, fields);
    if fields.contains_key("headersHelper") {
        row.raise(
            Status::Unsupported,
            "headersHelper was not run; its output is a set of headers, which OxMCP cannot send",
        );
    }
    if fields.contains_key("oauth") {
        row.raise(
            Status::Unsupported,
            "oauth: the server signs in with OAuth; no credentials were carried",
        );
    }
    let Some(raw) = fields.get("url").and_then(Value::as_str) else {
        row.raise(Status::Invalid, "\"url\" is missing or not a string");
        return;
    };
    if !placeholders(raw).is_empty() {
        variable_url(row, raw, bearer.is_some());
        return;
    }
    let Ok(url) = Url::parse(raw) else {
        row.raise(Status::Invalid, "\"url\" is not a valid URL");
        return;
    };
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        row.raise(Status::Invalid, "\"url\" is not an http or https URL");
        return;
    }
    row.target = describe(&url);
    row.endpoint = Some(http_endpoint(&url));
    if !url.username().is_empty() || url.password().is_some() {
        row.raise(
            Status::NeedsReview,
            "url contains credentials (not shown); OxMCP sends them as HTTP Basic",
        );
    }
    if url.query().is_some() {
        row.notes.push("url has a query (not shown)".into());
    }
    if bearer.is_some() {
        match oxmcp_vfs::bearer_refusal(&url) {
            Some(oxmcp_vfs::BearerRefusal::UrlCredentials) => row.raise(
                Status::Invalid,
                "a bearer token cannot be combined with credentials in the server URL",
            ),
            Some(oxmcp_vfs::BearerRefusal::PlainHttp) => row.raise(
                Status::Invalid,
                format!(
                    "OxMCP refuses to send a bearer token over plain http to {}; use https (http is only allowed for loopback hosts)",
                    url.host_str().unwrap_or("?")
                ),
            ),
            None => {}
        }
    }
    let flag = match bearer {
        Some(Bearer::Env(var)) => format!(" --bearer-token-env {var}"),
        Some(Bearer::Literal) | None => String::new(),
    };
    row.mount = Some(format!("--server {} {}{flag}", row.name, row.target));
}

fn variable_url(row: &mut Row, raw: &str, bearer: bool) {
    let scheme = raw.split_once("://").map(|(scheme, _)| scheme);
    let Some(scheme) = scheme.filter(|scheme| matches!(*scheme, "http" | "https")) else {
        row.raise(Status::Invalid, "\"url\" is not an http or https URL");
        return;
    };
    row.target = format!("{scheme}://<url with variables>");
    note_variables(row, "url", [raw]);
    if bearer && scheme == "http" {
        row.raise(
            Status::NeedsReview,
            "OxMCP refuses a bearer token over plain http unless the host is loopback; the host is not known until the variables are resolved",
        );
    }
}

fn headers(row: &mut Row, fields: &Map<String, Value>) -> Option<Bearer> {
    let headers = match fields.get("headers") {
        None => return None,
        Some(Value::Object(headers)) => headers,
        Some(_) => {
            row.raise(Status::Invalid, "\"headers\" is not an object");
            return None;
        }
    };
    let authorizations = headers
        .keys()
        .filter(|name| name.eq_ignore_ascii_case("authorization"))
        .count();
    if authorizations > 1 {
        row.raise(
            Status::Invalid,
            "more than one Authorization header (the names differ only in case); no credential was chosen",
        );
    }
    let mut bearer = None;
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("authorization") {
            row.raise(
                Status::Unsupported,
                format!(
                    "header {} cannot be sent (OxMCP has no static-header option); its value is not shown",
                    identifier(name)
                ),
            );
            continue;
        }
        if authorizations > 1 {
            continue;
        }
        let token = value.as_str().and_then(|value| {
            let (scheme, token) = value.split_once(char::is_whitespace)?;
            scheme
                .eq_ignore_ascii_case("bearer")
                .then_some(token.trim())
        });
        let Some(token) = token else {
            row.raise(
                Status::Unsupported,
                "Authorization is not a Bearer token; OxMCP sends only bearer tokens, and the value is not shown",
            );
            continue;
        };
        bearer = Some(match placeholders(token).as_slice() {
            [Placeholder::Named { name, default }]
                if token.starts_with("${") && token.find('}') == Some(token.len() - 1) =>
            {
                if *default {
                    row.raise(
                        Status::NeedsReview,
                        "Authorization has a default value (not shown) that OxMCP cannot carry",
                    );
                }
                let var = identifier(name);
                if var == "<redacted>" {
                    row.raise(
                        Status::NeedsReview,
                        "Authorization names a variable that cannot be shown",
                    );
                    Bearer::Literal
                } else {
                    row.notes.push(format!(
                        "Authorization uses ${{{var}}}; the variable must be set in the mounting process, and {TOKEN_SOURCE} keeps the token out of the environment"
                    ));
                    Bearer::Env(var)
                }
            }
            _ => {
                row.raise(
                    Status::NeedsReview,
                    format!("Authorization: <redacted, literal>; replace it with {TOKEN_SOURCE}"),
                );
                Bearer::Literal
            }
        });
    }
    bearer
}

fn stdio(row: &mut Row, fields: &Map<String, Value>) {
    row.transport = "stdio".into();
    unmapped(row, fields, &["type", "command", "args", "env"]);
    let Some(command) = fields
        .get("command")
        .and_then(Value::as_str)
        .filter(|command| !command.is_empty())
    else {
        row.raise(
            Status::Invalid,
            "\"command\" is missing, empty or not a string",
        );
        return;
    };
    let mut args = Vec::new();
    match fields.get("args") {
        None => {}
        Some(Value::Array(list)) => {
            for item in list {
                let Some(arg) = item.as_str() else {
                    row.raise(
                        Status::Invalid,
                        "\"args\" holds a value that is not a string",
                    );
                    return;
                };
                args.push(arg);
            }
        }
        Some(_) => {
            row.raise(Status::Invalid, "\"args\" is not an array");
            return;
        }
    }
    match fields.get("env") {
        None => {}
        Some(Value::Object(env)) if env.is_empty() => {}
        Some(Value::Object(env)) => {
            let keys: Vec<String> = env.keys().map(|key| identifier(key)).collect();
            row.raise(
                Status::Unsupported,
                format!(
                    "env keys [{}] cannot be passed to the child; values are not shown",
                    keys.join(", ")
                ),
            );
        }
        Some(_) => {
            row.raise(Status::Invalid, "\"env\" is not an object");
            return;
        }
    }
    if std::iter::once(command)
        .chain(args.iter().copied())
        .any(|part| part == SERVER_FLAG)
    {
        row.raise(Status::Unsupported, SERVER_FLAG_NOTE);
    }
    note_variables(
        row,
        "command and args",
        std::iter::once(command).chain(args.iter().copied()),
    );
    row.raise(
        Status::NeedsReview,
        "the program runs as you when mounted and a config file can come from a repository: review the command before mounting",
    );
    let program = identifier(command.rsplit(['/', '\\']).next().unwrap_or(command));
    row.target = format!("{program} [{} args not shown]", args.len());
    row.endpoint = Some(digest(
        std::iter::once(b"stdio".as_slice()).chain(
            std::iter::once(command)
                .chain(args.iter().copied())
                .map(str::as_bytes),
        ),
    ));
    row.mount = Some(format!(
        "--server {} stdio:// --command {}",
        row.name, row.target
    ));
}

// Scheme, host and port only: a path or query can carry a secret.
fn describe(url: &Url) -> String {
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let mut shown = format!("{}://{}{port}", url.scheme(), url.host_str().unwrap_or("?"));
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        shown.push_str("/<path>");
    }
    shown
}

// Endpoints are compared by digest, so no query or argument is kept in a key.
fn digest<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    hash.finalize().to_vec()
}

// Claude Code treats two URLs as one endpoint when they differ only in scheme or host case,
// the default port or a trailing slash.
fn http_endpoint(url: &Url) -> Vec<u8> {
    let port = url.port_or_known_default().unwrap_or(0).to_be_bytes();
    digest([
        b"http".as_slice(),
        url.scheme().as_bytes(),
        url.host_str().unwrap_or("").as_bytes(),
        &port[..],
        url.path().trim_end_matches('/').as_bytes(),
        &[u8::from(url.query().is_some())],
        url.query().unwrap_or("").as_bytes(),
    ])
}

fn preview(files: &[PathBuf]) -> Result<String, String> {
    let mut rows: Vec<Row> = Vec::new();
    let mut labels = Vec::new();
    let mut notices = Vec::new();
    let mut ignored_projects = 0;
    let mut first_file: HashMap<String, usize> = HashMap::new();
    for (index, path) in files.iter().enumerate() {
        let document = read_config(path)?;
        let name = label(path);
        let Some(root) = document.0.as_object() else {
            return Err(format!(
                "{} has no JSON object at the top level",
                path.display()
            ));
        };
        if let Some(projects) = root.get("projects").and_then(Value::as_object) {
            ignored_projects += projects.len();
        }
        match root.get("mcpServers") {
            None => notices.push(format!("file {} ({name}) has no mcpServers", index + 1)),
            Some(Value::Object(servers)) => {
                for (server, entry) in servers {
                    let mut row = analyse(server, entry, index);
                    if let Some(&first) = first_file.get(server) {
                        row.status = Status::Shadowed;
                        row.notes = vec![format!("shadowed by file {}", first + 1)];
                        row.mount = None;
                        row.endpoint = None;
                    } else {
                        first_file.insert(server.clone(), index);
                    }
                    rows.push(row);
                }
            }
            Some(_) => return Err(format!("{}: mcpServers is not an object", path.display())),
        }
        labels.push(name);
    }
    mark_duplicate_endpoints(&mut rows);
    Ok(render(&rows, &labels, &notices, ignored_projects))
}

fn mark_duplicate_endpoints(rows: &mut [Row]) {
    let mut first: HashMap<Vec<u8>, String> = HashMap::new();
    for row in rows.iter_mut().filter(|row| row.mount.is_some()) {
        let Some(key) = row.endpoint.clone() else {
            continue;
        };
        match first.get(&key) {
            Some(other) => {
                let note = format!(
                    "same endpoint as \"{other}\" (scheme and host case, default port and trailing slash are ignored); both names would mount"
                );
                row.raise(Status::NeedsReview, note);
            }
            None => {
                first.insert(key, row.name.clone());
            }
        }
    }
}

fn render(rows: &[Row], labels: &[String], notices: &[String], ignored_projects: usize) -> String {
    let mut lines = vec![
        format!(
            "oxmcp import preview: {} files, {} entries",
            labels.len(),
            rows.len()
        ),
        "nothing was run, connected, read from the environment or written".to_owned(),
    ];
    lines.extend(notices.iter().cloned());
    for row in rows {
        lines.push(String::new());
        lines.push(format!(
            "{}  file {} ({})  {}  {}",
            row.name,
            row.file + 1,
            labels[row.file],
            row.transport,
            row.target
        ));
        lines.push(format!("  status: {}", row.status.label()));
        if let Some(mount) = &row.mount {
            lines.push(format!("  would mount: {mount}"));
        }
        lines.extend(row.notes.iter().map(|note| format!("  note: {note}")));
    }
    lines.push(String::new());
    if ignored_projects > 0 {
        lines.push(format!(
            "ignored: {ignored_projects} \"projects\" entries (only the top-level mcpServers is read)"
        ));
    }
    lines.push(
        "not examined: Claude Code approvals and disabled-server lists, plugin and claude.ai connector servers"
            .to_owned(),
    );
    let counts: Vec<String> = Status::ALL
        .iter()
        .filter_map(|status| {
            let count = rows.iter().filter(|row| row.status == *status).count();
            (count > 0).then(|| format!("{count} {}", status.label()))
        })
        .collect();
    let detail = if counts.is_empty() {
        String::new()
    } else {
        format!(": {}", counts.join(", "))
    };
    lines.push(format!("summary: {} entries{detail}", rows.len()));
    lines.join("\n")
}
