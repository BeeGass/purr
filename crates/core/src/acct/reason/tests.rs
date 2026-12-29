use super::*;

#[test]
fn names_follow_the_limit_and_the_resource() {
    let held = |bound, tres: &str, qos| {
        let tres = TresClass::of(tres);
        Exceeded { bound, tres, qos }.name()
    };
    assert_eq!(held(Bound::GrpTres, "cpu", false), "AssocGrpCpuLimit");
    assert_eq!(held(Bound::GrpTres, "gres/gpu:a100", true), "QOSGrpGRES");
    assert_eq!(held(Bound::GrpJobs, "mem", true), "QOSGrpJobsLimit");
    assert_eq!(held(Bound::MinTresPj, "mem", true), "QOSMinMemory");
    assert_eq!(held(Bound::MaxTresPa, "node", true), "MaxNodePerAccount");
}
