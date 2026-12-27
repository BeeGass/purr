use super::*;

#[test]
fn options_may_stand_anywhere_and_together() {
    let args = |line: &str| split(line);
    let mut session = Session::default();
    let words = options(&mut session, args("show -Pn assoc set x=-1 -i")).unwrap();
    assert_eq!(words, ["show", "assoc", "set", "x=-1"]);
    assert_eq!(session.parsable, Some(false));
    assert!(session.immediate && !session.header);
    assert_eq!(args("a 'b c' d=\"e f\""), ["a", "'b c'", "d=\"e f\""]);
}
