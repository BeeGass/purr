//! Pure-safe-Rust YAML content negotiation, JSON-to-YAML serialization, and bounded YAML
//! request-body parsing for `slurmrestd` (`purr rest`).

use std::fmt::Write as _;

use purr_net::json::{self, Value};

use super::reply::Failure;

/// Maximum nesting depth permitted when decoding YAML request bodies.
const MAX_DEPTH: usize = 64;
/// Maximum number of scalar/container nodes permitted in a YAML request body.
const MAX_VALUES: usize = 1 << 16;

/// Negotiated REST serialization format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Format {
    /// `application/json` (default).
    Json,
    /// `application/x-yaml`.
    Yaml,
}

impl Format {
    /// HTTP `Content-Type` header value for this format.
    pub(super) const fn content_type(self) -> &'static str {
        match self {
            Self::Json => "application/json",
            Self::Yaml => "application/x-yaml",
        }
    }
}

/// True when `header` identifies a YAML media type (`application/x-yaml`, `text/yaml`, or
/// `application/yaml`).
pub(super) fn is_yaml_content_type(header: Option<&str>) -> bool {
    let Some(raw) = header else {
        return false;
    };
    let media = raw.split(';').next().unwrap_or(raw).trim();
    media.eq_ignore_ascii_case("application/x-yaml")
        || media.eq_ignore_ascii_case("text/yaml")
        || media.eq_ignore_ascii_case("application/yaml")
}

/// Parse an HTTP `q=` weight in `[0.0, 1.0]`, defaulting to `1.0` when absent.
fn media_weight(params: std::str::Split<'_, char>) -> f32 {
    for param in params {
        if let Some((name, val)) = param.split_once('=')
            && name.trim().eq_ignore_ascii_case("q")
        {
            return val
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|q| (0.0..=1.0).contains(q))
                .unwrap_or(0.0);
        }
    }
    1.0
}

/// Select JSON or YAML from optional `?format=` query parameter and HTTP `Accept` header.
/// Query parameter `?format=yaml|json` takes precedence over `Accept`.
pub(super) fn negotiate(
    accept: Option<&str>,
    query_format: Option<&str>,
) -> Result<Format, Failure> {
    if let Some(raw) = query_format {
        let lower = raw.trim().to_ascii_lowercase();
        return match lower.as_str() {
            "yaml" | "x-yaml" | "yml" => Ok(Format::Yaml),
            "json" => Ok(Format::Json),
            _ => Err(Failure::bad(format!("unsupported response format '{raw}'"))),
        };
    }

    let Some(accept) = accept else {
        return Ok(Format::Json);
    };
    let mut best_yaml = -1.0_f32;
    let mut best_json = -1.0_f32;
    for entry in accept.split(',') {
        let mut parts = entry.split(';');
        let media = parts.next().unwrap_or("").trim();
        let q = media_weight(parts);
        if media.eq_ignore_ascii_case("application/x-yaml")
            || media.eq_ignore_ascii_case("text/yaml")
            || media.eq_ignore_ascii_case("application/yaml")
        {
            best_yaml = best_yaml.max(q);
        } else if media.eq_ignore_ascii_case("application/json") {
            best_json = best_json.max(q);
        }
    }
    if best_yaml > 0.0 && best_yaml > best_json {
        Ok(Format::Yaml)
    } else {
        Ok(Format::Json)
    }
}

/// Serialize a JSON document string as a YAML 1.2 block document starting with `---`.
pub(super) fn json_to_yaml(json_text: &str) -> Result<String, json::Error> {
    let value = json::parse(json_text.as_bytes())?;
    let mut out = String::with_capacity(json_text.len() + 16);
    out.push_str("---\n");
    write_value(&mut out, &value, 0, true);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

fn looks_numeric(s: &str) -> bool {
    if s.parse::<f64>().is_ok() || s.parse::<i64>().is_ok() {
        return true;
    }
    let body = s.strip_prefix(['+', '-']).unwrap_or(s);
    body.starts_with("0x")
        || body.starts_with("0X")
        || body.starts_with("0o")
        || body.starts_with("0O")
        || body.starts_with("0b")
        || body.starts_with("0B")
}

fn needs_quoting(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if s.starts_with(|c: char| c.is_whitespace()) || s.ends_with(|c: char| c.is_whitespace()) {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "true"
            | "false"
            | "null"
            | "~"
            | "yes"
            | "no"
            | "on"
            | "off"
            | "y"
            | "n"
            | ".inf"
            | "+.inf"
            | "-.inf"
            | ".nan"
    ) {
        return true;
    }
    if looks_numeric(s) {
        return true;
    }
    if s.starts_with([
        '-', '?', ':', ',', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"', '%', '@',
        '`',
    ]) {
        return true;
    }
    if s.contains(':') || s.contains(" #") {
        return true;
    }
    s.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\n' | '\r' | '\t' | ',' | '[' | ']' | '{' | '}' | '"' | '\'' | '\\'
            )
    })
}

fn write_scalar(out: &mut String, s: &str) {
    if !needs_quoting(s) {
        out.push_str(s);
        return;
    }
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_indent(out: &mut String, spaces: usize) {
    for _ in 0..spaces {
        out.push(' ');
    }
}

fn is_inline(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(members) => members.is_empty(),
    }
}

fn write_value(out: &mut String, value: &Value, indent: usize, at_line_start: bool) {
    match value {
        Value::Null => {
            if at_line_start {
                push_indent(out, indent);
            }
            out.push_str("null\n");
        }
        Value::Bool(b) => {
            if at_line_start {
                push_indent(out, indent);
            }
            out.push_str(if *b { "true\n" } else { "false\n" });
        }
        Value::Number(n) => {
            if at_line_start {
                push_indent(out, indent);
            }
            out.push_str(n);
            out.push('\n');
        }
        Value::String(s) => {
            if at_line_start {
                push_indent(out, indent);
            }
            write_scalar(out, s);
            out.push('\n');
        }
        Value::Array(items) if items.is_empty() => {
            if at_line_start {
                push_indent(out, indent);
            }
            out.push_str("[]\n");
        }
        Value::Array(items) => {
            for item in items {
                push_indent(out, indent);
                if is_inline(item) {
                    out.push_str("- ");
                    write_value(out, item, indent + 2, false);
                } else if let Value::Object(members) = item {
                    out.push_str("- ");
                    write_mapping(out, members, indent + 2, true);
                } else {
                    out.push_str("-\n");
                    write_value(out, item, indent + 2, true);
                }
            }
        }
        Value::Object(members) if members.is_empty() => {
            if at_line_start {
                push_indent(out, indent);
            }
            out.push_str("{}\n");
        }
        Value::Object(members) => {
            write_mapping(out, members, indent, !at_line_start);
        }
    }
}

fn write_mapping(out: &mut String, members: &[(String, Value)], indent: usize, first_inline: bool) {
    for (idx, (key, val)) in members.iter().enumerate() {
        if idx > 0 || !first_inline {
            push_indent(out, indent);
        }
        write_scalar(out, key);
        if is_inline(val) {
            out.push_str(": ");
            write_value(out, val, indent + 2, false);
        } else {
            out.push_str(":\n");
            write_value(out, val, indent + 2, true);
        }
    }
}

/// Bounded YAML block/JSON request-body parser returning a [`Value`].
pub(super) fn parse_yaml(input: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(input).map_err(|e| format!("body is not UTF-8: {e}"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("empty YAML body".to_owned());
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return json::parse(trimmed.as_bytes()).map_err(|e| format!("invalid YAML/JSON flow: {e}"));
    }

    let mut lines = Vec::new();
    for raw in text.lines() {
        let stripped = strip_comment(raw);
        let t = stripped.trim();
        if t.is_empty() || t == "---" {
            continue;
        }
        if t == "..." {
            break;
        }
        let indent = stripped.bytes().take_while(|&b| b == b' ').count();
        if stripped.as_bytes().get(indent) == Some(&b'\t') {
            return Err("tabs are not allowed for YAML indentation".to_owned());
        }
        lines.push((indent, t));
    }
    if lines.is_empty() {
        return Err("empty YAML document".to_owned());
    }
    let mut parser = YamlParser {
        lines: &lines,
        pos: 0,
        values: 0,
    };
    let val = parser.parse_node(lines[0].0, 0)?;
    if parser.pos != parser.lines.len() {
        return Err("unexpected trailing YAML content".to_owned());
    }
    Ok(val)
}

/// Strip an unquoted `#` comment suffix from one YAML line.
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let bytes = line.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        match quote {
            Some(b'"') if escaped => escaped = false,
            Some(b'"') if b == b'\\' => escaped = true,
            Some(q) if b == q => quote = None,
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'#' && (idx == 0 || bytes[idx - 1].is_ascii_whitespace()) => {
                return &line[..idx];
            }
            Some(_) | None => {}
        }
    }
    line
}

/// Split a YAML mapping entry `key: value` outside quotes.
fn split_mapping(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    for (idx, &b) in bytes.iter().enumerate() {
        match quote {
            Some(b'"') if escaped => escaped = false,
            Some(b'"') if b == b'\\' => escaped = true,
            Some(q) if b == q => quote = None,
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b':' => {
                let next = bytes.get(idx + 1).copied();
                if next.is_none_or(|c| c == b' ' || c == b'\t') {
                    let key = line[..idx].trim();
                    let rest = line[idx + 1..].trim();
                    return Some((key, rest));
                }
            }
            Some(_) | None => {}
        }
    }
    None
}

fn parse_scalar(raw: &str) -> Result<Value, String> {
    if raw.starts_with('{') || raw.starts_with('[') {
        return json::parse(raw.as_bytes()).map_err(|e| format!("invalid YAML flow value: {e}"));
    }
    if raw.starts_with('"') {
        return json::parse(raw.as_bytes()).map_err(|e| format!("invalid YAML quoted string: {e}"));
    }
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Ok(Value::String(inner.replace("''", "'")));
    }
    if matches!(raw, "null" | "NULL" | "Null" | "~" | "") {
        Ok(Value::Null)
    } else if matches!(raw, "true" | "TRUE" | "True") {
        Ok(Value::Bool(true))
    } else if matches!(raw, "false" | "FALSE" | "False") {
        Ok(Value::Bool(false))
    } else if raw.parse::<i64>().is_ok() || raw.parse::<f64>().is_ok_and(f64::is_finite) {
        Ok(Value::Number(raw.to_owned()))
    } else {
        Ok(Value::String(raw.to_owned()))
    }
}

fn parse_key(raw: &str) -> Result<String, String> {
    match parse_scalar(raw)? {
        Value::String(s) => Ok(s),
        Value::Number(n) => Ok(n),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Null => Ok("null".to_owned()),
        Value::Array(_) | Value::Object(_) => Err("YAML mapping key must be scalar".to_owned()),
    }
}

struct YamlParser<'a> {
    lines: &'a [(usize, &'a str)],
    pos: usize,
    values: usize,
}

impl YamlParser<'_> {
    fn bump(&mut self) -> Result<(), String> {
        self.values += 1;
        if self.values > MAX_VALUES {
            return Err("YAML body exceeds maximum value count".to_owned());
        }
        Ok(())
    }

    fn parse_node(&mut self, min_indent: usize, depth: usize) -> Result<Value, String> {
        if depth >= MAX_DEPTH {
            return Err("YAML body nested too deeply".to_owned());
        }
        self.bump()?;
        let Some(&(indent, text)) = self.lines.get(self.pos) else {
            return Ok(Value::Null);
        };
        if indent < min_indent {
            return Ok(Value::Null);
        }
        if text == "-" || text.starts_with("- ") {
            return self.parse_sequence(indent, depth + 1);
        }
        if split_mapping(text).is_some() {
            return self.parse_mapping(indent, depth + 1);
        }
        self.pos += 1;
        parse_scalar(text)
    }

    fn parse_sequence(&mut self, seq_indent: usize, depth: usize) -> Result<Value, String> {
        let mut items = Vec::new();
        while let Some(&(indent, text)) = self.lines.get(self.pos) {
            if indent != seq_indent {
                break;
            }
            let rest = if text == "-" {
                ""
            } else if let Some(after) = text.strip_prefix("- ") {
                after.trim()
            } else {
                break;
            };
            self.bump()?;
            self.pos += 1;
            if rest.is_empty() {
                let next_indent = self.lines.get(self.pos).map_or(0, |l| l.0);
                if next_indent > seq_indent {
                    items.push(self.parse_node(next_indent, depth)?);
                } else {
                    items.push(Value::Null);
                }
            } else if let Some((k_raw, v_raw)) = split_mapping(rest) {
                let key = parse_key(k_raw)?;
                let mut members = Vec::new();
                let val = if v_raw.is_empty() {
                    let next_indent = self.lines.get(self.pos).map_or(0, |l| l.0);
                    if next_indent > seq_indent {
                        self.parse_node(next_indent, depth + 1)?
                    } else {
                        Value::Null
                    }
                } else {
                    parse_scalar(v_raw)?
                };
                members.push((key, val));
                let cont_indent = seq_indent + 2;
                if let Some(&(ci, ct)) = self.lines.get(self.pos)
                    && ci >= cont_indent
                    && split_mapping(ct).is_some()
                {
                    let extra = self.parse_mapping(ci, depth + 1)?;
                    if let Value::Object(extra_members) = extra {
                        members.extend(extra_members);
                    }
                }
                items.push(Value::Object(members));
            } else {
                items.push(parse_scalar(rest)?);
            }
        }
        Ok(Value::Array(items))
    }

    fn parse_mapping(&mut self, map_indent: usize, depth: usize) -> Result<Value, String> {
        let mut members = Vec::new();
        while let Some(&(indent, text)) = self.lines.get(self.pos) {
            if indent != map_indent {
                break;
            }
            let Some((k_raw, v_raw)) = split_mapping(text) else {
                break;
            };
            self.bump()?;
            let key = parse_key(k_raw)?;
            self.pos += 1;
            let val = if v_raw.is_empty() {
                let next_indent = self.lines.get(self.pos).map_or(0, |l| l.0);
                if next_indent > map_indent {
                    self.parse_node(next_indent, depth)?
                } else if self.lines.get(self.pos).is_some_and(|&(ni, nt)| {
                    ni == map_indent && (nt == "-" || nt.starts_with("- "))
                }) {
                    self.parse_sequence(map_indent, depth)?
                } else {
                    Value::Null
                }
            } else {
                parse_scalar(v_raw)?
            };
            members.push((key, val));
        }
        Ok(Value::Object(members))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation_respects_query_param_and_accept_weights() {
        assert_eq!(negotiate(None, None).unwrap(), Format::Json);
        assert_eq!(
            negotiate(Some("application/x-yaml"), None).unwrap(),
            Format::Yaml
        );
        assert_eq!(negotiate(Some("text/yaml"), None).unwrap(), Format::Yaml);
        assert_eq!(
            negotiate(Some("application/json, application/x-yaml;q=0.5"), None).unwrap(),
            Format::Json
        );
        assert_eq!(
            negotiate(
                Some("application/json;q=0.2, application/x-yaml;q=0.9"),
                None
            )
            .unwrap(),
            Format::Yaml
        );
        assert_eq!(
            negotiate(Some("application/json"), Some("yaml")).unwrap(),
            Format::Yaml
        );
        assert_eq!(
            negotiate(Some("application/x-yaml"), Some("json")).unwrap(),
            Format::Json
        );
        assert!(negotiate(None, Some("xml")).is_err());
    }

    #[test]
    fn json_to_yaml_quotes_reserved_scalars_and_handles_empty_containers() {
        let input = r#"{
  "flag": true,
  "word_bool": "true",
  "word_null": "null",
  "word_num": "42",
  "colon": "a: b",
  "multiline": "x\ny",
  "empty_str": "",
  "empty_arr": [],
  "empty_obj": {},
  "accounts": [
    {"name": "root", "count": 1},
    {"name": "lab:1", "count": 2}
  ]
}"#;
        let yaml = json_to_yaml(input).unwrap();
        assert!(yaml.starts_with("---\n"));
        assert!(yaml.contains("flag: true\n"));
        assert!(yaml.contains("word_bool: \"true\"\n"));
        assert!(yaml.contains("word_null: \"null\"\n"));
        assert!(yaml.contains("word_num: \"42\"\n"));
        assert!(yaml.contains("colon: \"a: b\"\n"));
        assert!(yaml.contains("multiline: \"x\\ny\"\n"));
        assert!(yaml.contains("empty_str: \"\"\n"));
        assert!(yaml.contains("empty_arr: []\n"));
        assert!(yaml.contains("empty_obj: {}\n"));
        assert!(yaml.contains("accounts:\n  - name: root\n    count: 1\n"));
        assert!(yaml.contains("  - name: \"lab:1\"\n    count: 2\n"));
    }

    #[test]
    fn parse_yaml_decodes_block_requests_and_rejects_bad_indent() {
        let body = b"---\naccounts:\n  - name: enterprise\n    description: \"R&D Team\"\n    parent: root\n";
        let val = parse_yaml(body).unwrap();
        let accts = val.get("accounts").unwrap().as_array().unwrap();
        assert_eq!(accts.len(), 1);
        assert_eq!(
            accts[0].get("name").and_then(Value::as_str),
            Some("enterprise")
        );
        assert_eq!(
            accts[0].get("description").and_then(Value::as_str),
            Some("R&D Team")
        );
        assert_eq!(accts[0].get("parent").and_then(Value::as_str), Some("root"));
        assert!(parse_yaml(b"accounts:\n\t- name: bad\n").is_err());
    }
}
