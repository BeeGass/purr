//! The wire protocols of the PMI that MPICH and its relatives speak, as the MPICH project
//! describes them: PMI-1 in lines of `cmd=NAME key=value`, PMI-2 in messages that begin with
//! their length in six characters, `cmd=NAME;key=value;`. A task may use either, and its
//! first word says which. What a task sends is a user's and may be anything.

/// The longest command that is taken. MPICH's own are far below, but for spawning.
pub(super) const LONGEST: usize = 64 << 10;

/// The length in front of a PMI-2 message.
const LENGTH: usize = 6;

/// One command of a task.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Command {
    /// It came as PMI-2.
    pub(super) two: bool,
    pub(super) name: Vec<u8>,
    pub(super) args: Vec<(Vec<u8>, Vec<u8>)>,
}

impl Command {
    /// The value of an argument.
    pub(super) fn get(&self, key: &str) -> Option<&[u8]> {
        let found = self.args.iter().find(|a| a.0 == key.as_bytes());
        found.map(|a| a.1.as_slice())
    }

    /// The value of an argument that is a number.
    pub(super) fn number(&self, key: &str) -> Option<i64> {
        std::str::from_utf8(self.get(key)?)
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

/// What a task sent cannot be understood: it is not listened to any more.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Garbled;

/// Takes the command at the start of `input`: how many bytes it takes and what it says.
/// `None` until all of it is there.
pub(super) fn next(input: &[u8]) -> Result<Option<(usize, Command)>, Garbled> {
    if input.starts_with(b"cmd=") {
        line(input)
    } else if input.starts_with(b"mcmd=") {
        block(input)
    } else if input.len() < LENGTH {
        let start = |word: &[u8]| word.starts_with(input);
        let length = input.iter().all(|&b| b == b' ' || b.is_ascii_digit());
        if start(b"cmd=") || start(b"mcmd=") || length {
            Ok(None)
        } else {
            Err(Garbled)
        }
    } else {
        sized(input)
    }
}

/// PMI-1: one line.
fn line(input: &[u8]) -> Result<Option<(usize, Command)>, Garbled> {
    let Some(end) = input.iter().position(|&b| b == b'\n') else {
        return if input.len() > LONGEST {
            Err(Garbled)
        } else {
            Ok(None)
        };
    };
    if end > LONGEST {
        return Err(Garbled);
    }
    Ok(Some((end + 1, words(&input[..end])?)))
}

/// The words of a PMI-1 line. A value ends at a space, but for those that are always last and
/// may have spaces in them.
fn words(line: &[u8]) -> Result<Command, Garbled> {
    let mut command = Command::default();
    let mut rest = line;
    loop {
        while let [b' ', after @ ..] = rest {
            rest = after;
        }
        if rest.is_empty() {
            break;
        }
        let stop = rest.iter().position(|&b| b == b' ' || b == b'=');
        let stop = stop.unwrap_or(rest.len());
        let (key, after) = rest.split_at(stop);
        let value;
        (value, rest) = match after.split_first() {
            Some((b'=', after)) => {
                let whole = matches!(key, b"value" | b"message" | b"msg");
                let stop = after.iter().position(|&b| b == b' ').filter(|_| !whole);
                after.split_at(stop.unwrap_or(after.len()))
            }
            _ => (&[][..], after),
        };
        if key == b"cmd" {
            command.name = value.to_vec();
        } else {
            command.args.push((key.to_vec(), value.to_vec()));
        }
    }
    if command.name.is_empty() {
        return Err(Garbled);
    }
    Ok(command)
}

/// PMI-1's spawn: lines of `key=value` from `mcmd=spawn` to `endcmd`.
fn block(input: &[u8]) -> Result<Option<(usize, Command)>, Garbled> {
    const END: &[u8] = b"\nendcmd\n";
    let Some(at) = input.windows(END.len()).position(|w| w == END) else {
        return if input.len() > LONGEST {
            Err(Garbled)
        } else {
            Ok(None)
        };
    };
    let length = at + END.len();
    if length > LONGEST {
        return Err(Garbled);
    }
    let mut command = Command::default();
    for line in input[..at].split(|&b| b == b'\n') {
        let split = line.iter().position(|&b| b == b'=');
        let (key, value) = split.map_or((line, &[][..]), |i| (&line[..i], &line[i + 1..]));
        if key == b"mcmd" {
            command.name = value.to_vec();
        } else {
            command.args.push((key.to_vec(), value.to_vec()));
        }
    }
    Ok(Some((length, command)))
}

/// PMI-2: the length, then `key=value;` pairs, where `;;` stands for a semicolon in a value.
fn sized(input: &[u8]) -> Result<Option<(usize, Command)>, Garbled> {
    let digits = std::str::from_utf8(&input[..LENGTH]).map_err(|_| Garbled)?;
    let digits = digits.trim();
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Garbled);
    }
    let length: usize = digits.parse().map_err(|_| Garbled)?;
    if length > LONGEST {
        return Err(Garbled);
    }
    let Some(body) = input.get(LENGTH..LENGTH + length) else {
        return Ok(None);
    };
    let mut command = Command {
        two: true,
        ..Command::default()
    };
    let mut item = Vec::new();
    let mut bytes = body.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        if byte != b';' {
            item.push(byte);
        } else if bytes.next_if_eq(&b';').is_some() {
            item.push(b';');
        } else {
            pair(&mut command, &std::mem::take(&mut item));
        }
    }
    // What has no semicolon at its end is a pair too.
    if !item.is_empty() {
        pair(&mut command, &item);
    }
    if command.name.is_empty() {
        return Err(Garbled);
    }
    Ok(Some((LENGTH + length, command)))
}

fn pair(command: &mut Command, item: &[u8]) {
    let split = item.iter().position(|&b| b == b'=');
    let (key, value) = split.map_or((item, &[][..]), |i| (&item[..i], &item[i + 1..]));
    if key == b"cmd" && command.name.is_empty() {
        command.name = value.to_vec();
    } else {
        command.args.push((key.to_vec(), value.to_vec()));
    }
}

/// A reply in the protocol of the command it answers. `thread` is the `thrid` that a PMI-2
/// command may carry and its answer must give back.
pub(super) fn reply(
    two: bool,
    name: &str,
    args: &[(&str, &[u8])],
    thread: Option<&[u8]>,
) -> Vec<u8> {
    let thread = thread.map(|t| ("thrid", t));
    let args = thread.iter().chain(args);
    if two {
        let mut body = format!("cmd={name};").into_bytes();
        for (key, value) in args {
            body.extend_from_slice(key.as_bytes());
            body.push(b'=');
            for &byte in *value {
                if byte == b';' {
                    body.push(byte);
                }
                body.push(byte);
            }
            body.push(b';');
        }
        let mut out = format!("{:>LENGTH$}", body.len()).into_bytes();
        out.append(&mut body);
        out
    } else {
        let mut out = format!("cmd={name}").into_bytes();
        for (key, value) in args {
            out.push(b' ');
            out.extend_from_slice(key.as_bytes());
            out.push(b'=');
            // A newline would end the line.
            out.extend(value.iter().map(|&b| if b == b'\n' { b' ' } else { b }));
        }
        out.push(b'\n');
        out
    }
}

#[cfg(test)]
mod tests;
