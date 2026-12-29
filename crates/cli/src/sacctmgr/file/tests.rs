use super::*;

#[test]
fn colons_in_quotes_do_not_split() {
    assert_eq!(
        parts("a - 'x':b='1:00':c=2"),
        ["a - 'x'", "b='1:00'", "c=2"]
    );
}
