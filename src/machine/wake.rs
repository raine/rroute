use super::{QUERY_TIMEOUT, READY, atomic_write, home, lock_file, make_state, query, query_error};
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

fn probe(host: &OsStr, timeout: Duration) -> io::Result<Option<Option<String>>> {
    let output = query(host, &[OsStr::new("probe")], timeout)?;
    if !output.status.success() {
        if remote::ssh_unreachable(
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
        ) {
            return Ok(None);
        }
        return Err(query_error(host, &output));
    }
    let bytes = output
        .stdout
        .strip_prefix(READY)
        .ok_or_else(|| protocol::invalid("unexpected worker probe response"))?;
    let target = std::str::from_utf8(bytes)
        .ok()
        .filter(|value| Target::parse(value).is_some());
    Ok(Some(target.map(|value| value.trim().to_owned())))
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
    if let Some(target) = probe(host, QUERY_TIMEOUT)? {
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
    // Consume this contact before delivering a packet so a crashed client cannot repeat it.
    remember(&path, None)?;
    let direct = target.send().is_ok();
    let relayed = relay.is_some_and(|relay| {
        remote::query(&relay, OsStr::new(&target.mac()), QUERY_TIMEOUT)
            .is_ok_and(|output| output.status.success())
    });
    if !direct && !relayed {
        return Err(io::Error::other(format!(
            "could not send a wake-up to {host:?}"
        )));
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
        match probe(host, QUERY_TIMEOUT.min(remaining)) {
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

#[cfg(test)]
mod tests {
    use super::*;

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
