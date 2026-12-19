// Modified in OxMCP.
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use oxmcp_ioctl::bm25::{self, append_visible};
use serde_json::Value;

const USAGE: &str = "\
oxmcp result-search [--limit N] [--] FILE TERM...
oxmcp result-search --literal [--limit N] [--] FILE TERM...
oxmcp result-search --bm25 [--limit N] [--] FILE TERM...
oxmcp result-search --session [--] FILE

Searches one saved text result. It is read-only: it opens FILE for reading, starts no program,
makes no network request and reads no environment variable.

By default, show one literal line followed by one BM25 passage. Identical single-line
passages are omitted. If ranking is unavailable, show just the literal result.
--literal or an explicit --limit selects literal lines only. In a session set
\"bm25\":false for literal lines or omit both bm25 and limit for the combined result.

A line matches when it contains every TERM, in any order and anywhere. Each TERM is a literal
argument, not a pattern, and is never split on spaces. Search compares lowercase Unicode characters.
A line that contains the terms in the given order, joined by one space, ranks before the
other matching lines. Within each rank lines keep file order.

The literal output starts with a summary line, then one LINE:TEXT row per shown line.
  lines      lines scanned
  matches    matching lines in the whole file, not only the shown ones
  phrase     matching lines that contain the terms in order
  shown      literal rows printed (default 1, --literal default 20, largest 1000)
  truncated  yes when matches exceeds shown
TEXT is the line, or a window of about 200 bytes around its first hit with ... at each cut end.
Control characters are printed as escapes. Use -- before a TERM or FILE that starts with -.

--bm25 ranks UTF-8 passages by keyword relevance (default 3, file up to 32 MiB).
Any query word can match. Results show inclusive line ranges, in score order.
In a session, add \"bm25\":true to a request. Ranking scans the snapshot independently.

--session reads FILE once into memory and answers one JSON request per
stdin line with one JSON line on stdout, until stdin closes:
  {\"terms\":[\"upstream\",\"timeout\"],\"limit\":5}
  {\"ok\":true,\"result\":\"...\"}   or   {\"ok\":false,\"error\":\"...\"}
limit is optional. result is exactly what the one-shot command prints for the same FILE, TERMs and
limit. A bad request gets an error reply and the session goes on.
The session searches the snapshot taken at start. Changes to FILE, or deleting it, are never seen:
start a new session to see them. The first search scans the snapshot. A later search with a
term of at least three bytes after lowercasing builds an index. After 60 seconds without a request,
the index is released and the next search scans again. The snapshot stays in memory until stdin
closes. Nothing is written to disk. A FILE over 32 MiB is refused; use the one-shot
command, which streams. The index adds at most about 70 MiB. A file with too many lines or too
varied a text is searched without it, giving the same output more slowly.";

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 1000;
const MAX_TERMS: usize = 16;
const MAX_TERM_BYTES: usize = 256;
const READ_BUFFER: usize = 64 * 1024;
const BEFORE: usize = 80;
const AFTER: usize = 120;
const MAX_SNAPSHOT_BYTES: u64 = 32 << 20;
const MAX_LINES: usize = 1 << 22;
const MAX_POSTINGS: usize = 1 << 23;
const MAX_BUCKETS: usize = 1 << 20;
const GRAM: usize = 3;
const PROBE_LISTS: usize = 8;
const IDLE_INDEX: Duration = Duration::from_secs(60);
// Every term escaped as \u00XX, plus the keys and the limit.
const MAX_REQUEST_BYTES: usize = MAX_TERMS * MAX_TERM_BYTES * 6 + 1024;

/// Runs `oxmcp result-search ARGS`.
pub fn run(args: &[OsString]) -> ExitCode {
    let result = match parse(args) {
        Ok(Parsed::Help) => return print(USAGE),
        Ok(Parsed::Session { file }) => return session(&file),
        Ok(Parsed::Search { file, terms, mode }) => search_file(&file, &terms, mode),
        Err(message) => return fail(&message),
    };
    match result {
        Ok(text) => print(&text),
        Err(message) => fail(&message),
    }
}

fn print(text: &str) -> ExitCode {
    match writeln!(io::stdout().lock(), "{text}") {
        Ok(()) => ExitCode::SUCCESS,
        // A reader such as head may stop before the report is written.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => fail(&format!("cannot write the report: {}", error.kind())),
    }
}

fn fail(message: &str) -> ExitCode {
    // stderr can belong to a reader that has gone; the exit status still reports the failure.
    let _ = writeln!(io::stderr().lock(), "oxmcp: result-search: {message}");
    ExitCode::FAILURE
}

enum Mode {
    Combined,
    Literal(usize),
    Ranked(usize),
}

fn mode(ranked: Option<bool>, limit: Option<usize>) -> Mode {
    match (ranked, limit) {
        (None, None) => Mode::Combined,
        (Some(true), _) => Mode::Ranked(limit.unwrap_or(bm25::DEFAULT_LIMIT)),
        _ => Mode::Literal(limit.unwrap_or(DEFAULT_LIMIT)),
    }
}

enum Parsed {
    Help,
    Session {
        file: PathBuf,
    },
    Search {
        mode: Mode,
        file: PathBuf,
        terms: Vec<String>,
    },
}

fn check_limit(limit: Option<u64>) -> Result<usize, String> {
    match limit {
        Some(limit) if (1..=MAX_LIMIT as u64).contains(&limit) => Ok(limit as usize),
        _ => Err(format!(
            "limit must be a whole number from 1 to {MAX_LIMIT}"
        )),
    }
}

fn parse_limit(text: &str) -> Result<usize, String> {
    let digits = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    check_limit(text.parse().ok().filter(|_| digits)).map_err(|error| format!("--{error}"))
}

fn check_terms(terms: &[&str]) -> Result<Vec<String>, String> {
    if terms.is_empty() || terms.len() > MAX_TERMS {
        return Err(format!(
            "expected between 1 and {MAX_TERMS} terms; see oxmcp result-search --help"
        ));
    }
    terms
        .iter()
        .map(|term| {
            if term.is_empty() || term.len() > MAX_TERM_BYTES || term.chars().any(char::is_control)
            {
                return Err(format!(
                    "a term must be 1 to {MAX_TERM_BYTES} bytes without control characters"
                ));
            }
            Ok((*term).to_owned())
        })
        .collect()
}

fn parse(args: &[OsString]) -> Result<Parsed, String> {
    let mut limit = None;
    let mut ranked = None;
    let mut session = false;
    let mut positional = Vec::new();
    let mut options = true;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let text = arg.to_str().filter(|_| options);
        if let Some(text) = text {
            let value = match text {
                "--" => {
                    options = false;
                    continue;
                }
                "--help" | "-h" => return Ok(Parsed::Help),
                "--bm25" | "--literal" => {
                    if ranked.replace(text == "--bm25").is_some() {
                        return Err("choose --bm25 or --literal only once".into());
                    }
                    continue;
                }
                "--session" => {
                    if std::mem::replace(&mut session, true) {
                        return Err("--session was given twice".into());
                    }
                    continue;
                }
                "--limit" => Some(
                    args.next()
                        .and_then(|value| value.to_str())
                        .ok_or("--limit needs a number")?,
                ),
                _ => text.strip_prefix("--limit="),
            };
            if let Some(value) = value {
                if limit.replace(parse_limit(value)?).is_some() {
                    return Err("--limit was given twice".into());
                }
                continue;
            }
            if text.starts_with('-') {
                return Err(format!(
                    "unknown option {text}; see oxmcp result-search --help"
                ));
            }
        }
        positional.push(arg);
    }
    if session {
        if ranked.is_some() {
            return Err("set bm25 in each session request".into());
        }
        let [file] = positional.as_slice() else {
            return Err("--session takes exactly one FILE; see oxmcp result-search --help".into());
        };
        if limit.is_some() {
            return Err("--session takes no --limit; send limit in each request".into());
        }
        return Ok(Parsed::Session {
            file: PathBuf::from(file),
        });
    }
    let [file, terms @ ..] = positional.as_slice() else {
        return Err("expected FILE and at least one TERM; see oxmcp result-search --help".into());
    };
    let terms = terms
        .iter()
        .map(|term| term.to_str().ok_or("terms must be UTF-8"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Parsed::Search {
        mode: mode(ranked, limit),
        file: PathBuf::from(file),
        terms: check_terms(&terms)?,
    })
}

fn open_regular(path: &Path) -> Result<File, String> {
    let name = path.display();
    // A FIFO would block the open, and a directory or device is not a saved result.
    let metadata = fs::metadata(path).map_err(|error| format!("{name}: {}", error.kind()))?;
    if !metadata.is_file() {
        return Err(format!("{name}: not a regular file"));
    }
    File::open(path).map_err(|error| format!("{name}: {}", error.kind()))
}

fn search_file(path: &Path, terms: &[String], mode: Mode) -> Result<String, String> {
    let file = open_regular(path)?;
    let limit = match mode {
        Mode::Literal(limit) => limit,
        Mode::Combined
            if file.metadata().map_err(|e| e.to_string())?.len() > MAX_SNAPSHOT_BYTES =>
        {
            1
        }
        _ => return Snapshot::read(file, path)?.answer(terms, mode),
    };
    scan(BufReader::with_capacity(READ_BUFFER, file), terms, limit)
        .map(|report| render(&report, limit))
        .map_err(|error| format!("{}: cannot read: {}", path.display(), error.kind()))
}

// A literal that is matched byte by byte against the lowercase input.
struct Needle {
    pattern: Vec<u8>,
    fail: Vec<usize>,
    state: usize,
    seen: bool,
}

impl Needle {
    fn new(text: &str) -> Self {
        let pattern = text
            .chars()
            .flat_map(char::to_lowercase)
            .collect::<String>()
            .into_bytes();
        let mut fail = vec![0; pattern.len()];
        let mut matched = 0;
        for at in 1..pattern.len() {
            while matched > 0 && pattern[at] != pattern[matched] {
                matched = fail[matched - 1];
            }
            if pattern[at] == pattern[matched] {
                matched += 1;
            }
            fail[at] = matched;
        }
        Self {
            pattern,
            fail,
            state: 0,
            seen: false,
        }
    }

    // Returns true when this byte completes the first occurrence on the line.
    fn step(&mut self, byte: u8) -> bool {
        if self.seen {
            return false;
        }
        while self.state > 0 && self.pattern[self.state] != byte {
            self.state = self.fail[self.state - 1];
        }
        if self.pattern[self.state] == byte {
            self.state += 1;
        }
        self.seen = self.state == self.pattern.len();
        self.seen
    }

    fn reset(&mut self) {
        self.state = 0;
        self.seen = false;
    }
}

// The lowercase bytes of one line that the needles compare, one input byte at a time.
// An invalid byte becomes 0xff, which no term contains.
#[derive(Default)]
struct Fold {
    partial: [u8; 4],
    len: usize,
}

#[derive(Default)]
struct Folded {
    bytes: [u8; 16],
    len: usize,
}

impl Folded {
    fn push(&mut self, byte: u8) {
        self.bytes[self.len] = byte;
        self.len += 1;
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl Fold {
    // One call yields at most an invalid marker and the lowercase form of one character.
    fn push(&mut self, byte: u8) -> Folded {
        let mut out = Folded::default();
        // A UTF-8 character may straddle reads, so it is decoded here and not by the caller.
        if self.len > 0 && byte & 0xc0 != 0x80 {
            self.len = 0;
            out.push(0xff);
        }
        if byte.is_ascii() {
            out.push(byte.to_ascii_lowercase());
            return out;
        }
        self.partial[self.len] = byte;
        self.len += 1;
        let ch = match std::str::from_utf8(&self.partial[..self.len]) {
            Ok(s) => s.chars().next(),
            Err(error) if error.error_len().is_none() => return out,
            Err(_) => None,
        };
        self.len = 0;
        let Some(ch) = ch else {
            out.push(0xff);
            return out;
        };
        for lower in ch.to_lowercase() {
            for &b in lower.encode_utf8(&mut [0; 4]).as_bytes() {
                out.push(b);
            }
        }
        out
    }
}

// The bytes around one hit: what came before it, the hit, and what follows within AFTER bytes.
struct Window {
    text: Vec<u8>,
    cut_start: bool,
    after: usize,
    cut_end: bool,
}

impl Window {
    fn extend(&mut self, byte: u8) {
        if self.after > 0 {
            self.text.push(byte);
            self.after -= 1;
        } else {
            self.cut_end = true;
        }
    }

    fn show(&self) -> String {
        let mut bytes = self.text.as_slice();
        if !self.cut_end {
            bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        }
        if self.cut_start {
            let start = bytes.iter().take_while(|byte| *byte & 0xC0 == 0x80).count();
            bytes = &bytes[start..];
        }
        if self.cut_end
            && let Err(error) = std::str::from_utf8(bytes)
            && error.error_len().is_none()
        {
            bytes = &bytes[..error.valid_up_to()];
        }
        let mut shown = String::new();
        if self.cut_start {
            shown.push_str("...");
        }
        append_visible(&mut shown, &String::from_utf8_lossy(bytes));
        if self.cut_end {
            shown.push_str("...");
        }
        shown
    }
}

struct Hit {
    line: u64,
    text: String,
}

struct Report {
    lines: u64,
    matches: u64,
    phrase: u64,
    phrase_hits: Vec<Hit>,
    other_hits: Vec<Hit>,
}

impl Report {
    fn new() -> Self {
        Self {
            lines: 0,
            matches: 0,
            phrase: 0,
            phrase_hits: Vec::new(),
            other_hits: Vec::new(),
        }
    }
}

// Counts the line that was just fed, keeps its excerpt while a list has room, and clears it.
fn finish(line: &mut Line, report: &mut Report, number: u64, limit: usize) {
    if line.matched() {
        report.matches += 1;
        let phrase = line.phrase.is_some();
        report.phrase += u64::from(phrase);
        let hits = if phrase {
            &mut report.phrase_hits
        } else {
            &mut report.other_hits
        };
        if hits.len() < limit
            && let Some(window) = line.phrase.as_ref().or(line.first.as_ref())
        {
            hits.push(Hit {
                line: number,
                text: window.show(),
            });
        }
    }
    line.reset();
}

// The state of the line being read. Its size depends on the terms, never on the line.
struct Line {
    // The terms in order, then the phrase.
    needles: Vec<Needle>,
    ring: VecDeque<u8>,
    ring_len: usize,
    fold: Fold,
    cut_start: bool,
    started: bool,
    first: Option<Window>,
    phrase: Option<Window>,
}

impl Line {
    fn new(terms: &[String]) -> Self {
        let mut needles: Vec<_> = terms.iter().map(|term| Needle::new(term)).collect();
        let phrase = Needle::new(&terms.join(" "));
        let ring_len = BEFORE + phrase.pattern.len();
        needles.push(phrase);
        Self {
            needles,
            ring: VecDeque::with_capacity(ring_len),
            ring_len,
            fold: Fold::default(),
            cut_start: false,
            started: false,
            first: None,
            phrase: None,
        }
    }

    fn window(&self) -> Window {
        Window {
            text: self.ring.iter().copied().collect(),
            cut_start: self.cut_start,
            after: AFTER,
            cut_end: false,
        }
    }

    fn feed(&mut self, byte: u8) {
        for window in [&mut self.first, &mut self.phrase].into_iter().flatten() {
            window.extend(byte);
        }
        if self.ring.len() == self.ring_len {
            self.ring.pop_front();
            self.cut_start = true;
        }
        self.ring.push_back(byte);
        self.started = true;
        for &folded in self.fold.push(byte).as_slice() {
            self.match_byte(folded);
        }
    }

    fn match_byte(&mut self, byte: u8) {
        let (phrase, terms) = self.needles.split_last_mut().expect("the phrase needle");
        let mut term_done = false;
        for term in terms {
            term_done |= term.step(byte);
        }
        let phrase_done = phrase.step(byte);
        if term_done && self.first.is_none() {
            self.first = Some(self.window());
        }
        if phrase_done && self.phrase.is_none() {
            self.phrase = Some(self.window());
        }
    }

    fn matched(&self) -> bool {
        let (_, terms) = self.needles.split_last().expect("the phrase needle");
        terms.iter().all(|term| term.seen)
    }

    fn reset(&mut self) {
        self.needles.iter_mut().for_each(Needle::reset);
        self.ring.clear();
        self.fold.len = 0;
        self.cut_start = false;
        self.started = false;
        self.first = None;
        self.phrase = None;
    }
}

fn scan(mut reader: impl BufRead, terms: &[String], limit: usize) -> io::Result<Report> {
    let mut report = Report::new();
    let mut line = Line::new(terms);
    let end_line = |line: &mut Line, report: &mut Report| {
        report.lines += 1;
        finish(line, report, report.lines, limit);
    };
    loop {
        let buffer = match reader.fill_buf() {
            Ok(buffer) => buffer,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if buffer.is_empty() {
            break;
        }
        let length = buffer.len();
        for &byte in buffer {
            if byte == b'\n' {
                end_line(&mut line, &mut report);
            } else {
                line.feed(byte);
            }
        }
        reader.consume(length);
    }
    if line.started {
        end_line(&mut line, &mut report);
    }
    Ok(report)
}

// Trigram postings over the folded bytes of each line: bucket -> ascending line numbers. Two
// trigrams may share a bucket, which adds candidates but never drops one. Every candidate is
// checked by the scan engine, so the output is the scan's.
struct Index {
    starts: Vec<u32>,
    offsets: Vec<u32>,
    postings: Vec<u32>,
}

fn bucket(gram: &[u8], count: usize) -> usize {
    let key = u32::from(gram[0]) << 16 | u32::from(gram[1]) << 8 | u32::from(gram[2]);
    (key.wrapping_mul(0x9E37_79B1) >> (32 - count.ilog2())) as usize
}

// Calls emit for every GRAM folded bytes in a row on the line, none of them invalid.
fn grams(line: &[u8], mut emit: impl FnMut(&[u8])) {
    let mut fold = Fold::default();
    let mut window = [0; GRAM];
    let mut run = 0;
    for &byte in line {
        for &folded in fold.push(byte).as_slice() {
            if folded == 0xff {
                run = 0;
                continue;
            }
            window.rotate_left(1);
            window[GRAM - 1] = folded;
            run += 1;
            if run >= GRAM {
                emit(&window);
            }
        }
    }
}

// A line of the text without its newline. A last line without a newline counts when not empty.
fn line_at<'a>(text: &'a [u8], starts: &[u32], number: usize) -> &'a [u8] {
    let start = starts[number] as usize;
    let end = match starts.get(number + 1) {
        Some(next) => *next as usize - 1,
        None => text.len() - usize::from(text.ends_with(b"\n")),
    };
    &text[start..end]
}

impl Index {
    // None when the text has more lines or more postings than the bounds allow.
    fn build(text: &[u8]) -> Option<Self> {
        let mut starts = Vec::new();
        let mut at = 0;
        for segment in text.split(|byte| *byte == b'\n') {
            if at < text.len() {
                if starts.len() == MAX_LINES {
                    return None;
                }
                starts.push(u32::try_from(at).ok()?);
            }
            at += segment.len() + 1;
        }
        // Small results do not need a million buckets. The snapshot length bounds
        // the number of byte windows before case folding. Collisions are verified.
        let count = text.len().clamp(256, MAX_BUCKETS).next_power_of_two();
        let mut offsets = vec![0u32; count + 1];
        let mut stamp = vec![0u32; count];
        let mut total = 0;
        for number in 0..starts.len() {
            let mark = number as u32 + 1;
            grams(line_at(text, &starts, number), |gram| {
                let at = bucket(gram, count);
                if stamp[at] != mark {
                    stamp[at] = mark;
                    offsets[at + 1] += 1;
                    total += 1;
                }
            });
            if total > MAX_POSTINGS {
                return None;
            }
        }
        // Each cursor starts at its bucket's first slot. Filling the postings advances
        // it to the exclusive end, leaving the finished offsets in the same array.
        let mut sum = 0;
        for offset in &mut offsets[1..] {
            let size = *offset;
            *offset = sum;
            sum += size;
        }
        stamp.fill(0);
        let mut postings = vec![0u32; total];
        for number in 0..starts.len() {
            let mark = number as u32 + 1;
            grams(line_at(text, &starts, number), |gram| {
                let at = bucket(gram, count);
                if stamp[at] != mark {
                    stamp[at] = mark;
                    postings[offsets[at + 1] as usize] = number as u32;
                    offsets[at + 1] += 1;
                }
            });
        }
        Some(Self {
            starts,
            offsets,
            postings,
        })
    }

    fn search(&self, text: &[u8], terms: &[String], limit: usize) -> Report {
        let mut buckets = Vec::new();
        for term in terms {
            let needle = Needle::new(term);
            buckets.extend(
                needle
                    .pattern
                    .windows(GRAM)
                    .map(|gram| bucket(gram, self.offsets.len() - 1)),
            );
        }
        buckets.sort_unstable();
        buckets.dedup();
        // Any subset of the terms' trigrams is a necessary condition, so the rarest few suffice.
        let mut lists: Vec<&[u32]> = buckets
            .iter()
            .map(|&at| &self.postings[self.offsets[at] as usize..self.offsets[at + 1] as usize])
            .collect();
        lists.sort_by_key(|list| list.len());
        lists.truncate(PROBE_LISTS);
        let mut report = Report::new();
        let mut line = Line::new(terms);
        let mut check = |number: u32| {
            for &byte in line_at(text, &self.starts, number as usize) {
                line.feed(byte);
            }
            finish(&mut line, &mut report, u64::from(number) + 1, limit);
        };
        match lists.split_first() {
            None => (0..self.starts.len() as u32).for_each(&mut check),
            Some((first, rest)) => first
                .iter()
                .filter(|number| rest.iter().all(|list| list.binary_search(number).is_ok()))
                .for_each(|&number| check(number)),
        }
        report.lines = self.starts.len() as u64;
        report
    }
}

enum IndexState {
    Cold,
    Warm,
    Built(Index),
    OverBudget,
}

// A private copy of the file, taken once. Later changes to the file are not seen.
struct Snapshot {
    text: Vec<u8>,
    index: IndexState,
}

impl Snapshot {
    fn open(path: &Path) -> Result<Self, String> {
        Self::read(open_regular(path)?, path)
    }

    fn answer(&mut self, terms: &[String], mode: Mode) -> Result<String, String> {
        match mode {
            Mode::Literal(limit) => Ok(render(&self.search(terms, limit), limit)),
            Mode::Ranked(limit) => bm25::search(&self.text, terms, limit, None),
            Mode::Combined => {
                let report = self.search(terms, 1);
                let mut text = render(&report, 1);
                // Literal search also accepts binary data and punctuation-only queries.
                let literal = report
                    .phrase_hits
                    .first()
                    .or(report.other_hits.first())
                    .map(|hit| (hit.line, hit.text.as_str()));
                if let Ok(passage) = bm25::search(&self.text, terms, 1, literal)
                    && !passage.is_empty()
                {
                    text.push('\n');
                    text.push_str(&passage);
                }
                Ok(text)
            }
        }
    }

    fn read(file: File, path: &Path) -> Result<Self, String> {
        let name = path.display();
        let length = file
            .metadata()
            .map_err(|error| format!("{name}: {}", error.kind()))?
            .len();
        if length > MAX_SNAPSHOT_BYTES {
            return Err(format!(
                "{name}: larger than {} MiB, too large for a session; use oxmcp result-search FILE TERM... instead",
                MAX_SNAPSHOT_BYTES >> 20
            ));
        }
        let mut text = Vec::new();
        text.try_reserve_exact(length as usize + 1)
            .map_err(|_| format!("{name}: not enough memory for a snapshot"))?;
        file.take(MAX_SNAPSHOT_BYTES + 1)
            .read_to_end(&mut text)
            .map_err(|error| format!("{name}: cannot read: {}", error.kind()))?;
        if text.len() as u64 > MAX_SNAPSHOT_BYTES {
            return Err(format!(
                "{name}: grew past {} MiB while it was read",
                MAX_SNAPSHOT_BYTES >> 20
            ));
        }
        Ok(Self {
            text,
            index: IndexState::Cold,
        })
    }

    fn search(&mut self, terms: &[String], limit: usize) -> Report {
        let indexable = terms
            .iter()
            .any(|term| Needle::new(term).pattern.len() >= GRAM);
        if indexable && matches!(self.index, IndexState::Warm) {
            self.index = match Index::build(&self.text) {
                Some(index) => IndexState::Built(index),
                None => IndexState::OverBudget,
            };
        }
        let report = match &self.index {
            IndexState::Built(index) if indexable => index.search(&self.text, terms, limit),
            _ => {
                scan(self.text.as_slice(), terms, limit).expect("a byte slice reads without error")
            }
        };
        if matches!(self.index, IndexState::Cold) {
            self.index = IndexState::Warm;
        }
        report
    }

    // Drops a built index and makes the next request start from cold. An index that was over the
    // bounds stays refused: the text has not changed.
    fn evict_index(&mut self) {
        if !matches!(self.index, IndexState::OverBudget) {
            self.index = IndexState::Cold;
        }
    }
}

enum Request {
    Eof,
    TooLong,
    Line(Vec<u8>),
}

// One request line without its newline. A line over the limit is skipped as it is read.
fn read_request(input: &mut impl BufRead) -> io::Result<Request> {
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
        if too_long || chunk.len() > MAX_REQUEST_BYTES - line.len() {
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

fn parse_request(request: &[u8]) -> Result<(Vec<String>, Mode), String> {
    let Value::Object(mut fields) =
        serde_json::from_slice(request).map_err(|error| format!("invalid JSON: {error}"))?
    else {
        return Err("expected a JSON object".into());
    };
    let ranked = match fields.remove("bm25") {
        None => None,
        Some(Value::Bool(value)) => Some(value),
        _ => return Err("bm25 must be a boolean".into()),
    };
    let terms = fields.remove("terms");
    let limit = fields.remove("limit");
    if let Some(name) = fields.keys().next() {
        return Err(format!("unknown field {name}"));
    }
    let Some(Value::Array(items)) = terms else {
        return Err("terms must be an array of strings".into());
    };
    let items = items
        .iter()
        .map(|item| item.as_str().ok_or("terms must be an array of strings"))
        .collect::<Result<Vec<_>, _>>()?;
    let limit = limit.map(|value| check_limit(value.as_u64())).transpose()?;
    Ok((check_terms(&items)?, mode(ranked, limit)))
}

fn reply(snapshot: &mut Snapshot, request: &Request) -> Result<Vec<u8>, serde_json::Error> {
    let answer = match request {
        Request::Line(request) => parse_request(request).and_then(|(terms, mode)| {
            let mut text = snapshot.answer(&terms, mode)?;
            text.push('\n');
            Ok(text)
        }),
        _ => Err(format!("request is over {MAX_REQUEST_BYTES} bytes")),
    };
    let mut line = Vec::new();
    match answer {
        Ok(text) => {
            line.extend_from_slice(br#"{"ok":true,"result":"#);
            serde_json::to_writer(&mut line, &text)?;
        }
        Err(message) => {
            line.extend_from_slice(br#"{"ok":false,"error":"#);
            serde_json::to_writer(&mut line, &message)?;
        }
    }
    line.extend_from_slice(b"}\n");
    Ok(line)
}

// Reads requests on its own thread, one ahead of the session, so the session can wait with a
// timeout. The thread ends after the end of input or a read error.
fn spawn_reader(input: impl Read + Send + 'static) -> io::Result<Receiver<io::Result<Request>>> {
    let (sender, receiver) = mpsc::sync_channel(0);
    thread::Builder::new()
        .name("result-search-input".into())
        .spawn(move || {
            let mut input = BufReader::with_capacity(READ_BUFFER, input);
            loop {
                let request = read_request(&mut input);
                let last = !matches!(request, Ok(Request::Line(_) | Request::TooLong));
                if sender.send(request).is_err() || last {
                    return;
                }
            }
        })?;
    Ok(receiver)
}

// None when no request came within the idle time. Without one, waits for as long as it takes.
fn next_request(
    requests: &Receiver<io::Result<Request>>,
    idle: Option<Duration>,
) -> io::Result<Option<Request>> {
    let request = match idle {
        Some(idle) => match requests.recv_timeout(idle) {
            Ok(request) => request,
            Err(RecvTimeoutError::Timeout) => return Ok(None),
            Err(RecvTimeoutError::Disconnected) => return Err(io::ErrorKind::UnexpectedEof.into()),
        },
        None => requests
            .recv()
            .map_err(|_| io::Error::from(io::ErrorKind::UnexpectedEof))?,
    };
    request.map(Some)
}

// The index is dropped once, after IDLE_INDEX without a request. No timer runs while a request
// is answered or after the drop, until the next request arrives.
fn serve(
    mut next: impl FnMut(Option<Duration>) -> io::Result<Option<Request>>,
    snapshot: &mut Snapshot,
    output: &mut impl Write,
) -> Result<(), String> {
    let mut idle = Some(IDLE_INDEX);
    loop {
        let request = match next(idle) {
            Ok(Some(Request::Eof)) => return Ok(()),
            Ok(Some(request)) => request,
            Ok(None) => {
                snapshot.evict_index();
                idle = None;
                continue;
            }
            Err(error) => return Err(format!("cannot read a request: {}", error.kind())),
        };
        let line =
            reply(snapshot, &request).map_err(|error| format!("cannot encode a reply: {error}"))?;
        match output.write_all(&line).and_then(|()| output.flush()) {
            Ok(()) => {}
            // The caller closed its end of the pipe: there is nobody left to answer.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
            Err(error) => return Err(format!("cannot write a reply: {}", error.kind())),
        }
        idle = Some(IDLE_INDEX);
    }
}

fn session(path: &Path) -> ExitCode {
    let mut snapshot = match Snapshot::open(path) {
        Ok(snapshot) => snapshot,
        Err(message) => return fail(&message),
    };
    let requests = match spawn_reader(io::stdin()) {
        Ok(requests) => requests,
        Err(error) => return fail(&format!("cannot start the reader: {}", error.kind())),
    };
    match serve(
        |idle| next_request(&requests, idle),
        &mut snapshot,
        &mut io::stdout().lock(),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => fail(&message),
    }
}

fn render(report: &Report, limit: usize) -> String {
    let shown = report
        .phrase_hits
        .iter()
        .chain(&report.other_hits)
        .take(limit)
        .collect::<Vec<_>>();
    let truncated = if report.matches > shown.len() as u64 {
        "yes"
    } else {
        "no"
    };
    let mut text = format!(
        "lines={} matches={} phrase={} shown={} truncated={truncated}",
        report.lines,
        report.matches,
        report.phrase,
        shown.len()
    );
    for hit in shown {
        text.push_str(&format!("\n{}:{}", hit.line, hit.text));
    }
    text
}

#[cfg(test)]
mod index_tests {
    use super::*;

    const TEXT: &str =
        "Alpha beta gamma\nbeta alpha\n\u{c9}COLE alpha\n\nxy alpha-beta\nlast alpha beta";

    fn snapshot(text: &str) -> Snapshot {
        Snapshot {
            text: text.as_bytes().to_vec(),
            index: IndexState::Cold,
        }
    }

    fn ask(snapshot: &mut Snapshot, terms: &[&str], limit: usize) -> String {
        let request = serde_json::json!({ "terms": terms, "limit": limit }).to_string();
        let line = reply(snapshot, &Request::Line(request.into_bytes())).unwrap();
        let Value::Object(fields) = serde_json::from_slice(&line).unwrap() else {
            panic!("reply is not an object");
        };
        assert_eq!(fields["ok"], Value::Bool(true));
        fields["result"].as_str().unwrap().to_owned()
    }

    fn scanned(text: &str, terms: &[&str], limit: usize) -> String {
        let terms: Vec<String> = terms.iter().map(|term| (*term).to_owned()).collect();
        render(&scan(text.as_bytes(), &terms, limit).unwrap(), limit) + "\n"
    }

    fn built(snapshot: &Snapshot) -> Option<*const u32> {
        match &snapshot.index {
            IndexState::Built(index) => Some(index.postings.as_ptr()),
            _ => None,
        }
    }

    #[test]
    fn index_is_built_by_the_second_request_once_and_dropped_by_evict() {
        let mut snapshot = snapshot(TEXT);
        assert!(matches!(snapshot.index, IndexState::Cold));
        ask(&mut snapshot, &["alpha"], 5);
        assert!(matches!(snapshot.index, IndexState::Warm));
        ask(&mut snapshot, &["beta"], 5);
        let index = built(&snapshot).expect("built by the second request");
        ask(&mut snapshot, &["gamma"], 5);
        assert_eq!(built(&snapshot), Some(index));
        snapshot.evict_index();
        assert!(matches!(snapshot.index, IndexState::Cold));
        ask(&mut snapshot, &["alpha"], 5);
        assert!(matches!(snapshot.index, IndexState::Warm));
        ask(&mut snapshot, &["alpha"], 5);
        assert!(built(&snapshot).is_some());
    }

    #[test]
    fn terms_shorter_than_a_gram_and_bad_requests_do_not_build() {
        let mut snapshot = snapshot(TEXT);
        let bad = reply(&mut snapshot, &Request::Line(b"{\"terms\":[]}".to_vec())).unwrap();
        assert!(bad.starts_with(br#"{"ok":false"#));
        reply(&mut snapshot, &Request::TooLong).unwrap();
        assert!(matches!(snapshot.index, IndexState::Cold));
        ask(&mut snapshot, &["xy"], 5);
        ask(&mut snapshot, &["xy", "a"], 5);
        ask(&mut snapshot, &["\u{e9}"], 5);
        assert!(matches!(snapshot.index, IndexState::Warm));
        ask(&mut snapshot, &["xy", "alpha"], 5);
        assert!(built(&snapshot).is_some());
    }

    #[test]
    fn replies_are_the_scans_in_every_state() {
        let queries: [(&[&str], usize); 6] = [
            (&["alpha"], 20),
            (&["BETA", "alpha"], 1),
            (&["\u{e9}cole"], 20),
            (&["xy"], 20),
            (&["alpha", "xy"], 20),
            (&["absent"], 20),
        ];
        let mut snapshot = snapshot(TEXT);
        for round in 0..3 {
            for (terms, limit) in queries {
                assert_eq!(
                    ask(&mut snapshot, terms, limit),
                    scanned(TEXT, terms, limit),
                    "round {round}"
                );
            }
        }
        assert!(built(&snapshot).is_some());
    }

    #[test]
    fn an_index_over_the_bounds_is_not_retried_or_cleared_by_evict() {
        let text = format!("abc one\n{}", "\n".repeat(MAX_LINES));
        let mut snapshot = snapshot(&text);
        let expected = scanned(&text, &["abc"], 5);
        for _ in 0..3 {
            assert_eq!(ask(&mut snapshot, &["abc"], 5), expected);
        }
        assert!(matches!(snapshot.index, IndexState::OverBudget));
        snapshot.evict_index();
        assert!(matches!(snapshot.index, IndexState::OverBudget));
        assert_eq!(ask(&mut snapshot, &["abc"], 5), expected);
    }
}

#[cfg(test)]
mod idle_tests {
    use super::*;

    struct Trickle(Vec<u8>);

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() {
                return Ok(0);
            }
            buf[0] = self.0.remove(0);
            Ok(1)
        }
    }

    struct Closed;

    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn snapshot() -> Snapshot {
        let text = b"alpha beta\ngamma\nbeta alpha\n".to_vec();
        let index = IndexState::Built(Index::build(&text).unwrap());
        Snapshot { text, index }
    }

    fn ask() -> Request {
        Request::Line(br#"{"terms":["alpha"]}"#.to_vec())
    }

    // Plays the events in order and records the idle time each wait was given.
    fn play(
        events: Vec<Option<Request>>,
        snapshot: &mut Snapshot,
    ) -> (Vec<Option<Duration>>, String) {
        let mut events = events.into_iter();
        let mut waits = Vec::new();
        let mut output = Vec::new();
        let result = serve(
            |idle| {
                waits.push(idle);
                Ok(events.next().expect("a scripted event"))
            },
            snapshot,
            &mut output,
        );
        assert_eq!(result, Ok(()));
        (waits, String::from_utf8(output).unwrap())
    }

    #[test]
    fn idle_drops_the_index_once_and_the_answer_stays_the_same() {
        let mut snapshot = snapshot();
        let (waits, output) = play(
            vec![Some(ask()), None, Some(ask()), Some(Request::Eof)],
            &mut snapshot,
        );
        let idle = Some(IDLE_INDEX);
        assert_eq!(waits, [idle, idle, None, idle]);
        let answer = concat!(
            r#"{"ok":true,"result":"lines=3 matches=2 phrase=2 shown=1 truncated=yes"#,
            r#"\n1:alpha beta\npassages=1 matches=1 shown=1\n1-3:alpha beta gamma beta alpha\n"}"#,
            "\n"
        );
        assert_eq!(output, format!("{answer}{answer}"));
        assert!(matches!(snapshot.index, IndexState::Warm));
    }

    #[test]
    fn requests_without_a_pause_keep_the_index() {
        let mut snapshot = snapshot();
        let (waits, _) = play(
            vec![Some(ask()), Some(ask()), Some(Request::Eof)],
            &mut snapshot,
        );
        assert_eq!(waits, [Some(IDLE_INDEX); 3]);
        assert!(matches!(snapshot.index, IndexState::Built(_)));
    }

    #[test]
    fn a_closed_output_ends_the_session_quietly() {
        let result = serve(|_| Ok(Some(ask())), &mut snapshot(), &mut Closed);
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn a_failed_read_is_reported() {
        let result = serve(
            |_| Err(io::ErrorKind::BrokenPipe.into()),
            &mut snapshot(),
            &mut Vec::new(),
        );
        assert_eq!(result, Err("cannot read a request: broken pipe".to_owned()));
    }

    #[test]
    fn waiting_ends_at_the_idle_time_without_losing_a_request() {
        let (sender, receiver) = mpsc::sync_channel(1);
        assert!(
            next_request(&receiver, Some(Duration::ZERO))
                .unwrap()
                .is_none()
        );
        sender.send(Ok(Request::Eof)).unwrap();
        assert!(matches!(
            next_request(&receiver, Some(Duration::ZERO)),
            Ok(Some(Request::Eof))
        ));
        drop(sender);
        let error = next_request(&receiver, None).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn the_reader_assembles_partial_lines_and_ends_at_eof() {
        let input = Trickle(b"{\"terms\":[\"a\"]}\n\nlast".to_vec());
        let requests = spawn_reader(input).unwrap();
        let mut lines = Vec::new();
        loop {
            match next_request(&requests, None).unwrap().unwrap() {
                Request::Line(line) => lines.push(line),
                Request::Eof => break,
                Request::TooLong => panic!("a short line"),
            }
        }
        assert_eq!(
            lines,
            [br#"{"terms":["a"]}"#.to_vec(), Vec::new(), b"last".to_vec()]
        );
        assert!(next_request(&requests, None).is_err());
    }

    #[test]
    fn the_reader_skips_a_long_line_and_goes_on() {
        let mut bytes = vec![b'x'; MAX_REQUEST_BYTES + 1];
        bytes.extend_from_slice(b"\nok\n");
        let requests = spawn_reader(io::Cursor::new(bytes)).unwrap();
        assert!(matches!(
            next_request(&requests, None),
            Ok(Some(Request::TooLong))
        ));
        assert!(matches!(
            next_request(&requests, None),
            Ok(Some(Request::Line(line))) if line == b"ok"
        ));
    }
}
