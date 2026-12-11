use super::{QUERY_TIMEOUT, atomic_write, home, lock_file, make_state, query, query_error};
use crate::remote::{QueryError, SshFailure};
use crate::{protocol, remote, setting, ssh_host};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

struct Target {
    mac: [u8; 6],
    broadcast: Ipv4Addr,
    minutes: u64,
}

impl Target {
    fn parse(value: &str) -> Option<Self> {
        let fields: Vec<_> = value.split_ascii_whitespace().collect();
        let [mac, broadcast, minutes] = fields.as_slice() else {
            return None;
        };
        let mac = mac
            .split(':')
            .map(|byte| {
                (byte.len() == 2)
                    .then(|| u8::from_str_radix(byte, 16).ok())
                    .flatten()
            })
            .collect::<Option<Vec<_>>>()?
            .try_into()
            .ok()?;
        let broadcast = broadcast.parse::<Ipv4Addr>().ok()?;
        let minutes = minutes
            .parse::<u64>()
            .ok()
            .filter(|n| (1..=1440).contains(n))?;
        Some(Self {
            mac,
            broadcast,
            minutes,
        })
    }

    fn mac(&self) -> String {
        self.mac.map(|byte| format!("{byte:02x}")).join(":")
    }

    fn packet(&self) -> [u8; 102] {
        let mut packet = [0xff; 102];
        for copy in packet[6..].as_chunks_mut::<6>().0 {
            *copy = self.mac;
        }
        packet
    }

    fn send(&self) -> io::Result<()> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_broadcast(true)?;
        socket.set_write_timeout(Some(Duration::from_secs(1)))?;
        socket.send_to(&self.packet(), (self.broadcast, 9))?;
        Ok(())
    }
}

pub fn worker_info(state: &Path) -> Option<String> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let record = fs::read_to_string("/run/rroute-idle/wake-v1").ok()?;
    let (path, target) = record.split_once('\n')?;
    if state.canonicalize().ok()? != Path::new(path) || Target::parse(target).is_none() {
        return None;
    }
    let active = Command::new("/usr/bin/systemctl")
        .args(["is-active", "--quiet", "rroute-idle.timer"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?
        .success();
    if !active
        || !Command::new("/usr/bin/systemctl")
            .args(["is-enabled", "--quiet", "rroute-idle.timer"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?
            .success()
    {
        return None;
    }
    Some(target.trim().to_owned())
}

fn probe(host: &OsStr, timeout: Duration, resuming: bool) -> io::Result<Option<Option<String>>> {
    let output = query(host, &[OsStr::new("probe")], timeout)?;
    if !output.status.success() {
        let failure = SshFailure::from_query(&output);
        if failure == SshFailure::Unreachable || (resuming && failure == SshFailure::Interrupted) {
            return Ok(None);
        }
        return Err(query_error(host, &output));
    }
    let bytes = output
        .stdout
        .strip_prefix(protocol::HELLO)
        .ok_or_else(|| protocol::invalid("unexpected worker probe response"))?;
    if bytes.is_empty() {
        return Ok(Some(None));
    }
    let target = std::str::from_utf8(bytes)
        .ok()
        .filter(|value| Target::parse(value).is_some())
        .ok_or_else(|| protocol::invalid("invalid worker wake target"))?;
    Ok(Some(Some(target.trim().to_owned())))
}

fn number(name: &str, default: u64, max: u64) -> io::Result<u64> {
    let Some(value) = setting(name) else {
        return Ok(default);
    };
    value
        .to_str()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value <= max)
        .ok_or_else(|| protocol::invalid(&format!("{name} must be between 0 and {max}")))
}

fn now() -> io::Result<u64> {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|age| age.as_secs())
        .map_err(io::Error::other)
}

fn eligible(now: u64, last: u64, idle: u64, hours: u64) -> bool {
    now.checked_sub(last)
        .is_some_and(|age| age >= idle.saturating_sub(1) * 60 && age < hours * 3600)
}

fn path(host: &OsStr) -> io::Result<PathBuf> {
    let state = match setting("RROUTE_CLIENT_STATE") {
        Some(path) => PathBuf::from(path),
        None => home()?.join(".cache/rroute-client"),
    };
    if !state.is_absolute() {
        return Err(protocol::invalid("RROUTE_CLIENT_STATE must be absolute"));
    }
    make_state(&state)?;
    let key = host
        .as_bytes()
        .iter()
        .fold(0xcbf29ce484222325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
    Ok(state.join(format!("wake-{key:016x}")))
}

fn remember(path: &Path, target: Option<String>) -> io::Result<()> {
    if let Some(target) = target {
        atomic_write(path, format!("{}\n{target}\n", now()?).as_bytes())
    } else {
        match fs::remove_file(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

pub fn remember_contact(host: &OsStr, data: &[u8]) {
    let update = || {
        let path = path(host)?;
        let guard = lock_file(&path.with_extension("lock"))?;
        if guard.try_lock().is_ok() {
            let target = std::str::from_utf8(data)
                .ok()
                .filter(|value| Target::parse(value).is_some())
                .map(str::to_owned);
            remember(&path, target)?;
        }
        Ok::<(), io::Error>(())
    };
    // Wake caching is optional when the worker is already reachable.
    let _ = update();
}

pub fn reach(host: &OsStr) -> io::Result<()> {
    let path = path(host)?;
    let guard = lock_file(&path.with_extension("lock"))?;
    guard.lock()?;
    if let Some(target) = probe(host, QUERY_TIMEOUT, false)? {
        return remember(&path, target);
    }
    let offline = || io::Error::other(format!("{host:?} is unreachable"));
    let record = match fs::read_to_string(&path) {
        Ok(record) => record,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(offline()),
        Err(error) => return Err(error),
    };
    let (last, value) = record.split_once('\n').ok_or_else(offline)?;
    let last = last.parse().map_err(|_| offline())?;
    let target = Target::parse(value).ok_or_else(offline)?;
    if !eligible(
        now()?,
        last,
        target.minutes,
        number("RROUTE_WAKE_HOURS", 12, 8760)?,
    ) {
        return Err(offline());
    }
    let relay = setting("RROUTE_WAKE_RELAY")
        .map(|value| ssh_host(&value).ok_or_else(|| protocol::invalid("invalid RROUTE_WAKE_RELAY")))
        .transpose()?;
    let wait = number("RROUTE_WAKE_WAIT", 30, 600)?;
    let delivery = deliver(&path, &record, || {
        let direct = target.send();
        let relayed = relay.map(|relay| send_relay(&relay, OsStr::new(&target.mac())));
        match direct {
            Ok(()) => Delivery::Sent,
            Err(error) => relayed.unwrap_or(Delivery::Failed(error)),
        }
    })?;
    match delivery {
        Delivery::Sent => {}
        Delivery::Failed(error) => {
            return Err(io::Error::other(format!(
                "could not send a wake-up to {host:?}: {error}"
            )));
        }
        Delivery::Unknown(error) => {
            return Err(io::Error::other(format!(
                "wake relay outcome unknown for {host:?}: {error}"
            )));
        }
    }
    eprintln!("rroute: sent wake-up to {host:?}; waiting up to {wait}s");
    let deadline = Instant::now() + Duration::from_secs(wait);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::other(format!(
                "{host:?} did not wake within {wait}s"
            )));
        }
        match probe(host, QUERY_TIMEOUT.min(remaining), true) {
            Ok(Some(target)) => return remember(&path, target),
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
            Err(error) => return Err(error),
        }
        std::thread::sleep(
            Duration::from_secs(1).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

#[derive(Debug)]
enum Delivery {
    Sent,
    Failed(io::Error),
    Unknown(io::Error),
}

fn send_relay(relay: &OsStr, mac: &OsStr) -> Delivery {
    match remote::query(relay, mac, QUERY_TIMEOUT) {
        Ok(output) if output.status.success() => Delivery::Sent,
        Ok(output)
            if matches!(
                SshFailure::from_query(&output),
                SshFailure::Unreachable | SshFailure::BeforeDispatch
            ) || matches!(output.status.code(), Some(1..=254)) =>
        {
            Delivery::Failed(query_error(relay, &output))
        }
        Ok(output) => Delivery::Unknown(query_error(relay, &output)),
        Err(QueryError::Start(error)) => Delivery::Failed(error),
        Err(QueryError::Running(error)) => Delivery::Unknown(error),
    }
}

fn deliver(path: &Path, record: &str, send: impl FnOnce() -> Delivery) -> io::Result<Delivery> {
    // Reserve the attempt before sending so a crashed client cannot repeat it.
    remember(path, None)?;
    let outcome = send();
    if matches!(outcome, Delivery::Failed(_)) {
        atomic_write(path, record.as_bytes())?;
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_delivery_restores_the_original_contact_and_success_consumes_it() {
        let output = Command::new("mktemp").arg("-d").output().unwrap();
        assert!(output.status.success());
        let dir = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
        let path = dir.join("wake");
        let record = "1234\naa:bb:cc:dd:ee:ff 192.0.2.255 15\n";
        fs::write(&path, record).unwrap();
        let attempt = |outcome| {
            deliver(&path, record, || {
                assert!(!path.exists());
                outcome
            })
            .unwrap()
        };
        assert!(matches!(
            attempt(Delivery::Failed(io::Error::other("no route"))),
            Delivery::Failed(_)
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), record);
        assert!(matches!(attempt(Delivery::Sent), Delivery::Sent));
        assert!(!path.exists());

        fs::write(&path, record).unwrap();
        assert!(matches!(
            attempt(Delivery::Unknown(io::Error::other("relay lost"))),
            Delivery::Unknown(_)
        ));
        assert!(!path.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wake_age_and_packet() {
        assert!(!eligible(1000, 1001, 1, 12));
        assert!(!eligible(1000, 161, 15, 12));
        assert!(eligible(1000, 160, 15, 12));
        assert!(eligible(43_199, 0, 15, 12));
        assert!(!eligible(43_200, 0, 15, 12));
        let target = Target::parse("aa:bb:cc:dd:ee:ff 192.0.2.255 15").unwrap();
        assert_eq!(&target.packet()[..6], &[255; 6]);
        assert!(
            target.packet()[6..]
                .as_chunks::<6>()
                .0
                .iter()
                .all(|copy| *copy == target.mac)
        );
    }
}
