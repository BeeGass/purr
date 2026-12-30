//! Site-bound dispatch permits. The signed bytes have a dedicated domain
//! and never form a login credential.

use purr_core::federation::Dispatch;
use purr_core::spec::JobSpec;
use sha2::{Digest, Sha256};

use crate::token;

// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, String> error contract
/// Identify the submitted request before site plugins. The envelope is
/// separate. Account identity comes from the connection.
///
/// # Errors
/// Returns an error if `spec` already carries a federation dispatch or serialization fails.
pub fn fingerprint(spec: &JobSpec, script: &[u8], env: &[u8]) -> Result<[u8; 32], String> {
    if spec.dispatch.is_some() {
        return Err("nested federation dispatch".into());
    }
    // A permanent key pinned under protocol 4 may never have reached its
    // destination. Keep its exact request bytes whenever the old layout
    // represents the complete request. Compare by value to include future
    // nested fields without maintaining a second list of admission options.
    let legacy =
        purr_core::format::reply_as(4, || crate::wire::to_vec(spec)).map_err(|e| e.to_string())?;
    let exact = purr_core::format::read_as(
        4,
        || matches!(postcard::take_from_bytes::<JobSpec>(&legacy), Ok((old, [])) if &old == spec),
    );
    let mut hash = Sha256::new();
    let spec = if exact {
        hash.update(b"purr/federation/job/v1\0");
        legacy
    } else {
        hash.update(b"purr/federation/job/v2\0");
        crate::wire::to_vec(spec).map_err(|e| e.to_string())?
    };
    for part in [spec.as_slice(), script, env] {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    Ok(hash.finalize().into())
}

fn mac(key: &[u8], dispatch: &Dispatch) -> Option<[u8; 32]> {
    let mut message = b"purr/federation/permit/v1\0".to_vec();
    message =
        postcard::to_extend(&(&dispatch.route, dispatch.cancel, dispatch.until), message).ok()?;
    Some(token::hmac(key, &message))
}

/// Called by the authority after its binding is durable.
#[must_use]
pub fn issue(key: &[u8], dispatch: &mut Dispatch) -> bool {
    let Some(proof) = mac(key, dispatch) else {
        return false;
    };
    dispatch.seal = proof;
    true
}

/// Verify and scrub an authenticator before handing work to the controller.
#[must_use]
pub fn open(key: &[u8], dispatch: &mut Dispatch) -> bool {
    let proof = std::mem::take(&mut dispatch.seal);
    mac(key, dispatch).is_some_and(|expected| token::same(&expected, &proof))
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::federation::Route;
    use purr_core::time::Time;

    #[test]
    fn a_pinned_v4_request_survives_an_upgrade_without_dropping_new_fields() {
        let mut original = JobSpec {
            name: "retained".into(),
            requeue: Some(false),
            ..JobSpec::default()
        };
        let id = |spec: &JobSpec| fingerprint(spec, b"job", b"env").unwrap();
        // Produced by the protocol-4 encoder, once with no extras and once
        // with a populated Extras record followed by the rest of JobSpec.
        assert_eq!(
            crate::layer::hex(&id(&original)),
            "bb023ef84b307b9da716af76a692644457f9c562988330b363aa31a663ba28cf"
        );
        original.res.set_extras(|e| e.cpus_per_gpu = Some(2));
        let pinned = id(&original);
        assert_eq!(
            crate::layer::hex(&pinned),
            "8f3f688951eca6243ef9c15dfecd2cb012b31834da3b92847fea515c8533cc81"
        );
        let mut seen = std::collections::BTreeSet::from([pinned]);
        for change in 0..7 {
            let mut job = original.clone();
            match change {
                0 => job.mail = purr_core::mail::Plan::parse(Some("END"), Some("owner")).unwrap(),
                1 => job.oci = purr_core::oci::Bundle::parse(Some("/bundle"), None).unwrap(),
                2 => job
                    .res
                    .set_extras(|e| e.require_tenant = Some("isolated".into())),
                3 => job.res.set_extras(|e| e.run_as = Some(Box::default())),
                4 => job.res.set_extras(|e| {
                    e.specialization = Some(purr_core::specialization::Request::Cores(0));
                }),
                5 => {
                    job.race_join = Some(Box::new(purr_core::scope::Join {
                        path: "experiment".into(),
                        opened: Time(27),
                        rule: purr_core::scope::Race::FirstSuccess,
                    }));
                }
                _ => job.res.set_extras(|e| e.cpus_per_gpu = Some(3)),
            }
            assert!(
                seen.insert(id(&job)),
                "change {change} reused another request"
            );
        }
    }

    #[test]
    fn approvals_are_for_one_operation_login_site_payload_and_expiry() {
        let spec = JobSpec::default();
        let digest = fingerprint(&spec, b"job", b"x").unwrap();
        assert_ne!(digest, fingerprint(&spec, b"jo", b"bx").unwrap());
        let route = Route {
            federation: "site".into(),
            home: "a".into(),
            site: "b".into(),
            owner: "alice".into(),
            key: "k".into(),
            digest,
            dataset: None,
            fabric: None,
            staged: false,
        };
        let mut grant = Dispatch {
            route,
            cancel: false,
            until: Time(10),
            seal: [0; 32],
        };
        let key = [12; 32];
        assert!(issue(&key, &mut grant));
        for field in 0..6 {
            let mut copy = grant.clone();
            match field {
                0 => copy.cancel = true,
                1 => copy.route.owner = "bob".into(),
                2 => copy.route.site = "a".into(),
                3 => copy.route.digest[0] ^= 1,
                4 => copy.until = Time(11),
                _ => copy.route.staged = true,
            }
            assert!(!open(&key, &mut copy));
            assert_eq!(copy.seal, [0; 32]);
        }
        assert!(!open(&[15; 32], &mut grant.clone()));
        assert!(open(&key, &mut grant));
        assert_eq!(grant.seal, [0; 32]);
    }
}
