use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

pub fn command(root: &Path, directory: Option<&File>) -> io::Result<Command> {
    let mut command = Command::new("rsync");
    command.current_dir(root);
    if let Some(directory) = directory {
        let directory = directory.try_clone()?;
        unsafe {
            command.pre_exec(move || {
                if libc::fchdir(directory.as_raw_fd()) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    Ok(command)
}

pub fn require_v3(mut command: Command, side: &str) -> io::Result<()> {
    let output = command
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| io::Error::other(format!("{side} requires rsync 3: {error}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success()
        && let Some(line) = stdout.lines().next()
    {
        let mut fields = line.split_ascii_whitespace();
        if fields.next() == Some("rsync")
            && fields.next() == Some("version")
            && fields
                .next()
                .is_some_and(|version| version.starts_with("3."))
        {
            return Ok(());
        }
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stdout
        .lines()
        .chain(stderr.lines())
        .filter(|line| !line.trim().is_empty())
        .take(2)
        .collect::<Vec<_>>()
        .join("; ");
    Err(io::Error::other(format!(
        "{side} requires rsync 3 (rsync --version: {}; {})",
        output.status,
        if detail.is_empty() {
            "no version output"
        } else {
            &detail
        }
    )))
}
