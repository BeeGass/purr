use std::path::Path;

use purr_core::plugin::{Hook, Plugin};
use purr_core::time::Span;

use crate::{ConfError, Loaded, load};

/// A configuration in `dir` with these lines in slurm.conf and purr.conf.
fn from(dir: &Path, conf: &str, own: &str) -> Result<Loaded, ConfError> {
    let slurm = format!(
        "ClusterName=c\nSlurmctldHost=h\nNodeName=n RealMemory=1\nPartitionName=p Nodes=ALL\n{conf}\n"
    );
    std::fs::write(dir.join("slurm.conf"), slurm).unwrap();
    std::fs::write(dir.join("purr.conf"), own).unwrap();
    load(&dir.join("slurm.conf"))
}

fn notices(l: &Loaded) -> Vec<(bool, String)> {
    let notices = l.notices.iter();
    notices.map(|n| (n.severe, n.text.clone())).collect()
}

#[test]
fn plugin_lines_are_read_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let own = "Plugin=policy Program=/usr/local/bin/policy Hooks=submit,modify\n\
               Plugin=scratch Program=\"/opt/s --fast\" Hooks=JOB_START,job_end \\\n\
               Timeout=2m OnFailure=allow Option=scratch Value=SIZE Help=\"local space\" \\\n\
               Option=no-scratch\n";
    let l = from(dir.path(), "", own).unwrap();
    assert_eq!(notices(&l), []);
    let [policy, scratch] = &l.cluster.params.plugins[..] else {
        panic!("{:?}", l.cluster.params.plugins);
    };
    assert_eq!(policy.name, "policy");
    assert_eq!(policy.command, ["/usr/local/bin/policy"]);
    assert_eq!(policy.hooks, [Hook::Submit, Hook::Modify]);
    assert_eq!(
        (policy.timeout, policy.allow_failure),
        (Plugin::TIMEOUT, false)
    );
    assert_eq!(scratch.command, ["/opt/s", "--fast"]);
    assert_eq!(scratch.hooks, [Hook::JobStart, Hook::JobEnd]);
    assert_eq!(scratch.timeout, Span::from_mins(2));
    assert!(scratch.allow_failure);
    let [with, without] = &scratch.options[..] else {
        panic!("{:?}", scratch.options);
    };
    assert_eq!(
        (with.name.as_str(), with.value.as_deref()),
        ("scratch", Some("SIZE"))
    );
    assert_eq!(with.help, "local space");
    assert_eq!(
        (without.name.as_str(), without.value.as_deref()),
        ("no-scratch", None)
    );
    // The nodes are told only of what they run.
    assert_eq!(l.cluster.params.node.plugins, std::slice::from_ref(scratch));
}

#[test]
fn isolated_policies_are_controller_only_and_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let loaded=from(dir.path(),"","Plugin=gate Hooks=submit,modify Wasm=/site/gate.wasm PolicyRunner=/site/run Timeout=2s\nPlugin=sink Hooks=account Socket=/run/site/sink").unwrap();
    let [gate, sink] = &loaded.cluster.params.plugins[..] else {
        panic!("both policies expected")
    };
    assert!(gate.confined() && sink.confined());
    assert_eq!(
        gate.command,
        ["/site/run", Plugin::POLICY, "wasm", "/site/gate.wasm"]
    );
    assert_eq!(gate.timeout, Span::from_secs(2));
    assert_eq!(sink.hooks, [Hook::Account]);
    assert_eq!(loaded.cluster.params.node.plugins, []);
    for wrong in [
        "Hooks=modify Wasm=relative.wasm",
        "Hooks=modify Socket=/a/../b",
        "Hooks=submit Wasm=/m Socket=/s",
        "Hooks=submit Wasm=/m Program=/a",
        "Hooks=account Wasm=/m",
        "Hooks=filter Socket=/s",
        "Hooks=filter Program=/s",
        "Hooks=submit,filter Wasm=/m",
        "Hooks=account Program=/a",
        "Hooks=account,submit Socket=/s",
        "Hooks=job_start Wasm=/m",
        "Hooks=cli_submit Wasm=/m",
        "Hooks=submit Wasm=/m Timeout=31s",
        "Hooks=submit Socket=/s OnFailure=allow",
        "Hooks=submit Socket=/s Option=path",
        "Hooks=submit Program=/x PolicyRunner=/z",
        "Hooks=submit Program=\"/x --purr-policy-v1 wasm /site/m\"",
    ] {
        assert!(
            from(dir.path(), "", &format!("Plugin=p {wrong}")).is_err(),
            "{wrong}"
        );
    }
}

#[test]
fn a_wrong_plugin_line_is_refused_with_its_line() {
    let dir = tempfile::tempdir().unwrap();
    for (own, what) in [
        ("Plugin=a Hooks=submit", "needs a Program"),
        ("Plugin=a Program=/x", "needs Hooks"),
        ("Plugin=a Program=x Hooks=submit", "full path"),
        ("Plugin=a/b Program=/x Hooks=submit", "usable plugin name"),
        (
            "Plugin=a Program=/x Hooks=submit,sumbit",
            "there is no hook",
        ),
        ("Plugin=a Program=/x Hooks=submit Timeout=0", "between"),
        ("Plugin=a Program=/x Hooks=submit Timeout=2h", "between"),
        (
            "Plugin=a Program=/x Hooks=submit OnFailure=ignore",
            "invalid value",
        ),
        (
            "Plugin=a Program=/x Hooks=submit Value=N",
            "needs an Option",
        ),
        (
            "Plugin=a Program=/x Hooks=submit Option=Big",
            "small letters",
        ),
        (
            "Plugin=a Program=/x Hooks=submit Option=b Option=b",
            "twice",
        ),
        (
            "Plugin=a Program=/x Hooks=submit Option=b\nPlugin=c Program=/x Hooks=submit Option=b",
            "twice",
        ),
        (
            "Plugin=a Program=/x Hooks=submit\nPlugin=a Program=/y Hooks=submit",
            "configured twice",
        ),
    ] {
        let e = from(dir.path(), "", own).unwrap_err();
        assert!(e.to_string().contains(what), "{own:?}: {e}");
        assert!(e.file.ends_with("purr.conf"), "{e}");
        assert_eq!(e.line, own.lines().count(), "{own:?}: {e}");
    }
    let l = from(dir.path(), "", "Plugin=a Program=/x Hooks=submit Hokks=1").unwrap();
    assert_eq!(
        notices(&l),
        [(true, "not a setting of a Plugin line".to_owned())]
    );
}

#[test]
fn the_plugins_of_slurm_are_run_by_purr_lua() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = dir.path().join("purr-lua");
    std::fs::write(&bridge, "x").unwrap();
    std::fs::write(dir.path().join("job_submit.lua"), "x").unwrap();
    std::fs::write(dir.path().join("elsewhere.lua"), "x").unwrap();
    let own = format!("LuaPlugin={}\n", bridge.display());
    let conf = format!(
        "JobSubmitPlugins=job_submit/lua\nCliFilterPlugins=lua\n\
         CliFilterParameters=cli_filter_lua_path={}/elsewhere.lua",
        dir.path().display()
    );
    let l = from(dir.path(), &conf, &own).unwrap();
    assert_eq!(notices(&l), []);
    let text = |name: &str| dir.path().join(name).display().to_string();
    let [submit, filter] = &l.cluster.params.plugins[..] else {
        panic!("{:?}", l.cluster.params.plugins);
    };
    assert_eq!(submit.name, "job_submit/lua");
    assert_eq!(
        submit.command,
        [
            text("purr-lua"),
            "job_submit".to_owned(),
            text("job_submit.lua")
        ]
    );
    assert_eq!(submit.hooks, [Hook::Submit, Hook::Modify]);
    assert_eq!(filter.name, "cli_filter/lua");
    assert_eq!(filter.command[2], text("elsewhere.lua"));
    assert_eq!(l.cluster.params.node.plugins, []);
    let shown = crate::describe(&l.cluster, None);
    let value = |name: &str| {
        let found = shown.iter().find(|(n, _)| n == name);
        found.map(|(_, v)| v.clone()).unwrap()
    };
    assert_eq!(value("JobSubmitPlugins"), "lua");
    assert_eq!(value("CliFilterPlugins"), "lua");
}

#[test]
fn a_relative_helper_and_filter_are_beside_the_configuration() {
    let dir = tempfile::tempdir().unwrap();
    for file in ["bridge", "site.lua"] {
        std::fs::write(dir.path().join(file), "x").unwrap();
    }
    let loaded = from(
        dir.path(),
        "CliFilterPlugins=lua\nCliFilterParameters=cli_filter_lua_path=site.lua",
        "LuaPlugin=bridge",
    )
    .unwrap();
    assert_eq!(notices(&loaded), []);
    let path = |name| dir.path().join(name).display().to_string();
    assert_eq!(
        loaded.cluster.params.plugins[0].command,
        [path("bridge"), "cli_filter".into(), path("site.lua")]
    );
}

#[test]
fn what_of_slurms_plugins_is_missing_is_said() {
    let dir = tempfile::tempdir().unwrap();
    let conf = "JobSubmitPlugins=lua,require_timelimit\nCliFilterPlugins=syslog";
    let own = format!("LuaPlugin={}/no-such", dir.path().display());
    let l = from(dir.path(), conf, &own).unwrap();
    let said = notices(&l);
    assert!(said.iter().all(|n| n.0), "{said:?}");
    let text: Vec<&str> = said.iter().map(|n| n.1.as_str()).collect();
    assert!(text[0].contains("purr-lua is not at"), "{text:?}");
    assert!(text[1].contains("require_timelimit"), "{text:?}");
    assert!(text[2].contains("syslog"), "{text:?}");
    assert_eq!(text.len(), 3, "{text:?}");
    // It is configured all the same, and refuses until the bridge is there.
    assert_eq!(l.cluster.params.plugins[0].name, "job_submit/lua");
}

#[test]
fn spank_plugins_are_named_as_not_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let said = |conf: &str| {
        let l = from(dir.path(), conf, "").unwrap();
        notices(&l)
    };
    assert_eq!(said(""), []);
    std::fs::write(dir.path().join("plugstack.conf"), "# nothing\n\n").unwrap();
    assert_eq!(said(""), []);
    std::fs::write(
        dir.path().join("plugstack.conf"),
        "optional /usr/lib/x.so\n",
    )
    .unwrap();
    let found = said("");
    assert!(
        found.len() == 1 && found[0].0 && found[0].1.contains("SPANK"),
        "{found:?}"
    );
    std::fs::write(dir.path().join("other.conf"), "required /usr/lib/y.so\n").unwrap();
    let found = said("PlugStackConfig=other.conf");
    assert!(
        found.len() == 1 && found[0].1.contains("other.conf"),
        "{found:?}"
    );
}
