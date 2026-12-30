//! Client-side rootless `srun --x11` preparation: `DISPLAY` parsing, binary `.Xauthority`
//! codec, and per-job proxy `MIT-MAGIC-COOKIE-1` minting.
//!
//! The user's real X11 cookie is never written to remote compute nodes. Instead, [`prepare`]
//! mints a fresh random 16-byte proxy cookie via `purr_sys::os::random` (backed by `getrandom` on
//! Linux and `getentropy` on macOS). The remote node relay validates the proxy cookie in constant
//! time and rewrites it to the upstream cookie only during the initial X11 setup packet.

use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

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
