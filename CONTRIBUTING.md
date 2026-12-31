# Contributing to OxMCP

Thank you for contributing! Bug fixes, platform fixes, performance improvements, tests and documentation are welcome.

## Issues and Feature Requests

- Report bugs with the bug report form. Include your OxMCP version, operating system and version, mount backend, the type of MCP server, steps to reproduce, and logs.
- Propose features with the feature request form. If you want to build one yourself, open an issue first for anything beyond a small change, so the approach can be checked before you put in the work.
- Report suspected vulnerabilities privately, as described in [SECURITY.md](SECURITY.md).

## Getting Started

OxMCP is a Rust workspace (edition 2024). Install stable Rust, fork the repository and create a branch from current `main`:

```bash
git clone https://github.com/<your-username>/oxmcp.git
cd oxmcp
git checkout -b fix/describe-the-change
cargo build --workspace --locked
```

What else you need depends on the system you develop on:

- **Linux:** a C compiler, `pkg-config`, OpenSSL development headers, and FUSE 3 (`fuse3` and `/dev/fuse`) for the live mount test.
- **macOS:** the Xcode command line tools, macOS 26 or later, and Python 3. The mount needs no kernel extension.
- **Windows:** the WinFsp 2.x runtime, stable Rust with the MSVC toolchain, Visual Studio C++ Build Tools, LLVM, Python 3.11 through the `py` launcher, and Git for Windows. The Windows adapter is unverified; see [Windows](docs/windows.md).

See [Linux](docs/linux.md), [macOS](docs/macos.md) and [Windows](docs/windows.md) for build details and the file layout, and [AGENTS.md](AGENTS.md) for the code layout and the rules for the lines you change.

## Keep Changes Focused

- Check existing issues and PRs first. Discuss large features, new dependencies and changes to default behavior before starting a substantial implementation.
- If you haven't had a PR merged here before, open an issue before sending a PR with over 1,000 changed lines, a new subsystem or a new dependency, so the approach can be checked before you put in the work. Such PRs are moved to draft until that discussion happens.
- Keep each PR focused on one problem or coherent feature. Include the options, documentation and platform support it needs, but separate unrelated changes. For stacked PRs, explain the dependency and merge order.
- Fix the underlying problem and reuse existing code paths. Preserve supported behavior; explain any compatibility changes or performance tradeoffs.
- Format the lines you change with `cargo fmt` and follow the clippy configuration (`-D warnings`). Keep unrelated formatting and development artifacts out of the diff. Preserve third-party license notices, and add the line `Modified in OxMCP.` to the header notice of an upstream file you change.
- Use a Conventional Commits title for the PR, such as `fix(vfs): reject an empty token file`.

## Test Your Change

For bug fixes, provide a reproduction and a regression test where practical. The test should fail before the fix and pass afterward through the affected production code, rather than a copy of the implementation inside the test.

Run the tests for the crate you changed locally. CI runs the full gate.

```bash
cargo test -p oxmcp-vfs        # Replace with the affected crate
```

`make preflight` runs formatting, Clippy, workspace tests and the host's live mount test. CI runs the full target on Linux arm64. The required macOS check combines parallel workspace and live mount jobs. The test suite starts its own MCP servers with Python 3. Its live mount test (`make test-live`) needs `/dev/fuse` and `fusermount3` on Linux, and runs the real NFS mount on macOS. The vendored NFS server is outside the workspace and has its own tests:

```bash
cargo test --manifest-path third_party/nfs3_server/Cargo.toml
```

The [Kani workflow](.github/workflows/kani.yml) checks the protocol and server lifecycle separately from `make preflight`. To reproduce it, install the Kani version pinned in that workflow, run `cargo kani setup`, then run `make kani`.

The [Dependencies workflow](.github/workflows/deny.yml) checks known vulnerabilities and licenses every week and in pull requests that change a Cargo manifest or the lockfile. To reproduce it, install [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) and run `cargo deny --workspace --locked check advisories licenses`. A new dependency under another license needs an entry in [deny.toml](deny.toml).

The decoder proof covers arbitrary bytes from an empty input through one byte beyond a full frame. The buffer proof checks the capacity calculation for every possible incoming slice length starting with a valid buffer. The regular tests exercise allocation and shared budget enforcement.

The supervisor proofs check two consecutive requests under the state lock with no intervening completion, and the idle decision for a live server. They use opaque handles and times with 63-bit seconds and nanosecond precision so that adding a timeout cannot overflow. The Tokio tests exercise scheduling, cancellation, and the actual handoff between starting and stopping.

On Windows, the workspace commands run the portable tests. The live WinFsp tests need a Windows machine with the prerequisites above and a free drive letter from `M:` to `Z:`:

```powershell
cargo test --locked -p oxmcp --test windows_mount -- --ignored
```

State what you ran and what remains untested. CI or a fixture server does not replace a real mount: for a change to mount behavior, run `oxmcp mount` against a real server on the operating system it affects, and say which systems you did not run it on.

## Performance PRs

Include a before-and-after measurement against `main`, using the same machine, server and settings. Provide:

- **Setup:** commit IDs, operating system, CPU and RAM, mount backend, the MCP server and the size of its catalog or of the results, and the relevant options such as `--request-timeout`.
- **Results:** relevant latency, throughput and memory measurements, including regressions or tradeoffs. State the run count and the cache conditions (cold or warm mount).
- **Reproduction:** commands or a small harness. Verify that the changed path runs.
- **Correctness:** appropriate output checks when behavior could change. A speedup alone is not enough.

Platform-specific improvements are welcome. If you cannot run representative measurements, explain the limitation and what you verified. Keep concise results in the PR description; link or attach large logs and one-off experiment files instead of committing them.

## AI-Assisted Contributions

AI-assisted contributions are welcome. You are responsible for the change however it was produced: understand it, be able to explain it in review, and show how you validated it.

The one part you write yourself is the TL;DR at the top of the PR. Write 1 to 3 sentences in any language. An AI may translate it into English and do nothing else to it. PRs from outside contributors are closed without review when the TL;DR is missing, empty or written by an AI. PRs by the maintainer and by the maintainer's release bot are exempt. The code rules in [AGENTS.md](AGENTS.md) apply to every change, however it was written. Commits and PR text carry no AI attribution: no `Co-Authored-By` trailer for an AI tool and no "Generated with" line.

## Submit for Review

Describe the problem, your approach, related issues, and validation results. Update documentation for user-facing changes. Keep unfinished work in Draft; mark it ready when you want review, or ask a specific question for early feedback.

Address review comments or explain your disagreement, then request another review. After resolving conflicts, preserve fixes already on `main` and rerun relevant checks. CI must pass before merge.

OxMCP is maintained independently and PRs are normally squash-merged. Review timing depends on scope and the validation needed; focused, reproducible changes help review go faster.

For suspected vulnerabilities, follow [SECURITY.md](SECURITY.md) and report privately.

## Issue and PR Lifecycle

The PR check previews the rules with read-only access. The daily sweep can apply them when maintainers enable live triage. Until then, it logs proposed actions only.

- `bug` marks a confirmed bug. Issues labeled `bug` or `planned`, and issues linked to an open PR (`has-pr`), are never closed automatically.
- Issues without activity for 60 days get the `stale` label and are closed 14 days later. Any new comment removes the label.
- When more information is needed, the issue gets `needs-info`. A reply from the reporter removes it. If there is no reply within 14 days, the issue is closed.
- When a new release line ships, issues whose last activity was before the previous line's first release are closed with the `outdated` label. For example, when 0.6.0 ships, issues last active before 0.5.0 are closed.
- PRs are closed when they have merge conflicts and no new commits for 30 days, have no new commits for 60 days, or are drafts with no new commits for 30 days. PRs labeled `planned` are exempt.
- A PR that needs the TL;DR (see [AI-Assisted Contributions](#ai-assisted-contributions)) and is opened without it, or without the box that says you wrote it, is closed with the `needs-tldr` label. Fix the description and the next live sweep can reopen it. A PR with the other checklist boxes unticked is moved to draft.

Closing is not a judgment on the work. If a closed issue still happens on the latest release, open a new issue and link the old one. To continue a closed PR, rebase on current `main` and open a new PR.

## Acknowledgements

These contributing rules, [AGENTS.md](AGENTS.md), the PR template and the issue and PR lifecycle are adapted from [oMLX](https://github.com/jundot/omlx) (Apache-2.0, Copyright 2025 oMLX contributors), including text taken from its `docs/CONTRIBUTING.md`, `AGENTS.md`, `SECURITY.md` and `.github` templates.
