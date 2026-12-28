//! Client-side name selection and consent for wildcard expansion.

pub(crate) use hostlist::{magic, matches};
use purr_core::hostlist;

pub(crate) fn any(patterns: &[String], word: &str) -> bool {
    patterns.iter().any(|w| matches(w, word, false))
}

/// A read-only list may contain free-form job names with literal brackets.
pub(crate) fn list(value: Option<&str>) -> Result<Vec<String>, String> {
    value.map_or_else(
        || Ok(Vec::new()),
        |v| {
            hostlist::patterns(v, 10_000, true)
                .ok_or_else(|| format!("invalid or excessive name list: {v}"))
        },
    )
}

/// Cluster nodes and partition names have numeric brackets only.
pub(crate) fn nodes(value: &str) -> Result<Vec<String>, String> {
    hostlist::patterns(value, 1 << 16, false)
        .ok_or_else(|| format!("invalid or excessive node list: {value}"))
}

pub(crate) fn consent(value: &str, allowed: bool) -> Result<(), String> {
    if !allowed && magic(value) {
        return Err("wildcard selection requires explicit --glob".to_owned());
    }
    Ok(())
}

pub(crate) fn resolve(patterns: &[String], names: &[&str]) -> Result<Vec<String>, String> {
    hostlist::resolve("node", patterns, names)
}

/// A pattern cannot silently add hidden partitions. They must be named.
pub(crate) fn partitions(
    patterns: &[String],
    view: &purr_core::view::ClusterView,
) -> Result<Vec<String>, String> {
    let names: Vec<_> = view
        .partitions
        .iter()
        .filter(|p| !p.hidden || patterns.contains(&p.name))
        .map(|p| p.name.as_str())
        .collect();
    let names = hostlist::resolve("partition", patterns, &names)?;
    if names.len() > 64 {
        return Err("a job may name at most 64 partitions".into());
    }
    Ok(names)
}

/// Administrative operations whose protocol addresses one partition stay singular.
pub(crate) fn single_partition(
    value: &str,
    view: &purr_core::view::ClusterView,
) -> Result<String, String> {
    let patterns = hostlist::patterns(value, 64, false).ok_or("invalid partition list")?;
    let [name]: [String; 1] = partitions(&patterns, view)?
        .try_into()
        .map_err(|_| "this operation requires exactly one partition")?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_submissions_do_not_add_hidden_partitions() {
        let mut view = crate::nodes::fixture::cluster();
        view.partitions[1].hidden = true;
        assert_eq!(partitions(&["*".into()], &view).unwrap(), ["main"]);
        assert!(partitions(&["d*".into()], &view).is_err());
        assert_eq!(
            partitions(&["*".into(), "debug".into()], &view).unwrap(),
            ["main", "debug"]
        );
    }

    #[test]
    fn wildcards_consume_characters_and_combine_with_ranges() {
        for (pattern, name, yes) in [
            ("?", "β", true),
            ("a??", "aβ", false),
            ("a**b*c", "abbbc", true),
            ("a*b?", "aba", true),
            ("*x*y", "axyz", false),
            ("*?", "", false),
            ("**", "", true),
            ("gpu-*", "GPU-a", false),
            ("x*?y*z", "xayz", true),
        ] {
            assert_eq!(matches(pattern, name, false), yes, "{pattern} {name}");
        }
        assert!(matches("gpu-*", "GPU-a", true));
        let patterns = list(Some("r[1-2]n?,*n1")).unwrap();
        let nodes = ["r1n1", "r1n2", "r2n1", "r3n1"];
        assert_eq!(resolve(&patterns, &nodes).unwrap(), nodes);
        assert!(resolve(&["r*n1".into(), "missing*".into()], &nodes).is_err());
        assert_eq!(list(Some("model[test]")).unwrap(), ["model[test]"]);
    }
}
