//! Just enough HTTP to hand a JSON document to a collector.

use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpStream, ToSocketAddrs as _};
use std::time::Duration;

/// The port of OTLP over HTTP.
const PORT: u16 = 4318;
const CONNECT: Duration = Duration::from_secs(5);
const ANSWER: Duration = Duration::from_secs(10);

/// Where to send, and what goes along.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Collector {
    /// `host:port`, as in the request.
    authority: String,
    /// Before `/v1/traces`.
    base: String,
    headers: Vec<(String, String)>,
}

/// `%xx` as the byte it stands for.
fn decoded(text: &str) -> String {
    let mut out = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((&first, more)) = rest.split_first() {
        let digit = |d: u8| char::from(d).to_digit(16);
        if first == b'%'
            && let [high, low, after @ ..] = more
            && let (Some(high), Some(low)) = (digit(*high), digit(*low))
            && let Ok(byte) = u8::try_from(high * 16 + low)
        {
            out.push(byte);
            rest = after;
            continue;
        }
        out.push(first);
        rest = more;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The headers of `OTEL_EXPORTER_OTLP_HEADERS`: `name=value,name=value`.
fn headers(list: &str) -> Result<Vec<(String, String)>, String> {
    let each = list.split(',').filter(|h| !h.trim().is_empty());
    each.map(|header| {
        let (name, value) = header.split_once('=').unwrap_or((header, ""));
        let (name, value) = (name.trim(), decoded(value.trim()));
        let token = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
        if name.is_empty() || !name.chars().all(token) || value.contains(char::is_control) {
            return Err(format!("not a header: {name}"));
        }
        Ok((name.to_owned(), value))
    })
    .collect()
}

impl Collector {
    /// Reads `http://host[:port][/path]`, and the headers to send from `extra`.
    pub(super) fn new(url: &str, extra: &str) -> Result<Self, String> {
        let Some(rest) = url.strip_prefix("http://") else {
            return Err(if url.starts_with("https://") {
                "only plain http: send to a collector nearby, which can forward with TLS".to_owned()
            } else {
                format!("not a URL of a collector: {url}")
            });
        };
        let (host, path) = match rest.find('/') {
            Some(at) => rest.split_at(at),
            None => (rest, ""),
        };
        let port = host
            .rsplit_once(':')
            .filter(|(before, _)| !before.contains(':') || before.ends_with(']'));
        let authority = match port {
            Some((_, port)) if port.parse::<u16>().is_ok() => host.to_owned(),
            Some(_) => return Err(format!("not a port: {url}")),
            None => format!("{host}:{PORT}"),
        };
        if host.is_empty() || url.contains(|c: char| c.is_control() || c.is_whitespace()) {
            return Err(format!("not a URL of a collector: {url}"));
        }
        Ok(Self {
            authority,
            base: path.trim_end_matches('/').to_owned(),
            headers: headers(extra)?,
        })
    }

    fn request(&self, path: &str, body: &str) -> String {
        let mut head = format!(
            "POST {}{path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\nUser-Agent: purr\r\n",
            self.base,
            self.authority,
            body.len()
        );
        for (name, value) in &self.headers {
            let _ = write!(head, "{name}: {value}\r\n");
        }
        head.push_str("\r\n");
        head
    }

    fn connect(&self) -> Result<TcpStream, String> {
        let said = |e| format!("{}: {e}", self.authority);
        let mut refused = format!("{}: no such host", self.authority);
        for address in self.authority.to_socket_addrs().map_err(said)? {
            match TcpStream::connect_timeout(&address, CONNECT) {
                Ok(stream) => return Ok(stream),
                Err(e) => refused = said(e),
            }
        }
        Err(refused)
    }

    /// Sends a document to `path`, such as `/v1/traces`, and waits for it to be taken.
    pub(super) fn post(&self, path: &str, body: &str) -> Result<(), String> {
        let said = |e| format!("{}: {e}", self.authority);
        let mut stream = self.connect()?;
        stream.set_write_timeout(Some(ANSWER)).map_err(said)?;
        stream.set_read_timeout(Some(ANSWER)).map_err(said)?;
        let head = self.request(path, body);
        stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(body.as_bytes()))
            .map_err(said)?;
        // The first line says how it went.
        let mut status = String::new();
        BufReader::new(stream.take(4096))
            .read_line(&mut status)
            .map_err(said)?;
        let code = status
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse::<u16>().ok());
        match code {
            Some(200..300) => Ok(()),
            _ => Err(format!(
                "{} answered: {}",
                self.authority,
                crate::text::safe(status.trim())
            )),
        }
    }
}
