//! Tests of the small languages of Slurm's options, a module for each sort. The clock that
//! instants are read by is here.

use purr_core::outcome::Condition;
use purr_core::spec::{DepJob, DepTerm, Dependency};
use purr_core::time::Time;
use purr_sys::localtime::{self, Local};

use super::*;

mod readback;
mod times;
mod values;

fn local_time(year: i32, month: i32, day: i32, hour: i32, minute: i32, second: i32) -> Time {
    let t = Local {
        year,
        month,
        day,
        hour,
        minute,
        second,
        weekday: 0,
    };
    Time::from_secs(localtime::unix(&t).unwrap())
}

/// The evening on which the instants in these tests were observed with the installed `sacct`.
fn now() -> Time {
    local_time(2026, 12, 25, 23, 12, 11)
}
