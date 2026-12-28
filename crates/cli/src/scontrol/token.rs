//! `scontrol token`: a token of one's own, or for somebody else as an operator.

use purr_net::ClientMsg;

use super::Scontrol;
use crate::agent;

impl Scontrol {
    /// `token [username=name] [lifespan=seconds|infinite] [scope=path]`.
    pub(super) fn token(&mut self, words: &[String]) {
        let (mut user, mut lifespan, mut scope) = (None, None, None);
        for word in words {
            let (key, value) = word.split_once('=').unwrap_or((word, ""));
            match key.to_ascii_lowercase().as_str() {
                "username" => user = Some(value.to_owned()),
                "lifespan" if value.eq_ignore_ascii_case("infinite") => lifespan = Some(u64::MAX),
                "lifespan" => match purr_conf::grammar::seconds(value).filter(|n| *n > 0) {
                    Some(seconds) => lifespan = Some(seconds),
                    None => {
                        return self.fail(format_args!(
                            "scontrol: error: Invalid numeric value \"{value}\" for lifespan."
                        ));
                    }
                },
                // purr's own: a token that reaches only this scope.
                "scope" if !value.is_empty() => scope = Some(agent::within(value)),
                _ => return self.fail(format_args!("scontrol: error: Invalid option: {word}")),
            }
        }
        let ask = ClientMsg::MintToken {
            user,
            lifespan,
            scope,
        };
        match self.target.connect().and_then(|mut c| c.token(&ask)) {
            Ok(token) => crate::emit(&format!("SLURM_JWT={token}\n")),
            Err(why) => self.fail(format_args!(
                "scontrol: error: slurm_fetch_token: error with request: {why}"
            )),
        }
    }
}
