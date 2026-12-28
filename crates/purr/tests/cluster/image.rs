//! Stage through the real daemon file receivers on four distinct node roots.

use crate::harness::{Cluster, Plan, can_run};

const HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

#[test]
fn a_failed_relay_is_repaired_and_a_bad_cache_cannot_authorize_execution() {
    if !can_run() {
        return;
    }
    let c = Cluster::new(Plan {
        nodes: vec![2; 4],
        ..Plan::default()
    });
    let script=r#"
set -e
printf hello > source
blob=@HASH@
cache=$PWD/cache-%N
purr image stage --cache "$cache" --fanout=2 --layer "$blob" source --avoid-relay=n1 > cold
purr image stage --cache "$cache" --fanout=2 --layer "$blob" source --layer "$blob" source > warm
chmod 600 "cache-n3/$blob"
printf wrong > "cache-n3/$blob"
chmod 400 "cache-n3/$blob"
purr image stage --cache "$cache" --fanout=2 --layer "$blob" source > restored
purr image run --cache "$cache" --layer "$blob" source -- srun -n4 -N4 sh -c 'test "$(cat cache-$SLURMD_NODENAME/$PURR_IMAGE_DIGESTS)" = hello && touch "ran-$SLURMD_NODENAME"'
purr --json image run --cache "$cache" --layer "$blob" source -- echo framed > stream
printf other > bad
if purr image run --cache "$PWD/bad-%N" --layer "$blob" bad -- touch forbidden; then exit 41; fi
"#.replace("@HASH@",HELLO);
    let id = c.sbatch(&["-N4", "-n4", "-o", "out"], &script);
    assert_eq!(
        c.wait_state(id, &["COMPLETED", "FAILED"]),
        "COMPLETED",
        "{}; {} / {} / {}",
        c.read("out"),
        c.read("cold"),
        c.read("warm"),
        c.read("restored")
    );
    for i in 0..4 {
        assert_eq!(c.read(&format!("cache-n{i}/{HELLO}")), "hello");
        assert!(c.path(&format!("ran-n{i}")).exists());
    }
    assert!(!c.path("forbidden").exists());
    assert!(c.read("stream").contains("\"event\":\"result\""));
    assert!(!c.path(&format!("bad-n0/{HELLO}")).exists());
    for expected in [
        "\"seeds\":1",
        "\"peer_copies\":2",
        "\"repairs\":1",
        "\"verified_new_bytes\":20",
    ] {
        assert!(c.read("cold").contains(expected), "{}", c.read("cold"));
    }
    for expected in ["\"layers\":1", "\"hits\":4", "\"verified_new_bytes\":0"] {
        assert!(c.read("warm").contains(expected), "{}", c.read("warm"));
    }
    assert!(
        c.read("restored").contains("\"peer_copies\":1"),
        "{}",
        c.read("restored")
    );
}
