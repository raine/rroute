use crate::protocol::{self, ACQUIRE, COMPLETE, ERROR, HELLO, READY, RUN, STDERR, STDOUT};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Stdio;
use std::thread;

pub fn serve() -> io::Result<()> {
    io::stdout().write_all(HELLO)?;
    io::stdout().flush()?;
    if let Err(error) = session(io::stdin().lock()) {
        if matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
        ) {
            return Ok(());
        }
        let message = error.to_string();
        let message = &message[..message.floor_char_boundary(4096)];
        protocol::send(io::stdout().lock(), ERROR, message.as_bytes())?;
    }
    Ok(())
}

fn session(mut input: impl Read) -> io::Result<()> {
    let (tag, mirror) = protocol::receive(&mut input)?;
    if tag != ACQUIRE {
        return Err(protocol::invalid("expected mirror acquisition"));
    }
    let mirror = Path::new(OsStr::from_bytes(&mirror));
    if !mirror.is_absolute() {
        return Err(protocol::invalid("mirror path must be absolute"));
    }
    // The worker has a single session. Enter the directory before locking it so
    // the lease and the command cwd refer to the same inode.
    env::set_current_dir(mirror)
        .map_err(|error| io::Error::other(format!("cannot open mirror {mirror:?}: {error}")))?;
    let lease = File::open(".")?;
    lease
        .try_lock()
        .map_err(|error| io::Error::other(format!("cannot lease mirror {mirror:?}: {error}")))?;
    protocol::send(io::stdout().lock(), READY, &[])?;

    let (tag, data) = protocol::receive(&mut input)?;
    if tag != RUN {
        return Err(protocol::invalid("expected command request"));
    }
    let argv = protocol::decode_args(&data)?;
    let completion = run(&argv)?;
    protocol::send(io::stdout().lock(), COMPLETE, &completion)?;

    // The control stream stays open while the client holds the mirror lease.
    let _ = input.read_exact(&mut [0]);
    Ok(())
}

fn run(argv: &[OsString]) -> io::Result<[u8; 2]> {
    let mut child = crate::command(argv, "remote")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| io::Error::other(format!("cannot launch {:?}: {error}", argv[0])))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let status = thread::scope(|scope| {
        let out = scope.spawn(|| stream(stdout, STDOUT));
        let err = scope.spawn(|| stream(stderr, STDERR));
        let status = child.wait();
        out.join().unwrap()?;
        err.join().unwrap()?;
        status
    })?;
    Ok(match status.code() {
        Some(code) => [0, code as u8],
        None => [1, status.signal().unwrap() as u8],
    })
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
