use crate::protocol::{self, ACQUIRE, COMPLETE, ERROR, HELLO, READY, RUN, STDERR, STDOUT};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

pub struct Session {
    ssh: Ssh,
    input: ChildStdin,
    output: ChildStdout,
}

struct Ssh {
    ssh: Child,
    diagnostics: mpsc::Receiver<Vec<u8>>,
}

impl Session {
    pub fn acquire(host: &OsStr, mirror: &OsStr) -> Result<Self, String> {
        let worker = crate::setting("RROUTE_WORKER").unwrap_or_else(|| "rroute".into());
        let mut ssh = Command::new("ssh")
            .args([
                "-T",
                "-e",
                "none",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "StdinNull=no",
                "-o",
                "SessionType=default",
                "-o",
                "ForkAfterAuthentication=no",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "--",
            ])
            .arg(host)
            .arg(worker_command(&worker))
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
        let mut input = ssh.stdin.take().unwrap();
        let mut output = ssh.stdout.take().unwrap();
        let mut ssh = Ssh { ssh, diagnostics };
        let mirror = mirror.to_os_string();
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            let result = negotiate(&mut input, &mut output, &mirror).map(|()| (input, output));
            let _ = send.send(result);
        });
        let result = receive.recv_timeout(SETUP_TIMEOUT);
        if result.is_err() {
            let _ = ssh.ssh.kill();
        }
        match result {
            Ok(Ok((input, output))) => Ok(Self { ssh, input, output }),
            Ok(Err(error)) => {
                let status = ssh.finish();
                let error = if matches!(status.and_then(|status| status.code()), Some(126 | 127)) {
                    "SSH could not launch the worker".into()
                } else {
                    error
                };
                Err(ssh.with_diagnostics(error))
            }
            Err(_) => {
                ssh.finish();
                Err(ssh.with_diagnostics("SSH worker setup timed out".into()))
            }
        }
    }

    pub fn run(&mut self, request: &[u8]) -> Result<u8, String> {
        // Once the Run write is attempted, replay could execute the command twice.
        protocol::send(&mut self.input, RUN, request).map_err(unknown)?;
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
                (ERROR, data) => return Err(worker_error(&data)),
                _ => return Err(unknown("unexpected worker response")),
            }
        }
    }

    pub fn release(self, result: Result<u8, String>) -> Result<u8, String> {
        let Self { mut ssh, input, .. } = self;
        // Closing the control stream releases the mirror lease.
        drop(input);
        ssh.finish();
        result.map_err(|error| ssh.with_diagnostics(error))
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

fn negotiate(
    input: &mut ChildStdin,
    output: &mut ChildStdout,
    mirror: &OsStr,
) -> Result<(), String> {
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
    protocol::send(input, ACQUIRE, mirror.as_bytes()).map_err(setup_error)?;
    match protocol::receive(output).map_err(setup_error)? {
        (READY, data) if data.is_empty() => Ok(()),
        (ERROR, data) => Err(worker_error(&data)),
        _ => Err("unexpected worker response while acquiring mirror".into()),
    }
}

fn worker_command(worker: &OsStr) -> OsString {
    let mut command = b"exec '".to_vec();
    for &byte in worker.as_bytes() {
        if byte == b'\'' {
            command.extend_from_slice(b"'\\''");
        } else {
            command.push(byte);
        }
    }
    command.extend_from_slice(b"' _worker");
    OsString::from_vec(command)
}

fn setup_error(error: io::Error) -> String {
    format!("SSH transport failed during mirror setup: {error}")
}

fn unknown(error: impl std::fmt::Display) -> String {
    format!("remote outcome unknown after dispatch: {error}")
}

fn worker_error(data: &[u8]) -> String {
    format!("worker failed: {}", String::from_utf8_lossy(data))
}

fn forward(mut stream: impl Write, data: &[u8]) -> Result<(), String> {
    match stream.write_all(data).and_then(|()| stream.flush()) {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result.map_err(|error| format!("cannot write remote output: {error}")),
    }
}
