<!-- Modified in OxMCP. -->
<h1 align="center">OxMCP</h1>
<p align="center"><b>MCP servers as a folder</b><br>Every tool is a shell command and every resource is a file. The agent loads only what it reads.</p>

<p align="center">
  <a href="https://github.com/anatolykoptev/oxmcp/releases"><img src="https://img.shields.io/github/v/release/anatolykoptev/oxmcp" alt="Release"></a>
  <img src="https://img.shields.io/badge/license-Apache%202.0-blue" alt="License">
  <img src="https://img.shields.io/badge/platform-macOS%20%C2%B7%20Linux%20%C2%B7%20Windows-lightgrey" alt="Platforms">
</p>

<p align="center">
  <a href="#try-it">Demo</a> ·
  <a href="#why-files-not-schemas">Why files</a> ·
  <a href="#install">Install</a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#security-model">Security</a> ·
  <a href="#roadmap">Roadmap</a> ·
  <a href="https://github.com/anatolykoptev/oxmcp/blob/main/docs/INDEX.md">Docs</a>
</p>

---

## Try it

The demo needs `jq`.

```sh
brew install anatolykoptev/ox/oxmcp

mkdir -p ~/mcp
oxmcp mount https://developers.openai.com/mcp ~/mcp &
until [ -e ~/mcp/search ]; do kill -0 $! || break; sleep 0.1; done

ls ~/mcp/tools
~/mcp/tools/search_openai_docs --query 'Responses API streaming' --limit=3 | jq -r '.hits[].url'
~/mcp/tools/fetch_openai_doc --url https://developers.openai.com/api/docs/guides/streaming-responses | head -3

oxmcp unmount $!
```

```text
fetch_openai_doc
get_openapi_spec
list_api_endpoints
list_openai_docs
search_openai_docs
https://developers.openai.com/api/docs/guides/streaming-responses
https://developers.openai.com/api/docs/guides/migrate-to-responses#7-update-streaming-consumers
https://developers.openai.com/cookbook/articles/per_run_spending_controller_responses_api#limits-and-other-costs
# Streaming API responses

By default, when you make a request to the OpenAI API, we generate the model's entire output before sending it back in a single HTTP response. ...
```

The mount is five files in `tools/`. Each one is a command with `--help` and flags for its arguments. Results go to stdout, as JSON or text: `jq` reads the JSON ones, and `grep`, `head` and shell loops read any. On Linux, unmount with `fusermount3 -u ~/mcp` instead of the last line. Windows has its own [quick start](https://github.com/anatolykoptev/oxmcp/blob/main/docs/windows.md).

## Why files, not schemas

OxMCP puts tools in a folder. When the agent knows the command, it runs it directly and filters stdout with `jq`, `grep` or `head`. When it needs to discover a tool, it can search the catalog and read just that tool's `--help`. Several sessions can use the same mount.

| Discovery on one Mac, 2026-12-10, two servers with 49 tools | Estimated tokens |
| --- | ---: |
| All schemas from `tools/list`, including output schemas | 22,500 |
| Deferred tool search, names only | 330 |
| OxMCP discovery text | 330 |

In [this comparison](https://github.com/anatolykoptev/oxmcp/issues/35), the mount and deferred search both avoided loading the full catalog. The estimates cover discovery only. For a complete task, count the selected schema, tool arguments, results, client instructions and model turns separately. [Use the folder with Claude Code or Codex](docs/macos.md#claude-code-and-codex).

## Features

- **Tools are executables.** `--help` prints the description and schema. Pass arguments as flags (or, for nested fields, as JSON), or as a JSON object on the command line or stdin. The output of a successful call larger than 16 KiB is saved to a file and stdout shows its path, size and first 1 KiB; Image and audio data in a result is saved to files and the printed JSON carries their path and size. `--spill=false` prints a result whole; `--pretty` indents JSON output. A tool error that holds only text prints that text on stderr.
- **Resources and skills are files.** `cat`, `grep` and your editor read them. `~/mcp/search 'streaming'` finds tools and resources by name or description.
- **Many servers, one mount.** `--server NAME URI` gives each server its own directory. HTTP and `stdio://` servers mix freely.
- **Three bearer-token sources.** A file that is re-read on every request, so a rotated token needs no remount; a program; or an environment variable.
- **Narrow what an agent can call.** `--allow-tool`, `--deny-tool`, `--read-only-tools`, or a `--policy-command` that approves each call.
- **No admin rights on macOS.** The mount uses the NFS client built into the system, with no kernel extension and no macFUSE.
- **Works in sandboxes that deny network access.** `oxmcp-tool` reaches the mount through the file system, so a sandboxed shell that can read the mounted volume and run `oxmcp-tool` calls the tools without network access of its own.
- **Runs as a service.** A LaunchAgent on macOS, a systemd user service on Linux.
- **Prebuilt for 4 targets.** macOS and Linux on aarch64 and x86_64, each archive with a SHA-256 file. Windows builds from source.

## Install

**Homebrew** (macOS and Linux):

```sh
brew install anatolykoptev/ox/oxmcp
```

Homebrew 7 and later can refuse to load a formula from an untrusted tap, on `brew install` or `brew upgrade`. This is what the refusal message asks for. The one-time fix is to trust the tap, or, for the single formula, to trust only that formula:

```sh
brew trust anatolykoptev/ox
# or:
brew trust --formula anatolykoptev/ox/oxmcp
```

**Release archives.** Pick your target: `aarch64-apple-darwin`, `x86_64-apple-darwin`, `aarch64-unknown-linux-gnu` or `x86_64-unknown-linux-gnu`.

```sh
v=$(curl -fsSL https://api.github.com/repos/anatolykoptev/oxmcp/releases/latest | sed -n 's/.*"tag_name": *"v\([^"]*\)".*/\1/p')
t=aarch64-apple-darwin
curl -fsSLO https://github.com/anatolykoptev/oxmcp/releases/download/v$v/oxmcp-$v-$t.tar.gz
tar -xzf oxmcp-$v-$t.tar.gz
./oxmcp-$v-$t/oxmcp --version
```

Keep `oxmcp` and `oxmcp-tool` in the same directory. `curl` leaves no quarantine flag on the macOS archive; a browser download needs `xattr -d com.apple.quarantine oxmcp oxmcp-tool` first. The [Releases](https://github.com/anatolykoptev/oxmcp/releases) page has every archive with its `.sha256` file.

**npm** (downloads the matching release archive and verifies its SHA-256): `npm i -g oxmcp`.

**crates.io**: `cargo install oxmcp oxmcp-tool` (macOS needs both binaries; on Linux `oxmcp` alone is enough).

**From source** with stable Rust: `cargo build --workspace --locked --release`.

Platforms:

- **macOS** 26 or later, through the built-in NFS client.
- **Linux** through FUSE (needs `fusermount3`), or a virtio-fs share for a guest VM.
- **Windows** through a native [WinFsp](https://winfsp.dev/) mount, built from source ([status](https://github.com/anatolykoptev/oxmcp/blob/main/docs/windows.md)).

## Quick start

The mount runs in the foreground, so use a second terminal for the commands, or put it in the background with `&` as in the demo.

**Linux:**

```sh
mkdir -p ~/mcp && oxmcp mount https://developers.openai.com/mcp ~/mcp
~/mcp/tools/search_openai_docs --query 'Responses API streaming' --limit=1
fusermount3 -u ~/mcp
```

**macOS:**

```sh
mkdir -p ~/mcp && oxmcp mount https://developers.openai.com/mcp ~/mcp
~/mcp/tools/search_openai_docs --query 'Responses API streaming' --limit=1
umount ~/mcp
```

Run `~/mcp/tools/<name> --help` for a tool's arguments.

**Several servers, a token and filters** in one mount:

```sh
mkdir -p ~/mcp
oxmcp mount ~/mcp \
  --server docs https://developers.openai.com/mcp --read-only-tools \
  --server internal https://mcp.example.com/mcp --bearer-token-file ~/.config/oxmcp/internal.token --deny-tool 'delete_*'
```

Tools then appear as `~/mcp/docs/tools/...` and `~/mcp/internal/tools/...`. The token file must be a regular file that only you can access, for example mode `0600`.

**Keep it mounted on macOS** with a LaunchAgent. It restarts the mount after a crash and starts it at login:

```sh
mkdir -p ~/.local/share/oxmcp ~/Library/LaunchAgents
cat > ~/Library/LaunchAgents/run.oxmcp.mount.plist <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>run.oxmcp.mount</string>
  <key>ProgramArguments</key>
  <array>
    <string>$(command -v oxmcp)</string>
    <string>mount</string>
    <string>$HOME/.local/share/oxmcp/mnt</string>
    <string>--server</string><string>docs</string><string>https://developers.openai.com/mcp</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
</dict>
</plist>
EOF
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/run.oxmcp.mount.plist
```

Stop it with `launchctl bootout gui/$(id -u)/run.oxmcp.mount`. Platform details: [Linux](https://github.com/anatolykoptev/oxmcp/blob/main/docs/linux.md), [macOS](https://github.com/anatolykoptev/oxmcp/blob/main/docs/macos.md), [Windows](https://github.com/anatolykoptev/oxmcp/blob/main/docs/windows.md).

## Search a saved result

When a tool saves a large text response, pass the printed file path to `oxmcp result-search`. For example, to find timeout reports in a saved log, set `file` to that path and run

```sh
oxmcp result-search "$file" upstream timeout
```

By default the search returns up to 20 lines containing all search terms, with a count across the entire file. If no line matches, the summary is followed by up to three BM25 passages where supported. These passages may match only part of the query. Files over 32 MiB stream through literal search only. Check the count and truncation flag before treating the displayed lines as complete.

For literal lines only, use `--literal` (20 lines) or set a count with `--limit 5`. In a session, omit both `limit` and `bm25` for automatic selection. Set `"bm25":false` or specify just a limit alongside the terms for literal lines.

The command searches the local file without calling the server again. Literal search finds lines containing all the terms in any order. The exact phrase ranks first, followed by other matches in file order. The summary counts matching lines across the file even when only a few are shown. Long lines show an excerpt. For compact JSON, use a JSON parser to count individual records.

Use `oxmcp result-search --bm25 "$file" upstream timeout` to rank passages when the words may appear on different lines. A passage can match any query word, including a word in its Markdown heading. The command prints the best three passages with their line ranges. Use `--limit` to change the count. This mode accepts UTF-8 files up to 32 MiB, 131072 passages and 64 distinct query words. It scans the snapshot on each request and saves no index. In a session, send `{"bm25":true,"terms":["upstream","timeout"]}` to rank a single request.

For repeated literal searches, run `oxmcp result-search --session "$file"` and send one JSON object per line, for example `{"terms":["upstream","timeout"],"limit":5}`. Read one JSON reply per line. Check `ok` before reading `result` or `error`. The first query scans an in-memory snapshot. A subsequent query with a term of at least three bytes after lowercasing builds a trigram index if it fits the memory limits. After 60 seconds without a complete request, the session drops the index and starts the next search with a scan. It keeps the original snapshot until stdin closes. Restart the session to see file changes. Use the one-shot command for files over 32 MiB.

On macOS, [connect Claude Code or Codex](docs/macos.md#claude-code-and-codex) to one mounted tool or [keep one helper process open](docs/macos.md#repeated-calls-to-one-tool) from your own application.

## Load stdio instructions on demand

On macOS and Linux, a client that defers tool schemas can start a local server through
`oxmcp defer SHA256 REMINDER -- PROGRAM [ARG ...]`. Review the server's instructions
and use the lowercase SHA-256 of the exact decoded UTF-8 text, including trailing
newlines. Put essential safety constraints in the quoted reminder. Both arguments
are public process metadata. Keep secrets out of them.

For a matching `initialize` or `server/discover` response with tool support, the client
sees the reminder and a request to read `oxmcp_guide` first. That read-only tool returns
the original text from memory without calling the server. Put this command outside
a lazy launcher to keep its cached discovery path. A changed or missing guide passes
through unchanged. The name `oxmcp_guide` is reserved while deferral is active.
A collision stops the connection with a diagnostic. If the server stops reading
and a write to its input pipe makes no progress for five seconds, the relay stops
the server. This timeout does not limit how long a tool can take to respond.

This mode starts the specified program directly. It does not mount a filesystem,
apply mount policy or enforce that the client reads the guide. Use it only for
trusted local launch commands and clients with access to the guide. Keep ordinary
launch settings for clients that already trim instructions or require them up front.
To revert, restore the original program and arguments and reconnect the client.

## Mount options

`oxmcp mount --help` prints the full list. The main options:

| Option | What it does |
| --- | --- |
| `--server NAME URI` | Mounts several servers in one mount; each gets a directory `NAME/`. |
| `--command PROGRAM [ARGS...]` | Starts a local server for a `stdio://` URI in the named form. The single-server form is `stdio:// MOUNTPOINT -- PROGRAM [ARGS...]`. |
| `--resource URI` | Mounts a concrete resource from a template or an unlisted URI. |
| `--request-timeout SECONDS` | Deadline for each resource read and tool call, including the wait for a server to start on its first use. Default 5, at most 3600. Also settable per named server. |
| `--release-after-discovery` | With a positive `--idle-timeout`, discover up to eight eligible stdio servers concurrently and release them after saving their catalogs. First use restarts the server and revalidates the catalog. Use only with restartable, stateless servers. |
| `--cache-dir DIR` | Stores each server's catalog under DIR. A server with a cached catalog mounts from it without starting and starts on its first tool call or resource read. Without it the mount uses the operating system's cache directory. |
| `--idle-timeout SECONDS` | Stops a stdio server that the mount started after it has had no tool call or resource read for that long; the next call starts it again. Default 0 (never), at most 86400. Also settable per named stdio server. |
| `--bearer-token-file PATH` | Reads an HTTP server's token from a private file on every request (Linux, macOS). |
| `--bearer-token-command PROGRAM` | Gets the token from a program, refreshed on expiry and after HTTP 401. |
| `--bearer-token-env VAR` | Reads the token from an environment variable (named form). Without any token option, a single server uses `OXMCP_BEARER_TOKEN`. |
| `--allow-tool PATTERN`, `--deny-tool PATTERN` | Mount only matching tools, or hide matching tools. Deny wins. Repeatable. |
| `--read-only-tools` | Mount only tools that the server marks `readOnlyHint`. |
| `--policy-command PROGRAM`, `--policy-timeout SECONDS` | Asks a program to allow or block each tool call. |

On macOS, repeat `--share-user USER` or `--share-group GROUP` immediately after `mount` to let multiple local users read the mount and run its tools. Each option accepts a local name or numeric ID. Tool calls use the mount’s policy, and bearer tokens stay in the mounting process. Shared users need to be able to traverse the mountpoint’s parent directories and run the installed `oxmcp-tool` helper.

**Deprecated spellings.** `--tool-timeout` and `--exclude-tool` are aliases of `--request-timeout` and `--deny-tool`, and `MCPFS_BEARER_TOKEN` is an alias of `OXMCP_BEARER_TOKEN`. All three remain available in v0.5.0 for compatibility. The other pages use the current spellings. Details: [Linux](https://github.com/anatolykoptev/oxmcp/blob/main/docs/linux.md), [Security](https://github.com/anatolykoptev/oxmcp/blob/main/docs/security.md).

## Security model

- **Read-only volume, filtered tools.** Nothing can be written through the mount. A tool can still change data on its server, so narrow the calls with `--allow-tool`, `--deny-tool` or `--policy-command`. `--read-only-tools` trusts the `readOnlyHint` that the server sets.
- **Tokens need not touch the environment.** OxMCP sends a bearer token only over `https://` or to a loopback host. With `--bearer-token-file` or `--bearer-token-command` no environment variable holds it.
- **Local mounts are yours alone by default.** FUSE does not set `allow_other`. The macOS NFS server listens on a private Unix socket in a `0700` directory and accepts only your UID or root, unless you add `--share-user` or `--share-group` ([macOS sharing](https://github.com/anatolykoptev/oxmcp/blob/main/docs/macos.md#mounting)). With virtio-fs, any process in the guest that can run the tools acts with the backend's credentials.
- **A mounted server is trusted.** A `stdio://` server runs with your user's privileges, and its descriptions and results reach your shell and agent unchanged.

[Security](https://github.com/anatolykoptev/oxmcp/blob/main/docs/security.md) lists what is and is not confined.

## Roadmap

Planned, not in the current release. Each item is an open issue.

- [Mount the healthy servers when one fails to start](https://github.com/anatolykoptev/oxmcp/issues/26)
- [Start servers on first call and cache the catalog](https://github.com/anatolykoptev/oxmcp/issues/27)
- [Ranked multi-word search with descriptions and a shorter `--help`](https://github.com/anatolykoptev/oxmcp/issues/28)
- [Follow `tools/list_changed` without a remount](https://github.com/anatolykoptev/oxmcp/issues/30)
- [OAuth for remote servers and import of server definitions from client config](https://github.com/anatolykoptev/oxmcp/issues/32)

The [issue list](https://github.com/anatolykoptev/oxmcp/issues?q=is%3Aissue+is%3Aopen+label%3Aenhancement) has the rest.

## Documentation

- [Linux](https://github.com/anatolykoptev/oxmcp/blob/main/docs/linux.md): FUSE and virtio-fs, file layout and names, tool arguments, the invocation ABI.
- [macOS](https://github.com/anatolykoptev/oxmcp/blob/main/docs/macos.md): the NFS design, limits and tool calls.
- [Windows](https://github.com/anatolykoptev/oxmcp/blob/main/docs/windows.md): WinFsp mount, naming, limits.
- [Security](https://github.com/anatolykoptev/oxmcp/blob/main/docs/security.md): token sources, filters, the call policy, what is not confined.
- [Import preview](https://github.com/anatolykoptev/oxmcp/blob/main/docs/import.md): what `oxmcp import claude-code` prints for a Claude Code config file.
- [Changes from upstream](https://github.com/anatolykoptev/oxmcp/blob/main/docs/changes-from-upstream.md) and [Licenses](https://github.com/anatolykoptev/oxmcp/blob/main/docs/licenses.md).
- [Contributing](https://github.com/anatolykoptev/oxmcp/blob/main/CONTRIBUTING.md) and the [full index](https://github.com/anatolykoptev/oxmcp/blob/main/docs/INDEX.md).

## Origins

OxMCP is based on [Xopoko/mcpmount](https://github.com/Xopoko/mcpmount), which started as a Windows port of [openai/mcpfs](https://github.com/openai/mcpfs) and keeps its Linux adapters and invocation ABI. OxMCP renames the crates and binaries and is an independent project. It is not affiliated with or endorsed by OpenAI. [NOTICE](NOTICE) names the origin of each part.

## License

OxMCP is licensed under the [Apache License, Version 2.0](LICENSE). The Windows executable `oxmcp.exe` statically links GPL-3.0 crates and is distributed under [GPL-3.0](https://github.com/anatolykoptev/oxmcp/blob/main/LICENSE-GPL-3.0.txt); [Licenses](https://github.com/anatolykoptev/oxmcp/blob/main/docs/licenses.md) has the full statement.
