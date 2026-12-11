import json
import os
from pathlib import Path
import signal
import sys


side = os.environ["RROUTE_SIDE"]
print(json.dumps({
    "side": side,
    "argv": sys.argv[1:],
    "cwd": Path.cwd().name,
    "env": {key: os.environ.get(key) for key in [
        "CHANGED", "RUST_LOG", "RUST_BACKTRACE", "NEXTEST_EXAMPLE",
        "NEXTEST_MISSING", "PARITY", "UNSELECTED",
    ]},
}), flush=True)
if side == "remote":
    logs = Path("target/fixture-logs")
    logs.mkdir(parents=True, exist_ok=True)
    (logs / "failure").write_text("remote\n")
    (logs / ".GIT").mkdir(exist_ok=True)
    (logs / ".GIT" / "config").write_text("worker\n")
    if "signal" in sys.argv:
        os.kill(os.getpid(), signal.SIGILL)
    if "exit-255" in sys.argv:
        sys.exit(255)
    sys.exit(4)
sys.exit(7)
