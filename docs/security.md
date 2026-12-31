<!-- Modified in OxMCP. -->
# Security

OxMCP gives a shell, and so an agent, direct access to the tools of the MCP servers you mount. This page states what the mount does and does not protect, and the options that narrow what an agent can do. To report a vulnerability, see [SECURITY.md](../SECURITY.md).

## What read-only means

The volume is read-only. Nothing can create, change or delete a file through the mount: Linux mounts it `ro,nodev,nosuid`, and the macOS NFS export is mounted `ro`.

Read-only describes the filesystem, not the tools. A tool file is a command; running it sends an MCP `tools/call` to the server, and the server can change its own data, send messages or spend money. Limit what an agent can call with the [tool filters](#tool-filters) and the [call policy](#tool-call-policy).

## What is not confined

- **A mounted server is trusted.** OxMCP processes the server's catalog at mount time by default. With `--lazy-start`, reading a directory can trigger discovery. A slow or faulty server can delay startup for every server on the mount. Text a server returns, including tool descriptions and results, reaches your shell and your agent unchanged: a malicious server can try to steer an agent through it.
- **A stdio server runs as you.** `stdio://` starts the program you name with your user's privileges and file access. OxMCP puts the process in its own process group on macOS and a Job Object on Windows, so unmounting stops it; it does not sandbox it.
- **Whoever can run a mounted tool acts with the mount's credentials.** Every call goes through the mounting process's session, so a bearer token the mount holds applies to any local process that can execute the tool. On Linux the FUSE mount does not set `allow_other`, so by default only the mounting user can access it. On macOS the NFS server listens on a private Unix socket in a 0700 runtime directory, and the socket's permissions decide who can connect; by default the server also accepts only requests whose `AUTH_SYS` UID is the mounting user's or root. `--share-user` and `--share-group` admit more local users, who then run tools with the mount's credentials and read the same resources ([macOS](macos.md#mounting)). For virtio-fs, every process in the guest that can execute the mounted tools acts with the backend's credentials.
- **Filters apply to tools only.** `--allow-tool`, `--deny-tool` and `--read-only-tools` decide which tools are mounted, including new names published while the server runs. Use exact allow patterns to limit the mount to a fixed set of names. Resources and skills are unchanged, and the policy command sees tool calls only.
- **A timeout cancels on a best-effort basis.** When a tool call exceeds `--request-timeout`, OxMCP stops waiting and sends a cancellation. The server may already have changed state, and a server that resumes reading may still run the call.

## Bearer tokens

An HTTP server takes at most one token source, and `stdio://` servers take none:

| Source | Use | Platform |
| --- | --- | --- |
| `--bearer-token-file PATH` | Reads the token from a file on every request, so a rotated token needs no remount. | Linux, macOS |
| `--bearer-token-command PROGRAM` | Runs a program that prints the token. | Linux, macOS, Windows |
| `--bearer-token-env VAR` | Reads the token from an environment variable of the mounting process. Valid in the named form (`--server NAME URI`). | Linux, macOS, Windows |

In the single-server form with no option, `OXMCP_BEARER_TOKEN` is the token. `MCPFS_BEARER_TOKEN` is a deprecated alias (see the [README](../README.md#mount-options)). A named server never reads either default variable; give it one of the options above.

Prefer the file or the command. An environment variable is inherited by child processes and readable through `/proc/PID/environ`. OxMCP removes `OXMCP_BEARER_TOKEN` and `MCPFS_BEARER_TOKEN` from its own environment at startup, so nothing it starts afterwards inherits them.

OxMCP refuses to send a token over plain `http://` unless the host is loopback, and refuses a token together with credentials embedded in the server URL. Both checks run before any connection; a refused server is listed as failed in `status` and is never dialled. Use `https://` for every other server. Requests to a loopback host never go through a proxy from `HTTP_PROXY` or `ALL_PROXY`, which would read the token.

Send a bearer token only to a server you trust. For authenticated requests, OxMCP omits raw response bodies from error previews and removes the request token from JSON-RPC error messages, nested string values and object keys. This applies to JSON and event streams. Successful tool results pass through without credential filtering.

### Token file

`--bearer-token-file PATH` must name a regular file owned by the running user with no group or world access (for example mode `0600` or `0400`) and at most 16 KiB. It holds one non-empty line of non-space printable ASCII, with an optional trailing newline. A space or control character is refused. The mount checks the file at startup. If it is unusable, that server never connects and is listed as failed in the `status` file with an error that names the path, never the contents. The checks run on the opened file, so replacing the path after the check cannot swap in another file; the file's contents are read again on every request.

### Bearer token command

`--bearer-token-command PROGRAM` gets the token of an HTTP server from a program. Put it after the mountpoint in the single-server form or among a named server's options. It replaces the environment variable for that server.

The program runs without arguments. Its environment has neither `OXMCP_BEARER_TOKEN`, `MCPFS_BEARER_TOKEN` nor the variables named by any `--bearer-token-env` on the mount. It must exit with status 0 within 10 seconds and print either the token or a JSON object such as `{"token":"…","expires_in":3600}` to stdout, at most 64 KiB. Its stderr is discarded. OxMCP keeps a plain token for 5 minutes. A JSON token is renewed 10 seconds before `expires_in` runs out, and is kept for at most 24 hours. Concurrent requests share one run of the program. When the server answers HTTP 401, OxMCP runs the program again and retries the request once with the new token.

## Tool filters

Put filters after the mountpoint in the single-server form, before `--` for stdio. In the named form, put them after that server's `--server NAME URI` and before its `--command`.

- Repeat `--allow-tool PATTERN` to mount only tools that match at least one allow pattern.
- Repeat `--deny-tool PATTERN` to hide tools that match any deny pattern. Deny wins over allow. A deny pattern that matches no tool prints one line at startup, so a typo is visible. `--exclude-tool` is a deprecated alias of `--deny-tool` (see the [README](../README.md#mount-options)).
- Use `--read-only-tools` once per server. OxMCP requires `annotations.readOnlyHint` to be `true` and `destructiveHint` to be absent or `false`. Only trust these hints from a server you trust. The server still controls what the tool does.

Patterns match the full MCP tool name before filename escaping. `*` matches any number of characters, including zero. `?` matches one Unicode scalar. All other characters are literal. Matching is case-sensitive, with no escaping or character classes. Quote patterns so the shell passes them as written.

```bash
oxmcp mount https://example.com/mcp /tmp/mcp --allow-tool 'list_*' --allow-tool 'get_*'
```

Filters decide which tools are mounted. Resources and skills are unchanged. `--policy-command` can still check each call.

## Tool call policy

`--policy-command PROGRAM` asks a program before each tool call. Put it directly after `mount` in either form. For virtio-fs, put it after `--guest-helper`, `--uid` and `--gid`. It applies to every server on the mount.

The policy receives a single line of JSON on stdin and no arguments. The example abbreviates the digest.

```json
{"version":1,"event":"tools/call","server":"docs","tool":"search_openai_docs","definition_sha256":"…","arguments":{"query":"streaming"}}
```

The `definition_sha256` field identifies the mounted tool definition, including its schemas, description and annotations. It contains 64 lowercase hexadecimal digits. Update strict JSON parsers to accept this field before upgrading. A tool’s detailed `--help` shows the same fingerprint. On Linux it is also available as `user.mcp.definition_sha256`.

If your policy remembers approvals, key each decision by the trusted mount and account, server, caller, tool, permitted arguments and fingerprint. Require fresh approval for a new fingerprint. Give each trust context its own policy configuration or separate approval store. The event alone cannot identify an account. The `server` field is a local name and is `null` on an unnamed mount. OxMCP runs the policy on every call and keeps no approval store of its own.

Every mounted invocation checks the selected definition after any policy approval, on the session used for dispatch. OxMCP reads all pages of `tools/list` within the call timeout. An unavailable list, missing tool, duplicate name or changed definition blocks the call. No change notification is required. A changed definition requires reviewing a refreshed mount or group. For an expired HTTP session, the next invocation obtains a new session and verifies the definition again.

The fingerprint identifies the definition as parsed by the client. It does not authenticate the server or guarantee its behavior. A server can change between listing and execution or behave differently under the same definition. Enforce access controls on the server as well.

On a macOS mount with sharing enabled, the event also includes `uid` (the caller’s numeric UID) and `user` (the local account name, when available). A policy can use these fields to grant different tools to different users.

The policy input (the JSON event written to the program's stdin) is limited to 8 MiB, the same limit as tool arguments, and a larger call is blocked because the policy input cannot be built.

`server` is `null` in the single-server form. Exit status 0 before the time limit allows the call. The default is 5 seconds. Add `--policy-timeout SECONDS` with `--policy-command` directly after `mount` to allow more time, for example when the program asks a person to approve the call. The value can be fractional and must be positive and at most 300 seconds.

Any other status, a timeout or a failure to start the program blocks the call, and the server never receives the request. The tool then fails with `denied by policy:` and a reason. On a nonzero exit the reason is the first line of the program's stdout, from which control characters are stripped, kept to at most 512 characters and trimmed of trailing whitespace, or the exit status only when the result is empty. A timeout and a failure to start have their own messages. The program does not see `OXMCP_BEARER_TOKEN`, `MCPFS_BEARER_TOKEN` or the variables named by `--bearer-token-env`, and its stderr is discarded. Cancelling the tool call stops the program.
