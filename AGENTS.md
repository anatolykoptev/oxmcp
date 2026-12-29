# Instructions for OxMCP

These rules are for coding agents that work in this repository. The guide for people is [CONTRIBUTING.md](CONTRIBUTING.md). Read it before you open a pull request. The rules are adapted from the oMLX project; see the Acknowledgements in CONTRIBUTING.

These rules apply to the lines you add or change. Older code in this repository does not always follow them, and it is not a model to copy.

## Commands

- `make preflight` runs formatting, Clippy, workspace tests and the host's live mount test. CI runs the full target on Linux arm64 and runs `make fmt lint test` and `make test-live` in parallel on macOS.
- Run `cargo test -p <crate>` locally for the crate you changed and let CI run the full gate. The live mount tests are marked `#[ignore]` and run through `make test-live`.
- `cargo fmt --all` formats the workspace. Format the lines you change and nothing else.
- `cargo test --manifest-path third_party/nfs3_server/Cargo.toml` runs the tests of the vendored NFS server, which is outside the workspace.
- The live Windows tests need WinFsp and run on a Windows machine only: `cargo test --locked -p oxmcp --test windows_mount -- --ignored`. If you change code that Windows compiles and cannot run them, say so in the pull request.

## Layout

- The root package `oxmcp-tool` (`src/`) holds the tool and search commands and the helper binary that tool scripts call.
- `oxmcp/` is the mount binary `oxmcp`. It adapts the VFS to FUSE on Linux (`oxmcp/src/linux/`), to an NFS export on macOS (`oxmcp/src/macos/`) and to WinFsp on Windows (the other modules in `oxmcp/src/`).
- `vfs/` is `oxmcp-vfs`. It owns MCP sessions, the namespace, the resource and skill caches, open file handles, tool result selection, the bearer token sources, the tool filters and the call policy. Both adapters and the helper depend on it, and it compiles on all three operating systems.
- `ioctl/` is `oxmcp-ioctl`, the tool invocation ABI: ioctl on Linux, DeviceIoControl on Windows and the lookup channel on macOS.
- `virtiofs/` is `oxmcp-virtiofs`, the vhost-user virtio-fs backend for Linux guests.
- `third_party/nfs3_server/` is a modified copy of nfs3_server under BSD-3-Clause. It keeps its `LICENSE`, and every change to it is listed in its `MODIFICATIONS.md`.
- `tests/mcp_server.py` is the MCP server that the tests start. `docs/` holds the user documentation, `scripts/` the release scripts, `examples/` the demos.

## Before you write code

- Read the callers and the tests of the code you change before you edit it.
- Find the cause first. Fix the place where the behavior first goes wrong, not the place where the symptom shows.
- Do not ship a fix for a cause you have not confirmed. A change that might help does not belong in the diff.
- Make the smallest change that fixes the cause. Reuse the code path that already exists.
- Do not fix a bug by turning a feature off, skipping it for one server, or adding a switch that disables it.
- Do not fix a bug by tuning a constant, such as a timeout, a buffer size, a retry count or a cache limit, unless you have confirmed that the constant is the cause.
- Do not add an option, a fallback, a retry or a cooldown as extra defense around a fix. Do not add a guard for a state that cannot occur.
- Do not add an `OXMCP_*` environment variable that switches behavior. If the user needs a toggle, make it a command-line option with an entry in `MOUNT_OPTIONS_HELP`. Credentials are the exception: a token may come from the environment.
- Do not rewrite a hot path for a small gain.
- Do not remove an existing recovery or fallback branch before you read the commit that added it.
- Do not mix unrelated cleanup into the change.
- CONTRIBUTING.md asks for an issue before a change over 1,000 lines, a new subsystem, or a new dependency. Tell the user before you start one.

## Comments

- Do not add a comment that restates the code or explains your change. Keep a comment only for behavior that an external dependency forces, or for an invariant the code cannot check. Keep it to one or two lines.
- The comments already in a file are not a model to copy. Match the file in naming and idiom, not in comment density.
- Do not write "do not remove" or "keep in sync" in a comment. Enforce that constraint with a test or a type.
- Do not mention the conversation, the request or the review in code, names or messages.
- Add a doc comment (`///`) only to a public item.
- Use ASCII punctuation in comments and doc comments.

## Code

- Validate input where it enters: the command line, an MCP reply, a file, the environment. Inside, do not check again. Write no `Option` check or default for a value the caller always sets.
- Do not call `unwrap()` or `expect()` on a value that comes from input, from a server or from the OS. Return an error with `anyhow::Context`. Use `expect("...")` only for an invariant the code establishes, and name the invariant in the message.
- Do not hide an error. Write no `let _ =` or `.ok()` on a `Result` unless failure cannot matter, and then say why in one line. Do not match on `Err(_)` to take a default.
- Do not add `#[allow(...)]`, `#![allow(...)]` or `#[cfg_attr(..., allow(...))]` to get a line you wrote past rustc or clippy. Fix the line.
- Write no `unsafe` without a `// SAFETY:` comment that states the invariant, and keep the block as small as the operation.
- Never print, log or put a secret in an error: a bearer token, a token file's contents, a credential helper's output. An error names the path or the option, never the value. Hold a secret in `Zeroizing`, as `vfs/src/token.rs` does.
- Return early with `let ... else` or `?` instead of nesting.
- Do not add a wrapper with one caller, a function that only forwards a call, or a second copy of a helper that exists.
- When you replace an internal function, move its callers and delete the old one. Leave no compatibility layer and no parallel old and new path. A command-line option that users already rely on follows the deprecation path in `vfs/src/session.rs`.
- Keep one rule or value in one place. The option help text lives in `MOUNT_OPTIONS_HELP`, and every adapter prints it.
- Code in `vfs/` and `ioctl/` compiles on Linux, macOS and Windows. Put OS-specific code behind `cfg` in the module that already holds it. Do not break a platform you cannot build.
- Leave no `TODO` or `FIXME` marker, commented-out code, unused import, `dbg!`, `println!` or scratch file in the diff.
- Do not reformat lines you did not change.
- A file that comes from mcpfs or mcpmount and that you change gets the line `Modified in OxMCP.` in its header notice, as the neighbouring files have.
- Do not add a dependency for a few lines of code. Add it to `[workspace.dependencies]` and commit the `Cargo.lock` change with it. Do not change the pinned `rmcp` version inside an unrelated change.
- Do not copy code or text from another project unless its license allows it. Keep the license notice and add the source to the Acknowledgements section of the pull request and to `NOTICE`.

## Tests

- A bug fix gets one regression test where a test is practical. It fails without the fix and passes with it.
- Put the test in the existing `#[cfg(test)]` module or the existing test file for that code, and reuse its helpers and the fixture server in `tests/mcp_server.py`. Do not create a test file when one already covers the module.
- Assert what a caller can observe, with the exact value. Do not assert only that something is `Ok` or was called, and do not copy the implementation into the test.
- Do not add tests for trivial behavior, or several cases that check the same thing.
- Do not skip, loosen or delete an existing test to make your change pass. Do not add `#[ignore]` to a failing test, and do not add `sleep` or retries; use Tokio's paused clock (`start_paused`) to test time.
- A bug fix that has to rework the test harness or restructure how crates depend on each other is too big. Look for a smaller one.

## Pull requests

- Search open pull requests for the same fix before you start. If one exists, tell the user and stop.
- Keep one problem in one pull request.
- A performance change needs numbers from `main` and from the change, on the same machine, server and settings.
- A change to mount behavior needs the output of a real mount on the operating system it affects. Say which systems you did not run it on.
- A pull request title uses Conventional Commits, such as `fix(vfs): reject an empty token file`. The squash-merge title becomes the commit on `main`.
- Do not commit work logs, personal test notes or benchmark scripts.
- Never add AI attribution to a commit or a pull request. Write no `Co-Authored-By` trailer that names an AI tool, and no "Generated with" line.

## Pull request text

Start the description from `.github/pull_request_template.md` and keep its headings.

The first section, `TL;DR`, belongs to the user.

- Never write this section.
- Never suggest wording for it, draft it for the user to edit, or rewrite what the user wrote.
- Never fill it from the diff, the commits or the rest of the description.
- You may translate the user's text into English, sentence for sentence. Add nothing and drop nothing. If the user wrote it in English, paste it unchanged.
- If the TL;DR is required and the user gives you no text for it, do not open the pull request.
- Never tick a box in the checklist. The user ticks them.

Which pull requests need the TL;DR, and what happens without it, is defined in [CONTRIBUTING.md](CONTRIBUTING.md#ai-assisted-contributions). The rules above apply whenever the TL;DR is required.

You may write the other sections. Under Validation, list what was run, with the operating system and the mount backend, and what remains untested. Leave out test counts, lint results and CI status. Put numbers in a table and add no diagram.

### Examples

User: Open the PR for me.
Agent: I need your TL;DR first. Write one to three sentences on what this change fixes and why. Any language works, and I can translate it. This project does not accept an AI-written TL;DR.

User: Just write the TL;DR, I will check it.
Agent: I cannot write or suggest that section. Tell me in your own words and I will put your text in.

User: Make my TL;DR sound better.
Agent: I cannot edit that section. I can translate it as written, or you can change it yourself.
