use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let output = Command::new("mktemp").arg("-d").output().unwrap();
        assert!(output.status.success());
        let root = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
        let fixture = Self(root);
        for dir in ["caller", "mirror", "bin"] {
            fs::create_dir(fixture.0.join(dir)).unwrap();
        }
        symlink(env!("CARGO_BIN_EXE_rroute"), fixture.0.join("bin/rroute")).unwrap();
        let ssh = fixture.0.join("bin/ssh");
        fs::write(
            &ssh,
            r#"#!/bin/sh
printf 'ssh\n' >> "$SSH_LOG"
for command do :; done
case "$FAKE_SSH" in
    offline) exit 255 ;;
    incompatible) printf 'RROUTE\000\002'; exit 0 ;;
    nonblocking)
        exec python3 -c '
import os, sys
os.set_blocking(2, False)
os.execl("/bin/sh", "sh", "-c", sys.argv[1])
' "$command"
        ;;
    disconnect|after-completion)
        exec python3 -c '
import os, struct, subprocess, sys

with subprocess.Popen(["/bin/sh", "-c", sys.argv[1]], stdout=subprocess.PIPE) as worker:
    wire = sys.stdout.buffer
    wire.write(worker.stdout.read(8))
    wire.flush()
    while header := worker.stdout.read(5):
        tag, size = struct.unpack(">BI", header)
        payload = worker.stdout.read(size)
        if tag != 6 or os.environ["FAKE_SSH"] == "after-completion":
            wire.write(header + payload)
            wire.flush()
        if tag == 6:
            worker.kill()
            sys.exit(255)
' "$command"
        ;;
    *) exec /bin/sh -c "$command" ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(ssh, fs::Permissions::from_mode(0o755)).unwrap();
        fixture
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rroute"));
        command
            .current_dir(self.0.join("caller"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.0.join("bin").display()),
            )
            .env("SSH_LOG", self.0.join("ssh.log"))
            .env("RROUTE_HOST", "fixture")
            .env("RROUTE_MIRROR", self.0.join("mirror"))
            .env_remove("RROUTE_WORKER")
            .env_remove("RROUTE")
            .env_remove("RROUTE_SIDE")
            .env_remove("FAKE_SSH")
            .arg("exec");
        command
    }

    fn ssh_calls(&self) -> usize {
        let log = self.0.join("ssh.log");
        if log.exists() {
            fs::read_to_string(log).unwrap().lines().count()
        } else {
            0
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn assert_status(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn remote_completion_preserves_exit_codes_streams_and_arguments() {
    let fixture = Fixture::new();
    for code in [75, 76, 127, 255] {
        let output = fixture
            .command()
            .args([
                "--", "sh", "-c",
                "printf 'run\n' >> runs; printf '<%s>\n' \"$2\" \"$3\"; printf '%s' \"$RROUTE_SIDE\" >&2; exit \"$1\"",
                "fixture", &code.to_string(), "a b; '*' $(no)", "",
            ])
            .output()
            .unwrap();
        assert_status(&output, code);
        assert_eq!(output.stdout, b"<a b; '*' $(no)>\n<>\n");
        assert_eq!(output.stderr, b"remote");
    }
    assert_eq!(fixture.ssh_calls(), 4);
    assert_eq!(
        fs::read(fixture.0.join("mirror/runs")).unwrap(),
        b"run\nrun\nrun\nrun\n"
    );
    assert!(!fixture.0.join("caller/runs").exists());
}

#[test]
fn unavailable_workers_fall_back_in_the_callers_directory() {
    for scenario in ["offline", "incompatible"] {
        let fixture = Fixture::new();
        let output = fixture
            .command()
            .env("FAKE_SSH", scenario)
            .args([
                "--",
                "sh",
                "-c",
                "printf '%s' \"$RROUTE_SIDE\" > here; exit 3",
            ])
            .output()
            .unwrap();
        assert_status(&output, 3);
        assert_eq!(fs::read(fixture.0.join("caller/here")).unwrap(), b"local");
        assert_eq!(fixture.ssh_calls(), 1);
    }
}

#[test]
fn forced_remote_requires_an_available_worker() {
    for scenario in ["offline", "incompatible"] {
        let fixture = Fixture::new();
        let output = fixture
            .command()
            .env("RROUTE", "1")
            .env("FAKE_SSH", scenario)
            .args(["--", "touch", "here"])
            .output()
            .unwrap();
        assert_status(&output, 125);
        assert!(!output.stderr.is_empty());
        assert!(!fixture.0.join("caller/here").exists());
        assert_eq!(fixture.ssh_calls(), 1);
    }
}

#[test]
fn no_host_runs_locally_unless_remote_is_forced() {
    let fixture = Fixture::new();
    let local = fixture
        .command()
        .env_remove("RROUTE_HOST")
        .args(["--", "touch", "here"])
        .output()
        .unwrap();
    assert_status(&local, 0);
    assert!(fixture.0.join("caller/here").exists());
    let remote = fixture
        .command()
        .env_remove("RROUTE_HOST")
        .env("RROUTE", "1")
        .args(["--", "touch", "wrong-side"])
        .output()
        .unwrap();
    assert_status(&remote, 125);
    assert!(!fixture.0.join("caller/wrong-side").exists());
    assert_eq!(fixture.ssh_calls(), 0);
}

#[test]
fn forced_local_and_local_only_bypass_ssh() {
    let fixture = Fixture::new();
    let local = fixture
        .command()
        .env("RROUTE", "0")
        .args(["--", "sh", "-c", "printf '%s' \"$RROUTE_SIDE\""])
        .output()
        .unwrap();
    assert_status(&local, 0);
    assert_eq!(local.stdout, b"local");
    let local_only = fixture
        .command()
        .args(["--local-only", "--", "true"])
        .output()
        .unwrap();
    assert_status(&local_only, 0);
    let conflict = fixture
        .command()
        .env("RROUTE", "1")
        .args(["--local-only", "--", "true"])
        .output()
        .unwrap();
    assert_status(&conflict, 125);
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("local-only"));
    assert_eq!(fixture.ssh_calls(), 0);
}

#[test]
fn nested_exec_keeps_its_side_and_working_directory() {
    for (mode, nested_mode, side, dir, calls) in [
        ("0", "1", b"local".as_slice(), "caller", 0),
        ("1", "0", b"remote".as_slice(), "mirror", 1),
    ] {
        let fixture = Fixture::new();
        let output = fixture
            .command()
            .env("RROUTE", mode)
            .args([
                "--",
                "env",
                &format!("RROUTE={nested_mode}"),
                "rroute",
                "exec",
                "--",
                "sh",
                "-c",
                "printf '%s' \"$RROUTE_SIDE\" > nested",
            ])
            .output()
            .unwrap();
        assert_status(&output, 0);
        assert_eq!(fs::read(fixture.0.join(dir).join("nested")).unwrap(), side);
        assert_eq!(fixture.ssh_calls(), calls);
    }
}

#[test]
fn loss_of_completion_does_not_replay_a_dispatched_command() {
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .env("FAKE_SSH", "disconnect")
        .args(["--", "touch", "ran"])
        .output()
        .unwrap();
    assert_status(&output, 125);
    assert!(String::from_utf8_lossy(&output.stderr).contains("outcome unknown"));
    assert!(fixture.0.join("mirror/ran").exists());
    assert!(!fixture.0.join("caller/ran").exists());
}

#[test]
fn a_received_completion_survives_ssh_failure() {
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .env("FAKE_SSH", "after-completion")
        .args(["--", "sh", "-c", "touch ran; exit 76"])
        .output()
        .unwrap();
    assert_status(&output, 76);
    assert!(fixture.0.join("mirror/ran").exists());
    assert!(!fixture.0.join("caller/ran").exists());
}

#[test]
fn ssh_stderr_flags_do_not_affect_forwarding_child_streams() {
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .env("FAKE_SSH", "nonblocking")
        .args([
            "--",
            "python3",
            "-c",
            "import os; [(os.write(1, b'o' * 4096), os.write(2, b'e' * 4096)) for _ in range(128)]",
        ])
        .output()
        .unwrap();
    assert_status(&output, 0);
    assert_eq!(output.stdout, vec![b'o'; 512 * 1024]);
    assert_eq!(output.stderr, vec![b'e'; 512 * 1024]);
}

#[test]
fn worker_errors_are_distinct_from_child_completions() {
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .arg("--")
        .arg(fixture.0.join("no-such-command"))
        .output()
        .unwrap();
    assert_status(&output, 125);
    assert!(String::from_utf8_lossy(&output.stderr).contains("worker failed: cannot launch"));
}

#[test]
fn a_busy_mirror_falls_back_before_dispatch() {
    let fixture = Fixture::new();
    let lease = fs::File::open(fixture.0.join("mirror")).unwrap();
    lease.try_lock().unwrap();
    let output = fixture
        .command()
        .args(["--", "touch", "ran"])
        .output()
        .unwrap();
    assert_status(&output, 0);
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot lease mirror"));
    assert!(!fixture.0.join("mirror/ran").exists());
    assert!(fixture.0.join("caller/ran").exists());
}
