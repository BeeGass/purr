//! A session in a terminal, as it was recorded from the released program. Lines appear one after
//! the other; where nothing moves, all of them are there from the start.

use std::fmt::Write as _;

use crate::canvas::{DARK, Theme};

const FONT: &str =
    "ui-monospace,SFMono-Regular,'SF Mono',Menlo,Consolas,'Liberation Mono',monospace";
const SIZE: f64 = 13.0;
const LINE: f64 = 19.5;
/// Characters that fit next to each other. A session has to be wrapped before.
pub(crate) const COLUMNS: usize = 106;

/// Draws a session. A line that starts with `$ ` is typed, one with `> ` is the point of it all,
/// and one with `# ` a remark; the rest is what the program said.
pub(crate) fn draw(title: &str, session: &str, theme: &Theme) -> String {
    let dark = theme.name == DARK.name;
    let (back, border) = if dark {
        ("#161b22", "#30363d")
    } else {
        ("#f6f8fa", "#d1d9e0")
    };
    let lines: Vec<_> = session.trim_end().lines().collect();
    let height = LINE * lines.len() as f64 + 32.0;
    let mut body = String::new();
    let mut at = 0.4;
    for (i, line) in lines.iter().enumerate() {
        let y = 16.0 + LINE * (i as f64 + 0.72);
        let (kind, text) = match line.split_at_checked(2) {
            Some(("$ ", command)) => {
                at += if i == 0 { 0.0 } else { 1.0 };
                ("c", format!("$ {command}"))
            }
            Some(("> ", point)) => ("p", format!("  {point}")),
            Some(("# ", remark)) => ("r", remark.to_owned()),
            _ if line.starts_with("JOB ") => ("r", (*line).to_owned()),
            _ => ("o", (*line).to_owned()),
        };
        if text.is_empty() {
            continue;
        }
        let _ = writeln!(
            body,
            r#"<text class="{kind}" x="18" y="{y:.1}" xml:space="preserve" style="animation-delay:{at:.2}s">{}</text>"#,
            crate::canvas::escaped(&text)
        );
        at += if kind == "c" { 0.35 } else { 0.04 };
    }
    let (ink, muted, accent) = (theme.ink, theme.muted, theme.accent);
    let title = crate::canvas::escaped(title);
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 880 {height}" width="880" height="{height}" role="img" aria-labelledby="t" font-family="{FONT}" font-size="{SIZE}">
<title id="t">{title}</title>
<style>
text {{ fill: {ink}; white-space: pre; animation: appear .15s ease-out backwards }}
.c {{ font-weight: 700 }}
.r {{ fill: {muted} }}
.p {{ fill: {accent}; font-weight: 700 }}
@keyframes appear {{ from {{ opacity: 0 }} }}
@media (prefers-reduced-motion: reduce) {{ text {{ animation: none }} }}
</style>
<rect x=".5" y=".5" width="879" height="{}" rx="8" fill="{back}" stroke="{border}"/>
{body}</svg>
"#,
        height - 1.0
    )
}
