//! What the client and the daemon say to each other. Each request has a folder with the request and
//! a named pipe for each direction, which sandboxes permit, unlike sockets.

use crate::js::{get_str, str_list, Obj};
use serde_json::{json, Value};
use std::ffi::CString;
use std::fs::File;
use std::io::{Error, ErrorKind, Read, Result, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};

/// The kinds of frames from the daemon.
pub mod reply {
    pub const STDOUT: u8 = 1;
    pub const STDERR: u8 = 2;
    /// `{"code": 0, "cwd": "/x"}`
    pub const FINISHED: u8 = 3;
    /// Text that is from dcforge and not from the command.
    pub const MESSAGE: u8 = 4;
}

/// The kinds of frames from the client.
pub mod input {
    pub const DATA: u8 = 1;
    pub const END: u8 = 2;
    /// The number of a signal.
    pub const SIGNAL: u8 = 3;
    /// The rows and columns of the terminal, as two 16-bit numbers.
    pub const SIZE: u8 = 4;
    /// The client has the output, so the command can start.
    pub const GO: u8 = 5;
}

const MAX_FRAME: usize = 1 << 24;

pub fn write_frame(stream: &mut impl Write, kind: u8, data: &[u8]) -> Result<()> {
    let length = u32::try_from(data.len()).map_err(|_| Error::from(ErrorKind::InvalidInput))?;
    let mut frame = Vec::with_capacity(5 + data.len());
    frame.push(kind);
    frame.extend(length.to_be_bytes());
    frame.extend(data);
    stream.write_all(&frame)
}

/// `None` at the end of the stream.
pub fn read_frame(stream: &mut impl Read) -> Result<Option<(u8, Vec<u8>)>> {
    let mut kind = [0];
    loop {
        match stream.read(&mut kind) {
            Ok(0) => return Ok(None),
            Ok(_) => break,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; length];
    stream.read_exact(&mut data)?;
    Ok(Some((kind[0], data)))
}

#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    /// The version of the client.
    pub version: String,
    pub cwd: String,
    pub command: String,
    pub tty: bool,
    /// From the bridge of an agent: a command with something for the host does not run.
    pub agent: bool,
}

impl Request {
    pub fn to_json(&self) -> String {
        json!({"version": self.version, "cwd": self.cwd, "command": self.command, "tty": self.tty, "agent": self.agent})
            .to_string()
    }

    pub fn parse(text: &str) -> Option<Self> {
        let value: Obj = serde_json::from_str(text).ok()?;
        let get = |name: &str| get_str(&value, name).map(str::to_owned);
        Some(Request {
            version: get("version")?,
            cwd: get("cwd")?,
            command: get("command")?,
            tty: value.get("tty").and_then(Value::as_bool)?,
            agent: value.get("agent").and_then(Value::as_bool)?,
        })
    }
}

/// How a command ended.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Finished {
    pub code: u8,
    /// Its folder at the end, if that is known.
    pub cwd: Option<String>,
    /// If the command did not run because of these: what runs on the host.
    pub host: Option<Vec<String>>,
}

impl Finished {
    pub fn to_json(&self) -> String {
        json!({"code": self.code, "cwd": self.cwd, "host": self.host}).to_string()
    }

    pub fn parse(data: &[u8]) -> Option<Self> {
        let value: Value = serde_json::from_slice(data).ok()?;
        Some(Finished {
            code: u8::try_from(value["code"].as_u64()?).ok()?,
            cwd: value["cwd"].as_str().map(str::to_owned),
            host: value["host"]
                .is_array()
                .then(|| str_list(value.get("host"))),
        })
    }
}

#[derive(Debug, PartialEq)]
pub enum Piece {
    Output(Vec<u8>),
    /// What our script prints between the output of the command: the kind and a text.
    Mark(u8, String),
}

/// Finds the marks in the output, which are `\0<mark><kind><text>\0`.
pub struct Marks {
    mark: Vec<u8>,
    pending: Vec<u8>,
}

impl Marks {
    pub fn new(mark: &str) -> Self {
        Marks {
            mark: [b"\0", mark.as_bytes()].concat(),
            pending: Vec::new(),
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Vec<Piece> {
        self.pending.extend_from_slice(chunk);
        let mut pieces = Vec::new();
        let length = self.mark.len();
        loop {
            let found = self.pending.windows(length).position(|w| w == self.mark);
            let start = found.unwrap_or_else(|| {
                // The end can be the start of a mark.
                let longest = self.pending.len().min(length - 1);
                let is_start = |n: &usize| self.pending.ends_with(&self.mark[..*n]);
                let kept = (1..=longest).rev().find(is_start).unwrap_or(0);
                self.pending.len() - kept
            });
            if start > 0 {
                pieces.push(Piece::Output(self.pending.drain(..start).collect()));
            }
            if found.is_none() {
                return pieces;
            }
            let text = self.pending.get(length + 1..).unwrap_or_default();
            let Some(end) = text.iter().position(|b| *b == 0) else {
                return pieces;
            };
            let kind = self.pending[length];
            let text = String::from_utf8_lossy(&text[..end]).into_owned();
            pieces.push(Piece::Mark(kind, text));
            self.pending.drain(..=length + 1 + end);
        }
    }

    /// What is left at the end of the output.
    pub fn rest(self) -> Vec<u8> {
        self.pending
    }
}

pub fn make_pipe(path: &str) -> Result<()> {
    let path = CString::new(path)?;
    // SAFETY: The path is a valid string.
    match unsafe { libc::mkfifo(path.as_ptr(), 0o600) } {
        0 => Ok(()),
        _ => Err(Error::last_os_error()),
    }
}

/// Opens a named pipe that is ours. Others than pipes are refused, as sandboxes can write to the
/// folder: with a link they could make us change any file.
///
/// Does not wait for the other side. For writing it is an error if nobody reads.
pub fn open_pipe(path: &str, read: bool, write: bool) -> Result<File> {
    let mut options = std::fs::OpenOptions::new();
    let options = options.read(read).write(write);
    let file = options
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let info = file.metadata()?;
    // SAFETY: Always succeeds.
    let user = unsafe { libc::geteuid() };
    if !info.file_type().is_fifo() || info.uid() != user {
        return Err(Error::new(ErrorKind::InvalidInput, "not our named pipe"));
    }
    Ok(file)
}

/// Lets reads and writes wait.
pub fn set_blocking(file: &File) -> Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: The file is open.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) < 0 {
            return Err(Error::last_os_error());
        }
    }
    Ok(())
}

/// Whether nobody can write to a pipe anymore, also if there is still something to read.
pub fn is_closed(file: &File, wait_ms: i32) -> bool {
    let mut poll = libc::pollfd {
        fd: file.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    // SAFETY: One valid entry.
    let count = unsafe { libc::poll(&mut poll, 1, wait_ms) };
    count > 0 && poll.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

/// Quotes a word for the shell.
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let large: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        let mut stream = Vec::new();
        for (kind, data) in [(1, &b"text\0\n"[..]), (2, b""), (3, &large)] {
            write_frame(&mut stream, kind, data).unwrap();
        }
        let mut stream = &stream[..];
        assert_eq!(
            read_frame(&mut stream).unwrap(),
            Some((1, b"text\0\n".to_vec()))
        );
        assert_eq!(read_frame(&mut stream).unwrap(), Some((2, Vec::new())));
        assert_eq!(read_frame(&mut stream).unwrap(), Some((3, large)));
        assert_eq!(read_frame(&mut stream).unwrap(), None);
        assert!(read_frame(&mut &b"\x01\0\0\0\x05ab"[..]).is_err());
        assert!(read_frame(&mut &b"\x01\xff\xff\xff\xff"[..]).is_err());
    }

    #[test]
    fn request_round_trip() {
        let request = Request {
            version: "1".into(),
            cwd: "/a b".into(),
            command: "echo 'x\ny'".into(),
            tty: true,
            agent: true,
        };
        assert_eq!(Request::parse(&request.to_json()), Some(request));
        assert_eq!(Request::parse("{}"), None);
        assert_eq!(Request::parse("x"), None);
    }

    #[test]
    fn marker_split_over_chunks() {
        let mark = "0123";
        let text = b"a\0b\x000123>42\0out\0\x00012\x000123:7:/w\0rest";
        let expected = |pieces: Vec<Piece>| {
            let mut output = Vec::new();
            let mut marks = Vec::new();
            for piece in pieces {
                match piece {
                    Piece::Output(data) => output.extend(data),
                    Piece::Mark(kind, text) => marks.push((output.len(), kind, text)),
                }
            }
            assert_eq!(output, b"a\0bout\0\x00012rest");
            assert_eq!(marks, [(3, b'>', "42".into()), (11, b':', "7:/w".into())]);
        };
        for first in 0..text.len() {
            for second in first..text.len() {
                let mut marks = Marks::new(mark);
                let mut pieces = Vec::new();
                for part in [&text[..first], &text[first..second], &text[second..]] {
                    pieces.extend(marks.push(part));
                }
                pieces.push(Piece::Output(marks.rest()));
                expected(pieces);
            }
        }
        // Nothing is held back without need.
        let mut marks = Marks::new(mark);
        assert_eq!(
            marks.push(b"prompt> "),
            [Piece::Output(b"prompt> ".to_vec())]
        );
        assert_eq!(marks.push(b"x\0"), [Piece::Output(b"x".to_vec())]);
        assert_eq!(marks.rest(), b"\0");
    }
}
