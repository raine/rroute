use crate::protocol::{
    self, ACQUIRE, COMPLETE, ERROR, HEARTBEAT, HELLO, INVENTORY, PRELAUNCH, READY, RELEASE, RUN,
    STDERR, STDOUT,
};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
pub const RSYNC_SSH: &str = "ssh -T -e none -o BatchMode=yes -o ConnectTimeout=5 -o ClearAllForwardings=yes -o StdinNull=no -o SessionType=default -o ForkAfterAuthentication=no -o ServerAliveInterval=15 -o ServerAliveCountMax=3";

type Input = Arc<Mutex<Option<ChildStdin>>>;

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

impl Session {
    pub fn acquire(host: &OsStr, request: Vec<u8>) -> Result<Self, String> {
        let mut ssh = Command::new("ssh")
            .args(RSYNC_SSH.split_ascii_whitespace().skip(1))
            .arg("--")
            .arg(host)
            .arg(shell_command([&*worker(), OsStr::new("_worker")]))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("cannot start SSH: {error}"))?;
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
        thread::spawn(move || {
            let hello = handshake(&mut output);
            let matched = hello.is_ok();
            if hello_send.send(hello).is_ok() && matched {
                let result = negotiate(&writer, &mut output, &request).map(|token| (output, token));
                let _ = ready_send.send(result);
            }
        });
        let result = match hello_receive.recv_timeout(SETUP_TIMEOUT) {
            Ok(Ok(())) => {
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
                let status = ssh.finish();
                input.lock().unwrap().take();
                let error = if matches!(status.and_then(|status| status.code()), Some(126 | 127)) {
                    "SSH could not launch the worker".into()
                } else {
                    error
                };
                Err(ssh.with_diagnostics(error))
            }
        }
    }

    pub fn run(&mut self, request: &[u8]) -> Result<u8, Failure> {
        // Once the Run write is attempted, replay could execute the command twice.
        send(&self.input, RUN, request).map_err(unknown)?;
        loop {
            match protocol::receive(&mut self.output).map_err(unknown)? {
                (STDOUT, data) => forward(io::stdout().lock(), &data)?,
                (STDERR, data) => forward(io::stderr().lock(), &data)?,
                (COMPLETE, data) => {
                    let code = match data.as_slice() {
                        [0, code] => *code,
                        [1, signal @ 1..=127] => 128 + signal,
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

    pub fn release(self, result: Result<u8, Failure>) -> Result<u8, Failure> {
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
        let Ok(diagnostics) = self.diagnostics.recv_timeout(Duration::from_millis(100)) else {
            return error;
        };
        let diagnostics = String::from_utf8_lossy(&diagnostics);
        if diagnostics.trim().is_empty() {
            error
        } else {
            format!("{error} ({})", diagnostics.trim())
        }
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

fn negotiate(input: &Input, output: &mut ChildStdout, request: &[u8]) -> Result<OsString, String> {
    send(input, ACQUIRE, request).map_err(setup_error)?;
    match protocol::receive(output).map_err(setup_error)? {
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
