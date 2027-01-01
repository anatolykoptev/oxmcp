<!-- Modified in OxMCP. -->
<p align="center">
  <a href="https://oxfound.com/products/oxmcp">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/images/oxmcp-header-dark.png">
      <img src="docs/images/oxmcp-header-light.png" width="310" alt="OxMCP">
    </picture>
  </a>
</p>

<h1 align="center">MCP tools in a folder</h1>

<p align="center">
  Give Claude Code, Codex or your shell a folder of tools.<br>
  Run a command and filter the result before it reaches the chat.
</p>

<p align="center">
  <a href="#try-it"><strong>Try it</strong></a> ·
  <a href="https://github.com/anatolykoptev/oxmcp/releases/latest">Download latest</a> ·
  <a href="#benchmarks">Benchmarks</a> ·
  <a href="#install">Install</a> ·
  <a href="https://github.com/anatolykoptev/oxmcp/blob/main/docs/INDEX.md">Docs</a> ·
  <a href="#security-model">Security</a>
</p>

<p align="center">
  <img src="docs/images/oxmcp-docs-route.png" width="350" alt="A search for the payment guide starts Docs. GitHub and the database stay idle.">
  <img src="docs/images/oxmcp-discovery.png" width="350" alt="Tool discovery with 300 tools took 32,502 tokens for all definitions or 1,043 for a search and one help page.">
</p>

Ask for a payment guide and only the docs server needs to start. With a saved catalog, your assistant can browse every folder while the other servers stay idle. In our [300-tool test](#benchmarks), finding one tool took **97% fewer tokens** than loading all the definitions.

**[OxMCP v0.5.0](https://github.com/anatolykoptev/oxmcp/releases/tag/v0.5.0)** adds `--progressive-start` on macOS. Use a tool as soon as it’s ready while the rest of the catalog loads. You can also [keep a connection open for repeated calls](https://github.com/anatolykoptev/oxmcp/blob/main/docs/macos.md#repeated-calls-to-one-tool).

## Try it

Find three links in the OpenAI docs. This example uses Homebrew on macOS or Linux and an empty folder at `~/mcp`. Linux also needs FUSE 3. For other setups, see [installation options](#install).

[Watch the 20-second terminal demo](docs/images/oxmcp-demo.gif) or [view the command and output sizes](docs/images/oxmcp-demo.png). Search results can change.

```sh
brew install anatolykoptev/ox/oxmcp jq
mkdir -p ~/mcp
oxmcp mount https://developers.openai.com/mcp ~/mcp
```

Leave the mount running. In a second terminal, look at the available tools and check the arguments for one of them.

```sh
ls ~/mcp/tools
~/mcp/tools/search_openai_docs --help
```

Run the search and keep only the URLs. Only the links reach the terminal.

```sh
~/mcp/tools/search_openai_docs --query 'Responses API streaming' --limit=3 \
  | jq -r '.hits[].url'
```

To read the opening lines of a guide, run the fetch tool by path.

```sh
~/mcp/tools/fetch_openai_doc --url https://developers.openai.com/api/docs/guides/streaming-responses | head -3
```

To unmount, press Ctrl+C in the first terminal on macOS or run `fusermount3 -u ~/mcp` on Linux. To keep using the folder, leave it mounted and give your agent the path in its project instructions. [Set up Claude Code or Codex](https://github.com/anatolykoptev/oxmcp/blob/main/docs/macos.md#claude-code-and-codex).

## Benchmarks

In the December 24 benchmark, before per-call definition checks, we gave a macOS client **100 simulated local servers with 300 tools** and asked it to run one lookup. With a saved catalog, OxMCP started one server and left the other 99 idle.

| What we measured | Start all servers | OxMCP with a saved catalog |
| --- | ---: | ---: |
| Tokens to discover the tool | 32,502 | **1,043** |
| Time to the first valid result | 4.06 s | **221 ms** |
| Active process memory | 2,697 MiB | **51 MiB** |

For discovery, we compared the full list of tool definitions with a search and one help page. Total conversation tokens depend on the client and the task.

<details>
<summary>How we measured startup and memory</summary>

We ran each setup three times on an Apple silicon Mac in GitHub Actions and took the median. The timing test knew which tool to call and included setup through the first valid reply. We measured discovery text separately with `o200k_base`. No model ran in the timing test.

With an empty catalog, OxMCP took 3.95 seconds to return the first result. Starting just the target server directly took 106 ms. The saved catalog keeps all 300 tools visible between sessions.

Memory is the sum of resident sizes for the tool processes after the calls, including the OxMCP helper. Shared pages can count more than once.

[GitHub Actions run, December 24, 2026](https://github.com/anatolykoptev/oxmcp/actions/runs/51544173043) · [Workflow at the tested revision](https://github.com/anatolykoptev/oxmcp/blob/9de131f0d7eeab91a74316ef97ddb31f8ae37613/.github/workflows/candidate-verify.yml)

</details>

### Finding and calling two tools

On December 29, 2026 we ran the same two tasks on one local server with six tools, then with eighteen. With eighteen tools, OxMCP used 403 discovery tokens versus 836 for the full list. Both deferred discovery and mcp2cli used fewer tokens and finished faster. The timing includes a new mount for each two-task trial.

| Client | Discovery tokens, 6 / 18 tools | Result tokens | List requests | Tool calls | Matching values | Median ms, 6 / 18 tools |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| All schemas | 544 / 836 | 62 | 2 | 2 | 2/2 | 105 / 103 |
| Deferred search proxy | 224 / 260 | 62 | 2 | 2 | 2/2 | 105 / 105 |
| OxMCP 0.5.1 | 403 / 403 | 10 | 6 | 2 | 2/2 | 1,023 / 1,019 |
| mcp2cli 4.6.0 | 170 / 170 | 86 | 4 | 2 | 2/2 | 530 / 531 |

We used Python 3.14.8 and tiktoken 0.14.0 (`o200k_base`) on Intel macOS 26.6.2. Result tokens count the compact JSON each client returned. The two values alone took 10 tokens in all four cases. The deferred proxy counts a list of names and two selected schemas. These figures cover discovery and results only.

[Reproduce the comparison](https://github.com/anatolykoptev/oxmcp/blob/main/docs/comparison.md) · [See the charts for 10, 50 and 100 servers](https://oxfound.com/blog/oxmcp-100-servers)

<a id="why-files-not-schemas"></a>

## How the folder works

- **Find a tool.** Run `~/mcp/search --tools streaming`, then read one command’s `--help`. If you know the path, run it directly.
- **Share a mount.** Several shell or agent sessions can use the same running mount. [Give each server its own directory](#quick-start).
- **Let idle servers stop.** For restartable local stdio servers, set `--idle-timeout 120` to stop them after two minutes of inactivity. The next call starts them again. The default is to keep them running.
- **Keep big replies local.** OxMCP saves large results to a file. [Search the saved result](#search-a-saved-result) without repeating the call.

### What happens when a tool changes?

A cached folder is a snapshot. Listing it with `ls` leaves the servers asleep. A tool’s detailed `--help` shows the SHA-256 fingerprint of the definition in that snapshot.

On Linux and macOS, a running server can announce changes to its tool list. New names that pass your filters appear in `tools/` and `search`. Removed names disappear. A call the server already received can still finish. OxMCP keeps the original definition for each name until you remount, even if the name disappears and comes back.

Before every mounted call, OxMCP reads all pages of `tools/list` from the selected server. It sends the call only if the tool appears once and its definition still matches. This check costs a round trip per page, including on an open connection. A failed check stops the call.

Check `cat ~/mcp/status` for the last affected tool on a live connection. A description change is flagged even when the name and input schema stay the same. Remount to review the new definition. If you use a [policy program](https://github.com/anatolykoptev/oxmcp/blob/main/docs/security.md), bind saved approvals to the fingerprint and the trusted account and server context.

### Should I retry a failed tool call?

If a mounted tool reports `tool request not sent`, OxMCP stopped the request before it could reach the server. If it reports `tool outcome unknown`, the server may already have acted. Check the result there before retrying, especially for actions such as creating a ticket. OxMCP does not replay the failed call.

## Features

- **Shell commands.** Pass flags or JSON, including a JSON object on stdin. Use `--pretty` to indent JSON. Successful output larger than 16 KiB goes to a file by default. The preview includes its path, size and first 1 KiB. Use `--spill=false` for the full output. Image and audio results are saved as files.
- **Resources and skills.** Read them with `cat`, `grep` or your editor. Search names and descriptions with `~/mcp/search 'streaming'`.
- **HTTP and stdio.** Combine remote servers and local commands in one mount. A server that fails discovery can retry while healthy servers remain available.
- **Background services.** Use a LaunchAgent on macOS or a systemd user service on Linux. macOS uses the built-in NFS client without a kernel extension or administrator rights.

## Install

**Homebrew** (macOS and Linux):

```sh
brew install anatolykoptev/ox/oxmcp
```

If Homebrew stalls after downloading OxMCP on macOS, you can [verify and run the release binaries directly](docs/macos.md#installing-without-homebrew).

If Homebrew asks you to trust the tap, review the [formula](https://github.com/anatolykoptev/homebrew-ox/blob/main/Formula/oxmcp.rb) first. To trust just this formula, run the following command.

```sh
brew trust --formula anatolykoptev/ox/oxmcp
```

**[Release archives](https://github.com/anatolykoptev/oxmcp/releases/latest)** include both binaries for macOS and Linux. Run this in an empty directory. The example uses Apple silicon. For another target, set `t` to `x86_64-apple-darwin`, `aarch64-unknown-linux-gnu` or `x86_64-unknown-linux-gnu`.

```sh
v=$(curl -fsSL https://api.github.com/repos/anatolykoptev/oxmcp/releases/latest | sed -n 's/.*"tag_name": *"v\([0-9.]*\)".*/\1/p')
t=aarch64-apple-darwin
archive="oxmcp-$v-$t.tar.gz"
url="https://github.com/anatolykoptev/oxmcp/releases/download/v$v/$archive"
test -n "$v" &&
  curl -fsSLO "$url" &&
  curl -fsSLO "$url.sha256" &&
  shasum -a 256 "$archive" > "$archive.actual" &&
  cmp "$archive.actual" "$archive.sha256" &&
  tar -xzf "$archive" &&
  "./oxmcp-$v-$t/oxmcp" --version
```

Keep `oxmcp` and `oxmcp-tool` in the same directory. The checksum detects an incomplete or damaged download. To verify which workflow built the archive before unpacking it, use the [GitHub CLI example](docs/macos.md#installing-without-homebrew).

**npm** (downloads the matching release archive and verifies its SHA-256): `npm i -g oxmcp`.

**crates.io**: `cargo install oxmcp oxmcp-tool` (macOS needs both binaries; on Linux `oxmcp` alone is enough).

**From source** with stable Rust, run [`make build-release` on macOS](docs/macos.md#release-build) to build the helper with the same startup optimizations as the release archives. On Linux or Windows, run `cargo build --workspace --locked --release`.

Platforms:

- **macOS** 26 or later, through the built-in NFS client.
- **Linux** through FUSE (needs `fusermount3`), or a virtio-fs share for a guest VM.
- **Windows** (experimental) through a native [WinFsp](https://winfsp.dev/) mount, built from source ([status](https://github.com/anatolykoptev/oxmcp/blob/main/docs/windows.md)).

## Quick start

For a single server, [try the docs example](#try-it). To use multiple servers, give each one a name in the same mount. Replace the internal URL and token path with your own.

```sh
mkdir -p ~/mcp
oxmcp mount ~/mcp \
  --server docs https://developers.openai.com/mcp --read-only-tools \
  --server internal https://mcp.example.com/mcp --bearer-token-file ~/.config/oxmcp/internal.token --deny-tool 'delete_*'
```

Tools then appear as `~/mcp/docs/tools/...` and `~/mcp/internal/tools/...`. The token file must be a regular file that only you can access, for example mode `0600`.

<details>
<summary>Start the mount at login on macOS</summary>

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

</details>

## Search a saved result

When a tool saves a large text response, pass the printed file path to `oxmcp result-search`. For example, to find timeout reports in a saved log, set `file` to that path and run

```sh
oxmcp result-search "$file" upstream timeout
```

The search runs locally. By default it returns up to 20 lines containing all search terms, with a count across the entire file. If no line matches, the summary is followed by up to three BM25 passages where supported. These passages may match only part of the query. Files over 32 MiB stream through literal search only. Check the count and truncation flag before treating the displayed lines as complete.

For literal lines only, use `--literal` (20 lines) or set a count with `--limit 5`. In a session, omit both `limit` and `bm25` for automatic selection. Set `"bm25":false` or specify just a limit alongside the terms for literal lines.

<details>
<summary>Ranking, limits and repeated searches</summary>

Literal search finds lines containing all the terms in any order. The exact phrase ranks first, followed by other matches in file order. The summary counts matching lines across the file even when only a few are shown. Long lines show an excerpt. For compact JSON, use a JSON parser to count individual records.

Use `oxmcp result-search --bm25 "$file" upstream timeout` to rank passages when the words may appear on different lines. A passage can match any query word, including a word in its Markdown heading. The command prints the best three passages with their line ranges. Use `--limit` to change the count. This mode accepts UTF-8 files up to 32 MiB, 131072 passages and 64 distinct query words. It scans the snapshot on each request and saves no index. In a session, send `{"bm25":true,"terms":["upstream","timeout"]}` to rank a single request.

For repeated literal searches, run `oxmcp result-search --session "$file"` and send one JSON object per line, for example `{"terms":["upstream","timeout"],"limit":5}`. Read one JSON reply per line. Check `ok` before reading `result` or `error`. The first query scans an in-memory snapshot. A subsequent query with a term of at least three bytes after lowercasing builds a trigram index if it fits the memory limits. After 60 seconds without a complete request, the session drops the index and starts the next search with a scan. It keeps the original snapshot until stdin closes. Restart the session to see file changes. Use the one-shot command for files over 32 MiB.

For repeated reads, Claude Code and Codex can start `oxmcp serve --route` on [Linux](docs/linux.md#return-one-field-to-an-mcp-client) and [macOS](docs/macos.md#select-a-field-for-a-recurring-read). Use `--select` to return one JSON field, such as a count, when the client does not need the other fields. On macOS you can also [connect a single tool](docs/macos.md#claude-code-and-codex) or [keep a helper process open](docs/macos.md#repeated-calls-to-one-tool) from your own application.

</details>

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
| `--lazy-start` | On a private Linux FUSE or macOS NFS mount, start an uncached server on the first catalog read. A cached server still waits for the first tool call or resource read. |
| `--release-after-discovery` | With a positive `--idle-timeout`, discover up to eight eligible stdio servers concurrently and release them after saving their catalogs. First use restarts the server and revalidates the catalog. Use only with restartable, stateless servers. |
| `--cache-dir DIR` | Stores each server's catalog under DIR. A server with a cached catalog mounts from it without starting and starts on its first tool call or resource read. Without it the mount uses the operating system's cache directory. |
| `--idle-timeout SECONDS` | Stops a stdio server that the mount started after it has had no tool call or resource read for that long; the next call starts it again. Default 0 (never), at most 86400. Also settable per named stdio server. |
| `--bearer-token-file PATH` | Reads an HTTP server's token from a private file on every request (Linux, macOS). |
| `--bearer-token-command PROGRAM` | Gets the token from a program, refreshed on expiry and after HTTP 401. |
| `--bearer-token-env VAR` | Reads the token from an environment variable (named form). Without any token option, a single server uses `OXMCP_BEARER_TOKEN`. |
| `--allow-tool PATTERN`, `--deny-tool PATTERN` | Mount only matching tools, or hide matching tools. Deny wins. Repeatable. |
| `--read-only-tools` | Require `readOnlyHint: true` and an absent or false `destructiveHint`. |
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

The [release notes](CHANGELOG.md) cover what shipped. Current proposals include [OAuth for remote servers](https://github.com/anatolykoptev/oxmcp/issues/32), [interactive requests and background tasks](https://github.com/anatolykoptev/oxmcp/issues/33) and [prompts and templates](https://github.com/anatolykoptev/oxmcp/issues/34). Follow the [open enhancements](https://github.com/anatolykoptev/oxmcp/issues?q=is%3Aissue+is%3Aopen+label%3Aenhancement) for updates.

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
