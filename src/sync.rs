use crate::{mirror, protocol, remote, rsync};
use std::collections::BTreeSet;
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Checkout {
    pub root: PathBuf,
    pub cwd: OsString,
    repo: PathBuf,
}

impl Checkout {
    pub fn discover() -> io::Result<Self> {
        let cwd = env::current_dir()?.canonicalize()?;
        let root =
            mirror::git_path(git(&cwd, &["rev-parse", "--show-toplevel"])?)?.canonicalize()?;
        let repo = mirror::git_path(git(
            &root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?)?
        .canonicalize()?;
        let relative = cwd.strip_prefix(&root).map_err(io::Error::other)?;
        let cwd = if relative.as_os_str().is_empty() {
            ".".into()
        } else {
            relative.as_os_str().into()
        };
        Ok(Self { root, cwd, repo })
    }

    pub fn acquire_request(&self, wake: bool) -> io::Result<Vec<u8>> {
        let mut fields = vec![self.root.as_os_str().into(), self.repo.as_os_str().into()];
        if wake {
            fields.push("wake".into());
        }
        protocol::encode_args(&fields)
    }

    pub fn inventory(&self) -> Vec<u8> {
        if let Ok(inventory) = git(&self.root, &["worktree", "list", "--porcelain", "-z"]) {
            let live = inventory
                .split(|&byte| byte == 0)
                .filter_map(|field| field.strip_prefix(b"worktree "))
                .map(|path| {
                    let path = PathBuf::from(OsString::from_vec(path.to_vec()));
                    path.canonicalize().unwrap_or(path).into_os_string()
                })
                .collect::<Vec<_>>();
            if inventory.ends_with(b"\0\0") && live.iter().any(|path| path == self.root.as_os_str())
            {
                return protocol::encode_args(&live).unwrap_or_default();
            }
        }
        Vec::new()
    }

    pub fn check_upload_rsync(&self) -> io::Result<()> {
        rsync::require_supported(rsync::command(&self.root, None)?, "client")
    }

    pub fn upload(&self, host: &OsStr, token: &OsStr, excludes: &[OsString]) -> io::Result<()> {
        self.check_upload_rsync()?;
        let excludes: Vec<_> = [OsStr::new(mirror::OWNER), OsStr::new("target")]
            .into_iter()
            .chain(excludes.iter().map(OsString::as_os_str))
            .map(|path| {
                let bytes = path.as_bytes();
                Path::new(OsStr::from_bytes(bytes.strip_prefix(b"/").unwrap_or(bytes)))
            })
            .collect();
        let is_excluded = |path: &Path| excludes.iter().any(|prefix| path.starts_with(prefix));
        let paths = git(
            &self.root,
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ],
        )?;
        let mut files = BTreeSet::new();
        let mut directories = BTreeSet::new();
        if self.cwd != "." {
            let cwd = Path::new(&self.cwd);
            if !git_ignored(&self.root, cwd)? {
                directories.extend(cwd.ancestors().filter(|path| !path.as_os_str().is_empty()));
            }
        }
        for path in paths
            .split(|&byte| byte == 0)
            .filter(|path| !path.is_empty())
        {
            let relative = Path::new(OsStr::from_bytes(path));
            if !is_excluded(relative) {
                let full = self.root.join(relative);
                match full.symlink_metadata() {
                    Ok(meta) if meta.is_file() || meta.is_symlink() => {}
                    Ok(meta) => {
                        if meta.is_dir() && full.join(".git").symlink_metadata().is_ok() {
                            return Err(protocol::invalid(
                                "syncing nested Git checkouts is unsupported",
                            ));
                        }
                        continue;
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error),
                }
                files.insert(relative);
            }
            // The hide rules omit excluded paths while leaving their visible parents.
            directories.extend(
                relative
                    .ancestors()
                    .skip(1)
                    .filter(|parent| !parent.as_os_str().is_empty()),
            );
        }

        let mut rsync = rsync::command(&self.root, None)?;
        self.configure_rsync(&mut rsync, token, "upload");
        rsync.args(["--checksum", "--delete", "--delete-excluded", "--from0"]);
        rsync.arg("--filter=H .git");
        for path in excludes {
            let path = literal(path.as_os_str().as_bytes());
            for prefix in [b"--filter=P /", b"--filter=H /"] {
                let mut rule = prefix.to_vec();
                rule.extend(&path);
                rsync.arg(OsString::from_vec(rule));
            }
        }
        let mut filters = Vec::new();
        for dir in directories {
            include(&mut filters, dir, true);
        }
        for file in files {
            include(&mut filters, file, false);
        }
        filters.extend_from_slice(b"- *\0");
        let mut child = rsync
            .arg("--filter=merge -")
            .arg("--")
            .arg("./")
            .arg(destination(host, b"."))
            .stdin(Stdio::piped())
            .spawn()?;
        let written = child.stdin.take().unwrap().write_all(&filters);
        let status = child.wait()?;
        transfer_status(status)?;
        written
    }

    pub fn pull(&self, host: &OsStr, token: &OsStr, path: &str) -> io::Result<()> {
        let directory = mirror::artifact_dir(&self.root, path, true)?;
        rsync::require_supported(rsync::command(&self.root, Some(&directory))?, "client")?;
        let mut rsync = rsync::command(&self.root, Some(&directory))?;
        self.configure_rsync(&mut rsync, token, "pull");
        transfer_status(
            rsync
                .args([
                    "--checksum",
                    "--safe-links",
                    "--ignore-missing-args",
                    "--exclude=.[gG][iI][tT]",
                    "--",
                ])
                .arg(destination(host, format!("{path}/").as_bytes()))
                .arg("./")
                .stdin(Stdio::null())
                .status()?,
        )
    }

    fn configure_rsync(&self, command: &mut Command, token: &OsStr, direction: &str) {
        let worker = remote::worker();
        let remote_command = remote::shell_command([
            &*worker,
            OsStr::new("_transfer"),
            self.root.as_os_str(),
            token,
            OsStr::new(direction),
        ]);
        command
            .args([
                "-a",
                "--timeout=30",
                "-e",
                remote::RSYNC_SSH,
                "--rsync-path",
            ])
            .arg(remote_command)
            .env_remove("RSYNC_PROTECT_ARGS")
            .env_remove("RSYNC_OLD_ARGS");
    }
}

fn git(cwd: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    let output = Command::new("git").args(args).current_dir(cwd).output()?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(io::Error::other(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

fn git_ignored(root: &Path, path: &Path) -> io::Result<bool> {
    let status = Command::new("git")
        .args(["check-ignore", "-q", "--"])
        .arg(path)
        .current_dir(root)
        .status()?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(io::Error::other(format!(
            "git check-ignore failed: {status}"
        ))),
    }
}

fn include(filters: &mut Vec<u8>, path: &Path, directory: bool) {
    filters.extend_from_slice(b"+ /");
    filters.extend(literal(path.as_os_str().as_bytes()));
    if directory {
        filters.push(b'/');
    }
    filters.push(0);
}

fn literal(path: &[u8]) -> Vec<u8> {
    let mut result = Vec::new();
    let wildcard = |byte| matches!(byte, b'*' | b'?' | b'[');
    let needs_escape = path.iter().copied().any(wildcard);
    for &byte in path {
        if wildcard(byte) || (byte == b'\\' && needs_escape) {
            result.push(b'\\');
        }
        result.push(byte);
    }
    result
}

fn destination(host: &OsStr, path: &[u8]) -> OsString {
    let host = host.as_bytes();
    let (user, address) = host.split_at(
        host.iter()
            .rposition(|&byte| byte == b'@')
            .map_or(0, |i| i + 1),
    );
    let mut bytes = user.to_vec();
    if address.contains(&b':') {
        bytes.extend_from_slice(b"[");
        bytes.extend_from_slice(address);
        bytes.extend_from_slice(b"]");
    } else {
        bytes.extend_from_slice(address);
    }
    bytes.push(b':');
    bytes.extend_from_slice(path);
    OsString::from_vec(bytes)
}

fn transfer_status(status: std::process::ExitStatus) -> io::Result<()> {
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("rsync failed: {status}")))
    }
}
