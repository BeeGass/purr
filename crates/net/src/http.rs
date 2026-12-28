// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=distinct HTTP parsing routines check emptiness on unrelated slices (headers, length, target segments)
//! Just enough of HTTP/1.1 for the REST interface: requests read within bounds, and answers.
//! A proxy is expected in front of it, so it is strict wherever two readers could disagree
//! about where one request ends and the next begins (RFC 9112).
//!
//! How long anything may take is up to whoever reads: the reader gives up with an error of
//! its own.

use std::io::{self, BufRead, Read, Write};

/// Most header fields of one request.
const FIELDS: usize = 100;

/// The longest line of a chunk's size, with its extensions.
const CHUNK_LINE: u64 = 1024;

/// What a request says before its body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    /// `GET`, `POST` and so on.
    pub method: String,
    /// The path and the query as they were written.
    pub target: String,
    /// HTTP/1.1 rather than 1.0.
    pub current: bool,
    /// The header fields, with their names in lower case.
    pub fields: Vec<(String, String)>,
}

/// How the body of a request ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    /// After this many bytes; zero without a body.
    Length(u64),
    /// With the chunk of no bytes.
    Chunked,
}

/// Why no request could be read.
#[derive(Debug)]
pub enum Error {
    /// The connection ended where a request would have begun.
    Closed,
    /// Not a request: 400.
    Bad(&'static str),
    /// Longer than it may be: 431 for the head, 413 for the body.
    TooLarge {
        /// The head was too long, not the body.
        head: bool,
    },
    /// A version or a coding that is not spoken: 505 or 501.
    Unsupported {
        /// The status to answer with.
        status: u16,
        /// What is not spoken.
        why: &'static str,
    },
    /// Reading failed, or took too long.
    Io(io::Error),
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl Head {
    /// The value of the first field with this name, which is given in lower case.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&str> {
        let found = self.fields.iter().find(|f| f.0 == name);
        found.map(|f| f.1.as_str())
    }

    /// Whether the connection stays open for another request.
    #[must_use]
    pub fn keep_alive(&self) -> bool {
        let said = |word| {
            let values = self.fields.iter().filter(|f| f.0 == "connection");
            let mut words = values.flat_map(|f| f.1.split(','));
            words.any(|w| w.trim().eq_ignore_ascii_case(word))
        };
        if self.current {
            !said("close")
        } else {
            said("keep-alive")
        }
    }

    /// Whether the client waits to be told to send the body.
    #[must_use]
    pub fn expects_continue(&self) -> bool {
        let expects = self.field("expect");
        self.current && expects.is_some_and(|e| e.eq_ignore_ascii_case("100-continue"))
    }

    /// How the body ends.
    ///
    /// # Errors
    /// If the fields that say so contradict each other or are not understood.
    pub fn framing(&self) -> Result<Framing, Error> {
        let mut lengths = self.fields.iter().filter(|f| f.0 == "content-length");
        let mut codings = self.fields.iter().filter(|f| f.0 == "transfer-encoding");
        let (length, coding) = (lengths.next(), codings.next());
        if lengths.next().is_some() || codings.next().is_some() {
            return Err(Error::Bad("the length of the body is given twice"));
        }
        match (length, coding) {
            (None, None) => Ok(Framing::Length(0)),
            (Some(_), Some(_)) => Err(Error::Bad("a body has one length or is chunked")),
            (Some((_, text)), None) => {
                let digits = !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
                // Too long for 64 bits is too long for anything.
                let length = digits.then(|| text.parse().unwrap_or(u64::MAX));
                let length = length.ok_or(Error::Bad("the content length is not a number"))?;
                Ok(Framing::Length(length))
            }
            (None, Some((_, coding))) => {
                if !self.current {
                    Err(Error::Bad("HTTP/1.0 has no chunks"))
                } else if coding.eq_ignore_ascii_case("chunked") {
                    Ok(Framing::Chunked)
                } else {
                    Err(Error::Unsupported {
                        status: 501,
                        why: "only the transfer coding chunked is understood",
                    })
                }
            }
        }
    }
}

/// Reads one line that ends with `\r\n`, which is taken off, within what is left of `most`.
/// The line is empty at the end of the stream only if `None` is returned.
fn line(r: &mut impl BufRead, most: &mut u64) -> Result<Option<Vec<u8>>, Error> {
    let mut line = Vec::new();
    let read = (&mut *r).take(*most).read_until(b'\n', &mut line)?;
    *most -= read as u64;
    if read == 0 && *most > 0 {
        return Ok(None);
    }
    if line.pop() != Some(b'\n') {
        return Err(if *most == 0 {
            Error::TooLarge { head: true }
        } else {
            Error::Bad("the request is cut off")
        });
    }
    if line.pop() != Some(b'\r') {
        return Err(Error::Bad("a line ends without a carriage return"));
    }
    Ok(Some(line))
}

/// Characters of a method or a field name (RFC 9110 section 5.6.2).
fn is_token(text: &[u8]) -> bool {
    let allowed = |b: &u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b);
    !text.is_empty() && text.iter().all(allowed)
}

fn request_line(line: &[u8]) -> Result<Head, Error> {
    let bad = Error::Bad("not a request line");
    let text = std::str::from_utf8(line).map_err(|_| Error::Bad("not a request line"))?;
    let mut words = text.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return Err(bad);
    };
    let visible = |b: u8| (0x21..0x7f).contains(&b);
    if !is_token(method.as_bytes()) || target.is_empty() || !target.bytes().all(visible) {
        return Err(bad);
    }
    let current = match version {
        "HTTP/1.1" => true,
        "HTTP/1.0" => false,
        v if v.starts_with("HTTP/") => {
            return Err(Error::Unsupported {
                status: 505,
                why: "only HTTP/1.0 and 1.1 are spoken",
            });
        }
        _ => return Err(bad),
    };
    Ok(Head {
        method: method.to_owned(),
        target: target.to_owned(),
        current,
        fields: Vec::new(),
    })
}

fn field(line: &[u8]) -> Result<(String, String), Error> {
    // A line that goes on the one before is read in different ways by different readers.
    if line.first().is_some_and(|&b| b == b' ' || b == b'\t') {
        return Err(Error::Bad("a header field is folded"));
    }
    let colon = line.iter().position(|&b| b == b':');
    let colon = colon.ok_or(Error::Bad("a header field without a colon"))?;
    let (name, value) = (&line[..colon], &line[colon + 1..]);
    if !is_token(name) {
        return Err(Error::Bad("not the name of a header field"));
    }
    if value.iter().any(|&b| b < 0x20 && b != b'\t' || b == 0x7f) {
        return Err(Error::Bad("a control character in a header field"));
    }
    let name = String::from_utf8_lossy(name).to_ascii_lowercase();
    let value = String::from_utf8_lossy(value);
    Ok((name, value.trim_matches([' ', '\t']).to_owned()))
}

/// Reads the request line and the header fields, of at most `most` bytes.
///
/// # Errors
/// See [`Error`].
pub fn read_head(r: &mut impl BufRead, most: usize) -> Result<Head, Error> {
    let mut left = most as u64;
    // Some send an empty line after a body, which belongs to nothing.
    let mut first = line(r, &mut left)?.ok_or(Error::Closed)?;
    if first.is_empty() {
        first = line(r, &mut left)?.ok_or(Error::Closed)?;
    }
    let mut head = request_line(&first)?;
    loop {
        let next = line(r, &mut left)?.ok_or(Error::Bad("the request is cut off"))?;
        if next.is_empty() {
            return Ok(head);
        }
        if head.fields.len() >= FIELDS {
            return Err(Error::TooLarge { head: true });
        }
        head.fields.push(field(&next)?);
    }
}

/// Reads exactly `n` bytes into `body`.
fn exactly(r: &mut impl BufRead, n: u64, body: &mut Vec<u8>) -> Result<(), Error> {
    // Grown as the bytes come: what is only announced takes no memory.
    if (&mut *r).take(n).read_to_end(body)? as u64 == n {
        Ok(())
    } else {
        Err(Error::Bad("the body is cut off"))
    }
}

/// The line that begins a chunk: its size in hexadecimal, and extensions that say nothing.
fn chunk_size(r: &mut impl BufRead) -> Result<u64, Error> {
    let not_a_size = || Error::Bad("not the size of a chunk");
    let mut room = CHUNK_LINE;
    let line = match line(r, &mut room) {
        Err(Error::TooLarge { .. }) => return Err(not_a_size()),
        line => line?.ok_or(Error::Bad("the body is cut off"))?,
    };
    let size = line.split(|&b| b == b';').next().unwrap_or_default();
    let size = std::str::from_utf8(size).ok().map(str::trim_end);
    let size = size.filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()));
    // Too long for 64 bits is too long for anything.
    let size = size.map(|s| u64::from_str_radix(s, 16).unwrap_or(u64::MAX));
    size.ok_or_else(not_a_size)
}

/// Reads the body of a request whose head has been read, of at most `most` bytes.
///
/// # Errors
/// See [`Error`].
pub fn read_body(r: &mut impl BufRead, framing: Framing, most: usize) -> Result<Vec<u8>, Error> {
    let most = most as u64;
    let too_large = || Error::TooLarge { head: false };
    let mut body = Vec::new();
    if let Framing::Length(n) = framing {
        if n > most {
            return Err(too_large());
        }
        exactly(r, n, &mut body)?;
        return Ok(body);
    }
    loop {
        let size = chunk_size(r)?;
        if size == 0 {
            break;
        }
        if size > most.saturating_sub(body.len() as u64) {
            return Err(too_large());
        }
        exactly(r, size, &mut body)?;
        let mut end = Vec::new();
        exactly(r, 2, &mut end)?;
        if end != b"\r\n" {
            return Err(Error::Bad("a chunk is longer than its size"));
        }
    }
    // Trailing fields say nothing that is used here.
    let mut room = 8 << 10;
    loop {
        match line(r, &mut room)? {
            Some(rest) if rest.is_empty() => return Ok(body),
            Some(_) => {}
            None => return Err(Error::Bad("the body is cut off")),
        }
    }
}

/// An answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    /// The status code.
    pub status: u16,
    /// `Content-Type` of the body.
    pub content_type: &'static str,
    /// More header fields.
    pub fields: Vec<(&'static str, String)>,
    /// The body.
    pub body: Vec<u8>,
}

/// The words for a status code.
#[must_use]
pub const fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ if status < 400 => "OK",
        _ => "Internal Server Error",
    }
}

impl Response {
    /// An answer with a body of this kind.
    #[must_use]
    pub fn new(status: u16, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type,
            fields: Vec::new(),
            body: body.into(),
        }
    }

    /// Writes the answer; `keep` says that the connection stays open, `head_only` that it is
    /// the answer to `HEAD`.
    ///
    /// # Errors
    /// Returns an I/O error if writing or flushing the response fails.
    pub fn write(&self, w: &mut impl Write, keep: bool, head_only: bool) -> io::Result<()> {
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
            self.status,
            reason(self.status),
            self.content_type,
            self.body.len()
        );
        if !keep {
            head.push_str("Connection: close\r\n");
        }
        for (name, value) in &self.fields {
            // Values are ours, never a stranger's.
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        let mut bytes = head.into_bytes();
        if !head_only {
            bytes.extend_from_slice(&self.body);
        }
        w.write_all(&bytes)?;
        w.flush()
    }
}

/// Undoes `%XX`, and in a query `+` for a space. None if a `%` is not followed by two
/// hexadecimal digits, or what results is not UTF-8.
#[must_use]
pub fn percent_decode(text: &str, plus_is_space: bool) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'%' => {
                let digits = text.get(at + 1..at + 3)?;
                if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                out.push(u8::from_str_radix(digits, 16).ok()?);
                at += 2;
            }
            b'+' if plus_is_space => out.push(b' '),
            byte => out.push(byte),
        }
        at += 1;
    }
    String::from_utf8(out).ok()
}

/// The segments of a path and the pairs of a query.
pub type Target = (Vec<String>, Vec<(String, String)>);

/// Takes a request target apart, decoded. It is a path with a query, or all of a URL as a proxy
/// is sent it.
#[must_use]
pub fn target(target: &str) -> Option<Target> {
    let url = target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("https://"));
    let target = match url {
        Some(rest) => &rest[rest.find('/')?..],
        None => target,
    };
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let path = path.strip_prefix('/')?;
    let segments = path.split('/').filter(|s| !s.is_empty());
    let segments = segments.map(|s| percent_decode(s, false));
    let pairs = query.split('&').filter(|p| !p.is_empty());
    let pairs = pairs.map(|p| {
        let (name, value) = p.split_once('=').unwrap_or((p, ""));
        Some((percent_decode(name, true)?, percent_decode(value, true)?))
    });
    Some((
        segments.collect::<Option<_>>()?,
        pairs.collect::<Option<_>>()?,
    ))
}

#[cfg(test)]
mod tests;
