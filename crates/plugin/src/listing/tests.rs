use super::*;

fn plugin(name: &str, hooks: &[Hook]) -> Plugin {
    Plugin {
        name: name.to_owned(),
        command: vec!["/bin/sh".to_owned(), "/etc/purr/a \"b\"".to_owned()],
        hooks: hooks.to_vec(),
        timeout: Span::from_secs(3),
        allow_failure: true,
        options: Vec::new(),
    }
}

#[test]
fn what_the_commands_have_to_do_with_is_listed_and_read_back() {
    let mut scratch = plugin("scratch", &[Hook::JobStart]);
    scratch.options.push(PluginOption {
        name: "scratch".to_owned(),
        value: Some("SIZE".to_owned()),
        help: "scratch space".to_owned(),
    });
    scratch.options.push(PluginOption {
        name: "fast".to_owned(),
        value: None,
        help: String::new(),
    });
    let plugins = [
        plugin("rules", &[Hook::Submit]),
        plugin("filter", &[Hook::CliSubmit, Hook::Submit]),
        scratch.clone(),
    ];
    let text = write(&plugins).unwrap();
    let read = read(&text).unwrap();
    // Only what a command does with them is left.
    assert_eq!(read[0].hooks, [Hook::CliSubmit]);
    assert_eq!(read[0].name, "filter");
    assert_eq!(read[0].command, plugins[1].command);
    scratch.hooks.clear();
    assert_eq!(read[1], scratch);
    assert_eq!(read.len(), 2);
}

#[test]
fn nothing_is_listed_where_the_commands_have_nothing_to_do() {
    assert_eq!(write(&[]), None);
    assert_eq!(
        write(&[plugin("rules", &[Hook::Submit, Hook::JobStart])]),
        None
    );
}

#[test]
fn another_version_is_not_read() {
    assert!(read(r#"{"purr":2,"plugins":[]}"#).is_err());
    assert!(read("[]").is_err());
    assert!(read(r#"{"purr":1,"plugins":[{"name":"x"}]}"#).is_err());
    assert_eq!(read(r#"{"purr":1,"plugins":[]}"#), Ok(Vec::new()));
}
