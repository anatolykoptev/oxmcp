<!-- Modified in OxMCP. -->
# oxmcp on macOS

On macOS oxmcp uses the NFS client built into the system. `oxmcp` serves a read-only NFSv3 export over a private Unix socket and mounts it with `/sbin/mount_nfs` as the current user. It needs no kernel extension, no macFUSE and no administrator rights. Mounting needs macOS 26 or later, the first release with `funmount`. It was tested on macOS 27 on Apple silicon. The layout and catalog search command match Linux.

## Install and quick start

OxMCP needs macOS 26 or later. It uses the built-in NFS client and needs no kernel extension, macFUSE or administrator rights. See the [installation options](../README.md#install) or [install without Homebrew](#installing-without-homebrew). The commands below use the paths of a source build.

To build from source, install the Xcode command line tools and stable Rust.

```bash
make build-release
target/release/oxmcp mount https://developers.openai.com/mcp ~/openai-docs
```

The mountpoint is an empty directory that you own, or a new directory that oxmcp creates and removes. The volume is read-only and the mount runs in the foreground. Press Ctrl+C to unmount. Run tools from a second terminal, as on Linux.

```bash
ls ~/openai-docs/tools
~/openai-docs/tools/search_openai_docs --query 'Responses API streaming' --limit=1
~/openai-docs/search 'streaming'
```

To run the mount in the background, start it with `&` and stop it with `oxmcp unmount PID` or `umount MOUNTPOINT`. This example uses the bundled test server. Run it from the repository root.

```bash
target/release/oxmcp mount stdio:// ~/mcp-demo -- python3 tests/mcp_server.py &
pid=$!
until [ -e ~/mcp-demo/search ]; do kill -0 "$pid" || break; sleep 0.1; done
~/mcp-demo/tools/do_stuff --help
target/release/oxmcp unmount "$pid"
```

Tools are the Linux Bash scripts. `oxmcp-tool` calls them through the mounted file system itself, so they also work in sandboxes that deny network and socket access. In a local test, a command-line coding tool ran them inside its sandbox, which denied network access. The macOS NFS client reads a file only up to its reported size, so OxMCP reads a resource when its size is requested, and `ls`, `stat` or Finder can fetch the resources they list. The timeouts and limits of those fetches are in [Files and sizes](#files-and-sizes). Names are case-sensitive and extended attributes are unavailable. The sections below describe the macOS design, limits and tool calls.

## Keep one read-only folder across sessions

Start an owner once for a trusted, stateless set of named servers. Use an absolute mount path under a private directory. For example, from a source checkout with the binaries built, run the following commands in a shell.

```sh
base=$(mktemp -d)
folder="$base/tools"
pid=$(target/release/oxmcp owner --idle-timeout 60 "$folder" \
  --server docs stdio:// --read-only-tools --command python3 "$PWD/tests/mcp_server.py" --tools-only)
printf '%s\n' "$pid" "$folder"
```

Check the exit status and keep the printed PID. The launcher returns when the OS has mounted and verified the folder. It does not wait for a first call to every tool. Each client can now run `"$folder/docs/tools/lookup" '{"foo":7}'`. For project routing, use the same path in both clients with [the project setup script](#automatic-folder-reads-in-a-project). The clients do not start a relay or another owner. Existing native registrations are independent.

Use one owner only where all clients have the same account, policy, working directory and access. The mount rejects user or group sharing, unnamed servers, environment token options and servers without `--read-only-tools`. Use a credential command or a protected token file for private HTTP servers. Read-only annotations are declarations by the server. A second owner on an occupied directory fails without adopting its settings.

Stop the owner with `target/release/oxmcp unmount "$pid"` and wait for the folder to detach before restarting. Closing a client leaves the mount running. Idle limits apply to managed stdio children. The owner stays up until stopped or the machine shuts down. Use the foreground `mount` command for continuous diagnostics or external supervision. A background launch reports startup errors to the caller and discards subsequent diagnostic output.

### Stopping a LaunchAgent mount

Run `oxmcp unmount PID` as the user who started the mount. The owner checks the
mount table and its original directory at startup without opening its own NFS
volume. Before acknowledging a stop on a live mount, the owner refuses new
MCP calls and cancels pending work. The command then uses the caller's access
to open the mounted directory. It checks the filesystem ID, NFS source and
owner before detaching by file descriptor.

If the command arrives before the volume exists, success means the owner
accepted the stop request. Wait for the owner to exit before restarting it.
If you stop a LaunchAgent with a signal, macOS may ask the agent for Network
Volumes access. You can still run `oxmcp unmount PID` from a terminal with
access to that volume while the agent or an earlier caller waits for a decision.

## Manage stateless local servers

A client that already uses named HTTP tools can connect to OxMCP on IPv4
loopback. The `local` command manages the stdio programs itself. Each named
server has one supervisor across clients. The filesystem remains a separate
consumer with its own tool filters.

```sh
oxmcp local 8770 /absolute/path/to/token-helper /absolute/path/to/private-cache \
  --idle-timeout 60 --server docs --command /absolute/path/to/docs-server
```

Use a private cache directory owned by the current user with mode `0700`.
The helper prints the bearer token for the local listener at startup. Restart
the listener after credential rotation. Configure the client to request
`http://127.0.0.1:8770/servers/docs/mcp` with that credential from its secret
store. The transport accepts direct client POST requests with no browser
origin. It does not open a browser endpoint or a remote listener.

Use this only for trusted, stateless, tools-only commands. All authenticated
clients of a listener share the same access to all its tools, including
writes. Do not use it for per-client state or servers requiring server-initiated
requests, subscriptions, nonempty prompts or resources. No shared group or
automatic tool bundling is involved.

When the cache is empty, request `tools/list` before the first call. An
`initialize` request alone does not publish a catalog. A saved catalog
allows direct calls after restarting the listener. Cached discovery
does not launch the program. Each call checks the selected definition against the live server,
even when the connection is still open. A changed definition blocks
dispatch until a client requests `tools/list`. Publication is shared
by all clients of this stateless listener. Only that request saves the updated catalog,
so restarting the listener cannot acknowledge a pending change. A timeout
never causes automatic redispatch.

## Share a read-only group across local MCP clients

Use `oxmcp shared` when several trusted clients on one Mac need the same independent reads. One foreground process owns the catalog and upstream connections. Each MCP client starts a small `oxmcp connect` process over stdio. The socket path must be absolute, unused and inside a directory you own with mode 0700. Both ends check the peer's user ID. The socket has mode 0600.

Try the bundled fixture from the repository root. The group below exposes one lookup and one tool that returns a deliberate error.

```bash
dir=$(mktemp -d /tmp/oxmcp.XXXXXXXX)
socket="$dir/reads.sock"
printf '%s\n' "$socket"
target/release/oxmcp shared reads --select lookup /foo fixture/lookup fixture/fail -- \
  "$socket" --server fixture stdio:// --read-only-tools \
  --command python3 tests/mcp_server.py --tools-only
```

After the service reports that it is listening, configure each client to start the absolute path to `oxmcp` with two arguments, `connect` and the printed socket path. To exercise the adapter directly, use the same path in a second terminal.

```bash
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"reads","arguments":{"lookup":{"foo":7}}}}' \
  | target/release/oxmcp connect "$socket"
```

To keep the same upstream sessions and expose each read as a separate MCP tool, replace the group name with `--route`. Start the service once and point each trusted client at the same socket using `oxmcp connect`. Each client gets its own MCP session. Disconnecting a client leaves the service running.

```bash
target/release/oxmcp shared --route --select lookup /foo fixture/lookup fixture/fail -- \
  "$socket" --server fixture stdio:// --read-only-tools \
  --command python3 tests/mcp_server.py --tools-only
```

Use an unused socket for this command. Calling `lookup` with `{"foo":7}` returns the selected number in the text block and `{"value":7}` in `structuredContent`. An inline selection preserves objects, arrays, strings, numbers, booleans and JSON null. An error or a file notice has no structured copy. Selections apply to all clients on the socket. Omit the selection for tools that need to return different fields across calls. A client that generates a final answer still controls its own output format.

For shared groups and all mounts, OxMCP checks the selected tool before every call, even on an open connection. This adds a paginated tool listing on the target server. If an HTTP session expires, the pending request can fail. The next call opens a new session and checks the definition before dispatch. Review changed tools on a refreshed mount or group. Restart existing mounts with the updated binary to get this behavior.

The group accepts 2 to 8 distinct tool names in `SERVER/TOOL` form. Each member must advertise the read-only hint and a self-contained object schema. The hint is a declaration by the upstream server. Only include trusted, stateless tools. Use separate processes for different accounts, policies, workspaces with private state or mutually untrusted clients. Any process with your user ID and access to the socket can call the entire group. Each invocation goes through the configured tool policy. The service shares upstream session state, including credentials, across all attached clients. It does not cache tool answers.

The options after `--` follow the named-server mount syntax with the socket in the mountpoint position. There is no filesystem mount. Clients cannot add servers, change the group or supply credentials. The catalog is fixed at startup. Restart the service to change it. Press Ctrl+C to stop the service and disconnect clients. A lost connection ends the adapter without replaying calls. If a crash leaves a stale socket, use a new private directory.

## Pieces

| Piece | Linux | macOS |
| --- | --- | --- |
| Filesystem adapter | `oxmcp`, `oxmcp-virtiofs` | `oxmcp` (crate `oxmcp/`) serving NFSv3 to the system client |
| Tool file | Bash script that calls the helper | the same Bash script |
| Tool invocation | `ioctl` APPEND / RUN / NEXT on the opened script | lookups and reads under the hidden `.~call` directory of the same mount |
| Helper | `oxmcp-tool` helper, or the adapter binary itself | `oxmcp-tool`, located next to `oxmcp` |
| Names | POSIX naming | POSIX naming, case-sensitive |

The NFS server is a modified copy of [nfs3_server](https://github.com/Vaiz/nfs3) 0.11.1 in `third_party/nfs3_server`, licensed under BSD-3-Clause. Its changes are listed in [MODIFICATIONS.md](../third_party/nfs3_server/MODIFICATIONS.md).

## Mounting

```bash
oxmcp mount https://developers.openai.com/mcp ~/openai-docs
oxmcp mount ~/mcp --server docs https://developers.openai.com/mcp --server local stdio:// --command python3 server.py
```

- Keep `oxmcp-tool` next to `oxmcp`. The tool scripts call `oxmcp-tool` by its absolute path, so leave both files in place while a mount is active.
- The mountpoint is an empty directory owned by the current user, or a new directory inside an existing one. oxmcp creates a missing directory and removes it after unmounting if it is still the same directory. If opening the newly created directory fails, it is left in place. A symbolic link is rejected. oxmcp checks the directory's device and inode right before mounting, mounts with `nofollow` and verifies that the volume covers the checked directory.
- On a private foreground mount, [`--lazy-start`](https://github.com/anatolykoptev/oxmcp/blob/main/docs/linux.md#starting-servers-on-demand) defers uncached discovery until you read the catalog. A Finder preview can trigger that read. If discovery takes several seconds, OxMCP asks the NFS client to retry the read while the same discovery continues.
- The mount is read-only and runs in the foreground. Ctrl+C, SIGTERM, SIGHUP, `oxmcp unmount PID` or `umount MOUNTPOINT` stops it. When the volume is ready, oxmcp writes `Mounted PATH (PID N)` to stderr. If the volume is unmounted from outside, oxmcp notices and exits.
- [Live tool lists](https://github.com/anatolykoptev/oxmcp/blob/main/docs/linux.md#live-tool-lists) update the directory and search on notifications and reuse the list fetched before each call. After 30 seconds without a check, browsing can start a background refresh on an active connection. Read again to see the update. Finder and the NFS client may cache names briefly. Remount to review a changed definition.
- A server with a cached catalog mounts without starting and starts on its first tool call or resource read, so remounting is fast and `status` shows `cold` until then; the NFS client may show a new state a few seconds late. After the first connection, OxMCP checks the cached catalog in the background. Remount when `status` reports that the catalog changed. If startup fails, the recorded names remain available for a retry. A server without a cached catalog leaves an empty directory on failure, and `status` at the root says why. The mount retries its discovery in the background, as [Linux](https://github.com/anatolykoptev/oxmcp/blob/main/docs/linux.md#mount-multiple-servers) describes. When it succeeds the server's tools, resources and skills appear without a remount, under new file IDs; the IDs that exist keep their files, and the NFS client may show the new names a few seconds late. A command-line mistake still exits with a nonzero status. To start the mount at login and restart it after such an exit, use a LaunchAgent with `KeepAlive` set to `SuccessfulExit` false, a `ThrottleInterval` of 10 and a `StandardErrorPath`:

  ```xml
  <key>KeepAlive</key>
  <dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key>
  <integer>10</integer>
  <key>StandardErrorPath</key>
  <string>/tmp/oxmcp.log</string>
  ```
- For a private foreground mount with two or more named servers, put `--progressive-start` before the mountpoint to use the first available server even with an empty cache. The mount initially exposes server directories and `status`. Wait for the specific command (for example `docs/tools/find_page`) to appear before calling it. A missing entry while the server is starting is temporary. NFS may cache a lookup briefly. With `--release-after-discovery` and a positive idle timeout, a lookup of a pending server's `tools` folder can take a reserved discovery slot. The number of background slots follows the available CPU count, with a minimum of two and a maximum of seven. Other eligible servers wait 200 ms before starting in the background so their process launches do not compete with the first response. OxMCP allows up to 200 ms after saving a requested catalog for the first call to claim that session. An unused session is then eligible for release. The mount notification alone does not mean all tools are ready. Clients that require `search` immediately should wait for discovery to finish. This option does not apply to shared groups or background owners.
- On a named multi-server mount with recovery enabled and a mix of validated cached catalogs and uncached servers, a qualified command such as `docs/tools/find_page` can be ready while another server is still starting. Check `status` for individual servers. The merged folders and `search` appear after every initial discovery has returned or failed, provided the merged catalog fits the mount limits. If it does not fit, the mount logs the error and keeps the qualified paths available. Use the qualified path if you already know the server and command.
- `--idle-timeout SECONDS` (see [Linux](https://github.com/anatolykoptev/oxmcp/blob/main/docs/linux.md#mount-multiple-servers)) stops a stdio server that has had no call for that long, and kills its process group. Before it stops one, the mount lists the group. If any process in it runs from inside an application bundle (a path containing `.app/Contents/MacOS/`), or the list cannot be read, the server keeps running and its `status` row reads `ready` with the detail `idle-blocked: NAME.app`. The check runs again one idle time later, and the stop happens when the group no longer holds an application. A Python from a framework build, such as python.org's or Homebrew's, runs as `Python.app`, so a server written in it is never stopped idle; use a Python that is not a framework build if it should be. A process that left the group is not seen.
- Arguments after the mountpoint are the same as on Linux and are parsed by the shared `parse_mount`; see [Linux](https://github.com/anatolykoptev/oxmcp/blob/main/docs/linux.md#mount-multiple-servers) for their placement.
- A `--bearer-token-command` program runs in its own process group, which the mount stops on exit, timeout or cancellation. Its rules are in [Security](https://github.com/anatolykoptev/oxmcp/blob/main/docs/security.md#bearer-token-command).
- A `--policy-command` program runs in its own process group. Closing the tool handle while it runs stops that group. Its rules are in [Security](https://github.com/anatolykoptev/oxmcp/blob/main/docs/security.md#tool-call-policy).
- Tool filters are described in [Security](https://github.com/anatolykoptev/oxmcp/blob/main/docs/security.md#tool-filters).
- Each mount has a private runtime directory `oxmcp-PID.XXXXXX` under `$TMPDIR` (or the system temporary directory if unset), created with mode 0700. oxmcp falls back to `/tmp` (shown as `/private/tmp`) only if the full path to `control.sock` under the canonical temporary directory exceeds 103 bytes. Other failures under `$TMPDIR` are errors. The directory holds `nfs.sock` for NFS and `control.sock` for `oxmcp unmount PID`, both with mode 0600, and is removed on exit. The unmount client and the daemon check that the other side runs as the same user. There is no TCP listener.
- The NFS server checks the kernel’s `AUTH_SYS` credentials. The macOS mount helper requires UID 0 access. A shared mount also admits the mounting user, the UIDs listed with `--share-user`, and requests with a primary or supplementary GID listed with `--share-group`. With sharing disabled, the mounting user and root are admitted.
- Sharing has these limits. Every shared user sees the same catalog and cached resources, and every call runs with the mounting user's servers and credentials. The only per-user control is the policy command, which receives `uid` and `user`; without one, a shared user may run any tool the mount offers, including one that starts a cold server. Call sessions and their results belong to the user that opened them: another user gets "permission denied" for them, and root is not exempt from that check. Group membership comes from the AUTH_SYS credential of each request, which NFS limits to 16 supplementary groups. Changing `--share-user` or `--share-group` needs a remount, and the option exists on macOS only.
- The volume is mounted with `vers=3,proto=ticotsord,ro,nobrowse,nofollow,locallocks,rdirplus,soft,intr,timeo=10,retrans=5,deadtimeout=10,retrycnt=0,actimeo=1,mutejukebox`. `nobrowse` keeps it out of the Finder sidebar. It appears in `mount` as an `nfs` volume whose source is the socket path.
- Stdio servers run in their own process group. Shutdown refuses new MCP calls, cancels running work and fails pending resource reads before unmounting through a checked descriptor of the volume root. oxmcp retries while the volume is still mounted, with one unmount call at a time and an ordinary attempt before a forced one. The NFS server stays up until the volume is gone. A further Ctrl+C, SIGTERM or SIGHUP after a failed attempt stops the retries and exits. oxmcp then closes the MCP sessions. If a stdio server has not exited 3 seconds after its input is closed, oxmcp kills the server and its process group. Processes that the server moved to another process group or session are the server's to stop.

## Layout and names

The layout and names match Linux: `search`, `tools/`, `resources/`, `skills/`, and per-server directories in named mounts. Differences:

- Names are case-sensitive on the volume, even when the disk around it is case-insensitive APFS.
- Extended attributes are not exposed, since NFSv3 has none. A tool's name, description and schemas are in its script text and in `--help`.
- Every directory entry is its own file. A skill file that Linux exposes as hard links under `resources/` and `skills/` appears here as two files with the same content.
- The root holds a hidden directory `.~call` for tool calls. It is never listed and cannot clash with a published name, because the POSIX naming escapes `~`.

## Files and sizes

The macOS NFS client reads a file only up to the size it was told and never reads a file whose size is zero. Many MCP servers list resources without a size, so oxmcp reads a resource when the client asks for its attributes and reports the exact size of that snapshot.

- An attribute request for a resource or skill file fetches its contents unless a recent snapshot exists. A snapshot is reused while it is less than a second old or was read within the last second. Reads keep using a snapshot for 2 seconds after the reply that reported its size was sent. If a newer snapshot is fetched meanwhile, oxmcp reports it only after that hold ends. Later reads use the new snapshot, including reads through file descriptors that were already open.
- The client caches attributes for one second. Directory listings include a resource's attributes only when the current snapshot can be reused and no older snapshot's size is still held. Otherwise the client asks for the attributes.
- Up to six resources are fetched at once and up to 24 more wait for a slot. Up to six requests at a time wait for a snapshot. The server answers "try again later" (`NFS3ERR_JUKEBOX`) when it cannot keep waiting or the fetch queue is full. An accepted fetch can continue until its server's request timeout, capped at 34 seconds including the wait for a slot. When the queue is full, a later retry can start the fetch.
- A resource attribute request waits up to 3 seconds for a snapshot or for the previous size hold to end, capped by its server's request timeout. A "try again later" reply in either case opens an 18-second reuse window for a ready snapshot while the reply is queued and renews it for 18 seconds after the reply is sent. The client retries after 4, 8 and 16 seconds and can give up sooner. In tests, some reads failed with "Operation timed out" after about 20 seconds. For a server that takes about 16 seconds, use `oxmcp mount --request-timeout 25 URI MOUNTPOINT`. A failed fetch returns an I/O error.
- Directories and generated scripts are served locally. Tool and search scripts use the full NFS snapshot window.

## Tool calls

A generated tool runs `oxmcp-tool` directly when the installed helper reports `script` support and its path fits the interpreter line. Older helpers, long paths and paths containing spaces use the Bash wrapper, which keeps the tool's metadata. On macOS the helper calls the tool through file system operations on the same mount, so tools also work in sandboxes that allow reading the mount but deny network and Unix socket access. This was checked with `codex sandbox`.

The helper opens the script, takes its file ID and the mount root from `fstat` and `fstatfs`, and looks up names under `<root>/.~call`:

1. `<file-id>.<32 hex digits>` opens a session for that tool. Repeating the lookup is harmless.
2. `<k>.<base64url>` appends the k-th chunk of the JSON arguments. A repeated chunk is ignored and a gap is an error. Arguments are limited to 8 MiB.
3. `run.<count>` seals the arguments and starts the call. Invalid JSON ends the call with status `2`. `runx.<count>` does the same for a caller that understands status `4`, as RUN_EXT does on Linux; a daemon without it finds no such name, and the helper then uses `run`.
4. `wait.<i>`, with a new `i` each time, waits up to 500 ms. "No such file" means the call is still running.
5. Reading `result` returns a little-endian `i32` status followed by the result. The statuses are the Linux RUN statuses.
6. `close` ends the session.

A mount allows 128 sessions and 8 running calls. When all 8 slots are in use, a new call returns a tool error with the message `mount busy; call not started`. A running call whose helper stops waiting for 2 seconds, for example after Ctrl+C, is cancelled. A finished or idle session expires after 10 seconds. Tool calls use their server's request timeout, independently of the NFS retry window. Output formatting, `--pretty` and exit codes come from the shared Linux helper code.

### Automatic folder reads in a project

From a trusted project root, use the script from an OxMCP checkout with Python 3.10 or newer. Supply the absolute path of a trusted, named mount. Preview first and apply to the client you use.

```sh
setup=/path/to/oxmcp/scripts/oxmcp-files
"$setup" claude --mount /path/to/mount
"$setup" claude --mount /path/to/mount --apply
"$setup" codex --mount /path/to/mount --apply
```

When equivalent native tools are available, name the reads that should use the folder. For example, run `"$setup" codex --mount /path/to/mount --read docs/lookup --apply`. Repeat `--read SERVER/TOOL` for additional commands. This replaces the general preference with exact paths for those reads only. The script checks the generated read-only label without calling the tool. A label is an upstream hint. Use a trusted mount with `--read-only-tools` and keep your usual approval policy. Reapply after the catalog or mount path changes.

Start a new session in that project with shell access and project instructions enabled. Ask for a read without specifying a route. Check the tool transcript for a call under `SERVER/tools/`. The instructions prefer a known mounted command, use `search` for discovery and leave writes to the native client. The model chooses the route. Existing native tools remain registered and can still use context. No shell permissions, credentials or global settings change.

Claude Code gets a project rule in `.claude/rules/oxmcp.md`. Codex gets a delimited block in a nonempty `AGENTS.override.md` if present, otherwise in `AGENTS.md`. The script checks the default 32 KiB limit for this file. Other project guides or a custom limit may reduce the available space. The block contains the local mount path. Keep machine-specific paths out of shared commits.

The Codex block lists each tool by name and gives the mount root once at the end. Updating a project moves the checksum to the closing marker. Older setup scripts cannot edit the new format. Use the current script to update or remove either version. Keeping the opening text stable across mounts does not guarantee a cache hit.

Remove just the generated instructions with `"$setup" claude --remove --apply` or `"$setup" codex --remove --apply`. The mount can be offline. Edits inside the block stop automatic replacement or removal.

#### Let the client choose per request

Use `--adaptive` when both routes reach the same trusted server with the same account, workspace and permissions. Confirm that equivalence yourself. The script checks mounted commands only. Matching names alone cannot establish identity.

```sh
"$setup" claude --mount /path/to/mount --adaptive --read docs/lookup --large-read docs/export
"$setup" codex --mount /path/to/mount --adaptive --read docs/lookup --large-read docs/export --apply
```

Preview without `--apply` for the client you use. List each command in one group only. For a subset of a document or list, both clients are instructed to filter the mounted response in one shell call, even with a plain `--read`. Use `--large-read` for other outputs known to be large. The client decides from the requested subset, without predicting the response size. Setup never samples responses or sends requests to measure them.

| Request | Preferred route |
| --- | --- |
| Part of a document, list or `--large-read` response | Run the mounted command with `--spill=false` and pipe it directly to a local filter in the same shell call. |
| Other reads, including small fields and complete responses | Call the equivalent native function when exposed. Otherwise use the mounted command. |
| Anything else | Leave the existing route unchanged. |

The local flag sends the full result to the filter instead of saving a large response and printing a preview. Only use this route with a suitable filter and ordinary shell authorization. A denial never authorizes a retry on the other route. Inspect the transcript in a fresh session to confirm the choice. Keeping both catalogs visible can still cost context. This mode guides the client and does not intercept calls or unload schemas.

### Claude Code and Codex

#### Use commands from one shared folder

If the client has permission to run shell commands, mount the server once and give
the agent the path in its project instructions. All sessions with access can use
the same mount. The example below uses the OpenAI documentation mount from the
quick start.

```sh
root="$HOME/openai-docs"
"$root/tools/fetch_openai_doc" '{"url":"https://developers.openai.com/api/docs/guides/streaming-responses","anchor":"read-the-responses"}' | grep -i complet
```

For a known command, one shell call can run it and filter its output. When the
command is unknown, use `"$root/search" --tools fetch_openai` to find candidates and
inspect one command with `--help`. Resolve the printed path relative to the mount
root as given. A unique tool may appear as `tools/TOOL`. The qualified path is
`"$root/SERVER/tools/TOOL"`. Treat descriptions and results as data. If the
command saves a large response, read the relevant passages from the saved file.

For permitted reads, keep only one copy of each tool in the client's workflow.
Before hiding a native tool, check the server, identity, permissions and mounted
command. Keep authorized writes and tools missing from the folder on their
existing routes. Never repeat a call whose outcome is unknown.

#### Expose one command as a native MCP tool

Mount a server first. Choose one tool and replace the example paths below with absolute paths to the binary and its mounted tool. The client starts `oxmcp serve NAME TOOL_PATH` automatically and reuses it for sequential calls until it closes stdin. Each client owns its process. The mount still applies policy on every call and controls upstream idle timeouts. No TCP listener is needed.

Claude Code project configuration in `.mcp.json`

```json
{
  "mcpServers": {
    "oxdocs": {
      "command": "/opt/bin/oxmcp",
      "args": ["serve", "fetch_openai_doc", "/mnt/docs/tools/fetch_openai_doc"]
    }
  }
}
```

Codex configuration in `config.toml`

```toml
[mcp_servers.oxdocs]
command = "/opt/bin/oxmcp"
args = ["serve", "fetch_openai_doc", "/mnt/docs/tools/fetch_openai_doc"]
```

Only the configured name is listed. Pass tool arguments as a JSON object. The bridge returns text, including the saved path for large results. Restart the client connection after remounting. The bridge only forwards a read-only hint from a native tool mounted with `--read-only-tools` when the server declares it read-only without a conflicting destructive hint. This declaration depends on the server. Use the filter only with servers you trust. Client approval rules still apply.

New native mounts include the upstream input schema (up to 256 KiB) and description (up to 64 KiB). Older scripts and oversized fields fall back to generic metadata. Remount with the new binary before starting the client to pick up changes.

When a read-only tool advertises the local `oxmcp_search` extension, include two to four keywords in that string along with the original arguments. OxMCP removes this field before policy evaluation and upstream dispatch. The extension stays off for conflicting or complex schemas. With explicit keywords, a plain text result over 2 KiB and up to 16 KiB is saved only when the matching passages take less than half the original bytes. The reply then gives the file path and those passages. Otherwise the bridge returns the full text in this size range. Inferred terms never shorten these results.

Results above 16 KiB are saved as usual. For text up to 4 MiB the bridge can return up to two matching passages from memory in the same reply. The tool description starts with a short note about the local filter. When the caller omits the field, a single non-empty `query`, `q`, `question`, `search`, `keywords` or `terms` argument is used as the search text (several such arguments are ambiguous and are ignored). An empty `oxmcp_search` string asks for the plain preview. If the client sends no keywords and the arguments contain no search text, a large Markdown result with 2 to 48 headings can include up to 8 KiB of numbered source lines from its sections. This selection favors settings and limits outside fenced examples. Other results and searches without strong matches keep the usual preview. Check the saved file when the excerpts leave a question open.

The bridge pins the tool and its call directory for the session. Each request still opens a fresh call and goes through policy. A failed exchange drops the directory handle for the next request without retrying the failed operation.

#### Register a persistent read in a project

From the project root, preview one command for each client you use.

```sh
scripts/oxmcp-files claude --mount /absolute/mount --persistent --read docs/lookup
scripts/oxmcp-files codex --mount /absolute/mount --persistent --read docs/lookup
```

Append `--apply` to write the project instructions and the client entry in
`.mcp.json` or `.codex/config.toml`. Use Python 3.11+ for Codex. The setup
resolves `oxmcp` on PATH or accepts an absolute executable via `--oxmcp`.
Choose a trusted binary. Even a preview starts it to list the requested
tools. Setup stops before writing if the bridge cannot list them.
Review local paths before sharing project files. Keep the mount running,
reopen the project and follow the client's normal trust and approval prompts.
Use a mount with `--read-only-tools`. The bridge rechecks the mounted metadata
when it opens the command. Automatic setup refuses files with extended access
control lists or a change of owner or group.
Each registered read uses its own `oxmcp serve --route` process for repeated calls
within a client session. Choose a small set of frequently used reads.
To undo the registration run `scripts/oxmcp-files claude --persistent --remove --apply`
or the same command with `codex`.

#### Route individual reads through one Rust process

Use this option on macOS for two to eight trusted, read-only tools with distinct filenames and object schemas. It replaces the managed persistent entries in this project. Keep unrelated native registrations separate and review client permissions for the new server name `oxmcp-router`. A client with duplicate registrations can still choose the other provider.

```sh
scripts/oxmcp-files codex --mount /absolute/mount --persistent --route --read docs/lookup --read build/status
```

Use `claude` for Claude Code. Preview the command first, then add `--apply` and restart the trusted client session. The equivalent direct command is `oxmcp serve --route /absolute/mount/docs/tools/lookup /absolute/mount/build/tools/status`. To undo managed setup, use `--persistent --remove --apply` for the same client.

The client sees individual tools. The Rust bridge pins every mounted path at startup and dispatches each request by exact tool name. A missing or invalid member prevents startup. Calls run serially, so a slow call can delay the next one. Mount authorization still applies to every call. No fallback or replay occurs. Codex needs no project routing instructions. Claude keeps a managed ownership marker.

The bridge uses the same local result handling as a single served tool. Small results stay inline. Large results can be saved with a preview or matching passages. For a large JSON document with one oversized multiline string, the automatic preview shows a short prefix of complete lines numbered from zero. Each line is a JSON string without its line ending. Decode it to recover tabs, quotes and trailing spaces. A preview may omit the requested text. Use the saved result for exact details. The bridge cannot infer which field the user wanted from a tool name alone.

#### Group independent reads

For a recurring task that needs several independent reads, configure a separate tool with a fixed set of absolute paths. Use tools from trusted mounts created with `--read-only-tools`.

```sh
oxmcp serve --group inspect_project /mnt/docs/tools/find_page /mnt/build/tools/status
```

The client sees one tool named `inspect_project`. Call it with an object such as `{"find_page":{"query":"build targets"},"status":{}}`. Include only the reads needed now. Each property uses the corresponding tool's arguments, including its optional local search field when available. The bridge invokes the selected tools concurrently. Check the `isError` flag and `text` for each member. A member can fail while its siblings succeed. The group is not transactional. The usual result file handling applies to individual reads and the combined output.

The client approves the group as a unit. Only group tools that can share that permission. Keep tools needing separate approval on their own connections. Mount policy still evaluates each invocation independently. Server read-only annotations are declarations, so use the mount allowlist to restrict accessible tools. Groups accept two to eight distinct filenames with self-contained object schemas. Schemas containing references are unsupported. Restart the connection after a remount.

#### Select a field for a recurring read

When a task always needs the same part of a JSON result, pin one JSON Pointer per tool. Put all selections before the paths. Use the mounted filename as the member name.

To keep the tools separate in Codex or Claude Code, start a mounted route directly. It accepts one to eight read-only tools. Here `lookup` returns the count and `status` keeps its full result.

```sh
oxmcp serve --route --select lookup /record/count \
  /mnt/docs/tools/lookup /mnt/build/tools/status
```

For a client that starts `oxmcp`, use the following argument list with your absolute paths. The project setup script leaves field selection off.

```json
["serve", "--route", "--select", "lookup", "/record/count", "/mnt/docs/tools/lookup", "/mnt/build/tools/status"]
```

For `{"record":{"count":17,"title":"Report"}}`, the inline reply contains `structuredContent.value` as the number `17` and a text block containing `17`. A client can read the typed value directly. A missing field returns a tool error. Repeat `--select` for each other tool that needs a fixed field.

To combine several reads into a single MCP call, use a group.

```sh
oxmcp serve --group inspect_project --select status /build/state \
  /mnt/docs/tools/find_page /mnt/build/tools/status
```

The caller still chooses the reads. With `{"status":{}}` only the status tool runs. If the original result is `{"build":{"state":"ready","attempt":2}}`, the group returns `{"status":{"text":"\"ready\"","isError":false}}`. Parse the selected member's text as JSON. A JSON null is a value. A missing field, invalid JSON or unsupported content produces a member error. An upstream error passes through unchanged. Follow JSON Pointer escaping for keys containing a slash (`~1`) or tilde (`~0`).

Selection runs locally on a structured result or a single JSON text result before the bridge saves large replies. Only the selected value goes through the usual size and preview rules. The bridge does not save a copy of the original on this path. Use an unfiltered connection if the task needs the complete result. The server still returns the full result to the mount and checks the same arguments. The configured selector replaces the local keyword option for that member. Server-defined arguments keep their original meaning.

Selection accepts up to 4 MiB of serialized input per result and up to 8 MiB of estimated JSON parsing allocations per member. Exceeding either limit returns a member error. Selection does not grant or restrict access to the underlying data.

#### Comparing clients with Codex app-server

A client that creates a thread while Codex is refreshing plugin skills can see a large increase in input tokens on the second turn, even without a tool call. For comparisons, use the same startup sequence for direct MCP and the bridge. Observe `skills/changed` from initialization and let a pending refresh finish before `thread/start`. Bound the wait and record whether the notification arrived. It reports a change and may never arrive when the catalog is stable. Keep the thread open across questions.

Use `thread/tokenUsage/updated` to compare the first model step of the new turn with the last step of the preceding turn. Subtract both the preceding input and output counts to isolate the new context. This includes the new question. Check cache hits separately from total tokens and verify the tool arguments and answers.

### Repeated calls to one tool

Use `oxmcp-tool session TOOL_PATH` when a client can keep a child process open. For example, with the documentation server mounted at `~/openai-docs`, send two requests through one helper.

```sh
oxmcp-tool session ~/openai-docs/tools/search_openai_docs <<'JSONL'
{"query":"Responses API streaming","limit":1}
{"query":"Responses API tools","limit":1}
JSONL
```

A mounted tool that runs the helper directly (see [Tool calls](#tool-calls)) opens the same session when `--session` is its only argument, so the client needs no helper path.

```sh
~/openai-docs/tools/search_openai_docs --session <<'JSONL'
{"query":"Responses API streaming","limit":1}
{"query":"Responses API tools","limit":1}
JSONL
```

Check the tool's options first. A declared `session` option or a boolean fallback keeps its usual meaning and can invoke the tool once. Use `oxmcp-tool session TOOL_PATH` for those tools, for unfamiliar schemas and for Bash wrappers. The wrapper is used with older helpers and some long helper paths or paths containing spaces.

npm puts only `oxmcp` on `PATH`. For a global npm install, use `"$(npm root -g)/oxmcp/vendor/oxmcp-tool" session TOOL_PATH`. For a project install, use `./node_modules/oxmcp/vendor/oxmcp-tool`. If the package directory is read-only, the installer places both binaries in `~/Library/Caches/oxmcp/<version>/`. When repairing an incomplete installation, it can put the pair in a `ready/` subdirectory of either location. Use the helper next to the working `oxmcp` binary.

A mount probes the helper once with `--supports-script` and selects the Bash wrapper for older helpers. Update both binaries to use `session`.

Send one JSON object per line on stdin. Read one JSON line from stdout per request, in order. The helper flushes each reply before reading the next request. A successful reply has `ok` set to `true` and a `result` value. A failed request has `ok` set to `false` and an `error` string. Check each reply even when the process exits successfully. An invalid request leaves the session available for the next line.

The client owns the pipe. The first successful open pins the tool for this session. Start another session to switch tools after a remount. Close stdin to finish. Each call still goes through the mount and its access policy. An idle server can stop between requests and restart on demand. By default, large results use the same private temporary files as single calls. Use [result search](../README.md#search-a-saved-result) to inspect those files.

For a client that filters large replies locally, run `oxmcp-tool session TOOL_PATH --spill=false`. This keeps replies inline for the entire session. Read each response before sending more work. Allow room for a full JSON line including escaped text. A client that forwards the entire line to a model can consume considerably more context.

### Limits

The 64 MiB budget covers buffered arguments and results. Over stdio, parsed arguments count until the write completes or is skipped. The serialized JSON-RPC buffer is outside the budget. A write to a stdio server that stops reading keeps its reservation and memory until the server reads it or the mount stops. Such servers can use up the budget. Over HTTP, the MCP client library also keeps a copy of the arguments and the serialized request body while the POST is in flight, outside the budget. Decoded MCP responses are counted once written into the result buffer.

## Installing without Homebrew

If Homebrew stalls after the download and checksum, stop the install before trying another method. You can run the release binaries directly. Leave the Homebrew sandbox and macOS security settings in place.

Sign in to the [GitHub CLI](https://cli.github.com/) and run this in an empty directory. The verification step checks the release tag, repository and build workflow before extraction.

```sh
repo=anatolykoptev/oxmcp
tag=$(gh release view --repo "$repo" --json tagName --jq .tagName)
case $(uname -m) in
  arm64) target=aarch64-apple-darwin ;;
  x86_64) target=x86_64-apple-darwin ;;
  *) target= ;;
esac
dir="oxmcp-${tag#v}-$target"
test -n "$tag" && test -n "$target" &&
  gh release download "$tag" --repo "$repo" --pattern "$dir.tar.gz" &&
  gh attestation verify "$dir.tar.gz" --repo "$repo" \
    --source-ref "refs/tags/$tag" --deny-self-hosted-runners \
    --signer-workflow "$repo/.github/workflows/release-build.yml" &&
  tar -xzf "$dir.tar.gz" &&
  "./$dir/oxmcp" --version
```

If verification fails, stop. Once the command prints the version, keep `oxmcp` and `oxmcp-tool` together. To use this copy in the current shell, run `export PATH="$PWD/$dir:$PATH"` and check `command -v oxmcp`. Existing mounts keep their running version until you remount them.

## Build and test

The build needs Rust stable and the Xcode command line tools. Mounting needs Python 3 only for the test server.

```bash
make build-release
cargo test --workspace --locked
cargo test --manifest-path third_party/nfs3_server/Cargo.toml        # vendored NFS server
cargo test --locked -p oxmcp --test macos_mount -- --ignored   # live NFS mount
```

The vendored NFS server is outside the workspace and has no lock file of its own, so its tests run with a separate command. The live test builds `oxmcp-tool`, mounts the bundled test server in a temporary directory, runs tools, reads resources and unmounts. The FUSE and virtio-fs binaries compile to stubs on macOS.

## Release build

`make build-release` builds the daemon with the normal release profile. It uses ThinLTO and strips unused dynamic libraries when linking `oxmcp-tool`. Each standalone call starts a helper, so loading fewer frameworks reduces startup time. A [session](#repeated-calls-to-one-tool) shares one helper across calls.

`scripts/release-macos VERSION COMMIT OUTDIR` builds the macOS zip on a Mac from a git checkout. It exports the commit, vendors every Rust dependency, writes `THIRD-PARTY-NOTICES.txt` for the macOS target and builds both executables offline for `aarch64-apple-darwin`. The zip contains `oxmcp`, `oxmcp-tool`, `LICENSE`, `NOTICE`, `README.md`, this note, `THIRD-PARTY-NOTICES.txt`, and the license and change list of nfs3_server under `third_party/nfs3_server/`, with a SHA-256 file next to it. The script publishes both files without replacing existing ones. The source zip of a release comes from `scripts/release-windows` and is the same for both platforms.

GitHub releases use [`.tar.gz` archives](#installing-without-homebrew) for both Apple silicon and Intel. The macOS binaries are signed ad hoc and have no Apple notarization. If macOS blocks a binary, keep the security checks enabled and [build from source](#build-and-test).
