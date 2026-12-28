use super::*;

#[test]
fn changing_accounting_records_never_expands_read_only_selectors() {
    for verb in [words::Verb::Modify, words::Verb::Delete] {
        for list in ["name=lab*", "partition=dev[1,2]", "account=lab?"] {
            let items = words::items(&[list.into()]);
            assert!(change::operation(verb, words::Subject::User, &items).is_err());
        }
    }
}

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
