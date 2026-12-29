use super::*;

#[test]
fn a_resource_removed_from_the_last_of_its_kind_takes_the_kind_along() {
    let mut limits = Limits::default();
    limits.set_amount(Amount::GrpTres, "cpu", Some(4));
    limits.set_amount(Amount::GrpTres, "mem", Some(100));
    limits.set_amount(Amount::GrpTres, "cpu", None);
    assert_eq!(limits.amount(Amount::GrpTres, "mem"), Some(100));
    limits.set_amount(Amount::GrpTres, "mem", None);
    assert!(limits.is_empty());
    assert_eq!(tres_order("gres/gpu"), (9, "gres/gpu"));
    assert!(tres_order("node") < tres_order("billing"));
}
