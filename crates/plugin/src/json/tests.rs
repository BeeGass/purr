use super::*;

fn round(text: &str) -> String {
    Value::parse(text).unwrap().to_string()
}

#[test]
fn values_are_written_as_they_are_read() {
    for text in [
        "null",
        "true",
        "false",
        "0",
        "-17",
        "9223372036854775807",
        "1.5",
        "-2e300",
        r#""""#,
        r#""a b/c é 中""#,
        "[]",
        "{}",
        r#"[1,"two",[null,{"three":3}]]"#,
        r#"{"b":1,"a":2}"#,
    ] {
        assert_eq!(round(text), text);
    }
    assert_eq!(round(" { \"a\" : [ 1 , 2 ] }\r\n"), r#"{"a":[1,2]}"#);
}

#[test]
fn escapes_are_read_and_quotes_are_always_escaped() {
    let value = Value::parse(r#""\" \\ \/ \b\f\n\r\t \u0041 \ud83d\ude00""#).unwrap();
    assert_eq!(value.as_str(), Some("\" \\ / \u{8}\u{c}\n\r\t A \u{1f600}"));
    let written = Value::from("say \"a\":null\n\u{1}").to_string();
    assert_eq!(written, r#""say \"a\":null\n\u0001""#);
    // What a user wrote cannot pass for a member.
    assert!(!written.contains(r#""a":null"#));
}

#[test]
fn what_is_not_json_is_refused() {
    for text in [
        "",
        "nul",
        "01",
        "1.",
        ".5",
        "+1",
        "1e",
        "\"a",
        "\"\u{1}\"",
        "\"\\x\"",
        "\"\\u12g4\"",
        "\"\\ud800\"",
        "\"\\udc00\"",
        "[1,]",
        "[1 2]",
        "{a:1}",
        "{\"a\"1}",
        "{\"a\":1,}",
        "{\"a\":1,\"a\":2}",
        "{} {}",
        "{\"refuse\":\"no\"}x",
    ] {
        assert!(Value::parse(text).is_err(), "{text:?}");
    }
    let deep = "[".repeat(100_000);
    assert!(Value::parse(&deep).unwrap_err().contains("deeply"));
}

#[test]
fn numbers_that_do_not_fit_are_floats() {
    assert_eq!(Value::parse("18446744073709551615").unwrap(), {
        Value::Float(u64::MAX as f64)
    });
    assert_eq!(Value::from(u64::MAX), Value::Float(u64::MAX as f64));
    assert_eq!(Value::Float(f64::NAN).to_string(), "null");
}

#[test]
fn members_are_found() {
    let value = Value::parse(r#"{"a":true,"b":[1],"c":"d"}"#).unwrap();
    assert_eq!(value.get("a").and_then(Value::as_bool), Some(true));
    assert_eq!(
        value.get("b").and_then(Value::as_array).map(<[_]>::len),
        Some(1)
    );
    assert_eq!(value.get("c").and_then(Value::as_str), Some("d"));
    assert_eq!(value.get("e"), None);
    assert_eq!(Value::Null.get("a"), None);
}
