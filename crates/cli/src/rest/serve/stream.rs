//! The bytes of a connection, under deadlines.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_net::tls13::{Tls13ServerConfig, Tls13Stream};

/// A connection, or standard input and output where they are no socket.
#[derive(Debug)]
pub(super) enum Stream {
    Unix(UnixStream),
    Tcp(TcpStream),
    PendingTls(TcpStream, Arc<Tls13ServerConfig>),
    Tls(Box<Tls13Stream<TcpStream>>),
    Pipe(File, File),
}

impl Stream {
    pub(super) const fn is_pending_tls(&self) -> bool {
        matches!(self, Self::PendingTls(..))
    }

    /// Complete the RFC 8446 TLS 1.3 handshake on the connection thread under `timeout`.
    pub(super) fn finish_tls(self, timeout: Duration) -> io::Result<Self> {
        match self {
            Self::PendingTls(tcp, config) => {
                tcp.set_read_timeout(Some(timeout))?;
                tcp.set_write_timeout(Some(timeout))?;
                let tls = Tls13Stream::accept(tcp, &config)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                Ok(Self::Tls(Box::new(tls)))
            }
            other => Ok(other),
        }
    }

    /// Send `close_notify` when closing a TLS 1.3 connection.
    pub(super) fn shutdown_tls(&mut self) {
        if let Self::Tls(tls) = self
            && let Err(err) = tls.shutdown()
            && !matches!(
                err.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::NotConnected
            )
        {
            crate::complain!("slurmrestd", "TLS shutdown failed: {err}");
        }
    }

    fn limit(&self, reading: bool, left: Duration) -> io::Result<()> {
        let left = Some(left);
        match (self, reading) {
            (Self::Unix(s), true) => s.set_read_timeout(left),
            (Self::Unix(s), false) => s.set_write_timeout(left),
            (Self::Tcp(s) | Self::PendingTls(s, _), true) => s.set_read_timeout(left),
            (Self::Tcp(s) | Self::PendingTls(s, _), false) => s.set_write_timeout(left),
            (Self::Tls(s), true) => s.get_ref().set_read_timeout(left),
            (Self::Tls(s), false) => s.get_ref().set_write_timeout(left),
            (Self::Pipe(..), _) => Ok(()),
        }
    }
}

/// A stream with the instant by which what is done with it has to be over.
#[derive(Debug)]
pub(super) struct Timed<'s> {
    stream: &'s mut Stream,
    until: Instant,
}

impl<'s> Timed<'s> {
    pub(super) fn new(stream: &'s mut Stream, within: Duration) -> Self {
        let until = Instant::now() + within;
        Self { stream, until }
    }

    pub(super) fn within(&mut self, within: Duration) {
        self.until = Instant::now() + within;
    }

    fn remaining(&self) -> io::Result<Duration> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(left)
    }
}

impl Read for Timed<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            let left = self.remaining()?;
            self.stream.limit(true, left)?;
            let done = match &mut *self.stream {
                Stream::Unix(s) => s.read(buffer),
                Stream::Tcp(s) => s.read(buffer),
                Stream::Tls(s) => s.read(buffer),
                Stream::PendingTls(..) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "TLS handshake has not completed",
                    ));
                }
                Stream::Pipe(s, _) => s.read(buffer),
            };
            match done {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                done => return done,
            }
        }
    }
}

impl Write for Timed<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            let left = self.remaining()?;
            self.stream.limit(false, left)?;
            let done = match &mut *self.stream {
                Stream::Unix(s) => s.write(bytes),
                Stream::Tcp(s) => s.write(bytes),
                Stream::Tls(s) => s.write(bytes),
                Stream::PendingTls(..) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "TLS handshake has not completed",
                    ));
                }
                Stream::Pipe(_, s) => s.write(bytes),
            };
            match done {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                done => return done,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut *self.stream {
            Stream::Tls(s) => s.flush(),
            Stream::Unix(_) | Stream::Tcp(_) | Stream::PendingTls(..) | Stream::Pipe(..) => Ok(()),
        }
    }
}
