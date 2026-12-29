use super::*;

fn given(list: &[(Key, &str)]) -> Vec<Sourced> {
    let value = |v: &str| (!v.is_empty()).then(|| v.to_owned());
    list.iter()
        .map(|(key, v)| (Source::Cli, *key, value(v)))
        .collect()
}

fn set(json: &str) -> Vec<(String, Value)> {
    let value = Value::parse(json).unwrap();
    value.as_object().unwrap().to_vec()
}

fn changed(options: &[(Key, &str)], answer: &str) -> Result<Vec<Sourced>, String> {
    let mut options = given(options);
    let before = options.clone();
    let done = apply(
        &table(Cmd::Sbatch),
        &set(answer),
        Source::Plugin,
        &mut options,
    );
    if done.is_err() {
        assert_eq!(
            options, before,
            "nothing of an answer that cannot be is taken"
        );
    }
    done.map(|()| options)
}

#[test]
fn what_is_set_replaces_every_earlier_setting() {
    let options = [
        (Key::Partition, "a"),
        (Key::Hold, ""),
        (Key::Partition, "b"),
        (Key::Mem, "1G"),
    ];
    let got = changed(
        &options,
        r#"{"partition":"gpu","hold":false,"mem-per-cpu":200,"exclusive":true}"#,
    )
    .unwrap();
    let plugin = |key, value: Option<&str>| (Source::Plugin, key, value.map(str::to_owned));
    assert_eq!(
        got,
        [
            plugin(Key::Partition, Some("gpu")),
            plugin(Key::MemPerCpu, Some("200")),
            plugin(Key::Exclusive, None),
        ]
    );
    assert_eq!(
        changed(&options, r#"{"partition":null,"mem":null}"#).unwrap(),
        given(&options[1..2])
    );
}

#[test]
fn labels_add_up() {
    let got = changed(&[(Key::JobLabel, "a=1")], r#"{"label":"b=2"}"#).unwrap();
    assert_eq!(got.len(), 2);
    let got = changed(&[(Key::JobLabel, "a=1")], r#"{"label":null}"#).unwrap();
    assert_eq!(got, []);
}

#[test]
fn what_cannot_be_set_changes_nothing() {
    for wrong in [
        r#"{"partition":"x","nothing":"y"}"#,
        r#"{"help":true}"#,
        r#"{"wrap":"x"}"#,
        r#"{"gpu-sharing":"eval"}"#,
        r#"{"gpu-sharing":null}"#,
        r#"{"partition":true}"#,
        r#"{"hold":"yes"}"#,
        r#"{"time":[1]}"#,
    ] {
        assert!(changed(&[(Key::Partition, "a")], wrong).is_err(), "{wrong}");
    }
}

#[test]
fn the_options_in_effect_are_the_last_ones_by_their_long_names() {
    let options = given(&[
        (Key::Time, "1"),
        (Key::Mem, "1G"),
        (Key::Hold, ""),
        (Key::Time, "2"),
        (Key::MemPerCpu, "2G"),
    ]);
    assert_eq!(
        in_effect(&table(Cmd::Sbatch), &options).to_string(),
        r#"{"hold":true,"time":"2","mem-per-cpu":"2G"}"#
    );
}

#[test]
fn an_option_of_a_plugin_does_not_take_the_name_of_another() {
    let option = |name: &str| PluginOption {
        name: name.to_owned(),
        value: None,
        help: String::new(),
    };
    let plugin = Plugin {
        options: vec![option("time"), option("scratch"), option("scratch")],
        ..Plugin::default()
    };
    let loaded = Loaded::new(vec![plugin], Vec::new(), Vec::new());
    let names: Vec<&str> = loaded.options.iter().map(|o| o.0).collect();
    assert_eq!(names, ["scratch"]);
}
