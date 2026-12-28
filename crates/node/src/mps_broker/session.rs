//! Bind a socket to one attempt, reserve an unshared SM partition and
//! keep it charged until both the job and the namespace have gone.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use super::driver::Sample;
use super::{Card, Claim, Group, Service, err, group};

const DEADLINE: Duration = Duration::from_millis(315);
const EXPIRY: Duration = Duration::from_secs(1);

pub(super) struct Open {
    pub job: u32,
    pub attempt: u32,
    pub inode: u64,
    uid: u32,
    device: (u32, u32),
    percent: u8,
    memory: u64,
    busy: u8,
}

fn numeric<T: std::str::FromStr>(s: &str) -> io::Result<T> {
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
        return Err(err("expected unsigned decimal"));
    }
    s.parse().map_err(|_| err("number is out of range"))
}

fn parse(frame: &str) -> io::Result<(&str, Option<Open>)> {
    let words: Vec<_> = frame.split(' ').collect();
    let ["purr-mps-v1", nonce, op, rest @ ..] = words.as_slice() else {
        return Err(err("invalid lease frame"));
    };
    if nonce.len() != 32
        || !nonce
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return Err(err("invalid lease challenge"));
    }
    match (*op, rest) {
        ("renew", []) => Ok((nonce, None)),
        (
            "open",
            [
                job,
                attempt,
                uid,
                major,
                minor,
                percent,
                memory,
                busy,
                inode,
            ],
        ) => Ok((
            nonce,
            Some(Open {
                job: numeric(job)?,
                attempt: numeric(attempt)?,
                inode: numeric(inode)?,
                uid: numeric(uid)?,
                device: (numeric(major)?, numeric(minor)?),
                percent: numeric(percent)?,
                memory: numeric(memory)?,
                busy: numeric(busy)?,
            }),
        )),
        _ => Err(err("unexpected lease request")),
    }
}

fn frame(service: &Service, stream: &mut UnixStream, until: Instant) -> io::Result<Option<String>> {
    let mut bytes = [0; 256];
    let mut used = 0;
    while !service.stopping() {
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(err("lease expired"));
        }
        stream.set_read_timeout(Some(remaining.min(Duration::from_millis(50))))?;
        let read = match stream.read(&mut bytes[used..]) {
            Ok(0) if used == 0 => return Ok(None),
            Ok(0) => return Err(err("incomplete lease request")),
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        used += read;
        if bytes[..used].contains(&b'\n') {
            let line = std::str::from_utf8(&bytes[..used])
                .ok()
                .and_then(|s| s.strip_suffix('\n'))
                .filter(|s| !s.contains('\n'))
                .ok_or_else(|| err("expected one lease request"))?;
            return Ok(Some(line.into()));
        }
        if used == bytes.len() {
            return Err(err("oversized lease request"));
        }
    }
    Ok(None)
}

struct Reserved<'a> {
    card: &'a Card,
    service: &'a Service,
    key: u64,
    slot: String,
    name: String,
    group: Group,
    created: bool,
    uncertain: bool,
}

impl<'a> Reserved<'a> {
    fn claim(service: &'a Service, group: Group, req: &Open) -> io::Result<Self> {
        let card = service
            .cards
            .get(&req.device)
            .ok_or_else(|| err("not a configured device"))?;
        let m = &card.site.settings;
        if (req.uid, req.percent, req.memory, req.busy)
            != (m.uid, m.percent, m.memory_mb, m.max_busy)
        {
            return Err(err("request differs from the provisioned service policy"));
        }
        let mut random = [0; 8];
        purr_sys::os::random(&mut random)?;
        let name = format!(
            "purr_{}_{}_{:016x}",
            req.job,
            req.attempt,
            u64::from_le_bytes(random)
        );
        let mut claims = service
            .claims
            .lock()
            .map_err(|_| err("claim registry poisoned"))?;
        if claims.contains_key(&req.inode) {
            return Err(err("duplicate cgroup lease"));
        }
        let slot = card
            .device
            .slots
            .iter()
            .find(|s| !claims.values().any(|c| c.card == card.id && c.slot == **s))
            .ok_or_else(|| err("no free static SM partition"))?
            .clone();
        claims.insert(
            req.inode,
            Claim {
                card: card.id,
                slot: slot.clone(),
                namespace: name.clone(),
                group: group.text()?.into(),
            },
        );
        Ok(Self {
            card,
            service,
            key: req.inode,
            slot,
            name,
            group,
            created: false,
            uncertain: false,
        })
    }

    fn utilization(&self, include_self: bool) -> io::Result<(u64, u64)> {
        let claims = self
            .service
            .claims
            .lock()
            .map_err(|_| err("claim registry poisoned"))?;
        let n = claims
            .iter()
            .filter(|(key, c)| c.card == self.card.id && (include_self || **key != self.key))
            .count() as u64;
        let m = &self.card.site.settings;
        Ok((n * u64::from(m.percent), n.saturating_mul(m.memory_mb)))
    }

    fn acquire(&mut self, end: Instant) -> io::Result<Sample> {
        let sample = self.card.sample(end)?;
        let (reserved, committed) = self.utilization(false)?;
        let m = &self.card.site.settings;
        if !m.admits(
            sample.at.elapsed().as_millis() as u64,
            sample.busy,
            sample.free.saturating_sub(committed),
            reserved,
        ) {
            return Err(err("insufficient measured GPU headroom"));
        }
        self.card.before(&self.group, end)?;
        // Once creation has been sent, an unconfirmed outcome cannot be
        // cleared by assuming the request had no effect.
        self.uncertain = true;
        self.card.create(&self.name, &self.group, end)?;
        self.created = true;
        self.card.apply(&self.name, &self.slot, &self.group, end)?;
        self.card.verify(&self.name, &self.slot, &self.group, end)?;
        self.card.audit_clients(self.service, end)?;
        self.uncertain = false;
        Ok(sample)
    }

    fn reply(
        &self,
        stream: &mut UnixStream,
        nonce: &str,
        sample: Sample,
        open: bool,
        until: Instant,
    ) -> io::Result<()> {
        let (reserved, committed) = self.utilization(!open)?;
        let free = sample.free.saturating_sub(committed);
        let m = &self.card.site.settings;
        let age = sample.at.elapsed().as_millis() as u64;
        if self.service.stopping()
            || Instant::now() >= until
            || age > 1000
            || open && !m.admits(age, sample.busy, free, reserved)
            || !self.group.current()?
        {
            return Err(err("lease became unavailable before acknowledgement"));
        }
        let remaining = until.saturating_duration_since(Instant::now());
        stream.set_write_timeout(Some(remaining))?;
        writeln!(
            stream,
            "enforced {nonce} {age} {} {free} {reserved} {} {}",
            sample.busy, m.percent, m.memory_mb
        )
    }

    fn supervise(&mut self, stream: &mut UnixStream, nonce: &str, end: Instant) -> io::Result<()> {
        let sample = self.acquire(end)?;
        self.reply(stream, nonce, sample, true, end)?;
        let mut expiry = Instant::now() + EXPIRY;
        let mut previous = nonce.to_owned();
        while let Some(line) = frame(self.service, stream, expiry)? {
            let until = expiry.min(Instant::now() + DEADLINE);
            let (token, open) = parse(&line)?;
            if open.is_some() || token == previous {
                return Err(err("invalid lease renewal"));
            }
            self.card
                .verify(&self.name, &self.slot, &self.group, until)?;
            self.card.audit_clients(self.service, until)?;
            let sample = self.card.sample(until)?;
            self.reply(stream, token, sample, false, until)?;
            token.clone_into(&mut previous);
            expiry = Instant::now() + EXPIRY;
        }
        Ok(())
    }

    fn release(&self) -> io::Result<()> {
        // On a clean EOF the shepherd has already observed an empty group.
        // On a failure, do not reuse any slot before independently fencing it.
        self.group.fence()?;
        if self.created {
            self.card
                .remove(&self.name, &self.slot, &self.group, Instant::now() + EXPIRY)?;
        }
        if self.uncertain {
            return Err(err("unknown outcome setting GPU limits"));
        }
        self.service
            .claims
            .lock()
            .map_err(|_| err("claim registry poisoned"))?
            .remove(&self.key);
        Ok(())
    }
}

pub(super) fn serve(service: &Service, mut stream: UnixStream) -> io::Result<()> {
    let Some(request) = frame(service, &mut stream, Instant::now() + EXPIRY)? else {
        return Ok(());
    };
    let deadline = Instant::now() + DEADLINE;
    let (nonce, open) = parse(&request)?;
    let req = open.ok_or_else(|| err("expected an open request"))?;
    let card = service
        .cards
        .get(&req.device)
        .ok_or_else(|| err("invalid device"))?;
    group::identifies(&stream, &req)?;
    let group = Group::open(&card.site.root, &req)?;
    let mut reserved = Reserved::claim(service, group, &req)?;
    let result = reserved.supervise(&mut stream, nonce, deadline);
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort socket shutdown before releasing lease
    let _ = stream.shutdown(Shutdown::Both);
    if let Err(e) = reserved.release() {
        service.failed();
        return Err(e);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frames_have_exact_numeric_fields_and_one_nonce() {
        let nonce = "a".repeat(32);
        let prefix = format!("purr-mps-v1 {nonce} ");
        let read = |rest: &str| parse(&format!("{prefix}{rest}")).map(|(_, r)| r);
        let r = read("open 1 2 1001 195 0 25 4096 40 17").unwrap().unwrap();
        assert_eq!((r.job, r.uid, r.inode, r.device), (1, 1001, 17, (195, 0)));
        assert!(read("renew").unwrap().is_none());
        for invalid in [
            "renew extra",
            "open 1 2 1001 195 0 -1 4096 40 17",
            "open 1 2 1001 195 0 500 4096 40 17",
            "open 1 2 1001 195 0 50 4096 40 /sys",
            "renew\nrenew",
            "",
        ] {
            assert!(read(invalid).is_err());
        }
        assert!(parse("purr-mps-v1 x renew").is_err());
    }
}
