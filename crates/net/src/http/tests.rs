use super::*;

/// Reads requests as the server does, until the text is used up or one is wrong.
fn read(text: &[u8]) -> (Vec<(Head, Vec<u8>)>, Option<Error>) {
    let mut reader = text;
    let mut all = Vec::new();
    loop {
        let head = match read_head(&mut reader, 4096) {
            Ok(head) => head,
            Err(Error::Closed) => return (all, None),
            Err(e) => return (all, Some(e)),
        };
        let body = head
            .framing()
            .and_then(|framing| read_body(&mut reader, framing, 1024));
        match body {
            Ok(body) => all.push((head, body)),
            Err(e) => return (all, Some(e)),
        }
    }
}

fn one(text: &str) -> (Head, Vec<u8>) {
    let (mut all, error) = read(text.as_bytes());
    assert!(error.is_none(), "{text:?}: {error:?}");
    assert_eq!(all.len(), 1, "{text:?}");
    all.remove(0)
}

fn refused(text: &str) -> u16 {
    match read(text.as_bytes()).1 {
        Some(Error::Bad(_)) => 400,
        Some(Error::TooLarge { head: true }) => 431,
        Some(Error::TooLarge { head: false }) => 413,
        Some(Error::Unsupported { status, .. }) => status,
        other => panic!("{text:?}: {other:?}"),
    }
}

#[test]
fn requests_are_read_one_after_the_other() {
    let text = "GET /a?b=1 HTTP/1.1\r\nHost: x\r\nX-Thing:  v w \r\n\r\n\
                POST /c HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc\r\n\
                POST /d HTTP/1.0\r\nContent-Length: 0\r\n\r\n";
    let (all, error) = read(text.as_bytes());
    assert!(error.is_none(), "{error:?}");
    let heads: Vec<_> = all.iter().map(|r| (&*r.0.method, &*r.0.target)).collect();
    assert_eq!(heads, [("GET", "/a?b=1"), ("POST", "/c"), ("POST", "/d")]);
    assert_eq!(all[0].0.field("x-thing"), Some("v w"));
    assert_eq!(all[0].0.field("host"), Some("x"));
    assert_eq!(all[1].1, b"abc");
    assert!(all[0].0.keep_alive() && !all[2].0.keep_alive());
    let closing = one("GET / HTTP/1.1\r\nConnection: Keep-Alive, close\r\n\r\n").0;
    assert!(!closing.keep_alive());
    let kept = one("GET / HTTP/1.0\r\nconnection: keep-alive\r\n\r\n").0;
    assert!(kept.keep_alive());
}

#[test]
fn chunks_are_put_together() {
    let text = "POST /a HTTP/1.1\r\nTransfer-Encoding: Chunked\r\n\r\n\
                3\r\nabc\r\nA;x=y\r\n0123456789\r\n0\r\nX-Trailer: 1\r\n\r\n";
    assert_eq!(one(text).1, b"abc0123456789");
    let head = "POST /a HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
    for (chunks, status) in [
        ("3\r\nab\r\n0\r\n\r\n", 400),
        ("3\r\nabcd\r\n0\r\n\r\n", 400),
        ("x\r\n", 400),
        ("-1\r\n", 400),
        ("\r\n", 400),
        ("3\r\nabc\r\n", 400),
        ("0\r\n", 400),
        ("401\r\n", 413),
        ("ffffffffffffffffff\r\n", 413),
    ] {
        assert_eq!(refused(&format!("{head}{chunks}")), status, "{chunks:?}");
    }
    let many = format!("{head}{}0\r\n\r\n", "1\r\nx\r\n".repeat(1025));
    assert_eq!(refused(&many), 413);
}

#[test]
fn what_two_readers_could_read_differently_is_refused() {
    for (text, status) in [
        ("GET / HTTP/1.1\nHost: x\r\n\r\n", 400),
        ("GET  / HTTP/1.1\r\n\r\n", 400),
        ("GET / HTTP/1.1 \r\n\r\n", 400),
        ("GET /a b HTTP/1.1\r\n\r\n", 400),
        ("GET HTTP/1.1\r\n\r\n", 400),
        ("GE T / HTTP/1.1\r\n\r\n", 400),
        ("GET /\u{e9} HTTP/1.1\r\n\r\n", 400),
        ("GET / HTTP/2.0\r\n\r\n", 505),
        ("GET / FTP/1.0\r\n\r\n", 400),
        ("GET / HTTP/1.1\r\nA : b\r\n\r\n", 400),
        ("GET / HTTP/1.1\r\nA: b\r\n c\r\n\r\n", 400),
        ("GET / HTTP/1.1\r\nno colon\r\n\r\n", 400),
        ("GET / HTTP/1.1\r\n: empty\r\n\r\n", 400),
        ("GET / HTTP/1.1\r\nA: b\u{1}\r\n\r\n", 400),
        ("GET / HTTP/1.1\r\nA: b\rB: c\r\n\r\n", 400),
        (
            "POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\nx",
            400,
        ),
        ("POST / HTTP/1.1\r\nContent-Length: +1\r\n\r\nx", 400),
        ("POST / HTTP/1.1\r\nContent-Length: 1, 1\r\n\r\nx", 400),
        (
            "POST / HTTP/1.1\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            400,
        ),
        (
            "POST / HTTP/1.1\r\nTransfer-Encoding: gzip, chunked\r\n\r\n",
            501,
        ),
        (
            "POST / HTTP/1.0\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            400,
        ),
        ("POST / HTTP/1.1\r\nContent-Length: 1025\r\n\r\n", 413),
        (
            "POST / HTTP/1.1\r\nContent-Length: 99999999999999999999\r\n\r\n",
            413,
        ),
        ("POST / HTTP/1.1\r\nContent-Length: 3\r\n\r\nab", 400),
        ("GET / HTTP/1.1\r\nHost: x", 400),
    ] {
        assert_eq!(refused(text), status, "{text:?}");
    }
}

#[test]
fn heads_are_bounded() {
    let long = format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(5000));
    assert_eq!(refused(&long), 431);
    let many = format!("GET / HTTP/1.1\r\n{}\r\n", "A: 1\r\n".repeat(101));
    assert_eq!(refused(&many), 431);
    let fine = format!("GET / HTTP/1.1\r\n{}\r\n", "A: 1\r\n".repeat(100));
    assert_eq!(one(&fine).0.fields.len(), 100);
    let endless = "A: ".repeat(2000);
    assert_eq!(refused(&format!("GET / HTTP/1.1\r\n{endless}")), 431);
}

#[test]
fn a_client_that_waits_for_the_go_ahead_is_recognised() {
    let text = "POST / HTTP/1.1\r\nExpect: 100-Continue\r\nContent-Length: 1\r\n\r\nx";
    assert!(one(text).0.expects_continue());
    let old = "POST / HTTP/1.0\r\nExpect: 100-continue\r\nContent-Length: 1\r\n\r\nx";
    assert!(!one(old).0.expects_continue());
}

#[test]
fn answers_are_written_with_their_length() {
    let mut out = Vec::new();
    let mut answer = Response::new(404, "application/json", "{}");
    answer.fields.push(("Allow", "GET".into()));
    answer.write(&mut out, true, false).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\
         Allow: GET\r\n\r\n{}"
    );
    let mut out = Vec::new();
    Response::new(200, "text/plain", "body")
        .write(&mut out, false, true)
        .unwrap();
    assert!(
        String::from_utf8(out)
            .unwrap()
            .ends_with("Content-Length: 4\r\nConnection: close\r\n\r\n")
    );
}

#[test]
fn targets_are_taken_apart_and_decoded() {
    let apart = |text| target(text).unwrap();
    let (path, query) = apart("/slurm/v0.0.44/job/12_3?flags=a%2Fb&x=1+2&y&z=%3D");
    assert_eq!(path, ["slurm", "v0.0.44", "job", "12_3"]);
    let pairs: Vec<_> = query
        .iter()
        .map(|(a, b)| (a.as_str(), b.as_str()))
        .collect();
    assert_eq!(
        pairs,
        [("flags", "a/b"), ("x", "1 2"), ("y", ""), ("z", "=")]
    );
    assert_eq!(apart("//a//b/").0, ["a", "b"]);
    assert_eq!(apart("http://ignored/a?b=c"), apart("/a?b=c"));
    assert_eq!(apart("/a+b").0, ["a+b"]);
    for wrong in ["a/b", "/%", "/%1", "/%zz", "/%ff", "http://host", "/?a=%g0"] {
        assert_eq!(target(wrong), None, "{wrong:?}");
    }
}
