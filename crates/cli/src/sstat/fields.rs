//! The fields `sstat` can print. `Max...` and `Ave...` look at the tasks of a step one by one,
//! as the manual has them.

use purr_core::step::TaskUsage;

use crate::running::Running;
use crate::text;

/// Every field and its width, in the order of `--helpformat`.
pub(super) const FIELDS: &str = "AllocTRES:10 AveCPU:10 AveCPUFreq:10 AveDiskRead:12 \
AveDiskWrite:12 AvePages:10 AveRSS:10 AveVMSize:10 ConsumedEnergy:14 ConsumedEnergyRaw:17 \
JobID:12 MaxDiskRead:12 MaxDiskReadNode:15 MaxDiskReadTask:15 MaxDiskWrite:12 \
MaxDiskWriteNode:16 MaxDiskWriteTask:16 MaxPages:8 MaxPagesNode:12 MaxPagesTask:14 MaxRSS:10 \
MaxRSSNode:10 MaxRSSTask:10 MaxVMSize:10 MaxVMSizeNode:14 MaxVMSizeTask:14 MinCPU:10 \
MinCPUNode:10 MinCPUTask:10 Nodelist:20 NTasks:8 Pids:20 ReqCPUFreq:10 ReqCPUFreqMin:13 \
ReqCPUFreqMax:13 ReqCPUFreqGov:13 TRESUsageInAve:14 TRESUsageInMax:14 TRESUsageInMaxNode:18 \
TRESUsageInMaxTask:18 TRESUsageInMin:14 TRESUsageInMinNode:18 TRESUsageInMinTask:18 \
TRESUsageInTot:14 TRESUsageOutAve:15 TRESUsageOutMax:15 TRESUsageOutMaxNode:19 \
TRESUsageOutMaxTask:19 TRESUsageOutMin:15 TRESUsageOutMinNode:19 TRESUsageOutMinTask:19 \
TRESUsageOutTot:15";

/// One column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Field {
    pub(super) name: &'static str,
    pub(super) width: usize,
    pub(super) right: bool,
}

pub(super) fn all_fields() -> impl Iterator<Item = Field> {
    FIELDS.split_whitespace().filter_map(|f| {
        let (name, width) = f.split_once(':')?;
        Some(Field {
            name,
            width: width.parse().ok()?,
            right: name != "JobID",
        })
    })
}

/// `name[%[-]width]`: the first field whose name starts so, in any case.
pub(super) fn field(spec: &str) -> Option<Field> {
    let (name, width) = spec
        .split_once('%')
        .map_or((spec, None), |(n, w)| (n, Some(w)));
    let lower = name.to_ascii_lowercase();
    let mut field = all_fields()
        .find(|f| !lower.is_empty() && f.name.to_ascii_lowercase().starts_with(&lower))?;
    if let Some(width) = width {
        let (left, digits) = width
            .strip_prefix('-')
            .map_or((false, width), |w| (true, w));
        field.width = digits.parse().ok()?;
        field.right = !left;
    }
    Some(field)
}

/// A measure of a task, and in which unit it is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Measure {
    Cpu,
    Rss,
    VmSize,
    Pages,
    Read,
    Written,
}

impl Measure {
    fn of(self, t: &TaskUsage) -> u64 {
        match self {
            Self::Cpu => t.cpu_us,
            Self::Rss => t.rss_kb,
            Self::VmSize => t.vsize_kb,
            Self::Pages => t.pages,
            Self::Read => t.read_bytes,
            Self::Written => t.write_bytes,
        }
    }
}

/// Which of the values of the tasks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Of {
    Max,
    Min,
    Ave,
    Total,
}

/// What a line of the table is made of.
pub(super) struct Line<'a> {
    pub(super) job: &'a str,
    pub(super) step: &'a Running,
    /// `AllocTRES`, already in words.
    pub(super) tres: &'a str,
    pub(super) no_convert: bool,
}

impl Line<'_> {
    /// The task with the most or the least of a measure, and where it is.
    fn extreme(&self, measure: Measure, of: Of) -> Option<(u64, &str, u32)> {
        let each = self.step.tasks.iter();
        let each = each.map(|(node, t)| (measure.of(t), node.as_str(), t.task));
        match of {
            // The first of equals: the lowest task.
            Of::Min => each.min_by_key(|e| (e.0, e.2)),
            Of::Max | Of::Ave | Of::Total => each.min_by_key(|e| (std::cmp::Reverse(e.0), e.2)),
        }
    }

    fn value_of(&self, measure: Measure, of: Of) -> Option<u64> {
        if self.step.tasks.is_empty() {
            return None;
        }
        let total = || {
            self.step
                .tasks
                .iter()
                .map(|t| measure.of(&t.1))
                .sum::<u64>()
        };
        match of {
            Of::Max | Of::Min => self.extreme(measure, of).map(|e| e.0),
            Of::Total => Some(total()),
            Of::Ave => total().checked_div(self.step.tasks.len() as u64),
        }
    }

    fn written(&self, measure: Measure, value: u64) -> String {
        match measure {
            Measure::Cpu => text::cpu_time(value),
            Measure::Rss | Measure::VmSize if self.no_convert => text::in_unit(value, 1, 1),
            Measure::Rss | Measure::VmSize => text::scaled(value, 1),
            Measure::Pages => text::scaled(value, 0),
            Measure::Read | Measure::Written => format!("{:.2}M", value as f64 / 1_048_576.0),
        }
    }

    fn number(&self, measure: Measure, of: Of) -> String {
        let value = self.value_of(measure, of);
        value.map_or_else(String::new, |v| self.written(measure, v))
    }

    /// `...Node` or `...Task` of the largest or smallest value.
    fn place(&self, measure: Measure, of: Of, node: bool) -> String {
        match self.extreme(measure, of) {
            Some((_, name, _)) if node => name.to_owned(),
            Some((_, _, task)) => task.to_string(),
            None => String::new(),
        }
    }

    /// `cpu=00:00:01,fs/disk=0.13M,mem=3M`, of what is measured here: reads count as input,
    /// writes as output.
    fn tres_usage(&self, out: bool, of: Of, place: Option<bool>) -> String {
        if self.step.tasks.is_empty() {
            return String::new();
        }
        let measures: &[(&str, Measure)] = if out {
            &[("fs/disk", Measure::Written)]
        } else {
            &[
                ("cpu", Measure::Cpu),
                ("fs/disk", Measure::Read),
                ("mem", Measure::Rss),
                ("pages", Measure::Pages),
                ("vmem", Measure::VmSize),
            ]
        };
        let mut items: Vec<String> = measures
            .iter()
            .map(|&(name, measure)| {
                let value = match place {
                    Some(node) => self.place(measure, of, node),
                    // Slurm writes CPU time here in whole seconds.
                    None if measure == Measure::Cpu => {
                        let us = self.value_of(measure, of).unwrap_or(0);
                        text::long_duration((us / 1_000_000).cast_signed())
                    }
                    None => self.number(measure, of),
                };
                format!("{name}={value}")
            })
            .collect();
        if let Some((memory, time)) = self.step.gpu
            && !out
            && place.is_none()
        {
            let ran = (self.ran_us() / 100).max(1);
            items.insert(2, format!("gres/gpumem={}", text::scaled(memory, 2)));
            items.insert(3, format!("gres/gpuutil={}", time / ran));
        }
        items.join(",")
    }

    fn ran_us(&self) -> u64 {
        let ran = (text::now() - self.step.start).0.max(1);
        ran.cast_unsigned().saturating_mul(1000)
    }

    pub(super) fn value(&self, name: &str) -> String {
        match name {
            "JobID" => match self.step.id {
                purr_core::job::StepId::Batch => format!("{}.batch", self.job),
                purr_core::job::StepId::Num(n) => format!("{}.{n}", self.job),
            },
            "AllocTRES" => self.tres.to_owned(),
            "NTasks" => self.step.ntasks.to_string(),
            "AveCPU" => self.number(Measure::Cpu, Of::Ave),
            "MinCPU" => self.number(Measure::Cpu, Of::Min),
            "MinCPUNode" => self.place(Measure::Cpu, Of::Min, true),
            "MinCPUTask" => self.place(Measure::Cpu, Of::Min, false),
            "MaxRSS" => self.number(Measure::Rss, Of::Max),
            "MaxRSSNode" => self.place(Measure::Rss, Of::Max, true),
            "MaxRSSTask" => self.place(Measure::Rss, Of::Max, false),
            "AveRSS" => self.number(Measure::Rss, Of::Ave),
            "MaxVMSize" => self.number(Measure::VmSize, Of::Max),
            "MaxVMSizeNode" => self.place(Measure::VmSize, Of::Max, true),
            "MaxVMSizeTask" => self.place(Measure::VmSize, Of::Max, false),
            "AveVMSize" => self.number(Measure::VmSize, Of::Ave),
            "MaxPages" => self.number(Measure::Pages, Of::Max),
            "MaxPagesNode" => self.place(Measure::Pages, Of::Max, true),
            "MaxPagesTask" => self.place(Measure::Pages, Of::Max, false),
            "AvePages" => self.number(Measure::Pages, Of::Ave),
            "MaxDiskRead" => self.number(Measure::Read, Of::Max),
            "MaxDiskReadNode" => self.place(Measure::Read, Of::Max, true),
            "MaxDiskReadTask" => self.place(Measure::Read, Of::Max, false),
            "AveDiskRead" => self.number(Measure::Read, Of::Ave),
            "MaxDiskWrite" => self.number(Measure::Written, Of::Max),
            "MaxDiskWriteNode" => self.place(Measure::Written, Of::Max, true),
            "MaxDiskWriteTask" => self.place(Measure::Written, Of::Max, false),
            "AveDiskWrite" => self.number(Measure::Written, Of::Ave),
            "AveCPUFreq" | "ConsumedEnergy" | "ConsumedEnergyRaw" => "0".to_owned(),
            "ReqCPUFreq" | "ReqCPUFreqMin" | "ReqCPUFreqMax" | "ReqCPUFreqGov" => {
                "Unknown".to_owned()
            }
            _ => {
                let Some(rest) = name.strip_prefix("TRESUsage") else {
                    return String::new();
                };
                let (out, rest) = match rest.strip_prefix("Out") {
                    Some(rest) => (true, rest),
                    None => (false, rest.strip_prefix("In").unwrap_or(rest)),
                };
                let (of, rest) = match rest.get(..3) {
                    Some("Max") => (Of::Max, &rest[3..]),
                    Some("Min") => (Of::Min, &rest[3..]),
                    Some("Ave") => (Of::Ave, &rest[3..]),
                    _ => (Of::Total, rest.get(3..).unwrap_or_default()),
                };
                let place = match rest {
                    "Node" => Some(true),
                    "Task" => Some(false),
                    _ => None,
                };
                self.tres_usage(out, of, place)
            }
        }
    }
}
