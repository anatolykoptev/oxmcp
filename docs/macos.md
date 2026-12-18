<!-- Modified in OxMCP. -->
# oxmcp on macOS

On macOS oxmcp uses the NFS client built into the system. `oxmcp` serves a read-only NFSv3 export over a private Unix socket and mounts it with `/sbin/mount_nfs` as the current user. It needs no kernel extension, no macFUSE and no administrator rights. Mounting needs macOS 26 or later, the first release with `funmount`. It was tested on macOS 27 on Apple silicon. The layout, the Bash tool scripts and the search command are the Linux ones.

## Install and quick start

OxMCP mounts through the NFS client built into macOS, so it needs no kernel extension, macFUSE or administrator rights. It needs macOS 26 or later and was tested on macOS 27 on Apple silicon. Install it as described in the [README](../README.md#install). Keep `oxmcp` and `oxmcp-tool` in the same directory. macOS refuses to run binaries from an archive downloaded with a browser until you run `xattr -d com.apple.quarantine oxmcp oxmcp-tool`; `curl -LO` avoids it. The commands below use the paths of a source build.

To build from source, install the Xcode command line tools and stable Rust.

```bash
cargo build --locked --release -p oxmcp -p oxmcp-tool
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
- The mount is read-only and runs in the foreground. Ctrl+C, SIGTERM, SIGHUP, `oxmcp unmount PID` or `umount MOUNTPOINT` stops it. When the volume is ready, oxmcp writes `Mounted PATH (PID N)` to stderr. If the volume is unmounted from outside, oxmcp notices and exits.
- A server with a cached catalog mounts without starting and starts on its first tool call or resource read, so remounting is fast and `status` shows `cold` until then; the NFS client may show a new state a few seconds late. After the first connection, OxMCP checks the cached catalog in the background. Remount when `status` reports that the catalog changed. If startup fails, the recorded names remain available for a retry. A server without a cached catalog leaves an empty directory on failure, and `status` at the root says why. The mount retries its discovery in the background, as [Linux](https://github.com/anatolykoptev/oxmcp/blob/main/docs/linux.md#mount-multiple-servers) describes. When it succeeds the server's tools, resources and skills appear without a remount, under new file IDs; the IDs that exist keep their files, and the NFS client may show the new names a few seconds late. A command-line mistake still exits with a nonzero status. To start the mount at login and restart it after such an exit, use a LaunchAgent with `KeepAlive` set to `SuccessfulExit` false, a `ThrottleInterval` of 10 and a `StandardErrorPath`:

  ```xml
  <key>KeepAlive</key>
  <dict><key>SuccessfulExit</key><false/></dict>
  <key>ThrottleInterval</key>
  <integer>10</integer>
  <key>StandardErrorPath</key>
  <string>/tmp/oxmcp.log</string>
  ```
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

A tool script runs `oxmcp-tool invoke "$0"` with the encoded arguments, as on Linux. On macOS the helper calls the tool through file system operations on the same mount, so tools also work in sandboxes that allow reading the mount but deny network and Unix socket access. This was checked with `codex sandbox`.

The helper opens the script, takes its file ID and the mount root from `fstat` and `fstatfs`, and looks up names under `<root>/.~call`:

1. `<file-id>.<32 hex digits>` opens a session for that tool. Repeating the lookup is harmless.
2. `<k>.<base64url>` appends the k-th chunk of the JSON arguments. A repeated chunk is ignored and a gap is an error. Arguments are limited to 8 MiB.
3. `run.<count>` seals the arguments and starts the call. Invalid JSON ends the call with status `2`. `runx.<count>` does the same for a caller that understands status `4`, as RUN_EXT does on Linux; a daemon without it finds no such name, and the helper then uses `run`.
4. `wait.<i>`, with a new `i` each time, waits up to 500 ms. "No such file" means the call is still running.
5. Reading `result` returns a little-endian `i32` status followed by the result. The statuses are the Linux RUN statuses.
6. `close` ends the session.

A mount allows 128 sessions and 8 running calls. A running call whose helper stops waiting for 2 seconds, for example after Ctrl+C, is cancelled. A finished or idle session expires after 10 seconds. Tool calls use their server's request timeout, independently of the NFS retry window. Output formatting, `--pretty` and exit codes come from the shared Linux helper code.

### Limits

The 64 MiB budget covers buffered arguments and results. Over stdio, parsed arguments count until the write completes or is skipped. The serialized JSON-RPC buffer is outside the budget. A write to a stdio server that stops reading keeps its reservation and memory until the server reads it or the mount stops. Such servers can use up the budget. Over HTTP, the MCP client library also keeps a copy of the arguments and the serialized request body while the POST is in flight, outside the budget. Decoded MCP responses are counted once written into the result buffer.

## Build and test

The build needs Rust stable and the Xcode command line tools. Mounting needs Python 3 only for the test server.

```bash
cargo build --locked --release -p oxmcp -p oxmcp-tool
cargo test --workspace --locked
cargo test --manifest-path third_party/nfs3_server/Cargo.toml        # vendored NFS server
cargo test --locked -p oxmcp --test macos_mount -- --ignored   # live NFS mount
```

The vendored NFS server is outside the workspace and has no lock file of its own, so its tests run with a separate command. The live test builds `oxmcp-tool`, mounts the bundled test server in a temporary directory, runs tools, reads resources and unmounts. The FUSE and virtio-fs binaries compile to stubs on macOS.

## Release build

`scripts/release-macos VERSION COMMIT OUTDIR` builds the macOS zip on a Mac from a git checkout. It exports the commit, vendors every Rust dependency, writes `THIRD-PARTY-NOTICES.txt` for the macOS target and builds both executables offline for `aarch64-apple-darwin`. The zip contains `oxmcp`, `oxmcp-tool`, `LICENSE`, `NOTICE`, `README.md`, this note, `THIRD-PARTY-NOTICES.txt`, and the license and change list of nfs3_server under `third_party/nfs3_server/`, with a SHA-256 file next to it. The script publishes both files without replacing existing ones. The source zip of a release comes from `scripts/release-windows` and is the same for both platforms.

The executables are signed ad hoc and are not notarized. A zip downloaded with a browser is quarantined, and macOS then refuses to run the binaries. Download it with `curl -LO`, or run `xattr -d com.apple.quarantine oxmcp oxmcp-tool` after unpacking.
