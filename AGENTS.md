# Working on rroute

See the [README](README.md) for setup, routing, and worker configuration.

- Run `just check` for the full local gate (formatting, Clippy, and tests).
  For focused tests, use `just test-unit '<module>::'` or
  `just test-target <target>`.
- Use `just check-fast-readonly` to check formatting. Keep hooks enabled and
  let the pre-commit hook format staged Rust changes. Test hook changes with
  a real commit in a disposable worktree.
- Exercise platform-specific behavior on the affected OS, including Linux
  worker changes. Report which checks ran.
- Use a lowercase imperative commit subject and wrap the message at 80 columns.
