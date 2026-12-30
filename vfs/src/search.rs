// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use crate::catalog_budget::CatalogBudget;
use crate::tree::{DESCRIPTION, Entry, FRONTMATTER, NAME, NAMESPACES, ROOT, Tree, URI};

const USAGE: &str = "Usage: search [--tools] [--resources] [--skills] [--] [TERM...]\n\
Search names and descriptions; every term must match.\n\
Print matches relative to the mount root, best first, as path<TAB>description.";

const ROW: &str = "#[";
const SUMMARY_CHARS: usize = 120;
const LEAF_SCORE: u32 = 3;
const TERM_SCORE: u32 = 1;

fn attr<'a>(entry: &'a Entry, name: &str) -> Option<&'a str> {
    std::str::from_utf8(entry.attrs.get(name)?).ok()
}

fn one_line(description: &str) -> String {
    description
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(SUMMARY_CHARS)
        .collect()
}

fn searchable(
    path: &str,
    namespace: &str,
    entry: &Entry,
    budget: &CatalogBudget,
) -> Result<Option<(String, String)>> {
    let uri = attr(entry, URI);
    let mut name = attr(entry, NAME);
    let mut description = attr(entry, DESCRIPTION);
    let mut displayed = path.rsplit('/').next().unwrap_or(path);
    let frontmatter;
    let mut resource_uri = None;
    match namespace {
        "tools" if name.is_none() => return Ok(None),
        "resources" => {
            let Some(uri) = uri else {
                return Ok(None);
            };
            if name == Some(uri) {
                name = None;
            }
            resource_uri = Some(uri);
        }
        "skills" => {
            let Some(skill_root) = uri.and_then(|uri| uri.strip_suffix("/SKILL.md")) else {
                return Ok(None);
            };
            frontmatter = entry
                .attrs
                .get(FRONTMATTER)
                .map(|json| serde_json::from_slice::<Value>(json))
                .transpose()?;
            let skill = frontmatter.as_ref().unwrap_or(&Value::Null);
            name = skill["name"]
                .as_str()
                .or_else(|| skill_root.rsplit('/').next());
            description = skill["description"].as_str().or(description);
            if let Some((parent, _)) = path.rsplit_once('/') {
                displayed = parent.rsplit('/').next().unwrap_or(parent);
            }
        }
        _ => {}
    }
    let extra =
        [name, resource_uri, description].map(|text| text.filter(|text| *text != displayed));
    let summary = description.map(one_line).unwrap_or_default();
    // Bound the temporary lowercase strings as well as the serialized index.
    let source_bytes =
        displayed.len() + extra.iter().flatten().map(|v| v.len()).sum::<usize>() + summary.len();
    ensure!(
        source_bytes <= budget.remaining(),
        "catalog exceeds mount byte limit"
    );
    let mut searchable = displayed.to_lowercase();
    for value in extra.into_iter().flatten() {
        searchable.push('\0');
        searchable.push_str(&value.to_lowercase());
    }
    Ok(Some((searchable, summary)))
}

fn visit(
    tree: &Tree,
    root: u64,
    prefix: &str,
    budget: &CatalogBudget,
    mut row: impl FnMut(&str, &str, &str, &str) -> Result<()>,
) -> Result<()> {
    let root = tree.node(root).context("missing search root")?;
    for namespace in NAMESPACES {
        let Some(dir) = tree.child(root, namespace).and_then(|ino| tree.node(ino)) else {
            continue;
        };
        let mut path = format!("{prefix}{namespace}");
        // Reuse the path buffer, even when the catalog contains deep hierarchies.
        let mut stack = vec![(path.len(), dir.children.iter())];
        while let Some((prefix, children)) = stack.last_mut() {
            let Some((name, ino)) = children.next() else {
                stack.pop();
                continue;
            };
            if !tree.visible(*ino) {
                continue;
            }
            let node = tree.node(*ino).context("missing catalog node")?;
            path.truncate(*prefix);
            path.push('/');
            path.push_str(name);
            if let Some((searchable, summary)) = searchable(&path, namespace, &node.entry, budget)?
            {
                row(namespace, &path, &searchable, &summary)?;
            }
            if !node.children.is_empty() {
                stack.push((path.len(), node.children.iter()));
            }
        }
    }
    Ok(())
}

pub(crate) fn descriptor(
    tree: &Tree,
    root: u64,
    prefix: &str,
    budget: &CatalogBudget,
) -> Result<Vec<u8>> {
    budget.write_bytes(|out| {
        out.write_all(br#"{"version":1,"kind":"search","command":"search.exe","index":["#)?;
        let mut first = true;
        visit(
            tree,
            root,
            prefix,
            budget,
            |namespace, path, searchable, summary| {
                if !first {
                    out.write_all(b",")?;
                }
                first = false;
                serde_json::to_writer(
                    &mut *out,
                    &crate::SearchRow {
                        namespace: namespace.to_owned(),
                        path: path.to_owned(),
                        searchable: searchable.to_owned(),
                        summary: summary.to_owned(),
                    },
                )?;
                Ok(())
            },
        )?;
        out.write_all(b"]}")?;
        Ok(())
    })
}

/// Generate one executable with a catalog snapshot in shell comments after exec.
pub(crate) fn script(
    executable: &Path,
    interpreter: &Path,
    tree: &Tree,
    budget: &CatalogBudget,
) -> Result<Vec<u8>> {
    let available = budget
        .remaining()
        .saturating_sub(crate::tool::script_shebang_len(interpreter));
    crate::tool::quoted_len(executable.as_os_str().as_encoded_bytes(), available)
        .context("catalog exceeds mount byte limit")?;
    let mut header = crate::tool::script_shebang(interpreter);
    header.extend_from_slice(
        b"# Search mounted MCP names and descriptions. Run with --help for usage.\nexec ",
    );
    crate::tool::shell_word(&mut header, executable.as_os_str().as_encoded_bytes());
    header.extend_from_slice(b" search \"$0\" \"$@\"\n\n# Catalog snapshot\n");
    budget.write_bytes(|out| {
        out.write_all(&header)?;
        visit(tree, ROOT, "", budget, |_, path, searchable, summary| {
            out.write_all(b"#")?;
            serde_json::to_writer(&mut *out, &(path, searchable, summary))?;
            out.write_all(b"\n")?;
            Ok(())
        })
    })
}

// A consumer such as head may stop reading before every match is written.
fn stdout_open(result: io::Result<()>) -> io::Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        // ERROR_PIPE_NOT_CONNECTED: the reader disconnected its end of a named pipe.
        #[cfg(windows)]
        Err(error) if error.raw_os_error() == Some(233) => Ok(false),
        Err(error) => Err(error),
    }
}

fn run_with(
    args: &[OsString],
    mut out: impl Write,
    search: impl FnOnce(&[bool; NAMESPACES.len()], &[String], &mut dyn Write) -> Result<bool>,
) -> Result<bool> {
    let mut scopes = [false; NAMESPACES.len()];
    let mut terms = Vec::new();
    let mut options = true;
    for arg in args {
        let arg = arg.to_str().context("search arguments must be UTF-8")?;
        if options {
            match arg {
                "-h" | "--help" => {
                    writeln!(out, "{USAGE}")?;
                    out.flush()?;
                    return Ok(true);
                }
                "--" => {
                    options = false;
                    continue;
                }
                _ => {}
            }
            if let Some(flag) = arg.strip_prefix("--")
                && let Some(scope) = NAMESPACES.iter().position(|name| *name == flag)
            {
                scopes[scope] = true;
                continue;
            }
            if arg.starts_with('-') {
                bail!("unknown search option {arg}\n{USAGE}");
            }
        }
        terms.extend(arg.split_whitespace().map(str::to_lowercase));
    }
    if !scopes.contains(&true) {
        scopes.fill(true);
    }
    if search(&scopes, &terms, &mut out)? {
        stdout_open(out.flush())?;
    }
    Ok(true)
}

fn matches(
    namespace: &str,
    searchable: &str,
    scopes: &[bool; NAMESPACES.len()],
    terms: &[String],
) -> bool {
    NAMESPACES
        .iter()
        .zip(scopes)
        .any(|(name, enabled)| *name == namespace && *enabled)
        && terms.iter().all(|term| searchable.contains(term.as_str()))
}

fn score(searchable: &str, terms: &[String]) -> u32 {
    let leaf = searchable.split('\0').next().unwrap_or_default();
    terms
        .iter()
        .map(|term| {
            if leaf.contains(term.as_str()) {
                LEAF_SCORE
            } else {
                TERM_SCORE
            }
        })
        .sum()
}

struct Match {
    score: u32,
    path: String,
    summary: String,
}

// Matching, scoring and printing live here so both row sources behave alike.
fn print_matches<'a>(
    scopes: &[bool; NAMESPACES.len()],
    terms: &[String],
    rows: impl Iterator<Item = (&'a str, &'a str, &'a str, &'a str)>,
    out: &mut dyn Write,
) -> Result<bool> {
    let mut matched = rows
        .filter(|&(namespace, _, searchable, _)| matches(namespace, searchable, scopes, terms))
        .map(|(_, path, searchable, summary)| Match {
            score: score(searchable, terms),
            path: path.to_owned(),
            summary: summary.to_owned(),
        })
        .collect::<Vec<_>>();
    matched.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
    for hit in matched {
        let line = if hit.summary.is_empty() {
            hit.path
        } else {
            format!("{}\t{}", hit.path, hit.summary)
        };
        if !stdout_open(writeln!(out, "{line}"))? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn parse_row(text: &str) -> Result<(String, String, String)> {
    let values: Vec<Value> =
        serde_json::from_str(text).context("invalid mounted search catalog")?;
    let mut fields = Vec::with_capacity(values.len());
    for value in values {
        fields.push(
            value
                .as_str()
                .context("invalid mounted search catalog")?
                .to_owned(),
        );
    }
    let mut fields = fields.into_iter();
    match (fields.next(), fields.next(), fields.next(), fields.next()) {
        (Some(path), Some(searchable), None, None) => Ok((path, searchable, String::new())),
        (Some(path), Some(searchable), Some(summary), None) => Ok((path, searchable, summary)),
        _ => bail!("invalid mounted search catalog"),
    }
}

pub fn run(script: &Path, args: &[OsString]) -> Result<bool> {
    run_script(script, args, BufWriter::new(io::stdout().lock()))
}

fn run_script(script: &Path, args: &[OsString], out: impl Write) -> Result<bool> {
    run_with(args, out, |scopes, terms, out| {
        let mut catalog =
            BufReader::new(File::open(script).context("opening mounted search script")?);
        let mut line = String::new();
        let mut rows = Vec::new();
        while catalog.read_line(&mut line)? != 0 {
            if line.starts_with(ROW) {
                let (path, searchable, summary) = parse_row(&line[1..])?;
                let namespace = path.split('/').next().unwrap_or_default().to_owned();
                rows.push((namespace, path, searchable, summary));
            }
            line.clear();
        }
        print_matches(
            scopes,
            terms,
            rows.iter().map(|(namespace, path, searchable, summary)| {
                (
                    namespace.as_str(),
                    path.as_str(),
                    searchable.as_str(),
                    summary.as_str(),
                )
            }),
            out,
        )
    })
}

/// Run the search CLI over a mounted executable's descriptor index.
pub fn run_index(index: &[crate::SearchRow], args: &[OsString], out: impl Write) -> Result<bool> {
    run_with(args, out, |scopes, terms, out| {
        print_matches(
            scopes,
            terms,
            index.iter().map(|row| {
                (
                    row.namespace.as_str(),
                    row.path.as_str(),
                    row.searchable.as_str(),
                    row.summary.as_str(),
                )
            }),
            out,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Paths, add_resource};
    use serde_json::json;

    struct FailingOutput {
        on_write: bool,
        kind: io::ErrorKind,
    }

    impl Write for FailingOutput {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.on_write {
                return Err(self.kind.into());
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            assert!(!self.on_write, "search flushed after a failed write");
            Err(self.kind.into())
        }
    }

    #[test]
    fn search_accepts_broken_pipe_only_when_printing_results() {
        let index = [crate::SearchRow {
            namespace: "tools".into(),
            path: "tools/example".into(),
            searchable: "example".into(),
            summary: String::new(),
        }];
        for on_write in [true, false] {
            let broken_pipe = io::ErrorKind::BrokenPipe;
            let output = |kind| FailingOutput { on_write, kind };
            let query = ["example".into()];
            assert!(run_index(&index, &query, output(broken_pipe)).unwrap());
            assert!(run_index(&index, &query, output(io::ErrorKind::PermissionDenied)).is_err());
            assert!(run_index(&index, &["--help".into()], output(broken_pipe)).is_err());
        }
    }

    fn row(namespace: &str, path: &str, searchable: &str, summary: &str) -> crate::SearchRow {
        serde_json::from_value(json!({
            "namespace": namespace,
            "path": path,
            "searchable": searchable,
            "summary": summary,
        }))
        .unwrap()
    }

    #[test]
    fn search_matches_rows_containing_every_term() {
        let index = [
            row("tools", "tools/both", "alpha\0beta", "two terms"),
            row("tools", "tools/one", "alpha", "one term"),
        ];
        let mut out = Vec::new();
        assert!(run_index(&index, &["alpha".into(), "beta".into()], &mut out).unwrap());
        assert_eq!(String::from_utf8(out).unwrap(), "tools/both\ttwo terms\n");
    }

    // Mutation: scoring every hit 1 makes this test RED.
    #[test]
    fn search_prints_leaf_matches_before_description_matches() {
        let index = [
            row("tools", "tools/alpha", "alpha\0beta", ""),
            row("tools", "tools/beta", "beta", ""),
        ];
        let mut out = Vec::new();
        assert!(run_index(&index, &["beta".into()], &mut out).unwrap());
        assert_eq!(String::from_utf8(out).unwrap(), "tools/beta\ntools/alpha\n");
    }

    #[test]
    fn search_prints_path_and_summary_separated_by_a_tab() {
        let index = [
            row("tools", "tools/desc", "desc tool", "A one-line description"),
            row("tools", "tools/bare", "bare tool", ""),
        ];
        let mut out = Vec::new();
        assert!(run_index(&index, &["tool".into()], &mut out).unwrap());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "tools/bare\ntools/desc\tA one-line description\n"
        );
    }

    #[test]
    fn search_without_terms_lists_every_row_in_scope() {
        let index = [
            row("tools", "tools/beta", "beta", ""),
            row("resources", "resources/alpha", "alpha", ""),
            row("skills", "skills/gamma", "gamma", ""),
        ];
        let mut out = Vec::new();
        assert!(run_index(&index, &[], &mut out).unwrap());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "resources/alpha\nskills/gamma\ntools/beta\n"
        );
        let mut out = Vec::new();
        assert!(run_index(&index, &["--tools".into()], &mut out).unwrap());
        assert_eq!(String::from_utf8(out).unwrap(), "tools/beta\n");
    }

    #[test]
    fn search_catalog_rows_accept_the_two_and_three_field_shapes() {
        // Through the mounted search command (`run_script`), not `parse_row`: an
        // older host writes two-field rows and the command must still list them.
        let search = |catalog: &str, args: &[OsString]| {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("search");
            std::fs::write(&script, catalog).unwrap();
            let mut out = Vec::new();
            run_script(&script, args, &mut out).map(|_| String::from_utf8(out).unwrap())
        };
        let catalog = concat!(
            "#!/bin/sh\n",
            "#[\"tools/old\",\"old tool\"]\n",
            "#[\"tools/new\",\"new tool\",\"A summary\"]\n",
        );
        assert_eq!(
            search(catalog, &[]).unwrap(),
            "tools/new\tA summary\ntools/old\n"
        );
        assert_eq!(search(catalog, &["old".into()]).unwrap(), "tools/old\n");
        for row in [
            r#"["only"]"#,
            r#"["a","b","c","d"]"#,
            r#"["a","b",1]"#,
            "[not json",
        ] {
            let error = search(&format!("#{row}\n"), &[]).unwrap_err();
            assert!(
                error.to_string().contains("invalid mounted search catalog"),
                "{row}: {error}"
            );
        }
    }

    #[test]
    fn summaries_keep_the_first_line_and_cut_at_120_characters() {
        let cut = "notes://team/cut";
        let cased = "notes://team/case";
        let mut paths = Paths::for_mount(1, false).unwrap().pop().unwrap();
        add_resource(
            &mut paths,
            cut,
            Entry::resource(
                cut,
                &json!({"description": format!("{}雪雪 tail\nsecond line", "a".repeat(119))}),
            ),
        )
        .unwrap();
        add_resource(
            &mut paths,
            cased,
            Entry::resource(
                cased,
                &json!({"description": "  MiXeD\tCase\r\nsecond line"}),
            ),
        )
        .unwrap();
        let tree = Tree::build(paths).unwrap();
        let descriptor = descriptor(&tree, ROOT, "", &CatalogBudget::default()).unwrap();
        let crate::Descriptor::Search { index, .. } = serde_json::from_slice(&descriptor).unwrap()
        else {
            panic!("expected search descriptor");
        };
        let summary = |path: &str| {
            index
                .iter()
                .find(|row| row.path == path)
                .expect("resource in descriptor")
                .summary
                .clone()
        };
        assert_eq!(
            summary("resources/notes/team/cut"),
            format!("{}雪", "a".repeat(119))
        );
        assert_eq!(summary("resources/notes/team/case"), "MiXeD Case");
    }

    #[test]
    fn indexes_the_name_and_uri_of_a_relocated_resource_within_budget() {
        let uri = "notes://team/weekly-plan";
        let child = "notes://team/weekly-plan/draft";
        let mut paths = Paths::for_mount(1, false).unwrap().pop().unwrap();
        add_resource(
            &mut paths,
            uri,
            Entry::resource(uri, &json!({"name": "Meeting Agenda"})),
        )
        .unwrap();
        add_resource(&mut paths, child, Entry::resource(child, &Value::Null)).unwrap();
        let tree = Tree::build(paths).unwrap();
        let build_indexes = |budget: &CatalogBudget| -> Result<_> {
            Ok((
                script(
                    Path::new("oxmcp-tool"),
                    Path::new(crate::DEFAULT_BASH),
                    &tree,
                    budget,
                )?,
                descriptor(&tree, ROOT, "", budget)?,
            ))
        };
        let (script, descriptor) = build_indexes(&CatalogBudget::default()).unwrap();

        let relocated = "resources/notes/team/weekly-plan/~value";
        let (_, script_searchable, _) = std::str::from_utf8(&script)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with(ROW))
            .map(|line| serde_json::from_str::<(String, String, String)>(&line[1..]).unwrap())
            .find(|(path, _, _)| path == relocated)
            .expect("relocated resource in script");
        let crate::Descriptor::Search { index, .. } = serde_json::from_slice(&descriptor).unwrap()
        else {
            panic!("expected search descriptor");
        };
        let row = index
            .iter()
            .find(|row| row.path == relocated)
            .expect("relocated resource in descriptor");
        for searchable in [&script_searchable, &row.searchable] {
            assert!(searchable.split('\0').any(|term| term == "meeting agenda"));
            assert!(searchable.split('\0').any(|term| term == uri));
        }

        let size = script.len() + descriptor.len();
        let exact = CatalogBudget::with_limit(size);
        assert_eq!(build_indexes(&exact).unwrap(), (script, descriptor));
        assert_eq!(exact.remaining(), 0);
        assert!(build_indexes(&CatalogBudget::with_limit(size - 1)).is_err());
    }
}
