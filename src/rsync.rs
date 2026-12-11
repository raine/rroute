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

pub fn require_supported(mut command: Command, side: &str) -> io::Result<()> {
    let requirement = format!("{side} requires rsync 3.1 or later in the 3.x series");
    let output = command
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| io::Error::other(format!("{requirement}: {error}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success()
        && let Some(line) = stdout.lines().next()
    {
        let mut fields = line.split_ascii_whitespace();
        if fields.next() == Some("rsync")
            && fields.next() == Some("version")
            && fields.next().is_some_and(supported_version)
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
        "{requirement} (rsync --version: {}; {})",
        output.status,
        if detail.is_empty() {
            "no version output"
        } else {
            &detail
        }
    )))
}

fn supported_version(version: &str) -> bool {
    // Both endpoints need --ignore-missing-args for artifact pulls.
    let mut parts = version.split('.');
    parts.next() == Some("3")
        && parts
            .next()
            .and_then(|minor| minor.parse::<u32>().ok())
            .is_some_and(|minor| minor >= 1)
}

#[cfg(test)]
mod tests {
    use super::supported_version;

    #[test]
    fn requires_rsync_3_with_missing_args_support() {
        assert!(!supported_version("3.0.9"));
        assert!(supported_version("3.1.0"));
        assert!(supported_version("3.4.1"));
    }
}
