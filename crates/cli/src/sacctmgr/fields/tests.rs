use super::*;

#[test]
fn names_may_be_cut_short_or_aliased() {
    let name = |w: &str| field(w).map(|f| f.name);
    assert_eq!(name("Account"), Some("account"));
    assert_eq!(name("fairsh"), Some("share"));
    assert_eq!(name("DefQOS"), Some("defaultqos"));
    assert_eq!(name("desc"), Some("description"));
    assert_eq!(name("maxtres"), Some("maxtres"));
    assert_eq!(name("max"), None);
    assert_eq!(name(""), None);
    let read = columns("user%20,share%-4").unwrap();
    assert_eq!(read[0].width, 20);
    assert_eq!(read[1].width, -4);
    assert!(columns("nosuch").is_err());
}
