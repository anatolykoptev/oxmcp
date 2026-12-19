from pathlib import Path
import subprocess

def change(file, old, new):
    path = Path(file)
    source = path.read_text()
    n = source.index(old)
    assert n < source.find("#[cfg(test)]\nmod tests") or "#[cfg(test)]\nmod tests" not in source
    path.write_text(source[:n] + new + source[n + len(old):])

def reject(crate, names):
    cmd = ["cargo", "test", "--locked", "--lib", "-p", crate, "--", *names]
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=480)
    print(r.stdout[-2600:])
    if "test result: FAILED" not in r.stdout:
        print(r.stderr[-1000:])
        raise RuntimeError("expected a completed test run with failed assertions")
    for name in names:
        assert f"::{name} ... FAILED" in r.stdout, name
        print("Control detected:", name)

change("ioctl/src/mcp.rs", "saved.absorb(members);", "drop(members);")
reject("oxmcp-ioctl", ["group_selects_before_spilling_and_preserves_errors_and_nulls"])
change("ioctl/src/mcp.rs", '["query", "q",', '["alternate", "q",')
change("ioctl/src/mcp.rs", "estimate <= MAX_TOOL_INPUT,", "estimate <= usize::MAX,")
change("ioctl/src/protocol.rs", "self.counter.fetch_max(self.used, Ordering::Relaxed);", "self.counter.store(0, Ordering::Relaxed);")
change("ioctl/src/protocol.rs", "for path in &self.0 {", "for path in self.0.iter().take(0) {")
change("ioctl/src/protocol.rs", "let mut end = SPILL_HEAD;", "let mut end = SPILL_HEAD - 1;")
reject("oxmcp-ioctl", [
    "a_saved_file_is_removed_when_its_response_is_not_delivered",
    "a_saved_file_is_removed_when_its_reply_is_not_delivered",
    "saved_files_are_removed_unless_kept",
    "selection_rejects_dense_arrays_before_allocating_the_tree",
    "one_existing_text_argument_is_the_fallback_search",
    "a_failed_media_call_leaves_no_file_behind",
    "large_success_results_spill_to_a_file",
    "one_process_saves_more_results_than_the_taken_name_limit",
])
change("vfs/src/tool/args.rs", 'if arg == "--help" {', 'if arg == "--unused" {')
change("vfs/src/tool/args.rs", 'return Err("--help takes no value.".into());', 'return Ok(ToolArgs::Help);')
change("vfs/src/tool/args.rs", "spill: spill.unwrap_or(true)", "spill: spill.unwrap_or(false)")
change("vfs/src/session/local.rs", "fresh.published = Some(published)", "fresh.published = None")
change("vfs/src/tool.rs", "helper.is_absolute() && plain && fits", "plain && fits")
change("vfs/src/tool.rs", "read_only: read_only_filter", "read_only: false")
change("vfs/src/tool.rs", 'input_schema: Some(&desc["inputSchema"])', 'input_schema: None::<&Value>')
reject("oxmcp-vfs", [
    "matches_shell_tool_options_and_values",
    "separates_usage_errors_from_helper_validation",
    "supports_delimiter_positional_and_console_defaults",
    "local_discovery_replays_both_pages_without_starting_the_backend",
    "bash_fallback_keeps_metadata_and_the_legacy_helper_calls",
    "helper_shebang_needs_an_absolute_plain_path_that_fits",
    "only_a_filtered_unambiguous_read_only_tool_passes_the_hint_to_clients",
    "the_script_carries_the_original_schema_and_description_within_bounds",
])

def rejected(name, test):
    r = subprocess.run(["cargo","test","--locked","-p","oxmcp","--test",name,"--",test],capture_output=True, text=True, timeout=360)
    print(r.stdout[-1150:])
    assert "test result: FAILED" in r.stdout and test + " ... FAILED" in r.stdout, r.stderr[-1100:]
    print("Control detected:", test)

change("oxmcp/src/macos/local.rs", "!bool::from(self.token.as_bytes().ct_eq(bearer))", "self.token.len() != bearer.len()")
rejected("cli","rejected_requests_never_start_or_call_the_backend_and_a_valid_one_does")

change("vfs/src/mcp.rs", "config.reinit_on_expired_session = !options.pin_session;", "config.reinit_on_expired_session = true;")
name = "read_only_tools_recheck_the_session_before_dispatch_after_http_expiry"
r = subprocess.run(["cargo","test","--locked","-p","oxmcp-vfs","--test","session_recovery","--",name],capture_output=True, text=True, timeout=360)
print(r.stdout[-1100:])
assert "test result: FAILED" in r.stdout and name + " ... FAILED" in r.stdout, r.stderr[-1100:]
print("Control detected:", name)
