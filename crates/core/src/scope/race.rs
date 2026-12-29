//! A scope's rule applies only after a job in that scope has succeeded.

// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=validates condition slice non-emptiness and individual string value targets across separate checks
use serde::{Deserialize, Serialize};

use crate::outcome::{self, Condition, Op};

/// The first two tags must stay in this order. With postcard they encode the
/// previous `first_wins` field byte for byte, including on the wire.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Race {
    /// Jobs run independently.
    #[default]
    None,
    /// The first successful job ends the scope.
    FirstSuccess,
    /// Every condition must hold on the same successful attempt.
    FirstMatch(Vec<Condition>),
}

impl From<bool> for Race {
    fn from(first_wins: bool) -> Self {
        if first_wins {
            Self::FirstSuccess
        } else {
            Self::None
        }
    }
}

impl Race {
    /// Whether a reported outcome can decide this race.
    #[must_use]
    pub const fn conditional(&self) -> bool {
        matches!(self, Self::FirstMatch(_))
    }

    /// Checks the same bounded rule at the client and both admission boundaries.
    ///
    /// # Errors
    /// Rejects empty, ambiguous or excessively large rules, invalid names and
    /// non-finite targets. Ordering requires a numeric threshold.
    // GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, &'static str> contract
    pub fn check(&self) -> Result<(), &'static str> {
        let Self::FirstMatch(conditions) = self else {
            return Ok(());
        };
        if conditions.is_empty() || conditions.len() > outcome::MOST {
            return Err("--win-if takes between 1 and 32 outcome conditions");
        }
        for c in conditions {
            if !outcome::valid_key(&c.key)
                || c.value.trim().is_empty()
                || c.value.len() > outcome::VALUE
                || c.value.contains(':')
                || c.value.chars().any(char::is_control)
                || Condition::parse(&c.to_string()).as_ref() != Some(c)
            {
                return Err("invalid --win-if condition, expected NAME.OP.VALUE");
            }
            match c.value.parse::<f64>() {
                Ok(n) if !n.is_finite() => return Err("--win-if needs finite numbers"),
                Err(_) if !matches!(c.op, Op::Eq | Op::Ne) => {
                    return Err("--win-if ordering needs a numeric threshold");
                }
                _ => {} // exhaustive-ok: Result<f64, ParseFloatError> with guards
            }
        }
        Ok(())
    }

    /// Tests the final outcome of a successful job. An absent or non-finite
    /// measurement can never win, even with `ne`. A numeric target requires
    /// an actual number on the job too.
    #[must_use]
    pub fn accepts(&self, labels: &[(String, String)]) -> bool {
        match self {
            Self::None => false,
            Self::FirstSuccess => true,
            Self::FirstMatch(conditions) => {
                !conditions.is_empty()
                    && conditions.iter().all(|condition| {
                        let Some((_, value)) =
                            outcome::of(labels).find(|(k, _)| *k == condition.key)
                        else {
                            return false;
                        };
                        if value.trim().is_empty() {
                            return false;
                        }
                        match value.parse::<f64>() {
                            Ok(n) if !n.is_finite() => false,
                            Err(_) if condition.value.parse::<f64>().is_ok() => false,
                            _ => condition.holds(labels), // exhaustive-ok: Result<f64, ParseFloatError> with guards
                        }
                    })
            }
        }
    }
}

#[cfg(test)]
mod tests;
