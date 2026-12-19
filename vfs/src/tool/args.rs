// Modified in OxMCP.
use std::collections::BTreeMap;
use std::ffi::OsString;

/// Arguments of a mounted tool, parsed as the generated script parses them.
#[derive(Debug, Eq, PartialEq)]
pub enum ToolArgs {
    Help,
    Invoke {
        pretty: bool,
        spill: bool,
        input: Vec<OsString>,
        prompt: bool,
    },
}

fn local_boolean<'a>(
    mut args: &'a [OsString],
    value: Option<&str>,
    name: &str,
    seen: bool,
) -> Result<(bool, &'a [OsString]), String> {
    if seen {
        return Err(format!("Duplicate option --{name}."));
    }
    let value = value.or_else(|| {
        let (next, rest) = args.split_first()?;
        if next != "true" && next != "false" {
            return None;
        }
        args = rest;
        next.to_str()
    });
    let parsed = match value {
        None | Some("true") => true,
        Some("false") => false,
        _ => return Err(format!("--{name} expects true or false.")),
    };
    Ok((parsed, args))
}

pub fn parse_tool_args(
    mut args: &[OsString],
    default_stdin: &str,
    options: &BTreeMap<String, String>,
    fallback: &str,
    terminal: bool,
) -> Result<ToolArgs, String> {
    let mut fields = Vec::new();
    let mut raw = None;
    let mut pretty = None;
    let mut spill = None;
    let mut local_options = true;
    while let Some((arg, rest)) = args.split_first() {
        args = rest;
        if local_options {
            if arg == "--help" {
                return Ok(ToolArgs::Help);
            }
            if arg.as_encoded_bytes().starts_with(b"--help=") {
                return Err("--help takes no value.".into());
            }
            if arg == "--" {
                local_options = false;
                continue;
            }
        }
        if !arg.as_encoded_bytes().starts_with(b"--") {
            if !fields.is_empty() {
                return Err("Expected an option of the form --name VALUE or --name=VALUE.".into());
            }
            if raw.replace(arg.clone()).is_some() {
                return Err("Pass one JSON object, or use --name VALUE options.".into());
            }
            continue;
        }

        let option = &arg.to_str().ok_or("option must be UTF-8")?[2..];
        let (name, value) = option
            .split_once('=')
            .map_or((option, None), |(name, value)| (name, Some(value)));
        if name.is_empty() {
            return Err("Expected a name after --.".into());
        }
        if local_options && (name == "pretty" || name == "spill") {
            let seen = if name == "pretty" { pretty } else { spill };
            let (parsed, rest) = local_boolean(args, value, name, seen.is_some())?;
            args = rest;
            if name == "pretty" {
                pretty = Some(parsed);
            } else {
                spill = Some(parsed);
            }
            continue;
        }

        if raw.is_some() {
            return Err("Pass one JSON object, or use --name VALUE options.".into());
        }
        let hint = options.get(name).map_or(fallback, String::as_str);
        if hint == "json-only" {
            return Err(format!(
                "Cannot infer the type of --{name}. Pass a JSON object on stdin or as a positional argument."
            ));
        }
        let value = if let Some(value) = value {
            value.into()
        } else if let Some((next, rest)) = args.split_first()
            && !next.as_encoded_bytes().starts_with(b"--")
        {
            args = rest;
            next.clone()
        } else if hint.split('|').any(|kind| kind == "boolean") {
            "true".into()
        } else {
            return Err(format!(
                "--{name} needs a value. Use --{name}=VALUE for a value starting with --."
            ));
        };
        fields.extend([name.into(), hint.into(), value]);
    }
    let mut prompt = false;
    let input = if !fields.is_empty() {
        let mut input = vec!["--fields".into()];
        input.extend(fields);
        input
    } else if let Some(raw) = raw {
        vec![raw]
    } else {
        let input = if default_stdin == "-" {
            prompt = terminal;
            "-"
        } else if terminal {
            "{}"
        } else {
            "--stdin-or-empty"
        };
        vec![input.into()]
    };
    Ok(ToolArgs::Invoke {
        pretty: pretty.unwrap_or(false),
        spill: spill.unwrap_or(true),
        input,
        prompt,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn parse_args(args: &[&str], default_stdin: &str, terminal: bool) -> Result<ToolArgs, String> {
        let options = [
            ("name", "string"),
            ("pretty", "boolean"),
            ("spill", "boolean"),
            ("help", "string"),
            ("bool", "boolean|string"),
            ("array", "array"),
            ("int", "integer"),
            ("recursive", "json-only"),
            ("forbidden", "forbidden"),
        ]
        .into_iter()
        .map(|(key, ty)| (key.into(), ty.into()))
        .collect();
        parse_tool_args(
            &args.iter().copied().map(OsString::from).collect::<Vec<_>>(),
            default_stdin,
            &options,
            "auto",
            terminal,
        )
    }

    fn input(args: &[&str]) -> (bool, bool, Value) {
        let ToolArgs::Invoke {
            pretty,
            spill,
            input,
            ..
        } = parse_args(args, "{}", true).unwrap()
        else {
            panic!("expected invocation")
        };
        (
            pretty,
            spill,
            serde_json::from_slice(&crate::tool::input(&input).unwrap()).unwrap(),
        )
    }

    #[test]
    fn matches_shell_tool_options_and_values() {
        assert_eq!(
            parse_args(&["--help", "--name"], "{}", false),
            Ok(ToolArgs::Help)
        );
        assert_eq!(
            input(&[
                "--pretty",
                "false",
                "--spill=false",
                "--name=--option",
                "--array",
                "[]",
                "--bool"
            ]),
            (
                false,
                false,
                json!({"name":"--option", "array":[], "bool":true})
            )
        );
        assert_eq!(
            input(&["--name=", "--int=7", "--bool=false"]),
            (false, true, json!({"name":"", "int":7, "bool":false}))
        );
    }

    #[test]
    fn supports_delimiter_positional_and_console_defaults() {
        assert_eq!(
            input(&[
                "--pretty",
                "true",
                "--spill=false",
                "--",
                "--pretty",
                "--spill",
                "--help=value",
                "--int",
                "-2"
            ]),
            (
                true,
                false,
                json!({"pretty":true, "spill":true, "help":"value", "int":-2})
            )
        );
        assert_eq!(
            input(&["--pretty", "{\"key\":1}"]),
            (true, true, json!({"key":1}))
        );
        for (default, terminal, expected, prompt) in [
            ("{}", true, "{}", false),
            ("{}", false, "--stdin-or-empty", false),
            ("-", true, "-", true),
            ("-", false, "-", false),
        ] {
            assert_eq!(
                parse_args(&[], default, terminal),
                Ok(ToolArgs::Invoke {
                    pretty: false,
                    spill: true,
                    input: vec![expected.into()],
                    prompt
                })
            );
        }
        assert_eq!(
            parse_args(&["-"], "-", true),
            Ok(ToolArgs::Invoke {
                pretty: false,
                spill: true,
                input: vec!["-".into()],
                prompt: false
            })
        );
    }

    #[test]
    fn separates_usage_errors_from_helper_validation() {
        for args in [
            &["--help=1"][..],
            &["--pretty=false", "--pretty"],
            &["--pretty=yes"],
            &["--spill=false", "--spill"],
            &["--spill=yes"],
            &["--name", "--int", "1"],
            &["--name=ok", "{}"],
            &["{}", "--name=ok"],
            &["{}", "{}"],
            &["--", "--"],
            &["--=x"],
            &["--recursive=1"],
        ] {
            assert!(parse_args(args, "{}", true).is_err(), "{args:?}");
        }
        for args in [
            ["--int", "one"],
            ["--forbidden", "1"],
            ["--int=1", "--int=2"],
        ] {
            let ToolArgs::Invoke { input, .. } = parse_args(&args, "{}", true).unwrap() else {
                panic!()
            };
            assert!(crate::tool::input(&input).is_err(), "{args:?}");
        }
    }
}
