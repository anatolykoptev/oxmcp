<!-- Modified in OxMCP. -->
# OxMCP on Linux

On Linux `oxmcp` mounts with FUSE, and `oxmcp-virtiofs` serves a guest over vhost-user virtio-fs. The file layout, the tool commands and the mount options described here also apply on macOS and Windows, except where [macOS](macos.md) or [Windows](windows.md) says otherwise. Authentication, tool filters and the call policy are in [Security](security.md).

## Build

To build from source on Linux, use stable Rust and Cargo. The TLS backend needs a C compiler, `pkg-config`, and OpenSSL development headers. Run the build from the repository root.

```sh
cargo build --workspace --locked --release
```

The binaries are `target/release/oxmcp` (local mounts on Linux, macOS and Windows), `target/release/oxmcp-virtiofs` (VM backend, Linux), and `target/release/oxmcp-tool` (guest helper).

## Examples

To try the FUSE adapter on a Linux host, run the single-server demo. It mounts the bundled Python fixture, reads a resource and a skill, invokes a tool, and unmounts on exit.

```sh
./examples/fuse-single/run.sh
```

| Adapter | One MCP server | Multiple MCP servers |
| --- | --- | --- |
| FUSE | [fuse-single](../examples/fuse-single/README.md) | [fuse-multi](../examples/fuse-multi/README.md) |
| QEMU virtio-fs | [qemu-single](../examples/qemu-single/README.md) | [qemu-multi](../examples/qemu-multi/README.md) |

## Mount with FUSE

For an unprivileged mount, the user needs access to `/dev/fuse` and the FUSE 3 `fusermount3` helper. The mounted tool scripts use Bash. The commands below use `oxmcp` from your `PATH`; after a source build it is `target/release/oxmcp`.

```bash
mkdir -p /tmp/openai-docs
oxmcp mount https://developers.openai.com/mcp /tmp/openai-docs
```

The mount runs in the foreground. In another terminal, read the tool's manual, run a search, and unmount it.

```bash
ls /tmp/openai-docs/tools
/tmp/openai-docs/tools/list_api_endpoints --help
/tmp/openai-docs/tools/list_api_endpoints
/tmp/openai-docs/tools/search_openai_docs --pretty --query 'Responses API streaming' --limit=1
fusermount3 -u -- /tmp/openai-docs
```

This example uses the public documentation server. [OpenAI Docs MCP](https://developers.openai.com/learn/docs-mcp)

For a server that needs a bearer token, see [Security](security.md#bearer-tokens).

| Server | Arguments after `mount` |
| --- | --- |
| Streamable HTTP, including request-scoped SSE | `https://host.example/mcp /tmp/mcp` |
| Local stdio, including authenticated bridges | `stdio:// /tmp/mcp -- program arg1 arg2` |
| Concrete resource from a template or an unlisted URI | `https://host.example/mcp /tmp/mcp --resource 'records://team/42'` |

### Mount multiple servers

```bash
mkdir -p /tmp/mcp
oxmcp mount /tmp/mcp \
  --server docs https://developers.openai.com/mcp \
  --server local stdio:// --command /path/to/mcp-server
```

The client first sends `server/discover` and falls back to `initialize` after 10 seconds without a reply. If a stdio server then rejects `initialize` with an error for that request, the client waits up to 30 seconds for the outstanding `server/discover` reply. A successful reply establishes the session on the same connection within the 120-second connection deadline. A server that lists or answers only older protocol versions, back to 2024-11-05, is mounted at the newest version it shares with the client. A server that answers a version the client does not know is refused, and the error names that version and the supported ones.

Put `--request-timeout SECONDS` directly after `mount` in either form, after the mountpoint in the single-server form, before `--` for a stdio server, or between the mountpoint and the first `--server` in the named form. It sets the deadline for each resource read and tool call. In the named form, the same option among a server's options, before `--command`, sets the deadline for that server only. The default is 5 seconds, fractional values are accepted and the most is 3600; a larger value is rejected, so a typo cannot mean "never". `--tool-timeout` is a deprecated alias of the same flag (see the [README](../README.md#mount-options)). Resource subscriptions keep a fixed 5-second deadline.

Put `--cache-dir DIR` directly after `mount` in either form to store each server's catalog under `DIR`. By default the first mount starts the server, lists its catalog and records that catalog. [Start servers on demand](#starting-servers-on-demand) to defer that first listing. Every later mount of the same command line (same URI, program, arguments and working directory) is a warm mount: it lists the recorded tools, resources and skills without starting or connecting to the server, and the server starts on the first tool call or resource read. Calls that arrive together share one start. The request timeout covers the wait for the start and the request together: a call that runs out of time while the server is still starting fails with `request timed out`, and the start carries on for the other callers. A failed start answers that call with `server not running` and the reason, and the next call tries again, with no delay. A call that the policy program denies never starts the server, and a call whose handle closes while the server is starting returns at once without being sent; the start itself carries on for the other callers. If the server exits later, the next call starts it again. When an HTTP connection is refused, the error shows the server name and origin without the URL path or query.

Before each call, OxMCP fetches the selected server’s paginated tool list and verifies the [mounted definition](security.md). The check and the call share a deadline. Browsing the directory can [refresh names](#live-tool-lists) in the background. The live session’s `status` row identifies the most recent tool blocked by a changed, missing or ambiguous definition. It flags a description change explicitly. Review a fresh catalog before trying again.

A separate background check of the full catalog starts after the first call or resource read on a warm connection finishes and no other call is running. It saves the new catalog for the next mount and applies [tool name changes](#live-tool-lists) to the current one. The detail column of `status` reports `catalog changed: remount to apply` for changes that still need a remount. If an idle timeout stops that server, the warning stays on its `cold` row until the next start or remount. Page cursors and page sizes do not count as changes. Before it replaces the saved catalog, the check builds the namespace the way a mount does, search index included. If that fails, the check fails, or it exceeds the catalog budget, the previous catalog stays on disk and the detail reports the failure. A stop waits for a cache write already begun, and a stopped session writes nothing. In a mount of several servers the other servers' catalogs are not rebuilt. Instead each changed catalog takes its whole size, in bytes and in projected nodes, from what the mount had left when it began, one server at a time and less what the other servers' changed catalogs took before it. The size counted is that of the catalog replayed as the next mount will replay it, so it includes pagination cursors, which the comparison for changes ignores. A cache file that already holds the fetched catalog is left alone and its reservations do not change. A reservation is only lowered once the file has been replaced. Servers of one mount that read the same cache file replace it once: each takes its share in its own projection first, one at a time per file, and if any of them cannot, or the write fails, none keeps what it took and the file is kept as it was. A large catalog may therefore stay out until the next mount without a warm cache. The check starts only after the call that started the server has finished, and a replaced connection leaves the check to its successor.

On a warm mount, reading `search`, a tool script or `status` leaves the servers asleep. Unmounting stops the servers that started. A different command line has a different catalog and mounts like a first mount. A server that sends a bearer token (`--bearer-token-env`, `--bearer-token-file`, `--bearer-token-command` or the default token variable) records its catalog with a keyed digest of the token that every request carried: HMAC-SHA256 under a random key that lives in the cache directory as `credential.key` (mode 0600); the token itself is never written. A warm mount replays the record only when the token it would send now has the same digest, so it reads the token file or runs the token command once at mount. Otherwise the server starts at mount, as it does without a cache. That covers a rotated token, a token that cannot be read, a key file that others can read, a token that changed while the catalog was being discovered, and any HTTP 401 or 403 answer while the server starts, whatever its body. Such an answer also removes the recorded catalog, so a token that the server revokes without changing it stops replaying at the first call after a warm mount. The check after the first connection binds its result the same way: it saves the catalog under the digest of the one token its requests carried, saves nothing when they carried more than one, and removes the saved catalog when the server answered any of them with 401 or 403. The background retry of a server that failed at mount binds the catalog it finds the same way. A replay lists what the server showed that same token when it was recorded; if the server narrows what the token may see without changing the token, `status` reports the change after the first call and the next mount lists the narrower catalog, although the server checks every call either way. A URL with credentials or a query string keeps no catalog, and neither does a bearer-token server on Windows, which cannot keep the key file private. A failed start with no usable record leaves the directory empty. Without the option the mount uses the operating system's cache directory (`$XDG_CACHE_HOME/oxmcp/catalog`, else `~/.cache/oxmcp/catalog`; on macOS `~/Library/Caches/oxmcp/catalog`).

Put `--idle-timeout SECONDS` in the same places as `--request-timeout` to stop a `stdio://` server that the mount started after it has had no tool call or resource read for that long. A call that is still running keeps the server, and so does the background catalog check, until it ends. Fractional values are accepted, the most is 86400, and 0 or no option never stops it. Among a named server's options, before `--command`, the option overrides the mount default for that server only; on an HTTP server it is an error, and a mount default does not apply to HTTP servers, which the mount does not own. The next call starts the server again, as on a warm mount, and `status` shows `cold` in between. An idle stop closes the server's input and waits up to 3 seconds for it to exit, then kills its whole process group. On Linux a stdio server gets a process group of its own only when its effective idle timeout is above 0; without it, unmounting stops the server alone and leaves any program it started running. State that lives in the server process, such as a browser session or a subscription, is lost, so set the option only for servers that keep none. The mount cannot tell which processes in the group are applications with windows, so do not set it for a server that opens a browser or another desktop program, which the stop would kill with the server. For a server with an idle timeout, a signal sent to the mount's own process group, such as Ctrl+C in the terminal, no longer reaches the server directly: the mount stops it at shutdown. If the mount is killed with SIGKILL, the server is left to exit on its own when its input closes.

Repeat `--server NAME URI` to add a server. Put its `--resource URI`, its [token option](security.md#bearer-tokens), its [tool filters](security.md#tool-filters), its `--request-timeout SECONDS` and its `--idle-timeout SECONDS` before `--command`. For stdio, `--command` takes the program and its arguments up to the next `--server`.

The example exposes `docs/tools/` and the namespaces provided by `local/`. The mount also provides merged `tools/`, `resources/`, and `skills/` directories wherever there are entries. Unique names keep their paths. If two servers both have a tool named `search`, the merged directory exposes `tools/docs:search` and `tools/local:search`. Resources collide at the same relative path. Skill directory collisions receive the prefix on the directory, so each skill keeps its own `SKILL.md` and supporting files. A server named `search`, `status`, `tools`, `resources`, or `skills` gets a `~server-` prefix on its top-level directory.

A server that fails to start (a missing program, a refused connection, a failed handshake or discovery, an unusable token) does not stop the mount. Its directory is empty and the other servers work. `search`, `status`, `tools`, `resources` and `skills` are reserved at the root. Read `status` to see why: one line per server, `name`, `state`, the time of the state in UTC and the detail, separated by tabs. A single unnamed server is listed as `-`. The state is `ready` while connected, `cold` on a warm mount before its first call (no detail), `starting` and `stopping` while it changes, and `failed` with the error after a start that failed. If an established connection closes, `status` shows `failed` with `connection closed`. The server process may still be running. When the mount already has a catalog, the next call reconnects to the server. A server that failed at mount without a catalog has an empty directory and nothing to call, so the mount retries its discovery in the background: after 1 second, then after twice as long each time, up to every 60 seconds, until it succeeds or the mount stops. The first access to the server's directory retries at once, once; a lookup or a stat of the directory counts, so `ls -l` of the mount root does. A single unnamed server has the mount root as its directory, so mounting itself is that access and its first retry follows immediately. `status` shows `failed` with the latest error and `(next retry TIME)` at the end of the detail, and `starting` while an attempt runs. A retry sends no tool call: it only lists the catalog again. When it succeeds, the server is `ready` and its tools, resources and skills appear in its directory, with no remount, and are cached like a first mount. Inodes that already exist keep their numbers, and `search` lists the new names. A name that `tools`, `resources` or `skills` already hold keeps its owner; the recovered server's entry appears there as `server:name` (a fresh mount prefixes both). The server's own directory always has the plain name. On macOS the NFS client caches file attributes, so a change of state can show in `status` a few seconds late. A mistake in the command line, such as a missing name or an unsupported URI scheme, still stops `oxmcp mount` with a nonzero exit.

To run the mount as a service, restart it only on failure, with a pause between tries:

```ini
[Unit]
StartLimitIntervalSec=300
StartLimitBurst=5

[Service]
ExecStart=oxmcp mount ...
Restart=on-failure
RestartSec=10
```

A mistake in the command line then stops after five tries.

## Return one field to an MCP client

If a tool returns an entire report and the client needs only its count, start a read-only route. The server still returns the full report to the mount. OxMCP extracts the requested field locally before sending the result to the client.

For a working example, run these commands from the repository root. Leave the mount running in the first terminal.

```sh
mkdir -p /tmp/oxmcp-reads
oxmcp mount /tmp/oxmcp-reads \
  --server docs stdio:// --read-only-tools \
  --command python3 "$PWD/tests/mcp_server.py" --tools-only
```

In another terminal, send a call to the mounted fixture.

```sh
printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"lookup","arguments":{"foo":17,"value":"extra data"}}}' | \
  oxmcp serve --route --select lookup /foo /tmp/oxmcp-reads/docs/tools/lookup
```

The result contains `structuredContent.value` as the number `17` and a text block containing `17`. A missing field returns a tool error. For Claude Code or Codex, set the command to the absolute path of `oxmcp` and use these arguments.

```json
["serve", "--route", "--select", "lookup", "/foo", "/tmp/oxmcp-reads/docs/tools/lookup"]
```

Choose one to eight distinct mounted filenames. Put each `--select NAME POINTER` before the absolute paths. Tools without a selector keep their usual result. The [selection limits](macos.md#select-a-field-for-a-recurring-read) apply on both platforms. The project setup script supports `--persistent` on Linux and leaves selection off.

Use a FUSE mount created by the updated binary with `--read-only-tools` set on each selected server. Restart older mounts to load the tool metadata. Linux needs `/proc/self/fd` to open a fresh handle to the same tool for each call. To unmount the example, run `fusermount3 -u /tmp/oxmcp-reads` after stopping the client.

For [persistent client setup](macos.md#register-a-persistent-read-in-a-project), use a trusted `oxmcp` on PATH or give its absolute path with `--oxmcp`. Even a preview starts the chosen binary to check the tool list. It calls no tools.

## Serve a virtio-fs share

Install the `oxmcp-tool` binary and Bash inside the Linux guest for executable tool and search scripts. On the host, run the virtio-fs backend with that guest binary's path and a socket in a private runtime directory.

```bash
socket="$XDG_RUNTIME_DIR/oxmcp.sock"
oxmcp-virtiofs \
  --guest-helper /usr/local/bin/oxmcp-tool --uid 1000 --gid 1000 \
  https://developers.openai.com/mcp "$socket"
```

Pass the socket to a VMM's vhost-user virtio-fs device. For QEMU, these options add the device with the tag `oxmcp` to a VM configured with 2 GiB of RAM. Adjust the guest UID, GID, and memory size to fit your VM.

```text
-object memory-backend-memfd,id=mem,size=2G,share=on
-machine memory-backend=mem
-chardev socket,id=oxmcp,path=/path/to/oxmcp.sock
-device vhost-user-fs-pci,chardev=oxmcp,tag=oxmcp
```

Inside the guest, run `mount -t virtiofs -o ro oxmcp /mnt/mcp`. The backend uses the same single-server and named-server arguments as the FUSE CLI, with a socket path in place of the mountpoint. The guest UID and GID default to the daemon's effective IDs. A process that can execute the mounted tools can act with the backend's MCP credentials. [QEMU vhost-user backends](https://www.qemu.org/docs/master/system/devices/virtio/vhost-user.html)

Each daemon serves one VMM connection with a high-priority queue and a single request queue. Start a new daemon for a new connection. The guest validation used QEMU with shared memory and an externally managed socket.

For a resource whose size is learned on open, guest programs that use `sendfile` can see the initial zero size until the kernel refreshes its attributes. A direct read, such as `dd if=/mnt/mcp/resources/example`, fetches the bytes immediately.

## Files and names

This section describes the Linux adapters. Windows escaping, metadata and limits are described in [Windows](windows.md), and the macOS differences in [macOS](macos.md).

For a server advertising `foo://a/b/c`, a `demo` skill, and a `do_stuff` tool:

```text
search
resources/foo/a/b/c
resources/skill/demo/SKILL.md
skills/demo/SKILL.md
skills/demo/references/guide.txt
tools/do_stuff
```

- **Resources** use cached bytes on open when available. A text response becomes UTF-8, a blob becomes its decoded bytes, and a multipart reply becomes a JSON array preserving the individual content blocks. An open fd keeps a consistent copy across seeks and partial reads. Until a file is opened, its size comes from the listing, or is zero if the server supplied none.
- **Skills** use the [MCP Skills extension](https://skills.extensions.modelcontextprotocol.io/). The driver follows paginated manifests, verifies advertised SHA-256 digests and sizes on open, and enumerates dynamic skills through `resources/directory/read` where available. Listed `skill://` resources are also visible under `skills/`. An extension-declared skill with another URI scheme lives at `skills/~scheme/<scheme>/…`. All skill files are ordinary, non-executable data.
- **Tools** are executable Bash scripts. Open one as text to read its name, description, and schemas in comments above the executable logic. Pass `--help` to print that information. Invocations write their result to stdout. A tool error or protocol error writes its result to stderr instead and exits with status 1, so stdout stays empty. Invalid input also yields a nonzero exit. In a Bash pipeline such as `tools/list_items | jq`, `set -o pipefail` keeps the tool's failure in the pipeline's exit status.
- **Names** preserve URI scheme, authority, and slash-separated path. Unsafe bytes, a literal percent or tilde, and dot segments use uppercase percent encoding. Empty components use `~empty`. Non-hierarchical URIs use `~opaque`. Query strings and fragments stay on the final component after `~suffix`. If a resource is also a parent (e.g. `foo://a/b` and `foo://a/b/c`), its own bytes live at `resources/foo/a/b/~value`. Overlong components and paths use SHA-256 names. The original URI and tool name are available as xattrs.
- **`status`** is a text file at the root that lists each server, its state (`ready`, `cold`, `starting`, `stopping` or `failed`) and why it failed, if it did. See [Mount multiple servers](#mount-multiple-servers).
- **Discovery** follows pagination. A warm mount checks the recorded names after the first connection. Each of `resources/`, `skills/`, and `tools/` appears when it contains an entry. See [Mount multiple servers](#mount-multiple-servers) for cache and refresh behavior. Repeat `--resource URI` for concrete template instances. Prompts, sampling, interactive elicitation, and interactive OAuth flows have no filesystem mapping.

Discovery reserves space for up to 262,144 projected nodes across all servers in the mount. Each path reserves space for its parent directories and any merged view, so shared prefixes can make the estimate larger than the final inode count. If the catalog exceeds the limit, the mount fails during discovery.

All servers in a mount share a 64 MiB catalog budget. Discovery estimates the size of decoded entries and pagination cursors, and counts filesystem entries, generated tool scripts, and the search index against the same budget. If a server's catalog exceeds the budget, that server fails to start and is listed as failed in `status`. Total process memory can be higher while responses are in flight or temporary data is being built.

### Search the catalog

```bash
/tmp/mcp/search 'streaming'
/tmp/mcp/search --tools 'OpenAPI'
/tmp/mcp/search --resources --skills 'reference'
```

`search` requires every term to be a case-insensitive literal substring of names and advertised descriptions. It prints one line per match, best matches first, as `path<TAB>description`. With no term it lists every entry in scope. Scope flags can be combined, and the default searches all three namespaces. On a multi-server mount it prints paths from the merged views. Skills resolve to their `SKILL.md` files. Search reads the current snapshot locally while connected servers can [refresh tool names](#live-tool-lists) in the background. An empty result succeeds with no output. `cut -f1` gives paths only.

### Tool arguments

Each tool's embedded help is limited to 64 KiB. If detailed help exceeds the limit, `--help` shows a short usage message. Named options have a separate limit. If their table is too large, pass a JSON object as an argument or on stdin. A tool whose annotations set `readOnlyHint` or `destructiveHint` is marked `[read-only]` or `[destructive]` after its name in its help.

These three commands send the same input to the search tool.

```bash
tool=/tmp/openai-docs/tools/search_openai_docs
"$tool" --query 'Responses API streaming' --limit=1
printf '%s\n' '{"query":"Responses API streaming","limit":1}' | "$tool"
"$tool" '{"query":"Responses API streaming","limit":1}'
```

Both `--name VALUE` and `--name=VALUE` work. String fields preserve their text, including leading zeroes. Pass numbers, booleans, nulls, arrays, and objects as JSON values. For example, `--items '[1,2]'` passes an array. Use `--name=--literal` for a value beginning with two dashes. For a field with no declared type, valid JSON becomes a JSON value and other text becomes a string.

For fields whose types depend on a schema pattern, reference, or conditional branch, pass a JSON object if help gives no named option.

With no arguments, a tool reads a JSON object from stdin. On a terminal it prompts you to enter JSON and press Ctrl-D. For a plain object schema with no declared parameters, such as `list_api_endpoints`, running the tool on a terminal or with empty stdin sends `{}`. Such a schema may still describe `additionalProperties` or set `maxProperties`, as long as it accepts an empty object. When `additionalProperties` also allows named options, help shows both the bare call and the call with options. Piped JSON still passes through. An explicit `-` always requires JSON on stdin.

A successful call prints `structuredContent` when present, including an explicit `null`. Otherwise it prints the `content` array. When that array contains only one unannotated text block, the script prints the text body verbatim. A tool error whose content holds only text blocks prints those texts on stderr; other tool and RPC errors print their JSON diagnostics. Image and audio blocks whose base64 data exceeds 1 KiB are saved to files, and the printed JSON replaces the data with their path and size.

JSON output defaults to one compact line. Add `--pretty` to indent it, or `--pretty=false` to select compact output. Both JSON modes preserve newlines inside strings as JSON escapes and end the document with a newline. Plain text keeps its original line endings.

A successful result larger than 16 KiB is saved to a new file in the temporary directory that only its owner can read on Linux and macOS, and stdout shows its path, size and first 1 KiB. Image and audio files are written the same way. `--spill=false` prints the result whole, with image and audio data inline.

Use `--` before a tool field named `help`, `pretty` or `spill`. For example, `--pretty -- --pretty=false` indents output while sending `{"pretty":false}`, and `-- --help=topic` sends `{"help":"topic"}`.

### Starting servers on demand

For a private Linux FUSE or macOS NFS mount, put `--lazy-start` before the mount arguments. For example, `oxmcp mount --lazy-start --idle-timeout 60 stdio:// ~/mcp -- my-server` defers discovery on the first mount and lets the child stop after a minute of inactivity.

Reading `status` leaves all servers asleep. On a named mount you can list the root without starting any server. Listing a server directory or looking up its `tools`, `resources` or `skills` starts just that server if it has no cached catalog. Listing a single unnamed mount requests its one catalog. A file browser or indexer can make those reads on your behalf.

Concurrent readers share the first discovery. Merged paths and `search` need all remaining catalogs. A failed discovery leaves the server's directory empty and puts the reason and next retry in `status`. A warm catalog lets you browse names without starting the process. Omit `--idle-timeout` for a server that needs to keep its state. Use `--lazy-start` separately from `--progressive-start` and `--release-after-discovery`.

The first directory read can wait for the server to finish listing its catalog. The `--request-timeout` option applies to tool calls and resource reads. On Linux, OxMCP asks FUSE to let other lookups in the same directory proceed during discovery. On kernels that lack this option, those lookups can queue behind the first read.

### Mount cache

Each server keeps up to 256 entries and 16 MiB of resource and skill contents and MIME metadata in memory. Entries live for up to 30 seconds. A resource's shorter `ttlMs` takes precedence, including zero. Discovery builds each distinct skill file once per server. Its paths under `resources/` and `skills/` are hard links to the same inode. Repeated manifest declarations must agree on the file's digest and size. Each open file keeps its own snapshot across expiry and invalidation.

The driver updates a resource's modification time when an open observes different bytes. Reads of identical bytes preserve that timestamp, and they keep the last MIME type the server supplied when a later read omits it. Attribute lookups use the last observed metadata without fetching the resource.

Every tool invocation sends a separate MCP request. A tool call clears its server's cached resource and skill contents when it finishes. When a server supports resource subscriptions, the mount watches up to eight recently read, cacheable URIs per server. A resource update evicts that URI, and a resource list change clears the server's cache. The TTL governs freshness when a resource has no active watch.

### Live tool lists

On Linux and macOS the mount updates `tools/` and `search` even when a server sends no notifications. Once the initial catalog check finishes, OxMCP reuses the complete tool list it fetches before each call. This adds no extra request. On a mount started from a saved catalog, the first full check runs after the first use.

On Linux FUSE, virtio-fs and macOS NFS, browsing a connected server’s directory or `tools/` can request a background update if at least 30 seconds have passed since the last check. Opening `search` can do this for all connected servers. The current read can still show the previous names. Read again after the update. These checks leave sleeping servers alone and send no requests while the mount is idle. The [first discovery](#starting-servers-on-demand) of a server with no catalog is separate.

Servers that advertise `tools.listChanged` can trigger an update immediately, even during the first call from a saved catalog. OxMCP uses `notifications/tools/list_changed` on earlier protocols and `subscriptions/listen` on 2026-07-28. It checks once when the subscription starts to cover changes during setup.

On authenticated connections, a refresh must use the same verified credential as the mounted catalog. If the token changes or OxMCP cannot verify that binding, the old names stay in place and `status` advises a remount.

New names pass through the mount's filters. Removed names disappear from listings. A short name stays reserved for its original server, so a second server may appear as `server:name`. A failed listing leaves the last complete view in place. Open files keep their snapshot and a call already accepted by the server can finish.

Remount to adopt changed definitions or changes to resource and skill names. Removing a tool and adding it back keeps the original definition pinned. The mount limits the total number and size of names it can remember. Remount if a server cycles through enough names to exhaust that budget.

### Extended attributes

| Attribute | Value |
| --- | --- |
| `user.mcp.uri` | Original resource or skill-file URI |
| `user.mcp.mime_type` | Advertised MIME, updated by a read response when supplied |
| `user.mcp.name`, `user.mcp.description` | Advertised tool or resource name and optional description |
| `user.mcp.input_schema`, `user.mcp.output_schema` | JSON schemas; output schema when advertised |
| `user.mcp.frontmatter`, `user.mcp.digest` | Advertised skill entry metadata and per-file digest, where supplied |

`getfattr -d -m '^user\.mcp\.' PATH` lists metadata. Linux limits individual xattrs to 64 KiB.

## Invocation ABI

This section describes the Linux ioctl ABI. Windows uses DeviceIoControl, described in [Windows](windows.md). macOS uses lookups and reads on the mount, described in [macOS](macos.md).

Help is embedded in each script as literal data. Bash builtins handle help and split command-line options. The same local oxmcp-tool binary encodes the values as one JSON object and opens the mounted script read-only. The daemon selects the tool by inode. Keep the binary at its original path while mounted.

| ioctl | Linux encoding | Operation |
| --- | --- | --- |
| APPEND | `_IOW('M', 0x70, char[4096])` | Append up to 4,092 JSON bytes. The first four bytes are a little-endian length. |
| RUN | `_IO('M', 0x71)` | Seal the arguments and resolve one invocation. Returns 1 for JSON success, 2 for a tool or RPC error, and 3 for verbatim text encoded as a JSON string. Older daemons return 0 with the status in the result JSON. |
| NEXT | `_IOR('M', 0x72, char[4096])` | Read the next framed chunk of compact JSON. A zero length means EOF. |
| RUN_EXT | `_IO('M', 0x73)` | RUN for a caller that understands status 4, which reports that the JSON result is the `content` array of an MCP result. RUN reports the same result as 1, as before, and a structured result is 1 for both. A daemon without RUN_EXT fails it with `ENOTTY` before it runs anything, and the helper then uses RUN, which prints such a result without saving its image and audio data. |

The kernel copies fixed-size frames between the helper and daemon. Arguments are limited to 8 MiB. Results span as many frames as needed. Independent opens have independent state. Reading or inspecting a script never invokes its tool. oxmcp-tool starts cancelling an MCP resource read or tool call after the request timeout, 5 seconds by default, without a response. Cancellation is best effort: a timed-out tool may already have changed remote state, and a server that resumes reading may still run it. Streamable HTTP limits each JSON response body and SSE event to 16 MiB.

Tool invocations and resource fetches run independently of the FUSE request dispatcher. Directory listings, metadata, and reads from open files can proceed while an MCP request is pending. The server determines how it handles concurrent requests.

Each virtio-fs connection admits up to eight deferred opens and eight tool calls at once. It supports up to 1,024 open files, 64 MiB of open resource snapshots, and a separate 64 MiB for buffered tool input and output. A resource snapshot counts against the limit for each open handle, even when it shares cached bytes. The guest receives `EAGAIN` when deferred work slots are full, `EMFILE` when the open-file limit is reached, and `ENOSPC` when a byte budget is exhausted. Closing a file releases its snapshot and any unread tool output. Draining tool output also frees its buffer. `RUN` can return `ENOSPC` after the remote tool has executed if there is insufficient room to buffer its result.
