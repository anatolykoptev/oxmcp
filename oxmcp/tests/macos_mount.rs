// Modified in OxMCP.
#![cfg(target_os = "macos")]

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

const ADAPTER: &str = env!("CARGO_BIN_EXE_oxmcp");
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);

fn build_helper() -> Result<()> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut cargo = Command::new(env!("CARGO"));
    cargo.current_dir(repo).args([
        "build",
        "--locked",
        "-p",
        "oxmcp-tool",
        "--message-format=json-render-diagnostics",
    ]);
    if !cfg!(debug_assertions) {
        cargo.arg("--release");
    }
    let output = command_output(&mut cargo, Duration::from_secs(300))?;
    let built = stdout(&output)?
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| message["target"]["name"] == "oxmcp-tool")
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
        .context("cargo reported no oxmcp-tool executable")?;
    let helper = Path::new(ADAPTER).with_file_name("oxmcp-tool");
    if built.canonicalize()? != helper.canonicalize().unwrap_or_else(|_| helper.clone()) {
        let temp = tempfile::NamedTempFile::new_in(helper.parent().unwrap())?;
        fs::copy(built, temp.path())?;
        temp.persist(helper)?;
    }
    Ok(())
}

fn stdout(output: &Output) -> Result<&str> {
    ensure!(
        output.status.success(),
        "{}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(std::str::from_utf8(&output.stdout)?)
}

fn check_client_instructions(dir: &Path, root: &Path) -> Result<()> {
    let setup = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/oxmcp-files");
    let project = dir.join("project");
    fs::create_dir(&project)?;
    let mut preview = Command::new(&setup);
    preview
        .current_dir(&project)
        .args(["codex", "--mount"])
        .arg(root)
        .args(["--persistent", "--route", "--oxmcp"])
        .arg(ADAPTER);
    let mut bridge = Command::new(ADAPTER);
    bridge.args(["serve", "--route"]);
    for i in 0..9 {
        preview.arg("--read").arg(format!("docs.v2/read{i}"));
        bridge.arg(root.join(format!("docs.v2/tools/read{i}")));
        if i == 7 {
            stdout(&run_command(&mut preview)?)?;
            stdout(&run_command(&mut bridge)?)?;
        }
    }
    for command in [&mut preview, &mut bridge] {
        let too_many = run_command(command)?;
        assert!(!too_many.status.success());
        assert!(String::from_utf8_lossy(&too_many.stderr).contains("to 8"));
    }
    let selected = run_command(
        Command::new("/bin/sh")
            .args([
                "-ec",
                r#"printf '%s\n' "$1" | "$2" serve --route --select lookup /enabled "$3""#,
                "route",
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"lookup","arguments":{"enabled":false,"foo":17}}}"#,
                ADAPTER,
            ])
            .arg(root.join("docs.v2/tools/lookup")),
    )?;
    let reply: Value = serde_json::from_str(stdout(&selected)?)?;
    assert_eq!(
        reply["result"]["structuredContent"],
        json!({"value": false})
    );
    assert_eq!(reply["result"]["content"][0]["text"], "false");
    let guide = project.join("AGENTS.md");
    let original = b"# Existing\r\nKeep this.";
    fs::write(&guide, original)?;
    for (client, file) in [
        ("claude", project.join(".claude/rules/oxmcp.md")),
        ("codex", project.join("AGENTS.override.md")),
    ] {
        if client == "codex" {
            fs::write(&file, original)?;
        }
        let run = |args: &[&str]| {
            run_command(
                Command::new(&setup)
                    .current_dir(&project)
                    .arg(client)
                    .args(args),
            )
        };
        let path = root.to_str().context("fixture mount path")?;
        let baseline = if client == "codex" {
            &original[..]
        } else {
            &[]
        };
        stdout(&run(&["--mount", path])?)?;
        assert_eq!(file.try_exists()?, client == "codex");
        if client == "codex" {
            fs::write(
                &file,
                concat!(
                    "# Existing\r\nKeep this.\r\n\r\n",
                    "<!-- oxmcp-files:begin v1 sha256=",
                    "45823358f556f67d04756bae20f0f3829a8ef0d8eb535b6f35cc2877ad555789",
                    " lead=2 -->\r\nOld generated instructions.\r\n<!-- oxmcp-files:end -->\r\n",
                ),
            )?;
        }
        let apply = ["--mount", path, "--apply"];
        stdout(&run(&apply)?)?;
        let installed = fs::read_to_string(&file)?;
        assert!(installed.as_bytes().starts_with(baseline));
        if client == "codex" {
            assert!(installed.contains("<!-- oxmcp-files:begin v2 -->\r\n## OxMCP reads"));
            assert!(!installed.contains("Old generated instructions."));
        }
        assert!(installed.contains(r#"`"MOUNT/SERVER/tools/TOOL" 'JSON_OBJECT'`"#));
        assert!(installed.contains(r#"`"MOUNT/search" --tools TERM`"#));
        assert!(installed.contains("returned path relative to MOUNT"));
        assert!(installed.contains("--help"));
        assert!(installed.contains(&format!("Mount root: `{path}`")));
        assert_eq!(installed.matches(path).count(), 1);
        assert!(!project.join(".mcp.json").exists());
        assert!(!project.join(".codex/config.toml").exists());
        stdout(&run(&apply)?)?;
        assert_eq!(fs::read_to_string(&file)?, installed);
        let (lookup, fail, large_row) = if client == "codex" {
            let lookup = "`docs.v2/lookup`".to_owned();
            let fail = "`docs.v2/fail`".to_owned();
            let large_row = format!("- {fail} [large]");
            (lookup, fail, large_row)
        } else {
            let lookup = format!("\"{path}/docs.v2/tools/lookup\"");
            let fail = format!("\"{path}/docs.v2/tools/fail\"");
            let large_row = format!("- docs.v2/fail [large] → `{fail}`");
            (lookup, fail, large_row)
        };
        let select = |name: &str| run(&["--mount", path, "--read", name, "--apply"]);
        stdout(&select("docs.v2/lookup")?)?;
        let installed = fs::read_to_string(&file)?;
        assert!(installed.contains(&lookup));
        if client == "claude" {
            assert!(!installed.contains("SERVER/tools/TOOL"));
        } else {
            assert!(!installed.contains(" --tools TERM"));
        }
        assert!(installed.contains("Include oxmcp_search only if the command declares it."));
        for name in ["docs.v2/do_stuff", "../lookup", "docs.v2/.."] {
            assert!(!select(name)?.status.success(), "{name}");
            assert_eq!(fs::read_to_string(&file)?, installed);
        }
        assert!(!installed.contains("## Adaptive OxMCP reads"));
        let adaptive = |extra: &[&str]| {
            let mut args = vec!["--mount", path, "--apply"];
            args.extend_from_slice(extra);
            run(&args)
        };
        stdout(&adaptive(&[
            "--adaptive",
            "--read",
            "docs.v2/lookup",
            "--read",
            "docs.v2/lookup",
            "--large-read",
            "docs.v2/fail",
            "--large-read",
            "docs.v2/fail",
        ])?)?;
        let adaptive_text = fs::read_to_string(&file)?;
        assert!(adaptive_text.as_bytes().starts_with(baseline));
        assert!(adaptive_text.contains("## Adaptive OxMCP reads"));
        assert!(adaptive_text.contains("native MCP"));
        assert!(adaptive_text.contains("--spill=false"));
        assert_eq!(adaptive_text.matches(&lookup).count(), 1);
        assert_eq!(adaptive_text.matches(&fail).count(), 1);
        assert!(adaptive_text.contains(&large_row));
        assert!(!adaptive_text.contains("docs.v2/lookup [large]"));
        if client == "codex" {
            assert!(!adaptive_text.contains("`docs.v2/lookup` [large]"));
            assert_eq!(adaptive_text.matches(path).count(), 1);
            let pipeline = r#"`"MOUNT/SERVER/tools/TOOL" --spill=false 'JSON_OBJECT' | FILTER`"#;
            assert!(
                adaptive_text.contains(pipeline),
                "missing inline subset pipeline"
            );
            assert_eq!(adaptive_text.matches("MOUNT/SERVER/tools/TOOL").count(), 1);
            assert!(adaptive_text.contains(&format!(
                "{large_row}\r\nMount root: `{path}`\r\n<!-- oxmcp-files:end v2 sha256="
            )));
        }
        stdout(&adaptive(&["--adaptive", "--large-read", "docs.v2/fail"])?)?;
        let large_only = fs::read_to_string(&file)?;
        assert!(large_only.contains("## Adaptive OxMCP reads"));
        assert!(large_only.contains(&fail) && !large_only.contains(&lookup));
        stdout(&adaptive(&["--adaptive", "--read", "docs.v2/lookup"])?)?;
        let ordinary_only = fs::read_to_string(&file)?;
        assert!(ordinary_only.contains(&lookup) && !ordinary_only.contains("[large]"));
        assert!(ordinary_only.contains("native MCP directly for compact results"));
        assert!(!installed.contains("native MCP directly for compact results"));
        assert!(ordinary_only.contains("use the mounted command even if native MCP is available"));
        for guide in [&installed, &ordinary_only] {
            assert!(guide.contains("part of a document or list"));
            assert!(guide.contains("--spill=false 'JSON_OBJECT' | FILTER"));
            assert!(guide.contains("directly without discovery"));
            assert!(guide.contains("Never replay uncertain calls"));
        }
        for args in [
            &["--adaptive"][..],
            &["--large-read", "docs.v2/fail"],
            &["--adaptive", "--large-read", "docs.v2/do_stuff"],
            &["--adaptive", "--large-read", "../fail"],
            &["--adaptive", "--read", "docs.v2/do_stuff"],
            &[
                "--adaptive",
                "--read",
                "docs.v2/lookup",
                "--large-read",
                "docs.v2/lookup",
            ],
        ] {
            assert!(!adaptive(args)?.status.success(), "{args:?}");
            assert_eq!(fs::read_to_string(&file)?, ordinary_only, "{args:?}");
        }
        for flag in ["--adaptive", "--large-read"] {
            let mut args = vec!["--remove", "--apply", flag];
            if flag == "--large-read" {
                args.push("docs.v2/fail");
            }
            assert!(!run(&args)?.status.success(), "{args:?}");
            assert_eq!(fs::read_to_string(&file)?, ordinary_only, "{args:?}");
        }
        stdout(&select("docs.v2/lookup")?)?;
        assert_eq!(fs::read_to_string(&file)?, installed);
        let edited = installed.replace("authorized reads", "edited reads");
        fs::write(&file, &edited)?;
        let remove = ["--remove", "--apply"];
        assert!(!run(&remove)?.status.success());
        assert_eq!(fs::read_to_string(&file)?, edited);
        fs::write(&file, installed)?;
        stdout(&run(&remove)?)?;
        if client == "codex" {
            assert_eq!(fs::read(&file)?, original);
        } else {
            assert!(!file.try_exists()?);
        }
        assert_eq!(fs::read(&guide)?, original);
        check_persistent_setup(&setup, &project, client, path, &file)?;
    }
    Ok(())
}

fn check_persistent_setup(
    setup: &Path,
    project: &Path,
    client: &str,
    root: &str,
    file: &Path,
) -> Result<()> {
    let exe = fs::canonicalize(ADAPTER)?;
    let exe = exe.to_str().context("fixture oxmcp path")?;
    let (config, seed) = if client == "claude" {
        (
            project.join(".mcp.json"),
            "{\n  \"mcpServers\": {\n    \"other\": {\n      \"command\": \"echo\"\n    }\n  }\n}\n",
        )
    } else {
        (
            project.join(".codex/config.toml"),
            "model = \"x\"\n\n[mcp_servers.other]\ncommand = \"echo\"",
        )
    };
    let run = |args: &[&str]| {
        run_command(
            Command::new(setup)
                .current_dir(project)
                .arg(client)
                .args(args),
        )
    };
    let call = |extra: &[&str]| run(&[&["--mount", root, "--persistent"][..], extra].concat());
    let state = |path: &Path| -> Result<Option<Vec<u8>>> {
        Ok(if path.try_exists()? {
            Some(fs::read(path)?)
        } else {
            None
        })
    };
    let initial = state(file)?;
    let lookup = ["--oxmcp", exe, "--read", "docs.v2/lookup"];
    let apply = [&lookup[..], &["--apply"][..]].concat();
    let both = [&lookup[..], &["--read", "docs.v2/fail", "--apply"][..]].concat();
    let key = "oxmcp-docs_v2-lookup";
    fs::create_dir_all(config.parent().context("config directory")?)?;
    fs::write(&config, seed)?;
    stdout(&run_command(
        Command::new("/bin/chmod")
            .args(["+a", "everyone allow read"])
            .arg(&config),
    )?)?;
    let refused = call(&apply)?;
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("ACL"));
    assert_eq!(fs::read_to_string(&config)?, seed);
    stdout(&run_command(
        Command::new("/bin/chmod").arg("-N").arg(&config),
    )?)?;

    stdout(&call(&lookup)?)?;
    assert_eq!(fs::read_to_string(&config)?, seed);
    assert_eq!(state(file)?, initial);

    stdout(&call(&apply)?)?;
    let installed = fs::read_to_string(&config)?;
    let tool_path = format!("{root}/docs.v2/tools/lookup");
    if client == "claude" {
        let parsed: Value = serde_json::from_str(&installed)?;
        assert_eq!(parsed["mcpServers"]["other"], json!({"command": "echo"}));
        assert_eq!(
            parsed["mcpServers"][key],
            json!({"command": exe, "args": ["serve", "--route", tool_path]})
        );
    } else {
        assert!(installed.starts_with(seed));
        assert!(installed.contains(&format!(
            "[mcp_servers.{key}]\ncommand = {}\nargs = [\"serve\", \"--route\", \"{tool_path}\"]\n",
            Value::from(exe)
        )));
    }
    assert!(fs::read_to_string(file)?.contains(&format!("MCP server `{key}`")));
    stdout(&call(&apply)?)?;
    assert_eq!(fs::read_to_string(&config)?, installed);
    stdout(&call(&both)?)?;
    assert!(fs::read_to_string(&config)?.contains("oxmcp-docs_v2-fail"));
    stdout(&call(&apply)?)?;
    assert_eq!(fs::read_to_string(&config)?, installed);

    let route = [&both[..], &["--route"][..]].concat();
    stdout(&call(&route)?)?;
    let routed = fs::read_to_string(&config)?;
    assert!(routed.contains("oxmcp-router"));
    assert!(routed.contains("--route"));
    assert!(!routed.contains(key));
    if client == "codex" {
        assert_eq!(state(file)?, initial);
    }
    assert!(
        !call(&[&apply[..], &["--route"][..]].concat())?
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(&config)?, routed);
    stdout(&call(&route)?)?;
    assert_eq!(fs::read_to_string(&config)?, routed);
    stdout(&call(&apply)?)?;
    assert_eq!(fs::read_to_string(&config)?, installed);

    let guide = state(file)?;
    for extra in [
        vec![
            "--adaptive",
            "--oxmcp",
            exe,
            "--read",
            "docs.v2/lookup",
            "--apply",
        ],
        vec![
            "--large-read",
            "docs.v2/fail",
            "--oxmcp",
            exe,
            "--read",
            "docs.v2/lookup",
            "--apply",
        ],
        vec!["--oxmcp", exe, "--apply"],
        vec![
            "--oxmcp",
            "bin/oxmcp",
            "--read",
            "docs.v2/lookup",
            "--apply",
        ],
        vec![
            "--oxmcp",
            "/nonexistent/oxmcp",
            "--read",
            "docs.v2/lookup",
            "--apply",
        ],
        vec!["--oxmcp", exe, "--read", "docs.v2/do_stuff", "--apply"],
    ] {
        assert!(!call(&extra)?.status.success(), "{extra:?}");
        assert_eq!(fs::read_to_string(&config)?, installed, "{extra:?}");
        assert_eq!(state(file)?, guide, "{extra:?}");
    }
    for args in [
        &[
            "--mount",
            root,
            "--oxmcp",
            exe,
            "--read",
            "docs.v2/lookup",
            "--apply",
        ][..],
        &[
            "--remove",
            "--persistent",
            "--read",
            "docs.v2/lookup",
            "--apply",
        ],
    ] {
        assert!(!run(args)?.status.success(), "{args:?}");
        assert_eq!(fs::read_to_string(&config)?, installed, "{args:?}");
    }

    let edited = if client == "claude" {
        installed.replace(exe, "/another/oxmcp")
    } else {
        let appended = format!("{installed}enabled = false\n");
        fs::write(&config, &appended)?;
        assert!(
            !run(&["--remove", "--persistent", "--apply"])?
                .status
                .success()
        );
        assert_eq!(fs::read_to_string(&config)?, appended);
        installed.replace("command = ", "command =  ")
    };
    fs::write(&config, &edited)?;
    assert!(!call(&apply)?.status.success());
    assert!(
        !run(&["--remove", "--persistent", "--apply"])?
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(&config)?, edited);
    fs::write(&config, &installed)?;

    let moved = project.join("config.real");
    fs::rename(&config, &moved)?;
    symlink(&moved, &config)?;
    assert!(!call(&apply)?.status.success());
    assert!(
        !run(&["--remove", "--persistent", "--apply"])?
            .status
            .success()
    );
    fs::remove_file(&config)?;
    fs::rename(&moved, &config)?;
    assert_eq!(state(file)?, guide);

    if client == "claude" {
        assert!(!run(&["--remove", "--apply"])?.status.success());
    } else {
        stdout(&run(&["--remove", "--apply"])?)?;
    }
    assert_eq!(fs::read_to_string(&config)?, installed);
    stdout(&run(&["--remove", "--persistent", "--apply"])?)?;
    assert_eq!(fs::read_to_string(&config)?, seed);

    fs::remove_file(&config)?;
    let parent = config.parent().context("configuration directory")?;
    stdout(&run_command(
        Command::new("/bin/chmod")
            .args(["+a", "everyone allow read,file_inherit"])
            .arg(parent),
    )?)?;
    let inherited = call(&apply)?;
    assert!(!inherited.status.success());
    assert!(String::from_utf8_lossy(&inherited.stderr).contains("ACL"));
    assert!(!config.try_exists()?);
    assert_eq!(state(file)?, initial);
    stdout(&run_command(
        Command::new("/bin/chmod").arg("-N").arg(parent),
    )?)?;
    stdout(&call(&apply)?)?;
    assert!(config.try_exists()?);
    stdout(&run(&["--remove", "--persistent", "--apply"])?)?;
    assert!(!config.try_exists()?);
    assert_eq!(state(file)?, initial);
    Ok(())
}

fn eventually(timeout: Duration, mut ready: impl FnMut() -> Result<bool>) -> Result<()> {
    let start = Instant::now();
    loop {
        if ready()? {
            return Ok(());
        }
        ensure!(start.elapsed() < timeout, "timed out after {timeout:?}");
        thread::sleep(Duration::from_millis(25));
    }
}

fn command_output(command: &mut Command, deadline: Duration) -> Result<Output> {
    let name = format!("{command:?}");
    let mut stdout = tempfile::tempfile_in("/tmp")?;
    let mut stderr = tempfile::tempfile_in("/tmp")?;
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()
        .with_context(|| format!("starting {name}"))?;
    let mut status = None;
    if let Err(error) = eventually(deadline, || {
        status = child.try_wait()?;
        Ok(status.is_some())
    }) {
        // SAFETY: the command was started as the leader of its own process group.
        unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
        return match eventually(Duration::from_secs(1), || Ok(child.try_wait()?.is_some())) {
            Ok(()) => Err(error).with_context(|| format!("waiting for {name}")),
            Err(reap) => bail!("waiting for {name}: {error}; reaping child: {reap}"),
        };
    }

    fn read_output(file: &mut File) -> Result<Vec<u8>> {
        file.seek(SeekFrom::Start(0))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
    Ok(Output {
        status: status.unwrap(),
        stdout: read_output(&mut stdout)?,
        stderr: read_output(&mut stderr)?,
    })
}

fn run_command(command: &mut Command) -> Result<Output> {
    command_output(command, COMMAND_TIMEOUT)
}

struct RunningMount {
    child: Child,
    root: PathBuf,
    log: PathBuf,
    exit_marker: PathBuf,
    runtime_base: PathBuf,
    created: bool,
}

impl RunningMount {
    fn start(adapter: &Path, work: &Path, existing: bool, case_variant: bool) -> Result<Self> {
        let parent = work.join("parent");
        fs::create_dir(&parent)?;
        let root = parent.join("Mount point");
        if existing {
            fs::create_dir(&root)?;
        }
        let alias = parent.join("mount point");
        let target = if case_variant && alias.is_dir() {
            &alias
        } else {
            &root
        };
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
        let log = work.join("mount.log");
        let exit_marker = work.join("exited");
        let runtime_base = work.join("runtime");
        fs::create_dir(&runtime_base)?;
        let mut command = Command::new(adapter);
        command
            .env("TMPDIR", &runtime_base)
            .args(["mount", "--cache-dir"])
            .arg(work.join("cache"));
        if work.ends_with("discovery") {
            // One server holds discovery open. The other needs the full shutdown grace period.
            command
                .arg(target)
                .args(["--server", "pending", "stdio://", "--command", "python3"])
                .arg(&fixture)
                .arg("--hold-discovery")
                .arg(work.join("pending"))
                .arg("--exit-marker")
                .arg(&exit_marker)
                .args(["--server", "ready", "stdio://", "--command", "python3"])
                .arg(&fixture)
                .args(["--stop-after-resources", "--request-log"])
                .arg(work.join("requests"));
        } else if work.ends_with("progressive") {
            // The second server starts only once the gate file exists.
            let hold = r#"until test -f "$1"; do sleep 0.05; done; shift; exec python3 "$@""#;
            command
                .arg("--progressive-start")
                .arg(target)
                .args(["--server", "fast", "stdio://", "--command", "python3"])
                .arg(&fixture)
                .args(["--fixture-name", "fast", "--exit-marker"])
                .arg(&exit_marker)
                .args(["--server", "slow", "stdio://", "--command"])
                .args(["sh", "-c", hold, "sh"])
                .arg(work.join("gate"))
                .arg(&fixture)
                .args(["--fixture-name", "slow", "--exit-marker"])
                .arg(&exit_marker);
        } else {
            let target_args = if work.ends_with("clients") {
                vec![
                    target.as_os_str(),
                    "--server".as_ref(),
                    "docs.v2".as_ref(),
                    "stdio://".as_ref(),
                    "--read-only-tools".as_ref(),
                    "--command".as_ref(),
                ]
            } else {
                vec!["stdio://".as_ref(), target.as_os_str(), "--".as_ref()]
            };
            command
                .args(target_args)
                .arg("python3")
                .arg(&fixture)
                .args(["--wide-directory", "--session-options", "--exit-marker"])
                .arg(&exit_marker);
            if work.ends_with("clients") {
                command.arg("--route-options");
            }
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&log)?)
            .spawn()?;
        let mut mount = Self {
            child,
            root,
            log,
            exit_marker,
            runtime_base,
            created: !existing,
        };
        eventually(Duration::from_secs(30), || {
            if let Some(status) = mount.child.try_wait()? {
                bail!("mount exited with {status}: {}", mount.diagnostic());
            }
            if work.ends_with("discovery") {
                return Ok(work.join("pending").exists()
                    && fs::read_to_string(work.join("requests"))
                        .is_ok_and(|log| log.lines().any(|line| line == "resources/list")));
            }
            Ok(mount.diagnostic().contains(" (PID "))
        })
        .with_context(|| mount.diagnostic())?;
        let runtime = mount.runtime_dirs()?;
        ensure!(
            runtime.len() == 1,
            "expected one runtime directory: {runtime:?}"
        );
        ensure!(
            runtime[0].join("nfs.sock").exists() && runtime[0].join("control.sock").exists(),
            "missing mount sockets"
        );
        assert_eq!(
            fs::metadata(&runtime[0])?.permissions().mode() & 0o777,
            0o700
        );
        for socket in ["nfs.sock", "control.sock"] {
            assert_eq!(
                fs::metadata(runtime[0].join(socket))?.permissions().mode() & 0o777,
                0o600
            );
        }
        Ok(mount)
    }

    fn diagnostic(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn run(&self, path: &str, args: &[&str]) -> Result<Output> {
        run_command(Command::new(self.root.join(path)).args(args))
    }

    fn runtime_dirs(&self) -> Result<Vec<PathBuf>> {
        let prefix = format!("oxmcp-{}.", self.child.id());
        Ok(fs::read_dir(&self.runtime_base)?
            .filter_map(|entry| {
                entry
                    .ok()
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            })
            .map(|entry| entry.path())
            .collect())
    }

    fn wait_success(&mut self) -> Result<()> {
        eventually(Duration::from_secs(15), || {
            let Some(status) = self.child.try_wait()? else {
                return Ok(false);
            };
            ensure!(
                status.success(),
                "daemon exited with {status}: {}",
                self.diagnostic()
            );
            Ok(true)
        })
        .with_context(|| self.diagnostic())
    }

    fn wait_clean(&mut self) -> Result<()> {
        self.wait_success()?;
        ensure!(!is_mounted(&self.root)?, "NFS mount remains");
        ensure!(self.runtime_dirs()?.is_empty(), "socket directory remains");
        ensure!(self.exit_marker.is_file(), "fixture did not shut down");
        let processes = run_command(Command::new("/bin/ps").args(["-ax", "-o", "command="]))?;
        ensure!(
            !stdout(&processes)?.contains(self.exit_marker.to_str().unwrap()),
            "fixture process remains"
        );
        if self.created {
            ensure!(!self.root.exists(), "created mountpoint remains");
        } else {
            ensure!(
                self.root.read_dir()?.next().is_none(),
                "original mountpoint changed"
            );
        }
        Ok(())
    }
}

impl Drop for RunningMount {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|status| status.is_some())
            && is_mounted(&self.root).is_ok_and(|mounted| !mounted)
            && self.runtime_dirs().is_ok_and(|dirs| dirs.is_empty())
        {
            return;
        }
        if self.child.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = run_command(
                Command::new("/bin/kill")
                    .arg("-TERM")
                    .arg(self.child.id().to_string()),
            );
            if eventually(Duration::from_secs(3), || {
                Ok(self.child.try_wait()?.is_some())
            })
            .is_err()
            {
                let _ = self.child.kill();
                let _ = eventually(Duration::from_secs(3), || {
                    Ok(self.child.try_wait()?.is_some())
                });
            }
        }
        let _ = force_detach(&self.root);
        if let Ok(dirs) = self.runtime_dirs() {
            for dir in dirs {
                let _ = fs::remove_file(dir.join("nfs.sock"));
                let _ = fs::remove_file(dir.join("control.sock"));
                let _ = fs::remove_dir(dir);
            }
        }
        if self.created && is_mounted(&self.root).is_ok_and(|mounted| !mounted) {
            let _ = fs::remove_dir(&self.root);
        }
    }
}

fn is_mounted(path: &Path) -> Result<bool> {
    let table = run_command(&mut Command::new("/sbin/mount"))?;
    let target = format!(" on {} (", path.display());
    Ok(stdout(&table)?.lines().any(|entry| entry.contains(&target)))
}

fn force_detach(path: &Path) -> Result<()> {
    for _ in 0..2 {
        if !is_mounted(path)? {
            return Ok(());
        }
        let mut child = Command::new("/sbin/umount")
            .arg("-f")
            .arg(path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        if eventually(Duration::from_secs(4), || Ok(child.try_wait()?.is_some())).is_err() {
            let _ = child.kill();
            let _ = eventually(Duration::from_secs(1), || Ok(child.try_wait()?.is_some()));
        }
    }
    // Darwin may still detach a dead soft mount after the helper has returned.
    eventually(Duration::from_secs(25), || Ok(!is_mounted(path)?))
}

struct DetachedOwner(u32);

impl Drop for DetachedOwner {
    fn drop(&mut self) {
        let _ = run_command(Command::new(ADAPTER).args(["unmount", &self.0.to_string()]));
    }
}

fn check_detached_owner(work: &Path) -> Result<()> {
    let dir = work.join("owner");
    fs::create_dir(&dir)?;
    let runtime_base = dir.join("runtime");
    fs::create_dir(&runtime_base)?;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
    let requests = dir.join("requests");
    let exit_marker = dir.join("exited");
    let launch = |root: &Path, read_only: bool| {
        let mut command = Command::new(ADAPTER);
        command
            .env("TMPDIR", &runtime_base)
            .args(["owner", "--cache-dir"])
            .arg(dir.join("cache"))
            .arg(root)
            .args(["--server", "fixture", "stdio://"]);
        if read_only {
            command.arg("--read-only-tools");
        }
        command
            .args(["--command", "python3"])
            .arg(&fixture)
            .args(["--tools-only", "--request-log"])
            .arg(&requests)
            .arg("--exit-marker")
            .arg(&exit_marker);
        command
    };

    let unprotected = dir.join("Unprotected");
    let rejected = run_command(&mut launch(&unprotected, false))?;
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    assert!(!unprotected.exists() && !is_mounted(&unprotected)?);
    assert!(!requests.exists());
    assert!(fs::read_dir(&runtime_base)?.next().is_none());

    let root = dir.join("Shared mount");
    let started = run_command(&mut launch(&root, true))?;
    let text = stdout(&started)?;
    let pid: u32 = text
        .strip_suffix('\n')
        .context("owner stdout has no trailing newline")?
        .parse()
        .with_context(|| format!("owner stdout is not a decimal PID: {text:?}"))?;
    let owner = DetachedOwner(pid);
    ensure!(is_mounted(&root)?, "owner returned before mounting");
    assert_eq!(fs::read_dir(&runtime_base)?.count(), 1);
    ensure!(root.join("fixture/tools/lookup").is_file());
    assert!(!root.join("fixture/tools/do_stuff").exists());
    let lookup = |value: u32| -> Result<Value> {
        let output = run_command(
            Command::new(root.join("fixture/tools/lookup"))
                .current_dir(&dir)
                .arg(format!(r#"{{"foo":{value}}}"#)),
        )?;
        Ok(serde_json::from_str(stdout(&output)?)?)
    };
    assert_eq!(lookup(1)?, json!({"foo": 1}));
    assert_eq!(lookup(2)?, json!({"foo": 2}));

    let second = run_command(&mut launch(&root, true))?;
    assert!(!second.status.success());
    assert!(second.stdout.is_empty());
    assert!(is_mounted(&root)?);
    assert_eq!(lookup(3)?, json!({"foo": 3}));
    let methods = fs::read_to_string(&requests)?;
    let count = |method: &str| methods.lines().filter(|line| *line == method).count();
    assert_eq!(
        count("server/discover") + count("initialize"),
        1,
        "one backend serves every caller: {methods}"
    );
    assert_eq!(count("tools/call"), 3);

    drop(owner);
    eventually(Duration::from_secs(15), || {
        Ok(!root.exists() && fs::read_dir(&runtime_base)?.next().is_none())
    })?;
    ensure!(!is_mounted(&root)?, "NFS mount remains");
    ensure!(exit_marker.is_file(), "fixture did not shut down");

    let lost = dir.join("no PID output");
    let failed = launch(&lost, true)
        .stdout(File::open("/dev/null")?)
        .output()?;
    assert!(!failed.status.success());
    eventually(Duration::from_secs(15), || {
        Ok(!lost.exists() && fs::read_dir(&runtime_base)?.next().is_none())
    })?;
    Ok(())
}

#[test]
fn route_validates_selections_and_paths_before_opening_tools() -> Result<()> {
    for (args, message) in [
        (&["--select", "lookup"][..], "--select MEMBER POINTER"),
        (&["--select", "lookup", "/~2", "/lookup"], "JSON pointer"),
        (
            &["--select", "absent", "/foo", "/lookup"],
            "unknown --select",
        ),
        (
            &[
                "--select", "lookup", "/a", "--select", "lookup", "/b", "/lookup",
            ],
            "duplicate --select",
        ),
        (
            &["--select", "lookup", "/key with spaces", "lookup"],
            "TOOL_PATH must be absolute",
        ),
        (
            &["--select", "lookup", "/a", "/lookup", "/bad name"],
            "NAME must be",
        ),
    ] {
        let output = run_command(Command::new(ADAPTER).args(["serve", "--route"]).args(args))?;
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{args:?}: {stderr}");
    }
    Ok(())
}

#[test]
fn hung_command_reports_its_name() {
    let error = command_output(
        Command::new("/bin/sleep").arg("60"),
        Duration::from_millis(50),
    )
    .unwrap_err();
    assert!(error.to_string().contains("/bin/sleep"));
    assert!(format!("{error:#}").contains("timed out"));
}

#[test]
fn hung_pipeline_kills_both_children() -> Result<()> {
    let temp = tempfile::tempdir_in("/tmp")?;
    let error = command_output(
        Command::new("/bin/sh").current_dir(temp.path()).args([
            "-ec",
            r#"/bin/sh -c 'echo $$ > left; exec /bin/sleep 10' |
               /bin/sh -c 'echo $$ > right; exec /bin/sleep 10'"#,
        ]),
        Duration::from_secs(2),
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("timed out"));
    for side in ["left", "right"] {
        let pid: libc::pid_t = fs::read_to_string(temp.path().join(side))?.trim().parse()?;
        eventually(Duration::from_secs(3), || {
            // SAFETY: signal zero checks for the recorded child without signaling it.
            Ok(unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
        })
        .with_context(|| format!("{side} pipeline child {pid} remains"))?;
    }
    Ok(())
}

#[test]
#[ignore = "requires live NFS mounting on macOS and python3"]
fn mounted_filesystem_and_shutdown() -> Result<()> {
    build_helper()?;
    let wrong_pid =
        run_command(Command::new(ADAPTER).args(["unmount", &std::process::id().to_string()]))?;
    assert!(!wrong_pid.status.success());
    for flag in ["--help", "-h"] {
        let help = run_command(Command::new(ADAPTER).args(["mount", flag]))?;
        assert!(stdout(&help)?.contains("--command PROGRAM"));
    }
    let temp = tempfile::tempdir_in("/tmp")?;
    let work = temp.path().canonicalize()?;
    // The direct shebang needs a short helper path without spaces.
    let adapter = work.join("oxmcp");
    fs::copy(ADAPTER, &adapter)?;
    fs::copy(
        Path::new(ADAPTER).with_file_name("oxmcp-tool"),
        work.join("oxmcp-tool"),
    )?;
    let link = work.join("link");
    let target = work.join("directory");
    fs::create_dir(&target)?;
    symlink(&target, &link)?;
    let rejected = run_command(
        Command::new(ADAPTER)
            .args(["mount", "stdio://"])
            .arg(&link)
            .args(["--", "/usr/bin/false"]),
    )?;
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("opening mountpoint directory"));
    assert!(!is_mounted(&target)?);
    fs::write(target.join("keep"), "existing data")?;
    let rejected = run_command(
        Command::new(ADAPTER)
            .args(["mount", "stdio://"])
            .arg(&target)
            .args(["--", "/usr/bin/false"]),
    )?;
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("is not empty"));
    assert_eq!(fs::read_to_string(target.join("keep"))?, "existing data");
    assert!(!is_mounted(&target)?);

    let restricted = work.join("restricted");
    let rejected = run_command(
        Command::new("/bin/sh")
            .args([
                "-ec",
                r#"umask 0777; exec "$@""#,
                "sh",
                ADAPTER,
                "mount",
                "stdio://",
            ])
            .arg(&restricted)
            .args(["--", "/usr/bin/false"]),
    )?;
    if restricted.exists() {
        fs::remove_dir(&restricted)?;
    }
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("opening mountpoint directory"));

    let replacement = work.join("replace-before-mount");
    fs::create_dir(&replacement)?;
    struct DetachOnDrop<'a>(&'a Path);
    impl Drop for DetachOnDrop<'_> {
        fn drop(&mut self) {
            let _ = force_detach(self.0);
        }
    }
    let _detach = DetachOnDrop(&replacement);
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
    let rejected = run_command(
        Command::new(ADAPTER)
            .args(["mount", "--cache-dir"])
            .arg(work.join("replace-cache"))
            .arg("stdio://")
            .arg(&replacement)
            .args([
                "--",
                "/bin/sh",
                "-ec",
                r#"rmdir "$1"; mkdir "$1"; echo keep > "$1/keep"; shift; exec python3 "$@""#,
                "sh",
            ])
            .arg(&replacement)
            .arg(fixture),
    )?;
    assert!(!rejected.status.success());
    assert!(!is_mounted(&replacement)?);
    assert_eq!(fs::read_to_string(replacement.join("keep"))?, "keep\n");

    for (test, existing) in [
        ("discovery", false),
        ("clients", false),
        ("pid", false),
        ("interrupt", false),
        ("external", true),
        ("hang", false),
        ("no-search", true),
        ("rename", true),
        ("rename-created", false),
        ("rename-held", true),
        ("case", true),
        ("warm", false),
        ("progressive", false),
    ] {
        let dir = work.join(test);
        fs::create_dir(&dir)?;
        let mut mount = RunningMount::start(&adapter, &dir, existing, test == "case")?;
        match test {
            "discovery" => {
                assert!(!is_mounted(&mount.root)?);
                stdout(&run_command(
                    Command::new(ADAPTER)
                        .env("TMPDIR", &mount.runtime_base)
                        .args(["unmount", &mount.child.id().to_string()]),
                )?)?;
                mount.wait_success()?;
                assert!(!is_mounted(&mount.root)? && mount.runtime_dirs()?.is_empty());
                continue;
            }
            "clients" => {
                check_client_instructions(&dir, &mount.root)?;
                stdout(&run_command(Command::new("/sbin/umount").arg(&mount.root))?)?;
            }
            "pid" => {
                let listing = run_command(Command::new("/bin/ls").args(["-1"]).arg(&mount.root))?;
                assert_eq!(
                    stdout(&listing)?.lines().collect::<Vec<_>>(),
                    ["resources", "search", "skills", "status", "tools"]
                );
                let wide = run_command(
                    Command::new("/bin/ls")
                        .arg("-1")
                        .arg(mount.root.join("resources/foo/wide")),
                )?;
                let wide = stdout(&wide)?.lines().collect::<Vec<_>>();
                assert_eq!(wide.len(), 520);
                assert!(wide[0].starts_with("entry_0000_") && wide[519].starts_with("entry_0519_"));
                assert_eq!(
                    fs::read_dir(mount.root.join("resources/foo/wide"))?
                        .collect::<std::io::Result<Vec<_>>>()?
                        .len(),
                    520
                );
                let resource = mount.root.join("resources/foo/a/b/c");
                assert_eq!(fs::read_to_string(resource)?, "foo://a/b/c\n");
                assert!(File::create(mount.root.join("new")).is_err());
                let flags = mount.run(
                    "tools/do_stuff",
                    &["--value", "shell 'words'", "--foo=7", "--enabled"],
                )?;
                assert_eq!(
                    serde_json::from_str::<Value>(stdout(&flags)?)?,
                    json!({"value":"shell 'words'","foo":7,"enabled":true})
                );
                for path in ["tools/explicit_session", "tools/extra_session"] {
                    let reply = mount.run(path, &["--session"])?;
                    assert_eq!(
                        serde_json::from_str::<Value>(stdout(&reply)?)?,
                        json!({"session":true})
                    );
                }
                let missing = mount.run("tools/string_session", &["--session"])?;
                assert_eq!(missing.status.code(), Some(2));
                assert!(missing.stdout.is_empty());
                let session = run_command(
                    Command::new("/bin/sh")
                        .args([
                            "-c",
                            r#"exec "$1" --session <<'END'
{"foo":7}
[]
{"foo":19}
END"#,
                            "session",
                        ])
                        .arg(mount.root.join("tools/do_stuff")),
                )?;
                let replies = stdout(&session)?
                    .lines()
                    .map(serde_json::from_str::<Value>)
                    .collect::<serde_json::Result<Vec<_>>>()?;
                assert_eq!(replies.len(), 3);
                assert_eq!(replies[0], json!({"ok":true,"result":{"foo":7}}));
                assert_eq!(replies[1]["ok"], false);
                assert!(
                    replies[1]["error"]
                        .as_str()
                        .is_some_and(|message| message.starts_with("expected a JSON object"))
                );
                assert_eq!(replies[2], json!({"ok":true,"result":{"foo":19}}));
                let alias = dir.join("tool-alias");
                symlink(mount.root.join("tools/do_stuff"), &alias)?;
                // A full pipe blocks the next atomic write until the helper
                // reads stdin. Remove the alias before sending EOF.
                let pinned = run_command(
                    Command::new("python3")
                        .args([
                            "-I",
                            "-c",
                            r#"import os, subprocess, sys
helper, alias = sys.argv[1:]
reader, writer = os.pipe()
chunk = os.fpathconf(writer, "PC_PIPE_BUF")
os.set_blocking(writer, False)
try:
    while os.write(writer, b" " * chunk):
        pass
except BlockingIOError:
    os.set_blocking(writer, True)
child = subprocess.Popen([helper, "script", alias, "-"], stdin=reader)
os.close(reader)
os.write(writer, b'{"foo":17}'.ljust(chunk))
os.unlink(alias)
os.close(writer)
sys.exit(child.wait(timeout=10))"#,
                        ])
                        .arg(work.join("oxmcp-tool"))
                        .arg(&alias),
                )?;
                assert!(!alias.is_symlink());
                assert!(pinned.status.success(), "{pinned:?}");
                assert_eq!(
                    serde_json::from_str::<Value>(stdout(&pinned)?)?,
                    json!({"foo":17})
                );
                let args = mount.run("tools/do_stuff", &[r#"{"foo":17}"#])?;
                assert_eq!(
                    serde_json::from_str::<Value>(stdout(&args)?)?,
                    json!({"foo":17})
                );
                let value = "lookup input ".repeat(100);
                let chunked = mount.run("tools/do_stuff", &["--value", &value])?;
                assert_eq!(
                    serde_json::from_str::<Value>(stdout(&chunked)?)?,
                    json!({"value": value})
                );
                assert!(stdout(&mount.run("tools/do_stuff", &["--help"])?)?.contains("SYNOPSIS"));
                assert_eq!(
                    mount.run("tools/do_stuff", &["--help=bad"])?.status.code(),
                    Some(2)
                );
                assert_eq!(
                    stdout(&mount.run("search", &["--tools", "do_stuff"])?)?,
                    "tools/do_stuff\tReturn the arguments\n"
                );
                let refused = run_command(
                    Command::new(ADAPTER)
                        .args(["serve", "--route"])
                        .arg(mount.root.join("tools/lookup")),
                )?;
                assert!(!refused.status.success());
                assert!(
                    String::from_utf8_lossy(&refused.stderr).contains("not declared read-only")
                );
                let failed = mount.run("tools/fail", &["{}"])?;
                assert_eq!(failed.status.code(), Some(1));
                assert!(failed.stdout.is_empty());
                assert_eq!(
                    serde_json::from_slice::<Value>(&failed.stderr)?["isError"],
                    true
                );
                let pipeline = run_command(
                    Command::new("/bin/sh")
                        .current_dir(&mount.root)
                        .args(["-ec", r#"./tools/do_stuff '{"foo":19}' | cat"#]),
                )?;
                assert_eq!(
                    serde_json::from_str::<Value>(stdout(&pipeline)?)?,
                    json!({"foo": 19})
                );
                let held = File::open(&mount.root)?;
                // A LaunchAgent that opens its own NFS volume can block on a privacy prompt.
                // Our open directory is a positive control for the volume lookup.
                let files = run_command(
                    Command::new("/usr/sbin/lsof")
                        .args(["-nP", "-Fp", "+f", "--"])
                        .arg(&mount.root),
                )?;
                let pids = stdout(&files)?;
                assert!(
                    pids.lines()
                        .any(|line| line == format!("p{}", std::process::id()))
                );
                assert!(
                    !pids
                        .lines()
                        .any(|line| line == format!("p{}", mount.child.id())),
                    "the owner opened its own network volume before shutdown"
                );
                let mut first = UnixStream::connect(mount.runtime_dirs()?[0].join("control.sock"))?;
                first.set_read_timeout(Some(COMMAND_TIMEOUT))?;
                first.write_all(b"S")?;
                let mut reply = [0];
                first.read_exact(&mut reply)?;
                assert_eq!(reply, *b"K");
                let late = mount.run("tools/do_stuff", &[r#"{"foo":37}"#])?;
                assert!(
                    !late.status.success() && late.stdout.is_empty(),
                    "tool ran after stop acknowledgement: {late:?}"
                );
                assert!(
                    is_mounted(&mount.root)?,
                    "owner did not wait for the caller"
                );
                stdout(&run_command(
                    Command::new(ADAPTER)
                        .env_remove("TMPDIR")
                        .args(["unmount", &mount.child.id().to_string()]),
                )?)?;
                assert!(
                    !is_mounted(&mount.root)?,
                    "unmount returned with a live volume"
                );
                drop(first);
                mount.wait_clean()?;
                drop(held);
                continue;
            }
            "interrupt" => {
                // Holding an FD makes ordinary unmount fail and exercises MNT_FORCE.
                let held = File::open(mount.root.join("search"))?;
                stdout(&run_command(
                    Command::new("/bin/kill").args(["-INT", &mount.child.id().to_string()]),
                )?)?;
                mount.wait_clean()?;
                drop(held);
                continue;
            }
            "no-search" => {
                let parent = mount.root.parent().unwrap().to_owned();
                let permissions = fs::metadata(&parent)?.permissions();
                fs::set_permissions(
                    &parent,
                    fs::Permissions::from_mode(permissions.mode() & !0o111),
                )?;
                let stopped = (|| {
                    stdout(&run_command(
                        Command::new("/bin/kill").args(["-TERM", &mount.child.id().to_string()]),
                    )?)?;
                    mount.wait_success()?;
                    ensure!(!is_mounted(&mount.root)?, "NFS mount remains");
                    Ok::<_, anyhow::Error>(())
                })();
                fs::set_permissions(parent, permissions)?;
                stopped?;
            }
            "rename" | "rename-created" | "rename-held" => {
                let held = (test == "rename-held")
                    .then(|| File::open(&mount.root))
                    .transpose()?;
                let old_root = mount.root.clone();
                let old_parent = old_root.parent().unwrap();
                let parent = dir.join("renamed");
                fs::rename(old_parent, &parent)?;
                mount.root = parent.join(mount.root.file_name().unwrap());
                assert!(is_mounted(&mount.root)?);
                fs::create_dir(old_parent)?;
                fs::create_dir(&old_root)?;
                stdout(&run_command(
                    Command::new("/bin/kill").args(["-INT", &mount.child.id().to_string()]),
                )?)?;
                mount.wait_clean()?;
                assert!(old_root.is_dir(), "replacement mountpoint was removed");
                drop(held);
                continue;
            }
            "hang" => {
                let pid = mount.child.id();
                let root = mount.root.clone();
                let runtime = mount.runtime_dirs()?.pop().unwrap();
                let fixture = mount.exit_marker.clone();
                stdout(&run_command(
                    Command::new("/bin/kill").args(["-STOP", &pid.to_string()]),
                )?)?;
                drop(mount);
                assert!(!is_mounted(&root)?);
                assert!(!runtime.exists());
                assert!(!root.exists());
                eventually(Duration::from_secs(5), || Ok(fixture.is_file()))?;
                let ps = run_command(Command::new("/bin/ps").args(["-p", &pid.to_string()]))?;
                assert!(!ps.status.success(), "daemon process remains");
                continue;
            }
            "warm" => {
                let adapter_path = adapter.to_str().context("non-UTF-8 test adapter path")?;
                let running = |marker: &Path| -> Result<bool> {
                    let ps = run_command(Command::new("/bin/ps").args(["-ax", "-o", "command="]))?;
                    // The mount daemon's own command line carries the marker too.
                    Ok(stdout(&ps)?.lines().any(|line| {
                        line.contains(marker.to_str().unwrap()) && !line.contains(adapter_path)
                    }))
                };
                // The first mount is cold: it starts the server and records its catalog.
                ensure!(
                    running(&mount.exit_marker)?,
                    "a cold mount starts its server"
                );
                stdout(&run_command(Command::new("/sbin/umount").arg(&mount.root))?)?;
                mount.wait_clean()?;
                for _ in 0..2 {
                    fs::remove_dir_all(dir.join("parent"))?;
                    fs::remove_dir_all(dir.join("runtime"))?;
                    fs::remove_file(dir.join("exited"))?;
                    let mut warm = RunningMount::start(&adapter, &dir, false, false)?;
                    let status = fs::read_to_string(warm.root.join("status"))?;
                    ensure!(status.starts_with("-\tcold\t"), "{status:?}");
                    ensure!(warm.root.join("tools/do_stuff").is_file());
                    ensure!(
                        !running(&warm.exit_marker)?,
                        "a warm mount starts no server"
                    );
                    let called = warm.run("tools/do_stuff", &[r#"{"foo":2}"#])?;
                    assert_eq!(
                        serde_json::from_str::<Value>(stdout(&called)?)?,
                        json!({"foo": 2})
                    );
                    ensure!(
                        running(&warm.exit_marker)?,
                        "the first call starts the server"
                    );
                    stdout(&run_command(Command::new("/sbin/umount").arg(&warm.root))?)?;
                    warm.wait_clean()?;
                }
                continue;
            }
            "progressive" => {
                struct Release(PathBuf);
                impl Drop for Release {
                    fn drop(&mut self) {
                        // Best effort: lets the gated server exit when an assertion failed first.
                        let _ = fs::write(&self.0, "");
                    }
                }
                let gate = dir.join("gate");
                let _release = Release(gate.clone());
                let tool = |server: &str| mount.root.join(server).join("tools/do_stuff");
                let call = |server: &str| -> Result<Value> {
                    let output = mount.run(&format!("{server}/tools/do_stuff"), &["{}"])?;
                    Ok(serde_json::from_str(stdout(&output)?)?)
                };
                eventually(Duration::from_secs(30), || Ok(tool("fast").is_file()))
                    .with_context(|| mount.diagnostic())?;
                let visibility = || {
                    format!(
                        "slow server after release: {:?}, mount log: {}",
                        fs::read_to_string(mount.root.join("status")).map_err(|e| e.kind()),
                        mount.diagnostic()
                    )
                };
                assert!(!gate.exists());
                assert_eq!(call("fast")?, json!({"fixture": "fast:do_stuff"}));
                // Prime negative lookups under the held backend so release must invalidate them.
                for missing in ["slow/tools", "slow/tools/do_stuff"] {
                    assert_eq!(
                        fs::symlink_metadata(mount.root.join(missing))
                            .map_err(|error| error.kind())
                            .err(),
                        Some(std::io::ErrorKind::NotFound),
                        "{missing} listed before release: {}",
                        visibility()
                    );
                }
                fs::write(&gate, "")?;
                assert_eq!(call("fast")?, json!({"fixture": "fast:do_stuff"}));
                eventually(Duration::from_secs(30), || Ok(tool("slow").is_file()))
                    .with_context(visibility)?;
                assert_eq!(
                    call("slow")?,
                    json!({"fixture": "slow:do_stuff"}),
                    "{}",
                    visibility()
                );
                stdout(&run_command(Command::new("/sbin/umount").arg(&mount.root))?)?;
            }
            _ => {
                stdout(&run_command(Command::new("/sbin/umount").arg(&mount.root))?)?;
            }
        }
        mount.wait_clean()?;
    }
    check_detached_owner(&work)
}

#[test]
fn shared_sessions_keep_replies_separate_and_apply_policy() -> Result<()> {
    use std::io::Write;

    struct Process(Child);
    impl Drop for Process {
        fn drop(&mut self) {
            // Best effort when a failed assertion interrupts normal shutdown.
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let dir = tempfile::tempdir_in("/tmp")?;
    let root = dir.path();
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let socket = root.join("group.sock");
    let policy = root.join("policy");
    let calls = root.join("calls");
    let log = root.join("service.log");
    fs::write(
        &policy,
        r#"#!/usr/bin/env python3
import json, os, sys
call = json.load(sys.stdin)
if call.get("uid") != os.geteuid() or call["arguments"].get("foo") == 99:
    print("blocked by fixture")
    sys.exit(1)
"#,
    )?;
    fs::set_permissions(&policy, fs::Permissions::from_mode(0o700))?;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/mcp_server.py");
    let mut cmd = Command::new(ADAPTER);
    cmd.args([
        "shared",
        "bundle",
        "--select",
        "lookup",
        "/foo",
        "fixture/lookup",
        "fixture/fail",
        "--",
        "--cache-dir",
    ])
    .arg(root.join("cache"))
    .arg("--policy-command")
    .arg(&policy)
    .arg(&socket)
    .args([
        "--server",
        "fixture",
        "stdio://",
        "--read-only-tools",
        "--command",
        "python3",
    ])
    .arg(fixture)
    .args(["--tools-only", "--call-log"])
    .arg(&calls)
    .arg("--writable-lookup")
    .arg(root.join("writable"));
    fs::write(&socket, "keep")?;
    assert!(!run_command(&mut cmd)?.status.success());
    assert_eq!(fs::read_to_string(&socket)?, "keep");
    fs::remove_file(&socket)?;
    fs::set_permissions(root, fs::Permissions::from_mode(0o755))?;
    assert!(!run_command(&mut cmd)?.status.success());
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    let mut service = Process(
        cmd.stdin(Stdio::null())
            .stderr(File::create(&log)?)
            .spawn()?,
    );
    eventually(COMMAND_TIMEOUT, || {
        ensure!(
            service.0.try_wait()?.is_none(),
            "{}",
            fs::read_to_string(&log)?
        );
        Ok(fs::read_to_string(&log)?.contains("Listening on"))
    })?;
    assert_eq!(socket.metadata()?.permissions().mode() & 0o777, 0o600);
    let client = |path: &Path| -> Result<Process> {
        Ok(Process(
            Command::new(ADAPTER)
                .arg("connect")
                .arg(&socket)
                .stdin(Stdio::piped())
                .stdout(File::create(path)?)
                .spawn()?,
        ))
    };
    let send = |p: &mut Process, args: Value| -> Result<()> {
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"bundle","arguments":args}});
        writeln!(p.0.stdin.as_mut().context("missing stdin")?, "{req}")?;
        Ok(())
    };
    let reply = |path: &Path, index: usize| -> Result<Value> {
        eventually(COMMAND_TIMEOUT, || {
            Ok(fs::read(path)?.iter().filter(|&&b| b == b'\n').count() > index)
        })?;
        let lines = fs::read_to_string(path)?;
        let result: Value =
            serde_json::from_str(lines.lines().nth(index).context("missing reply")?)?;
        assert_eq!(result["id"], 1);
        Ok(result["result"].clone())
    };
    let members = |result: Value| -> Result<Value> {
        Ok(serde_json::from_str(
            result["content"][0]["text"]
                .as_str()
                .context("missing text")?,
        )?)
    };
    let (a, b) = (root.join("a"), root.join("b"));
    let (mut first, mut second) = (client(&a)?, client(&b)?);
    send(&mut first, json!({"lookup":{"foo":1}}))?;
    send(&mut second, json!({"lookup":{"foo":2}}))?;
    assert_eq!(members(reply(&a, 0)?)?["lookup"]["text"], "1");
    assert_eq!(members(reply(&b, 0)?)?["lookup"]["text"], "2");
    drop(first.0.stdin.take());
    eventually(COMMAND_TIMEOUT, || Ok(first.0.try_wait()?.is_some()))?;
    assert!(first.0.wait()?.success());
    send(&mut second, json!({"lookup":{"foo":99}}))?;
    let denied = members(reply(&b, 1)?)?;
    assert_eq!(denied["lookup"]["isError"], true);
    assert!(
        denied["lookup"]["text"]
            .as_str()
            .context("missing policy error")?
            .contains("blocked by fixture")
    );
    send(&mut second, json!({"unknown":{}, "lookup":{"foo":3}}))?;
    assert_eq!(reply(&b, 2)?["isError"], true);
    send(&mut second, json!({"lookup":{"foo":4}}))?;
    assert_eq!(members(reply(&b, 3)?)?["lookup"]["text"], "4");
    assert_eq!(fs::read_to_string(&calls)?, "lookup\nlookup\nlookup\n");
    // SAFETY: the service is our unreaped child.
    ensure!(unsafe { libc::kill(service.0.id() as i32, libc::SIGTERM) } == 0);
    eventually(COMMAND_TIMEOUT, || Ok(service.0.try_wait()?.is_some()))?;
    assert!(service.0.wait()?.success());
    assert!(!socket.exists());
    eventually(COMMAND_TIMEOUT, || Ok(second.0.try_wait()?.is_some()))?;

    // Start with the saved read-only definition. The new backend no longer offers it.
    fs::write(root.join("writable"), "")?;
    let mut restarted = Process(cmd.stderr(File::create(&log)?).spawn()?);
    eventually(COMMAND_TIMEOUT, || {
        ensure!(
            restarted.0.try_wait()?.is_none(),
            "{}",
            fs::read_to_string(&log)?
        );
        Ok(fs::read_to_string(&log)?.contains("Listening on"))
    })?;
    let mut third = client(&a)?;
    send(&mut third, json!({"lookup":{"foo":5}}))?;
    let changed = members(reply(&a, 0)?)?;
    assert_eq!(changed["lookup"]["isError"], true);
    assert!(
        changed["lookup"]["text"]
            .as_str()
            .context("missing catalog error")?
            .contains("definition changed")
    );
    assert_eq!(fs::read_to_string(&calls)?, "lookup\nlookup\nlookup\n");
    // SAFETY: this is the second, unreaped service child.
    ensure!(unsafe { libc::kill(restarted.0.id() as i32, libc::SIGTERM) } == 0);
    eventually(COMMAND_TIMEOUT, || Ok(restarted.0.try_wait()?.is_some()))?;
    assert!(restarted.0.wait()?.success());
    Ok(())
}
