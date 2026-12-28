//! Just enough of a JSON reader for what others send: the claims of a token and the bodies of
//! requests of the REST interface. What it reads is bounded in depth and in the number of values,
//! so that a short text can neither overflow the stack nor take much memory.

use std::fmt;

/// How deep arrays and objects may nest. Reading them recurses.
const DEPTH: u32 = 64;

/// Most values of one text. Each takes far more memory than the few bytes that it is written in.
const VALUES: u32 = 1 << 18;

/// A value read from JSON text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    /// `null`.
    Null,
    /// `true` or `false`.
    Bool(bool),
    /// A number as it was written, which keeps every digit.
    Number(String),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<Value>),
    /// An object, in the order written. Of a name given twice the last one counts.
    Object(Vec<(String, Value)>),
}

impl Value {
    /// The member of an object with this name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Value> {
        let members = self.as_object()?;
        members.iter().rev().find(|m| m.0 == name).map(|m| &m.1)
    }

    /// The text of a string.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            Self::Null | Self::Bool(_) | Self::Number(_) | Self::Array(_) | Self::Object(_) => None,
        }
    }

    /// The value of `true` or `false`.
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            Self::Null | Self::Number(_) | Self::String(_) | Self::Array(_) | Self::Object(_) => {
                None
            }
        }
    }

    /// A whole number that fits, also if written as `60.0` or `6e1`.
    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        let Self::Number(text) = self else {
            return None;
        };
        text.parse().ok().or_else(|| {
            let n: f64 = text.parse().ok()?;
            // Exactly the range that a float holds without rounding.
            (n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0).then_some(n as i64)
        })
    }

    /// The items of an array.
    #[must_use]
    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Self::Array(items) => Some(items),
            Self::Null | Self::Bool(_) | Self::Number(_) | Self::String(_) | Self::Object(_) => {
                None
            }
        }
    }

    /// The members of an object.
    #[must_use]
    pub fn as_object(&self) -> Option<&[(String, Value)]> {
        match self {
            Self::Object(members) => Some(members),
            Self::Null | Self::Bool(_) | Self::Number(_) | Self::String(_) | Self::Array(_) => None,
        }
    }
}

/// What is wrong with a text, and where.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error {
    /// The byte at which it shows.
    pub at: usize,
    /// What is wrong.
    pub why: &'static str,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at byte {}", self.why, self.at)
    }
}

impl std::error::Error for Error {}

/// Reads one value that is all of `text`.
///
/// # Errors
/// If the text is not JSON as RFC 8259 has it, or nests too deeply, or holds too many values.
pub fn parse(text: &[u8]) -> Result<Value, Error> {
    let text = std::str::from_utf8(text).map_err(|e| Error {
        at: e.valid_up_to(),
        why: "not UTF-8",
    })?;
    let mut reader = Reader {
        text,
        at: 0,
        values: 0,
    };
    reader.space();
    let value = reader.value(0)?;
    reader.space();
    if reader.at < text.len() {
        return reader.fail("more than one value");
    }
    Ok(value)
}

struct Reader<'a> {
    text: &'a str,
    at: usize,
    values: u32,
}

impl Reader<'_> {
    fn fail<T>(&self, why: &'static str) -> Result<T, Error> {
        Err(Error { at: self.at, why })
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    /// Takes `byte` if it comes next.
    fn take(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        self.at += usize::from(found);
        found
    }

    fn word(&mut self, word: &str, value: Value) -> Result<Value, Error> {
        if !self.text[self.at..].starts_with(word) {
            return self.fail("not a value");
        }
        self.at += word.len();
        Ok(value)
    }

    fn value(&mut self, depth: u32) -> Result<Value, Error> {
        self.values += 1;
        if self.values > VALUES {
            return self.fail("too many values");
        }
        match self.peek() {
            Some(b'"') => Ok(Value::String(self.string()?)),
            Some(b'{') => self.object(depth),
            Some(b'[') => self.array(depth),
            Some(b't') => self.word("true", Value::Bool(true)),
            Some(b'f') => self.word("false", Value::Bool(false)),
            Some(b'n') => self.word("null", Value::Null),
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => self.fail("a value is expected"),
        }
    }

    fn object(&mut self, depth: u32) -> Result<Value, Error> {
        if depth >= DEPTH {
            return self.fail("nested too deeply");
        }
        self.at += 1;
        let mut members = Vec::new();
        self.space();
        if self.take(b'}') {
            return Ok(Value::Object(members));
        }
        loop {
            self.space();
            if self.peek() != Some(b'"') {
                return self.fail("a name is expected");
            }
            let name = self.string()?;
            self.space();
            if !self.take(b':') {
                return self.fail("a colon is expected");
            }
            self.space();
            members.push((name, self.value(depth + 1)?));
            self.space();
            if self.take(b'}') {
                return Ok(Value::Object(members));
            }
            if !self.take(b',') {
                return self.fail("a comma or a brace is expected");
            }
        }
    }

    fn array(&mut self, depth: u32) -> Result<Value, Error> {
        if depth >= DEPTH {
            return self.fail("nested too deeply");
        }
        self.at += 1;
        let mut items = Vec::new();
        self.space();
        if self.take(b']') {
            return Ok(Value::Array(items));
        }
        loop {
            self.space();
            items.push(self.value(depth + 1)?);
            self.space();
            if self.take(b']') {
                return Ok(Value::Array(items));
            }
            if !self.take(b',') {
                return self.fail("a comma or a bracket is expected");
            }
        }
    }

    fn digits(&mut self) -> bool {
        let from = self.at;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        self.at > from
    }

    fn number(&mut self) -> Result<Value, Error> {
        let from = self.at;
        self.take(b'-');
        // No leading zeros.
        if !self.take(b'0') && !self.digits() {
            return self.fail("a digit is expected");
        }
        if self.take(b'.') && !self.digits() {
            return self.fail("a digit is expected");
        }
        if self.take(b'e') || self.take(b'E') {
            if !self.take(b'+') {
                self.take(b'-');
            }
            if !self.digits() {
                return self.fail("a digit is expected");
            }
        }
        Ok(Value::Number(self.text[from..self.at].to_owned()))
    }

    fn string(&mut self) -> Result<String, Error> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let rest = &self.text.as_bytes()[self.at..];
            let plain = rest
                .iter()
                .position(|b| matches!(b, b'"' | b'\\' | 0..=0x1f));
            let Some(plain) = plain else {
                return self.fail("a string without end");
            };
            // Whatever stops a run is ASCII, so it ends between characters.
            out.push_str(&self.text[self.at..self.at + plain]);
            self.at += plain;
            match self.peek() {
                Some(b'"') => {
                    self.at += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.at += 1;
                    out.push(self.escaped()?);
                }
                _ => return self.fail("a control character in a string"),
            }
        }
    }

    /// The character after a backslash.
    fn escaped(&mut self) -> Result<char, Error> {
        let Some(c) = self.peek() else {
            return self.fail("a string without end");
        };
        self.at += 1;
        Ok(match c {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => return self.unicode(),
            _ => return self.fail("an unknown escape"),
        })
    }

    fn hex4(&mut self) -> Result<u32, Error> {
        let digits = self.text.get(self.at..self.at + 4);
        let digits = digits.filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit()));
        let Some(code) = digits.and_then(|d| u32::from_str_radix(d, 16).ok()) else {
            return self.fail("four hexadecimal digits are expected");
        };
        self.at += 4;
        Ok(code)
    }

    /// What follows `\u`, with the second half of a pair where one is needed.
    fn unicode(&mut self) -> Result<char, Error> {
        let mut code = self.hex4()?;
        if (0xd800..0xdc00).contains(&code) && self.text[self.at..].starts_with("\\u") {
            self.at += 2;
            let low = self.hex4()?;
            if !(0xdc00..0xe000).contains(&low) {
                return self.fail("half of a surrogate pair");
            }
            code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
        }
        match char::from_u32(code) {
            Some(c) => Ok(c),
            None => self.fail("half of a surrogate pair"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Value, &'static str> {
        parse(text.as_bytes()).map_err(|e| e.why)
    }

    #[test]
    fn values_of_every_kind_are_read() {
        let value = read(r#" {"a": [1, -2.5e+1, true, false, null, {}, []], "b": "x\n\"\\\/\u00e9\ud83d\ude00", "a": 3} "#).unwrap();
        assert_eq!(
            value.get("a").and_then(Value::as_i64),
            Some(3),
            "the last one counts"
        );
        assert_eq!(
            value.get("b").and_then(Value::as_str),
            Some("x\n\"\\/\u{e9}\u{1f600}")
        );
        assert_eq!(value.get("c"), None);
        let number = |text| read(text).unwrap().as_i64();
        assert_eq!(number("60.0"), Some(60));
        assert_eq!(number("6e1"), Some(60));
        assert_eq!(number("-9223372036854775808"), Some(i64::MIN));
        assert_eq!(number("1.5"), None);
        assert_eq!(number("1e300"), None);
        assert_eq!(read("true").unwrap().as_bool(), Some(true));
        assert_eq!(read("[2]").unwrap().as_array().map(<[_]>::len), Some(1));
    }

    #[test]
    fn what_is_not_json_is_refused() {
        for (text, why) in [
            ("", "a value is expected"),
            ("{", "a name is expected"),
            ("{\"a\" 1}", "a colon is expected"),
            ("{\"a\":1 \"b\":2}", "a comma or a brace is expected"),
            ("[1 2]", "a comma or a bracket is expected"),
            ("[1,]", "a value is expected"),
            ("01", "more than one value"),
            ("1.", "a digit is expected"),
            ("-", "a digit is expected"),
            ("1e+", "a digit is expected"),
            ("nul", "not a value"),
            ("\"abc", "a string without end"),
            ("\"\t\"", "a control character in a string"),
            (r#""\x""#, "an unknown escape"),
            (r#""\u12""#, "four hexadecimal digits are expected"),
            (r#""\ud800""#, "half of a surrogate pair"),
            (r#""\ud800\u0041""#, "half of a surrogate pair"),
            (r#""\udc00""#, "half of a surrogate pair"),
            ("{} {}", "more than one value"),
        ] {
            assert_eq!(read(text), Err(why), "{text:?}");
        }
        assert_eq!(parse(b"\"\xff\"").map_err(|e| e.why), Err("not UTF-8"));
    }

    #[test]
    fn depth_and_size_are_bounded() {
        let nested = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        assert!(read(&nested(DEPTH as usize)).is_ok());
        assert_eq!(read(&nested(DEPTH as usize + 1)), Err("nested too deeply"));
        // Deep enough to overflow a stack without the limit.
        assert_eq!(read(&"[".repeat(1 << 22)), Err("nested too deeply"));
        assert_eq!(read(&"{\"a\":".repeat(1 << 22)), Err("nested too deeply"));
        let many = format!("[{}0]", "0,".repeat(VALUES as usize));
        assert_eq!(read(&many), Err("too many values"));
        let fine = format!("[{}0]", "0,".repeat(VALUES as usize - 2));
        assert!(read(&fine).is_ok());
    }
}
