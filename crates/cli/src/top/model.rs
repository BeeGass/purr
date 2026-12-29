//! What is on the screen and what the keys do. Nothing here talks to anyone, so the tests
//! need neither a terminal nor a controller.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use purr_core::ids::{JobId, Run};
use purr_core::job::JobState;
use purr_core::msg::JobSel;
use purr_core::time::{Span, Time};

use super::keys::Key;
use crate::gpus::Card;

/// Lines that PageUp and PageDown move by.
const PAGE: usize = 10;

/// One line of the queue: a job, or the waiting tasks of an array together.
#[derive(Clone, Debug)]
pub(super) struct Row {
    /// What an action on the line is done to.
    pub(super) sel: JobSel,
    pub(super) id: JobId,
    /// `12`, `12_3` or `12_[5-9]`.
    pub(super) label: String,
    pub(super) user: Arc<str>,
    pub(super) uid: u32,
    pub(super) name: String,
    pub(super) state: JobState,
    /// The state as squeue shows it, in two forms: `RUNNING` and `R`.
    pub(super) word: &'static str,
    pub(super) code: &'static str,
    /// Why it waits, as squeue says.
    pub(super) reason: String,
    pub(super) held: bool,
    /// When it started, or when it is expected to.
    pub(super) start: Option<Time>,
    pub(super) limit: Span,
    /// For how long it was stopped, and since when it is.
    pub(super) stopped: (Span, Option<Time>),
    /// What it holds, or asks for.
    pub(super) cpus: u32,
    pub(super) mem_mb: u64,
    /// `gpu:1`, `shard:8`, or empty.
    pub(super) gres: String,
    /// Where it runs.
    pub(super) nodes: String,
    pub(super) run: Run,
}

impl Row {
    /// Whether it holds resources.
    pub(super) fn holds(&self) -> bool {
        matches!(self.state, JobState::Running | JobState::Suspended)
    }

    /// How long it has run at `now`.
    pub(super) fn elapsed(&self, now: Time) -> Span {
        let Some(start) = self.start.filter(|_| self.holds()) else {
            return Span(0);
        };
        let (before, since) = self.stopped;
        let until = since.unwrap_or(now);
        Span(((until - start).0 - before.0).max(0))
    }

    fn matches_state(&self, word: &str) -> bool {
        self.code.eq_ignore_ascii_case(word) || self.word.eq_ignore_ascii_case(word)
    }

    /// Whether the line passes a filter: each word has to match, the name, the user or the
    /// state, or with `u:`, `n:` or `s:` only that one.
    pub(super) fn matches(&self, filter: &str) -> bool {
        let user = self.user.to_lowercase();
        let name = self.name.to_lowercase();
        filter.split_whitespace().all(|word| {
            let word = word.to_lowercase();
            match word.split_once(':') {
                Some(("u", part)) => user.contains(part),
                Some(("n", part)) => name.contains(part),
                Some(("s", state)) => {
                    self.matches_state(state) || self.word.to_lowercase().starts_with(state)
                }
                _ => user.contains(&word) || name.contains(&word) || self.matches_state(&word),
            }
        })
    }
}

/// A node that is out of service.
#[derive(Clone, Debug)]
pub(super) struct Away {
    pub(super) node: String,
    /// `drained`, `down` or `not answering`.
    pub(super) state: &'static str,
    pub(super) reason: String,
    /// Who said so, and when.
    pub(super) by: Option<(Arc<str>, Time)>,
}

/// What is taken of what there is.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Totals {
    /// Jobs that hold resources and that wait, tasks of arrays counted one by one.
    pub(super) running: usize,
    pub(super) waiting: usize,
    pub(super) cpus: (u64, u64),
    pub(super) mem_mb: (u64, u64),
    pub(super) gpus: (u64, u64),
}

/// What the cluster looked like when it was last asked.
#[derive(Default)]
pub(super) struct Shot {
    pub(super) cluster: String,
    /// The controller's clock then.
    pub(super) now: Time,
    pub(super) rows: Vec<Row>,
    pub(super) cards: Vec<Card>,
    pub(super) out: Vec<Away>,
    pub(super) totals: Totals,
}

/// What a run uses, as far as the nodes can say.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Used {
    /// Cores kept busy, once two answers have told.
    pub(super) cores: Option<f64>,
    pub(super) mem_mb: u64,
}

/// What `purr why` and the output of one job say.
#[derive(Clone, Debug)]
pub(super) struct Detail {
    pub(super) why: Vec<String>,
    /// The working directory and the file of the output, where it has one.
    pub(super) directory: String,
    pub(super) path: String,
    /// The last lines of the output, or why they cannot be shown.
    pub(super) output: Result<Vec<String>, String>,
}

/// Which screen is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Screen {
    #[default]
    Queue,
    Job,
    Gpus,
    Help,
}

/// Something that changes a job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Cancel(JobSel),
    Hold(JobSel),
    Release(JobSel),
    /// Takes back the last cancellation.
    Undo,
}

/// What the line at the bottom asks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Ask {
    /// The filter being typed.
    Filter(String),
    /// Whether to do this, in these words.
    Confirm(Action, String),
}

/// What the program has to do after a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Command {
    Quit,
    Act(Action),
    /// Show this job.
    Open(JobId),
}

/// Everything the screen is drawn from.
#[derive(Default)]
pub(super) struct Model {
    pub(super) shot: Shot,
    /// What runs use, by run.
    pub(super) used: HashMap<Run, Used>,
    pub(super) screen: Screen,
    /// The line that is chosen: its job, and its place in case the job goes.
    pub(super) chosen: Option<JobId>,
    pub(super) at: usize,
    /// How far the screen below the queue has been moved down.
    pub(super) down: usize,
    pub(super) filter: String,
    /// Only the jobs of this user.
    pub(super) mine: Option<u32>,
    pub(super) ask: Option<Ask>,
    /// What happened last, and until when it is shown.
    pub(super) note: Option<(String, Instant)>,
    /// The job of the detail screen.
    pub(super) opened: Option<JobId>,
    pub(super) detail: Option<Detail>,
}

impl Model {
    /// The lines that pass the filters.
    pub(super) fn visible(&self) -> Vec<&Row> {
        let rows = self.shot.rows.iter();
        rows.filter(|r| self.mine.is_none_or(|uid| r.uid == uid) && r.matches(&self.filter))
            .collect()
    }

    /// The chosen line, if any is shown.
    pub(super) fn current(&self) -> Option<&Row> {
        self.visible().get(self.at).copied()
    }

    /// Chooses the same job again after the lines have changed, or else the same place.
    pub(super) fn settle(&mut self) {
        let rows = self.visible();
        let found = self
            .chosen
            .and_then(|id| rows.iter().position(|r| r.id == id));
        let last = rows.len().saturating_sub(1);
        let at = found.unwrap_or(self.at).min(last);
        let chosen = rows.get(at).map(|r| r.id);
        (self.at, self.chosen) = (at, chosen);
    }

    fn go(&mut self, to: usize) {
        let rows = self.visible();
        let at = to.min(rows.len().saturating_sub(1));
        let chosen = rows.get(at).map(|r| r.id);
        (self.at, self.chosen) = (at, chosen);
    }

    /// The row of the job of the detail screen.
    pub(super) fn opened_row(&self) -> Option<&Row> {
        let id = self.opened?;
        self.shot.rows.iter().find(|r| r.id == id)
    }

    /// The job that `c`, `h` and `r` are about: the chosen one, or the one that is open.
    fn subject(&self) -> Option<&Row> {
        match self.screen {
            Screen::Queue => self.current(),
            Screen::Job => self.opened_row(),
            Screen::Gpus | Screen::Help => None,
        }
    }

    fn confirm(&mut self, what: &str, action: impl Fn(JobSel) -> Action) {
        let Some(row) = self.subject() else {
            return;
        };
        let question = format!("{what} job {} ({})? [y/N]", row.label, row.name);
        self.ask = Some(Ask::Confirm(action(row.sel.clone()), question));
    }

    fn close(&mut self) {
        self.screen = Screen::Queue;
        (self.down, self.opened, self.detail) = (0, None, None);
    }

    /// Moves what is under the title. Under a job the output follows its end, so that going
    /// up goes back from there; the other screens start at the top.
    fn scroll(&mut self, key: Key) {
        let by = if matches!(key, Key::PageUp | Key::PageDown) {
            PAGE
        } else {
            1
        };
        let up = matches!(key, Key::Up | Key::PageUp | Key::Char('k'));
        self.down = if up == (self.screen == Screen::Job) {
            self.down + by
        } else {
            self.down.saturating_sub(by)
        };
    }

    /// What a key does to the question at the bottom.
    fn answer(&mut self, ask: Ask, key: Key) -> Option<Command> {
        match ask {
            Ask::Confirm(action, _) => {
                return (key == Key::Char('y') || key == Key::Char('Y'))
                    .then_some(Command::Act(action));
            }
            Ask::Filter(mut text) => match key {
                Key::Enter => {}
                Key::Esc => self.filter.clear(),
                Key::Backspace => {
                    text.pop();
                    self.filter.clone_from(&text);
                    self.ask = Some(Ask::Filter(text));
                }
                Key::Char(c) => {
                    text.push(c);
                    self.filter.clone_from(&text);
                    self.ask = Some(Ask::Filter(text));
                }
                Key::Ctrl(_)
                | Key::Up
                | Key::Down
                | Key::Left
                | Key::PageUp
                | Key::PageDown
                | Key::Home
                | Key::End => self.ask = Some(Ask::Filter(text)),
            },
        }
        self.settle();
        None
    }

    /// Does what a key asks of the screen and says what the program has to do. `own` is the
    /// uid of whoever watches.
    pub(super) fn key(&mut self, key: Key, own: u32) -> Option<Command> {
        if key == Key::Ctrl('c') {
            return Some(Command::Quit);
        }
        if let Some(ask) = self.ask.take() {
            return self.answer(ask, key);
        }
        self.note = None;
        match (self.screen, key) {
            (Screen::Queue, Key::Char('q')) => return Some(Command::Quit),
            (Screen::Queue, Key::Up | Key::Char('k')) => self.go(self.at.saturating_sub(1)),
            (Screen::Queue, Key::Down | Key::Char('j')) => self.go(self.at + 1),
            (Screen::Queue, Key::PageUp) => self.go(self.at.saturating_sub(PAGE)),
            (Screen::Queue, Key::PageDown) => self.go(self.at + PAGE),
            (Screen::Queue, Key::Home) => self.go(0),
            (Screen::Queue, Key::End) => self.go(usize::MAX),
            (Screen::Queue, Key::Esc) => {
                self.filter.clear();
                self.settle();
            }
            (Screen::Queue, Key::Char('/')) => {
                self.ask = Some(Ask::Filter(self.filter.clone()));
            }
            (Screen::Queue, Key::Char('m')) => {
                self.mine = self.mine.is_none().then_some(own);
                self.settle();
            }
            (Screen::Queue, Key::Char('g')) => {
                (self.screen, self.down) = (Screen::Gpus, 0);
            }
            (Screen::Queue, Key::Enter) => {
                let id = self.current()?.id;
                (self.screen, self.down) = (Screen::Job, 0);
                (self.opened, self.detail) = (Some(id), None);
                return Some(Command::Open(id));
            }
            (Screen::Queue, Key::Char('?')) => (self.screen, self.down) = (Screen::Help, 0),
            (Screen::Queue | Screen::Job, Key::Char('c')) => {
                self.confirm("Cancel", Action::Cancel);
            }
            (Screen::Queue | Screen::Job, Key::Char('h')) => self.confirm("Hold", Action::Hold),
            (Screen::Queue | Screen::Job, Key::Char('r')) => {
                self.confirm("Release", Action::Release);
            }
            (Screen::Queue | Screen::Job, Key::Char('u')) => {
                let question = "Bring back what you cancelled last? What had run starts from \
                                the beginning. [y/N]";
                self.ask = Some(Ask::Confirm(Action::Undo, question.to_owned()));
            }
            (Screen::Job, Key::End) => self.down = 0,
            (
                Screen::Job | Screen::Gpus | Screen::Help,
                Key::Up | Key::Down | Key::PageUp | Key::PageDown | Key::Char('j' | 'k'),
            ) => self.scroll(key),
            (_, Key::Esc | Key::Char('q') | Key::Backspace | Key::Left) => self.close(),
            _ => {}
        }
        None
    }
}
