//! Diagrams are drawn by hand, once, with their colours in a style sheet that has a part for dark
//! pages. GitHub lets a reader choose a theme that differs from the one of their system, which
//! that part would not notice, so each diagram becomes one file for light and one for dark pages.

use crate::canvas::{DARK, Theme};
use crate::data::Problem;

const DARK_PART: &str = "@media (prefers-color-scheme: dark) {";

/// The diagram as it is on pages of this theme.
pub(crate) fn themed(svg: &str, theme: &Theme) -> Result<String, Problem> {
    let bad = |what: &str| Problem(format!("a diagram {what}"));
    let (before, rest) = (svg.split_once(DARK_PART)).ok_or_else(|| bad("has no dark colours"))?;
    let mut depth = 1_usize;
    let end = rest.find(|c| {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        depth == 0
    });
    let (dark, after) = rest.split_at(end.ok_or_else(|| bad("has an open brace"))?);
    let after = &after[1..];
    let before = before.trim_end();
    Ok(if theme.name == DARK.name {
        // Rules that come later win.
        let dark: Vec<_> = dark
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        format!("{before}\n    {}{after}", dark.join("\n    "))
    } else {
        format!("{before}{after}")
    })
}
