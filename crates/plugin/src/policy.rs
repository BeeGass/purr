//! The fixed-size controller policy interface. Only integers can cross the
//! decision boundary. Executables use the full plugin protocol separately.

use purr_core::plugin::Hook;
pub use purr_core::plugin::policy_decision;

use crate::Value;

pub mod filter;

/// Version one has 32 signed WebAssembly i64 parameters.
pub const WIDTH: usize = 32;
/// Includes the line ending.
pub const MAX_LINE: usize = 1024;
/// A confined policy has two possible answers and no mutations.
pub const ALLOW: &str = "{}";
/// The refusal is static, even when an external server supplies it.
pub const REFUSE: &str = r#"{"refuse":"refused by site policy"}"#;

/// Numeric fields in the documented order. Constructed from a bounded list
/// of job properties in the controller. Element zero identifies the hook.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet(pub [i64; WIDTH]);

impl Packet {
    /// Return a canonical question with no extensible payload.
    #[must_use]
    pub fn line(&self) -> String {
        let hook = match self.0[0] {
            1 => Hook::Submit,
            2 => Hook::Modify,
            3 => Hook::Account,
            _ => return String::new(),
        };
        crate::question(
            hook,
            [("policy_v1", Value::Arr(self.0.map(Value::Int).into()))],
        )
        .to_string()
    }

    /// Check and re-encode all fields before forwarding anything. Extra
    /// fields and duplicates cannot be passed through to a socket listener.
    #[must_use]
    pub fn read(line: &str) -> Option<Self> {
        if line.len() >= MAX_LINE {
            return None;
        }
        let value = Value::parse(line).ok()?;
        let words = value.get("policy_v1")?.as_array()?;
        if words.len() != WIDTH {
            return None;
        }
        let mut packet = Self([0; WIDTH]);
        for (slot, v) in packet.0.iter_mut().zip(words) {
            *slot = v.as_int()?;
        }
        (packet.line() == line).then_some(packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_fixed_width_integer_questions_cross_the_boundary() {
        for op in 1..=3 {
            let mut p = Packet([i64::MIN; WIDTH]);
            p.0[0] = op;
            let s = p.line();
            assert!(s.len() < MAX_LINE);
            assert_eq!(Packet::read(&s), Some(p));
            for bad in [
                s.replace("policy_v1", "env"),
                s.replace('}', ",\"env\":\"X\"}"),
                s.replacen(&i64::MIN.to_string(), "false", 1),
                s.replacen(&i64::MIN.to_string(), "123,456", 1),
                s.replace("submit", "modify")
                    .replace("modify", "account")
                    .replace("account", "other"),
            ] {
                assert_eq!(Packet::read(&bad), None);
            }
        }
    }
}
