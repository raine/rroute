use crate::protocol::{
    self, ACQUIRE, COMPLETE, CONTACT, ERROR, HEARTBEAT, HELLO, INVENTORY, PRELAUNCH, READY,
    RELEASE, RUN, STDERR, STDOUT,
};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

pub enum Completion {
    Exit(u8),
    Signal(u8),
}

const SETUP_TIMEOUT: Duration = Duration::from_secs(12);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
const QUERY_OUTPUT_LIMIT: u64 = 4096;
pub const RSYNC_SSH: &str = "ssh -T -e none -o BatchMode=yes -o ConnectTimeout=5 -o ClearAllForwardings=yes -o StdinNull=no -o SessionType=default -o ForkAfterAuthentication=no -o ServerAliveInterval=15 -o ServerAliveCountMax=3";

type Input = Arc<Mutex<Option<ChildStdin>>>;

pub fn ssh_command(host: &OsStr) -> Command {
    let mut command = Command::new("ssh");
    command
        .args(RSYNC_SSH.split_ascii_whitespace().skip(1))
        .env("LC_ALL", "C")
        .arg("--")
        .arg(host);
    command
}

pub enum QueryError {
    Start(io::Error),
    Running(io::Error),
}

impl From<QueryError> for io::Error {
    fn from(error: QueryError) -> Self {
        match error {
            QueryError::Start(error) | QueryError::Running(error) => error,
        }
    }
}

pub fn query(
    host: &OsStr,
    command: &OsStr,
    timeout: Duration,
) -> Result<std::process::Output, QueryError> {
    let child = ssh_command(host)
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(QueryError::Start)?;
    query_output(child, timeout).map_err(QueryError::Running)
}

fn query_output(mut child: Child, timeout: Duration) -> io::Result<std::process::Output> {
    fn collect(pipe: impl Read + Send + 'static) -> mpsc::Receiver<io::Result<Vec<u8>>> {
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let mut pipe = pipe;
            let mut bytes = Vec::new();
            let result = pipe
                .by_ref()
                .take(QUERY_OUTPUT_LIMIT)
                .read_to_end(&mut bytes)
                .and_then(|_| io::copy(&mut pipe, &mut io::sink()))
                .map(|_| bytes);
            let _ = send.send(result);
        });
        receive
    }
    let stdout = collect(child.stdout.take().unwrap());
    let stderr = collect(child.stderr.take().unwrap());
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            let read = |pipe: mpsc::Receiver<io::Result<Vec<u8>>>| {
                let wait = deadline.saturating_duration_since(Instant::now());
                pipe.recv_timeout(wait.min(CLOSE_TIMEOUT))
                    .map_err(|error| match error {
                        mpsc::RecvTimeoutError::Timeout => probe_timeout(),
                        mpsc::RecvTimeoutError::Disconnected => io::Error::other(error),
                    })?
            };
            return Ok(std::process::Output {
                status,
                stdout: read(stdout)?,
                stderr: read(stderr)?,
            });
        }
        let Ok(wait) = remaining(deadline) else {
            let _ = child.kill();
            child.wait()?;
            return Err(probe_timeout());
        };
        thread::sleep(wait.min(Duration::from_millis(20)));
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(probe_timeout)
}

fn probe_timeout() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "SSH probe timed out")
}

const CONNECT_FAILURES: &[&str] = &[
    "Connection timed out",
    "Operation timed out",
    "Connection refused",
    "No route to host",
    "Network is unreachable",
    "Host is down",
];

#[derive(PartialEq, Eq)]
pub enum SshFailure {
    Unreachable,
    BeforeDispatch,
    Interrupted,
    Unknown,
}

impl SshFailure {
    pub fn from_query(output: &std::process::Output) -> Self {
        if !output.stdout.is_empty() {
            return Self::Unknown;
        }
        Self::classify(
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
        )
    }

    fn classify(code: Option<i32>, diagnostics: &str) -> Self {
        if code != Some(255) || diagnostics.len() as u64 >= QUERY_OUTPUT_LIMIT {
            return Self::Unknown;
        }
        let lines: Vec<_> = diagnostics
            .lines()
            .map(str::trim_end)
            .filter(|line| {
                !line.is_empty()
                    && !line.starts_with("debug1: ")
                    && !line.starts_with("debug2: ")
                    && !line.starts_with("debug3: ")
            })
            .collect();
        let direct_failure = |line: &&str| {
            line.starts_with("ssh: connect to host ")
                && line
                    .rsplit_once(": ")
                    .is_some_and(|(_, reason)| CONNECT_FAILURES.contains(&reason))
        };
        let jump_failure = lines.split_first().is_some_and(|(first, rest)| {
            first
                .strip_prefix("channel 0: open failed: connect failed: ")
                .is_some_and(|reason| CONNECT_FAILURES.contains(&reason))
                && rest.iter().all(|line| {
                    matches!(
                        *line,
                        "stdio forwarding failed"
                            | "kex_exchange_identification: Connection closed by remote host"
                            | "Connection closed by UNKNOWN port 65535"
                    )
                })
        });
        if (!lines.is_empty() && lines.iter().all(direct_failure)) || jump_failure {
            return Self::Unreachable;
        }
        if lines.iter().any(|line| ssh_rejected(line)) {
            return Self::BeforeDispatch;
        }
        let exchange_interrupted = |line: &str| {
            matches!(
                line,
                "kex_exchange_identification: read: Connection reset by peer"
                    | "kex_exchange_identification: Connection closed by remote host"
                    | "ssh_exchange_identification: read: Connection reset by peer"
                    | "ssh_exchange_identification: Connection closed by remote host"
            )
        };
        let peer_interrupted = |line: &str| {
            line.strip_prefix("Connection reset by ")
                .or_else(|| line.strip_prefix("Connection closed by "))
                .and_then(|peer| peer.rsplit_once(" port "))
                .is_some_and(|(address, port)| !address.is_empty() && port.parse::<u16>().is_ok())
        };
        match lines.as_slice() {
            [line] if exchange_interrupted(line) || peer_interrupted(line) => Self::Interrupted,
            [exchange, peer] if exchange_interrupted(exchange) && peer_interrupted(peer) => {
                Self::Interrupted
            }
            _ => Self::Unknown,
        }
    }
}

fn ssh_rejected(line: &str) -> bool {
    line == "Host key verification failed."
        || line == "hostname contains invalid characters"
        || line.starts_with("ssh: Could not resolve hostname ")
        || line.contains(": Bad configuration option: ")
        || line
            .split_once(": Permission denied (")
            .is_some_and(|(_, methods)| methods.ends_with(")."))
}

pub struct Session {
    ssh: Ssh,
    input: Input,
    output: ChildStdout,
    pub token: OsString,
}

pub enum Failure {
    Prelaunch(String),
    Unknown(String),
    Output(String),
}

impl Failure {
    pub fn message(self) -> String {
        match self {
            Self::Prelaunch(message) | Self::Unknown(message) | Self::Output(message) => message,
        }
    }

    fn diagnostics(self, ssh: &Ssh) -> Self {
        match self {
            Self::Prelaunch(message) => Self::Prelaunch(ssh.with_diagnostics(message)),
            Self::Unknown(message) => Self::Unknown(ssh.with_diagnostics(message)),
            Self::Output(message) => Self::Output(ssh.with_diagnostics(message)),
        }
    }
}

struct Ssh {
    ssh: Child,
    diagnostics: mpsc::Receiver<Vec<u8>>,
}

pub struct AcquireFailure {
    pub message: String,
    pub unreachable: bool,
}

impl Session {
    pub fn acquire(host: &OsStr, request: &[u8]) -> Result<Self, AcquireFailure> {
        let mut ssh = ssh_command(host)
            .arg(shell_command([&*worker(), OsStr::new("_worker")]))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| AcquireFailure {
                message: format!("cannot start SSH: {error}"),
                unreachable: false,
            })?;
        // SSH may set its pipes nonblocking. Give it a separate stderr descriptor.
        let mut stderr = ssh.stderr.take().unwrap();
        let (report, diagnostics) = mpsc::channel();
        thread::spawn(move || {
            let mut captured = Vec::new();
            let _ = stderr.by_ref().take(4096).read_to_end(&mut captured);
            let _ = io::copy(&mut stderr, &mut io::sink());
            let _ = report.send(captured);
        });
        let input = Arc::new(Mutex::new(ssh.stdin.take()));
        let mut output = ssh.stdout.take().unwrap();
        let mut ssh = Ssh { ssh, diagnostics };
        let (hello_send, hello_receive) = mpsc::channel();
        let (ready_send, ready_receive) = mpsc::channel();
        let writer = input.clone();
        let host = host.to_owned();
        let request = request.to_vec();
        thread::spawn(move || {
            let hello = handshake(&mut output);
            let matched = hello.is_ok();
            if hello_send.send(hello).is_ok() && matched {
                let result =
                    negotiate(&writer, &mut output, &request, &host).map(|token| (output, token));
                let _ = ready_send.send(result);
            }
        });
        let mut contacted = false;
        let result = match hello_receive.recv_timeout(SETUP_TIMEOUT) {
            Ok(Ok(())) => {
                contacted = true;
                heartbeat(input.clone());
                ready_receive
                    .recv_timeout(Duration::from_secs(protocol::MAX_WAIT + 30))
                    .unwrap_or_else(|_| Err("SSH mirror acquisition timed out".into()))
            }
            Ok(Err(error)) => Err(error),
            Err(_) => Err("SSH worker handshake timed out".into()),
        };
        match result {
            Ok((output, token)) => Ok(Self {
                ssh,
                input,
                output,
                token,
            }),
            Err(error) => {
                if !contacted {
                    input.lock().unwrap().take();
                }
                let code = ssh.finish().and_then(|status| status.code());
                input.lock().unwrap().take();
                let error = if matches!(code, Some(126 | 127)) {
                    "SSH could not launch the worker".into()
                } else {
                    error
                };
                let diagnostics = ssh.diagnostics();
                Err(AcquireFailure {
                    message: with_diagnostics(error, &diagnostics),
                    unreachable: !contacted
                        && SshFailure::classify(code, &diagnostics) == SshFailure::Unreachable,
                })
            }
        }
    }

    pub fn run(&mut self, request: &[u8]) -> Result<Completion, Failure> {
        // Once the Run write is attempted, replay could execute the command twice.
        send(&self.input, RUN, request).map_err(unknown)?;
        loop {
            match protocol::receive(&mut self.output).map_err(unknown)? {
                (STDOUT, data) => forward(io::stdout().lock(), &data)?,
                (STDERR, data) => forward(io::stderr().lock(), &data)?,
                (COMPLETE, data) => {
                    let code = match data.as_slice() {
                        [0, code] => Completion::Exit(*code),
                        [1, signal @ 1..=127] => Completion::Signal(*signal),
                        _ => return Err(unknown("invalid completion frame")),
                    };
                    return Ok(code);
                }
                (PRELAUNCH, data) => return Err(Failure::Prelaunch(worker_error(&data))),
                (ERROR, data) => return Err(unknown(worker_error(&data))),
                _ => return Err(unknown("unexpected worker response")),
            }
        }
    }

    pub fn inventory(&mut self, live: &[u8]) -> Result<(), Failure> {
        let transport = |error| Failure::Prelaunch(setup_error(error));
        send(&self.input, INVENTORY, live).map_err(transport)?;
        match protocol::receive(&mut self.output).map_err(transport)? {
            (READY, data) if data.is_empty() => Ok(()),
            (ERROR, data) => Err(Failure::Prelaunch(worker_error(&data))),
            _ => Err(Failure::Prelaunch(
                "unexpected response to Git worktree inventory".into(),
            )),
        }
    }

    pub fn release<T>(self, result: Result<T, Failure>) -> Result<T, Failure> {
        let Self { mut ssh, input, .. } = self;
        if result.is_ok() || matches!(result, Err(Failure::Prelaunch(_))) {
            let _ = send(&input, RELEASE, &[]);
        }
        input.lock().unwrap().take();
        ssh.finish();
        result.map_err(|error| error.diagnostics(&ssh))
    }
}

impl Ssh {
    fn finish(&mut self) -> Option<ExitStatus> {
        let deadline = Instant::now() + CLOSE_TIMEOUT;
        loop {
            match self.ssh.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                _ => break,
            }
        }
        let _ = self.ssh.kill();
        self.ssh.wait().ok()
    }

    fn with_diagnostics(&self, error: String) -> String {
        with_diagnostics(error, &self.diagnostics())
    }

    fn diagnostics(&self) -> String {
        self.diagnostics
            .recv_timeout(Duration::from_millis(100))
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default()
    }
}

fn with_diagnostics(error: String, diagnostics: &str) -> String {
    if diagnostics.trim().is_empty() {
        error
    } else {
        format!("{error} ({})", diagnostics.trim())
    }
}

fn handshake(output: &mut ChildStdout) -> Result<(), String> {
    let mut hello = [0; HELLO.len()];
    output
        .read_exact(&mut hello)
        .map_err(|error| format!("SSH transport failed before worker handshake: {error}"))?;
    if hello[..HELLO.len() - 1] != HELLO[..HELLO.len() - 1] {
        return Err("unexpected worker handshake bytes".into());
    }
    if hello != HELLO {
        return Err("incompatible worker handshake".into());
    }
    Ok(())
}

fn negotiate(
    input: &Input,
    output: &mut ChildStdout,
    request: &[u8],
    host: &OsStr,
) -> Result<OsString, String> {
    send(input, ACQUIRE, request).map_err(setup_error)?;
    let mut reply = protocol::receive(&mut *output).map_err(setup_error)?;
    if reply.0 == CONTACT {
        crate::machine::remember_wake(host, &reply.1);
        reply = protocol::receive(output).map_err(setup_error)?;
    }
    match reply {
        (READY, data) if data.len() == 32 && data.iter().all(u8::is_ascii_hexdigit) => {
            Ok(OsString::from_vec(data))
        }
        (ERROR, data) => Err(worker_error(&data)),
        _ => Err("unexpected worker response while acquiring mirror".into()),
    }
}

pub fn worker() -> OsString {
    crate::setting("RROUTE_WORKER").unwrap_or_else(|| "rroute".into())
}

pub fn shell_command<'a>(args: impl IntoIterator<Item = &'a OsStr>) -> OsString {
    let mut command = b"exec".to_vec();
    for arg in args {
        command.extend_from_slice(b" '");
        for &byte in arg.as_bytes() {
            if byte == b'\'' {
                command.extend_from_slice(b"'\\''");
            } else {
                command.push(byte);
            }
        }
        command.push(b'\'');
    }
    OsString::from_vec(command)
}

fn send(input: &Input, tag: u8, data: &[u8]) -> io::Result<()> {
    let mut input = input.lock().unwrap();
    protocol::send(input.as_mut().ok_or(io::ErrorKind::BrokenPipe)?, tag, data)
}

fn heartbeat(input: Input) {
    thread::spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(5));
            if send(&input, HEARTBEAT, &[]).is_err() {
                break;
            }
        }
    });
}

fn setup_error(error: io::Error) -> String {
    format!("SSH transport failed during mirror setup: {error}")
}

fn unknown(error: impl std::fmt::Display) -> Failure {
    Failure::Unknown(format!("remote outcome unknown after dispatch: {error}"))
}

fn worker_error(data: &[u8]) -> String {
    format!("worker failed: {}", String::from_utf8_lossy(data))
}

fn forward(mut stream: impl Write, data: &[u8]) -> Result<(), Failure> {
    match stream.write_all(data).and_then(|()| stream.flush()) {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => {
            result.map_err(|error| Failure::Output(format!("cannot write remote output: {error}")))
        }
    }
}
