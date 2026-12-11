# Local setup

Install Rustup, a C toolchain, Git, Bash, just, npm, and Python 3 (3.8 or
newer). Keep Rustup's shims and Cargo's install bin directory on PATH.
The pinned toolchain supplies Clippy and rustfmt.

```sh
just install-quality-tools
just install-hooks
just check
```

`just check` runs formatting, Clippy, and nextest on the local machine. Use it
to validate a fresh checkout or bootstrap development on a Linux worker.
Treat Linux failures as real. Use platform gates for OS-specific code and
exercise the affected behavior on its target OS.

# Validation

- Use `just check-fast-readonly` for a formatting check without building the
  crate and `just clippy` to lint all targets. Use `just clippy` or
  `just test` while the working tree has unformatted edits.
- Use `just test-unit '<module>::'` for focused binary unit tests and
  `just test-target <target>` for one integration test target. These reuse
  the target directory used by `just test`.
- Run checks that cover the changed behavior. For hook changes, exercise a
  real commit in a disposable worktree. Run `just check` for changes that
  need the full local gate. Keep the command output and report what ran.

# Hooks

`just install-hooks` sets a relative `core.hooksPath` for the repository.
Git resolves it in the active worktree. The staged formatter is installed
in the shared Git directory, so linked worktrees use the same installation.

Keep hooks enabled. Stage the Rust edits you want to commit and let the
pre-commit hook format those edits with git-format-staged. Run formatting
checks in read-only mode to preserve the staging boundary. Use a lowercase,
imperative commit subject and wrap the message at 80 characters.
