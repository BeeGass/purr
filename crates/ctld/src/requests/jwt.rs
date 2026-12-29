//! Tokens: a connection that shows one, and who asks for one to be made.

use purr_core::machine::Caller;
use purr_core::msg::{ApiError, ErrorCode, Reply};
use purr_core::scope::is_within;
use purr_net::ServerMsg;

use super::Answers;
use crate::admit;
use crate::server::{Is, Server, now};
use crate::tokens::{self, Shown};

/// The longest user name a token is made for, which Linux's are far below.
const LONGEST_NAME: usize = 256;

impl Server {
    /// Makes a connection speak for whom its token names, and confines it where the token says
    /// so. Refused, it is refused all that follows.
    pub(super) fn token(
        &mut self,
        id: u64,
        caller: Caller,
        first: bool,
        token: &str,
        user: Option<&str>,
        answers: &mut Answers,
    ) {
        // Until the token is believed, whoever shows it is bounded like any user: it may come from
        // anybody, by way of a server that runs as root.
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.confined = true;
        }
        if !self.reseat(id) {
            return;
        }
        let unbelieved = |why: &str| ApiError::new(ErrorCode::Authentication, why);
        let checked = if !first || caller.scope.is_some() {
            Err(unbelieved("a token comes before anything else"))
        } else if caller.guest {
            Err(unbelieved("tokens are for the hosts of this cluster"))
        } else if let Some(keys) = &self.tokens {
            let operators = &self.core.config().params.operators;
            let operator = |uid: u32| uid == 0 || operators.contains(&uid);
            keys.authenticate(token, user, operator, now())
        } else {
            Err(unbelieved("tokens are not used here"))
        };
        let checked = checked.and_then(|identity| {
            let shown = Shown {
                until: identity.until,
                made: identity.made,
                key: self.key_changes,
                scope: identity.scope.clone(),
            };
            match self.lapsed(&shown, identity.cred.uid) {
                Some(why) => Err(unbelieved(why)),
                None => Ok((identity, shown)),
            }
        });
        // A controller without root runs the jobs of its own user only.
        let checked = checked.and_then(|(identity, shown)| {
            let served = self.uid == 0 || identity.cred.uid == self.uid;
            let why = "this controller serves only its own user";
            served
                .then_some((identity, shown))
                .ok_or_else(|| ApiError::new(ErrorCode::WrongUser, why))
        });
        let name = checked
            .as_ref()
            .ok()
            .and_then(|(who, _)| self.login_name(who.cred.uid));
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        let (identity, shown) = match checked {
            Ok(found) => found,
            Err(e) => {
                let detail = e.detail.clone().unwrap_or_default();
                let why = format!("refused a token from user {}: {detail}", caller.cred.uid);
                self.log.sparingly(why);
                peer.role = Is::Refused(Box::new(e.clone()));
                return self.owe(id, &ServerMsg::Reply(Reply::Refused(e)), answers);
            }
        };
        let caller = Caller {
            name,
            scoped_token: identity.scope.is_some(),
            ..Caller::from(identity.cred)
        };
        peer.role = Is::Client(caller.clone());
        if !self.sit_by_token(id, caller.cred.uid, shown) {
            return;
        }
        match identity.scope {
            Some(scope) => self.enter(id, caller, scope, None, answers),
            None => self.owe(id, &ServerMsg::Done(Ok(())), answers),
        }
    }

    /// Why what a token of `uid` said holds no longer.
    fn lapsed(&self, shown: &Shown, uid: u32) -> Option<&'static str> {
        if now().secs() >= shown.until {
            return Some("the token has expired");
        }
        if shown.key != self.key_changes {
            return Some("the key that signed the token is not used any more");
        }
        // A scope of the same name that was opened since is another scope.
        let scope = shown.scope.as_deref()?;
        if !self.core.token_scope_allowed(uid, scope) {
            return Some("the scope is not confined to tenant partitions");
        }
        let found = self.core.state().scopes.get(uid, scope);
        let another = found.is_none_or(|s| s.opened.secs() > shown.made)
            || self.core.state().scopes.ended(uid, scope).is_some();
        another.then_some("the scope of the token is over")
    }

    /// Why the token of a connection holds no longer, if it showed one.
    pub(crate) fn lapsed_of(&self, id: u64) -> Option<ApiError> {
        let peer = self.peers.get(&id)?;
        let (Is::Client(caller), Some(shown)) = (&peer.role, &peer.by_token) else {
            return None;
        };
        let why = self.lapsed(shown, caller.cred.uid)?;
        Some(ApiError::new(ErrorCode::Authentication, why))
    }

    /// Refuses all that comes over a connection whose token holds no longer.
    pub(crate) fn lapse(&mut self, id: u64) {
        if let Some(why) = self.lapsed_of(id)
            && let Some(peer) = self.peers.get_mut(&id)
        {
            peer.role = Is::Refused(Box::new(why));
            // Nor is it told any more news.
            self.feed.leave(id);
        }
    }

    /// Tells nothing more to who follows with a token that holds no longer, and says why.
    pub(crate) fn end_lapsed_followers(&mut self) {
        let over = |id| Some((id, self.lapsed_of(id)?));
        let ended: Vec<(u64, ApiError)> = self.feed.all().filter_map(over).collect();
        for (id, why) in ended {
            self.feed.leave(id);
            self.send(id, &ServerMsg::Reply(Reply::Refused(why)));
            self.close(id);
        }
    }

    /// Makes a token for who asks, or for somebody an operator names.
    pub(super) fn mint(
        &mut self,
        id: u64,
        caller: &Caller,
        user: Option<String>,
        lifespan: Option<u64>,
        scope: Option<String>,
        answers: &mut Answers,
    ) {
        let by_token = self.peers.get(&id).is_some_and(|p| p.by_token.is_some());
        let answer = match self.new_token(caller, by_token, user, lifespan, scope) {
            Ok(token) => ServerMsg::Token(token),
            Err(e) => ServerMsg::Reply(Reply::Refused(e)),
        };
        self.owe(id, &answer, answers);
    }

    fn new_token(
        &mut self,
        caller: &Caller,
        by_token: bool,
        user: Option<String>,
        lifespan: Option<u64>,
        scope: Option<String>,
    ) -> Result<String, ApiError> {
        let no = |code, why: &str| Err(ApiError::new(code, why));
        // Or a token that was meant to be short would last as long as its holder wants.
        if by_token {
            return no(ErrorCode::AccessDenied, "a token cannot make another");
        }
        if caller.guest {
            return no(
                ErrorCode::AccessDenied,
                "tokens are for the hosts of this cluster",
            );
        }
        if self.tokens.is_none() {
            let why = "tokens are not used here";
            return no(ErrorCode::Unsupported, why);
        }
        let Some(own) = purr_sys::user::by_uid(caller.cred.uid) else {
            return no(ErrorCode::WrongUser, "this cluster has no such user");
        };
        let name = user.unwrap_or_else(|| own.name.clone());
        // A token with a longer name would be longer than any that is taken.
        if name.len() > LONGEST_NAME {
            return no(ErrorCode::Invalid, "the name of the user is too long");
        }
        // From within a scope, only for that scope and what is below it.
        let scope = match &caller.scope {
            Some(outer) => {
                let scope = scope.unwrap_or_else(|| outer.clone());
                if !is_within(&scope, outer) || name != own.name {
                    let why = "from within a scope only its own tokens can be made";
                    return no(ErrorCode::AccessDenied, why);
                }
                Some(scope)
            }
            None => scope,
        };
        // A token for a scope that is not there would be good for nothing.
        if let Some(path) = &scope {
            admit::scope_path(path).map_err(|why| ApiError::new(ErrorCode::Invalid, why))?;
            let Some(holder) = purr_sys::user::by_name(&name) else {
                return no(ErrorCode::WrongUser, "this cluster has no such user");
            };
            self.core
                .may_enter(&Caller::from(tokens::cred(&holder)), path)?;
            if !self.core.token_scope_allowed(holder.uid, path) {
                return no(
                    ErrorCode::AccessDenied,
                    "restrict this scope to tenant partitions first",
                );
            }
        }
        let operator = self.core.is_operator(caller);
        let made = self
            .tokens
            .as_ref()
            .map(|keys| keys.mint(&own.name, &name, operator, lifespan, scope, now()));
        let token = made.unwrap_or_else(|| no(ErrorCode::Unsupported, ""))?;
        if name != own.name {
            let who = caller.cred.uid;
            self.log
                .sparingly(format!("user {who} made a token for user {name:?}"));
        }
        Ok(token)
    }
}
