use crate::protocol::{
    self, ACQUIRE, COMPLETE, CONTACT, ERROR, HEARTBEAT, HELLO, INVENTORY, PRELAUNCH, READY,
    RELEASE, RUN, STDERR, STDOUT,
};
use crate::{machine, mirror::Store};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(100);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(30);

pub fn serve() -> io::Result<()> {
    io::stdout().write_all(HELLO)?;
    io::stdout().flush()?;
    let control = Control::start();
    if let Err(error) = session(&control) {
        if matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
        ) {
            return Ok(());
        }
        report(ERROR, &error)?;
    }
    Ok(())
}

fn session(control: &Control) -> io::Result<()> {
    let (tag, data) = control.receive()?;
    if tag != ACQUIRE {
        return Err(protocol::invalid("expected mirror acquisition"));
    }
    let fields = protocol::decode_args(&data)?;
    let (path, repo, wake) = match fields.as_slice() {
        [path, repo] => (path, repo, false),
        [path, repo, wake] if wake == "wake" => (path, repo, true),
        _ => return Err(protocol::invalid("invalid mirror request")),
    };
    if !Path::new(repo).is_absolute() {
        return Err(protocol::invalid("invalid Git repository path"));
    }
    let _activity = machine::activity()?;
    if wake {
        let target = machine::worker_wake_info().unwrap_or_default();
        protocol::send(io::stdout().lock(), CONTACT, target.as_bytes())?;
    }
    let config = machine::Config::load()?;
    let store = Store::open(&config)?;
    let mirror = wait_for(
        control,
        setting_number(
            "RROUTE_CHECKOUT_WAIT",
            protocol::CHECKOUT_WAIT,
            protocol::MAX_WAIT,
        )?,
        || store.acquire(Path::new(path), repo),
        "cannot lease mirror: checkout wait expired",
    )?;
    // Capture candidates before the client inventories its worktrees. Recheck
    // each generation under lock so intervening sessions invalidate the snapshot.
    let candidates = store.candidates(repo)?;
    protocol::send(io::stdout().lock(), READY, mirror.token.as_bytes())?;

    let (tag, data) = control.receive()?;
    if tag != INVENTORY {
        return Err(protocol::invalid("expected Git worktree inventory"));
    }
    if !data.is_empty() {
        let live = protocol::decode_args(&data)?;
        if !live.contains(path) || !live.iter().all(|path| Path::new(path).is_absolute()) {
            return Err(protocol::invalid("invalid Git worktree inventory"));
        }
        adopt_orphans()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        if let Err(error) = store.collect(
            candidates,
            &live,
            || control.connected() && Instant::now() < deadline,
            |path| clean(control, path, deadline, &config),
        ) {
            eprintln!("rroute: mirror cleanup failed: {error}");
        }
    }
    control.check()?;
    protocol::send(io::stdout().lock(), READY, &[])?;

    let (tag, data) = control.receive()?;
    if tag == RELEASE && data.is_empty() {
        return Ok(());
    }
    if tag != RUN {
        return Err(protocol::invalid("expected command request"));
    }
    let result = (|| {
        let fields = protocol::decode_args(&data)?;
        let (cwd, argv, env) = protocol::decode_run(&fields)?;
        if argv.first().is_none_or(|program| program.is_empty()) || Path::new(cwd).is_absolute() {
            return Err(protocol::invalid("invalid command request"));
        }
        let cwd = mirror.path.join(cwd).canonicalize().map_err(|error| {
            io::Error::other(format!("cannot open synced command cwd {cwd:?}: {error}"))
        })?;
        if !cwd.starts_with(&mirror.path) {
            return Err(protocol::invalid("command cwd is outside mirror"));
        }
        let count = crate::setting("RROUTE_SLOTS")
            .or(config.slots.clone())
            .as_deref()
            .map(machine::slot_count)
            .transpose()?
            .unwrap_or(2);
        let slot = wait_for(
            control,
            setting_number("RROUTE_SLOT_WAIT", protocol::SLOT_WAIT, protocol::MAX_WAIT)?,
            || store.slot(count),
            "no free command slot: slot wait expired",
        )?;
        control.check()?;
        adopt_orphans()?;
        let mut command = crate::command(argv, "remote");
        config.apply(&mut command);
        let child = command
            .envs(env)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|error| io::Error::other(format!("cannot launch {:?}: {error}", argv[0])))?;
        Ok::<_, io::Error>((slot, child))
    })();
    let (slot, child) = match result {
        Ok(value) => value,
        Err(error) => return report(PRELAUNCH, &error),
    };
    let completion = run(control, child)
        .and_then(|status| protocol::send(io::stdout().lock(), COMPLETE, &status));
    #[cfg(target_os = "linux")]
    if completion.is_err() {
        terminate_descendants();
    }
    completion?;
    drop(slot);

    // Keep the checkout leased while the client pulls artifacts.
    let (tag, data) = control.receive()?;
    if tag != RELEASE || !data.is_empty() {
        return Err(protocol::invalid("expected mirror release"));
    }
    Ok(())
}

pub fn transfer(args: &[OsString]) -> io::Result<()> {
    let [path, token, mode, rsync @ ..] = args else {
        return Err(protocol::invalid("invalid transfer request"));
    };
    let path = Path::new(path);
    let activity = machine::activity()?;
    let config = machine::Config::load()?;
    let transfer = Store::open(&config)?.transfer(path, token)?;
    let destination = rsync.last().and_then(|arg| arg.to_str());
    let artifact = match (mode.to_str(), destination) {
        (Some("upload"), Some(".")) => None,
        (Some("pull"), Some(destination)) => Some(
            crate::mirror::pull_path(destination)
                .filter(|_| destination.ends_with('/'))
                .ok_or_else(|| protocol::invalid("invalid artifact directory"))?,
        ),
        _ => return Err(protocol::invalid("invalid transfer mode")),
    };
    if !rsync.first().is_some_and(|arg| arg == "--server")
        || rsync.get(1).is_some_and(|arg| arg == "--sender") != artifact.is_some()
    {
        return Err(protocol::invalid("unexpected rsync server arguments"));
    }
    let directory = if let Some(relative) = artifact {
        match crate::mirror::artifact_dir(path, relative, false) {
            Ok(directory) => Some(directory),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let mut command = Command::new("rsync");
    config.apply(&mut command);
    activity.inherit(&mut command);
    match (artifact, &directory) {
        (Some(_), Some(_)) => command.args(&rsync[..rsync.len() - 1]).arg("./"),
        (Some(relative), None) => command
            .args(&rsync[..rsync.len() - 1])
            .arg(format!("./{relative}/")),
        (None, _) => command.args(rsync),
    };
    command.current_dir(path);
    // Keep the transfer pinned even if rsync forks or the SSH session exits.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(transfer.as_raw_fd(), libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            if let Some(directory) = &directory
                && libc::fchdir(directory.as_raw_fd()) == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Err(command.exec())
}

fn clean(control: &Control, path: &Path, deadline: Instant, config: &machine::Config) -> bool {
    let mbx = crate::setting("RROUTE_MBX").unwrap_or_else(|| "mbx".into());
    let mut command = Command::new(mbx);
    config.apply(&mut command);
    command
        .arg("clean")
        .arg(path)
        .current_dir(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .and_then(|mut child| {
            let status = finish_group(control, &mut child, Some(deadline));
            #[cfg(target_os = "linux")]
            terminate_descendants();
            status
        })
        .is_ok_and(|status| status.success())
}

#[cfg(target_os = "linux")]
fn adopt_orphans() -> io::Result<()> {
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn adopt_orphans() -> io::Result<()> {
    Ok(())
}

fn setting_number(name: &str, default: u64, max: u64) -> io::Result<u64> {
    crate::setting(name).map_or(Ok(default), |value| {
        value
            .to_str()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|&value| value <= max)
            .ok_or_else(|| protocol::invalid(&format!("invalid {name}")))
    })
}

fn wait_for<T>(
    control: &Control,
    seconds: u64,
    mut acquire: impl FnMut() -> io::Result<Option<T>>,
    error: &str,
) -> io::Result<T> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        control.check()?;
        if let Some(lease) = acquire()? {
            return Ok(lease);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, error.to_owned()));
        }
        thread::sleep(TICK);
    }
}

struct Control {
    frames: mpsc::Receiver<(u8, Vec<u8>)>,
    last_seen: Arc<Mutex<Option<Instant>>>,
}

impl Control {
    fn start() -> Self {
        let (send, frames) = mpsc::sync_channel(2);
        let last_seen = Arc::new(Mutex::new(Some(Instant::now())));
        let activity = last_seen.clone();
        thread::spawn(move || {
            let mut input = io::stdin().lock();
            while let Ok((tag, data)) = protocol::receive(&mut input) {
                *activity.lock().unwrap() = Some(Instant::now());
                if tag == HEARTBEAT && data.is_empty() {
                    continue;
                }
                if send.try_send((tag, data)).is_err() {
                    break;
                }
            }
            *activity.lock().unwrap() = None;
        });
        Self { frames, last_seen }
    }

    fn connected(&self) -> bool {
        self.last_seen
            .lock()
            .unwrap()
            .is_some_and(|last| last.elapsed() < HEARTBEAT_TIMEOUT)
    }

    fn check(&self) -> io::Result<()> {
        if self.connected() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "client heartbeat lost",
            ))
        }
    }

    fn receive(&self) -> io::Result<(u8, Vec<u8>)> {
        loop {
            match self.frames.recv_timeout(TICK) {
                Ok(frame) => return Ok(frame),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => self.check()?,
            }
        }
    }
}

fn report(tag: u8, error: &io::Error) -> io::Result<()> {
    let message = error.to_string();
    protocol::send(
        io::stdout().lock(),
        tag,
        &message.as_bytes()[..message.floor_char_boundary(4096)],
    )
}

fn run(control: &Control, mut child: std::process::Child) -> io::Result<[u8; 2]> {
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out = thread::spawn(move || stream(stdout, STDOUT));
    let err = thread::spawn(move || stream(stderr, STDERR));
    let status = finish_group(control, &mut child, None)?;
    while !out.is_finished() || !err.is_finished() {
        control.check()?;
        #[cfg(target_os = "linux")]
        if reap_orphans(None)? {
            continue;
        }
        thread::sleep(TICK);
    }
    out.join().unwrap()?;
    err.join().unwrap()?;
    #[cfg(target_os = "linux")]
    {
        reap_orphans(None)?;
        control.check()?;
    }
    Ok(match status.code() {
        Some(code) => [0, code as u8],
        None => [1, status.signal().unwrap() as u8],
    })
}

fn finish_group(
    control: &Control,
    child: &mut std::process::Child,
    deadline: Option<Instant>,
) -> io::Result<std::process::ExitStatus> {
    let pid = child.id() as libc::pid_t;
    let outcome = loop {
        if deadline.is_some_and(|time| Instant::now() >= time) {
            break Err(io::ErrorKind::TimedOut.into());
        }
        match control.check().and_then(|()| exited(pid)) {
            Ok(false) => {
                #[cfg(target_os = "linux")]
                match reap_orphans(Some(pid)) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => break Err(error),
                }
                thread::sleep(TICK);
            }
            result => break result,
        }
    };
    // Keep the leader unreaped until after signaling so its PID cannot be reused.
    unsafe { libc::kill(-pid, libc::SIGKILL) };
    #[cfg(target_os = "linux")]
    outcome?;
    let status = child.wait();
    reap_group(pid)?;
    #[cfg(not(target_os = "linux"))]
    outcome?;
    status
}

fn exited(pid: libc::pid_t) -> io::Result<bool> {
    Ok(waitable_exit(libc::P_PID, pid as libc::id_t, 0)?.is_some())
}

fn waitable_exit(
    kind: libc::idtype_t,
    id: libc::id_t,
    flags: libc::c_int,
) -> io::Result<Option<libc::pid_t>> {
    let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
    let result = unsafe {
        libc::waitid(
            kind,
            id,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT | flags,
        )
    };
    if result == 0 {
        let pid = unsafe { info.si_pid() };
        return Ok((pid != 0).then_some(pid));
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::Interrupted {
        Ok(None)
    } else {
        Err(error)
    }
}

#[cfg(target_os = "linux")]
fn reap_orphans(leader: Option<libc::pid_t>) -> io::Result<bool> {
    // The session thread runs one managed child at a time. This wait excludes
    // other threads' direct children and leaves the current leader waitable.
    // Bound the batch so orphan exits cannot starve the control and deadline checks.
    for _ in 0..64 {
        let pid = if let Some(leader) = leader {
            match waitable_exit(libc::P_ALL, 0, libc::__WNOTHREAD)? {
                Some(pid) if pid == leader => return Ok(true),
                Some(pid) => pid,
                None => return Ok(false),
            }
        } else {
            -1
        };
        let flags = libc::WNOHANG | libc::__WNOTHREAD;
        match unsafe { libc::waitpid(pid, std::ptr::null_mut(), flags) } {
            0 => return Ok(false),
            -1 => {
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(libc::ECHILD) if leader.is_none() => return Ok(false),
                    Some(libc::EINTR) => {}
                    _ => return Err(error),
                }
            }
            _ => {}
        }
    }
    // A full batch may leave zombies ready to reap. Poll again without sleeping.
    Ok(true)
}

#[cfg(target_os = "linux")]
fn terminate_descendants() {
    // The session thread owns the job's children. As each layer dies, the
    // subreaper adopts the next, even across process groups and sessions.
    let flags = libc::__WALL | libc::__WNOTHREAD;
    let nonblocking = flags | libc::WNOHANG;
    loop {
        for _ in 0..64 {
            match unsafe { libc::waitpid(-1, std::ptr::null_mut(), nonblocking) } {
                0 => break,
                -1 if io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) => return,
                _ => {}
            }
        }
        let mut signaled = false;
        let mut reaped = false;
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(pid) = name
                    .to_str()
                    .and_then(|name| name.parse::<libc::pid_t>().ok())
                    .filter(|&pid| pid > 0)
                else {
                    continue;
                };
                // Zero identifies a live child of this thread. If it exits
                // before kill, it stays waitable and pins its PID.
                match unsafe { libc::waitpid(pid, std::ptr::null_mut(), nonblocking) } {
                    0 => signaled |= unsafe { libc::kill(pid, libc::SIGKILL) } == 0,
                    pid if pid > 0 => reaped = true,
                    _ => {}
                }
            }
        }
        // The scan may have passed a descendant's PID before it was adopted.
        // Rescan if we reaped a child while scanning.
        if reaped {
            continue;
        }
        if signaled {
            unsafe { libc::waitpid(-1, std::ptr::null_mut(), flags) };
        } else {
            thread::sleep(TICK);
        }
    }
}

fn reap_group(pid: libc::pid_t) -> io::Result<()> {
    loop {
        if unsafe { libc::waitpid(-pid, std::ptr::null_mut(), 0) } >= 0 {
            continue;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ECHILD) => return Ok(()),
            Some(libc::EINTR) => {}
            _ => return Err(error),
        }
    }
}

fn stream(mut pipe: impl Read, tag: u8) -> io::Result<()> {
    let mut buffer = [0; 16 * 1024];
    loop {
        let count = match pipe.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            return Ok(());
        }
        protocol::send(io::stdout().lock(), tag, &buffer[..count])?;
    }
}
