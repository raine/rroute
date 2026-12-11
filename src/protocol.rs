use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

pub const HELLO: &[u8] = b"RROUTE\0\x03";
const MAX_FRAME: usize = 1024 * 1024;
pub const ACQUIRE: u8 = 1;
pub const READY: u8 = 2;
pub const RUN: u8 = 3;
pub const STDOUT: u8 = 4;
pub const STDERR: u8 = 5;
pub const COMPLETE: u8 = 6;
pub const ERROR: u8 = 7;
pub const HEARTBEAT: u8 = 8;
pub const PRELAUNCH: u8 = 9;
pub const RELEASE: u8 = 10;
pub const INVENTORY: u8 = 11;
pub const CONTACT: u8 = 12;

pub const CHECKOUT_WAIT: u64 = 300;
pub const SLOT_WAIT: u64 = 20;
pub const MAX_WAIT: u64 = 3600;

pub fn send(mut output: impl Write, tag: u8, data: &[u8]) -> io::Result<()> {
    let mut header = [tag; 5];
    header[1..].copy_from_slice(&(frame_size(data.len())? as u32).to_be_bytes());
    output.write_all(&header)?;
    output.write_all(data)?;
    output.flush()
}

pub fn receive(mut input: impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut header = [0; 5];
    input.read_exact(&mut header)?;
    let len = frame_size(u32::from_be_bytes(header[1..].try_into().unwrap()) as usize)?;
    let mut data = vec![0; len];
    input.read_exact(&mut data)?;
    Ok((header[0], data))
}

fn frame_size(size: usize) -> io::Result<usize> {
    if size > MAX_FRAME {
        return Err(invalid("frame exceeds size limit"));
    }
    Ok(size)
}

pub fn encode_args(argv: &[OsString]) -> io::Result<Vec<u8>> {
    let size = frame_size(argv.iter().map(|arg| arg.len() + 1).sum())?;
    let mut data = Vec::with_capacity(size);
    for arg in argv {
        data.extend_from_slice(arg.as_bytes());
        data.push(0);
    }
    Ok(data)
}

pub fn decode_args(data: &[u8]) -> io::Result<Vec<OsString>> {
    // Every Unix argument ends with NUL, including an empty final argument.
    if data.first().is_none_or(|&byte| byte == 0) || data.last() != Some(&0) {
        return Err(invalid("invalid command arguments"));
    }
    Ok(data[..data.len() - 1]
        .split(|&byte| byte == 0)
        .map(|arg| OsString::from_vec(arg.to_vec()))
        .collect())
}

pub fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
