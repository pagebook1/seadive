# Contributing to Seadive

For a bug, include the macOS version, Seadive version or commit, steps to
reproduce and what you expected. Use fictional examples. For a suspected
vulnerability, follow the [private reporting instructions](SECURITY.md).

## Run the checks

Fork the repository and work on a focused branch. For the full build, use a
Mac with macOS 26, Xcode 26 with Swift 6.2 or later, stable Rust with Cargo,
and Python 3 for the helper client tests. From the repository root, run

```sh
swift build --package-path helper
cargo build --workspace --locked
cargo test --workspace --locked
```

These checks build the helpers and app and run the Rust tests. They require
neither a Claude login nor a signing certificate. For manual testing, read
[Testing safely](SECURITY.md#testing-safely) first.

## Prepare a pull request

- Follow the [architecture](docs/ARCHITECTURE.md). Keep `protocol` free of I/O,
  use traits for platform operations in `brain`, and keep Tauri in `app`.
- Keep planning in the signed-in Claude Code CLI. Never read Claude credentials
  or forward `ANTHROPIC_*` variables to the CLI.
- Use original artwork and define shared UI styles in [design/theme.css](design/theme.css).
- Put new tests in the repository's `tests/` directory. Register each Rust
  integration test in the owning crate's `Cargo.toml` with a `[[test]]` entry
  so the workspace test command runs it.
- Explain dependency changes and include the corresponding `Cargo.lock` update.
  Pin new GitHub Actions to full upstream commit hashes. CI checks newly
  introduced dependencies for known vulnerabilities of moderate severity or higher.
- Describe the user-visible change, how you verified it and any checks you
  skipped. Highlight changes to permissions, data handling and desktop control.
