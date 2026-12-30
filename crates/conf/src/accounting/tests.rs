use super::*;

#[test]
fn weights_are_for_what_their_suffix_says() {
    assert_eq!(fixed_point("1"), Some(1 << 32));
    assert_eq!(fixed_point("0.25"), Some(1 << 30));
    assert_eq!(fixed_point("2.5"), Some(5 << 31));
    assert_eq!(fixed_point(".5"), Some(1 << 31));
    assert_eq!(fixed_point("x"), None);
    assert_eq!(fixed_point("."), None);
    assert_eq!(resource("Mem"), Some("mem".into()));
    assert_eq!(resource("GRES/gpu"), Some("gres/gpu".into()));
    assert_eq!(resource("gres/GPU:A100"), Some("gres/gpu:A100".into()));
    assert_eq!(resource("license/EDA"), Some("license/eda".into()));
    assert_eq!(resource("disk"), None);
}
