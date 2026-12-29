//! The site publishes a short, atomically replaced node-local report.

use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::time::{Duration, Instant};

use super::Daemon;
use purr_core::msg::NodeMsg;
use purr_core::pressure::Sample;

const MAX: u64 = 32 * 1024;

fn sample(path: &str, owner: u32) -> Option<Sample> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .ok()?;
    let info = file.metadata().ok()?;
    if !info.is_file()
        || info.len() > MAX
        || info.mode() & 0o022 != 0
        || (info.uid() != 0 && info.uid() != owner)
        || info.modified().ok()?.elapsed().ok()? > Duration::from_secs(8)
    {
        return None;
    }
    let mut line = String::new();
    file.take(MAX + 1).read_to_string(&mut line).ok()?;
    if line.len() as u64 > MAX || line.lines().count() != 1 {
        return None;
    }
    Sample::parse(&line)
}

impl Daemon {
    pub(super) fn poll_placement(&mut self, now: Instant) {
        if !self.welcomed || self.placement_at.is_none_or(|at| now < at) {
            return;
        }
        let Some(pattern) = &self.params.placement_meter else {
            self.placement_at = None;
            return;
        };
        let path = pattern.replace("%N", &self.options.name);
        self.placement_at = Some(now + Duration::from_secs(2));
        self.send(&NodeMsg::Placement(sample(&path, self.uid)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn malformed_stale_or_writable_reports_are_withdrawn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meter");
        let read = || sample(path.to_str().unwrap(), rustix::process::geteuid().as_raw());
        let write = |s| {
            std::fs::write(&path, s).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        write("21 65 708 1234 38 data-5 data-6\n");
        assert_eq!(read().unwrap().datasets, ["data-5", "data-6"]);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(read(), None);
        for s in [
            "21 35 65",
            "999 0 1 2 3",
            "1 2 3 4 5 bad/name",
            "1 2 3 4 5\n2 3 4 5 6",
        ] {
            write(s);
            assert_eq!(read(), None);
        }
        write("1 2 3 4 5");
        std::fs::File::open(&path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        assert_eq!(read(), None);
    }
}
