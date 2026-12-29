//! Linux RAM block adapter for an already provisioned CXL region.
//! The operator reserves offline blocks. No decoder, DAX binding, region
//! geometry or power setting is ever written by this program.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use purr_core::ids::Run;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{driver::Device, guard};
use crate::spool;

/// Usage of the site program, invoked by a trusted profile wrapper.
pub const HELP: &str = "\
Usage: purr cxl-blocks --state DIR --region regionN --first BLOCK --count N OPERATION
Serve inspect and cas for an exclusive, dedicated set of offline memory blocks.
Requires a root-only state directory, a committed CXL RAM region and Linux
memory hotplug. Never pass job arguments here. See docs/hardware-profiles.md.
";

fn invalid(message: &str) -> io::Error {
    io::Error::other(message)
}

fn number(path: &Path, hex: bool) -> io::Result<u64> {
    let input = fs::read_to_string(path)?;
    let text = input.trim();
    let value = if let Some(digits) = text.strip_prefix("0x") {
        u64::from_str_radix(digits, 16)
    } else if hex {
        u64::from_str_radix(text, 16)
    } else {
        text.parse()
    };
    value.map_err(io::Error::other)
}

#[derive(Debug, PartialEq, Eq)]
struct Range {
    region: String,
    first: u64,
    count: u32,
    size: u64,
    base: u64,
    bytes: u64,
}

impl Range {
    fn load(sys: &Path, region: &str, first: u64, count: u32) -> io::Result<Self> {
        if !region
            .strip_prefix("region")
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
            || !(1..=4096).contains(&count)
        {
            return Err(invalid("invalid CXL region or block count"));
        }
        let dev = sys.join("bus/cxl/devices").join(region);
        if fs::read_to_string(dev.join("mode"))?.trim() != "ram"
            || number(&dev.join("commit"), false)? != 1
        {
            return Err(invalid("a committed CXL RAM region is required"));
        }
        let cache = dev.join("extended_linear_cache_size");
        if cache.try_exists()? && number(&cache, false)? != 0 {
            return Err(invalid("CXL cache cannot be counted as application memory"));
        }
        let base = number(&dev.join("resource"), false)?;
        let bytes = number(&dev.join("size"), false)?;
        let size = number(&sys.join("devices/system/memory/block_size_bytes"), true)?;
        let wrong = || invalid("invalid or overflowing CXL block range");
        let start = first.checked_mul(size).ok_or_else(wrong)?;
        let length = u64::from(count).checked_mul(size).ok_or_else(wrong)?;
        if size == 0
            || !size.is_multiple_of(1 << 20)
            || start < base
            || start.checked_add(length).ok_or_else(wrong)?
                > base.checked_add(bytes).ok_or_else(wrong)?
            || length >> 20 > u64::from(u32::MAX)
        {
            return Err(wrong());
        }
        Ok(Self {
            region: region.into(),
            first,
            count,
            size,
            base,
            bytes,
        })
    }

    fn identity(&self) -> String {
        format!(
            "{} {} {} {} {} {}",
            self.region, self.first, self.count, self.size, self.base, self.bytes
        )
    }

    fn mib(&self) -> u32 {
        (self.size >> 20) as u32
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Grant {
    owner: String,
    run: Run,
    boot: String,
    attached: u32,
}

fn authorize(dir: &Path, acquiring: bool) -> io::Result<Grant> {
    let intent = guard::transaction(dir, acquiring, |order| {
        let info = &order.launch.info;
        purr_core::equipment::check_grant(
            &order.params,
            &info.partition,
            info.spec.res.hardware_profile(),
            &info.alloc,
        )
        .map_err(io::Error::other)?;
        let fenced = order.params.constrain_ram
            && order.cgroups.as_ref().is_some_and(|tree| tree.memory)
            && order.params.allowed_ram_percent > 0.0
            && order.params.allowed_ram_percent <= 100.0
            && info
                .alloc
                .nodes
                .get(order.launch.rank as usize)
                .is_some_and(|n| n.mem_mb > 0);
        if !fenced {
            return Err(invalid("CXL requires a memory-fenced allocation"));
        }
        Ok(())
    })?;
    let attached = intent
        .profile
        .attach_mib
        .filter(|_| intent.profile.layout.is_none())
        .ok_or_else(|| invalid("the active profile is not a memory attachment"))?;
    Ok(Grant {
        owner: intent.owner,
        run: intent.run,
        boot: intent.boot,
        attached,
    })
}

/// A pending write permits exactly its pre- and post-state. The width of
/// the reservation alone is never evidence that all its blocks were ours.
#[derive(Serialize, Deserialize)]
struct Progress {
    grant: Grant,
    geometry: String,
    low: u32,
    high: u32,
}

const FORMAT: &[u8] = b"cxl-bound-v2\n";

fn record(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let info = file.metadata()?;
    if !info.is_file()
        || info.nlink() != 1
        || info.mode() & 0o077 != 0
        || info.uid() != rustix::process::geteuid().as_raw()
        || info.len() > 4096
    {
        return Err(invalid("invalid CXL ownership file"));
    }
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

fn persist(dir: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    spool::write(path, bytes)?;
    File::open(path)?.sync_all()?;
    File::open(dir)?.sync_all()
}

struct Manager<'a> {
    dir: &'a Path,
    sys: &'a Path,
    span: Range,
    boot: String,
}

impl Manager<'_> {
    fn path(&self, offset: u32) -> PathBuf {
        self.sys
            .join("devices/system/memory")
            .join(format!("memory{}", self.span.first + u64::from(offset)))
    }

    fn intent(&self) -> PathBuf {
        self.dir.join("cxl-owner-v1")
    }

    fn retired(&self) -> PathBuf {
        self.dir.join("cxl-retired-v1")
    }

    fn prepare(&self, grant: &Grant, low: u32, high: u32) -> io::Result<()> {
        let progress = Progress {
            grant: grant.clone(),
            geometry: self.span.identity(),
            low,
            high,
        };
        let payload = postcard::to_stdvec(&progress).map_err(io::Error::other)?;
        let mut bytes = FORMAT.to_vec();
        bytes.extend_from_slice(&Sha256::digest(&payload));
        bytes.extend_from_slice(&payload);
        persist(self.dir, &self.intent(), &bytes)
    }

    fn check_grant(&self, grant: &Grant) -> io::Result<u32> {
        let blocks = grant.attached / self.span.mib();
        if !token(&grant.owner)
            || grant.boot != self.boot
            || !grant.attached.is_multiple_of(self.span.mib())
            || blocks == 0
            || blocks > self.span.count
        {
            return Err(invalid("invalid CXL generation or nonintegral attachment"));
        }
        Ok(blocks)
    }

    fn check(&self) -> io::Result<()> {
        let r = &self.span;
        if Range::load(self.sys, &r.region, r.first, r.count)? != *r {
            return Err(invalid("CXL region changed during the transaction"));
        }
        Ok(())
    }

    fn online(&self, i: u32) -> io::Result<bool> {
        let block = self.path(i);
        match fs::read_to_string(block.join("state"))?.trim() {
            "offline" => Ok(false),
            "online" if fs::read_to_string(block.join("valid_zones"))?.trim() == "Movable" => {
                Ok(true)
            }
            _ => Err(invalid(
                "block is transitioning or outside the movable zone",
            )),
        }
    }

    fn inspect(&self) -> io::Result<Device> {
        self.observe(None)
    }

    fn observe(&self, expected: Option<&Grant>) -> io::Result<Device> {
        self.check()?;
        let corrupt = || invalid("invalid CXL ownership or progress");
        let (owner, low, high) = if let Some(bytes) = record(&self.intent())? {
            if let Some(data) = bytes.strip_prefix(FORMAT) {
                let (digest, payload) = data.split_first_chunk::<32>().ok_or_else(corrupt)?;
                if Sha256::digest(payload).as_slice() != digest {
                    return Err(corrupt());
                }
                let (p, tail) =
                    postcard::take_from_bytes::<Progress>(payload).map_err(|_| corrupt())?;
                let width = self.check_grant(&p.grant)?;
                if !tail.is_empty()
                    || p.geometry != self.span.identity()
                    || expected.is_some_and(|g| *g != p.grant)
                    || p.low > p.high
                    || p.high > width
                    || p.high - p.low > 1
                {
                    return Err(corrupt());
                }
                (p.grant.owner, p.low, p.high)
            } else {
                // The initial adapter saved only four lines. Recovery of an
                // old owner still requires a matching current node grant.
                let text = std::str::from_utf8(&bytes).map_err(|_| corrupt())?;
                let mut fields = text.lines();
                let owner = fields.next().filter(|s| token(s)).ok_or_else(corrupt)?;
                let count = fields
                    .next()
                    .and_then(|s| s.parse::<u32>().ok())
                    .filter(|&n| n > 0 && n <= self.span.count)
                    .ok_or_else(corrupt)?;
                if fields.next() != Some(self.span.identity().as_str())
                    || fields.next() != Some(self.boot.trim())
                    || fields.next().is_some()
                    || expected
                        .is_some_and(|g| g.owner != owner || g.attached != count * self.span.mib())
                {
                    return Err(corrupt());
                }
                (owner.to_owned(), 0, count)
            }
        } else {
            ("-".to_owned(), 0, 0)
        };
        let mut live = 0;
        for i in 0..self.span.count {
            if self.online(i)? {
                if i >= high || i != live {
                    return Err(invalid("unowned or noncontiguous online CXL memory"));
                }
                live += 1;
            }
        }
        if live < low {
            return Err(invalid("unexpected loss of online CXL memory"));
        }
        Ok(Device {
            owner,
            attached: live * self.span.mib(),
            layout: "-".into(),
            cpu: 0,
            gpu: 0,
        })
    }

    fn change(
        &self,
        grant: &Grant,
        old: &Device,
        new: &Device,
        mut write: impl FnMut(&Path, bool) -> io::Result<()>,
    ) -> io::Result<()> {
        let blocks = self.check_grant(grant)?;
        if self.observe(Some(grant))? != *old || new.layout != "-" || new.cpu != 0 || new.gpu != 0 {
            return Err(invalid(
                "CXL state mismatch or unsupported combined control",
            ));
        }
        if old.owner == "-" && new.owner == grant.owner && new.attached == grant.attached {
            if let Some(bytes) = record(&self.retired())? {
                let last = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
                if !token(last) || last == grant.owner {
                    return Err(invalid("invalid or retired CXL owner"));
                }
            }
            for i in 0..blocks {
                self.check()?;
                if self.online(i)? {
                    return Err(invalid("another manager brought the block online"));
                }
                self.prepare(grant, i, i + 1)?;
                write(&self.path(i).join("state"), true)?;
                if !self.online(i)? {
                    return Err(invalid("CXL online readback failed"));
                }
            }
            self.prepare(grant, blocks, blocks)?;
        } else if old.owner == grant.owner && new.owner == "-" && new.attached == 0 {
            for i in (0..old.attached / self.span.mib()).rev() {
                self.check()?;
                if !self.online(i)? {
                    return Err(invalid("another manager removed the block"));
                }
                self.prepare(grant, i, i + 1)?;
                write(&self.path(i).join("state"), false)?;
                if self.online(i)? {
                    return Err(invalid("CXL offline readback failed"));
                }
            }
            if self.observe(Some(grant))?.attached != 0 {
                return Err(invalid("CXL blocks still online"));
            }
            // Make retirement durable first. A crash between these two
            // operations permits finishing the same release, never reacquiring it.
            persist(self.dir, &self.retired(), grant.owner.as_bytes())?;
            fs::remove_file(self.intent())?;
            File::open(self.dir)?.sync_all()?;
        } else {
            return Err(invalid(
                "CXL comparison does not match the active generation",
            ));
        }
        if self.inspect()? != *new {
            return Err(invalid("CXL readback mismatch"));
        }
        Ok(())
    }
}

fn token(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

fn manage(args: &[String]) -> io::Result<()> {
    let [
        state,
        dir,
        option,
        region,
        start,
        first,
        width,
        count,
        op,
        rest @ ..,
    ] = args
    else {
        return Err(invalid(HELP));
    };
    if state != "--state"
        || option != "--region"
        || start != "--first"
        || width != "--count"
        || !rustix::process::geteuid().is_root()
    {
        return Err(invalid(HELP));
    }
    let dir = Path::new(dir);
    let spool = guard::spool_directory()?;
    if !dir.is_absolute()
        || dir.canonicalize()? != dir
        || dir == spool
        || fs::metadata(dir)?.mode() & 0o077 != 0
    {
        return Err(invalid("CXL state requires a private absolute directory"));
    }
    let _lock = super::lock(dir)?;
    guard::trusted(&dir.join("hardware-lock"))?;
    let sys = Path::new("/sys");
    let span = Range::load(
        sys,
        region,
        first.parse().map_err(io::Error::other)?,
        count.parse().map_err(io::Error::other)?,
    )?;
    let manager = Manager {
        dir,
        sys,
        span,
        boot: super::boot()?,
    };
    match op.as_str() {
        "inspect" if rest.is_empty() => {
            println!("{}", manager.inspect()?.words().join(" "));
            Ok(())
        }
        "cas" if rest.len() == 10 => {
            let old = Device::read(&rest[..5].join(" "))?;
            let new = Device::read(&rest[5..].join(" "))?;
            let grant = authorize(&spool, old.owner == "-")?;
            manager.change(&grant, &old, &new, |path, on| {
                OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(path)?
                    .write_all(if on {
                        b"online_movable\n"
                    } else {
                        b"offline\n"
                    })
            })
        }
        _ => Err(invalid(HELP)),
    }
}

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves daemon CLI Result<_, String> contract
/// Run one operator-configured transaction.
///
/// # Errors
/// Returns an error if arguments are invalid, authorization fails, or the device transaction
/// encounters an I/O error.
pub fn run(args: &[String]) -> Result<(), String> {
    manage(args).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests;
