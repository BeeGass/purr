//! Admission is about the authenticated owner and site authority, never a
//! file lookup on the submitting host.
use super::*;
use crate::oci::Bundle;

fn job() -> JobSpec {
    JobSpec {
        oci: Bundle::parse(Some("/unavailable-on-controller/bundle"), Some("worker-8")).unwrap(),
        ..batch(1)
    }
}

fn enabled() -> ClusterConfig {
    let mut cfg = config(1);
    cfg.params.node.oci_runtime = Some("/site/runtime".into());
    cfg.params.node.constrain_cores = true;
    cfg.params.node.constrain_ram = true;
    cfg
}

#[test]
fn oci_is_optional_and_idempotency_includes_the_execution_profile() {
    assert_eq!(World::new().refuse(job()), ErrorCode::Unsupported);
    let mut spec = job();
    spec.key = Some("one".into());
    let mut w = World::with(enabled());
    let id = w.submit(spec.clone());
    assert_eq!(w.submit(spec.clone()), id);
    assert_eq!(w.job(id).spec.oci, spec.oci);
    w.restart();
    assert_eq!(w.job(id).spec.oci, spec.oci);
    spec.oci = None;
    assert_eq!(w.refuse(spec), ErrorCode::KeyReused);
}

#[test]
fn oci_does_not_attach_to_root_or_unconfined_and_managed_jobs() {
    let mut w = World::with(enabled());
    assert!(matches!(
        w.ask(ROOT, Request::Submit(Box::new(job()))),
        Reply::Refused(_)
    ));
    for mut spec in [
        JobSpec {
            throwaway: true,
            ..job()
        },
        JobSpec {
            scope: Some("work".into()),
            ..job()
        },
        JobSpec {
            argv: vec!["purr".into(), "pool".into(), "_worker".into()],
            ..job()
        },
        JobSpec {
            labels: vec![(crate::spec::BUNDLE_LABEL.into(), "data".into())],
            ..job()
        },
        JobSpec {
            tenant: Some("other".into()),
            ..job()
        },
    ] {
        spec.cred = cred(ROOT);
        assert_eq!(w.refuse(spec), ErrorCode::Unsupported);
    }
    let mut cfg = enabled();
    cfg.params.node.constrain_ram = false;
    assert_eq!(World::with(cfg).refuse(job()), ErrorCode::Unsupported);
    let mut malformed = job();
    malformed.oci.as_mut().unwrap().id = Some("-bad".into());
    assert_eq!(w.refuse(malformed), ErrorCode::Unsupported);
    let mut cfg = enabled();
    cfg.params.node.task_epilog = Some("/site/epilog".into());
    assert_eq!(World::with(cfg).refuse(job()), ErrorCode::Unsupported);
}

#[test]
fn oci_paths_and_ids_are_bounded_non_options() {
    for path in ["/", ".", "relative", "/a/../b", "/a//b", "/a\n"] {
        assert!(Bundle::parse(Some(path), None).is_err(), "{path:?}");
    }
    assert!(Bundle::parse(None, Some("slot")).is_err());
    for id in ["", "-x", ".a", "../a", "a/b", "a b", "a\n", &"x".repeat(65)] {
        assert!(Bundle::parse(Some("/bundle"), Some(id)).is_err(), "{id:?}");
    }
    assert_eq!(Bundle::parse(None, None), Ok(None));
}

#[test]
fn oci_is_absent_from_v4_submissions_and_plain_step_extras() {
    use crate::step::{Extras, Knock, StepRequest, StepSpec};
    let spec = job();
    let bytes = crate::format::reply_as(4, || postcard::to_stdvec(&spec)).unwrap();
    let decoded: JobSpec = crate::format::read_as(4, || postcard::from_bytes(&bytes)).unwrap();
    assert_eq!(decoded, batch(1));
    let extra = Extras {
        oci: spec.oci.clone(),
        ..Extras::default()
    };
    assert_eq!(
        postcard::to_stdvec(&extra).unwrap(),
        postcard::to_stdvec(&Extras::default()).unwrap()
    );
    let ask = Box::new(StepRequest {
        job: JobId(7),
        spec: StepSpec::default(),
        immediate: true,
    });
    let ordinary = Knock::StepWith(ask.clone(), Box::default());
    let isolated = Knock::OciStep(ask, Box::default(), spec.oci.unwrap());
    let bytes = postcard::to_stdvec(&isolated).unwrap();
    assert_ne!(postcard::to_stdvec(&ordinary).unwrap()[0], bytes[0]);
    assert_eq!(postcard::from_bytes::<Knock>(&bytes).unwrap(), isolated);
    assert!(postcard::from_bytes::<Knock>(&bytes[..bytes.len() - 1]).is_err());
}
