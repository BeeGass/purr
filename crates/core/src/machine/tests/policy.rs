//! A placement approval is an additional hard condition, including after
//! a registry change or a restart. It never overrides a user's requirements.
use super::*;
use crate::plugin::{Permit, Profile};
use crate::spec::Constraint;

fn filtered(w: &World, ids: &[u32]) -> JobSpec {
    let mut spec = batch(1);
    let allowed = ids
        .iter()
        .map(|&node| {
            let node = NodeIdx(node);
            Permit {
                node,
                profile: Profile::of(w.core.node_config(node).unwrap()),
            }
        })
        .collect();
    spec.res.set_extras(|e| e.policy_nodes = Some(allowed));
    spec
}

#[test]
fn filters_intersect_with_required_excluded_and_preferred_nodes() {
    let mut cfg = config(3);
    cfg.nodes[0].features = vec!["fast".to_owned()];
    let mut w = World::with(cfg);
    let mut spec = filtered(&w, &[1, 2]);
    spec.res
        .set_extras(|e| e.prefer = Some(Constraint::Has("fast".into())));
    spec.res.exclude = vec!["n1".into()];
    let id = w.submit(spec.clone());
    assert_eq!(w.launches(), [(2, w.job(id).run())]);
    spec.res.nodelist = vec!["n0".into()];
    w.refuse(spec);
    let mut denied = filtered(&w, &[1, 2]);
    denied.res.constraint = Some(Constraint::Has("fast".into()));
    w.refuse(denied);
    w.refuse(filtered(&w, &[]));
}

#[test]
fn an_unavailable_permitted_node_cannot_fall_back_to_a_free_one() {
    let mut w = World::with(config(3));
    let mut all = filtered(&w, &[1]);
    all.res.cpus_per_task = Some(32);
    let first = w.submit(all);
    let second = w.submit(filtered(&w, &[1]));
    assert_eq!(w.launches(), [(1, w.job(first).run())]);
    assert_eq!(w.state(second).0, JobState::Pending);
    assert_eq!(
        w.ask(
            USER,
            Request::Update {
                jobs: JobSel::job(second),
                changes: vec![JobChange::Limit(Span::from_secs(60))]
            }
        ),
        OK
    );
    w.report(1, first, NodeEnd::Ended, 0, 0);
    assert_eq!(w.launches(), [(1, w.job(second).run())]);
    let original = w.job(second).run();
    assert_eq!(
        w.ask(
            USER,
            Request::Requeue {
                jobs: sel(second),
                hold: false,
                incomplete: false
            }
        ),
        OK
    );
    w.report(1, second, NodeEnd::Ended, 0, 15);
    assert_ne!(original, w.job(second).run());
    assert_eq!(w.launches(), [(1, w.job(second).run())]);
}

#[test]
fn reload_neither_adds_a_new_candidate_nor_reuses_a_changed_profile() {
    for restart in [false, true] {
        let mut w = World::with(config(2));
        let mut held = filtered(&w, &[1]);
        held.hold = true;
        let id = w.submit(held);
        let mut changed = config(3);
        changed.nodes[1].weight += 1;
        changed.nodes.reverse();
        w = w.reconfigure(changed, restart);
        w.hello(1, &[], Vec::new());
        w.hello(2, &[], Vec::new());
        assert_eq!(w.ask(USER, Request::Release(sel(id))), OK);
        assert_eq!(w.state(id).0, JobState::Pending);
        assert_eq!(w.launches(), []);
        let mut restored = config(3);
        restored.nodes.reverse();
        w.input(Input::Configured(Box::new(restored)));
        assert_eq!(w.launches(), [(1, w.job(id).run())]);
    }
}
