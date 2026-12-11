mod wake;

use crate::{protocol, remote, setting, ssh_host, usage};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const QUERY_TIMEOUT: Duration = Duration::from_secs(12);
const READY: &[u8] = b"rroute-machine-v1\n";

pub fn dispatch(command: &OsStr, args: &[OsString]) -> Result<u8, String> {
    if command == "_machine" {
        return worker_query(args)
            .map(|()| 0)
            .map_err(|error| error.to_string());
    }
    let host = setting("RROUTE_HOST")
        .and_then(|host| ssh_host(&host))
        .ok_or("machine command requires a valid RROUTE_HOST")?;
    match args {
        [arg] if arg == "status" => {
            let output = status_query(&host)?;
            if remote::SshFailure::from_query(&output) == remote::SshFailure::Unreachable {
                eprintln!("rroute: {}", query_error(&host, &output));
                return Ok(1);
            }
            check_status(&host, output)?;
            println!("{host:?} is reachable");
        }
        [arg] if arg == "wake" => reach(&host)?,
        [arg, options @ ..] if arg == "setup" && options.len() >= 4 => {
            let args: Vec<_> = args.iter().map(OsString::as_os_str).collect();
            let bytes = checked_query(&host, &args)?;
            if bytes != READY {
                return Err("unexpected worker setup response".into());
            }
            check_status(&host, status_query(&host)?)?;
            println!("{host:?} is ready");
        }
        _ => return Err(usage()),
    }
    Ok(0)
}

fn status_query(host: &OsStr) -> Result<std::process::Output, String> {
    query(host, &[OsStr::new("status")], QUERY_TIMEOUT).map_err(|error| error.to_string())
}

fn check_status(host: &OsStr, output: std::process::Output) -> Result<(), String> {
    if !output.status.success() {
        return Err(query_error(host, &output).to_string());
    }
    if output.stdout != protocol::HELLO {
        return Err("unexpected worker status response".into());
    }
    Ok(())
}

fn checked_query(host: &OsStr, args: &[&OsStr]) -> Result<Vec<u8>, String> {
    let output = query(host, args, QUERY_TIMEOUT).map_err(|error| error.to_string())?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(query_error(host, &output).to_string())
    }
}

fn query_error(host: &OsStr, output: &std::process::Output) -> io::Error {
    io::Error::other(format!(
        "worker query on {host:?} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

fn query(host: &OsStr, args: &[&OsStr], timeout: Duration) -> io::Result<std::process::Output> {
    let worker = remote::worker();
    let mut command = vec![worker.as_os_str(), OsStr::new("_machine")];
    command.extend(args);
    remote::query(host, &remote::shell_command(command), timeout).map_err(io::Error::from)
}

pub fn reach(host: &OsStr) -> Result<(), String> {
    wake::reach(host).map_err(|error| error.to_string())
}

pub fn worker_wake_info() -> Option<String> {
    wake::worker_info(&state_path().ok()?)
}

pub fn remember_wake(host: &OsStr, data: &[u8]) {
    wake::remember_contact(host, data);
}

fn worker_query(args: &[OsString]) -> io::Result<()> {
    match args {
        [arg] if arg == "status" => {
            check_worker_config()?;
            io::stdout().write_all(protocol::HELLO)
        }
        [arg] if arg == "probe" => {
            check_worker_config()?;
            let state = state_path()?;
            let _activity = activity()?;
            let mut out = io::stdout().lock();
            out.write_all(protocol::HELLO)?;
            if let Some(info) = wake::worker_info(&state) {
                writeln!(out, "{info}")?;
            }
            Ok(())
        }
        [arg, root, slots, cache, shim, tools @ ..] if arg == "setup" => {
            setup(root, slots, cache, shim, tools)?;
            io::stdout().write_all(READY)
        }
        _ => Err(protocol::invalid(&usage())),
    }
}

fn check_worker_config() -> io::Result<()> {
    let config = Config::load()?;
    let root = config.mirror_root()?;
    let state = resolve_directory(&state_path()?)?;
    check_state_location(&state, &root)?;
    check_access(&root, libc::W_OK | libc::X_OK)?;
    let existing = state
        .ancestors()
        .find(|path| path.exists())
        .ok_or_else(|| protocol::invalid("cannot locate worker state directory"))?;
    check_access(existing, libc::W_OK | libc::X_OK)?;
    if let Some(slots) = setting("RROUTE_SLOTS").or(config.slots) {
        slot_count(&slots)?;
    }
    Ok(())
}

pub fn state_path() -> io::Result<PathBuf> {
    let state = match setting("RROUTE_STATE") {
        Some(path) => PathBuf::from(path),
        None => home()?.join(".cache/rroute"),
    };
    if !state.is_absolute() {
        return Err(protocol::invalid("RROUTE_STATE must be absolute"));
    }
    Ok(state)
}

fn home() -> io::Result<PathBuf> {
    setting("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| protocol::invalid("requires an absolute HOME"))
}

fn make_state(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

fn check_access(path: &Path, mode: libc::c_int) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    if unsafe { libc::access(path.as_ptr(), mode) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn resolve_directory(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(protocol::invalid(
            "directory must be absolute and contain no parent steps",
        ));
    }
    match path.canonicalize() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::symlink_metadata(path) {
                Ok(_) => return Err(error),
                Err(missing) if missing.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let Some((parent, name)) = path.parent().zip(path.file_name()) else {
                return Err(error);
            };
            Ok(resolve_directory(parent)?.join(name))
        }
        result => result,
    }
}

pub fn check_state_location(state: &Path, root: &Path) -> io::Result<()> {
    if state.starts_with(root) {
        return Err(protocol::invalid(
            "RROUTE_STATE must be outside RROUTE_ROOT",
        ));
    }
    Ok(())
}

#[derive(Default)]
pub struct Config {
    root: Option<OsString>,
    pub slots: Option<OsString>,
    cache: Option<OsString>,
    path: Option<OsString>,
}

impl Config {
    pub fn mirror_root(&self) -> io::Result<PathBuf> {
        let root = setting("RROUTE_ROOT")
            .or_else(|| self.root.clone())
            .map(PathBuf::from)
            .ok_or_else(|| protocol::invalid("worker requires RROUTE_ROOT"))?;
        if root == Path::new("/")
            || !root.is_absolute()
            || root.canonicalize()? != root
            || !root.is_dir()
        {
            return Err(protocol::invalid(
                "RROUTE_ROOT must be a canonical directory below /",
            ));
        }
        Ok(root)
    }

    pub fn load() -> io::Result<Self> {
        let data = match fs::read(state_path()?.join("machine-v1")) {
            Ok(data) => data,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let [root, slots, cache, path] = protocol::decode_args(&data)?
            .try_into()
            .map_err(|_| protocol::invalid("invalid machine configuration"))?;
        Ok(Self {
            root: Some(root),
            slots: Some(slots),
            cache: Some(cache),
            path: Some(path),
        })
    }

    pub fn apply(&self, command: &mut Command) {
        for (key, value) in [("PATH", &self.path), ("MBX_CACHE_DIR", &self.cache)] {
            if let Some(value) = value {
                command.env(key, value);
            }
        }
    }
}

fn setup(
    root: &OsStr,
    slots: &OsStr,
    cache: &OsStr,
    shim: &OsStr,
    tools: &[OsString],
) -> io::Result<()> {
    if !cfg!(target_os = "linux") {
        return Err(protocol::invalid("machine setup requires a Linux worker"));
    }
    let count = slot_count(slots)?;
    let root = Path::new(root);
    let cache = Path::new(cache);
    let state = state_path()?;
    if !root.is_absolute()
        || root == Path::new("/")
        || root.canonicalize()? != root
        || !root.is_dir()
    {
        return Err(protocol::invalid(
            "ROOT must be a canonical directory below /",
        ));
    }
    if setting("RROUTE_ROOT").is_some_and(|value| value != root.as_os_str()) {
        return Err(protocol::invalid(
            "ROOT conflicts with the worker's RROUTE_ROOT environment",
        ));
    }
    if let Some(value) = setting("RROUTE_SLOTS")
        && slot_count(&value)? != count
    {
        return Err(protocol::invalid(
            "SLOTS conflicts with the worker's RROUTE_SLOTS environment",
        ));
    }
    check_access(root, libc::W_OK | libc::X_OK)?;
    // Repository paths and cache paths must remain independent of mirror sync.
    let state = resolve_directory(&state)?;
    let cache = resolve_directory(cache)?;
    if state.starts_with(root) || cache.starts_with(root) {
        return Err(protocol::invalid(
            "worker state and cache must be outside ROOT",
        ));
    }
    let home = home()?;
    let shim = Path::new(shim);
    let cargo = shim.join("cargo");
    if !shim.is_absolute() || !cargo.is_file() || check_access(&cargo, libc::X_OK).is_err() {
        return Err(protocol::invalid(
            "SHIM-DIR must contain the installed mbx Cargo shim",
        ));
    }
    let inherited = setting("PATH").unwrap_or_default();
    let paths = std::iter::once(shim.to_owned())
        .chain(tools.iter().map(PathBuf::from))
        .chain([home.join(".cargo/bin"), home.join(".local/bin")])
        .chain(std::env::split_paths(&inherited).filter(|path| path.is_absolute()));
    if tools.iter().any(|path| !Path::new(path).is_absolute()) {
        return Err(protocol::invalid("TOOLS-DIR must be absolute"));
    }
    let path =
        std::env::join_paths(paths).map_err(|error| protocol::invalid(&error.to_string()))?;
    make_state(&state)?;
    fs::create_dir_all(&cache)?;
    check_access(&cache, libc::W_OK | libc::X_OK)?;
    for tool in ["mbx", "git", "rsync"] {
        let output = Command::new(tool)
            .arg("--version")
            .env("PATH", &path)
            .env("MBX_CACHE_DIR", &cache)
            .current_dir(&home)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| io::Error::other(format!("cannot run {tool}: {error}")))?;
        if !output.status.success()
            || (tool == "rsync"
                && !String::from_utf8_lossy(&output.stdout)
                    .split_ascii_whitespace()
                    .nth(2)
                    .is_some_and(|version| version.starts_with("3.")))
        {
            return Err(io::Error::other(format!(
                "{tool} readiness check failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
    }
    let data = protocol::encode_args(&[root.into(), slots.into(), cache.into(), path])?;
    let config = state.join("machine-v1");
    if fs::read(&config).ok().as_deref() != Some(&data) {
        let guard = lock_file(&state.join("activity.lock"))?;
        guard.try_lock().map_err(|error| {
            io::Error::other(format!(
                "cannot change setup while worker is active: {error}"
            ))
        })?;
        atomic_write(&config, &data)?;
    }
    Ok(())
}

pub fn slot_count(value: &OsStr) -> io::Result<u64> {
    value
        .to_str()
        .and_then(|value| value.parse().ok())
        .filter(|count| (1..=1024).contains(count))
        .ok_or_else(|| protocol::invalid("slot count must be between 1 and 1024"))
}

pub fn activity() -> io::Result<Activity> {
    let state = state_path()?;
    make_state(&state)?;
    let local = lock_file(&state.join("activity.lock"))?;
    local.lock_shared()?;
    let system = if cfg!(target_os = "linux") {
        match File::open("/etc/rroute/idle.lock") {
            Ok(handle) => {
                handle.lock_shared()?;
                Some(handle)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    contact(&state)?;
    Ok(Activity {
        state,
        local,
        system,
    })
}

pub struct Activity {
    state: PathBuf,
    local: File,
    system: Option<File>,
}

impl Activity {
    pub fn inherit(&self, command: &mut Command) {
        use std::os::unix::process::CommandExt;
        let handles = [
            Some(self.local.as_raw_fd()),
            self.system.as_ref().map(AsRawFd::as_raw_fd),
        ];
        // The transfer process execs rsync and must keep the activity locks alive.
        unsafe {
            command.pre_exec(move || {
                for fd in handles.into_iter().flatten() {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        let _ = contact(&self.state);
    }
}

#[cfg(target_os = "linux")]
fn contact(state: &Path) -> io::Result<()> {
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } != 0 {
        return Err(io::Error::last_os_error());
    }
    atomic_write(
        &state.join("contact"),
        format!("{} {}\n", boot.trim(), now.tv_sec).as_bytes(),
    )
}

#[cfg(not(target_os = "linux"))]
fn contact(_state: &Path) -> io::Result<()> {
    Ok(())
}

pub fn lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

fn atomic_write(path: &Path, contents: &[u8]) -> io::Result<()> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let (mut file, temporary) = loop {
        let temporary = path.with_extension(format!(
            "tmp-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
        {
            Ok(file) => break (file, temporary),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let result = file
        .write_all(contents)
        .and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}
