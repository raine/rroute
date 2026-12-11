#!/usr/bin/env python3
import os
from pathlib import Path
import shlex
import struct
import subprocess
import sys
import threading
import time


root = Path(os.environ["FIXTURE_ROOT"])
mode = os.environ.get("FAKE_SSH", "")
host = sys.argv[sys.argv.index("--") + 1] if "--" in sys.argv else None
if host == "relay":
    with (root / "relay.log").open("a") as log:
        log.write(sys.argv[-1] + "\n")
    if mode == "asleep":
        (root / "awake").touch()
    sys.exit(0)
start = next(i for i, arg in enumerate(sys.argv) if arg.startswith("exec "))
command = shlex.split(sys.argv[start])[1:] + sys.argv[start + 1 :]
incoming = sys.stdin.buffer
outgoing = sys.stdout.buffer


def mirror(path):
    return root / "remote" / Path(os.fsdecode(path)).relative_to(root / "local")


if command[1] == "_transfer":
    command[2] = str(mirror(command[2]))
    if path := os.environ.get("FIXTURE_TRANSFER_PATH"):
        os.environ["PATH"] = path
    if command[4] == "pull" and mode == "hold-pull":
        (root / "pull-started").touch()
        deadline = time.monotonic() + 10
        while not (root / "pull-finish").exists() and time.monotonic() < deadline:
            time.sleep(0.02)
    os.execvp(command[0], command)

with (root / "ssh.log").open("a") as log:
    log.write("ssh\n")
if mode in {"offline", "asleep"} and not (root / "awake").exists():
    print("ssh: connect to host fixture port 22: Operation timed out", file=sys.stderr)
    sys.exit(255)
if mode == "unauthorized":
    print("fixture: Permission denied (publickey).", file=sys.stderr)
    sys.exit(255)
if mode == "host-key":
    print("Host key verification failed.", file=sys.stderr)
    sys.exit(255)
if mode == "proxy-offline":
    print("channel 0: open failed: connect failed: No route to host", file=sys.stderr)
    print("stdio forwarding failed", file=sys.stderr)
    print("kex_exchange_identification: Connection closed by remote host", file=sys.stderr)
    print("Connection closed by UNKNOWN port 65535", file=sys.stderr)
    sys.exit(255)
if mode == "mixed-error":
    print("ssh: connect to host fixture port 22: Operation timed out", file=sys.stderr)
    print("fixture: Permission denied (publickey).", file=sys.stderr)
    sys.exit(255)
if mode == "multi-offline":
    print("ssh: connect to host fixture port 22: No route to host", file=sys.stderr)
    print("ssh: connect to host fixture port 22: Operation timed out", file=sys.stderr)
    sys.exit(255)
if mode == "stalled":
    time.sleep(60)
if mode == "unknown-255":
    sys.exit(255)
if mode in {"resume-reset", "resume-auth", "resume-worker-error"} and command[1:] == ["_machine", "probe"]:
    count = (root / "ssh.log").read_text().count("\n")
    if count == 2:
        print("ssh: connect to host fixture port 22: Operation timed out", file=sys.stderr)
        sys.exit(255)
    if count == 3:
        if mode == "resume-reset":
            print("Connection reset by 192.0.2.1 port 22", file=sys.stderr)
        elif mode == "resume-worker-error":
            outgoing.write(b"RROUTE\x00\x04invalid response")
            sys.exit(0)
        else:
            print("fixture: Permission denied (publickey).", file=sys.stderr)
        sys.exit(255)
if mode == "incompatible":
    outgoing.write(b"RROUTE\x00\x01")
    sys.exit(0)
if mode == "incompatible-await-eof":
    outgoing.write(b"RROUTE\x00\x01")
    outgoing.flush()
    incoming.read()
    (root / "ssh-eof").touch()
    sys.exit(0)
if mode == "nonblocking":
    os.set_blocking(2, False)

if command[1] == "_machine":
    if command[2] == "probe" and (target := os.environ.get("WAKE_TARGET")):
        outgoing.write(b"RROUTE\x00\x04" + os.fsencode(target) + b"\n")
        sys.exit(0)
    os.execvp(command[0], command)

# A separate login does not inherit the client's route fixture variables.
worker_env = {
    key: value for key, value in os.environ.items()
    if key not in {"CHANGED", "RUST_LOG", "RUST_BACKTRACE", "UNSELECTED", "PARITY"}
    and not key.startswith("NEXTEST_")
}
worker_env.update(CHANGED="worker", RUST_LOG="warn", NEXTEST_MISSING="worker")
worker = subprocess.Popen(
    command, env=worker_env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
)


def frames(source):
    while header := source.read(5):
        tag, size = struct.unpack(">BI", header)
        yield tag, source.read(size)


def send(target, tag, body):
    target.write(struct.pack(">BI", tag, len(body)) + body)
    target.flush()


def control():
    try:
        for tag, body in frames(incoming):
            if tag == 1:
                path, *fields = body.split(b"\0")
                body = b"\0".join([os.fsencode(mirror(path)), *fields])
            if tag == 11 and body:
                parts = [
                    os.fsencode(mirror(path))
                    for path in body.split(b"\0")[:-1]
                    if Path(os.fsdecode(path)).is_relative_to(root / "local")
                ]
                body = b"\0".join(parts) + b"\0"
            send(worker.stdin, tag, body)
    except BrokenPipeError:
        pass
    finally:
        worker.stdin.close()


threading.Thread(target=control, daemon=True).start()
outgoing.write(worker.stdout.read(8))
outgoing.flush()
for tag, body in frames(worker.stdout):
    if (tag == 6 and mode == "disconnect") or (tag == 4 and mode == "drop"):
        os._exit(255)
    send(outgoing, tag, body)
    if tag == 6 and mode == "after-completion":
        os._exit(255)
sys.exit(worker.wait())
