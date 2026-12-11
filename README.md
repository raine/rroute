# rroute

Run a command from a Git checkout on a Linux worker over SSH. rroute syncs
local edits to a mirror at the same absolute path, streams the command's
output, and returns its exit status.

```sh
RROUTE_HOST=linux-builder rroute exec -- cargo build --locked
```

## Install the client and worker

From a fresh checkout on the client and Linux worker, build and install
`rroute` directly with Cargo. Use the same revision on both machines.
Keep the worker's bootstrap checkout outside the managed mirror hierarchy.

```sh
cargo build --locked --target-dir target
mkdir -p "$HOME/.local/bin"
install -m 755 target/debug/rroute "$HOME/.local/bin/rroute"
```

Add the install directory to the client's PATH. Both machines need Git and
rsync 3.1 or later in the 3.x series on PATH. The Linux worker needs Rustup and
a C toolchain. Its noninteractive SSH environment must resolve Cargo and the
installed `rroute`. The client can set `RROUTE_WORKER` to an absolute path
on the worker.

## Configure the worker

Install mbx and its Cargo shim on the worker. From the client, configure an
existing writable mirror root, the number of concurrent jobs, one mbx cache
for all mirrors, and the worker's absolute shim and optional tool directories.
Use the mirror root's canonical path. The client's canonical checkout path
must be below that root. Leave that
checkout path vacant on the worker so rroute can create the mirror. Keep
worker state (`RROUTE_STATE`, default `~/.cache/rroute`) outside the root.

```sh
export RROUTE_HOST=linux-builder
rroute machine setup /srv/mirrors 2 /var/cache/worker-mbx \
  /home/builder/.local/share/mbx/bin /home/builder/.local/bin
rroute machine status
```

Setup connects over batch-mode SSH and saves the configuration in the
worker's `RROUTE_STATE`.
The worker's `RROUTE_ROOT` and `RROUTE_SLOTS` environment settings override the
stored values. Use the same values for all invocations on the machine.
Routed commands search the shim directory first, then the supplied tool
directories. Repositories provision their own pinned toolchains and tools.

## Build this checkout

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

## Named routes

Put `rroute.toml` in the Git checkout root. Run `rroute run check` or
`rroute run nextest -- -p my-package` from that checkout. Arguments after
`--` are appended to the selected command and to its prepare hook.

```toml
[routes.check]
argv = ["checkle", "run", "check"]
remote_argv = ["checkle", "run", "remote-check"]
cwd = "root"
prepare = ["python3", "scripts/prepare-check.py"]
remote_env = { REQUIRE_PARITY = "1" }
pull = ["target/check-logs/"]
skip_pull_exit_codes = [78]
excludes = ["history"]

[routes.nextest]
argv = ["cargo", "nextest", "run"]
cwd = "root-only"
forward_env = ["RUST_LOG", "RUST_BACKTRACE"]
forward_env_prefixes = ["NEXTEST_"]
retry_exit_codes = [4]
```

`argv` is required. `remote_argv` defaults to `argv`. The default
`cwd = "caller"` preserves the working directory on either side. `"root"` runs
from the checkout root. `"root-only"` keeps the caller's directory and
requires the root for remote execution.

The optional `prepare` command runs once on the client from the checkout
root, including in forced-local mode. Its standard output must be a JSON
object. Use standard error for diagnostics. Either field can be omitted.

```json
{"local_only":"fixture blessing writes into this checkout","env":{"CHANGED_PACKAGES":"one\ntwo","EXPLICIT_EMPTY":""}}
```

A local-only reason sends automatic mode to local execution and causes
`RROUTE=1` to fail before SSH. Prepare values override the command's
environment on both sides. Remote commands get selected client variables,
overlaid by `remote_env` and then by prepare values. An unset forwarded
variable leaves the worker's environment entry alone. An empty value
overwrites it. `RROUTE_*`, `PATH`, and `MBX_CACHE_DIR` belong to the
router or worker. Use `RROUTE_SIDE` in recipes to select side-specific
steps. Invoke nested scripts directly or through `rroute exec`.

`retry_exit_codes` applies to a confirmed remote exit in automatic mode.
Set `replay_local = true` on a repeatable route to allow automatic local
replay when the remote outcome is unknown after dispatch. It defaults to
false. The remote command may already have run. Both kinds of local retry
reuse the prepare result.

Pulls run after remote completion, including failures, while the mirror is
still leased. Set `skip_pull_exit_codes` on a named route to skip pulls after
the listed normal remote exits in both automatic and forced-remote mode.
It defaults to an empty list. Use it for exits that occur before the command
produces fresh artifacts. `retry_exit_codes` still controls local retry.
Use ASCII letters, digits, dots, underscores, or hyphens in
checkout-relative directory names. Components cannot start with a hyphen.
A final slash is optional.
`rroute exec --pull target/check-logs/ -- COMMAND` uses the same pull
behavior.

## Check worker availability

For a reachability gate, use `rroute machine status`. It makes one read-only
SSH query with a 12-second deadline and never wakes the worker or records
contact.

- Exit `0` means the worker answered with a compatible protocol and passed
  its root, state path, and slot configuration checks. Standard output
  reports that the host is reachable.
- Exit `1` means SSH reported a confirmed connection failure, such as a
  refused connection, a connect timeout, or no route to the host.
- Exit `125` means the probe failed or could not establish reachability.
  This includes authentication, host-key, configuration, worker and
  protocol errors, and a query deadline with no conclusive SSH result.

Both failure outcomes report diagnostics on standard error. After selecting
the worker, run `RROUTE=1 rroute run --no-wake check` to require remote
execution without attempting to wake the machine.

## Idle suspend and wake

On Linux with systemd 257 and Python 3.9 or newer, an administrator can opt in to
idle suspend. From a trusted copy on the worker, install the versioned
helper before using it. Replace the worker account and canonical state path
with the values used by noninteractive SSH.

```sh
sudo install -D -o root -g root -m 755 scripts/rroute-idle /usr/local/lib/rroute/idle-v1
sudo /usr/bin/python3 -I /usr/local/lib/rroute/idle-v1 install \
  builder /home/builder/.cache/rroute 15
```

Use idle minutes `0` to disable the timer. The service checks Wake-on-LAN
arming on the default IPv4 interface. Inspect decisions with
`journalctl -u rroute-idle.service`.

The client uses directed broadcast and can also send the MAC address to a
batch-mode SSH relay selected by `RROUTE_WAKE_RELAY`. `rroute machine wake`
uses the same policy as ordinary routed execution. It can send one wake-up
after a successful contact, from one minute before the reported idle interval
up to `RROUTE_WAKE_HOURS` hours later (default 12). It waits up to
`RROUTE_WAKE_WAIT` seconds for the worker after delivery (default 30).
All clients on the account use the same `RROUTE_CLIENT_STATE` (default
`~/.cache/rroute-client`) and SSH destination to coordinate waking.
A failed delivery through both paths leaves the last contact eligible for a
retry. Configure the relay command to exit successfully after sending and to
return a nonzero exit only if it could not send. If the relay connection drops
after it may have sent a wake-up, that attempt counts against the contact.
During the resume window, rroute retries transient connection errors.
`rroute exec --no-wake -- COMMAND` attempts execution without waking the host.

## Development setup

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

Git runs the staged formatter from the shared Git directory, so linked
worktrees use the same installation.
