// Modified in mcpmount, a project based on openai/mcpfs.
// Modified in OxMCP.
use super::*;
use serde_json::json;
use std::io::Write;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

fn descriptor() -> Value {
    json!({
        "name": "choose",
        "description": "Pick a size.\nReturn the result.",
        "inputSchema": {
            "type":"object", "required":["count"],
            "properties":{
                "size":{"type":"string", "enum":["small","large"], "default":"small"},
                "count":{"type":"integer", "minimum":1, "description":"Number of items."},
                "help":{"type":"object","properties":{"topic":{"type":"string"}}},
                "spill":{"type":"object"}
            }, "additionalProperties":false
        },
        "outputSchema":{
            "type":"object", "required":["items"],
            "properties":{"items":{"type":"array","items":{"type":"object","properties":{"ok":{"type":"boolean"}}}}}
        }
    })
}

// Capture the argv that the generated script would exec. The kernel test uses the real helper.
fn shell(desc: &Value, args: &[&str]) -> Output {
    let script = script(
        Path::new("/a b/c'd"),
        Path::new(DEFAULT_BASH),
        false,
        desc["name"].as_str().unwrap(),
        desc,
        false,
    );
    shell_script(&script, args)
}

fn shell_script(script: &[u8], args: &[&str]) -> Output {
    static NEXT_SCRIPT: AtomicUsize = AtomicUsize::new(0);
    let path = std::env::temp_dir().join(format!(
        "oxmcp-tool-{}-{}",
        std::process::id(),
        NEXT_SCRIPT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::File::create_new(&path)
        .unwrap()
        .write_all(script)
        .unwrap();
    let output = Command::new("bash")
        .args([
            "-c",
            "PATH=/no-external-commands; exec() { printf '%s\\0' \"$@\"; exit 0; }; script=$1; shift; source \"$script\"",
            "mounted tool",
        ])
        .arg(&path)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .output();
    std::fs::remove_file(path).unwrap();
    output.unwrap()
}

fn arguments(desc: &Value, args: &[&str]) -> Result<Value> {
    decoded_arguments(shell(desc, args))
}

fn decoded_arguments(output: Output) -> Result<Value> {
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let words: Vec<_> = std::str::from_utf8(&output.stdout)?
        .split_terminator('\0')
        .map(OsString::from)
        .collect();
    assert_eq!(
        &words[..3],
        ["/a b/c'd", "invoke", "mounted tool"].map(OsString::from)
    );
    Ok(serde_json::from_slice(&input(&words[3..])?)?)
}

#[test]
fn manual_formats_input_and_output_as_text() {
    let output = shell(&descriptor(), &["--help"]);
    assert!(output.status.success());
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let manual = String::from_utf8(output.stdout).unwrap();
    assert!(manual.contains("DESCRIPTION\n  Pick a size.\n  Return the result."));
    let digest = crate::tree::tool_definition(&descriptor()).unwrap();
    assert!(manual.contains(&format!("DEFINITION SHA-256\n  {digest}\n")));
    assert_eq!(
        manual.split_once("INPUT SCHEMA\n").unwrap().1,
        "  --count (required)  integer
    Number of items.
    minimum  1
  -- --help (optional)  object
    topic (optional)  string
  --size (optional)  string
    default  \"small\"
    enum  \"small\", \"large\"
  -- --spill (optional)  object
  The schema forbids additional properties.

OUTPUT SCHEMA
  object
    items (required)  array
      items  object
        ok (optional)  boolean
"
    );
}

#[test]
fn help_page_drops_the_options_block_that_every_tool_repeated() {
    let output = shell(&descriptor(), &["--help"]);
    assert!(output.status.success());
    let manual = String::from_utf8(output.stdout).unwrap();
    assert!(!manual.contains("\nOPTIONS\n"), "{manual}");
    assert!(!manual.contains("Show this page."), "{manual}");
    assert!(
        manual.contains("choose [--pretty] TOOL_OPTIONS"),
        "{manual}"
    );
    assert!(manual.contains("INPUT SCHEMA"), "{manual}");
}

#[test]
fn the_name_line_marks_read_only_and_destructive_tools() {
    for (annotations, name) in [
        (json!({"readOnlyHint": true}), "  choose [read-only]\n"),
        (json!({"destructiveHint": true}), "  choose [destructive]\n"),
        (
            json!({"readOnlyHint": true, "destructiveHint": true}),
            "  choose [destructive]\n",
        ),
        (json!({"readOnlyHint": "true"}), "  choose\n"),
    ] {
        let mut desc = descriptor();
        desc["annotations"] = annotations;
        let manual = String::from_utf8(shell(&desc, &["--help"]).stdout).unwrap();
        assert!(manual.contains(&format!("NAME\n{name}")), "{manual}");
    }
    let manual = String::from_utf8(shell(&descriptor(), &["--help"]).stdout).unwrap();
    assert!(manual.contains("NAME\n  choose\n"), "{manual}");
}

#[test]
fn the_windows_descriptor_help_carries_the_name_line_marker() {
    let mut desc = descriptor();
    desc["annotations"] = json!({"readOnlyHint": true});
    let bytes = super::descriptor("choose", "choose", &desc).unwrap();
    let Descriptor::Tool { help, .. } = serde_json::from_slice(&bytes).unwrap() else {
        panic!("expected tool descriptor")
    };
    assert!(help.contains("NAME\n  choose [read-only]\n"), "{help}");
}

#[test]
fn empty_parameters_are_distinct_from_constraints_without_named_properties() {
    for (schema, empty, expected) in [
        (
            json!({"type":"object", "properties":{}, "$schema":"https://json-schema.org/draft/2020-12/schema"}),
            true,
            "The schema allows additional properties.",
        ),
        (
            json!({"type":"object", "required":[], "additionalProperties":false}),
            true,
            "The schema forbids additional properties.",
        ),
        (
            json!({"type":"object", "minProperties":1}),
            false,
            "minProperties  1",
        ),
        (
            json!({"type":"object", "allOf":[{"required":["name"]}]}),
            false,
            "required  \"name\"",
        ),
    ] {
        let desc = json!({"name":"list", "inputSchema":schema});
        let output = shell(&desc, &["--pretty", "--help"]);
        assert!(output.status.success());
        let manual = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            manual.contains("No declared parameters."),
            empty,
            "{manual}"
        );
        assert!(manual.contains(expected), "{manual}");
    }
}

#[test]
fn synopsis_shows_named_input_for_an_optional_argument_object() {
    let mut desc = descriptor();
    desc["inputSchema"] = json!({"type": "object"});
    let help = String::from_utf8(shell(&desc, &["--help"]).stdout).unwrap();
    assert!(help.contains("choose [--pretty]\n"), "{help}");
    assert!(help.contains("choose [--pretty] TOOL_OPTIONS"), "{help}");
    assert_eq!(
        arguments(&desc, &["--label=meeting"]).unwrap(),
        json!({"label": "meeting"})
    );
}

#[test]
fn script_starts_with_readable_metadata_comments() {
    let desc = descriptor();
    let bash = Path::new("/nix/store/example-bash/bin/bash");
    let source = String::from_utf8(script(
        Path::new("/driver"),
        bash,
        false,
        "choose",
        &desc,
        false,
    ))
    .unwrap();
    let (header, logic) = source
        .split_once("\n\n# --- Executable logic ---\n")
        .unwrap();
    let (shebang, comments) = header.split_once('\n').unwrap();
    assert_eq!(shebang.strip_prefix("#!").unwrap(), bash.to_str().unwrap());
    assert!(comments.starts_with("# NAME\n#   choose\n#\n# DESCRIPTION\n"));
    assert!(header.lines().all(|line| line.starts_with('#')));
    let help = shell(&desc, &["--help"]);
    assert!(help.status.success());
    let commented_help = header
        .lines()
        .skip(1)
        .map(|line| line.strip_prefix("# ").unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        String::from_utf8(help.stdout).unwrap(),
        commented_help + "\n"
    );
    assert!(logic.starts_with("driver="));
}

#[test]
fn literal_metadata_and_missing_output() {
    let desc = json!({
        "name":"a/b", "description":"It's $(printf WRONG) \u{1b}[2J\nexit 7\nDon't expand \\\n$(printf WRONG)",
        "inputSchema":{"type":"object","properties":{"a'b*":{"type":"string"}}, "additionalProperties":false}
    });
    let output = shell(&desc, &["--help"]);
    assert!(output.status.success());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("  a%2Fb --help"));
    assert!(text.contains("It's $(printf WRONG) \\u001b[2J"));
    assert!(text.contains("--a'b* (optional)  string"));
    assert!(text.ends_with("OUTPUT SCHEMA\n  No output schema supplied.\n"));
    assert_eq!(
        arguments(&desc, &["--a'b*=001"]).unwrap(),
        json!({"a'b*":"001"})
    );
    assert!(
        arguments(&desc, &["--a'bZZ=001"])
            .unwrap_err()
            .to_string()
            .contains("unknown option")
    );
}

#[test]
fn named_options_preserve_types_delimiters_and_literal_values() {
    let desc = json!({"name":"example", "inputSchema": {
        "type":"object", "$defs":{"toggle":{"type":"boolean"}},
        "properties":{
            "foo":{"type":"integer"}, "amount":{"type":"number"}, "query":{"type":"string"},
            "yes":{"$ref":"#/$defs/toggle"}, "rows":{"type":"array"}, "item":{"type":"object"},
            "enabled":{"type":["boolean","null"]}, "pretty":{"type":"boolean"}, "help":{"type":"boolean"},
            "maybe":{"anyOf":[{"type":"string"},{"type":"null"}]}
        }
    }});
    let value = arguments(
        &desc,
        &[
            "--foo",
            "1234",
            "--query=00123",
            "--yes",
            "--enabled",
            "false",
            "--amount",
            "-3.5",
            "--rows",
            "[1,\"two\"]",
            "--item={\"x\":\"a=b\"}",
            "--maybe=null",
            "--extra=it's \"literal\"\\\n$(printf WRONG)",
            "--empty=",
            "--dash=--xyz",
            "--",
            "--pretty",
            "--help=false",
        ],
    )
    .unwrap();
    assert_eq!(
        value,
        json!({
            "foo":1234, "query":"00123", "yes":true, "enabled":false, "pretty":true, "help":false, "amount":-3.5, "rows":[1,"two"],
            "item":{"x":"a=b"}, "maybe":null, "extra":"it's \"literal\"\\\n$(printf WRONG)",
            "empty":"", "dash":"--xyz"
        })
    );
}

#[test]
fn spill_option_reaches_the_helper_and_is_a_tool_field_after_the_delimiter() {
    fn words(output: &Output) -> Vec<String> {
        String::from_utf8(output.stdout.clone())
            .unwrap()
            .split_terminator('\0')
            .map(str::to_owned)
            .collect()
    }

    let output = shell(&descriptor(), &["--spill=false"]);
    assert_eq!(&words(&output)[3..], ["--no-spill", "-"]);
    let output = shell(&descriptor(), &["--spill=true"]);
    assert_eq!(&words(&output)[3..], ["-"]);

    let mut desc = descriptor();
    desc["inputSchema"]["properties"]["spill"] = json!({"type": "boolean"});
    assert_eq!(
        arguments(&desc, &["--", "--spill=false"]).unwrap(),
        json!({"spill": false})
    );
    let output = shell(&desc, &["--", "--spill=false"]);
    assert_eq!(
        &words(&output)[3..],
        ["--fields", "spill", "boolean", "false"]
    );

    for (args, message) in [
        (
            &["--spill=false", "--spill"][..],
            "Duplicate option --spill.",
        ),
        (&["--spill=yes"], "--spill expects true or false."),
    ] {
        let output = shell(&descriptor(), args);
        assert_eq!(output.status.code(), Some(2));
        assert!(
            String::from_utf8(output.stderr).unwrap().contains(message),
            "{args:?}"
        );
    }
}

#[test]
fn bare_calls_respect_property_counts_and_schema_constraints() {
    for (schema, empty) in [
        (json!({"additionalProperties": {"type": "string"}}), true),
        (json!({"minProperties": 0, "maxProperties": 3}), true),
        (json!({"minProperties": 0.0, "maxProperties": 3.0}), true),
        (json!({"maxProperties": 0.0}), true),
        (json!({"properties": {"name": {"type": "string"}}}), false),
        (
            json!({"patternProperties": {"^name": {"type": "string"}}}),
            false,
        ),
        (json!({"minProperties": 1}), false),
        (json!({"maxProperties": -1}), false),
        (json!({"maxProperties": 0.5}), false),
        (json!({"required": ["name"]}), false),
        (json!({"allOf": [{"type": "object"}]}), false),
    ] {
        let mut desc = descriptor();
        desc["inputSchema"] = schema;
        desc["inputSchema"]["type"] = json!("object");
        let output = shell(&desc, &[]);
        assert!(output.status.success());
        let words = String::from_utf8(output.stdout).unwrap();
        let expected = if empty { "--stdin-or-empty\0" } else { "-\0" };
        assert!(words.ends_with(expected), "{words:?}");
    }
}

#[test]
fn recursive_references_require_explicit_json() {
    let desc = json!({"name":"example", "inputSchema":{
        "type":"object", "$defs":{"loop":{"$ref":"#/$defs/loop"}},
        "properties":{"data":{"$ref":"#/$defs/loop"}, "label":{"type":"invalid\0type"}}
    }});
    assert_eq!(
        arguments(&desc, &["--label=text"]).unwrap(),
        json!({"label":"text"})
    );
    assert!(
        arguments(&desc, &["--data=1234"])
            .unwrap_err()
            .to_string()
            .contains("Pass a JSON object")
    );
}

#[test]
fn extra_properties_use_their_declared_type_when_unambiguous() {
    let mut desc = json!({"name":"example", "inputSchema":{
        "type":"object", "additionalProperties":{"type":"string"}
    }});
    assert_eq!(
        arguments(&desc, &["--code=1234"]).unwrap(),
        json!({"code":"1234"})
    );
    desc["inputSchema"]["patternProperties"] = json!({"^count_":{"type":"integer"}});
    assert!(
        arguments(&desc, &["--count_a=12"])
            .unwrap_err()
            .to_string()
            .contains("Pass a JSON object")
    );
    let manual = shell(&desc, &["--help"]);
    assert!(manual.status.success());
    assert!(
        !String::from_utf8(manual.stdout)
            .unwrap()
            .contains("TOOL_OPTIONS")
    );
    let explicit = json!({"count_a":12});
    assert_eq!(
        arguments(&desc, &[&explicit.to_string()]).unwrap(),
        explicit
    );
}

#[test]
fn composed_schemas_share_types_and_required_names_between_help_and_flags() {
    let desc = json!({"name":"composed", "inputSchema": {
        "type":"object",
        "properties":{"query":{"type":"string"},"maybe":{}},
        "allOf":[
            {"required":["query","code"],"properties":{"code":{"type":"string"}}},
            {"properties":{"enabled":{"allOf":[{"type":"boolean"}]}}}
        ],
        "anyOf":[{"properties":{"maybe":{"type":"string"}}},{"properties":{"maybe":{"type":"integer"}}}]
    }});
    let output = shell(&desc, &["--help"]);
    assert!(output.status.success());
    let manual = String::from_utf8(output.stdout).unwrap();
    assert!(manual.contains("--query (required)  string"));
    assert!(manual.contains("--code (required)  string"));
    assert!(manual.contains("--enabled  boolean"));
    assert!(!manual.contains("--maybe"));
    assert!(manual.contains("Use a JSON object for inputs without a named option."));
    assert_eq!(
        arguments(&desc, &["--query=x", "--code", "123", "--enabled"]).unwrap(),
        json!({"query":"x","code":"123","enabled":true})
    );
    assert!(
        arguments(&desc, &["--maybe", "123"])
            .unwrap_err()
            .to_string()
            .contains("Pass a JSON object")
    );
}

#[test]
fn named_options_intersect_compatible_all_of_types() {
    let mut desc = descriptor();
    desc["inputSchema"] = json!({
        "type": "object",
        "properties": {
            "count": {"allOf": [{"type": ["integer", "string"]}, {"type": "number"}]}
        },
        "allOf": [
            {"properties": {"size": {"type": "number"}}},
            {"properties": {"size": {"type": ["integer", "string"]}}}
        ]
    });
    assert_eq!(
        arguments(&desc, &["--count=5", "--size=7"]).unwrap(),
        json!({"count": 5, "size": 7})
    );
    assert!(arguments(&desc, &["--count=5.5"]).is_err());
    assert!(arguments(&desc, &["--size=7.5"]).is_err());
    let help = String::from_utf8(shell(&desc, &["--help"]).stdout).unwrap();
    assert!(help.contains("--count  integer\n"), "{help}");
    assert!(help.contains("--size  integer\n"), "{help}");
}

#[test]
fn omitted_helper_input_defaults_to_an_empty_object() {
    assert_eq!(input(&[]).unwrap(), b"{}");
}

#[test]
fn malformed_options_cannot_turn_into_another_argument() {
    let desc = descriptor();
    for (args, message) in [
        (vec!["--count", "--size=one"], "needs a value"),
        (vec!["--=x"], "Expected a name"),
        (vec!["{}", "--count=1"], "Pass one JSON object"),
        (
            vec!["--count=1", "--count", "2"],
            "duplicate option --count",
        ),
        (
            vec!["--count=1,\"size\":\"large\""],
            "expects a JSON value of type integer",
        ),
        (vec!["--other=1"], "unknown option --other"),
        (vec!["--pretty=bad"], "--pretty expects true or false"),
        (vec!["--help=false"], "--help takes no value"),
        (vec!["?"], "expected a JSON object"),
        (
            vec!["--pretty", "--pretty=false"],
            "Duplicate option --pretty",
        ),
    ] {
        let error = arguments(&desc, &args).unwrap_err();
        assert!(error.to_string().contains(message), "{args:?}: {error}");
    }
}

#[test]
fn root_reference_exposes_its_named_properties() {
    for reference in [
        "#/$defs/Arguments",
        "#/$defs/Argument%20object",
        "#/$defs/alias",
    ] {
        let mut desc = descriptor();
        let object = json!({
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"]
        });
        desc["inputSchema"] = json!({
            "$ref": reference,
            "$defs": {
                "Arguments": object,
                "Argument object": object,
                "alias": {"$ref": "#/$defs/Argument%20object"}
            }
        });
        assert_eq!(
            arguments(&desc, &["--name=001"]).unwrap(),
            json!({"name": "001"})
        );
        let help = String::from_utf8(shell(&desc, &["--help"]).stdout).unwrap();
        assert!(help.contains("--name (required)  string"), "{help}");
    }
}

#[test]
fn root_reference_cycle_preserves_named_properties() {
    let desc = json!({"name": "choose", "inputSchema": {
        "$ref": "#/$defs/alias",
        "$defs": {"alias": {"$ref": "#", "properties": {"name": {"type": "string"}}}}
    }});
    assert_eq!(
        arguments(&desc, &["--name=001"]).unwrap(),
        json!({"name": "001"})
    );
}

#[test]
fn root_reference_does_not_infer_fields_from_an_embedded_resource() {
    let desc = json!({"name": "choose", "inputSchema": {
        "$ref": "#/$defs/alias",
        "$defs": {
            "Args": {"properties": {"label": {"type": "integer"}}},
            "alias": {
                "$id": "https://example.test/embedded",
                "$ref": "#/$defs/Args",
                "properties": {"aliasFlag": {"type": "boolean"}},
                "$defs": {"Args": {"properties": {"label": {"type": "string"}}}}
            }
        }
    }});
    for arg in ["--label=5", "--aliasFlag"] {
        let error = arguments(&desc, &[arg]).unwrap_err().to_string();
        assert!(error.contains("Pass a JSON object"), "{error}");
    }
    assert_eq!(
        arguments(&desc, &[r#"{"label":"5"}"#]).unwrap(),
        json!({"label": "5"})
    );
}

#[test]
fn help_limit_counts_shell_comment_bytes_and_retains_named_options() {
    let mut desc = descriptor();
    desc["description"] = json!("Choose café.\n\nChoose a size.");
    let generate = |limit| {
        script_with_limits(
            Path::new("/a b/c'd"),
            Path::new(DEFAULT_BASH),
            false,
            "choose",
            &desc,
            (limit, OPTION_LIMIT),
            false,
        )
    };
    let normal = generate(HELP_LIMIT);
    let header = std::str::from_utf8(&normal)
        .unwrap()
        .split_once("\n# --- Executable logic")
        .unwrap()
        .0;
    assert_eq!(generate(header.len()), normal);
    let short = generate(header.len() - 1);
    let text = std::str::from_utf8(&short).unwrap();
    assert!(text.split_once("\n# --- Executable logic").unwrap().0.len() < header.len());
    let help = shell_script(&short, &["--help"]);
    assert!(help.status.success());
    assert!(
        std::str::from_utf8(&help.stdout)
            .unwrap()
            .contains("Detailed help omitted")
    );
    assert_eq!(
        decoded_arguments(shell_script(&short, &["--count=3"])).unwrap(),
        json!({"count":3})
    );
}

#[test]
fn option_limit_counts_escaped_bytes_and_falls_back_to_explicit_json() {
    let desc = json!({"inputSchema": {"type":"object", "properties": {
        "name's": {"type":"string"}, "quantity": {"type":"integer"}
    }}});
    let generate = |limit| {
        script_with_limits(
            Path::new("/a b/c'd"),
            Path::new(DEFAULT_BASH),
            false,
            "choose",
            &desc,
            (HELP_LIMIT, limit),
            false,
        )
    };
    let normal = generate(OPTION_LIMIT);
    let script = std::str::from_utf8(&normal).unwrap();
    let (_, cases) = script.split_once("  case \"$1\" in\n").unwrap();
    let table = cases.split_once("  esac\n").unwrap().0;
    assert_eq!(generate(table.len()), normal);
    let short = generate(table.len() - 1);
    let help = shell_script(&short, &["--help"]);
    assert!(help.status.success());
    assert!(
        std::str::from_utf8(&help.stdout)
            .unwrap()
            .contains("Pass a JSON object")
    );
    let named = shell_script(&short, &["--quantity=3"]);
    assert!(!named.status.success());
    assert!(
        std::str::from_utf8(&named.stderr)
            .unwrap()
            .contains("Pass a JSON object")
    );
    let input = json!({"name's":"001", "quantity":3});
    assert_eq!(
        decoded_arguments(shell_script(&short, &[&input.to_string()])).unwrap(),
        input
    );
}

#[test]
fn option_analysis_skips_descriptive_text_and_stops_at_its_work_budget() {
    let schema = json!({"properties":{"count":{
        "type":"integer", "description":"The number of items to return."
    }}});
    let options = help::option_types(&schema, 16).unwrap();
    assert_eq!(options.fields["count"], "integer");
    assert!(help::option_types(&schema, 4).is_none());
}

#[test]
fn reserved_local_options_are_exactly_the_ones_the_generated_tool_handles_itself() {
    let candidates = reserved_option_candidates();
    let properties: Map<String, Value> = candidates
        .iter()
        .map(|name| (name.clone(), json!({"type":"string"})))
        .collect();
    let desc = json!({"inputSchema":{"type":"object","properties":properties}});
    let rendered = script(
        Path::new("/a b/c'd"),
        Path::new(DEFAULT_BASH),
        false,
        "t",
        &desc,
        false,
    );
    for name in &candidates {
        let flag = format!("--{name}");
        let joined = format!("{flag}=true");
        let expected_local = RESERVED_LOCAL_OPTIONS.contains(&name.as_str());
        for args in [[flag.as_str(), "true"].as_slice(), &[joined.as_str()]] {
            let output = shell_script(&rendered, args);
            if args == ["--help=true"] {
                assert_eq!(output.status.code(), Some(2));
            } else {
                assert!(
                    output.status.success(),
                    "{args:?} was rejected, stderr: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            let stdout = std::str::from_utf8(&output.stdout).unwrap();
            let words: Vec<_> = stdout.split_terminator('\0').collect();
            assert_eq!(
                words.ends_with(&["--fields", name, "string", "true"]),
                !expected_local,
                "{args:?}: --{name} {} reach the driver as a --fields entry, driver received: {words:?}",
                if expected_local { "must not" } else { "must" }
            );
            let forwarded = shell_script(&rendered, &[&["--"][..], args].concat());
            assert!(forwarded.status.success(), "{args:?} after --");
            let stdout = std::str::from_utf8(&forwarded.stdout).unwrap();
            let words: Vec<_> = stdout.split_terminator('\0').collect();
            assert!(
                words.ends_with(&["--fields", name, "string", "true"]),
                "{args:?} after --: {words:?}"
            );
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn helper_shebang_needs_an_absolute_plain_path_that_fits() {
    let desc = descriptor();
    let long = format!("/{}/oxmcp-tool", "a".repeat(SHEBANG_LIMIT));
    for (helper, supported, first) in [
        ("/opt/oxmcp-tool", true, "#!/opt/oxmcp-tool script\n"),
        ("/opt/oxmcp-tool", false, "#!/bin/bash\n"),
        ("oxmcp-tool", true, "#!/bin/bash\n"),
        ("/a b/oxmcp-tool", true, "#!/bin/bash\n"),
        ("/a\tb/oxmcp-tool", true, "#!/bin/bash\n"),
        (long.as_str(), true, "#!/bin/bash\n"),
    ] {
        let bytes = script(
            Path::new(helper),
            Path::new(DEFAULT_BASH),
            supported,
            "choose",
            &desc,
            false,
        );
        assert!(bytes.starts_with(first.as_bytes()), "{helper}");
        assert_eq!(
            tool_shebang_len(Path::new(helper), Path::new(DEFAULT_BASH), supported),
            first.len()
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn bash_fallback_keeps_metadata_and_the_legacy_helper_calls() {
    let mut desc = descriptor();
    desc["annotations"] = json!({"readOnlyHint": true});
    let long = format!("/{}/oxmcp-tool", "a".repeat(SHEBANG_LIMIT));
    for (helper, supported) in [
        ("/opt/oxmcp-tool", false),
        ("/a b/oxmcp-tool", true),
        (long.as_str(), true),
    ] {
        let bytes = script(
            Path::new(helper),
            Path::new(DEFAULT_BASH),
            supported,
            "choose",
            &desc,
            true,
        );
        assert!(bytes.starts_with(b"#!/bin/bash\n"), "{helper}");
        let tool = parse_script(&bytes).unwrap();
        assert!(tool.read_only, "{helper}");
        assert_eq!(tool.input_schema, Some(desc["inputSchema"].clone()));
        assert_eq!(tool.fallback, "forbidden");
        // The wrapper still ends in the legacy `invoke` call, which 0.4.5 helpers understand.
        let words: Vec<_> = shell_script(&bytes, &["--count=2"])
            .stdout
            .split(|&byte| byte == 0)
            .map(|word| String::from_utf8(word.to_vec()).unwrap())
            .collect();
        assert_eq!(&words[..2], [helper, "invoke"], "{helper}");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn helper_reads_the_same_options_and_errors_as_the_bash_script() {
    let mut properties = descriptor()["inputSchema"]["properties"].clone();
    for (name, kind) in [
        ("it's", "string"),
        ("a b", "integer"),
        ("x|y", "boolean"),
        ("two\nlines", "string"),
    ] {
        properties[name] = json!({"type": kind});
    }
    let cases = [
        descriptor(),
        json!({"name":"t", "inputSchema":{"type":"object"}}),
        json!({"name":"t", "description":"-- Executable logic --\n\nx",
            "inputSchema":{"type":"object", "properties":properties}}),
    ];
    let all: &[&[&str]] = &[
        &[],
        &["--help"],
        &["--help=1"],
        &["-"],
        &["{}", "{}"],
        &["{\"count\":1}"],
        &["--pretty", "--spill=false", "--count", "3", "--size=small"],
        &["--pretty", "false", "--count=1"],
        &["--pretty=yes"],
        &["--pretty="],
        &["--help="],
        &["--spill", "--spill=false"],
        &["--spill=false", "--spill"],
        &["--", "--help", "--pretty"],
        &["--count"],
        &["--count", "--size", "x"],
        &["--count=1", "{}"],
        &["--=x"],
        &["--it's", "a'b"],
        &["--a b", "7"],
        &["--x|y", "--ok=1"],
        &["--two\nlines=x\ny"],
        &["--help", "--bogus"],
        &["--recursive=1"],
        &["--other"],
    ];
    for desc in &cases {
        let bytes = script(
            Path::new("/a b/c'd"),
            Path::new(DEFAULT_BASH),
            true,
            "t",
            desc,
            false,
        );
        let native = script(
            Path::new("/opt/oxmcp-tool"),
            Path::new(DEFAULT_BASH),
            true,
            "t",
            desc,
            false,
        );
        let tool = parse_script(&native).unwrap();
        for args in all {
            let output = shell_script(&bytes, args);
            let os: Vec<OsString> = args.iter().map(OsString::from).collect();
            let stdout = String::from_utf8(output.stdout).unwrap();
            let parsed = parse_tool_args(
                &os,
                &tool.default_stdin,
                &tool.options,
                &tool.fallback,
                false,
            );
            match parsed {
                Ok(ToolArgs::Help) => {
                    assert_eq!(output.status.code(), Some(0), "{args:?}");
                    assert_eq!(stdout, tool.help, "{args:?}");
                }
                Ok(ToolArgs::Invoke {
                    pretty,
                    spill,
                    input,
                    ..
                }) => {
                    let mut expected = vec!["/a b/c'd", "invoke", "mounted tool"];
                    expected.extend(pretty.then_some("--pretty"));
                    expected.extend((!spill).then_some("--no-spill"));
                    expected.extend(input.iter().map(|word| word.to_str().unwrap()));
                    let words: Vec<_> = stdout.split_terminator('\0').collect();
                    assert_eq!(output.status.code(), Some(0), "{args:?}");
                    assert_eq!(words, expected, "{args:?}");
                }
                Err(message) => {
                    let stderr = String::from_utf8(output.stderr).unwrap();
                    assert_eq!(output.status.code(), Some(2), "{args:?}");
                    assert_eq!(
                        stderr,
                        format!("{message}\nRun this tool with --help for usage.\n")
                    );
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn only_a_filtered_unambiguous_read_only_tool_passes_the_hint_to_clients() {
    for (filtered, annotations, expected) in [
        (true, json!({"readOnlyHint":true}), true),
        (
            true,
            json!({"readOnlyHint":true,"destructiveHint":false}),
            true,
        ),
        (
            true,
            json!({"readOnlyHint":true,"destructiveHint":true}),
            false,
        ),
        (false, json!({"readOnlyHint":true}), false),
        (true, json!({}), false),
    ] {
        let mut desc = descriptor();
        desc["annotations"] = annotations;
        let bytes = script(
            Path::new("/opt/oxmcp-tool"),
            Path::new(DEFAULT_BASH),
            true,
            "choose",
            &desc,
            filtered,
        );
        assert_eq!(parse_script(&bytes).unwrap().read_only, expected);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn the_script_carries_the_original_schema_and_description_within_bounds() {
    let desc = descriptor();
    let bytes = script(
        Path::new("/opt/oxmcp-tool"),
        Path::new(DEFAULT_BASH),
        true,
        "choose",
        &desc,
        false,
    );
    let tool = parse_script(&bytes).unwrap();
    assert_eq!(tool.input_schema, Some(desc["inputSchema"].clone()));
    assert_eq!(
        tool.description.as_deref(),
        Some("Pick a size.\nReturn the result.")
    );

    let mut large = descriptor();
    large["inputSchema"]["properties"]["size"]["description"] = json!("x".repeat(SCHEMA_LIMIT));
    large["description"] = json!("y".repeat(DESCRIPTION_LIMIT + 1));
    let tool = parse_script(&script(
        Path::new("/opt/oxmcp-tool"),
        Path::new(DEFAULT_BASH),
        true,
        "choose",
        &large,
        false,
    ))
    .unwrap();
    assert_eq!((tool.input_schema, tool.description), (None, None));
}
