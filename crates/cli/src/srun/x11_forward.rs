//! Client-side rootless `srun --x11` preparation: `DISPLAY` parsing, binary `.Xauthority`
//! codec, and per-job proxy `MIT-MAGIC-COOKIE-1` minting.
//!
//! The user's real X11 cookie is never written to remote compute nodes. Instead, [`prepare`]
//! mints a fresh random 16-byte proxy cookie via `purr_sys::os::random` (backed by `getrandom` on
//! Linux and `getentropy` on macOS). The remote node relay validates the proxy cookie in constant
//! time and rewrites it to the upstream cookie only during the initial X11 setup packet.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use purr_core::step::{ToStep, X11StepSpec, X11Target};

use super::options::X11Mode;

/// Xauthority family for IPv4 Internet addresses (`FamilyInternet`).
pub const FAMILY_INTERNET: u16 = 0;
/// Xauthority family for IPv6 Internet addresses (`FamilyInternet6`).
pub const FAMILY_INTERNET6: u16 = 6;
/// Xauthority family for local host fallback (`FamilyLocalHost`).
pub const FAMILY_LOCAL_HOST: u16 = 252;
/// Xauthority family for local Unix domain connections (`FamilyLocal`).
pub const FAMILY_LOCAL: u16 = 256;
/// Xauthority wildcard family (`FamilyWild`).
pub const FAMILY_WILD: u16 = 65_535;
/// Authorization protocol name for 16-byte magic cookies.
pub const MIT_MAGIC_COOKIE_1: &str = "MIT-MAGIC-COOKIE-1";
/// Length in bytes of an `MIT-MAGIC-COOKIE-1` cookie.
pub const X11_COOKIE_LEN: usize = 16;
/// Base TCP port for X11 display `:0`.
pub const X11_TCP_BASE_PORT: u16 = 6000;
/// Maximum display number allowed so TCP port calculation never overflows `u16`.
pub const MAX_DISPLAY_NUMBER: u16 = u16::MAX - X11_TCP_BASE_PORT;
/// Maximum bytes read from an `.Xauthority` file.
pub const MAX_XAUTH_FILE_BYTES: usize = 128 * 1024;
/// Maximum `.Xauthority` records parsed or encoded at once.
pub const MAX_XAUTH_ENTRIES: usize = 1024;
/// Maximum length in bytes of any single `.Xauthority` field.
pub const MAX_XAUTH_FIELD_BYTES: usize = 1024;
/// Maximum allowed X11 setup authorization protocol name length.
const MAX_AUTH_NAME_LEN: usize = 256;
/// Maximum allowed X11 setup authorization protocol data length.
const MAX_AUTH_DATA_LEN: usize = 256;
/// Maximum bytes buffered on the submit host while awaiting the initial X11 setup frame.
const MAX_SETUP_BUF_BYTES: usize = 16 << 10;
/// Maximum concurrent forwarded X11 channels held by `srun`.
const MAX_CHANNELS: usize = 256;
/// Maximum queued bytes buffered per channel toward the local X11 display.
const MAX_CHANNEL_BACKLOG: usize = 4 << 20;
/// Bytes read per non-blocking read from the local X11 display.
const READ_CHUNK: usize = 16 << 10;
/// Maximum non-blocking reads per poll readiness event.
const MAX_READS_PER_EVENT: usize = 4;
/// Timeout when connecting to a TCP `DISPLAY` endpoint.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

fn is_empty_str(text: &str) -> bool {
    text.is_empty()
}

fn is_empty_os(text: &OsStr) -> bool {
    text.is_empty()
}

fn is_empty_bytes(bytes: &[u8]) -> bool {
    bytes.is_empty()
}

/// Errors produced while parsing `DISPLAY`, decoding `.Xauthority`, or minting proxy cookies.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum X11Error {
    /// `DISPLAY` was not present in the environment or was empty.
    MissingDisplay,
    /// `DISPLAY` did not match `:D[.S]`, `unix:D[.S]`, or `host:D[.S]`.
    InvalidDisplay(String),
    /// Binary `.Xauthority` bytes were truncated, malformed, or exceeded bounds.
    InvalidXauthority(String),
    /// Too many `.Xauthority` records were present.
    TooManyEntries(usize),
    /// An `.Xauthority` field exceeded [`MAX_XAUTH_FIELD_BYTES`] or `u16::MAX`.
    FieldTooLarge(usize),
    /// No matching `MIT-MAGIC-COOKIE-1` entry was found for the requested display.
    CookieNotFound(String),
    /// Reading `.Xauthority` failed.
    Io(String),
    /// Generating random cookie bytes from the OS CSPRNG failed.
    RandomFailed(String),
    /// Initial X11 connection setup packet was malformed or unsupported.
    InvalidSetup(String),
    /// Initial X11 setup packet did not carry the expected per-step proxy cookie.
    AuthFailed,
}

impl fmt::Display for X11Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingDisplay => f.write_str("DISPLAY environment variable is not set"),
            Self::InvalidDisplay(raw) => write!(f, "invalid DISPLAY value '{raw}'"),
            Self::InvalidXauthority(reason) => write!(f, "invalid Xauthority data: {reason}"),
            Self::TooManyEntries(limit) => {
                write!(f, "Xauthority exceeds maximum of {limit} entries")
            }
            Self::FieldTooLarge(len) => write!(f, "Xauthority field length {len} exceeds limit"),
            Self::CookieNotFound(display) => {
                write!(f, "no MIT-MAGIC-COOKIE-1 entry found for DISPLAY {display}")
            }
            Self::Io(reason) => write!(f, "Xauthority I/O error: {reason}"),
            Self::RandomFailed(reason) => {
                write!(f, "failed to generate X11 proxy cookie: {reason}")
            }
            Self::InvalidSetup(reason) => write!(f, "invalid X11 setup packet: {reason}"),
            Self::AuthFailed => f.write_str("X11 proxy cookie verification failed"),
        }
    }
}

impl std::error::Error for X11Error {}

/// A 16-byte `MIT-MAGIC-COOKIE-1` secret, redacted in `Debug` and zeroized on drop.
#[derive(Clone, PartialEq, Eq)]
pub struct X11Cookie([u8; X11_COOKIE_LEN]);

impl X11Cookie {
    /// Generates a fresh cryptographically random 16-byte proxy cookie.
    ///
    /// # Errors
    /// Returns [`X11Error::RandomFailed`] if the OS random generator fails.
    pub fn generate() -> Result<Self, X11Error> {
        let mut bytes = [0_u8; X11_COOKIE_LEN];
        purr_sys::os::random(&mut bytes).map_err(|err| X11Error::RandomFailed(err.to_string()))?;
        Ok(Self(bytes))
    }

    /// Wraps raw 16-byte cookie material.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; X11_COOKIE_LEN]) -> Self {
        Self(bytes)
    }

    /// Returns the raw cookie bytes for wire encoding or relay configuration.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; X11_COOKIE_LEN] {
        &self.0
    }

    /// Compares two 16-byte cookies in constant time.
    #[must_use]
    pub fn ct_eq(&self, other: &[u8; X11_COOKIE_LEN]) -> bool {
        let mut diff = 0_u8;
        for (a, b) in self.0.iter().zip(other.iter()) {
            diff |= a ^ b;
        }
        std::hint::black_box(diff) == 0
    }
}

impl fmt::Debug for X11Cookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("X11Cookie([REDACTED])")
    }
}

impl Drop for X11Cookie {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&mut self.0);
    }
}

/// One binary record from a standard `.Xauthority` file.
#[derive(Clone, PartialEq, Eq)]
pub struct XauthEntry {
    /// Xauthority address family (big-endian on wire).
    pub family: u16,
    /// Host address or local nodename bytes.
    pub address: Vec<u8>,
    /// ASCII display number bytes (for example `b"0"` or `b"10"`).
    pub number: Vec<u8>,
    /// Authorization protocol name bytes (for example `b"MIT-MAGIC-COOKIE-1"`).
    pub name: Vec<u8>,
    data: Vec<u8>,
}

impl XauthEntry {
    /// Constructs a new `.Xauthority` record.
    #[must_use]
    pub const fn new(
        family: u16,
        address: Vec<u8>,
        number: Vec<u8>,
        name: Vec<u8>,
        data: Vec<u8>,
    ) -> Self {
        Self {
            family,
            address,
            number,
            name,
            data,
        }
    }

    /// Returns the raw authorization data bytes.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }
}

impl fmt::Debug for XauthEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XauthEntry")
            .field("family", &self.family)
            .field("address", &self.address)
            .field("number", &self.number)
            .field("name", &self.name)
            .field("data", &"[REDACTED]")
            .finish()
    }
}

impl Drop for XauthEntry {
    fn drop(&mut self) {
        self.data.fill(0);
        std::hint::black_box(&mut self.data);
    }
}

/// Transport resolved from a `DISPLAY` specification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplayTransport {
    /// Local Unix domain socket under `/tmp/.X11-unix/X<display>`.
    Unix {
        /// Filesystem path of the X server Unix socket.
        socket_path: PathBuf,
    },
    /// TCP connection to `host:(6000 + display)`.
    Tcp {
        /// Hostname or IP literal without IPv6 brackets.
        host: String,
        /// TCP port (`6000 + display`).
        port: u16,
    },
}

/// Parsed X11 `DISPLAY` target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplaySpec {
    /// Optional host component (`None` for `:D.S` and `unix:D.S`).
    pub host: Option<String>,
    /// Display number `D`.
    pub display: u16,
    /// Screen number `S` (defaults to `0`).
    pub screen: u16,
    /// Resolved transport endpoint.
    pub transport: DisplayTransport,
}

impl DisplaySpec {
    /// Parses `:D[.S]`, `unix:D[.S]`, `host:D[.S]`, or `[ipv6]:D[.S]`.
    ///
    /// # Errors
    /// Returns [`X11Error::InvalidDisplay`] if the syntax is invalid, contains control bytes, or
    /// exceeds TCP port range.
    pub fn parse_display(raw: &str) -> Result<Self, X11Error> {
        let invalid = || X11Error::InvalidDisplay(raw.to_owned());
        if is_empty_str(raw) || raw.bytes().any(|b| b <= b' ' || b == 0x7f) {
            return Err(invalid());
        }
        let (host_part, disp_part) = if let Some(rest) = raw.strip_prefix('[') {
            let (host, after) = rest.split_once("]:").ok_or_else(invalid)?;
            if is_empty_str(host) || host.contains(['[', ']']) {
                return Err(invalid());
            }
            (host, after)
        } else {
            let (host, after) = raw.rsplit_once(':').ok_or_else(invalid)?;
            if host.contains(':') {
                return Err(invalid());
            }
            (host, after)
        };
        let (display_str, screen_str) = match disp_part.split_once('.') {
            Some((d, s)) => (d, Some(s)),
            None => (disp_part, None),
        };
        let display = parse_ascii_u16(display_str).ok_or_else(invalid)?;
        if display > MAX_DISPLAY_NUMBER {
            return Err(invalid());
        }
        let screen = match screen_str {
            Some(s) => parse_ascii_u16(s).ok_or_else(invalid)?,
            None => 0,
        };
        let (host, transport) = if host_part.is_empty() || host_part == "unix" {
            (
                None,
                DisplayTransport::Unix {
                    socket_path: PathBuf::from(format!("/tmp/.X11-unix/X{display}")),
                },
            )
        } else {
            (
                Some(host_part.to_owned()),
                DisplayTransport::Tcp {
                    host: host_part.to_owned(),
                    port: X11_TCP_BASE_PORT + display,
                },
            )
        };
        Ok(Self {
            host,
            display,
            screen,
            transport,
        })
    }

    /// Formats the canonical display string (`:D.S` or `host:D.S`).
    #[must_use]
    pub fn display_string(&self) -> String {
        match &self.host {
            None => format!(":{}.{}", self.display, self.screen),
            Some(host) if host.contains(':') => {
                format!("[{host}]:{}.{}", self.display, self.screen)
            }
            Some(host) => format!("{host}:{}.{}", self.display, self.screen),
        }
    }
}

fn parse_ascii_u16(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Parses standard big-endian binary `.Xauthority` records.
///
/// # Errors
/// Returns [`X11Error`] if the input exceeds [`MAX_XAUTH_FILE_BYTES`], contains more than
/// [`MAX_XAUTH_ENTRIES`] records, has oversized fields, or is truncated.
pub fn parse_xauthority(bytes: &[u8]) -> Result<Vec<XauthEntry>, X11Error> {
    if bytes.len() > MAX_XAUTH_FILE_BYTES {
        return Err(X11Error::InvalidXauthority(format!(
            "exceeds {MAX_XAUTH_FILE_BYTES} bytes"
        )));
    }
    let mut entries = Vec::new();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        if entries.len() >= MAX_XAUTH_ENTRIES {
            return Err(X11Error::TooManyEntries(MAX_XAUTH_ENTRIES));
        }
        let family = read_be_u16(bytes, &mut cursor)?;
        let address = read_counted_field(bytes, &mut cursor, "address")?;
        let number = read_counted_field(bytes, &mut cursor, "display number")?;
        let name = read_counted_field(bytes, &mut cursor, "auth name")?;
        let data = read_counted_field(bytes, &mut cursor, "auth data")?;
        entries.push(XauthEntry::new(family, address, number, name, data));
    }
    Ok(entries)
}

fn read_be_u16(bytes: &[u8], cursor: &mut usize) -> Result<u16, X11Error> {
    let end = cursor
        .checked_add(2)
        .ok_or_else(|| X11Error::InvalidXauthority("cursor overflow".to_owned()))?;
    let slice = bytes
        .get(*cursor..end)
        .ok_or_else(|| X11Error::InvalidXauthority("truncated u16 header".to_owned()))?;
    *cursor = end;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_counted_field(bytes: &[u8], cursor: &mut usize, label: &str) -> Result<Vec<u8>, X11Error> {
    let len = usize::from(read_be_u16(bytes, cursor)?);
    if len > MAX_XAUTH_FIELD_BYTES {
        return Err(X11Error::FieldTooLarge(len));
    }
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| X11Error::InvalidXauthority("field offset overflow".to_owned()))?;
    let slice = bytes
        .get(*cursor..end)
        .ok_or_else(|| X11Error::InvalidXauthority(format!("truncated {label}")))?;
    *cursor = end;
    Ok(slice.to_vec())
}

/// Encodes `.Xauthority` records in standard big-endian binary format.
///
/// # Errors
/// Returns [`X11Error`] if entry count, field length, or encoded total exceeds bounds.
pub fn encode_xauthority(entries: &[XauthEntry]) -> Result<Vec<u8>, X11Error> {
    if entries.len() > MAX_XAUTH_ENTRIES {
        return Err(X11Error::TooManyEntries(MAX_XAUTH_ENTRIES));
    }
    let mut out = Vec::with_capacity(entries.len().min(64).saturating_mul(64));
    for entry in entries {
        out.extend_from_slice(&entry.family.to_be_bytes());
        write_counted_field(&mut out, &entry.address)?;
        write_counted_field(&mut out, &entry.number)?;
        write_counted_field(&mut out, &entry.name)?;
        write_counted_field(&mut out, &entry.data)?;
        if out.len() > MAX_XAUTH_FILE_BYTES {
            return Err(X11Error::InvalidXauthority(format!(
                "encoded size exceeds {MAX_XAUTH_FILE_BYTES} bytes"
            )));
        }
    }
    Ok(out)
}

fn write_counted_field(out: &mut Vec<u8>, data: &[u8]) -> Result<(), X11Error> {
    if data.len() > MAX_XAUTH_FIELD_BYTES {
        return Err(X11Error::FieldTooLarge(data.len()));
    }
    let len = u16::try_from(data.len()).map_err(|_| X11Error::FieldTooLarge(data.len()))?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(data);
    Ok(())
}

/// Reads and parses a bounded `.Xauthority` file from disk.
///
/// # Errors
/// Returns [`X11Error`] if the file cannot be read, exceeds [`MAX_XAUTH_FILE_BYTES`], or fails
/// binary decoding.
pub fn read_xauthority_file(path: &Path) -> Result<Vec<XauthEntry>, X11Error> {
    let file =
        File::open(path).map_err(|err| X11Error::Io(format!("{}: {err}", path.display())))?;
    let mut bytes = Vec::with_capacity(MAX_XAUTH_FILE_BYTES.min(4096));
    file.take(MAX_XAUTH_FILE_BYTES.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|err| X11Error::Io(format!("{}: {err}", path.display())))?;
    let result = parse_xauthority(&bytes);
    bytes.fill(0);
    std::hint::black_box(&mut bytes);
    result
}

/// Locates the default `.Xauthority` path using `$XAUTHORITY`, falling back to `$HOME/.Xauthority`.
#[must_use]
pub fn default_xauthority_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("XAUTHORITY")
        && !is_empty_os(&path)
    {
        return Some(PathBuf::from(path));
    }
    let home = std::env::var_os("HOME")?;
    if is_empty_os(&home) {
        return None;
    }
    Some(PathBuf::from(home).join(".Xauthority"))
}

/// Finds the matching 16-byte `MIT-MAGIC-COOKIE-1` entry for `display`.
///
/// # Errors
/// Returns [`X11Error::CookieNotFound`] if no suitable record matches.
pub fn find_mit_magic_cookie(
    entries: &[XauthEntry],
    display: &DisplaySpec,
    local_hostname: Option<&str>,
) -> Result<X11Cookie, X11Error> {
    let display_bytes = display.display.to_string();
    let display_bytes = display_bytes.as_bytes();
    let mut fallback: Option<[u8; X11_COOKIE_LEN]> = None;

    for entry in entries {
        if entry.name != MIT_MAGIC_COOKIE_1.as_bytes() || entry.data.len() != X11_COOKIE_LEN {
            continue;
        }
        let number_matches = entry.number == display_bytes
            || (entry.family == FAMILY_WILD && is_empty_bytes(&entry.number));
        if !number_matches {
            continue;
        }
        let exact_match = match (&display.transport, entry.family) {
            (DisplayTransport::Unix { .. }, FAMILY_LOCAL) => {
                local_hostname.is_some_and(|host| entry.address == host.as_bytes())
            }
            (DisplayTransport::Unix { .. }, FAMILY_LOCAL_HOST) => true,
            (DisplayTransport::Tcp { host, .. }, FAMILY_INTERNET | FAMILY_INTERNET6) => {
                entry.address == host.as_bytes()
                    || (host == "localhost" && entry.address == [127, 0, 0, 1])
            }
            _ => false,
        };
        if exact_match {
            let mut cookie = [0_u8; X11_COOKIE_LEN];
            cookie.copy_from_slice(&entry.data);
            return Ok(X11Cookie::from_bytes(cookie));
        }
        if fallback.is_none()
            && matches!(
                (&display.transport, entry.family),
                (
                    DisplayTransport::Unix { .. } | DisplayTransport::Tcp { .. },
                    FAMILY_LOCAL | FAMILY_WILD
                )
            )
        {
            let mut cookie = [0_u8; X11_COOKIE_LEN];
            cookie.copy_from_slice(&entry.data);
            fallback = Some(cookie);
        }
    }

    fallback
        .map(X11Cookie::from_bytes)
        .ok_or_else(|| X11Error::CookieNotFound(display.display_string()))
}

/// Prepared client-side X11 forwarding state holding both the real upstream cookie and the
/// freshly minted per-job proxy cookie.
///
/// Only the proxy cookie is ever serialized into a compute-node `Xauthority` file.
pub struct X11ForwardSession {
    mode: X11Mode,
    display: DisplaySpec,
    upstream_cookie: X11Cookie,
    proxy_cookie: X11Cookie,
}

impl X11ForwardSession {
    /// Selected `--x11` task forwarding mode.
    #[must_use]
    pub const fn mode(&self) -> X11Mode {
        self.mode
    }

    /// Parsed upstream `DISPLAY`.
    #[must_use]
    pub const fn display(&self) -> &DisplaySpec {
        &self.display
    }

    /// Fresh per-job proxy cookie safe to write inside the remote job's `0600` `Xauthority`.
    #[must_use]
    pub const fn proxy_cookie(&self) -> &X11Cookie {
        &self.proxy_cookie
    }

    /// Real upstream cookie retained exclusively in memory for relay rewriting.
    #[must_use]
    pub const fn upstream_cookie(&self) -> &X11Cookie {
        &self.upstream_cookie
    }

    /// Encodes a single-entry `.Xauthority` payload containing only the per-job proxy cookie.
    ///
    /// # Errors
    /// Returns [`X11Error`] if the encoded record exceeds bounds.
    pub fn proxy_xauth_bytes(&self, hostname: &str) -> Result<Vec<u8>, X11Error> {
        let entry = XauthEntry::new(
            FAMILY_LOCAL,
            hostname.as_bytes().to_vec(),
            self.display.display.to_string().into_bytes(),
            MIT_MAGIC_COOKIE_1.as_bytes().to_vec(),
            self.proxy_cookie.as_bytes().to_vec(),
        );
        encode_xauthority(&[entry])
    }

    /// Builds the wire-level [`X11StepSpec`] containing only the per-step proxy cookie.
    #[must_use]
    pub const fn step_spec(&self) -> X11StepSpec {
        let target = match self.mode {
            X11Mode::First => X11Target::First,
            X11Mode::Last => X11Target::Last,
            X11Mode::All => X11Target::All,
            X11Mode::Batch => X11Target::Batch,
        };
        X11StepSpec {
            target,
            screen: self.display.screen,
            proxy_cookie: *self.proxy_cookie.as_bytes(),
        }
    }
}

impl fmt::Debug for X11ForwardSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11ForwardSession")
            .field("mode", &self.mode)
            .field("display", &self.display)
            .field("upstream_cookie", &"[REDACTED]")
            .field("proxy_cookie", &"[REDACTED]")
            .finish()
    }
}

/// Parses `DISPLAY` and `.Xauthority` bytes, finds the real cookie, and mints a distinct proxy
/// cookie for the job.
///
/// # Errors
/// Returns [`X11Error`] if `DISPLAY` is invalid, `.Xauthority` cannot be decoded, no matching
/// cookie exists, or CSPRNG generation fails.
pub fn prepare(
    mode: X11Mode,
    display_raw: &str,
    xauth_bytes: &[u8],
    local_hostname: Option<&str>,
) -> Result<X11ForwardSession, X11Error> {
    let display = DisplaySpec::parse_display(display_raw)?;
    let entries = parse_xauthority(xauth_bytes)?;
    let upstream_cookie = find_mit_magic_cookie(&entries, &display, local_hostname)?;
    let proxy_cookie = X11Cookie::generate()?;
    Ok(X11ForwardSession {
        mode,
        display,
        upstream_cookie,
        proxy_cookie,
    })
}

/// Prepares an X11 forwarding session from `DISPLAY` and `XAUTHORITY`/`$HOME/.Xauthority`.
///
/// # Errors
/// Returns [`X11Error`] if `DISPLAY` or `.Xauthority` is missing, invalid, or lacks a matching
/// `MIT-MAGIC-COOKIE-1` entry.
pub fn prepare_from_env(mode: X11Mode) -> Result<X11ForwardSession, X11Error> {
    let display_raw = std::env::var("DISPLAY")
        .ok()
        .filter(|val| !is_empty_str(val))
        .ok_or(X11Error::MissingDisplay)?;
    let xauth_path = default_xauthority_path()
        .ok_or_else(|| X11Error::InvalidXauthority("cannot locate Xauthority file".to_owned()))?;
    let entries = read_xauthority_file(&xauth_path)?;
    let display = DisplaySpec::parse_display(&display_raw)?;
    let local_host = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .into_owned();
    let upstream_cookie = find_mit_magic_cookie(&entries, &display, Some(&local_host))?;
    let proxy_cookie = X11Cookie::generate()?;
    Ok(X11ForwardSession {
        mode,
        display,
        upstream_cookie,
        proxy_cookie,
    })
}

struct WipeGuard(Vec<u8>);

impl Drop for WipeGuard {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&mut self.0);
    }
}

const fn pad4(len: usize) -> usize {
    (4 - (len % 4)) % 4
}

/// Verifies the initial X11 setup packet at the front of `buf` against `proxy_cookie` in constant
/// time and rewrites only its 16-byte cookie field to `upstream_cookie`.
///
/// Returns `Ok(None)` when `buf` does not yet hold the complete setup frame; any pipelined bytes
/// after the setup frame are preserved verbatim.
///
/// # Errors
/// Returns [`X11Error::InvalidSetup`] on unsupported byte order or oversized auth fields, and
/// [`X11Error::AuthFailed`] when the authorization protocol or proxy cookie does not match.
pub fn rewrite_setup_prefix(
    buf: &[u8],
    proxy_cookie: &X11Cookie,
    upstream_cookie: &X11Cookie,
) -> Result<Option<Vec<u8>>, X11Error> {
    if buf.len() < 12 {
        return Ok(None);
    }
    let byte_order = buf[0];
    let (name_len, data_len) = match byte_order {
        b'B' => (
            usize::from(u16::from_be_bytes([buf[6], buf[7]])),
            usize::from(u16::from_be_bytes([buf[8], buf[9]])),
        ),
        b'l' => (
            usize::from(u16::from_le_bytes([buf[6], buf[7]])),
            usize::from(u16::from_le_bytes([buf[8], buf[9]])),
        ),
        _ => {
            return Err(X11Error::InvalidSetup(format!(
                "unsupported X11 byte order {byte_order:#x}"
            )));
        }
    };
    if name_len > MAX_AUTH_NAME_LEN || data_len > MAX_AUTH_DATA_LEN {
        return Err(X11Error::InvalidSetup(
            "X11 auth field exceeds limit".to_owned(),
        ));
    }
    let name_padded = name_len + pad4(name_len);
    let data_padded = data_len + pad4(data_len);
    let total = 12_usize
        .checked_add(name_padded)
        .and_then(|n| n.checked_add(data_padded))
        .ok_or_else(|| X11Error::InvalidSetup("X11 setup length overflow".to_owned()))?;
    if buf.len() < total {
        return Ok(None);
    }
    let name_slice = buf
        .get(12..12 + name_len)
        .ok_or_else(|| X11Error::InvalidSetup("truncated X11 auth name".to_owned()))?;
    if name_slice != MIT_MAGIC_COOKIE_1.as_bytes() || data_len != X11_COOKIE_LEN {
        return Err(X11Error::AuthFailed);
    }
    let data_offset = 12 + name_padded;
    let cookie_slice = buf
        .get(data_offset..data_offset + X11_COOKIE_LEN)
        .ok_or_else(|| X11Error::InvalidSetup("truncated X11 auth cookie".to_owned()))?;
    let mut presented = [0_u8; X11_COOKIE_LEN];
    presented.copy_from_slice(cookie_slice);
    let matched = proxy_cookie.ct_eq(&presented);
    presented.fill(0);
    std::hint::black_box(&mut presented);
    if !matched {
        return Err(X11Error::AuthFailed);
    }
    let mut rewritten = WipeGuard(buf.to_vec());
    rewritten.0[data_offset..data_offset + X11_COOKIE_LEN]
        .copy_from_slice(upstream_cookie.as_bytes());
    Ok(Some(std::mem::take(&mut rewritten.0)))
}

enum LocalStream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl LocalStream {
    fn connect(
        transport: &DisplayTransport,
        unix_override: Option<&Path>,
    ) -> Result<Self, X11Error> {
        if let Some(socket_path) = unix_override {
            let stream = UnixStream::connect(socket_path)
                .map_err(|err| X11Error::Io(format!("{}: {err}", socket_path.display())))?;
            stream
                .set_nonblocking(true)
                .map_err(|err| X11Error::Io(err.to_string()))?;
            return Ok(Self::Unix(stream));
        }
        match transport {
            DisplayTransport::Unix { socket_path } => {
                let stream = UnixStream::connect(socket_path)
                    .map_err(|err| X11Error::Io(format!("{}: {err}", socket_path.display())))?;
                stream
                    .set_nonblocking(true)
                    .map_err(|err| X11Error::Io(err.to_string()))?;
                Ok(Self::Unix(stream))
            }
            DisplayTransport::Tcp { host, port } => {
                let addrs = (host.as_str(), *port)
                    .to_socket_addrs()
                    .map_err(|err| X11Error::Io(err.to_string()))?;
                let mut last_err = None;
                for addr in addrs {
                    match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                        Ok(stream) => {
                            stream
                                .set_nonblocking(true)
                                .map_err(|err| X11Error::Io(err.to_string()))?;
                            return Ok(Self::Tcp(stream));
                        }
                        Err(err) => last_err = Some(err),
                    }
                }
                Err(X11Error::Io(last_err.map_or_else(
                    || format!("no address resolved for {host}:{port}"),
                    |err| err.to_string(),
                )))
            }
        }
    }
}

impl AsFd for LocalStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Unix(stream) => stream.as_fd(),
            Self::Tcp(stream) => stream.as_fd(),
        }
    }
}

impl Read for LocalStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.read(buf),
            Self::Tcp(stream) => stream.read(buf),
        }
    }
}

impl Write for LocalStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.write(buf),
            Self::Tcp(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Unix(stream) => stream.flush(),
            Self::Tcp(stream) => stream.flush(),
        }
    }
}

enum ChannelAuth {
    /// Buffering the initial X11 setup frame to swap `proxy_cookie` for `upstream_cookie`.
    AwaitingSetup { buf: Vec<u8> },
    /// Setup packet verified and rewritten; relaying raw X11 bytes verbatim.
    Ready,
}

struct X11Channel {
    stream: Option<LocalStream>,
    auth: ChannelAuth,
    to_server: Vec<u8>,
    sent: usize,
}

impl X11Channel {
    fn remaining_to_server(&self) -> usize {
        self.to_server.len().saturating_sub(self.sent)
    }

    fn flush_to_server(&mut self) -> std::io::Result<bool> {
        let Some(stream) = &mut self.stream else {
            return Ok(false);
        };
        while self.sent < self.to_server.len() {
            match stream.write(&self.to_server[self.sent..]) {
                Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
                Ok(n) => self.sent += n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
                Err(err) => return Err(err),
            }
        }
        self.to_server.clear();
        self.sent = 0;
        Ok(true)
    }
}

impl Drop for X11Channel {
    fn drop(&mut self) {
        if let ChannelAuth::AwaitingSetup { buf } = &mut self.auth {
            buf.fill(0);
            std::hint::black_box(buf);
        }
        self.to_server.fill(0);
        std::hint::black_box(&mut self.to_server);
    }
}

/// Client-side multiplexed X11 tunnel manager inside `srun`.
///
/// Opens non-blocking connections to the submit host's local X11 display once a node channel
/// presents a valid `proxy_cookie`, rewrites `proxy_cookie` to `upstream_cookie` solely on the
/// submit host, and relays bidirectional X11 traffic across the step protocol.
pub struct X11ClientMux {
    session: X11ForwardSession,
    unix_override: Option<PathBuf>,
    channels: HashMap<(usize, u32), X11Channel>,
}

impl fmt::Debug for X11ClientMux {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11ClientMux")
            .field("session", &self.session)
            .field("unix_override", &self.unix_override)
            .field("active_channels", &self.channels.len())
            .finish()
    }
}

impl X11ClientMux {
    /// Creates a client multiplexer reading optional `PURR_LOCAL_X11_SOCKET` override from the
    /// submit host's environment.
    #[must_use]
    pub fn from_env(session: X11ForwardSession) -> Self {
        let unix_override = std::env::var_os("PURR_LOCAL_X11_SOCKET")
            .filter(|val| !is_empty_os(val))
            .map(PathBuf::from);
        Self::new(session, unix_override)
    }

    /// Creates a client multiplexer with an optional local Unix socket path override.
    #[must_use]
    pub fn new(session: X11ForwardSession, unix_override: Option<PathBuf>) -> Self {
        Self {
            session,
            unix_override,
            channels: HashMap::new(),
        }
    }

    /// Registers a pending X11 channel for `(link, channel)`.
    ///
    /// Connecting to the submit host's local X11 display is deferred until
    /// [`Self::from_step_data`] validates the initial `MIT-MAGIC-COOKIE-1` setup frame.
    ///
    /// # Errors
    /// Returns [`X11Error`] if the channel limit is reached or the channel ID is already open.
    pub fn open(&mut self, link: usize, channel: u32) -> Result<(), X11Error> {
        if self.channels.len() >= MAX_CHANNELS {
            return Err(X11Error::TooManyEntries(MAX_CHANNELS));
        }
        if self.channels.contains_key(&(link, channel)) {
            return Err(X11Error::InvalidSetup(format!(
                "duplicate X11 channel {channel} on link {link}"
            )));
        }
        self.channels.insert(
            (link, channel),
            X11Channel {
                stream: None,
                auth: ChannelAuth::AwaitingSetup { buf: Vec::new() },
                to_server: Vec::new(),
                sent: 0,
            },
        );
        Ok(())
    }

    /// Handles upstream-bound `FromStep::X11Data` bytes for `(link, channel)`.
    ///
    /// Returns `Some(ToStep::X11Close { channel })` when verification fails, backlog limits are
    /// exceeded, or the local X11 socket cannot be opened or written.
    pub fn from_step_data(&mut self, link: usize, channel: u32, data: &[u8]) -> Option<ToStep> {
        let mut close_now = false;
        let mut ready_bytes: Option<Vec<u8>> = None;
        let Some(chan) = self.channels.get_mut(&(link, channel)) else {
            return Some(ToStep::X11Close { channel });
        };
        match &mut chan.auth {
            ChannelAuth::AwaitingSetup { buf } => {
                if buf.len().saturating_add(data.len()) > MAX_SETUP_BUF_BYTES {
                    buf.fill(0);
                    buf.clear();
                    close_now = true;
                } else {
                    buf.extend_from_slice(data);
                    match rewrite_setup_prefix(
                        buf,
                        &self.session.proxy_cookie,
                        &self.session.upstream_cookie,
                    ) {
                        Ok(None) => {}
                        Ok(Some(rewritten)) => {
                            buf.fill(0);
                            buf.clear();
                            ready_bytes = Some(rewritten);
                        }
                        Err(_) => {
                            buf.fill(0);
                            buf.clear();
                            close_now = true;
                        }
                    }
                }
            }
            ChannelAuth::Ready => {
                ready_bytes = Some(data.to_vec());
            }
        }
        if !close_now && let Some(bytes) = ready_bytes {
            if chan.stream.is_none() {
                match LocalStream::connect(
                    &self.session.display.transport,
                    self.unix_override.as_deref(),
                ) {
                    Ok(stream) => chan.stream = Some(stream),
                    Err(_) => close_now = true,
                }
            }
            if !close_now {
                chan.auth = ChannelAuth::Ready;
                if chan.remaining_to_server().saturating_add(bytes.len()) > MAX_CHANNEL_BACKLOG {
                    close_now = true;
                } else {
                    chan.to_server.extend_from_slice(&bytes);
                    if chan.flush_to_server().is_err() {
                        close_now = true;
                    }
                }
            }
        }
        if close_now {
            self.channels.remove(&(link, channel));
            return Some(ToStep::X11Close { channel });
        }
        None
    }

    /// Closes and removes a single channel after `FromStep::X11Close`.
    pub fn from_step_close(&mut self, link: usize, channel: u32) {
        self.channels.remove(&(link, channel));
    }

    /// Closes all channels associated with a node link that ended or disconnected.
    pub fn close_link(&mut self, link: usize) {
        self.channels.retain(|&(chan_link, _), _| chan_link != link);
    }

    /// Returns `(link, channel, fd, want_read, want_write)` entries for `poll`.
    #[must_use]
    pub fn poll_fds(
        &self,
        link_backlog: impl Fn(usize) -> usize,
    ) -> Vec<(usize, u32, BorrowedFd<'_>, bool, bool)> {
        self.channels
            .iter()
            .filter_map(|(&(link, channel), chan)| {
                let stream = chan.stream.as_ref()?;
                let want_read = link_backlog(link) < MAX_CHANNEL_BACKLOG;
                let want_write = chan.remaining_to_server() > 0;
                Some((link, channel, stream.as_fd(), want_read, want_write))
            })
            .collect()
    }

    /// Processes readiness on a local X11 socket, returning `ToStep` frames to send back to `link`.
    ///
    /// When the local X11 server sends final bytes and immediately closes, `ToStep::X11Data`
    /// frames are always emitted before `ToStep::X11Close`.
    pub fn handle_ready(
        &mut self,
        link: usize,
        channel: u32,
        readable: bool,
        writable: bool,
    ) -> Vec<ToStep> {
        let mut out = Vec::new();
        let mut close_now = false;
        let Some(chan) = self.channels.get_mut(&(link, channel)) else {
            return out;
        };
        if writable && chan.flush_to_server().is_err() {
            close_now = true;
        }
        if !close_now && readable {
            let Some(stream) = &mut chan.stream else {
                return out;
            };
            let mut scratch = [0_u8; READ_CHUNK];
            for _ in 0..MAX_READS_PER_EVENT {
                match stream.read(&mut scratch) {
                    Ok(0) => {
                        out.push(ToStep::X11Close { channel });
                        close_now = true;
                        break;
                    }
                    Ok(n) => {
                        out.push(ToStep::X11Data {
                            channel,
                            data: scratch[..n].to_vec(),
                        });
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        out.push(ToStep::X11Close { channel });
                        close_now = true;
                        break;
                    }
                }
            }
        }
        if close_now {
            self.channels.remove(&(link, channel));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::os::unix::net::UnixListener;
    use std::thread;

    use super::*;

    fn build_setup(byte_order: u8, cookie: &[u8; X11_COOKIE_LEN]) -> Vec<u8> {
        let enc = |val: u16| {
            if byte_order == b'B' {
                val.to_be_bytes()
            } else {
                val.to_le_bytes()
            }
        };
        let name = MIT_MAGIC_COOKIE_1.as_bytes();
        let mut pkt = Vec::with_capacity(48);
        pkt.push(byte_order);
        pkt.push(0);
        pkt.extend_from_slice(&enc(11));
        pkt.extend_from_slice(&enc(0));
        pkt.extend_from_slice(&enc(name.len() as u16));
        pkt.extend_from_slice(&enc(cookie.len() as u16));
        pkt.extend_from_slice(&[0, 0]);
        pkt.extend_from_slice(name);
        pkt.resize(12 + 20, 0);
        pkt.extend_from_slice(cookie);
        pkt
    }

    #[test]
    fn rewrite_setup_prefix_validates_and_preserves_pipelined_bytes() -> Result<(), Box<dyn Error>>
    {
        let proxy = X11Cookie::from_bytes([0x11_u8; X11_COOKIE_LEN]);
        let real = X11Cookie::from_bytes([0x99_u8; X11_COOKIE_LEN]);
        let wrong = [0xEE_u8; X11_COOKIE_LEN];

        let mut le = build_setup(b'l', proxy.as_bytes());
        assert_eq!(rewrite_setup_prefix(&le[..11], &proxy, &real)?, None);
        assert_eq!(rewrite_setup_prefix(&le[..47], &proxy, &real)?, None);
        le.extend_from_slice(b"ping");
        let rewritten = rewrite_setup_prefix(&le, &proxy, &real)?.ok_or("missing setup")?;
        assert_eq!(&rewritten[32..48], real.as_bytes());
        assert_eq!(&rewritten[48..52], b"ping");

        let be = build_setup(b'B', proxy.as_bytes());
        let rewritten_be = rewrite_setup_prefix(&be, &proxy, &real)?.ok_or("missing BE setup")?;
        assert_eq!(&rewritten_be[32..48], real.as_bytes());

        let bad = build_setup(b'B', &wrong);
        assert_eq!(
            rewrite_setup_prefix(&bad, &proxy, &real),
            Err(X11Error::AuthFailed)
        );
        assert!(matches!(
            rewrite_setup_prefix(b"Z01234567890", &proxy, &real),
            Err(X11Error::InvalidSetup(_))
        ));
        Ok(())
    }

    #[test]
    fn srun_client_x11_mux_forwarding() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let sock_path = dir.path().join("mock-x11.sock");
        let listener = UnixListener::bind(&sock_path)?;

        let real_cookie = [0xA5_u8; X11_COOKIE_LEN];
        let xauth_bytes = encode_xauthority(&[XauthEntry::new(
            FAMILY_LOCAL,
            b"submit01".to_vec(),
            b"10".to_vec(),
            MIT_MAGIC_COOKIE_1.as_bytes().to_vec(),
            real_cookie.to_vec(),
        )])?;
        let session = prepare(X11Mode::First, ":10.2", &xauth_bytes, Some("submit01"))?;
        let proxy_cookie = *session.proxy_cookie().as_bytes();
        let spec = session.step_spec();
        assert_eq!(spec.target, X11Target::First);
        assert_eq!(spec.screen, 2);
        assert_eq!(spec.proxy_cookie, proxy_cookie);
        assert_ne!(proxy_cookie, real_cookie);

        let server = thread::spawn(move || -> Result<Vec<u8>, String> {
            let (mut stream, _) = listener.accept().map_err(|e| e.to_string())?;
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .map_err(|e| e.to_string())?;
            let mut setup = vec![0_u8; 52];
            stream.read_exact(&mut setup).map_err(|e| e.to_string())?;
            stream
                .write_all(b"\x01\x00\x00\x0b\x00\x00\x00\x00pong")
                .map_err(|e| e.to_string())?;
            stream.flush().map_err(|e| e.to_string())?;
            Ok(setup)
        });

        let mut mux = X11ClientMux::new(session, Some(sock_path));
        // Wrong cookie must fail closed and emit X11Close without sending to server.
        mux.open(0, 1)?;
        assert_eq!(
            mux.from_step_data(0, 1, &build_setup(b'l', &[0xFF_u8; X11_COOKIE_LEN])),
            Some(ToStep::X11Close { channel: 1 })
        );

        // Fragmented valid setup + pipelined payload rewrites proxy cookie to real cookie.
        mux.open(0, 2)?;
        let mut pkt = build_setup(b'B', &proxy_cookie);
        pkt.extend_from_slice(b"ping");
        assert_eq!(mux.from_step_data(0, 2, &pkt[..15]), None);
        assert_eq!(mux.from_step_data(0, 2, &pkt[15..]), None);

        let mut received = Vec::new();
        let mut closed = false;
        for _ in 0..50 {
            let msgs = mux.handle_ready(0, 2, true, true);
            for msg in msgs {
                match msg {
                    ToStep::X11Data { channel, data } => {
                        assert_eq!(channel, 2);
                        received.extend_from_slice(&data);
                    }
                    ToStep::X11Close { channel } => {
                        assert_eq!(channel, 2);
                        closed = true;
                    }
                    _ => return Err("unexpected ToStep message".into()),
                }
            }
            if closed {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(closed);
        assert_eq!(received, b"\x01\x00\x00\x0b\x00\x00\x00\x00pong");

        let seen = server.join().map_err(|_| "mock server panicked")??;
        assert_eq!(seen[0], b'B');
        assert_eq!(&seen[32..48], &real_cookie);
        assert_eq!(&seen[48..52], b"ping");
        Ok(())
    }
}
