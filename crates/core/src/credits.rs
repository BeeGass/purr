//! Scheduling credits are internal units. A submitted attempt has a fixed
//! per-second rate and a maximum debit. Only the controller sets those terms.

use serde::{Deserialize, Serialize};

use crate::spec::JobSpec;
use crate::state::{Inconsistent, State};
use crate::time::{Span, Time};

impl JobSpec {
    /// The applicable rate, if this is an accepted job at a priced site.
    #[must_use]
    pub fn price(&self) -> Option<Price> {
        self.pricing.as_ref()?.contract
    }

    /// User choices only. A saved or submitted price is never authoritative.
    #[must_use]
    pub fn credit_order(&self) -> Order {
        let mut order = self.pricing.as_deref().copied().unwrap_or_default();
        order.contract = None;
        order
    }
}

impl State {
    pub(crate) fn reserve_credits(
        &mut self,
        spec: &JobSpec,
        tasks: u32,
    ) -> Result<(), Inconsistent> {
        if let Some(price) = spec.price() {
            let balance = self.credits.entry(spec.cred.uid).or_default();
            price
                .reserve
                .checked_mul(u64::from(tasks))
                .and_then(|n| balance.hold(n))
                .ok_or_else(|| Inconsistent("credit reservation overflow".into()))?;
        }
        Ok(())
    }
}

/// One cluster-wide price schedule and lifetime allowance per authenticated UID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Market {
    /// Total allowance, including previous spending.
    pub allowance: u64,
    /// Credits per requested hardware thread per second.
    pub cpu: u32,
    /// Credits per requested GPU per second.
    pub gpu: u32,
    /// Start and end of the cheaper UTC hours, end exclusive.
    pub hours: (u8, u8),
    /// Percentage of the normal rate charged during those hours.
    pub percent: u8,
}

/// What a caller opts into. The contract is always replaced on submission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    /// Defer until the next cheaper window if necessary.
    pub spot: bool,
    /// Ceiling on the whole submission, including all array tasks.
    pub max: Option<u64>,
    /// Fixed for each attempt after acceptance.
    pub contract: Option<Price>,
}

/// Terms for a single task. The scheduler may cut a job short without changing its price.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Price {
    /// Credits per second of active allocation.
    pub rate: u64,
    /// Maximum debit held until the final report for this attempt.
    pub reserve: u64,
    /// Earliest start consistent with this price.
    pub eligible: Time,
    /// Percentage of the regular rate in effect when accepted.
    pub percent: u8,
}

/// Returned only to the requester. A quote never takes credits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quote {
    /// Terms for each task.
    pub price: Price,
    /// Number of tasks sharing these terms.
    pub tasks: u32,
    /// Reservation needed for the whole submission.
    pub required: u64,
    /// Available before this request, omitted for narrow tokens.
    pub available: Option<u64>,
}

/// Account record kept even after every job has left memory.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Balance {
    /// Final debits for previous attempts.
    pub spent: u64,
    /// The maximum costs of all outstanding attempts.
    pub reserved: u64,
}

impl Balance {
    /// Lowering an allowance leaves existing reservations intact.
    #[must_use]
    pub const fn available(self, allowance: u64) -> u64 {
        allowance
            .saturating_sub(self.spent)
            .saturating_sub(self.reserved)
    }

    pub(crate) fn hold(&mut self, amount: u64) -> Option<()> {
        let next = self.reserved.checked_add(amount)?;
        next.checked_add(self.spent)?;
        self.reserved = next;
        Some(())
    }

    /// A retry keeps its reservation and charges the previous attempt separately.
    pub(crate) fn settle(&mut self, price: Price, elapsed: Span, retry: bool) -> Option<()> {
        let free = self.reserved.checked_sub(price.reserve)?;
        let spent = self.spent.checked_add(price.debit(elapsed))?;
        let reserved = if retry { self.reserved } else { free };
        spent.checked_add(reserved)?;
        *self = Self { spent, reserved };
        Some(())
    }
}

/// Full or partial seconds. A job that never started has zero active time.
fn seconds(elapsed: Span) -> u64 {
    (elapsed.0.max(0) as u64).div_ceil(1000)
}

impl Price {
    /// No condition during cleanup can increase the agreed maximum.
    #[must_use]
    pub fn debit(self, elapsed: Span) -> u64 {
        self.rate.saturating_mul(seconds(elapsed)).min(self.reserve)
    }
}

impl Market {
    /// Operator-visible configuration in the syntax of `purr.conf`.
    #[must_use]
    pub fn describe(self) -> String {
        format!(
            "{} CpuRate={} GpuRate={} CheapHoursUTC={}-{} CheapPercent={}",
            self.allowance, self.cpu, self.gpu, self.hours.0, self.hours.1, self.percent
        )
    }

    /// Spot requests wait for cheap hours. The rate is locked at eligibility,
    /// even if the queue extends into a more expensive period.
    #[must_use]
    pub fn eligibility(self, from: Time, spot: bool) -> (Time, u8) {
        const HOUR: i64 = 3_600_000;
        const DAY: i64 = 24 * HOUR;
        let within = from.0.rem_euclid(DAY);
        let open = i64::from(self.hours.0) * HOUR;
        let close = i64::from(self.hours.1) * HOUR;
        let cheap = if open < close {
            (open..close).contains(&within)
        } else {
            within >= open || within < close
        };
        if cheap {
            (from, self.percent)
        } else if spot {
            (from + Span((open - within).rem_euclid(DAY)), self.percent)
        } else {
            (from, 100)
        }
    }

    /// GPU shares are in millionths, as in the scope estimator. Round up
    /// once, after combining CPU and GPU charges and applying the discount.
    #[must_use]
    pub fn price(
        self,
        eligible: Time,
        percent: u8,
        cpus: u64,
        gpu_parts: u64,
        limit: Span,
    ) -> Option<Price> {
        if limit.is_unlimited() || limit.0 <= 0 || eligible.is_far() {
            return None;
        }
        let cpu = u128::from(cpus) * u128::from(self.cpu) * 1_000_000;
        let gpu = u128::from(gpu_parts) * u128::from(self.gpu);
        let cost = (cpu + gpu).checked_mul(u128::from(percent))?;
        let rate = u64::try_from(cost.div_ceil(100_000_000)).ok()?;
        let reserve = rate.checked_mul(seconds(limit))?;
        (reserve > 0).then_some(Price {
            rate,
            reserve,
            eligible,
            percent,
        })
    }
}
