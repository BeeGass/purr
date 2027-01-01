//! A sheet to draw on, and the few marks that all figures are made of.

use std::fmt::Write as _;

/// The colours of a page. Those of the text and lines are the ones GitHub uses, so that a figure
/// looks like a part of the page; the others were checked for colour blindness and contrast on it.
pub(crate) struct Theme {
    pub(crate) name: &'static str,
    /// What is behind the figure. Only marks that cross others are outlined with it.
    pub(crate) surface: &'static str,
    pub(crate) ink: &'static str,
    pub(crate) muted: &'static str,
    pub(crate) grid: &'static str,
    pub(crate) base: &'static str,
    /// purr, and whatever the figure is about.
    pub(crate) accent: &'static str,
    /// What it stands beside.
    pub(crate) other: &'static str,
    /// What it is compared with.
    pub(crate) gray: &'static str,
}

pub(crate) const LIGHT: Theme = Theme {
    name: "light",
    surface: "#ffffff",
    ink: "#1f2328",
    muted: "#59636e",
    grid: "#e4e8ec",
    base: "#c2c9d1",
    accent: "#dd5b1c",
    other: "#257de0",
    gray: "#8b949e",
};

pub(crate) const DARK: Theme = Theme {
    name: "dark",
    surface: "#0d1117",
    ink: "#f0f6fc",
    muted: "#9198a1",
    grid: "#262c34",
    base: "#444c56",
    accent: "#ee7433",
    other: "#338ced",
    gray: "#7d8590",
};

const FONT: &str = "system-ui,-apple-system,'Segoe UI','Noto Sans',Helvetica,Arial,sans-serif";

#[derive(Clone, Copy)]
pub(crate) enum Align {
    Start,
    Middle,
    End,
}

/// What a text is for, which decides how it looks.
#[derive(Clone, Copy)]
pub(crate) enum Look {
    /// What the figure says.
    Title,
    /// More about it, and the names of axes and ticks.
    Note,
    /// The name of a row or a series.
    Label,
    /// A number that matters.
    Value,
    /// The one number of a tile.
    Figure,
}

impl Look {
    const fn size_and_weight(self) -> (f64, u32) {
        match self {
            Self::Title => (17.0, 600),
            Self::Note => (12.5, 400),
            Self::Label => (13.5, 400),
            Self::Value => (13.5, 600),
            Self::Figure => (34.0, 600),
        }
    }
}

pub(crate) struct Canvas {
    pub(crate) theme: &'static Theme,
    width: f64,
    height: f64,
    body: String,
    title: String,
    /// What the figure shows, for people who cannot see it.
    description: String,
}

impl Canvas {
    pub(crate) fn new(theme: &'static Theme, width: f64, height: f64) -> Self {
        Self {
            theme,
            width,
            height,
            body: String::new(),
            title: String::new(),
            description: String::new(),
        }
    }

    /// Names the figure without writing on it.
    pub(crate) fn name(&mut self, title: &str) {
        title.clone_into(&mut self.title);
    }

    /// Adds to the description of the figure.
    pub(crate) fn describe(&mut self, sentence: &str) {
        if !self.description.is_empty() {
            self.description.push(' ');
        }
        self.description.push_str(sentence);
    }

    /// Adds an element as it is written in SVG.
    pub(crate) fn raw(&mut self, element: &str) {
        self.body.push_str(element);
        self.body.push('\n');
    }

    pub(crate) fn text(&mut self, x: f64, y: f64, align: Align, look: Look, text: &str) {
        let (size, weight) = look.size_and_weight();
        let color = match look {
            Look::Note => self.theme.muted,
            Look::Title | Look::Label | Look::Value | Look::Figure => self.theme.ink,
        };
        let anchor = match align {
            Align::Start => "start",
            Align::Middle => "middle",
            Align::End => "end",
        };
        let text = escaped(text);
        let _ = writeln!(
            self.body,
            r#"<text x="{x:.1}" y="{y:.1}" text-anchor="{anchor}" font-size="{size}" font-weight="{weight}" fill="{color}">{text}</text>"#
        );
    }

    /// The title of the figure and a line below it.
    pub(crate) fn heading(&mut self, title: &str, note: &str) {
        self.name(title);
        self.text(0.0, 20.0, Align::Start, Look::Title, title);
        self.text(0.0, 41.0, Align::Start, Look::Note, note);
    }

    /// A hairline.
    pub(crate) fn rule(&mut self, (x1, y1): (f64, f64), (x2, y2): (f64, f64), color: &str) {
        let _ = writeln!(
            self.body,
            r#"<path d="M{x1:.1} {y1:.1}L{x2:.1} {y2:.1}" stroke="{color}" stroke-width="1" fill="none"/>"#
        );
    }

    /// A bar that grows to the right from `x`: square there and rounded at its end.
    pub(crate) fn draw_bar(&mut self, x: f64, y: f64, length: f64, thick: f64, color: &str) {
        let length = length.max(1.5);
        let r = 4.0_f64.min(length / 2.0);
        let _ = writeln!(
            self.body,
            r#"<path d="M{x:.1} {y:.1}h{:.1}a{r:.1} {r:.1} 0 0 1 {r:.1} {r:.1}v{:.1}a{r:.1} {r:.1} 0 0 1 -{r:.1} {r:.1}h-{:.1}z" fill="{color}"/>"#,
            length - r,
            thick - 2.0 * r,
            length - r,
        );
    }

    /// A marker with a ring in the colour of the page around it.
    pub(crate) fn dot(&mut self, x: f64, y: f64, color: &str) {
        let surface = self.theme.surface;
        let _ = writeln!(
            self.body,
            r#"<circle cx="{x:.1}" cy="{y:.1}" r="7" fill="{surface}"/><circle cx="{x:.1}" cy="{y:.1}" r="5" fill="{color}"/>"#
        );
    }

    /// The same as an open circle.
    pub(crate) fn ring(&mut self, x: f64, y: f64, color: &str) {
        let surface = self.theme.surface;
        let _ = writeln!(
            self.body,
            r#"<circle cx="{x:.1}" cy="{y:.1}" r="7" fill="{surface}"/><circle cx="{x:.1}" cy="{y:.1}" r="4" fill="none" stroke="{color}" stroke-width="2"/>"#
        );
    }

    pub(crate) fn line(&mut self, points: &[(f64, f64)], color: &str) {
        let _ = writeln!(
            self.body,
            r#"<path d="{}" stroke="{color}" stroke-width="2" stroke-linejoin="round" stroke-linecap="round" fill="none"/>"#,
            path(points)
        );
    }

    /// The area between a line and a height, as a wash of the line's colour.
    pub(crate) fn wash(&mut self, points: &[(f64, f64)], down_to: f64, color: &str) {
        let (Some(first), Some(last)) = (points.first(), points.last()) else {
            return;
        };
        let _ = writeln!(
            self.body,
            r#"<path d="{}L{:.1} {down_to:.1}L{:.1} {down_to:.1}z" fill="{color}" fill-opacity="0.16"/>"#,
            path(points),
            last.0,
            first.0
        );
    }

    /// The area between two lines, as a wash of their colour.
    pub(crate) fn band(&mut self, one: &[(f64, f64)], other: &[(f64, f64)], color: &str) {
        let around: Vec<_> = one.iter().chain(other.iter().rev()).copied().collect();
        let _ = writeln!(
            self.body,
            r#"<path d="{}z" fill="{color}" fill-opacity="0.16"/>"#,
            path(&around)
        );
    }

    /// The finished picture.
    pub(crate) fn finish(self) -> String {
        let Self {
            width,
            height,
            body,
            ..
        } = self;
        let (title, description) = (escaped(&self.title), escaped(&self.description));
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {width} {height}" width="{width}" height="{height}" role="img" aria-labelledby="t d" font-family="{FONT}">
<title id="t">{title}</title>
<desc id="d">{description}</desc>
{body}</svg>
"#
        )
    }
}

fn path(points: &[(f64, f64)]) -> String {
    let mut d = String::new();
    for (i, (x, y)) in points.iter().enumerate() {
        let command = if i == 0 { 'M' } else { 'L' };
        let _ = write!(d, "{command}{x:.1} {y:.1}");
    }
    d
}

pub(crate) fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Puts values on a line so that every tenfold takes the same room.
#[derive(Clone, Copy)]
pub(crate) struct Log {
    pub(crate) values: (f64, f64),
    pub(crate) places: (f64, f64),
}

impl Log {
    pub(crate) fn at(self, value: f64) -> f64 {
        let (from, to) = self.values;
        let (left, right) = self.places;
        left + (value / from).ln() / (to / from).ln() * (right - left)
    }

    /// The value that is at a place.
    pub(crate) fn value(self, place: f64) -> f64 {
        let (from, to) = self.values;
        let (left, right) = self.places;
        from * (to / from).powf((place - left) / (right - left))
    }

    /// The powers of ten within the values.
    pub(crate) fn tens(self) -> impl Iterator<Item = f64> {
        let (from, to) = self.values;
        (-6..9)
            .map(|n| 10_f64.powi(n))
            .filter(move |v| *v >= from * 0.999 && *v <= to * 1.001)
    }
}

/// A time in milliseconds, as people say it.
pub(crate) fn time(ms: f64) -> String {
    match ms {
        ms if ms < 0.095 => format!("{ms:.2} ms"),
        ms if ms < 9.95 => format!("{ms:.1} ms"),
        ms if ms < 999.5 => format!("{ms:.0} ms"),
        ms if ms < 9_950.0 => format!("{:.1} s", ms / 1000.0),
        ms if ms < 99_500.0 => format!("{:.0} s", ms / 1000.0),
        ms => format!("{:.0} min", ms / 60_000.0),
    }
}

/// A whole number with commas. Nobody needs more than three digits of a large one.
pub(crate) fn count(value: f64) -> String {
    let coarse = 10_f64.powf(value.max(1.0).log10().floor() - 2.0);
    let value = if value < 10_000.0 {
        value
    } else {
        (value / coarse).round() * coarse
    };
    let digits = format!("{value:.0}");
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}
