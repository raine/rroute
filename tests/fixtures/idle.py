import fcntl
from importlib.machinery import SourceFileLoader
from importlib.util import module_from_spec, spec_from_loader
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch


loader = SourceFileLoader("idle", "scripts/rroute-idle")
idle = module_from_spec(spec_from_loader(loader.name, loader))
loader.exec_module(idle)
command_output = idle.output


class IdlePolicy(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name).resolve()
        self.runtime = self.root / "run"
        self.runtime.mkdir()
        self.config = self.root / "etc"
        self.units = self.root / "units"
        self.units.mkdir()
        self.record = self.runtime / "mark"
        self.state = self.root / "worker"
        self.state.mkdir()
        patches = patch.multiple(idle, CONFIG=self.config, RUNTIME=self.runtime, UNITS=self.units)
        patches.start()
        self.addCleanup(patches.stop)
        self.calls = []
        def capture(*args, **kwargs):
            if args == ("systemctl", "--version"):
                return "systemd 262\n"
            self.calls.append(args)
            return "b false" if args[0] == "busctl" else ""
        self.stub("output", capture)

    def stub(self, name, value):
        replacement = patch.object(idle, name, value)
        replacement.start()
        self.addCleanup(replacement.stop)

    def install(self):
        ownership = patch.object(idle.os, "chown")
        self.chown = ownership.start()
        self.addCleanup(ownership.stop)
        self.stub("pwd", type("Accounts", (), {
            "getpwnam": lambda _, user: type("Account", (), {"pw_uid": 1000})(),
        })())
        idle.install("worker", self.state, 1)

    def test_install_is_idempotent_and_disable_clears_wake(self):
        self.install()
        lock = self.config / "idle.lock"
        inode = lock.stat().st_ino
        self.assertIn("ExecStart=/usr/bin/python3 -I /usr/local/lib/rroute/idle-v1 check",
                      (self.units / "rroute-idle.service").read_text())
        self.assertIn("OnUnitInactiveSec=1min", (self.units / "rroute-idle.timer").read_text())
        self.record.write_text("10\n")
        self.calls.clear()
        idle.install("worker", self.state, 1)
        self.assertEqual(self.record.read_text(), "10\n")
        self.assertEqual(lock.stat().st_ino, inode)
        self.assertEqual(lock.stat().st_mode & 0o777, 0o400)
        self.chown.assert_called_with(lock, 1000, 0)
        self.assertEqual(self.calls, [("systemctl", "enable", "--now", "rroute-idle.timer")])
        wake = self.runtime / "wake-v1"
        wake.touch()
        idle.install("worker", self.state, 0)
        self.assertEqual(self.calls[-2:], [
            ("systemctl", "disable", "--now", "rroute-idle.timer"),
            ("systemctl", "stop", "rroute-idle.service"),
        ])
        self.assertFalse(wake.exists())
        self.assertFalse(self.record.exists())

    def test_active_contact_login_inhibitor_and_unarmed_suppress_suspend(self):
        self.install()
        self.calls.clear()
        with patch.object(idle.time, "monotonic", return_value=200), \
                patch.object(idle, "wake_target", return_value="aa:bb:cc:dd:ee:ff 192.0.2.255") as wol, \
                patch.object(idle, "inhibited", return_value=False) as inhibitor, \
                patch.object(idle, "recent_contact", return_value=0) as contact, \
                patch.object(idle, "last_input", return_value=0) as login:
            check = lambda: idle.check(1000, 1, self.state)
            self.record.write_text("0\n")
            with (self.config / "idle.lock").open("rb") as active:
                fcntl.flock(active, fcntl.LOCK_SH)
                check()
                self.assertEqual(self.record.read_text(), "200\n")
            self.record.write_text("0\n")
            contact.return_value = 141
            check()
            contact.return_value = 0
            login.return_value = 200
            check()
            login.return_value = 0
            inhibitor.return_value = True
            check()
            inhibitor.return_value = False
            self.record.write_text("0\n")
            target = wol.return_value
            wol.return_value = None
            check()
            self.assertFalse((self.runtime / "wake-v1").exists())
            self.assertEqual(self.calls, [])
            wol.return_value = target
            self.record.write_text("0\n")
            contact.return_value = 140
            check()
            self.assertEqual(self.calls[0], (
                "busctl", "--allow-interactive-authorization=no", "call",
                "org.freedesktop.login1", "/org/freedesktop/login1",
                "org.freedesktop.login1.Manager", "SuspendWithFlags", "t", "1",
            ))
            self.assertEqual(self.calls[1][-1], "PreparingForSleep")

    def test_suspend_error_preserves_command_diagnostics(self):
        error = subprocess.CalledProcessError(
            1, ["busctl", "SuspendWithFlags"], stderr="Operation denied due to active block inhibitor\n",
        )
        with patch.object(idle, "command", side_effect=error), patch.object(idle, "output", command_output):
            with self.assertRaisesRegex(OSError, "Operation denied due to active block inhibitor"):
                idle.login_manager("call", "SuspendWithFlags", "t", "1")

    def test_user_contact_rejects_symlink_and_fifo(self):
        import os
        path = self.state / "contact"
        path.symlink_to("/dev/zero")
        with self.assertRaises(OSError):
            idle.worker_contact(self.state)
        path.unlink()
        os.mkfifo(path)
        with self.assertRaises(ValueError):
            idle.worker_contact(self.state)


if __name__ == "__main__":
    unittest.main()
