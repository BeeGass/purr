//! Sends files to nodes of a job, for `sbcast` and `srun --bcast`, and finds the shared
//! libraries that go with a program.

#[cfg(test)]
mod tests;

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use purr_core::step::{FileSpec, FromStep, Knock, ToStep};

use crate::ctl::Target;
use crate::reach;

/// How much goes in one message unless said otherwise.
pub(crate) const BLOCK: usize = 256 << 10;
/// The least and the most one message may carry.
pub(crate) const BLOCKS: (usize, usize) = (4 << 10, 1 << 20);
/// Libraries under these directories are not sent, as `BcastExclude` has it by default.
pub(crate) const EXCLUDE: &str = "/lib,/usr/lib,/lib64,/usr/lib64";

/// An error as the C library words it.
pub(crate) fn words(error: &io::Error) -> String {
    let text = error.to_string();
    let end = text.find(" (os error ").unwrap_or(text.len());
    text[..end].to_owned()
}

/// How files are sent.
#[derive(Clone, Copy)]
pub(crate) struct Sender<'a> {
    pub(crate) home: &'a Target,
    pub(crate) block: usize,
    /// How long a node may take to take more, or to answer.
    pub(crate) patience: Duration,
}

impl Sender<'_> {
    /// Sends the content of `source` to a node, to be written as `spec` says.
    pub(crate) fn send(&self, node: &str, spec: &FileSpec, source: &Path) -> Result<(), String> {
        self.transfer(
            node,
            spec.size,
            source,
            &Knock::File(Box::new(spec.clone())),
        )
    }

    pub(crate) fn transfer(
        &self,
        node: &str,
        size: u64,
        source: &Path,
        knock: &Knock,
    ) -> Result<(), String> {
        let failed = |e: io::Error| words(&e);
        let mut file = File::open(source).map_err(failed)?;
        let mut conn = reach::connect(self.home, node).map_err(failed)?;
        let stream = conn.stream();
        stream
            .set_read_timeout(Some(self.patience))
            .and_then(|()| stream.set_write_timeout(Some(self.patience)))
            .map_err(failed)?;
        conn.send(knock).map_err(failed)?;
        // A node that refuses says why, and may close before all has been sent.
        let sent = (|| {
            let mut block = vec![0; self.block.clamp(BLOCKS.0, BLOCKS.1)];
            let mut left = size;
            while left > 0 {
                let most = block.len().min(usize::try_from(left).unwrap_or(usize::MAX));
                let n = file.read(&mut block[..most])?;
                if n == 0 {
                    break;
                }
                conn.send(&ToStep::Stdin(block[..n].to_vec()))?;
                left -= n as u64;
            }
            conn.send(&ToStep::StdinEnd)
        })();
        match conn.recv::<FromStep>() {
            Ok(Some(FromStep::Ended { .. })) => Ok(()),
            Ok(Some(FromStep::Refused(why))) => Err(why),
            // It closed without an answer: what we could not send says why.
            Ok(_) => Err(sent
                .err()
                .map_or_else(|| "the node hung up".to_owned(), |e| words(&e))),
            Err(e) => Err(words(&e)),
        }
    }
}

/// The shared libraries that a program loads, those under the excluded directories left out.
/// A program that is not linked to any, or not a program, has none.
pub(crate) fn libraries(program: &Path, exclude: &str) -> Result<Vec<PathBuf>, String> {
    let said = Command::new("ldd")
        .arg(program)
        .output()
        .map_err(|e| format!("cannot run ldd: {}", words(&e)))?;
    let excluded: Vec<&str> = match exclude {
        e if e.eq_ignore_ascii_case("none") => Vec::new(),
        e => e.split(',').filter(|d| !d.is_empty()).collect(),
    };
    Ok(listed(&String::from_utf8_lossy(&said.stdout), &excluded))
}

/// The files that the output of `ldd` names.
fn listed(said: &str, excluded: &[&str]) -> Vec<PathBuf> {
    let found = said.lines().filter_map(|line| {
        let line = line.trim();
        let path = match line.split_once("=> ") {
            Some((_, found)) => found,
            None => line,
        };
        let path = path.rsplit_once(" (").map_or(path, |p| p.0);
        path.starts_with('/').then(|| PathBuf::from(path))
    });
    found
        .filter(|path| !excluded.iter().any(|dir| path.starts_with(dir)))
        .collect()
}
