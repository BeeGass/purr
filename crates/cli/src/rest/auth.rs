//! Who a request is from, and the connection to the controller as them.
//!
//! The server holds no key and decides nothing: a token is shown to the controller as it
//! came. For a process at the other end of a Unix socket the server tells the controller who
//! the kernel says it is, which the controller takes from root and from its own user only.

use std::net::SocketAddr;
use std::time::Duration;

use purr_core::msg::{ApiError, ErrorCode};
use purr_core::spec::Cred;
use purr_net::http::Head;
use purr_net::token;

use super::options::Auth;
use super::reply::Failure;
use crate::args;
use crate::ctl::{Controller, CtlError, Target};

/// How long the controller may take to answer.
const PATIENCE: Duration = Duration::from_secs(60);

/// The other end of a connection.
#[derive(Clone, Debug)]
pub(super) enum Peer {
    /// A process of this host, as the kernel tells.
    Local(Cred),
    /// Somebody on the network, of whom only a token says anything.
    Net(SocketAddr),
}

/// What a request shows to say who it is from.
#[derive(Debug)]
pub(super) enum Proof {
    Token { token: String, user: Option<String> },
    Kernel(Cred),
}

/// A field that may say who the request is from, at most once and not empty. What says two
/// things, or nothing, is not acted on: not the first of them either.
fn single<'h>(head: &'h Head, name: &str) -> Result<Option<&'h str>, Failure> {
    let mut all = head.fields.iter().filter(|f| f.0 == name);
    let found = all.next().map(|f| f.1.trim());
    if all.next().is_some() || found.is_some_and(str::is_empty) {
        return Err(Failure::bad(format!("{name} is given twice or is empty")));
    }
    Ok(found)
}

/// Slurm also takes its token as `Authorization: Bearer`.
fn bearer(head: &Head) -> Result<Option<&str>, Failure> {
    let Some(shown) = single(head, "authorization")? else {
        return Ok(None);
    };
    let (scheme, token) = shown.split_once(' ').unwrap_or((shown, ""));
    // Another scheme is what a proxy in front may have asked for.
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Ok(None);
    }
    match token.trim() {
        "" => Err(Failure::bad("authorization has no token")),
        token => Ok(Some(token)),
    }
}

/// What the request shows, if it may be believed here.
pub(super) fn proof(head: &Head, peer: &Peer, auth: Auth) -> Result<Proof, Failure> {
    let unbelieved = |why: &str| {
        let why = ApiError::new(ErrorCode::Authentication, why);
        Failure::refused(&why, "auth")
    };
    let named = single(head, "x-slurm-user-name")?;
    let token = match (single(head, "x-slurm-user-token")?, bearer(head)?) {
        (Some(_), Some(_)) => return Err(Failure::bad("there are two tokens")),
        (token, bearer) => token.or(bearer),
    };
    match (token, peer) {
        (Some(token), _) if auth.jwt => Ok(Proof::Token {
            token: token.to_owned(),
            user: named.map(str::to_owned),
        }),
        (Some(_), _) => Err(unbelieved("tokens are not accepted here")),
        (None, Peer::Local(cred)) if auth.local => {
            // The kernel says who it is; a name that says otherwise is not acted on.
            if named.is_some_and(|name| args::uid(name) != Some(cred.uid)) {
                return Err(unbelieved("that user needs a token"));
            }
            Ok(Proof::Kernel(cred.clone()))
        }
        (None, _) => Err(unbelieved("there is no token")),
    }
}

/// Who a request is from.
#[derive(Debug)]
pub(super) struct Who {
    pub(super) user: String,
    pub(super) group: String,
    pub(super) uid: u32,
    pub(super) gids: Vec<u32>,
    /// When the token is over, in seconds since 1970.
    pub(super) until: Option<i64>,
}

/// The way to the controller for one request, opened when it is first needed.
#[derive(Debug)]
pub(super) struct Way {
    proof: Proof,
    open: Option<Controller>,
}

impl Way {
    pub(super) const fn new(proof: Proof) -> Self {
        Self { proof, open: None }
    }

    /// The connection to the controller, which speaks for whom the request is from.
    pub(super) fn ctl(&mut self) -> Result<&mut Controller, CtlError> {
        match &mut self.open {
            Some(ctl) => Ok(ctl),
            none => Ok(none.insert(connect(&self.proof)?)),
        }
    }

    /// Drops the connection, so that the next use opens another.
    pub(super) fn hang_up(&mut self) {
        self.open = None;
    }

    /// Who that is. The name of a token is only to be relied on once the controller has taken
    /// it, so call [`Self::ctl`] first.
    pub(super) fn who(&self) -> Who {
        match &self.proof {
            Proof::Kernel(cred) => {
                let user = purr_sys::user::by_uid(cred.uid);
                let mut gids = cred.groups.clone();
                gids.push(cred.gid);
                Who {
                    user: user.map_or_else(|| cred.uid.to_string(), |u| u.name),
                    group: purr_sys::user::group_name(cred.gid).unwrap_or_default(),
                    uid: cred.uid,
                    gids,
                    until: None,
                }
            }
            Proof::Token { token, user } => {
                let claims = token::peek(token);
                let until = claims.as_ref().map(|c| c.exp);
                let name = user.clone().or_else(|| claims.map(|c| c.sun));
                let name = name.unwrap_or_default();
                let found = purr_sys::user::by_name(&name);
                let gids = found.as_ref().map(purr_sys::user::groups_of);
                Who {
                    // `groups_of` has the primary group among them.
                    group: found
                        .as_ref()
                        .and_then(|u| purr_sys::user::group_name(u.gid))
                        .unwrap_or_default(),
                    uid: found.map_or(u32::MAX, |u| u.uid),
                    gids: gids.unwrap_or_default(),
                    user: name,
                    until,
                }
            }
        }
    }
}

fn connect(proof: &Proof) -> Result<Controller, CtlError> {
    let target = Target::own();
    let mut ctl = match proof {
        Proof::Token { token, user } => {
            target.connect_for(None, Some((token.clone(), user.clone())))?
        }
        Proof::Kernel(cred) => target.connect_for(Some(cred.clone()), None)?,
    };
    ctl.conn().stream().set_read_timeout(Some(PATIENCE))?;
    // A token is judged now, before anything more is taken from whoever sent it.
    ctl.entered()?;
    Ok(ctl)
}
