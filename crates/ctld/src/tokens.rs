//! Tokens (`AuthAltTypes=auth/jwt`): whom they speak for, and new ones. Only the controller
//! has the key. See `docs/design/access.md`.

use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

use purr_core::msg::{ApiError, ErrorCode};
use purr_core::spec::Cred;
use purr_core::time::Time;
use purr_net::token::{self, Claims};
use purr_sys::user::{self, User};

/// What the configuration says about tokens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TokenSettings {
    /// The file with the HS256 key (`jwt_key`).
    pub key_file: PathBuf,
    /// Only operators make tokens (`disable_token_creation`).
    pub only_operators_mint: bool,
    /// The longest life of a token that somebody else makes (`max_token_lifespan`), in seconds.
    pub max_lifespan: Option<u64>,
}

/// How long a token lives that nobody has said otherwise about.
const LIFESPAN: u64 = 1800;

/// What `lifespan=infinite` stands for.
const FOREVER: u64 = 0x7fff_ffff;

/// The shortest key that HS256 may be used with (RFC 7518 section 3.2), and a length that no
/// key exceeds.
const KEY: std::ops::RangeInclusive<u64> = 32..=4096;

/// The key, and what may be done with it.
pub(crate) struct Keyring {
    key: Vec<u8>,
    only_operators_mint: bool,
    max_lifespan: Option<u64>,
}

impl Drop for Keyring {
    fn drop(&mut self) {
        self.key.fill(0);
        let _ = std::hint::black_box(self.key.as_mut_slice());
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// What a connection's token was good for, kept to see at each message and before any news that
/// it still is.
#[derive(Clone, Debug)]
pub(crate) struct Shown {
    /// From this second on it is worth nothing.
    pub(crate) until: i64,
    /// When it was made: a scope that was opened later is another one, whatever its name.
    pub(crate) made: i64,
    /// How often the key had changed when it was checked.
    pub(crate) key: u64,
    /// The only scope that it reaches.
    pub(crate) scope: Option<String>,
}

/// Whom a connection speaks for after its token was accepted.
#[derive(Debug)]
pub(crate) struct Identity {
    pub(crate) cred: Cred,
    /// The only scope that the token reaches.
    pub(crate) scope: Option<String>,
    /// See [`Shown::until`] and [`Shown::made`].
    pub(crate) until: i64,
    pub(crate) made: i64,
}

impl Keyring {
    /// Reads the key. It must be kept from everybody but its owner and perhaps a group, and the
    /// owner must be root or one of `owners`.
    pub(crate) fn load(settings: &TokenSettings, owners: &[u32]) -> Result<Self, String> {
        let path = &settings.key_file;
        let at = |why: &str| format!("the key for tokens, {}: {why}", path.display());
        let mut file = std::fs::File::options()
            .read(true)
            // Not a FIFO that somebody left to block the controller.
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open(path)
            .map_err(|e| at(&e.to_string()))?;
        let meta = file.metadata().map_err(|e| at(&e.to_string()))?;
        if !meta.is_file() {
            return Err(at("not a file"));
        }
        if meta.uid() != 0 && !owners.contains(&meta.uid()) {
            return Err(at("must belong to root or to the controller's user"));
        }
        if meta.mode() & 0o027 != 0 {
            return Err(at("must not be open to others, nor writable by its group"));
        }
        if !KEY.contains(&meta.len()) {
            return Err(at("must hold 32 to 4096 bytes"));
        }
        let mut key = Vec::new();
        file.read_to_end(&mut key).map_err(|e| at(&e.to_string()))?;
        Ok(Self {
            key,
            only_operators_mint: settings.only_operators_mint,
            max_lifespan: settings.max_lifespan,
        })
    }

    /// What signs: a token of another key is not believed.
    pub(crate) fn key(&self) -> &[u8] {
        &self.key
    }

    /// Whom `token` speaks for. An operator's token may name somebody else in `asked`, whom it
    /// then stands for; `operator` says who is one. No token speaks for root.
    pub(crate) fn authenticate(
        &self,
        token: &str,
        asked: Option<&str>,
        operator: impl Fn(u32) -> bool,
        now: Time,
    ) -> Result<Identity, ApiError> {
        let refused = |why: String| ApiError::new(ErrorCode::Authentication, why);
        let claims =
            token::verify(&self.key, token, now.secs()).map_err(|e| refused(e.to_string()))?;
        let subject = user::by_name(&claims.sun)
            .ok_or_else(|| refused("there is no user of that name".into()))?;
        let user = match asked.filter(|name| *name != claims.sun) {
            None => subject,
            Some(name) => {
                if !operator(subject.uid) || claims.scope.is_some() {
                    return Err(refused(
                        "only an operator's token may speak for somebody else".into(),
                    ));
                }
                user::by_name(name)
                    .ok_or_else(|| refused("there is no user of that name".into()))?
            }
        };
        if user.uid == 0 {
            return Err(refused("no token speaks for root".into()));
        }
        Ok(Identity {
            cred: cred(&user),
            scope: claims.scope,
            until: claims.exp,
            made: claims.iat,
        })
    }

    /// A token for `name`. `operator`: an operator asks, whom no limit binds; `own` is who
    /// asks. Whether `scope` may be had is up to the caller.
    pub(crate) fn mint(
        &self,
        own: &str,
        name: &str,
        operator: bool,
        lifespan: Option<u64>,
        scope: Option<String>,
        now: Time,
    ) -> Result<String, ApiError> {
        let denied = |why: &str| Err(ApiError::new(ErrorCode::AccessDenied, why));
        if !operator && name != own {
            return denied("only an operator makes tokens for other users");
        }
        if !operator && self.only_operators_mint {
            return denied("token creation is disabled");
        }
        let most = self.max_lifespan.filter(|_| !operator);
        // Without a word about it, as long as usual or as long as allowed.
        let lifespan = lifespan.unwrap_or_else(|| most.map_or(LIFESPAN, |m| m.min(LIFESPAN)));
        if lifespan == 0 {
            return Err(ApiError::new(ErrorCode::Invalid, "a lifespan of zero"));
        }
        if let Some(most) = most.filter(|most| lifespan > *most) {
            return denied(&format!("the longest lifespan allowed is {most} seconds"));
        }
        let iat = now.secs();
        let exp = iat.saturating_add_unsigned(lifespan.min(FOREVER));
        let claims = Claims {
            sun: name.to_owned(),
            iat,
            exp,
            scope,
        };
        Ok(token::sign(&self.key, &claims))
    }
}

/// What a connection of this user is known by.
pub(crate) fn cred(user: &User) -> Cred {
    Cred {
        uid: user.uid,
        gid: user.gid,
        groups: user::groups_of(user),
    }
}

#[cfg(test)]
mod tests;
