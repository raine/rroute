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

# Routed build

From a fresh checkout on the client and Linux worker, build and install
`rroute` directly with Cargo. Use the same revision on both machines.
Keep the worker's bootstrap checkout outside the managed mirror hierarchy.

```sh
cargo build --locked --target-dir target
mkdir -p "$HOME/.local/bin"
install -m 755 target/debug/rroute "$HOME/.local/bin/rroute"
```

Add the install directory to the client's PATH. Both machines need Git and
rsync 3 on PATH. The Linux worker needs Rustup and a C toolchain, and its
noninteractive SSH environment must resolve Cargo and the installed
`rroute`. The client can set `RROUTE_WORKER` to an absolute path on the
worker.

Set `RROUTE_ROOT` in the worker environment to an existing, canonical,
writable directory on Linux. The worker creates the mirror at the client's
canonical checkout path, which must be below that root. Leave the mirror
path available for the worker to create. The worker's state directory
(`RROUTE_STATE`, default `~/.cache/rroute`) must live outside that root.

Run from the client checkout, replacing `linux-builder` with your batch-mode
SSH destination.

```sh
RROUTE_HOST=linux-builder just build
```

In the default automatic mode, `just build` tries the configured worker
first and falls back locally on a confirmed failure before launch.
A completed Linux build returns Cargo's exit status. If the connection drops
after dispatch and the outcome is unknown, `just build` returns a routing
error. Set `RROUTE=0` to build locally or `RROUTE=1` to require remote
execution.

The installed binaries serve the session while Cargo compiles the working
checkout, including local edits. Build artifacts stay on the machine that ran
Cargo. Repeat the direct bootstrap to update the installed binaries.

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
