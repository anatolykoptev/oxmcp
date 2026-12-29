# Compare discovery and results

The [results table](../README.md#finding-and-calling-two-tools) counts the text a client could send to a model. A full conversation also includes instructions, tool definitions supplied by the host, messages, reasoning and any cached input. No model ran in this comparison.

## Reproduce it on macOS

Use a clean checkout with the [test server from v0.5.1](https://github.com/anatolykoptev/oxmcp/blob/v0.5.1/tests/mcp_server.py). Put the [0.5.1 release pair](https://github.com/anatolykoptev/oxmcp/releases/tag/v0.5.1) on `PATH` with `uv` and `jq`. The run used uv 0.11.12. It requires permission to mount a local NFS filesystem.

This command downloads the [Python runner](https://github.com/anatolykoptev/oxmcp/issues/35#issuecomment-8185674464) to a temporary file, checks its SHA-256 and runs it with isolated dependencies. The first run can download Python, packages and the tokenizer data. It mounts only the local fixture.

```sh
(
  set -euo pipefail
  runner=$(mktemp)
  trap 'rm -f "$runner"' EXIT
  curl -fsS https://api.github.com/repos/anatolykoptev/oxmcp/issues/comments/8185674464 |
    jq -er '.body' | tr -d '\r' |
    sed -n '/^```python$/,/^```$/p' | sed '1d;$d' > "$runner"
  echo "f9186249cc76d58d53eddf9e3fde74f4982cc774678d300001ade2a15ecfe490  $runner" | shasum -a 256 -c -
  uv run --no-project --isolated --python 3.14.8 \
    --exclude-newer 2026-12-28T23:00:00Z \
    --with mcp2cli==4.6.0 --with tiktoken==0.14.0 python -I -u "$runner"
)
```

## What the rows measure

One stdio server runs `tests/mcp_server.py --tools-only`. Adding `--route-options --session-options` expands the catalog from six tools to eighteen. The runner looks up `lookup` and calls it with `{"foo":19}`, then searches for `stuff` and calls `do_stuff` with `{"foo":7}`. Each catalog has two pages.

The runner's `Correct` column counts the returned values that match the two expected objects. Both tools echo their arguments. The server log counts requests by method and omits tool names, so the values alone cannot tell which tool ran. The runner specifies the tool names in advance.

- **All schemas** uses a Python JSON-RPC client. It counts every tool definition from the paginated list once.
- **Deferred search proxy** runs the same client and counts the list of names plus the two selected definitions. It assumes the caller knows which definitions to load. It does not measure the cost of an actual search service.
- **OxMCP** counts the two search results and both mounted commands' help. It requests the catalog at mount and rechecks each selected tool before sending the call. Each listing takes two requests.
- **mcp2cli** counts its two search results and two help pages. It uses the same stdio command as the other clients, with its own process and cache management.

Discovery tokens count compact JSON for direct discovery and the text of search and help for the command-line clients. Result tokens count compact, sorted JSON for each returned payload. The direct client gets the MCP result object, OxMCP prints the selected value and mcp2cli returns its JSON response. The runner also prints the cost of just the two values in the `Values` column. Clients that extract those values before forwarding them pay the same result cost in this example.

Each time is the median of five trials with a fresh home and cache, rotated through the four methods. The clock starts before launching the server or client and stops after parsing the second reply. It includes discovery and both calls. For OxMCP and mcp2cli, it includes each search, help and call command from launch through exit. Shutting down the direct server and unmounting OxMCP happen after the clock stops. Tokenizer setup and token counting are also outside the timed interval. A long-lived mount can spread the startup cost over more calls.
