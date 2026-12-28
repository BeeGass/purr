//! What strangers send: the HTTP reader, the JSON reader and the check of tokens are given
//! nonsense, nonsense that is nearly right, and more of it than they may hold.

// Helpers of tests fail their test by panicking, as the tests themselves may.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fmt::Write;
use std::io::{BufReader, Read};

use proptest::prelude::*;
use purr_net::http::{self, Framing};
use purr_net::json::{self, Value};
use purr_net::token::{self, Claims};

const BODY: usize = 4096;

/// Reads requests as the server does until the bytes are used up or one is wrong, and checks
/// what is promised about each.
fn serve(mut bytes: &[u8]) -> Vec<(http::Head, Vec<u8>)> {
    let mut all = Vec::new();
    while let Ok(head) = http::read_head(&mut bytes, 2048) {
        assert!(head.fields.len() <= 100);
        assert!(!head.method.is_empty() && !head.target.contains(' '));
        let _ = http::target(&head.target);
        let _ = (head.keep_alive(), head.expects_continue());
        let Ok(framing) = head.framing() else { break };
        let Ok(body) = http::read_body(&mut bytes, framing, BODY) else {
            break;
        };
        assert!(body.len() <= BODY);
        if let Framing::Length(n) = framing {
            assert_eq!(body.len() as u64, n);
        }
        all.push((head, body));
    }
    all
}

/// Pieces that requests are made of, so that nonsense gets far into the reader.
fn piece() -> impl Strategy<Value = Vec<u8>> {
    let words = prop::sample::select(vec![
        "GET ",
        "POST ",
        "/a?b=%41 ",
        "HTTP/1.1",
        "HTTP/1.0",
        "\r\n",
        "\r\n",
        "\r\n",
        "\n",
        "\r",
        ": ",
        "Content-Length",
        "Transfer-Encoding",
        "chunked",
        "Expect",
        "100-continue",
        "Connection",
        "close",
        "0",
        "1",
        "3",
        "a",
        "10",
        ";",
        " ",
        "\t",
        "%",
        "?",
        "=",
        "&",
        "ffffffffffffffff",
        "-1",
        "\u{e9}",
    ]);
    prop_oneof![
        8 => words.prop_map(|w| w.as_bytes().to_vec()),
        1 => prop::collection::vec(any::<u8>(), 0..8),
    ]
}

/// A request that is right, with its body written by length or in chunks.
#[derive(Clone, Debug)]
struct Sent {
    method: String,
    path: String,
    fields: Vec<(String, String)>,
    body: Vec<u8>,
    /// Sizes of the chunks to write; empty for a length.
    chunks: Vec<usize>,
}

impl Sent {
    fn write(&self, out: &mut Vec<u8>) {
        let head = format!("{} /{} HTTP/1.1\r\n", self.method, self.path);
        out.extend(head.into_bytes());
        for (name, value) in &self.fields {
            out.extend(format!("{name}: {value}\r\n").into_bytes());
        }
        if self.chunks.is_empty() {
            out.extend(format!("Content-Length: {}\r\n\r\n", self.body.len()).into_bytes());
            out.extend(&self.body);
            return;
        }
        out.extend(b"Transfer-Encoding: chunked\r\n\r\n");
        let mut rest = self.body.as_slice();
        for size in self.chunks.iter().cycle() {
            if rest.is_empty() {
                break;
            }
            let (chunk, after) = rest.split_at((*size).min(rest.len()));
            out.extend(format!("{:x}\r\n", chunk.len()).into_bytes());
            out.extend(chunk);
            out.extend(b"\r\n");
            rest = after;
        }
        out.extend(b"0\r\n\r\n");
    }
}

fn sent() -> impl Strategy<Value = Sent> {
    (
        "[A-Z]{1,7}",
        "[a-z0-9/._-]{0,20}",
        prop::collection::vec(("x-[a-z]{1,8}", "[ -~]{0,30}"), 0..5),
        prop::collection::vec(any::<u8>(), 0..300),
        prop::collection::vec(1_usize..50, 0..4),
    )
        .prop_map(|(method, path, fields, body, chunks)| Sent {
            method,
            path,
            fields,
            body,
            chunks,
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(3000))]

    #[test]
    fn any_bytes_are_read_or_refused(bytes in prop::collection::vec(any::<u8>(), 0..300)) {
        serve(&bytes);
    }

    #[test]
    fn nearly_requests_are_read_or_refused(pieces in prop::collection::vec(piece(), 0..60)) {
        serve(&pieces.concat());
    }

    /// Nothing of one request is taken for the next, however it is cut into pieces.
    #[test]
    fn requests_come_through_as_they_were_sent(
        requests in prop::collection::vec(sent(), 1..4),
        buffer in 1_usize..64,
    ) {
        let mut bytes = Vec::new();
        for request in &requests {
            request.write(&mut bytes);
        }
        let mut reader = BufReader::with_capacity(buffer, bytes.as_slice());
        for request in &requests {
            let head = http::read_head(&mut reader, 4096).unwrap();
            prop_assert_eq!(&head.method, &request.method);
            prop_assert_eq!(&head.target, &format!("/{}", request.path));
            // In order and without their blanks, before the one that frames the body.
            for (read, (name, value)) in head.fields.iter().zip(&request.fields) {
                prop_assert_eq!((&read.0, read.1.as_str()), (name, value.trim_matches(' ')));
            }
            prop_assert_eq!(head.fields.len(), request.fields.len() + 1);
            let body = http::read_body(&mut reader, head.framing().unwrap(), BODY).unwrap();
            prop_assert_eq!(&body, &request.body);
        }
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        prop_assert!(rest.is_empty());
    }
}

/// An endless stream of small chunks, or header lines, is given up at the limit.
#[test]
fn endless_requests_end_at_the_limit() {
    struct Endless(&'static [u8], usize);
    impl Read for Endless {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let n = buffer.len().min(self.0.len() - self.1);
            buffer[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
            self.1 = (self.1 + n) % self.0.len();
            Ok(n)
        }
    }
    let mut chunks = BufReader::new(Endless(b"1\r\nx\r\n", 0));
    let body = http::read_body(&mut chunks, Framing::Chunked, 1 << 20);
    assert!(matches!(body, Err(http::Error::TooLarge { head: false })));
    let mut lines = BufReader::new(Endless(b"X-A: 1\r\n", 0));
    let head = http::read_head(&mut lines, 16 << 10);
    assert!(head.is_err());
    let mut start = BufReader::new(Endless(b"GET / HTTP/1.1\r\nX: y\r\n", 0));
    assert!(http::read_head(&mut start, 16 << 10).is_err());
    // Nothing that is only announced is made room for.
    let mut small: &[u8] = b"abc";
    let body = http::read_body(&mut small, Framing::Length(u64::MAX / 2), usize::MAX);
    assert!(matches!(body, Err(http::Error::Bad(_))));
}

/// A tree of values, not too deep.
fn value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(|n| Value::Number(n.to_string())),
        ".{0,20}".prop_map(Value::String),
    ];
    leaf.prop_recursive(5, 64, 8, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..8).prop_map(Value::Array),
            prop::collection::vec((".{0,8}", inner), 0..8).prop_map(Value::Object),
        ]
    })
}

/// JSON text of a value, escaping what must be and sometimes more.
fn text(value: &Value, out: &mut String, plain: bool) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(&b.to_string()),
        Value::Number(n) => out.push_str(n),
        Value::String(s) => quoted(s, out, plain),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                out.push_str(if i > 0 { " ,\n" } else { "" });
                text(item, out, plain);
            }
            out.push(']');
        }
        Value::Object(members) => {
            out.push('{');
            for (i, (name, item)) in members.iter().enumerate() {
                out.push_str(if i > 0 { ",\t" } else { "" });
                quoted(name, out, plain);
                out.push_str(" : ");
                text(item, out, plain);
            }
            out.push('}');
        }
    }
}

fn quoted(s: &str, out: &mut String, plain: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c < ' ' || !plain => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    #[test]
    fn values_come_through_json(value in value(), plain: bool) {
        let mut written = String::new();
        text(&value, &mut written, plain);
        prop_assert_eq!(json::parse(written.as_bytes()).unwrap(), value);
    }

    #[test]
    fn any_bytes_are_json_or_refused(bytes in prop::collection::vec(any::<u8>(), 0..200)) {
        let _ = json::parse(&bytes);
    }

    #[test]
    fn nearly_json_is_read_or_refused(
        pieces in prop::collection::vec(
            prop::sample::select(vec![
                "{", "}", "[", "]", ":", ",", "\"", "\\", "u", "d800", "1", "0", "-", ".", "e",
                "+", "true", "null", " ", "a", "\u{e9}", "\n",
            ]),
            0..80,
        ),
    ) {
        let _ = json::parse(pieces.concat().as_bytes());
    }

    #[test]
    fn what_is_signed_comes_out_as_it_went_in(
        sun in "\\PC{1,40}|[\\x00-\\x1f\"\\\\]{1,8}",
        scope in prop::option::of("[a-z/\"\\\\]{0,30}"),
        iat in 0..1_000_000_i64,
        lasts in 1..1_000_000_i64,
    ) {
        let claims = Claims { sun, iat, exp: iat + lasts, scope };
        let key = [3; 32];
        let token = token::sign(&key, &claims);
        prop_assert_eq!(token::verify(&key, &token, iat), Ok(claims.clone()));
        prop_assert!(token::verify(&[4; 32], &token, iat).is_err());
        prop_assert!(token::verify(&key, &token, iat + lasts).is_err());
    }

    #[test]
    fn any_text_is_no_token(text in "[A-Za-z0-9._=+/-]{0,200}|.{0,50}") {
        prop_assert!(token::verify(&[3; 32], &text, 0).is_err());
    }
}
