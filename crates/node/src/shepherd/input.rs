//! The standard input a client on this host passed, where the tasks cannot simply have it:
//! several of them share it, or it goes into a terminal.

use std::io;
use std::os::fd::OwnedFd;

use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;
use rustix::pipe::{PipeFlags, pipe_with};

/// What arrives on `from`, as a pipe of our own that a thread fills.
///
/// Reading what a client passed may block: a file on a server that does not answer, or a
/// terminal. A thread may wait for that, the shepherd may not. The thread stops once our end
/// of the pipe is closed, without taking any more of the input.
pub(super) fn copied(from: OwnedFd) -> io::Result<OwnedFd> {
    let (ours, theirs) = pipe_with(PipeFlags::CLOEXEC)?;
    std::thread::Builder::new()
        .name("input".into())
        .spawn(move || copy(&from, &theirs))?;
    Ok(ours)
}

fn copy(from: &OwnedFd, to: &OwnedFd) {
    let mut chunk = [0; 16 * 1024];
    loop {
        let mut watched = [
            PollFd::new(from, PollFlags::IN),
            PollFd::new(to, PollFlags::empty()),
        ];
        match poll(&mut watched, None) {
            Ok(_) if !watched[1].revents().is_empty() => return,
            Ok(_) | Err(Errno::INTR) => {}
            Err(_) => return,
        }
        if watched[0].revents().is_empty() {
            continue;
        }
        let mut rest = match rustix::io::read(from, &mut chunk) {
            Ok(n @ 1..) => &chunk[..n],
            Err(Errno::INTR | Errno::AGAIN) => continue,
            _ => return,
        };
        while !rest.is_empty() {
            match rustix::io::write(to, rest) {
                Ok(n) => rest = &rest[n..],
                Err(Errno::INTR) => {}
                Err(_) => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn everything_is_copied_until_the_end() {
        let (source, mut writer) = io::pipe().unwrap();
        let copy = copied(source.into()).unwrap();
        let writing = std::thread::spawn(move || writer.write_all(&vec![7; 200_000]));
        let mut got = Vec::new();
        std::fs::File::from(copy).read_to_end(&mut got).unwrap();
        writing.join().unwrap().unwrap();
        assert_eq!(got.len(), 200_000);
    }

    #[test]
    fn nothing_more_is_taken_once_the_reader_is_gone() {
        let (source, mut writer) = io::pipe().unwrap();
        let source = OwnedFd::from(source);
        let again = source.try_clone().unwrap();
        drop(copied(source).unwrap());
        // The thread leaves instead of reading what comes later.
        std::thread::sleep(std::time::Duration::from_millis(100));
        writer.write_all(b"later").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let mut got = [0; 8];
        assert_eq!(rustix::io::read(&again, &mut got), Ok(5));
    }
}
