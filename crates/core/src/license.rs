//! Licences: things of which the whole cluster has a number. What their names stand for is
//! the site's business: seats of a program, slots on a file system, anything that can be
//! counted.

/// What `--licenses` or `Licenses=` says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Licenses<'a> {
    /// Names and how many of each. A name appears once unless any one entry will do.
    pub items: Vec<(&'a str, u32)>,
    /// Any one of them will do (`|`), rather than all of them (`,` or `;`).
    pub any: bool,
}

/// Reads `name[:count]` separated by `,` or `;`, which ask for all of them, or by `|`, which
/// asks for any one. `None` if both are used or a count is no number.
#[must_use]
pub fn parse(text: &str) -> Option<Licenses<'_>> {
    let any = text.contains('|');
    if any && text.contains([',', ';']) {
        return None;
    }
    let mut items: Vec<(&str, u32)> = Vec::new();
    for part in text.split([',', ';', '|']).filter(|p| !p.is_empty()) {
        let (name, count) = match part.rsplit_once(':') {
            Some((name, count)) => (name, count.parse().ok()?),
            None => (part, 1),
        };
        if name.is_empty() {
            return None;
        }
        match items.iter_mut().find(|i| i.0 == name) {
            Some(item) if !any => item.1 = item.1.saturating_add(count),
            _ => items.push((name, count)),
        }
    }
    Some(Licenses { items, any })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Option<(Vec<(&str, u32)>, bool)> {
        parse(text).map(|l| (l.items, l.any))
    }

    #[test]
    fn counts_default_to_one_and_add_up() {
        assert_eq!(read("a"), Some((vec![("a", 1)], false)));
        assert_eq!(read("a:4,b"), Some((vec![("a", 4), ("b", 1)], false)));
        assert_eq!(read("a:2;b:0,a,"), Some((vec![("a", 3), ("b", 0)], false)));
        assert_eq!(read("x@db:2"), Some((vec![("x@db", 2)], false)));
        assert_eq!(read(""), Some((Vec::new(), false)));
    }

    #[test]
    fn any_one_of_several() {
        let any = Some((vec![("a", 2), ("b", 1), ("a", 1)], true));
        assert_eq!(read("a:2|b|a"), any);
    }

    #[test]
    fn what_cannot_be_read() {
        for wrong in ["a|b,c", "a;b|c", "a:x", "a:-1", ":2", "a:"] {
            assert_eq!(read(wrong), None, "{wrong}");
        }
    }
}
