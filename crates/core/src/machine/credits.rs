//! Admission and retry share the same serialized controller state. A test
//! submission gets the same price but emits no event and takes no funds.

use super::{Caller, Core};
use crate::credits::{Order, Quote};
use crate::job::Job;
use crate::msg::{ApiError, ErrorCode, JobChange};
use crate::spec::JobSpec;
use crate::time::Span;

impl Core {
    /// Never trust a price from a client, plugin or a saved bundle. Apply
    /// any spot deferral before checking the reservation and deadline.
    pub(super) fn price_window(&self, spec: &mut JobSpec) -> Result<(), ApiError> {
        let order = spec.credit_order();
        spec.pricing = None;
        let Some(market) = self.cfg.params.market else {
            if order != Order::default() {
                return Err(ApiError::new(
                    ErrorCode::Unsupported,
                    "this site has no credit prices",
                ));
            }
            return Ok(());
        };
        let from = spec.begin.unwrap_or(self.now).max(self.now);
        let (eligible, _) = market.eligibility(from, order.spot);
        if eligible > from {
            spec.begin = Some(eligible);
        }
        spec.pricing = Some(Box::new(order));
        Ok(())
    }

    pub(super) fn credit_quote(
        &self,
        who: &Caller,
        spec: &mut JobSpec,
        limit: Span,
        tasks: usize,
    ) -> Result<Option<Quote>, ApiError> {
        let Some(market) = self.cfg.params.market else {
            return Ok(None);
        };
        let order = spec.credit_order();
        let from = spec.begin.unwrap_or(self.now).max(self.now);
        let (at, percent) = market.eligibility(from, order.spot);
        let (cpu, gpu) = self.credit_units(&spec.res);
        let too_much = || {
            ApiError::new(
                ErrorCode::Credits,
                "a priced job needs a finite, affordable time limit",
            )
        };
        let price = market
            .price(at, percent, cpu, gpu, limit)
            .ok_or_else(too_much)?;
        let required = price
            .reserve
            .checked_mul(tasks as u64)
            .ok_or_else(too_much)?;
        let balance = self
            .st
            .credits
            .get(&who.cred.uid)
            .copied()
            .unwrap_or_default();
        let left = balance.available(market.allowance);
        if order.max.is_some_and(|n| required > n) {
            return Err(ApiError::new(
                ErrorCode::Credits,
                format!("the reservation of {required} credits exceeds --max-credits"),
            ));
        }
        if required > left {
            let message = if who.scoped_token {
                format!("the reservation needs {required} credits")
            } else {
                format!("the reservation needs {required} credits, {left} available")
            };
            return Err(ApiError::new(ErrorCode::Credits, message));
        }
        spec.pricing = Some(Box::new(Order {
            contract: Some(price),
            ..order
        }));
        Ok(Some(Quote {
            price,
            tasks: tasks as u32,
            required,
            available: (!who.scoped_token).then_some(left),
        }))
    }

    /// An unfinished attempt already has the full hold. To repeat it, the
    /// debit for the elapsed part must fit alongside the next full hold.
    pub(super) fn can_fund_retry(&self, job: &Job) -> Result<(), ErrorCode> {
        let (price, market) = match (job.spec.price(), self.cfg.params.market) {
            (None, None) => return Ok(()),
            (Some(price), Some(market)) => (price, market),
            _ => return Err(ErrorCode::Credits),
        };
        let balance = self
            .st
            .credits
            .get(&job.spec.cred.uid)
            .copied()
            .unwrap_or_default();
        let extra = if job.end.is_some() {
            price.reserve
        } else {
            price.debit(job.elapsed(self.now))
        };
        if balance.spent.saturating_add(balance.reserved) > market.allowance
            || balance.available(market.allowance) < extra
        {
            return Err(ErrorCode::Credits);
        }
        Ok(())
    }

    /// An update cannot move a cheap job earlier or extend an unfunded limit.
    pub(super) fn credit_change(&self, job: &Job, change: &JobChange) -> Result<(), ApiError> {
        let Some(price) = job.spec.price() else {
            return Ok(());
        };
        let outside = match change {
            JobChange::Begin(at) => (*at).max(self.now) < price.eligible,
            JobChange::Limit(time) => {
                time.is_unlimited()
                    || price
                        .reserve
                        .checked_div(price.rate)
                        .is_none_or(|n| (time.0.max(0) as u64).div_ceil(1000) > n)
            }
            JobChange::NumNodes { .. } => true,
            JobChange::Priority(_)
            | JobChange::Nice(_)
            | JobChange::Name(_)
            | JobChange::Comment(_)
            | JobChange::Dependency(_)
            | JobChange::Partitions(_)
            | JobChange::Requeue(_)
            | JobChange::Throttle(_)
            | JobChange::Reservation(_)
            | JobChange::Account { .. }
            | JobChange::Qos(_)
            | JobChange::Licenses(_)
            | JobChange::Switches(_)
            | JobChange::Outcome(_)
            | JobChange::Deadline(_)
            | JobChange::Specialization(_) => false,
        };
        if outside {
            return Err(ApiError::new(
                ErrorCode::Credits,
                "update outside the accepted credit terms",
            ));
        }
        Ok(())
    }
}
