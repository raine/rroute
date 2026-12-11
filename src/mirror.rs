use crate::{machine, protocol, setting};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

pub const OWNER: &str = ".rroute-owner";

pub struct Store {
    root: PathBuf,
    state: PathBuf,
}

pub struct Mirror {
    pub path: PathBuf,
    pub token: String,
    _lease: File,
}

pub struct Candidate {
    entry: PathBuf,
    record: Vec<u8>,
    generation: Vec<u8>,
}

impl Store {
    pub fn open(config: &machine::Config) -> io::Result<Self> {
        let root = setting("RROUTE_ROOT")
            .or_else(|| config.root.clone())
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
        let state = machine::state_path()?.canonicalize()?;
        // A state directory inside the checkout hierarchy could be removed by sync.
        if state.starts_with(&root) {
            return Err(protocol::invalid(
                "RROUTE_STATE must be outside RROUTE_ROOT",
            ));
        }
        for directory in ["mirrors", "sessions", "leases", "transfers"] {
            fs::create_dir_all(state.join(directory))?;
        }
        Ok(Self { root, state })
    }

    fn parents(&self, path: &Path, create: bool) -> io::Result<()> {
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|_| protocol::invalid("mirror is outside RROUTE_ROOT"))?;
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(protocol::invalid("invalid mirror path"));
        }
        let mut current = self.root.clone();
        for component in relative.parent().unwrap().components() {
            current.push(component);
            match fs::symlink_metadata(&current) {
                Ok(meta) if meta.is_dir() => {
                    if current.join(OWNER).symlink_metadata().is_ok() {
                        return Err(protocol::invalid("mirror is inside another mirror"));
                    }
                }
                Ok(_) => return Err(protocol::invalid("mirror parent is not a real directory")),
                Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&current)?
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub fn acquire(&self, path: &Path, repo: &OsStr) -> io::Result<Option<Mirror>> {
        let Some(_registry) = try_lock(lock_file(&self.state.join("registry.lock"))?)? else {
            return Ok(None);
        };
        let entry = self.entry(path);
        let Some(lease) = self.try_entry_lock(&entry, "leases")? else {
            return Ok(None);
        };
        let Some(_transfer) = self.try_entry_lock(&entry, "transfers")? else {
            return Ok(None);
        };
        self.parents(path, true)?;
        let record = protocol::encode_args(&[path.as_os_str().into(), repo.into()])?;
        let token = nonce()?;
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if entry.try_exists()?
                    && !protocol::decode_args(&fs::read(&entry)?)?
                        .first()
                        .is_some_and(|registered| registered == path.as_os_str())
                {
                    return Err(protocol::invalid("mirror registry ownership mismatch"));
                }
                let staging = path.with_file_name(format!(".rroute-claim-{token}"));
                fs::create_dir(&staging)?;
                let result = (|| {
                    fs::write(staging.join(OWNER), &record)?;
                    let pending = self.state.join(format!("claim-{token}"));
                    fs::write(&pending, &record)?;
                    fs::rename(pending, &entry)?;
                    install_mirror(&staging, path)
                })();
                if result.is_err() {
                    let _ = fs::remove_dir_all(staging);
                }
                result?;
            }
            Ok(meta) if meta.is_dir() => {
                if !matches_file(&entry, &record) || !matches_file(&path.join(OWNER), &record) {
                    return Err(protocol::invalid("refusing to use an unowned mirror"));
                }
            }
            Ok(_) => return Err(protocol::invalid("mirror is not a real directory")),
            Err(error) => return Err(error),
        }
        let token_path = self.generation(&entry);
        match fs::remove_file(&token_path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(token_path)?
            .write_all(token.as_bytes())?;
        Ok(Some(Mirror {
            path: path.into(),
            token,
            _lease: lease,
        }))
    }

    pub fn transfer(&self, path: &Path, token: &OsStr) -> io::Result<File> {
        // Validate the token while claims and lease checks are serialized.
        let registry = lock_file(&self.state.join("registry.lock"))?;
        registry.lock()?;
        self.parents(path, false)?;
        if !path.symlink_metadata()?.is_dir() {
            return Err(protocol::invalid("mirror is not a real directory"));
        }
        let entry = self.entry(path);
        let lease = self
            .try_entry_lock(&entry, "transfers")?
            .ok_or_else(|| protocol::invalid("mirror transfer already active"))?;
        let record = fs::read(&entry)?;
        let fields = protocol::decode_args(&record)?;
        if fields.len() != 2
            || fields[0] != path.as_os_str()
            || !matches_file(&path.join(OWNER), &record)
            || !matches_file(&self.generation(&entry), token.as_bytes())
            || self.try_entry_lock(&entry, "leases")?.is_some()
        {
            return Err(protocol::invalid("mirror transfer lease is invalid"));
        }
        Ok(lease)
    }

    pub fn candidates(&self, repo: &OsStr) -> io::Result<Vec<Candidate>> {
        let mut candidates = Vec::new();
        for entry in fs::read_dir(self.state.join("mirrors"))? {
            let entry = entry?.path();
            let (Ok(record), Ok(generation)) =
                (fs::read(&entry), fs::read(self.generation(&entry)))
            else {
                continue;
            };
            if generation.len() != 32 || !generation.iter().all(u8::is_ascii_hexdigit) {
                continue;
            }
            if protocol::decode_args(&record)
                .is_ok_and(|fields| matches!(fields.as_slice(), [_, from] if from == repo))
            {
                candidates.push(Candidate {
                    entry,
                    record,
                    generation,
                });
            }
        }
        Ok(candidates)
    }

    pub fn collect(
        &self,
        candidates: Vec<Candidate>,
        live: &[OsString],
        connected: impl Fn() -> bool,
        mut clean: impl FnMut(&Path) -> bool,
    ) -> io::Result<()> {
        for Candidate {
            entry,
            record,
            generation,
        } in candidates
        {
            if !connected() {
                break;
            }
            let Ok(fields) = protocol::decode_args(&record) else {
                continue;
            };
            let [path, _] = fields.as_slice() else {
                continue;
            };
            if live.contains(path) {
                continue;
            }
            let path = Path::new(path);
            let Some(registry) = try_lock(lock_file(&self.state.join("registry.lock"))?)? else {
                continue;
            };
            if self.entry(path) != entry
                || self.parents(path, false).is_err()
                || !path.symlink_metadata().is_ok_and(|meta| meta.is_dir())
                || !matches_file(&entry, &record)
                || !matches_file(&self.generation(&entry), &generation)
                || !matches_file(&path.join(OWNER), &record)
            {
                continue;
            }
            let Some(_lease) = self.try_entry_lock(&entry, "leases")? else {
                continue;
            };
            let Some(_transfer) = self.try_entry_lock(&entry, "transfers")? else {
                continue;
            };
            drop(registry);

            if clean(path) {
                // Serialize unlinking the directory and its registry entry with claims.
                let registry = lock_file(&self.state.join("registry.lock"))?;
                registry.lock()?;
                if matches_file(&entry, &record) && matches_file(&path.join(OWNER), &record) {
                    let quarantine = path.with_file_name(format!(
                        ".rroute-trash-{}",
                        String::from_utf8_lossy(&generation)
                    ));
                    fs::create_dir(&quarantine)?;
                    fs::rename(path, quarantine.join("mirror"))?;
                    fs::remove_file(self.generation(&entry))?;
                    fs::remove_file(&entry)?;
                    drop(registry);
                    if let Err(error) = fs::remove_dir_all(&quarantine) {
                        eprintln!("rroute: cannot remove {quarantine:?}: {error}");
                    }
                }
            }
        }
        Ok(())
    }

    pub fn slot(&self, count: u64) -> io::Result<Option<File>> {
        for number in 0..count {
            if let Some(slot) = try_lock(lock_file(&self.state.join(format!("slot-{number}")))?)? {
                return Ok(Some(slot));
            }
        }
        Ok(None)
    }

    fn entry(&self, path: &Path) -> PathBuf {
        let hash = path
            .as_os_str()
            .as_bytes()
            .iter()
            .fold(0xcbf29ce484222325u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
            });
        self.state.join("mirrors").join(format!("{hash:016x}"))
    }

    fn generation(&self, entry: &Path) -> PathBuf {
        self.state.join("sessions").join(entry.file_name().unwrap())
    }

    fn try_entry_lock(&self, entry: &Path, directory: &str) -> io::Result<Option<File>> {
        // Lock files stay in state across directory moves and garbage collection.
        try_lock(lock_file(
            &self.state.join(directory).join(entry.file_name().unwrap()),
        )?)
    }
}

fn nonce() -> io::Result<String> {
    let mut random = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn install_mirror(from: &Path, to: &Path) -> io::Result<()> {
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // Installation must reject even an empty directory created by another process.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn pull_path(path: &str) -> Option<&str> {
    let path = path.strip_suffix('/').unwrap_or(path);
    path.split('/')
        .all(|part| {
            !matches!(part, "" | "." | "..")
                && !part.starts_with('-')
                && !part.eq_ignore_ascii_case(".git")
                && !part.eq_ignore_ascii_case(OWNER)
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        })
        .then_some(path)
}

pub fn artifact_dir(root: &Path, relative: &str, create: bool) -> io::Result<File> {
    let mut directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)?;
    for (index, part) in relative.split('/').enumerate() {
        let name = CString::new(part).map_err(io::Error::other)?;
        let mut flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        // Build output within target can live in an external cache.
        if !(index == 0 && part == "target" && relative != "target") {
            flags |= libc::O_NOFOLLOW;
        }
        let parent = directory.as_raw_fd();
        let open = || {
            let fd = unsafe { libc::openat(parent, name.as_ptr(), flags) };
            if fd >= 0 {
                Ok(unsafe { File::from_raw_fd(fd) })
            } else {
                Err(io::Error::last_os_error())
            }
        };
        let mut result = open();
        if create
            && result
                .as_ref()
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            if unsafe { libc::mkdirat(parent, name.as_ptr(), 0o777) } == -1 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
            result = open();
        }
        directory = result.map_err(|error| {
            if matches!(error.kind(), io::ErrorKind::NotADirectory)
                || error.raw_os_error() == Some(libc::ELOOP)
            {
                protocol::invalid(&format!("{part} must be a real directory"))
            } else {
                error
            }
        })?;
    }
    Ok(directory)
}

fn regular_file(path: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(protocol::invalid("expected a regular ownership file"));
    }
    Ok(file)
}

fn matches_file(path: &Path, expected: &[u8]) -> bool {
    let mut actual = Vec::new();
    regular_file(path)
        .and_then(|file| {
            file.take((expected.len() + 1) as u64)
                .read_to_end(&mut actual)
        })
        .is_ok()
        && actual == expected
}

fn lock_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
}

fn try_lock(file: File) -> io::Result<Option<File>> {
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

pub fn git_path(mut output: Vec<u8>) -> io::Result<PathBuf> {
    if output.pop() != Some(b'\n') || output.is_empty() {
        return Err(protocol::invalid("invalid Git path"));
    }
    Ok(PathBuf::from(OsString::from_vec(output)))
}
