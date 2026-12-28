//! The bytes of a connection, under deadlines.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// A connection, or standard input and output where they are no socket.
#[derive(Debug)]
pub(super) enum Stream {
    Unix(UnixStream),
    Tcp(TcpStream),
    Pipe(File, File),
}

impl Stream {
    fn limit(&self, reading: bool, left: Duration) -> io::Result<()> {
        let left = Some(left);
        match (self, reading) {
            (Self::Unix(s), true) => s.set_read_timeout(left),
            (Self::Unix(s), false) => s.set_write_timeout(left),
            (Self::Tcp(s), true) => s.set_read_timeout(left),
            (Self::Tcp(s), false) => s.set_write_timeout(left),
            (Self::Pipe(..), _) => Ok(()),
        }
    }
}

/// A stream with the instant by which what is done with it has to be over.
#[derive(Debug)]
pub(super) struct Timed<'s> {
    stream: &'s Stream,
    until: Instant,
}

impl<'s> Timed<'s> {
    pub(super) fn new(stream: &'s Stream, within: Duration) -> Self {
        let until = Instant::now() + within;
        Self { stream, until }
    }

    pub(super) fn within(&mut self, within: Duration) {
        self.until = Instant::now() + within;
    }

    /// Does `what` in the time that is left.
    fn limited(
        &self,
        reading: bool,
        mut what: impl FnMut() -> io::Result<usize>,
    ) -> io::Result<usize> {
        loop {
            let left = self.until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.stream.limit(reading, left)?;
            match what() {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                done => return done,
            }
        }
    }
}

impl Read for Timed<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let stream = self.stream;
        self.limited(true, || match stream {
            Stream::Unix(s) => (&mut &*s).read(buffer),
            Stream::Tcp(s) => (&mut &*s).read(buffer),
            Stream::Pipe(s, _) => (&mut &*s).read(buffer),
        })
    }
}

impl Write for Timed<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let stream = self.stream;
        self.limited(false, || match stream {
            Stream::Unix(s) => (&mut &*s).write(bytes),
            Stream::Tcp(s) => (&mut &*s).write(bytes),
            Stream::Pipe(_, s) => (&mut &*s).write(bytes),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
