//! Resolve one delegated batch submission on the controller. No caller
//! credential, login or supplementary group list from the payload is trusted.
use purr_core::machine::Caller;
use purr_core::msg::{ApiError, ErrorCode};
use purr_core::spec::{JobKind, JobSpec};
use purr_sys::user;

fn denied() -> ApiError {
    ApiError::new(
        ErrorCode::AccessDenied,
        "batch identity requires a local root connection without a token or scope",
    )
}

fn invalid() -> ApiError {
    ApiError::new(
        ErrorCode::WrongUser,
        "unknown or invalid execution user or group",
    )
}

fn numeric(text: &str) -> Result<Option<u32>, ApiError> {
    if text.is_empty() || text.len() > 255 || text.chars().any(char::is_control) {
        return Err(invalid());
    }
    if !text.bytes().all(|c| c.is_ascii_digit()) {
        return Ok(None);
    }
    text.parse::<u32>()
        .ok()
        .filter(|&n| n != u32::MAX)
        .map(Some)
        .ok_or_else(invalid)
}

pub(super) fn resolve(
    caller: &mut Caller,
    spec: &mut JobSpec,
    env: &mut Vec<u8>,
    local_root: bool,
) -> Result<(), ApiError> {
    if !local_root
        || caller.cred.uid != 0
        || caller.guest
        || caller.scope.is_some()
        || caller.scoped_token
        || spec.kind != JobKind::Batch
        || spec.group.is_some()
        || spec.dispatch.is_some()
        || spec.service.is_some()
        || spec.tied
        || spec.scope.is_some()
    {
        return Err(denied());
    }
    let identity = spec
        .res
        .extras
        .as_ref()
        .and_then(|e| e.run_as.as_deref())
        .ok_or_else(invalid)?;
    if identity.user.is_none() && identity.group.is_none() {
        return Err(invalid());
    }
    let name = identity.user.as_deref().unwrap_or("0");
    let target = match numeric(name)? {
        Some(id) => user::by_uid(id),
        None => user::by_name(name),
    }
    .filter(|u| u.uid != u32::MAX && u.gid != u32::MAX)
    .ok_or_else(invalid)?;
    let mut cred = crate::tokens::cred(&target);
    if let Some(group) = &identity.group {
        cred.gid = match numeric(group)? {
            Some(gid) => user::group_name(gid).map(|_| gid),
            None => user::group_id(group),
        }
        .filter(|&g| g != u32::MAX)
        .ok_or_else(invalid)?;
    }
    // Rebuild login variables from the same account database the controller
    // used to resolve this request. Preserve arbitrary non-UTF8 environment data.
    if env.len() > super::MAX_FILE || (!env.is_empty() && !env.ends_with(&[0])) {
        return Err(ApiError::new(
            ErrorCode::Invalid,
            "invalid delegated environment",
        ));
    }
    let vars = [
        ("HOME", &target.home),
        ("USER", &target.name),
        ("LOGNAME", &target.name),
        ("SHELL", &target.shell),
    ];
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=env.len() checked <= super::MAX_FILE (4 MiB) above
    let mut rebuilt = Vec::with_capacity(env.len());
    for pair in env.split_inclusive(|&c| c == 0) {
        let key = pair.split(|&c| c == b'=').next().unwrap_or_default();
        if !vars.iter().any(|(name, _)| name.as_bytes() == key) {
            rebuilt.extend_from_slice(pair);
        }
    }
    for (key, value) in vars {
        rebuilt.extend_from_slice(format!("{key}={value}\0").as_bytes());
    }
    *env = rebuilt;
    // Only this request uses the substituted identity. The next request
    // on the same connection still comes from its authenticated peer.
    caller.cred = cred;
    caller.name = Some(target.name.into());
    caller.root_submitter = true;
    spec.res.set_extras(|e| e.run_as = None);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::spec::{BatchIdentity, Cred};

    fn batch() -> JobSpec {
        let mut job = JobSpec::default();
        job.res.set_extras(|e| {
            e.run_as = Some(Box::new(BatchIdentity {
                user: Some("0".into()),
                group: Some("0".into()),
            }));
        });
        job
    }

    #[test]
    fn no_payload_can_elevate_a_guest_token_scope_or_nonroot_peer() {
        for flags in 0..32 {
            let mut who = Caller {
                guest: flags & 1 != 0,
                scoped_token: flags & 2 != 0,
                scope: (flags & 4 != 0).then(|| "lab".to_owned()),
                ..Caller::from(Cred {
                    uid: if flags & 8 == 0 { 0 } else { 1000 },
                    ..Cred::default()
                })
            };
            let mut spec = batch();
            assert_eq!(
                resolve(&mut who, &mut spec, &mut vec![], flags & 16 == 0).is_ok(),
                flags == 0
            );
            assert_eq!(who.root_submitter, flags == 0);
            assert_eq!(spec.res.extras.is_none(), flags == 0);
        }
    }

    #[test]
    fn invalid_numbers_do_not_fall_back_to_names_or_keep_the_invoker() {
        for value in ["", "99999999999999999", "4294967295", "12\n", "x\0y"] {
            assert!(numeric(value).is_err());
        }
        let mut spec = batch();
        spec.kind = JobKind::Run;
        assert!(
            resolve(
                &mut Caller::from(Cred::default()),
                &mut spec,
                &mut vec![],
                true
            )
            .is_err()
        );
    }
}
