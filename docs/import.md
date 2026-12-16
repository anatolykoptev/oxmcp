# Import preview

`oxmcp import claude-code --file PATH [--file PATH]...` reads the `mcpServers` of Claude Code configuration files and prints, for each server, the OxMCP `--server` arguments it maps to and what does not map. It is a preview: it changes nothing.

- It reads only the files you name with `--file`. It does not look for `.mcp.json` or `~/.claude.json`, and it ignores every key except the top-level `mcpServers`. A `projects` object is counted and skipped.
- It starts no program, so no `command` and no `headersHelper` runs. It makes no network request, reads no environment variable and writes no file.
- It never prints a header value, an `env` value, a token, an argument string, a URL path, query or user name, or a helper name. A URL shows as `scheme://host[:port]`, with `/<path>` when the URL has more; a `stdio` server shows its program name and the number of arguments.
- Exit status 0 means the files were parsed. It says nothing about whether a server works. A file that cannot be read or parsed exits 1 and the error names the file, never its content.

The first `--file` has the highest precedence, as the local scope does in Claude Code: a name defined in an earlier file shadows the same name in a later one. List the local scope first, then the project scope, then the user scope.

```text
$ oxmcp import claude-code --file .mcp.json --file user.json
oxmcp import preview: 2 files, 3 entries
nothing was run, connected, read from the environment or written

docs  file 1 (.mcp.json)  http  https://docs.example.test/<path>
  status: importable
  would mount: --server docs https://docs.example.test/<path>

tracker  file 1 (.mcp.json)  http  https://tracker.example.test/<path>
  status: importable
  would mount: --server tracker https://tracker.example.test/<path> --bearer-token-env TRACKER_TOKEN
  note: Authorization uses ${TRACKER_TOKEN}; the variable must be set in the mounting process, and a 0600 token file with --bearer-token-file keeps the token out of the environment

docs  file 2 (user.json)  http  https://docs.example.test/<path>
  status: shadowed
  note: shadowed by file 1
...
```

## Status

| Status | Meaning |
|---|---|
| `importable` | Maps to a `--server` line with nothing lost. |
| `needs-review` | Maps, but something needs a decision: a `stdio` program that runs as you, a literal token, a variable OxMCP does not expand, credentials in the URL, a field that is not carried over, or a second name for the same endpoint. |
| `unsupported` | Part of the server has no OxMCP equivalent: a type other than `http` and `stdio`, `headersHelper`, `oauth`, a header other than a bearer `Authorization`, `env` for a `stdio` server, or the value `--server` as a server name or an argument, which a named mount reads as the start of the next server. No `would mount` line is printed. |
| `invalid` | Claude Code would not use it, or OxMCP would refuse it before connecting: a `url` without `type`, two `Authorization` headers whose names differ only in case, a bearer token over plain `http://` to a host that is not loopback, or a bearer token next to credentials in the URL. The bearer rules are the mount's own, shared with it. |
| `shadowed` | An earlier file defines the same name. |

## What maps

- `type: "http"` and `"streamable-http"` map to an `http` server. `Authorization: Bearer ${VAR}` maps to `--bearer-token-env VAR`. A literal bearer token is reported as `<redacted, literal>`. The advice depends on the system that runs the preview: on Linux and macOS move the token to a `0600` file for `--bearer-token-file`, on Windows, which has no token file, use `--bearer-token-command` ([Security](security.md)).
- `type: "stdio"`, or a `command` without `type`, maps to `stdio://` with `--command`. The preview always asks you to review the program: a configuration file in a repository is someone else's choice of command.
- `${VAR}` and `${VAR:-default}` stay as written and are reported by name. OxMCP does not expand them. A URL that holds a variable shows no host.
- A name that OxMCP reserves at the mount root (`tools`, `resources`, `skills`, `search`, `status` on Unix, with `search.exe` replacing `search` and case ignored on Windows) is reported as published under a `~server-` prefix. The exact directory name, which can change when two names collide on Windows, is not predicted.
- Two mountable names with the same endpoint, where the URLs differ only in scheme or host case, the default port or a trailing slash, are both listed; the second is `needs-review`. An entry that has no `would mount` line is not compared.

## Limits

- A configuration can hold literal tokens, and they sit in memory while the preview runs. The file buffer and every string value of the parsed document are overwritten when each file is done. The copies that the JSON and URL parsers make while they work, and the object keys, are only freed. Endpoints are compared by digest, so no query or argument is kept for the comparison.
- A `would mount` line is a summary, not a command to paste. It hides the URL path, the query and the arguments, so a server whose URL needs them needs the real values added by hand.
- Nothing here checks whether a name already exists in a mount.
- Claude Code project approvals, disabled-server lists, plugin servers and claude.ai connectors are not read.
- OAuth is not imported. A server with an `oauth` block is `unsupported` and carries no credentials.
- There is no `--json` output and no apply step.
