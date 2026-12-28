use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use super::*;

fn settings(file: &Path) -> TokenSettings {
    TokenSettings {
        key_file: file.to_owned(),
        ..TokenSettings::default()
    }
}

fn keyring() -> Keyring {
    Keyring {
        key: vec![7; 32],
        only_operators_mint: false,
        max_lifespan: None,
    }
}

fn me() -> (u32, String) {
    let uid = rustix::process::getuid().as_raw();
    (uid, user::by_uid(uid).unwrap().name)
}

#[test]
fn a_key_that_others_could_read_or_write_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let own = [rustix::process::geteuid().as_raw()];
    let file = dir.path().join("key");
    std::fs::write(&file, [5; 32]).unwrap();
    for (mode, ok) in [
        (0o600, true),
        (0o400, true),
        (0o440, true),
        (0o460, false),
        (0o444, false),
        (0o604, false),
        (0o601, false),
    ] {
        std::fs::set_permissions(&file, Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            Keyring::load(&settings(&file), &own).is_ok(),
            ok,
            "{mode:o}"
        );
    }
    std::fs::set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
    // Somebody else's key, unless it is root that owns it.
    let strangers = Keyring::load(&settings(&file), &[u32::MAX - 1]);
    assert_eq!(strangers.is_ok(), rustix::process::geteuid().is_root());
    for length in [0, 31, 4097] {
        std::fs::write(&file, vec![1; length]).unwrap();
        let why = Keyring::load(&settings(&file), &own).err().unwrap();
        assert!(why.contains("32 to 4096"), "{length}: {why}");
    }
    assert!(Keyring::load(&settings(&dir.path().join("none")), &own).is_err());
    assert!(
        Keyring::load(&settings(dir.path()), &own).is_err(),
        "a directory"
    );
}

fn refused(result: Result<Identity, ApiError>) -> String {
    let error = result.unwrap_err();
    assert_eq!(error.code, ErrorCode::Authentication);
    error.detail.unwrap()
}

#[test]
fn a_token_speaks_for_its_user_and_an_operators_for_others_but_never_for_root() {
    let keys = keyring();
    let (uid, name) = me();
    let now = Time::from_secs(1_000_000);
    let token = |sun: &str, scope: Option<&str>| {
        let own = if sun == "root" { "root" } else { &name };
        keys.mint(own, sun, true, Some(60), scope.map(str::to_owned), now)
            .unwrap()
    };
    let nobody_operates = |_: u32| false;
    let own = token(&name, None);
    let identity = keys.authenticate(&own, None, nobody_operates, now).unwrap();
    assert_eq!((identity.cred.uid, identity.scope), (uid, None));
    assert_eq!(
        identity.cred.groups,
        cred(&user::by_uid(uid).unwrap()).groups
    );
    let same = keys.authenticate(&own, Some(&name), nobody_operates, now);
    assert!(same.is_ok(), "naming oneself asks for nothing more");

    let narrow = token(&name, Some("fix/tester"));
    let identity = keys
        .authenticate(&narrow, None, nobody_operates, now)
        .unwrap();
    assert_eq!(identity.scope.as_deref(), Some("fix/tester"));

    // Root's token is only good for speaking for others.
    let roots = token("root", None);
    let why = refused(keys.authenticate(&roots, None, |_| true, now));
    assert_eq!(why, "no token speaks for root");
    if uid != 0 {
        let as_me = keys.authenticate(&roots, Some(&name), |u| u == 0, now);
        assert_eq!(as_me.unwrap().cred.uid, uid);
    }
    let why = refused(keys.authenticate(&own, Some("root"), |_| true, now));
    assert_eq!(why, "no token speaks for root");
    let why = refused(keys.authenticate(&own, Some("root"), nobody_operates, now));
    assert!(why.contains("operator"), "{why}");
    let why = refused(keys.authenticate(&narrow, Some("root"), |_| true, now));
    assert!(
        why.contains("operator"),
        "a narrow token stays narrow: {why}"
    );
    let why = refused(keys.authenticate(&own, Some("no-such-user"), |_| true, now));
    assert_eq!(why, "there is no user of that name");
    let stranger = token("no-such-user", None);
    let why = refused(keys.authenticate(&stranger, None, |_| true, now));
    assert_eq!(why, "there is no user of that name");

    let later = Time::from_secs(1_000_060);
    let why = refused(keys.authenticate(&own, None, nobody_operates, later));
    assert_eq!(why, "the token has expired");
    let other = Keyring {
        key: vec![8; 32],
        ..keyring()
    };
    let why = refused(other.authenticate(&own, None, nobody_operates, now));
    assert_eq!(why, "the signature of the token is wrong");
}

#[test]
fn who_may_make_a_token_and_for_how_long() {
    let now = Time::from_secs(1_000);
    let claims = |token: &str| token::peek(token).unwrap();
    let mint = |keys: &Keyring, name: &str, operator: bool, lifespan| {
        keys.mint("me", name, operator, lifespan, None, now)
    };
    let free = keyring();
    let half_an_hour = claims(&mint(&free, "me", false, None).unwrap());
    assert_eq!((half_an_hour.iat, half_an_hour.exp), (1000, 2800));
    let code = |result: Result<String, ApiError>| result.unwrap_err().code;
    assert_eq!(
        code(mint(&free, "you", false, None)),
        ErrorCode::AccessDenied
    );
    assert!(mint(&free, "you", true, None).is_ok());
    assert_eq!(code(mint(&free, "me", false, Some(0))), ErrorCode::Invalid);
    let forever = claims(&mint(&free, "me", false, Some(u64::MAX)).unwrap());
    assert_eq!(forever.exp, 1000 + i64::from(i32::MAX));

    let mut strict = keyring();
    strict.only_operators_mint = true;
    strict.max_lifespan = Some(100);
    assert_eq!(
        code(mint(&strict, "me", false, Some(10))),
        ErrorCode::AccessDenied
    );
    assert!(mint(&strict, "me", true, Some(1_000_000)).is_ok());
    let mut limited = keyring();
    limited.max_lifespan = Some(100);
    assert_eq!(
        code(mint(&limited, "me", false, Some(101))),
        ErrorCode::AccessDenied
    );
    assert!(mint(&limited, "me", false, Some(100)).is_ok());
    // The usual half hour is more than is allowed, so it is that much less.
    assert_eq!(
        claims(&mint(&limited, "me", false, None).unwrap()).exp,
        1100
    );
}
