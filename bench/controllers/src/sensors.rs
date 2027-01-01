//! Controlled Linux telemetry. Even-numbered jobs run a CPU recurrence,
//! odd-numbered jobs perform verified file I/O. Each has 24 equal units.
//! Samples 1..23 precede completion. Only the scorer may read actual_s.

use std::fs::{self, File};
use std::hint::black_box;
use std::io::{self, Read, Seek, Write};
use std::time::Instant;

use purr_sim::rng::Rng;

const UNITS: usize = 24;
const JOBS: usize = 12;
const BLOCK: usize = 128 * 1024;

#[derive(Clone, Copy)]
enum Kind {
    Cpu,
    Io,
}

impl Kind {
    // Fixed before any timings. A missed budget invalidates the capture.
    fn limit(self) -> f64 {
        match self {
            Self::Cpu => 3.0,
            Self::Io => 5.0,
        }
    }

    // Linux PSI "some" measures host time with at least one stalled task,
    // not utilization or a per-process counter. Total is in microseconds.
    fn pressure(self) -> io::Result<u64> {
        let path = match self {
            Self::Cpu => "/proc/pressure/cpu",
            Self::Io => "/proc/pressure/io",
        };
        fs::read_to_string(path)?
            .lines()
            .find_map(|line| line.strip_prefix("some "))
            .and_then(|line| {
                line.split_whitespace()
                    .find_map(|s| s.strip_prefix("total="))
            })
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| io::Error::other("missing Linux pressure counter"))
    }
}

struct Work {
    file: File,
    data: Vec<u8>,
    copy: Vec<u8>,
    rng: Rng,
}

impl Work {
    fn unit(&mut self, kind: Kind) -> io::Result<f64> {
        let start = Instant::now();
        match kind {
            Kind::Cpu => {
                let mut x = black_box(0.372_f64);
                for _ in 0..4_194_304 {
                    x = 3.85 * x * (1.0 - x);
                }
                black_box(x);
            }
            Kind::Io => {
                // 24 fresh blocks, each flushed and read back in full. The reads
                // may hit the page cache. Only one block of disk space is needed.
                for _ in 0..24 {
                    for chunk in self.data.as_chunks_mut::<8>().0 {
                        chunk.copy_from_slice(&self.rng.bits().to_le_bytes());
                    }
                    self.file.rewind()?;
                    self.file.write_all(&self.data)?;
                    self.file.sync_data()?;
                    self.file.rewind()?;
                    self.file.read_exact(&mut self.copy)?;
                    if self.copy != self.data {
                        return Err(io::Error::other("file read-back mismatch"));
                    }
                }
            }
        }
        let seconds = start.elapsed().as_secs_f64();
        if seconds == 0.0 {
            return Err(io::Error::other("work unit below clock resolution"));
        }
        Ok(seconds)
    }

    fn baseline(&mut self, kind: Kind) -> io::Result<f64> {
        let mut samples = [0.0; 5];
        for s in &mut samples {
            *s = self.unit(kind)?;
        }
        samples.sort_unstable_by(f64::total_cmp);
        Ok(samples[2])
    }

    fn record(&mut self) -> io::Result<Vec<u8>> {
        let kinds = [Kind::Cpu, Kind::Io];
        let reference = [self.baseline(Kind::Cpu)?, self.baseline(Kind::Io)?];
        let mut csv = Vec::new();
        writeln!(
            csv,
            "job,step,elapsed_s,progress,throughput,load,limit_s,actual_s"
        )?;
        for job in 0..JOBS {
            let kind = kinds[job % 2];
            let limit = kind.limit();
            let mut samples = Vec::with_capacity(UNITS - 1);
            let mut stalled = kind.pressure()?;
            let mut previous = 0.0;
            let start = Instant::now();
            for step in 1..=UNITS {
                let unit = self.unit(kind)?;
                let elapsed = start.elapsed().as_secs_f64();
                if elapsed >= limit {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "capture budget exceeded",
                    ));
                }
                if step < UNITS {
                    let next = kind.pressure()?;
                    let delta = next
                        .checked_sub(stalled)
                        .ok_or_else(|| io::Error::other("pressure counter reset"))?;
                    // PSI updates can cross a sample boundary. Bound only the
                    // stall fraction, keeping normalized throughput untrimmed.
                    let load = (delta as f64 / (1e6 * (elapsed - previous))).min(1.0);
                    samples.push((step, elapsed, reference[job % 2] / unit, load));
                    stalled = next;
                }
                previous = elapsed;
            }
            let actual = previous;
            for (step, elapsed, throughput, load) in samples {
                let progress = step as f64 / UNITS as f64;
                writeln!(
                    csv,
                    "{job},{step},{elapsed:.9},{progress:.9},{throughput:.9},{load:.9},{limit},{actual:.9}"
                )?;
            }
        }
        Ok(csv)
    }
}

/// Emit the capture only after all measured work and scratch cleanup succeed.
/// The job's elapsed time includes sampling costs and excludes CSV formatting.
pub(crate) fn capture(out: &mut dyn Write) -> io::Result<()> {
    if !cfg!(target_os = "linux") {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "capture needs Linux PSI",
        ));
    }
    let dir = std::env::temp_dir().join(format!("purr-sensors-{}", std::process::id()));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    let path = dir.join("block");
    let run = File::options()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .and_then(|file| {
            let mut work = Work {
                file,
                data: vec![0; BLOCK],
                copy: vec![0; BLOCK],
                rng: Rng::new(0x495f_4f31),
            };
            let result = work.record();
            drop(work);
            fs::remove_file(&path)?;
            result
        });
    fs::remove_dir(dir)?;
    out.write_all(&run?)
}
