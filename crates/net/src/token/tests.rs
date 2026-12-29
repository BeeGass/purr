use super::*;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

#[test]
fn hmac_is_that_of_the_published_examples() {
    // RFC 4231, test cases 1, 2, 3, 4, 6 and 7.
    let cases: [(Vec<u8>, Vec<u8>, &str); 6] = [
        (
            vec![0x0b; 20],
            b"Hi There".to_vec(),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        ),
        (
            b"Jefe".to_vec(),
            b"what do ya want for nothing?".to_vec(),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
        ),
        (
            vec![0xaa; 20],
            vec![0xdd; 50],
            "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe",
        ),
        (
            (1..=25).collect(),
            vec![0xcd; 50],
            "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b",
        ),
        (
            vec![0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First".to_vec(),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
        ),
        (
            vec![0xaa; 131],
            b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm.".to_vec(),
            "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2",
        ),
    ];
    for (key, data, expected) in cases {
        assert_eq!(hex(&hmac(&key, &data)), expected);
    }
}

#[test]
fn base64url_goes_there_and_back() {
    // RFC 4648 section 10, without its padding, and the two characters that differ.
    for (plain, coded) in [
        ("", ""),
        ("f", "Zg"),
        ("fo", "Zm8"),
        ("foo", "Zm9v"),
        ("foob", "Zm9vYg"),
        ("fooba", "Zm9vYmE"),
        ("foobar", "Zm9vYmFy"),
    ] {
        assert_eq!(encode(plain.as_bytes()), coded);
        assert_eq!(decode(coded), Some(plain.as_bytes().to_vec()));
    }
    assert_eq!(encode(&[0xfb, 0xff]), "-_8");
    assert_eq!(decode("-_8"), Some(vec![0xfb, 0xff]));
    for wrong in ["Zg==", "Z", "Zm9vY", "Zh", "Zm9", "a b", "+/8", "Zg\n"] {
        assert_eq!(decode(wrong), None, "{wrong:?}");
    }
    for length in 0..100 {
        let data: Vec<u8> = (0..length).map(|i| (i * 37 + 11) as u8).collect();
        assert_eq!(decode(&encode(&data)), Some(data));
    }
}

const KEY: &[u8] = b"a key of thirty-two bytes or more";

fn claims() -> Claims {
    Claims {
        sun: "alice".into(),
        iat: 1000,
        exp: 2800,
        scope: None,
    }
}

#[test]
fn a_token_says_what_was_signed() {
    let token = sign(KEY, &claims());
    assert_eq!(verify(KEY, &token, 1000), Ok(claims()));
    assert_eq!(peek(&token), Some(claims()));
    let scoped = Claims {
        sun: "a \"b\"\\\n".into(),
        scope: Some("fix/tester".into()),
        ..claims()
    };
    let token = sign(KEY, &scoped);
    assert_eq!(verify(KEY, &token, 1001), Ok(scoped));
    // Written as Slurm 25.11 writes it: the header and the claims in this order.
    let plain = sign(KEY, &claims());
    let parts: Vec<&str> = plain.split('.').collect();
    assert_eq!(parts[0], "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9");
    assert_eq!(
        decode(parts[1]).as_deref(),
        Some(&br#"{"exp":2800,"iat":1000,"sun":"alice"}"#[..])
    );
}

/// A token with any header and payload, signed with the right key.
fn made(header: &str, payload: &str) -> String {
    let mut token = format!(
        "{}.{}",
        encode(header.as_bytes()),
        encode(payload.as_bytes())
    );
    let signature = encode(&hmac(KEY, token.as_bytes()));
    token.push('.');
    token.push_str(&signature);
    token
}

const HEADER: &str = r#"{"alg":"HS256","typ":"JWT"}"#;

#[test]
fn what_is_not_ours_or_no_longer_valid_is_refused() {
    let good = sign(KEY, &claims());
    let at = |token: &str, now| verify(KEY, token, now).unwrap_err();
    assert_eq!(at(&good, 2800), Refusal::Expired);
    assert_eq!(at(&good, i64::MAX), Refusal::Expired);
    assert_eq!(
        verify(b"another key altogether, as long", &good, 1000),
        Err(Refusal::Signature)
    );
    // Any change to what is signed, and to the signature.
    for i in 0..good.len() {
        if good.as_bytes()[i] == b'.' {
            continue;
        }
        let mut changed = good.clone().into_bytes();
        changed[i] = if changed[i] == b'A' { b'B' } else { b'A' };
        let changed = String::from_utf8(changed).unwrap();
        assert!(verify(KEY, &changed, 1000).is_err(), "{changed}");
    }
    let mut parts = good.split('.');
    let (header, payload) = (parts.next().unwrap(), parts.next().unwrap());
    for none in [
        format!("{header}.{payload}."),
        format!("{}.{payload}.", encode(br#"{"alg":"none"}"#)),
        format!("{header}.{payload}"),
        format!("{good}."),
        format!("{good}.x"),
        String::new(),
        "...".into(),
        "a.b.c".into(),
    ] {
        assert!(verify(KEY, &none, 1000).is_err(), "{none:?}");
    }
    // Signed rightly, and still not to be believed.
    let payload = r#"{"exp":2800,"iat":1000,"sun":"alice"}"#;
    for header in [
        r#"{"alg":"HS512","typ":"JWT"}"#,
        r#"{"alg":"none"}"#,
        r#"{"typ":"JWT"}"#,
        r#"{"alg":"HS256","crit":["exp"]}"#,
    ] {
        assert_eq!(
            at(&made(header, payload), 1000),
            Refusal::Algorithm,
            "{header}"
        );
    }
    assert_eq!(at(&made("[]", payload), 1000), Refusal::Malformed);
    for payload in [
        "{}",
        r#"{"iat":1000,"sun":"a"}"#,
        r#"{"exp":2800,"sun":"a"}"#,
        r#"{"exp":2800,"iat":1000}"#,
        r#"{"exp":2800,"iat":1000,"sun":""}"#,
        r#"{"exp":2800,"iat":1000,"sun":7}"#,
        r#"{"exp":"2800","iat":1000,"sun":"a"}"#,
        r#"{"exp":2800,"iat":1000,"sun":"a","purr_scope":7}"#,
        r#"{"exp":2800,"iat":1000,"sun":"a","purr_scope":null}"#,
    ] {
        assert_eq!(
            at(&made(HEADER, payload), 1000),
            Refusal::Claim,
            "{payload}"
        );
    }
    assert_eq!(at(&made(HEADER, "[1]"), 1000), Refusal::Malformed);
    let later = made(HEADER, r#"{"exp":2800,"iat":1000,"sun":"a","nbf":1500}"#);
    assert_eq!(at(&later, 1499), Refusal::NotYet);
    assert!(verify(KEY, &later, 1500).is_ok());
}

#[test]
fn a_user_may_be_named_username_and_times_may_have_fractions() {
    let token = made(HEADER, r#"{"exp":2800.9,"iat":1000.5,"username":"bob"}"#);
    let said = verify(KEY, &token, 1000).unwrap();
    assert_eq!((said.sun.as_str(), said.iat, said.exp), ("bob", 1000, 2800));
}

#[test]
fn an_endless_text_is_no_token() {
    let long = "a".repeat(LONGEST + 1);
    assert_eq!(verify(KEY, &long, 0), Err(Refusal::Malformed));
    assert_eq!(peek(&long), None);
}
