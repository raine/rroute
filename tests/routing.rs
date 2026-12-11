use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};
use std::{env, fs};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let output = Command::new("mktemp").arg("-d").output().unwrap();
        assert!(output.status.success());
        let root = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
        let fixture = Self(root.canonicalize().unwrap());
        for dir in ["local/checkout", "remote", "bin"] {
            fs::create_dir_all(fixture.0.join(dir)).unwrap();
        }
        fixture.git(&["init", "-q"]);
        symlink(env!("CARGO_BIN_EXE_rroute"), fixture.0.join("bin/rroute")).unwrap();
        let ssh = fixture.0.join("bin/ssh");
        fs::write(&ssh, include_str!("fixtures/ssh.py")).unwrap();
        fs::set_permissions(ssh, fs::Permissions::from_mode(0o755)).unwrap();
        fixture
    }

    fn git(&self, args: &[&str]) {
        assert!(
            Command::new("git")
                .current_dir(self.0.join("local/checkout"))
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }

    fn command(&self) -> Command {
        let mut command = self.router();
        command.args(["exec", "--no-wake"]);
        command
    }

    fn router(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_rroute"));
        command
            .current_dir(self.0.join("local/checkout"))
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.0.join("bin").display(),
                    env::var("PATH").unwrap()
                ),
            )
            .env("FIXTURE_ROOT", &self.0)
            .env("RROUTE_HOST", "fixture")
            .env("RROUTE_ROOT", self.0.join("remote"))
            .env("RROUTE_STATE", self.0.join("state"))
            .env("RROUTE_CLIENT_STATE", self.0.join("client"))
            .env("RROUTE_SLOTS", "2")
            .env_remove("RROUTE_CHECKOUT_WAIT")
            .env_remove("RROUTE_SLOT_WAIT")
            .env_remove("RROUTE_MBX")
            .env_remove("RROUTE_WORKER")
            .env_remove("RROUTE")
            .env_remove("RROUTE_SIDE")
            .env_remove("RROUTE_WAKE_HOURS")
            .env_remove("RROUTE_WAKE_WAIT")
            .env_remove("RROUTE_WAKE_RELAY")
            .env_remove("FAKE_SSH")
            .env_remove("FIXTURE_TRANSFER_PATH")
            .env_remove("WAKE_TARGET");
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

fn route_fixture() -> Fixture {
    let fixture = Fixture::new();
    let checkout = fixture.0.join("local/checkout");
    for directory in ["subdir", "target"] {
        fs::create_dir(checkout.join(directory)).unwrap();
    }
    for (name, contents) in [
        ("rroute.toml", include_str!("fixtures/routes.toml")),
        ("consumer.py", include_str!("fixtures/route-consumer.py")),
        (
            "subdir/consumer.py",
            include_str!("fixtures/route-consumer.py"),
        ),
        ("prepare.py", include_str!("fixtures/route-prepare.py")),
    ] {
        fs::write(checkout.join(name), contents).unwrap();
    }
    fixture
}

fn route_command(fixture: &Fixture, name: &str) -> Command {
    let mut command = fixture.router();
    command
        .args(["run", "--no-wake", name])
        .env("RUST_LOG", "")
        .env("RUST_BACKTRACE", "full")
        .env("NEXTEST_EXAMPLE", "a\nb")
        .env("CHANGED", "old")
        .env("UNSELECTED", "client")
        .env_remove("NEXTEST_MISSING")
        .env_remove("PARITY")
        .env_remove("BLESS");
    command
}

fn route_records(output: &Output) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn named_routes_prepare_forward_and_pull_after_failure() {
    let fixture = route_fixture();
    for (mode, arguments, changed, inherited) in [
        ("auto", &[][..], "", "worker"),
        ("1", &["--", "one", "two"], "one\ntwo", ""),
    ] {
        let mut command = route_command(&fixture, "check");
        if inherited.is_empty() {
            command.env("NEXTEST_MISSING", "");
        }
        let output = command
            .current_dir(fixture.0.join("local/checkout/subdir"))
            .env("RROUTE", mode)
            .args(arguments)
            .output()
            .unwrap();
        assert_status(&output, 4);
        let records = route_records(&output);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["side"], "remote");
        assert_eq!(records[0]["argv"][0], "remote");
        assert_eq!(records[0]["cwd"], "checkout");
        assert_eq!(
            records[0]["env"],
            serde_json::json!({
                "CHANGED": changed, "RUST_LOG": "", "RUST_BACKTRACE": "full",
                "NEXTEST_EXAMPLE": "a\nb", "NEXTEST_MISSING": inherited, "PARITY": "1",
                "UNSELECTED": null,
            })
        );
    }
    assert_eq!(
        fs::read(fixture.0.join("local/checkout/target/fixture-logs/failure")).unwrap(),
        b"remote\n"
    );
    assert!(
        !fixture
            .0
            .join("local/checkout/target/fixture-logs/.GIT")
            .exists()
    );
    assert!(!fixture.0.join("client").exists());
}

#[test]
fn named_route_skips_pulls_only_for_configured_normal_remote_exits() {
    for (mode, skip_codes, outcome, expected, pulled) in [
        ("1", "skip_pull_exit_codes = [78, 143]", "78", 78, false),
        ("auto", "skip_pull_exit_codes = [78, 143]", "78", 7, false),
        ("1", "skip_pull_exit_codes = [78, 143]", "1", 1, true),
        ("1", "", "78", 78, true),
        ("1", "skip_pull_exit_codes = [15, 143]", "signal", 143, true),
    ] {
        let fixture = Fixture::new();
        let seed = fixture
            .command()
            .env("RROUTE", "1")
            .args([
                "--",
                "sh",
                "-ec",
                "mkdir -p target/logs; echo old > target/logs/remote-only",
            ])
            .output()
            .unwrap();
        assert_status(&seed, 0);

        let checkout = fixture.0.join("local/checkout");
        fs::write(
            checkout.join("rroute.toml"),
            format!(
                r#"
[routes.check]
argv = ["sh", "-ec", 'test "$RROUTE_SIDE" = local; exit 7', "fixture"]
remote_argv = ["sh", "-ec", 'case "$1" in 1) echo fresh > target/logs/remote-only;; signal) kill -TERM $$;; esac; exit "$1"', "fixture"]
pull = ["target/logs/"]
retry_exit_codes = [78]
{skip_codes}
"#
            ),
        )
        .unwrap();
        let output = route_command(&fixture, "check")
            .env("RROUTE", mode)
            .args(["--", outcome])
            .output()
            .unwrap();
        assert_status(&output, expected);
        if mode == "auto" {
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("remote command exited 78; running locally")
            );
        }

        let contents = if outcome == "1" { "fresh\n" } else { "old\n" };
        let relative = "target/logs/remote-only";
        assert_eq!(
            fs::read_to_string(fixture.0.join("remote/checkout").join(relative)).unwrap(),
            contents
        );
        let local = checkout.join(relative);
        if pulled {
            assert_eq!(fs::read_to_string(local).unwrap(), contents);
        } else {
            assert!(!checkout.join("target/logs").exists());
        }
    }
}

#[test]
fn invalid_route_modes_and_pull_paths_fail_before_prepare_or_ssh() {
    let fixture = route_fixture();
    for (key, value) in [
        ("RROUTE", "typo"),
        ("RROUTE_SIDE", "typo"),
        ("RROUTE_SIDE", "local"),
    ] {
        let output = route_command(&fixture, "check")
            .env(key, value)
            .output()
            .unwrap();
        assert_status(&output, 125);
    }
    for path in [".GIT", "nested/.GIT/", ".RROUTE-OWNER", "-logs"] {
        let output = fixture
            .command()
            .args(["--pull", path, "--", "true"])
            .output()
            .unwrap();
        assert_status(&output, 125);
        assert!(String::from_utf8_lossy(&output.stderr).contains("invalid pull path"));
    }
    assert!(
        !fixture
            .0
            .join("local/checkout/target/prepare-count")
            .exists()
    );
    assert_eq!(fixture.ssh_calls(), 0);
}

#[test]
fn named_route_local_constraints_are_decided_before_ssh() {
    let fixture = route_fixture();
    let subdir = fixture.0.join("local/checkout/subdir");
    for (mode, expected) in [("0", 7), ("auto", 7), ("1", 125)] {
        let output = route_command(&fixture, "check")
            .current_dir(&subdir)
            .env("RROUTE", mode)
            .env("BLESS", "")
            .output()
            .unwrap();
        assert_status(&output, expected);
        if expected == 7 {
            let records = route_records(&output);
            assert_eq!(records[0]["cwd"], "checkout");
            assert_eq!(records[0]["argv"][0], "local");
            assert_eq!(records[0]["env"]["CHANGED"], "");
            assert_eq!(records[0]["env"]["PARITY"], serde_json::Value::Null);
        }
        if mode != "0" {
            assert!(String::from_utf8_lossy(&output.stderr).contains("fixture blessing"));
        }
    }
    for (mode, expected) in [("auto", 7), ("1", 125)] {
        let output = route_command(&fixture, "nextest")
            .current_dir(&subdir)
            .env("RROUTE", mode)
            .output()
            .unwrap();
        assert_status(&output, expected);
        if expected == 7 {
            assert_eq!(route_records(&output)[0]["cwd"], "subdir");
        }
        assert!(String::from_utf8_lossy(&output.stderr).contains("requires the checkout root"));
    }
    assert_eq!(fixture.ssh_calls(), 0);
}

#[test]
fn named_route_retries_only_configured_normal_exits_in_automatic_mode() {
    for (mode, ssh, args, expected, sides) in [
        ("auto", "", &["one", "two"][..], 7, &["remote", "local"][..]),
        ("1", "", &[], 4, &["remote"]),
        ("0", "", &[], 7, &["local"]),
        ("auto", "offline", &[], 7, &["local"]),
        ("auto", "disconnect", &[], 125, &["remote"]),
        ("auto", "", &["signal"], 132, &["remote"]),
    ] {
        let fixture = route_fixture();
        let output = route_command(&fixture, "nextest")
            .env("RROUTE", mode)
            .env("FAKE_SSH", ssh)
            .arg("--")
            .args(args)
            .output()
            .unwrap();
        assert_status(&output, expected);
        let records = route_records(&output);
        assert_eq!(records.len(), sides.len());
        for (record, &side) in records.iter().zip(sides) {
            assert_eq!(record["side"], side);
            assert_eq!(record["env"]["CHANGED"], args.join("\n"));
            if side == "local" {
                assert_eq!(record["env"]["NEXTEST_MISSING"], serde_json::Value::Null);
            }
        }
        assert_eq!(
            fs::read(fixture.0.join("local/checkout/target/prepare-count")).unwrap(),
            b"prepare\n"
        );
    }
}

#[test]
fn named_route_replay_for_lost_completion_requires_automatic_opt_in() {
    for (name, mode, ssh, expected, sides) in [
        ("nextest", "auto", "disconnect", 125, &["remote"][..]),
        ("repeatable", "auto", "disconnect", 7, &["remote", "local"]),
        ("repeatable", "1", "disconnect", 125, &["remote"]),
        ("repeatable", "auto", "", 255, &["remote"]),
    ] {
        let fixture = route_fixture();
        let output = route_command(&fixture, name)
            .env("RROUTE", mode)
            .env("FAKE_SSH", ssh)
            .args(["--", "exit-255"])
            .output()
            .unwrap();
        assert_status(&output, expected);
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).contains("outcome unknown"),
            ssh == "disconnect"
        );
        let records = route_records(&output);
        assert_eq!(records.len(), sides.len());
        for (record, &side) in records.iter().zip(sides) {
            assert_eq!(record["side"], side);
            assert_eq!(record["env"]["CHANGED"], "exit-255");
        }
        assert_eq!(
            fs::read(fixture.0.join("local/checkout/target/prepare-count")).unwrap(),
            b"prepare\n"
        );
    }
}

#[test]
fn rejected_handshake_closes_ssh_input() {
    let fixture = Fixture::new();
    let output = fixture
        .router()
        .env("FAKE_SSH", "incompatible-await-eof")
        .env("RROUTE", "1")
        .args(["exec", "--no-wake", "--", "true"])
        .output()
        .unwrap();
    assert_status(&output, 125);
    assert!(String::from_utf8_lossy(&output.stderr).contains("incompatible worker handshake"));
    assert!(fixture.0.join("ssh-eof").exists());
}

#[test]
fn routed_wake_only_reprobes_a_confirmed_connection_failure() {
    for (mode, calls, error) in [
        ("proxy-offline", 2, "is unreachable"),
        ("mixed-error", 1, "Permission denied"),
    ] {
        let fixture = Fixture::new();
        let output = fixture
            .router()
            .env("FAKE_SSH", mode)
            .env("RROUTE", "1")
            .args(["exec", "--", "true"])
            .output()
            .unwrap();
        assert_status(&output, 125);
        assert!(String::from_utf8_lossy(&output.stderr).contains(error));
        assert_eq!(fixture.ssh_calls(), calls);
        assert!(!fixture.0.join("relay.log").exists());
    }
}

#[test]
fn worker_rejects_state_inside_mirror_root_before_recording_activity() {
    let fixture = Fixture::new();
    let root = fixture.0.join("remote");
    let state = root.join("session-state");
    let output = fixture
        .command()
        .env("RROUTE_STATE", &state)
        .env("RROUTE", "1")
        .args(["--", "echo", "dispatched"])
        .output()
        .unwrap();
    assert_status(&output, 125);
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("RROUTE_STATE must be outside"));
    assert!(!state.exists());

    let alias = fixture.0.join("remote-alias");
    symlink(&root, &alias).unwrap();
    let state = alias.join("transfer-state");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("canary"), "keep").unwrap();
    let output = fixture
        .router()
        .env("RROUTE_STATE", &state)
        .arg("_transfer")
        .arg(root.join("checkout"))
        .args(["token", "upload", "--server", ".", "."])
        .output()
        .unwrap();
    assert_status(&output, 125);
    assert!(String::from_utf8_lossy(&output.stderr).contains("RROUTE_STATE must be outside"));
    assert_eq!(fs::read(state.join("canary")).unwrap(), b"keep");
    assert_eq!(fs::read_dir(state).unwrap().count(), 1);
}

#[test]
fn machine_status_distinguishes_unreachable_from_probe_errors() {
    let fixture = Fixture::new();
    for (index, (mode, worker, code, message)) in [
        ("", "rroute", 0, ""),
        ("offline", "rroute", 1, "Operation timed out"),
        ("multi-offline", "rroute", 1, "No route to host"),
        ("proxy-offline", "rroute", 1, "No route to host"),
        ("unauthorized", "rroute", 125, "Permission denied"),
        ("mixed-error", "rroute", 125, "Permission denied"),
        ("host-key", "rroute", 125, "Host key verification failed"),
        ("unknown-255", "rroute", 125, "exit status: 255"),
        (
            "incompatible",
            "rroute",
            125,
            "unexpected worker status response",
        ),
        ("", "missing-worker", 125, "No such file or directory"),
    ]
    .into_iter()
    .enumerate()
    {
        let output = fixture
            .router()
            .env("FAKE_SSH", mode)
            .env("RROUTE_WORKER", worker)
            .env("RROUTE_WAKE_RELAY", "relay")
            .args(["machine", "status"])
            .output()
            .unwrap();
        assert_status(&output, code);
        assert_eq!(fixture.ssh_calls(), index + 1);
        if code == 0 {
            assert_eq!(output.stdout, b"\"fixture\" is reachable\n");
            assert!(output.stderr.is_empty());
        } else {
            assert!(output.stdout.is_empty());
            assert!(String::from_utf8_lossy(&output.stderr).contains(message));
        }
        for path in ["state", "client", "relay.log"] {
            assert!(!fixture.0.join(path).exists(), "{path} was created");
        }
    }
    let output = fixture
        .router()
        .env_remove("RROUTE_ROOT")
        .args(["machine", "status"])
        .output()
        .unwrap();
    assert_status(&output, 125);
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("worker requires RROUTE_ROOT"));
    assert!(!fixture.0.join("state").exists());
    let state = fixture.0.join("dangling-state");
    symlink(fixture.0.join("remote/state"), &state).unwrap();
    let output = fixture
        .router()
        .env("RROUTE_STATE", &state)
        .args(["machine", "status"])
        .output()
        .unwrap();
    assert_status(&output, 125);
    assert!(output.stdout.is_empty());
    assert!(!fixture.0.join("remote/state").exists());
}

#[test]
fn machine_status_has_a_deadline_for_an_inconclusive_probe() {
    let fixture = Fixture::new();
    let start = Instant::now();
    let output = fixture
        .router()
        .env("FAKE_SSH", "stalled")
        .args(["machine", "status"])
        .output()
        .unwrap();
    assert_status(&output, 125);
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("SSH probe timed out"));
    assert_eq!(fixture.ssh_calls(), 1);
    assert!(start.elapsed() < Duration::from_secs(16));
    assert!(!fixture.0.join("state").exists());
    assert!(!fixture.0.join("client").exists());
}

#[test]
fn status_and_no_wake_leave_wake_cache_alone() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("local/checkout/rroute.toml"),
        "[routes.check]\nargv = [\"true\"]\n",
    )
    .unwrap();
    assert_status(
        &fixture
            .router()
            .args(["machine", "status"])
            .output()
            .unwrap(),
        0,
    );
    assert!(!fixture.0.join("state").exists());
    assert!(!fixture.0.join("client").exists());
    let worker_state = fixture.0.join("state");
    fs::create_dir(&worker_state).unwrap();
    let contact = worker_state.join("contact");
    let previous_contact = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1234);
    fs::File::create(&contact)
        .unwrap()
        .set_modified(previous_contact)
        .unwrap();
    let target = "aa:bb:cc:dd:ee:ff 127.0.0.1 1";
    assert_status(
        &fixture
            .router()
            .env("WAKE_TARGET", target)
            .args(["machine", "wake"])
            .output()
            .unwrap(),
        0,
    );
    let state = fixture.0.join("client");
    let record = fs::read_dir(&state)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_none())
        .unwrap();
    let original = fs::read(&record).unwrap();
    for (args, mode, code) in [
        (&["machine", "status"][..], "", 0),
        (&["machine", "status"][..], "asleep", 1),
        (&["exec", "--no-wake", "--", "true"][..], "asleep", 125),
        (&["run", "--no-wake", "check"][..], "", 0),
        (&["run", "--no-wake", "check"][..], "asleep", 125),
    ] {
        assert_status(
            &fixture
                .router()
                .args(args)
                .env("FAKE_SSH", mode)
                .env("RROUTE", "1")
                .env("RROUTE_WAKE_RELAY", "relay")
                .output()
                .unwrap(),
            code,
        );
        assert_eq!(fs::read(&record).unwrap(), original);
        if args == ["machine", "status"] {
            assert_eq!(
                fs::metadata(&contact).unwrap().modified().unwrap(),
                previous_contact
            );
            assert_eq!(fs::read_dir(&worker_state).unwrap().count(), 1);
        }
    }
    assert!(!fixture.0.join("relay.log").exists());
    assert_status(
        &fixture.router().args(["machine", "wake"]).output().unwrap(),
        0,
    );
    assert!(
        !record.exists(),
        "disabled timer must clear a cached wake target"
    );
}

#[test]
fn concurrent_wake_uses_the_relay_once() {
    let fixture = Fixture::new();
    let target = "aa:bb:cc:dd:ee:ff 127.0.0.1 1";
    assert_status(
        &fixture
            .router()
            .env("WAKE_TARGET", target)
            .args(["machine", "wake"])
            .output()
            .unwrap(),
        0,
    );
    let launch = |args: &[&str]| {
        fixture
            .router()
            .env("FAKE_SSH", "asleep")
            .env("RROUTE_WAKE_RELAY", "relay")
            .env("RROUTE_WAKE_WAIT", "1")
            .env("RROUTE", "1")
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let args = ["exec", "--", "sh", "-c", "test \"$RROUTE_SIDE\" = remote"];
    let (a, b) = (launch(&args), launch(&args));
    assert_status(&a.wait_with_output().unwrap(), 0);
    assert_status(&b.wait_with_output().unwrap(), 0);
    assert_eq!(
        fs::read_to_string(fixture.0.join("relay.log")).unwrap(),
        "aa:bb:cc:dd:ee:ff\n"
    );
}

#[test]
fn direct_wake_is_attempted_once_and_auth_errors_preserve_the_attempt() {
    let fixture = Fixture::new();
    assert_status(
        &fixture
            .router()
            .env("WAKE_TARGET", "aa:bb:cc:dd:ee:ff 127.0.0.1 1")
            .args(["machine", "wake"])
            .output()
            .unwrap(),
        0,
    );
    let wake = |mode: &str| {
        fixture
            .router()
            .env("FAKE_SSH", mode)
            .env("RROUTE_WAKE_WAIT", "0")
            .args(["machine", "wake"])
            .output()
            .unwrap()
    };
    let auth = wake("unauthorized");
    assert_status(&auth, 125);
    assert!(String::from_utf8_lossy(&auth.stderr).contains("Permission denied"));
    let first = wake("offline");
    assert_status(&first, 125);
    assert!(String::from_utf8_lossy(&first.stderr).contains("sent wake-up"));
    let next = wake("offline");
    assert_status(&next, 125);
    assert!(String::from_utf8_lossy(&next.stderr).contains("is unreachable"));
}

#[test]
fn wake_retries_a_resume_reset_and_surfaces_hard_errors() {
    for (mode, code, calls, error) in [
        ("resume-reset", 0, 4, ""),
        ("resume-auth", 125, 3, "Permission denied"),
        ("resume-worker-error", 125, 3, "invalid worker wake target"),
    ] {
        let fixture = Fixture::new();
        let wake = || {
            fixture
                .router()
                .env("WAKE_TARGET", "aa:bb:cc:dd:ee:ff 127.0.0.1 1")
                .env("FAKE_SSH", mode)
                .env("RROUTE_WAKE_WAIT", "4")
                .args(["machine", "wake"])
                .output()
                .unwrap()
        };
        assert_status(&wake(), 0);
        let output = wake();
        assert_status(&output, code);
        assert_eq!(fixture.ssh_calls(), calls);
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("sent wake-up"));
        assert!(stderr.contains(error));
    }
}

#[test]
fn ordinary_routing_succeeds_when_the_wake_cache_is_unavailable() {
    let fixture = Fixture::new();
    let client = fixture.0.join("client");
    fs::write(&client, "regular file").unwrap();
    let output = fixture
        .router()
        .env("RROUTE", "1")
        .args(["exec", "--", "sh", "-c", "test \"$RROUTE_SIDE\" = remote"])
        .output()
        .unwrap();
    assert_status(&output, 0);
    assert_eq!(fixture.ssh_calls(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn setup_is_idempotent_and_sets_worker_path_cache_and_slots() {
    let fixture = Fixture::new();
    let shim = fixture.0.join("shim");
    let tools = fixture.0.join("tools");
    for directory in [&shim, &tools] {
        fs::create_dir(directory).unwrap();
    }
    for tool in [
        shim.join("cargo"),
        tools.join("mbx"),
        tools.join("repo-tool"),
    ] {
        fs::write(&tool, format!("#!/bin/sh\necho {}\n", tool.display())).unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let root = fixture.0.join("remote");
    let cache = fixture.0.join("cache");
    let setup = || {
        fixture
            .router()
            .env_remove("RROUTE_SLOTS")
            .args(["machine", "setup"])
            .arg(&root)
            .arg("1")
            .args([&cache, &shim, &tools])
            .output()
            .unwrap()
    };
    let nested_cache = root.join("cache");
    let rejected = fixture
        .router()
        .env_remove("RROUTE_SLOTS")
        .args(["machine", "setup"])
        .arg(&root)
        .arg("1")
        .args([&nested_cache, &shim, &tools])
        .output()
        .unwrap();
    assert_status(&rejected, 125);
    assert!(!nested_cache.exists());
    let conflict = fixture
        .router()
        .args(["machine", "setup"])
        .arg(&root)
        .arg("1")
        .args([&cache, &shim, &tools])
        .output()
        .unwrap();
    assert_status(&conflict, 125);
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("conflicts with"));
    assert_status(&setup(), 0);
    let record = fixture.0.join("state/machine-v1");
    let modified = fs::metadata(&record).unwrap().modified().unwrap();
    assert_status(&setup(), 0);
    assert_eq!(fs::metadata(&record).unwrap().modified().unwrap(), modified);
    let worker = || {
        let mut command = fixture.command();
        command
            .env_remove("RROUTE_ROOT")
            .env_remove("RROUTE_SLOTS")
            .env("RROUTE", "1");
        command
    };
    let output = worker()
        .args([
            "--",
            "sh",
            "-c",
            "cargo; repo-tool; echo \"$MBX_CACHE_DIR\"",
        ])
        .output()
        .unwrap();
    assert_status(&output, 0);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "{}\n{}\n{}\n",
            shim.join("cargo").display(),
            tools.join("repo-tool").display(),
            cache.display()
        )
    );
    let slot = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.0.join("state/slot-0"))
        .unwrap();
    slot.lock().unwrap();
    let output = worker()
        .env("RROUTE_SLOT_WAIT", "0")
        .args(["--", "true"])
        .output()
        .unwrap();
    assert_status(&output, 125);
    assert!(String::from_utf8_lossy(&output.stderr).contains("no free command slot"));
    let contact = fixture.0.join("state/contact");
    let modified = fs::metadata(&contact).unwrap().modified().unwrap();
    assert_status(
        &fixture
            .router()
            .args(["machine", "status"])
            .output()
            .unwrap(),
        0,
    );
    assert_eq!(fs::metadata(contact).unwrap().modified().unwrap(), modified);
}

#[test]
fn linux_idle_policy_fixtures() {
    let output = Command::new("python3")
        .args(["-B", "tests/fixtures/idle.py"])
        .output()
        .unwrap();
    assert_status(&output, 0);
}

#[test]
fn remote_completion_preserves_exit_codes_streams_and_arguments() {
    let fixture = Fixture::new();
    for code in [75, 76, 127, 255] {
        let output = fixture
            .command()
            .args([
                "--", "sh", "-c",
                "mkdir -p target; printf 'run\n' >> target/runs; printf '<%s>\n' \"$2\" \"$3\"; printf '%s' \"$RROUTE_SIDE\" >&2; exit \"$1\"",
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
        fs::read(fixture.0.join("remote/checkout/target/runs")).unwrap(),
        b"run\nrun\nrun\nrun\n"
    );
    assert!(!fixture.0.join("local/checkout/target/runs").exists());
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
        assert_eq!(
            fs::read(fixture.0.join("local/checkout/here")).unwrap(),
            b"local"
        );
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
        assert!(!fixture.0.join("local/checkout/here").exists());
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
    assert!(fixture.0.join("local/checkout/here").exists());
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
        ("0", "1", b"local".as_slice(), "local/checkout", 0),
        ("1", "0", b"remote".as_slice(), "remote/checkout", 1),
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
    assert!(fixture.0.join("remote/checkout/ran").exists());
    assert!(!fixture.0.join("local/checkout/ran").exists());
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
    assert!(fixture.0.join("remote/checkout/ran").exists());
    assert!(!fixture.0.join("local/checkout/ran").exists());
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
    assert_eq!(output.stdout.len(), 512 * 1024);
    assert_eq!(output.stderr.len(), 512 * 1024);
    assert!(output.stdout.iter().all(|&byte| byte == b'o'));
    assert!(output.stderr.iter().all(|&byte| byte == b'e'));
}

#[test]
fn worker_errors_are_distinct_from_child_completions() {
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .env("RROUTE", "1")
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
    assert_status(&fixture.command().args(["--", "true"]).output().unwrap(), 0);
    let path = fs::read_dir(fixture.0.join("state/leases"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let lease = fs::File::open(path).unwrap();
    lease.try_lock().unwrap();
    let output = fixture
        .command()
        .env("RROUTE_CHECKOUT_WAIT", "0")
        .args(["--", "touch", "ran"])
        .output()
        .unwrap();
    assert_status(&output, 0);
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot lease mirror"));
    assert!(!fixture.0.join("remote/checkout/ran").exists());
    assert!(fixture.0.join("local/checkout/ran").exists());
}

#[test]
fn sync_updates_the_working_tree_and_pulls_failed_check_logs() {
    let fixture = Fixture::new();
    let checkout = fixture.0.join("local/checkout");
    let mirror = fixture.0.join("remote/checkout");
    for path in ["nested", "history", "target", "obsolete"] {
        fs::create_dir(checkout.join(path)).unwrap();
    }
    for (path, data) in [
        ("nested/.gitignore", "*.tmp\n!keep.tmp\n"),
        ("nested/keep.tmp", "keep"),
        ("nested/ignored.tmp", "ignored"),
        ("nested/tracked.tmp", "tracked"),
        ("nested/a[?]*\\b\nc", "literal"),
        ("obsolete/file", "delete"),
        ("history/private", "history"),
        ("target/local", "build"),
        ("edit", "old"),
        (".rroute-owner", "untrusted marker"),
    ] {
        fs::write(checkout.join(path), data).unwrap();
    }
    fixture.git(&["add", "-f", "nested/tracked.tmp", "obsolete/file", "edit"]);
    let run = || {
        fixture
            .command()
            .env("RROUTE", "1")
            .args([
                "--exclude",
                "/history",
                "--pull",
                "target/check-logs/",
                "--",
                "sh",
                "-c",
                "mkdir -p target/check-logs; cat edit > target/check-logs/failure; exit 42",
            ])
            .output()
            .unwrap()
    };
    assert_status(&run(), 42);
    assert!(mirror.join("obsolete/file").exists());
    let owner = fs::read(mirror.join(".rroute-owner")).unwrap();
    assert_ne!(owner, b"untrusted marker");
    fs::create_dir(mirror.join("history")).unwrap();
    fs::write(mirror.join("history/remote"), "keep").unwrap();
    fs::remove_dir_all(checkout.join("obsolete")).unwrap();
    fs::write(checkout.join("edit"), "new").unwrap();
    assert_status(&run(), 42);
    assert_eq!(
        fs::read(checkout.join("target/check-logs/failure")).unwrap(),
        b"new"
    );
    for path in [
        "nested/tracked.tmp",
        "nested/keep.tmp",
        "nested/a[?]*\\b\nc",
    ] {
        assert!(mirror.join(path).exists(), "{path:?}");
    }
    for path in [
        "obsolete",
        "nested/ignored.tmp",
        "history/private",
        "target/local",
        ".git",
    ] {
        assert!(!mirror.join(path).exists(), "{path:?}");
    }
    assert_eq!(fs::read(mirror.join(".rroute-owner")).unwrap(), owner);
    assert_eq!(fs::read(mirror.join("history/remote")).unwrap(), b"keep");
}

#[test]
fn rejects_openrsync_before_transferring_or_dispatching() {
    assert_rsync_rejected("openrsync: protocol version 29\nrsync version 2.6.9 compatible");
}

#[test]
fn rejects_rsync_3_0_before_transferring_or_dispatching() {
    assert_rsync_rejected("rsync  version 3.0.9  protocol version 30");
}

fn assert_rsync_rejected(banner: &str) {
    let fixture = Fixture::new();
    let checkout = fixture.0.join("local/checkout");
    let mirror = fixture.0.join("remote/checkout");
    let run = || {
        let mut command = fixture.command();
        command.args([
            "--pull",
            "target/logs",
            "--",
            "sh",
            "-ec",
            r#"echo "$RROUTE_SIDE"
               if [ "$RROUTE_SIDE" = local ]; then exit 7; fi
               mkdir -p target/logs
               cp input target/logs/result
               exit 42"#,
        ]);
        command
    };
    fs::write(checkout.join("input"), "original").unwrap();
    assert_status(&run().env("RROUTE", "1").output().unwrap(), 42);
    let owner = fs::read(mirror.join(".rroute-owner")).unwrap();
    fs::write(mirror.join("canary"), "canary").unwrap();
    fs::write(checkout.join("input"), "edited").unwrap();

    let old = fixture.0.join("old");
    fs::create_dir(&old).unwrap();
    let binary = old.join("rsync");
    fs::write(&binary, include_str!("fixtures/unsupported-rsync.sh")).unwrap();
    fs::set_permissions(binary, fs::Permissions::from_mode(0o755)).unwrap();
    let old_path = format!(
        "{}:{}:{}",
        old.display(),
        fixture.0.join("bin").display(),
        env::var("PATH").unwrap()
    );
    for (side, path) in [("client", "PATH"), ("worker", "FIXTURE_TRANSFER_PATH")] {
        for (mode, code, stdout) in [("1", 125, b"".as_slice()), ("auto", 7, b"local\n")] {
            let ssh_calls = fixture.ssh_calls();
            let output = run()
                .env(path, &old_path)
                .env("FIXTURE_RSYNC_VERSION", banner)
                .env("RROUTE", mode)
                .output()
                .unwrap();
            assert_status(&output, code);
            assert_eq!(output.stdout, stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(&format!("{side} requires rsync 3.1")),
                "{stderr}"
            );
            assert!(stderr.contains(banner.lines().next().unwrap()), "{stderr}");
            if side == "client" {
                assert_eq!(fixture.ssh_calls(), ssh_calls);
            }
            assert!(!fixture.0.join("unsupported-transfer").exists());
            assert_eq!(fs::read(mirror.join(".rroute-owner")).unwrap(), owner);
            assert_eq!(fs::read(mirror.join("canary")).unwrap(), b"canary");
            for path in [
                mirror.join("input"),
                mirror.join("target/logs/result"),
                checkout.join("target/logs/result"),
            ] {
                assert_eq!(fs::read(path).unwrap(), b"original");
            }
        }
    }

    assert_status(&run().env("RROUTE", "1").output().unwrap(), 42);
    assert_eq!(fs::read(mirror.join(".rroute-owner")).unwrap(), owner);
    assert!(!mirror.join("canary").exists());
    assert_eq!(
        fs::read(checkout.join("target/logs/result")).unwrap(),
        b"edited"
    );
}

#[test]
fn upload_skips_nested_repositories_at_or_below_literal_route_excludes() {
    let fixture = Fixture::new();
    fixture.git(&["config", "core.excludesFile", "/dev/null"]);
    let checkout = fixture.0.join("local/checkout");
    let mirror = fixture.0.join("remote/checkout");
    let seed = fixture
        .command()
        .env("RROUTE", "1")
        .args([
            "--",
            "sh",
            "-ec",
            "mkdir -p 'vendor[1]/nested' assets;
             touch 'vendor[1]/nested/worker-only' assets/stale",
        ])
        .output()
        .unwrap();
    assert_status(&seed, 0);
    fs::create_dir(checkout.join("vendor[1]")).unwrap();
    fixture.git(&["init", "-q", "vendor[1]/nested"]);
    fs::write(checkout.join("vendor[1]/nested/client-only"), "").unwrap();
    fs::create_dir(checkout.join("assets")).unwrap();
    fs::write(checkout.join("assets/private"), "").unwrap();
    fixture.git(&["add", "-f", "assets/private"]);
    fs::write(
        checkout.join("rroute.toml"),
        r#"
[routes.exact]
argv = ["touch", "ran-exact"]
excludes = ["/vendor[1]/nested", "/assets/private"]

[routes.parent]
argv = ["touch", "ran-parent"]
excludes = ["vendor[1]"]

[routes.prefix]
argv = ["touch", "ran-prefix"]
excludes = ["vendor[1]/nest", "vendor"]
"#,
    )
    .unwrap();
    let run = |route| {
        route_command(&fixture, route)
            .env("RROUTE", "1")
            .output()
            .unwrap()
    };
    for route in ["exact", "parent"] {
        assert_status(&run(route), 0);
        assert!(mirror.join(format!("ran-{route}")).exists());
        assert!(mirror.join("vendor[1]/nested/worker-only").is_file());
        assert!(!mirror.join("vendor[1]/nested/client-only").exists());
        if route == "exact" {
            assert!(mirror.join("assets").is_dir());
            assert!(!mirror.join("assets/stale").exists());
            assert!(!mirror.join("assets/private").exists());
        }
    }
    let prefix = run("prefix");
    assert_status(&prefix, 125);
    assert!(String::from_utf8_lossy(&prefix.stderr).contains("syncing nested Git checkouts"));
    assert!(!mirror.join("ran-prefix").exists());
}

#[test]
fn upload_skips_nested_repositories_in_reserved_paths() {
    let fixture = Fixture::new();
    fixture.git(&["config", "core.excludesFile", "/dev/null"]);
    for path in [".rroute-owner", "target/nested"] {
        fixture.git(&["init", "-q", path]);
    }
    let output = fixture
        .command()
        .env("RROUTE", "1")
        .args(["--", "sh", "-ec", "test -f .rroute-owner; test ! -e target"])
        .output()
        .unwrap();
    assert_status(&output, 0);
}

#[test]
fn refuses_to_upload_into_an_unowned_directory() {
    let fixture = Fixture::new();
    let mirror = fixture.0.join("remote/checkout");
    fs::create_dir(&mirror).unwrap();
    fs::write(mirror.join("keep"), "original data").unwrap();
    let output = fixture
        .command()
        .env("RROUTE", "1")
        .args(["--", "true"])
        .output()
        .unwrap();
    assert_status(&output, 125);
    assert!(String::from_utf8_lossy(&output.stderr).contains("unowned mirror"));
    assert_eq!(fs::read(mirror.join("keep")).unwrap(), b"original data");
}

#[test]
fn renamed_mirror_stays_leased_until_the_command_finishes() {
    let fixture = Fixture::new();
    let renamed = fixture.0.join("remote/renamed");
    let mut job = fixture
        .command()
        .env("RROUTE", "1")
        .args([
            "--",
            "sh",
            "-ec",
            "mv ../checkout ../renamed; for i in 1 2 3 4 5 6 7 8 9 10; do
               test ! -f finish || exit 0; sleep 0.3
             done; exit 1",
        ])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !renamed.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(renamed.exists());
    let busy = fixture
        .command()
        .env("RROUTE", "1")
        .env("RROUTE_CHECKOUT_WAIT", "0")
        .args(["--", "true"])
        .output()
        .unwrap();
    fs::write(renamed.join("finish"), "").unwrap();
    assert!(job.wait().unwrap().success());
    assert_status(&busy, 125);
    assert!(String::from_utf8_lossy(&busy.stderr).contains("cannot lease mirror"));
    assert!(!fixture.0.join("remote/checkout").exists());
    assert_status(
        &fixture
            .command()
            .env("RROUTE", "1")
            .args(["--", "true"])
            .output()
            .unwrap(),
        0,
    );
}

#[test]
fn pull_refuses_a_redirected_log_directory_and_preserves_completion() {
    let fixture = Fixture::new();
    let outside = fixture.0.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("sentinel"), "").unwrap();
    let result = fixture
        .command()
        .env("RROUTE", "1")
        .args([
            "--pull-check-logs",
            "--",
            "sh",
            "-ec",
            "mkdir -p target; ln -s \"$1\" target/check-logs; exit 42",
            "fixture",
        ])
        .arg(&outside)
        .output()
        .unwrap();
    assert_status(&result, 42);
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("check-logs must be a real directory")
    );
    assert!(
        !fixture
            .0
            .join("local/checkout/target/check-logs/sentinel")
            .exists()
    );
}

#[test]
fn runs_in_an_empty_unignored_subdirectory() {
    let fixture = Fixture::new();
    let caller = fixture.0.join("local/checkout/empty");
    fs::create_dir(&caller).unwrap();
    let result = fixture
        .command()
        .env("RROUTE", "1")
        .current_dir(caller)
        .args(["--", "pwd"])
        .output()
        .unwrap();
    assert_status(&result, 0);
    assert_eq!(
        String::from_utf8(result.stdout).unwrap().trim(),
        fixture.0.join("remote/checkout/empty").to_str().unwrap()
    );
}

#[test]
fn slots_are_shared_by_worktrees_and_gc_skips_active_mirrors() {
    let fixture = Fixture::new();
    fixture.git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit",
        "-qm",
        "initial",
        "--allow-empty",
    ]);
    fixture.git(&["worktree", "add", "-qd", "../other"]);
    let other = fixture.0.join("local/other");
    let other_mirror = fixture.0.join("remote/other");
    let command = || {
        let mut command = fixture.command();
        command
            .env("RROUTE", "1")
            .env("RROUTE_SLOTS", "1")
            .env("RROUTE_SLOT_WAIT", "0");
        command
    };
    let mut job = command()
        .current_dir(&other)
        .args([
            "--",
            "sh",
            "-c",
            "mkdir -p target; touch target/started; for i in 1 2 3 4 5 6 7 8 9 10; do
           test ! -f target/finish || exit 0; sleep 0.5
         done; exit 1",
        ])
        .spawn()
        .unwrap();
    let started = other_mirror.join("target/started");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !started.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(started.exists());
    fixture.git(&["worktree", "remove", other.to_str().unwrap()]);
    let mbx = fixture.0.join("bin/mbx");
    fs::write(&mbx, "#!/bin/sh\ntest \"$1\" = clean && test -f \"$2/target/started\" && touch \"$FIXTURE_ROOT/cleaned\"\n").unwrap();
    fs::set_permissions(&mbx, fs::Permissions::from_mode(0o755)).unwrap();
    let run = || {
        command()
            .env("RROUTE_MBX", &mbx)
            .args(["--", "true"])
            .output()
            .unwrap()
    };
    let full = run();
    assert_status(&full, 125);
    assert!(String::from_utf8_lossy(&full.stderr).contains("no free command slot"));
    assert!(other_mirror.exists());
    assert!(!fixture.0.join("cleaned").exists());
    fs::write(other_mirror.join("target/finish"), "").unwrap();
    assert!(job.wait().unwrap().success());
    let git = fixture.0.join("bin/git");
    fs::write(
        &git,
        "#!/bin/sh\nif [ \"$1\" = worktree ]; then exit 1; fi\nPATH=${PATH#*:} exec git \"$@\"\n",
    )
    .unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).unwrap();
    assert_status(&run(), 0);
    assert!(other_mirror.exists());
    assert!(!fixture.0.join("cleaned").exists());
    fs::remove_file(git).unwrap();
    let marker = other_mirror.join(".rroute-owner");
    let owner = fs::read(&marker).unwrap();
    fs::write(&marker, "wrong owner").unwrap();
    assert_status(&run(), 0);
    assert!(other_mirror.exists());
    assert!(!fixture.0.join("cleaned").exists());
    fs::write(&marker, owner).unwrap();
    assert_status(&run(), 0);
    assert!(fixture.0.join("cleaned").exists());
    assert!(!other_mirror.exists());
}

#[test]
fn mirror_stays_leased_until_pull_finishes() {
    let fixture = Fixture::new();
    let job = fixture
        .command()
        .env("RROUTE", "1")
        .env("FAKE_SSH", "hold-pull")
        .args([
            "--pull-check-logs",
            "--",
            "sh",
            "-ec",
            "mkdir -p target/check-logs; echo done > target/check-logs/output",
        ])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(8);
    while !fixture.0.join("pull-started").exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(fixture.0.join("pull-started").exists());
    let busy = fixture
        .command()
        .env("RROUTE", "1")
        .env("RROUTE_CHECKOUT_WAIT", "0")
        .args(["--", "true"])
        .output()
        .unwrap();
    assert_status(&busy, 125);
    assert!(String::from_utf8_lossy(&busy.stderr).contains("cannot lease mirror"));
    fs::write(fixture.0.join("pull-finish"), "").unwrap();
    assert_status(&job.wait_with_output().unwrap(), 0);
    assert_eq!(
        fs::read(fixture.0.join("local/checkout/target/check-logs/output")).unwrap(),
        b"done\n"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn worker_reaps_orphans_before_the_command_exits() {
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .env("RROUTE", "1")
        .args([
            "--",
            "python3",
            "-c",
            r#"
import os
from pathlib import Path
import subprocess
import sys
import time

pids = [
    int(subprocess.check_output(
        ["sh", "-c", """
            (while kill -0 "$$" 2>/dev/null; do sleep 0.02; done
             exec sleep 0.1) >/dev/null &
            echo $!
        """],
        start_new_session=detached,
    ))
    for detached in (False, True)
]
deadline = time.monotonic() + 3
while pids:
    for pid in pids[:]:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            pids.remove(pid)
    if pids and time.monotonic() >= deadline:
        for pid in pids:
            try:
                print(Path(f"/proc/{pid}/stat").read_text(), file=sys.stderr)
            except FileNotFoundError:
                pass
        sys.exit(1)
    time.sleep(0.02)
sys.exit(42)
"#,
        ])
        .output()
        .unwrap();
    assert_status(&output, 42);
}

#[test]
#[cfg(target_os = "linux")]
fn worker_reaps_orphans_while_draining_output() {
    let fixture = Fixture::new();
    let output = fixture
        .command()
        .env("RROUTE", "1")
        .args([
            "--",
            "python3",
            "-c",
            r#"
import os
import subprocess
import sys

holder = """
import os
from pathlib import Path
import subprocess
import sys
import time

def wait_until_gone(pid):
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return
        time.sleep(0.02)
    raise SystemExit(f"PID {pid} still present: " + Path(f"/proc/{pid}/stat").read_text())

wait_until_gone(int(sys.argv[1]))
pid = int(subprocess.check_output([
    "sh", "-c",
    '(while kill -0 "$$" 2>/dev/null; do sleep 0.02; done; exec sleep 0.1) >/dev/null & echo $!',
]))
wait_until_gone(pid)
print("drained")
"""
subprocess.Popen([sys.executable, "-c", holder, str(os.getpid())], start_new_session=True)
sys.exit(42)
"#,
        ])
        .output()
        .unwrap();
    assert_status(&output, 42);
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    assert_eq!(output.stdout, b"drained\n");
}

#[test]
fn disconnect_cleans_up_the_group_and_replay_requires_automatic_opt_in() {
    for (mode, replay, expected) in [("auto", false, 125), ("auto", true, 0), ("1", true, 125)] {
        let fixture = Fixture::new();
        let mut command = fixture.command();
        if replay {
            command.arg("--replay-local");
        }
        let output = command
            .env("RROUTE", mode)
            .env("FAKE_SSH", "drop")
            .args([
                "--",
                "sh",
                "-c",
                "if test \"$RROUTE_SIDE\" = local; then touch replayed; exit; fi
                 mkdir -p target; (trap '' TERM; sleep 2; touch target/escaped) &
                 echo launched; wait",
            ])
            .output()
            .unwrap();
        assert_status(&output, expected);
        assert!(String::from_utf8_lossy(&output.stderr).contains("outcome unknown"));
        assert_eq!(
            fixture.0.join("local/checkout/replayed").exists(),
            expected == 0
        );
        let next = fixture
            .command()
            .env("RROUTE", "1")
            .env("RROUTE_SLOTS", "1")
            .args(["--", "sh", "-c", "sleep 2; test ! -e target/escaped"])
            .output()
            .unwrap();
        assert_status(&next, 0);
    }
}

#[test]
#[cfg(target_os = "linux")]
fn disconnect_reaps_detached_descendants_before_releasing_leases() {
    let fixture = Fixture::new();
    for phase in ["running", "draining"] {
        let output = fixture
            .command()
            .env("RROUTE", "1")
            .env("RROUTE_SLOTS", "1")
            .env("FAKE_SSH", "drop")
            .args([
                "--",
                "python3",
                "-c",
                r#"
import os
from pathlib import Path
import subprocess
import sys
import time

holder = """
import os
from pathlib import Path
import subprocess
import sys
import time

writer = subprocess.Popen(
    [sys.executable, "-c", 'import time; time.sleep(8); open("target/escaped", "w").close()'],
    start_new_session=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
)
with Path("target/pids").open("w") as pids:
    print(os.getpid(), writer.pid, file=pids)
if sys.argv[2] == "draining":
    deadline = time.monotonic() + 4
    leader = Path("/proc") / sys.argv[1]
    while leader.exists() and time.monotonic() < deadline:
        time.sleep(0.01)
    if leader.exists():
        sys.exit("leader was not reaped")
print("disconnect now", flush=True)
writer.wait()
"""
Path("target").mkdir(exist_ok=True)
child = subprocess.Popen(
    [sys.executable, "-c", holder, str(os.getpid()), sys.argv[1]],
    preexec_fn=os.setpgrp,
)
if sys.argv[1] == "running":
    child.wait()
"#,
                phase,
            ])
            .output()
            .unwrap();
        assert_status(&output, 125);
        assert!(String::from_utf8_lossy(&output.stderr).contains("outcome unknown"));

        let next = fixture
            .command()
            .env("RROUTE", "1")
            .env("RROUTE_SLOTS", "1")
            .env("RROUTE_CHECKOUT_WAIT", "3")
            .env("RROUTE_SLOT_WAIT", "0")
            .args([
                "--",
                "sh",
                "-ec",
                "read holder writer < target/pids
                 test ! -e /proc/\"$holder\"
                 test ! -e /proc/\"$writer\"
                 test ! -e target/escaped
                 rm target/pids",
            ])
            .output()
            .unwrap();
        assert_status(&next, 0);
    }
}
