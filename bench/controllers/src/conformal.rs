//! A bounded empirical calibration of the conditional upper tail.
//! Outcomes are paired with forecasts recorded before completion.
use crate::gp::{log_survival, quantile};
use std::collections::{BTreeMap, VecDeque};

#[derive(Clone, Copy)]
pub(crate) struct Ticket {
    mu: f64,
    sigma: f64,
    elapsed: f64,
    upper: f64,
    limit: f64,
}

pub(crate) struct Online {
    scores: VecDeque<f64>,
    alpha: f64,
    matched: f64,
    prior: BTreeMap<u64, f64>,
    pub used: usize,
    pub clipped: usize,
}

impl Default for Online {
    fn default() -> Self {
        Self {
            scores: VecDeque::new(),
            alpha: 0.20,
            matched: 0.8,
            prior: BTreeMap::new(),
            used: 0,
            clipped: 0,
        }
    }
}

impl Online {
    pub(crate) fn scale(&self, signature: u64) -> f64 {
        self.prior.get(&signature).copied().unwrap_or(1.0)
    }
    /// Leave the median unchanged. Interpolate a monotone upper quantile
    /// function through the empirically adjusted 80% point.
    pub(crate) fn level(&self, p: f64) -> f64 {
        if self.used == 0 {
            return p;
        }
        if p <= 0.5 {
            p
        } else if p < 0.8 {
            0.5 + (p - 0.5) * (self.matched - 0.5) / 0.3
        } else {
            self.matched + (p - 0.8) * (1.0 - self.matched) / 0.2
        }
    }
    pub(crate) fn issue(&self, mu: f64, var: f64, elapsed: f64, limit: f64) -> Ticket {
        Ticket {
            mu,
            sigma: var.sqrt(),
            elapsed,
            limit,
            upper: elapsed + quantile(mu, var, elapsed, limit, self.matched),
        }
    }
    pub(crate) fn close(&mut self, ticket: Ticket, actual: f64, signature: u64, scale: f64) {
        if !actual.is_finite()
            || actual <= ticket.elapsed
            || actual > ticket.limit
            || !ticket.sigma.is_finite()
            || ticket.sigma <= 0.0
            || !ticket.mu.is_finite()
        {
            return;
        }
        if scale.is_finite() {
            if self.prior.len() >= 128 && !self.prior.contains_key(&signature) {
                self.prior.pop_first();
            }
            self.prior.insert(signature, scale.clamp(1.0, 4.0));
        }
        // A capped or censored outcome gives no uncapped residual. Report its
        // frequency explicitly. Selection can bias the empirical coverage.
        if ticket.upper >= ticket.limit || actual >= ticket.limit {
            self.clipped += 1;
            return;
        }
        let a = (ticket.elapsed.ln() - ticket.mu) / ticket.sigma;
        let z = (actual.ln() - ticket.mu) / ticket.sigma;
        let residual = -(log_survival(z) - log_survival(a)).exp_m1();
        if !residual.is_finite() {
            return;
        }
        if self.scores.len() == 128 {
            self.scores.pop_front();
        }
        self.scores.push_back(residual.clamp(0.0, 1.0));
        let miss = f64::from(actual > ticket.upper);
        self.alpha = (self.alpha + 0.02 * (0.20 - miss)).clamp(0.01, 0.45);
        self.used += 1;
        let n = self.scores.len();
        self.matched = if n < 16 {
            1.0 - self.alpha
        } else {
            let mut scores = [0.0; 128];
            for (dst, src) in scores.iter_mut().zip(&self.scores) {
                *dst = *src
            }
            let rank = ((n + 1) as f64 * (1.0 - self.alpha)).ceil() as usize;
            if rank > n {
                0.99
            } else {
                *scores[..n]
                    .select_nth_unstable_by(rank - 1, f64::total_cmp)
                    .1
            }
        }
        .clamp(0.55, 0.99);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delayed_feedback_and_censoring_preserve_monotone_readout() {
        let mut c = Online::default();
        let prior = c.issue(5.0, 0.2, 2.0, 5000.0);
        let old = c.level(0.8);
        c.close(prior, 2000.0, 9, 3.0);
        assert!(c.level(0.8) > old);
        assert_eq!(c.scale(9), 3.0);
        let before = c.level(0.8);
        let clipped = c.issue(10.0, 0.1, 0.0, 40.0);
        c.close(clipped, 25.0, 9, 1.0);
        assert_eq!(c.level(0.8), before);
        assert_eq!((c.used, c.clipped), (1, 1));
        for i in 0..300 {
            let ticket = c.issue(3.0, 0.5, 0.0, 10000.0);
            c.close(ticket, 15.0 + (i % 10) as f64, 1, 1.0);
        }
        assert_eq!(c.scores.len(), 128);
        for p in 0..100 {
            assert!(c.level(p as f64 / 100.0) <= c.level((p + 1) as f64 / 100.0));
        }
        assert_eq!(c.level(0.5), 0.5);
    }
}
