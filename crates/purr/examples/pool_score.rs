//! Reference warm CPU worker for `purr pool --backend`. A persistent immutable
//! table weights each input byte. One fixed-size mutable arena is scrubbed
//! and checked before every reuse, including the portion beyond the request.

use std::io::{self, BufRead, Read, Write};

const CAPACITY: usize = 256 << 10;

fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

fn scrub(data: &mut [u8]) -> io::Result<()> {
    data.fill(0);
    if std::hint::black_box(data).iter().any(|&b| b != 0) {
        return Err(invalid("the arena is not clean"));
    }
    Ok(())
}

fn serve(mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let weights: Vec<u64> = (0..CAPACITY).map(|n| 1 + (n % 251) as u64).collect();
    let mut arena = vec![0; CAPACITY];
    let mut pending = None;
    writeln!(output, "READY 1")?;
    output.flush()?;
    loop {
        let mut header = String::new();
        let count = input.by_ref().take(160).read_line(&mut header)?;
        if count == 0 {
            return scrub(&mut arena);
        }
        let words = header.split_ascii_whitespace().collect::<Vec<_>>();
        match words.as_slice() {
            ["CALL", number, length] if pending.is_none() => {
                let id: u64 = number.parse().map_err(|_| invalid("invalid request"))?;
                let n = length
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n <= CAPACITY)
                    .ok_or_else(|| invalid("invalid length"))?;
                input.read_exact(&mut arena[..n])?;
                // Read the entire arena so any unsanitized suffix would affect
                // a later, shorter request.
                let value: u64 = arena
                    .iter()
                    .zip(&weights)
                    .map(|(&b, &w)| u64::from(b) * w)
                    .sum();
                let mut result = value.to_string().into_bytes();
                writeln!(output, "RESULT {id} 0 {}", result.len())?;
                output.write_all(&result)?;
                scrub(&mut result)?;
                pending = Some(id);
            }
            ["RESET", number, nonce] if pending.is_some() && pending == number.parse().ok() => {
                scrub(&mut arena)?;
                pending = None;
                writeln!(output, "CLEAN {number} {nonce}")?;
            }
            _ => return Err(invalid("unexpected worker frame")),
        }
        output.flush()?;
    }
}

fn main() -> io::Result<()> {
    serve(io::stdin().lock(), io::stdout().lock())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shorter_requests_have_no_tail_from_the_previous_input() {
        let mut output = Vec::new();
        let input = b"CALL 1 4\nabcdRESET 1 proof\nCALL 2 1\nA";
        assert!(serve(&input[..], &mut output).is_ok());
        assert_eq!(
            output,
            b"READY 1\nRESULT 1 0 3\n990CLEAN 1 proof\nRESULT 2 0 2\n65"
        );
    }

    #[test]
    fn skipping_reset_and_changing_the_request_are_both_refused() {
        for next in ["CALL 2 1\nb", "RESET 2 proof\n"] {
            let input = format!("CALL 1 1\na{next}");
            assert!(serve(input.as_bytes(), io::sink()).is_err());
        }
    }
}
