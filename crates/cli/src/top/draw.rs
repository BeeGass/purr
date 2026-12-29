//! The screen as lines of text, from what the model holds. The tests read it as text.
//!
//! Every text of somebody else, a name or a reason, goes through [`text::safe`] here, so that
//! it cannot move the cursor or write to the terminal's clipboard.

use std::collections::HashMap;
use std::fmt::Write as _;

use purr_core::ids::Run;
use purr_core::job::JobState;
use purr_core::time::Time;

use super::model::{Ask, Model, Row, Screen};
use crate::gpus::{self, Card};
use crate::text;

/// How a part of a line stands out. Only bold, dim and reverse, which read well on light and
/// on dark, and three colours for states, which go without where colours are not wanted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Tone {
    #[default]
    Plain,
    Bold,
    Dim,
    /// The chosen line.
    Chosen,
    /// The line at the top.
    Title,
    Good,
    Warn,
    Bad,
}

impl Tone {
    fn code(self, color: bool) -> &'static str {
        match self {
            Self::Good if color => "0;32",
            Self::Warn if color => "0;33",
            Self::Bad if color => "0;31",
            // Without colours what is wrong still stands out.
            Self::Bold | Self::Bad => "0;1",
            Self::Dim => "0;2",
            Self::Chosen => "0;7",
            Self::Title => "0;1;7",
            Self::Plain | Self::Good | Self::Warn => "0",
        }
    }
}

/// A line of the screen.
#[derive(Clone, Debug, Default)]
pub(super) struct Line {
    parts: Vec<(Tone, String)>,
    /// What the line is padded with to the width of the screen.
    fill: Option<Tone>,
}

impl Line {
    fn of(tone: Tone, words: impl AsRef<str>) -> Self {
        let mut line = Self::default();
        line.add(tone, words);
        line
    }

    fn add(&mut self, tone: Tone, words: impl AsRef<str>) {
        let words = text::safe(words.as_ref());
        if !words.is_empty() {
            self.parts.push((tone, words.into_owned()));
        }
    }

    fn length(&self) -> usize {
        self.parts.iter().map(|p| p.1.chars().count()).sum()
    }

    /// Cuts the line to `width` characters and fills it if it is to be.
    fn fit(mut self, width: usize) -> Self {
        let mut left = width;
        self.parts.retain_mut(|(_, words)| {
            let count = words.chars().count();
            if count > left {
                *words = words.chars().take(left).collect();
            }
            left = left.saturating_sub(count);
            !words.is_empty()
        });
        if let Some(tone) = self.fill
            && left > 0
        {
            self.parts.push((tone, " ".repeat(left)));
        }
        self
    }

    /// With the codes of a terminal.
    pub(super) fn render(&self, color: bool) -> String {
        let mut out = String::new();
        let mut tone = Tone::Plain;
        for (next, words) in &self.parts {
            if *next != tone {
                tone = *next;
                let _ = write!(out, "\x1b[{}m", tone.code(color));
            }
            out.push_str(words);
        }
        if tone != Tone::Plain {
            out.push_str("\x1b[0m");
        }
        out
    }

    /// Without any codes, and without blanks at the end.
    #[cfg(test)]
    pub(super) fn text(&self) -> String {
        let all: String = self.parts.iter().map(|p| p.1.as_str()).collect();
        all.trim_end().to_owned()
    }
}

/// `9G`, `1.5G`, `512M`.
fn memory(mb: u64) -> String {
    let gigabytes = |mb: u64| {
        let g = format!("{:.1}", mb as f64 / 1024.0);
        g.strip_suffix(".0").map_or(g.clone(), str::to_owned)
    };
    match mb {
        1_048_576.. => format!("{}T", gigabytes(mb / 1024)),
        1024.. => format!("{}G", gigabytes(mb)),
        _ => format!("{mb}M"),
    }
}

fn duration(ms: i64) -> String {
    text::short_duration(ms / 1000)
}

/// The time of day, `14:32:07`.
fn clock(at: Time) -> String {
    let local = purr_sys::localtime::local(at.secs());
    format!("{:02}:{:02}:{:02}", local.hour, local.minute, local.second)
}

/// Words cut to `width` characters, with a mark where something is missing.
fn cut(words: &str, width: usize) -> String {
    if words.chars().count() <= width {
        return words.to_owned();
    }
    let kept: String = words.chars().take(width.saturating_sub(1)).collect();
    format!("{kept}~")
}

/// What runs do with their GPUs: the memory they use on all of them, and how busy they keep
/// one on average.
fn gpu_use(cards: &[Card]) -> HashMap<Run, (u64, u32, u32)> {
    let mut used: HashMap<Run, (u64, u32, u32)> = HashMap::new();
    for holder in cards.iter().flat_map(|c| &c.jobs) {
        let (Some((now, _)), Some((busy, ..))) = (holder.uses, holder.activity) else {
            continue;
        };
        let entry = used.entry(holder.run).or_default();
        entry.0 += now;
        entry.1 += u32::from(busy);
        entry.2 += 1;
    }
    used
}

/// Widths of the columns of the queue.
struct Columns {
    label: usize,
    user: usize,
    name: usize,
    note: usize,
}

/// The mark of the chosen line, the state, the time, the CPUs, the memory, and the blanks
/// between all of them.
const FIXED: usize = 2 + 1 + 1 + 2 + 1 + TIME + 1 + CPUS + 1 + MEMORY + 2;
const TIME: usize = 9;
const CPUS: usize = 7;
const MEMORY: usize = 11;

impl Columns {
    fn of(rows: &[&Row], width: usize) -> Self {
        let longest = |f: fn(&Row) -> usize| rows.iter().map(|r| f(r)).max().unwrap_or(0);
        let label = longest(|r| r.label.chars().count()).clamp(5, 14);
        let user = longest(|r| r.user.chars().count()).clamp(4, 10);
        let rest = width.saturating_sub(FIXED + label + user);
        let name = longest(|r| r.name.chars().count())
            .min(rest / 2)
            .clamp(4, 40);
        Self {
            label,
            user,
            name,
            note: rest.saturating_sub(name),
        }
    }
}

/// What a running job holds and what it uses, or a waiting one asks for.
fn usage(
    model: &Model,
    gpu: &HashMap<Run, (u64, u32, u32)>,
    row: &Row,
) -> (String, String, String) {
    let used = model.used.get(&row.run).copied();
    if !row.holds() {
        let asked = if row.gres.is_empty() {
            format!("({})", row.reason)
        } else {
            format!("({}) {}", row.reason, row.gres)
        };
        return (row.cpus.to_string(), memory(row.mem_mb), asked);
    }
    let cores = used.and_then(|u| u.cores);
    let cores = cores.map_or_else(
        || "-".to_owned(),
        |c| {
            if c >= 10.0 {
                format!("{c:.0}")
            } else {
                format!("{c:.1}")
            }
        },
    );
    let mem = used.map_or_else(|| "-".to_owned(), |u| memory(u.mem_mb));
    let mut note = row.nodes.clone();
    if !row.gres.is_empty() {
        note.push(' ');
        match gpu.get(&row.run) {
            Some(&(mb, busy, cards)) => {
                let busy = busy / cards.max(1);
                let _ = write!(note, "gpu {busy}% {}", memory(mb));
            }
            None => note.push_str(&row.gres),
        }
    }
    (
        format!("{cores}/{}", row.cpus),
        format!("{mem}/{}", memory(row.mem_mb)),
        note,
    )
}

/// `2:13:05` left of a running job, or when a waiting one is expected to start.
fn time(row: &Row, now: Time) -> String {
    if row.holds() {
        if row.stopped.1.is_some() {
            return "stopped".to_owned();
        }
        if row.limit.is_unlimited() {
            return format!("+{}", duration(row.elapsed(now).0));
        }
        let left = row.limit.0 - row.elapsed(now).0;
        return if left < 0 {
            "over".to_owned()
        } else {
            duration(left)
        };
    }
    match row.start {
        Some(at) if at > now => format!("in {}", duration((at - now).0)),
        Some(_) => "now".to_owned(),
        None => String::new(),
    }
}

fn queue_row(
    model: &Model,
    gpu: &HashMap<Run, (u64, u32, u32)>,
    row: &Row,
    columns: &Columns,
    now: Time,
    chosen: bool,
) -> Line {
    let (cpus, mem, note) = usage(model, gpu, row);
    let plain = if chosen { Tone::Chosen } else { Tone::Plain };
    let tone = |t: Tone| if chosen { Tone::Chosen } else { t };
    let state = match row.state {
        JobState::Running => Tone::Good,
        JobState::Pending if row.held => Tone::Warn,
        JobState::Pending => Tone::Plain,
        _ => Tone::Dim,
    };
    let mark = if chosen { "> " } else { "  " };
    let mut line = Line::of(
        plain,
        format!(
            "{mark}{:>label$} {:<user$} {:<name$} ",
            cut(&row.label, columns.label),
            cut(&row.user, columns.user),
            cut(&row.name, columns.name),
            label = columns.label,
            user = columns.user,
            name = columns.name,
        ),
    );
    line.add(tone(state), format!("{:<2}", row.code));
    line.add(
        plain,
        format!(
            " {:>TIME$} {:>CPUS$} {:>MEMORY$}  ",
            cut(&time(row, now), TIME),
            cut(&cpus, CPUS),
            cut(&mem, MEMORY)
        ),
    );
    line.add(tone(Tone::Dim), cut(&note, columns.note));
    line.fill = chosen.then_some(Tone::Chosen);
    line
}

/// `[######....]` with `share` of a hundred.
fn draw_bar(line: &mut Line, share: u64, width: usize) {
    let full = (share.min(100) as usize * width + 50) / 100;
    line.add(Tone::Dim, "[");
    line.add(Tone::Good, "#".repeat(full));
    line.add(Tone::Dim, ".".repeat(width - full));
    line.add(Tone::Dim, "]");
}

fn gpu_line(card: &Card, name: usize, width: usize) -> Line {
    let mut line = Line::of(
        Tone::Plain,
        format!(
            " {:<name$} ",
            format!("{}:{}", card.node, card.index),
            name = name
        ),
    );
    let compute = width.saturating_sub(name + 40).clamp(8, 30) * 2 / 3 + 4;
    let holders = card.jobs.iter().map(|h| format!("{}:{}", h.user, h.name));
    let holders: Vec<String> = holders.collect();
    let holders = holders.join(" ");
    match card.state {
        _ if !card.responding => line.add(Tone::Bad, "the node does not answer"),
        Some(state) => {
            let busy = u64::from(state.owners) + u64::from(state.guests);
            draw_bar(&mut line, busy, compute);
            line.add(Tone::Plain, format!(" {busy:>3}%  "));
            let used = state.used_mb * 100 / state.mem_mb.max(1);
            draw_bar(&mut line, used, compute / 2);
            line.add(
                Tone::Plain,
                format!(
                    " {}/{}  ",
                    memory(state.used_mb).trim_end_matches('G'),
                    memory(state.mem_mb)
                ),
            );
            line.add(Tone::Dim, holders);
        }
        // Nothing is measured while no job holds a GPU.
        None if card.jobs.is_empty() => {
            line.add(Tone::Dim, format!("free  {}", memory(card.total_mb)));
        }
        None => {
            line.add(Tone::Dim, "not measured  ");
            line.add(Tone::Dim, holders);
        }
    }
    line
}

/// What is said at the top, as much of it as fits into `room`: what matters least goes first.
fn title(model: &Model, room: usize) -> String {
    let shot = &model.shot;
    let t = shot.totals;
    let gpus = if t.gpus.1 > 0 {
        format!("  gpus {}/{}", t.gpus.0, t.gpus.1)
    } else {
        String::new()
    };
    let mem = format!("  mem {}/{}", memory(t.mem_mb.0), memory(t.mem_mb.1));
    // In the order in which they are shown; the higher the number, the sooner it goes.
    let mut parts = [
        (0, " purr top".to_owned()),
        (3, format!("  {}", shot.cluster)),
        (1, format!("  {} running  {} waiting", t.running, t.waiting)),
        (4, format!("  cpus {}/{}", t.cpus.0, t.cpus.1)),
        (5, mem),
        (2, gpus),
    ];
    for drop in [5, 4, 3, 2, 1] {
        let length: usize = parts.iter().map(|p| p.1.chars().count()).sum();
        if length <= room {
            break;
        }
        for part in parts.iter_mut().filter(|p| p.0 == drop) {
            part.1.clear();
        }
    }
    parts.iter().map(|p| p.1.as_str()).collect()
}

/// The title with the time at its right end.
fn top(model: &Model, now: Time, width: usize) -> Line {
    let time = format!(" {} ", clock(now));
    let room = width.saturating_sub(time.chars().count());
    let mut line = Line::of(Tone::Title, title(model, room)).fit(room);
    let gap = room.saturating_sub(line.length());
    line.add(Tone::Title, " ".repeat(gap));
    line.add(Tone::Title, time);
    line
}

/// The question that is asked, or what happened last, or else the keys.
fn footer(model: &Model, keys: &str) -> Line {
    match &model.ask {
        Some(Ask::Filter(words)) => {
            let mut line = Line::of(Tone::Bold, format!("filter: {words}_"));
            line.add(Tone::Dim, "   enter keeps it, esc drops it");
            line
        }
        Some(Ask::Confirm(_, question)) => Line::of(Tone::Warn, question),
        None => {
            if let Some((note, _)) = &model.note {
                return Line::of(Tone::Bold, note);
            }
            let mut line = Line::default();
            if !model.filter.is_empty() {
                line.add(Tone::Bold, format!("[filter: {}] ", model.filter));
            }
            if model.mine.is_some() {
                line.add(Tone::Bold, "[mine] ");
            }
            line.add(Tone::Dim, keys);
            line
        }
    }
}

const QUEUE_KEYS: &str =
    "q quit  enter job  c cancel  h hold  r release  / filter  m mine  g gpus  ? help";

fn queue(model: &Model, width: usize, height: usize, now: Time) -> Vec<Line> {
    let rows = model.visible();
    let columns = Columns::of(&rows, width);
    let shot = &model.shot;

    // What goes below the queue, within a share of the screen.
    let gpus = shot.cards.len().min((height / 4).max(2));
    let gpus_room = if gpus > 0 { gpus + 1 } else { 0 };
    let away = shot.out.len().min(3);
    let away_room = if away > 0 { away + 1 } else { 0 };
    // The title, the names of the columns and the keys.
    let room = height.saturating_sub(3 + gpus_room + away_room).max(1);
    let first = (model.at + 1).saturating_sub(room);

    let mut lines = vec![top(model, now, width)];
    let mut heads = Line::of(
        Tone::Bold,
        format!(
            "  {:>label$} {:<user$} {:<name$} {:<2} {:>TIME$} {:>CPUS$} {:>MEMORY$}  ",
            "JOB",
            "USER",
            "NAME",
            "ST",
            "TIME",
            "CPU",
            "MEMORY",
            label = columns.label,
            user = columns.user,
            name = columns.name,
        ),
    );
    if rows.len() > room {
        let shown = format!("{}-{} of {}", first + 1, first + room, rows.len());
        heads.add(Tone::Dim, shown);
    }
    lines.push(heads);
    let gpu = gpu_use(&shot.cards);
    let shown = rows.iter().enumerate().skip(first).take(room);
    lines.extend(shown.map(|(i, r)| queue_row(model, &gpu, r, &columns, now, i == model.at)));
    if rows.is_empty() {
        let why = if shot.rows.is_empty() {
            "  no jobs"
        } else {
            "  no job passes the filter"
        };
        lines.push(Line::of(Tone::Dim, why));
    }
    // The rest of the queue's room stays empty, so that what follows does not move.
    lines.resize(2 + room, Line::default());

    if gpus > 0 {
        let mut head = Line::of(Tone::Bold, "GPUs");
        if shot.cards.len() > gpus {
            head.add(
                Tone::Dim,
                format!("  {gpus} of {}, g shows all", shot.cards.len()),
            );
        }
        lines.push(head);
        let name = shot.cards.iter().map(|c| c.node.len() + 3);
        let name = name.max().unwrap_or(0).min(16);
        lines.extend(
            shot.cards
                .iter()
                .take(gpus)
                .map(|c| gpu_line(c, name, width)),
        );
    }
    if away > 0 {
        let mut head = Line::of(Tone::Bold, "Out of service");
        if shot.out.len() > away {
            head.add(Tone::Dim, format!("  and {} more", shot.out.len() - away));
        }
        lines.push(head);
        for node in shot.out.iter().take(away) {
            let mut line = Line::of(Tone::Plain, format!(" {}  ", node.node));
            line.add(Tone::Bad, node.state);
            if !node.reason.is_empty() {
                line.add(Tone::Plain, format!(": {}", node.reason));
            }
            if let Some((user, at)) = &node.by {
                line.add(Tone::Dim, format!("  ({user}, {})", clock(*at)));
            }
            lines.push(line);
        }
    }
    lines.truncate(height.saturating_sub(1));
    lines.resize(height.saturating_sub(1), Line::default());
    lines.push(footer(model, QUEUE_KEYS));
    lines
}

/// Text broken into lines of `width` characters at blanks, with what follows the first line
/// of each indented as far as that, and two more.
fn wrap(words: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let width = width.max(10);
    let indent = words
        .chars()
        .take_while(|c| *c == ' ')
        .count()
        .min(width / 2);
    let hang = " ".repeat(indent + 2);
    let mut line = " ".repeat(indent);
    let mut empty = true;
    for word in words.split_whitespace() {
        let length = word.chars().count();
        if !empty && line.chars().count() + 1 + length > width {
            lines.push(std::mem::replace(&mut line, hang.clone()));
            empty = true;
        }
        if !empty {
            line.push(' ');
        }
        line.push_str(word);
        empty = false;
    }
    lines.push(line);
    lines
}

fn job(model: &Model, width: usize, height: usize, now: Time) -> Vec<Line> {
    let mut lines = vec![top(model, now, width)];
    let keys = "esc back  c cancel  h hold  r release  j/k scroll the output";
    let Some(row) = model.opened_row() else {
        let id = model.opened.map_or_else(String::new, |i| i.to_string());
        lines.push(Line::of(
            Tone::Plain,
            format!("job {id} is over, or gone from memory"),
        ));
        lines.resize(height.saturating_sub(1), Line::default());
        lines.push(footer(model, keys));
        return lines;
    };
    let mut head = Line::of(Tone::Bold, format!("job {}  {}", row.label, row.name));
    head.add(Tone::Plain, format!("  {}  {}", row.user, row.word));
    if row.holds() {
        head.add(Tone::Plain, format!("  on {}", row.nodes));
    }
    lines.push(head);
    let (cpus, mem, note) = usage(model, &gpu_use(&model.shot.cards), row);
    let facts = if row.holds() {
        let left = if row.limit.is_unlimited() {
            format!("ran {}, no limit", duration(row.elapsed(now).0))
        } else {
            format!("{} left of {}", time(row, now), duration(row.limit.0))
        };
        format!(
            "{left}   cpus {cpus}   memory {mem}   {}",
            note.strip_prefix(&row.nodes).unwrap_or_default().trim()
        )
    } else {
        let when = time(row, now);
        let start = if when.is_empty() {
            "no start is known".to_owned()
        } else {
            format!("starts {when}")
        };
        format!(
            "{start}   limit {}   cpus {cpus}   memory {mem}   {note}",
            text::long_limit(row.limit)
        )
    };
    lines.push(Line::of(Tone::Plain, facts));
    let Some(detail) = &model.detail else {
        lines.push(Line::of(Tone::Dim, "asking..."));
        lines.resize(height.saturating_sub(1), Line::default());
        lines.push(footer(model, keys));
        return lines;
    };
    lines.push(Line::of(
        Tone::Dim,
        format!("directory {}", detail.directory),
    ));
    if !detail.path.is_empty() {
        lines.push(Line::of(Tone::Dim, format!("output    {}", detail.path)));
    }
    let rest = height.saturating_sub(lines.len() + 1);
    let mut why: Vec<Line> = detail
        .why
        .iter()
        .flat_map(|l| wrap(l, width))
        .map(|l| Line::of(Tone::Plain, l))
        .collect();
    // The output is what changes, so it gets at least half of the room.
    why.truncate((rest / 2).max(3));
    let output_room = rest.saturating_sub(why.len() + 2);
    if !why.is_empty() {
        lines.push(Line::of(Tone::Bold, "why"));
        lines.extend(why);
    }
    lines.push(Line::of(Tone::Bold, "output"));
    match &detail.output {
        Ok(output) => {
            let back = model.down.min(output.len().saturating_sub(output_room));
            let end = output.len() - back;
            let start = end.saturating_sub(output_room);
            lines.extend(output[start..end].iter().map(|l| Line::of(Tone::Plain, l)));
        }
        Err(why) => lines.push(Line::of(Tone::Dim, why)),
    }
    lines.truncate(height.saturating_sub(1));
    lines.resize(height.saturating_sub(1), Line::default());
    lines.push(footer(model, keys));
    lines
}

fn scrolled(body: Vec<Line>, model: &Model, width: usize, height: usize, now: Time) -> Vec<Line> {
    let mut lines = vec![top(model, now, width)];
    let room = height.saturating_sub(2);
    let skip = model.down.min(body.len().saturating_sub(room));
    lines.extend(body.into_iter().skip(skip).take(room));
    lines.resize(height.saturating_sub(1), Line::default());
    lines.push(footer(model, "esc back  j/k scroll"));
    lines
}

const HELP: &str = "\
The queue: running jobs first, with the time they have left and what they use of
what they hold (- until it is known); then waiting jobs, with when they are
expected to start and why they wait, as squeue and purr why say it.

  up down, j k      choose a job
  enter             details of the job: why, and the end of its output
  c  h  r           cancel, hold, release, after a question
  u                 take back your last cancel
  /                 filter by name, user or state (u:, n:, s: take only one)
  m                 only your own jobs
  g                 every GPU, as purr gpus shows it
  esc               back, or drop the filter
  q, ctrl-c         leave

The queue changes as the controller says what happens; what GPUs and jobs use is
read again every few seconds.";

/// The screen, `width` columns by `height` lines.
pub(super) fn screen(model: &Model, width: usize, height: usize, now: Time) -> Vec<Line> {
    let lines = if width < 40 || height < 8 {
        vec![Line::of(Tone::Plain, "the window is too small")]
    } else {
        match model.screen {
            Screen::Queue => queue(model, width, height, now),
            Screen::Job => job(model, width, height, now),
            Screen::Gpus => {
                let cards = gpus::render(&model.shot.cards);
                let body = cards.lines().map(|l| Line::of(Tone::Plain, l)).collect();
                scrolled(body, model, width, height, now)
            }
            Screen::Help => {
                let body = HELP.lines().map(|l| Line::of(Tone::Plain, l)).collect();
                scrolled(body, model, width, height, now)
            }
        }
    };
    let mut lines: Vec<Line> = lines.into_iter().map(|l| l.fit(width)).collect();
    lines.resize(height, Line::default());
    lines
}
