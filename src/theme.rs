//! The Watch's chrome palette: every color is a role, never a decoration.
//! Port of the retired Python build's `theme.py`.
//!
//! Source of truth: the "Watch Redesign v2 — Color" design spec, as amended by
//! ADR 0004 § the removed-row field. Three channels, never fewer — the gutter
//! says *what changed*, the text says *what it is*, and on removed rows the
//! surface says *what changed* a second time. Every role also carries a glyph
//! or attribute (its NO_COLOR carrier), so no distinction lives in color alone.
//!
//! Three tiers of fallback, straight from the spec's palette table: truecolor
//! hexes, explicit 256-color indices, and named 16-color approximations. Under
//! NO_COLOR only the attributes (bold / dim / italic) remain. The syntax
//! palette (monokai, foreground-only) is a separate, licensed system and lives
//! in watchui, not here.
//!
//! The light values are kept and still resolve, but nothing reaches them: the
//! `--light` flag was withdrawn from `standup watch` because the syntax palette
//! has no light variant. Reaching them is deliberately not possible from the
//! CLI until a light-page syntax theme is chosen.
//!
//! Python resolves roles to `rich` `Color` / `Style`; Rust has no rich, so this
//! module owns small crate-neutral stand-ins (`Color`, `Style`, `Span`) — plain
//! data, rendered to the exact SGR sequence rich emits, and convertible to
//! ratatui styles by the Watch (ADR 0008 § the dependency mapping).

use std::io::IsTerminal;
use std::ops::Add;

// ── colours and styles (the rich stand-ins) ─────────────────────────────────

/// A colour as rich types it. An enum-with-data: each variant carries the
/// payload its colour system needs, and the variant decides the SGR spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Color {
    /// One of the 16 standard colours (rich `ColorType.STANDARD`): 0–7 normal,
    /// 8–15 bright.
    Standard(u8),
    /// An xterm 256-colour index 16–255 (rich `ColorType.EIGHT_BIT`).
    EightBit(u8),
    /// A 24-bit colour (rich `ColorType.TRUECOLOR`).
    Rgb(u8, u8, u8),
}

/// rich's `DEFAULT_TERMINAL_THEME` ANSI colours — what `get_truecolor` gives a
/// standard colour (and `Color.from_ansi(n)` for n < 16).
const STANDARD_RGB: [(u8, u8, u8); 16] = [
    (0, 0, 0),
    (128, 0, 0),
    (0, 128, 0),
    (128, 128, 0),
    (0, 0, 128),
    (128, 0, 128),
    (0, 128, 128),
    (192, 192, 192),
    (128, 128, 128),
    (255, 0, 0),
    (0, 255, 0),
    (255, 255, 0),
    (0, 0, 255),
    (255, 0, 255),
    (0, 255, 255),
    (255, 255, 255),
];

const STANDARD_NAMES: [&str; 16] = [
    "black",
    "red",
    "green",
    "yellow",
    "blue",
    "magenta",
    "cyan",
    "white",
    "bright_black",
    "bright_red",
    "bright_green",
    "bright_yellow",
    "bright_blue",
    "bright_magenta",
    "bright_cyan",
    "bright_white",
];

impl Color {
    /// `Color.parse` for the spellings this palette uses: `#RRGGBB` or one of
    /// the 16 standard colour names. `None` for anything else.
    pub fn parse(s: &str) -> Option<Color> {
        if let Some(hex) = s.strip_prefix('#') {
            if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
            return Some(Color::Rgb(byte(0)?, byte(2)?, byte(4)?));
        }
        let lower = s.to_lowercase();
        STANDARD_NAMES
            .iter()
            .position(|n| *n == lower)
            .map(|i| Color::Standard(i as u8))
    }

    /// `Color.from_ansi(n)`: standard below 16, eight-bit from 16 up.
    pub fn from_ansi(n: u8) -> Color {
        if n < 16 {
            Color::Standard(n)
        } else {
            Color::EightBit(n)
        }
    }

    /// `get_truecolor()` — the RGB triplet rich would paint this colour as.
    pub fn get_truecolor(&self) -> (u8, u8, u8) {
        match *self {
            Color::Rgb(r, g, b) => (r, g, b),
            Color::Standard(n) => STANDARD_RGB[(n & 15) as usize],
            Color::EightBit(n) if n < 16 => STANDARD_RGB[n as usize],
            Color::EightBit(n) if n < 232 => {
                let i = n - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
                (level(i / 36), level((i / 6) % 6), level(i % 6))
            }
            Color::EightBit(n) => {
                let v = 8 + 10 * (n - 232);
                (v, v, v)
            }
        }
    }

    /// `get_truecolor().hex` — lowercase `#rrggbb`, as rich's `ColorTriplet`.
    pub fn hex(&self) -> String {
        let (r, g, b) = self.get_truecolor();
        format!("#{r:02x}{g:02x}{b:02x}")
    }

    /// `get_ansi_codes(foreground)` — the SGR parameters for this colour.
    pub fn ansi_codes(&self, foreground: bool) -> Vec<String> {
        match *self {
            Color::Standard(n) => {
                let (fore, back) = if n < 8 { (30u16, 40u16) } else { (82, 92) };
                vec![(if foreground { fore } else { back } + n as u16).to_string()]
            }
            Color::EightBit(n) => vec![
                if foreground { "38" } else { "48" }.to_string(),
                "5".to_string(),
                n.to_string(),
            ],
            Color::Rgb(r, g, b) => vec![
                if foreground { "38" } else { "48" }.to_string(),
                "2".to_string(),
                r.to_string(),
                g.to_string(),
                b.to_string(),
            ],
        }
    }
}

/// A rich `Style`: optional colours plus tri-state attributes. `None` is
/// "unset" (inherits when combined), `Some(false)` explicitly switches an
/// attribute off — rich's `_set_attributes` / `_attributes` pair. `Default`
/// is the null style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct Style {
    pub color: Option<Color>,
    pub bgcolor: Option<Color>,
    pub bold: Option<bool>,
    pub dim: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub blink: Option<bool>,
    pub reverse: Option<bool>,
    pub strike: Option<bool>,
}

impl Style {
    /// The null style: no colour, no attribute set.
    pub fn null() -> Style {
        Style::default()
    }

    pub fn is_null(&self) -> bool {
        *self == Style::default()
    }

    /// rich's `style + other`: `other` wins wherever it sets something.
    pub fn combine(&self, other: &Style) -> Style {
        Style {
            color: other.color.or(self.color),
            bgcolor: other.bgcolor.or(self.bgcolor),
            bold: other.bold.or(self.bold),
            dim: other.dim.or(self.dim),
            italic: other.italic.or(self.italic),
            underline: other.underline.or(self.underline),
            blink: other.blink.or(self.blink),
            reverse: other.reverse.or(self.reverse),
            strike: other.strike.or(self.strike),
        }
    }

    /// The SGR parameter list rich's `_make_ansi_codes` builds, at truecolor
    /// (where no colour is downgraded): attributes in rich's bit order, then
    /// foreground, then background. Empty for a style that paints nothing.
    pub fn sgr(&self) -> String {
        let mut codes: Vec<String> = Vec::new();
        for (on, code) in [
            (self.bold, "1"),
            (self.dim, "2"),
            (self.italic, "3"),
            (self.underline, "4"),
            (self.blink, "5"),
            (self.reverse, "7"),
            (self.strike, "9"),
        ] {
            if on == Some(true) {
                codes.push(code.to_string());
            }
        }
        if let Some(c) = self.color {
            codes.extend(c.ansi_codes(true));
        }
        if let Some(c) = self.bgcolor {
            codes.extend(c.ansi_codes(false));
        }
        codes.join(";")
    }

    /// `Style.render(text)` at truecolor: `\x1b[…m{text}\x1b[0m`, or the text
    /// unchanged when it is empty or the style paints nothing.
    pub fn render(&self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let attrs = self.sgr();
        if attrs.is_empty() {
            text.to_string()
        } else {
            format!("\x1b[{attrs}m{text}\x1b[0m")
        }
    }
}

/// `a + b` reads like the Python (`t.style("added", bold=True) + Style(blink=True)`).
impl Add for Style {
    type Output = Style;
    fn add(self, rhs: Style) -> Style {
        self.combine(&rhs)
    }
}

/// A run of text in one style — the unit a rich `Text` is built from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

impl Span {
    pub fn new(text: impl Into<String>, style: Style) -> Span {
        Span {
            text: text.into(),
            style,
        }
    }

    pub fn render(&self) -> String {
        self.style.render(&self.text)
    }
}

// ── the palette ─────────────────────────────────────────────────────────────

/// One palette role: dark/light truecolor, 256 and 16-color fallbacks, plus
/// the attributes that survive NO_COLOR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Role {
    pub dark: &'static str,
    pub light: &'static str,
    pub c256_dark: u8,
    pub c256_light: u8,
    /// a standard colour name, or None (no 16-color hue)
    pub c16: Option<&'static str>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
}

const fn role(
    dark: &'static str,
    light: &'static str,
    c256_dark: u8,
    c256_light: u8,
    c16: Option<&'static str>,
) -> Role {
    Role {
        dark,
        light,
        c256_dark,
        c256_light,
        c16,
        bold: false,
        dim: false,
        italic: false,
    }
}

/// Chrome roles (spec §1), in the Python dict's order. Rank by saturation: on
/// any row the most actionable token is the most saturated — handle over
/// @sha, fact over claim.
pub const ROLES: [(&str, Role); 17] = [
    ("surface", role("#101418", "#FAFBFC", 233, 255, None)),
    ("raised", role("#1A2028", "#EEF1F5", 235, 254, None)),
    (
        "primary",
        role("#D6DBE3", "#22272E", 253, 235, Some("white")),
    ),
    (
        "muted",
        role("#8A93A2", "#57606C", 246, 241, Some("bright_black")),
    ),
    (
        "faint",
        Role {
            dim: true,
            ..role("#636D7C", "#848E9C", 242, 246, Some("bright_black"))
        },
    ),
    ("address", role("#56D4E8", "#086F7E", 80, 30, Some("cyan"))),
    (
        "reference",
        role("#7D8590", "#767E88", 245, 245, Some("bright_black")),
    ),
    (
        "claim",
        Role {
            italic: true,
            ..role("#C7A96B", "#7A6224", 179, 94, Some("yellow"))
        },
    ),
    (
        "chapter",
        role("#B49DF7", "#5B3FBF", 141, 61, Some("magenta")),
    ),
    ("added", role("#6FCF7C", "#1F7A33", 114, 28, Some("green"))),
    ("removed", role("#F07178", "#B3362E", 210, 131, Some("red"))),
    ("file", role("#DCE3EC", "#1C2127", 254, 234, Some("white"))),
    (
        "git",
        role("#E5B84D", "#8A5F00", 221, 94, Some("bright_yellow")),
    ),
    // alias of added
    ("live", role("#6FCF7C", "#1F7A33", 114, 28, Some("green"))),
    ("selection", role("#2C3A4D", "#D4E2F2", 237, 253, None)),
    // file extensions: a desaturated alias in the address family (spec
    // census); the light value is derived — the spec defines only the dark
    ("ext", role("#6FA8B8", "#3E7280", 109, 24, Some("cyan"))),
    // the removed-row wash (ADR 0004 § the removed-row field): a red tint one
    // step off `surface`, not a shade of `removed`. Deliberately quieter than
    // `selection`, which outranks it. The 256 value is the one place the
    // whisper can't be honoured: the cube's darkest red is #5f0000.
    ("removed_bg", role("#291A1E", "#FCEBEB", 52, 224, None)),
];

/// Identity palette: per-session hues, aid-only — the carrier is the lane
/// digit, and sessions past the third get no hue at all (digit only).
pub const SESSION_HUES: [Role; 3] = [
    role("#6CA6E8", "#2F5FA8", 110, 25, None), // session 1 · blue
    role("#E08BC8", "#A0468F", 175, 133, None), // session 2 · pink
    role("#66C7A8", "#1F7A62", 79, 29, None),  // session 3 · teal
];

/// `ROLES[name]`. Panics on an unknown role, as the Python `KeyError` does —
/// role names are literals in the code, so a miss is a programming error.
pub fn role_named(name: &str) -> &'static Role {
    ROLES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, r)| r)
        .unwrap_or_else(|| panic!("KeyError: {name:?} is not a theme role"))
}

/// Colour depth: Python's `"truecolor" | "256" | "16" | "none"` strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Depth {
    Truecolor,
    Ansi256,
    Ansi16,
    None,
}

impl Depth {
    /// The Python spelling.
    pub fn as_str(&self) -> &'static str {
        match self {
            Depth::Truecolor => "truecolor",
            Depth::Ansi256 => "256",
            Depth::Ansi16 => "16",
            Depth::None => "none",
        }
    }

    /// Parse the Python spelling.
    pub fn parse(s: &str) -> Option<Depth> {
        match s {
            "truecolor" => Some(Depth::Truecolor),
            "256" => Some(Depth::Ansi256),
            "16" => Some(Depth::Ansi16),
            "none" => Some(Depth::None),
            _ => None,
        }
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var_os(name).map(|v| v.to_string_lossy().into_owned())
}

/// truecolor | 256 | 16 | none — from the same signals rich reads.
///
/// `NO_COLOR` (non-empty) first; then rich's `Console().color_system` on
/// stdout: not a terminal (`TTY_COMPATIBLE`, `FORCE_COLOR`, isatty, in that
/// order) or a dumb `TERM` → none; `COLORTERM` truecolor/24bit → truecolor;
/// the last `-` part of `TERM` is `256color`/`kitty` → 256; else 16.
fn detect_depth() -> Depth {
    if env("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return Depth::None;
    }
    let is_terminal = match env("TTY_COMPATIBLE").as_deref() {
        Some("0") => false,
        Some("1") => true,
        _ => match env("FORCE_COLOR") {
            Some(v) => !v.is_empty(),
            None => std::io::stdout().is_terminal(),
        },
    };
    let term_raw = env("TERM").unwrap_or_default();
    let is_dumb = matches!(term_raw.to_lowercase().as_str(), "dumb" | "unknown");
    if !is_terminal || is_dumb {
        return Depth::None;
    }
    let color_term = env("COLORTERM").unwrap_or_default();
    let color_term = color_term.trim().to_lowercase();
    if color_term == "truecolor" || color_term == "24bit" {
        return Depth::Truecolor;
    }
    let term = term_raw.trim().to_lowercase();
    // `term.rpartition("-")[2]`: the whole string when there is no hyphen
    let colors = term.rsplit('-').next().unwrap_or("");
    match colors {
        "kitty" | "256color" => Depth::Ansi256,
        _ => Depth::Ansi16, // "16color" and anything else: rich's STANDARD
    }
}

/// Resolves roles to Styles for one (variant, depth) pair.
///
/// `light` is unreachable from the CLI by design (see the module docs); every
/// caller gets the dark variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    pub light: bool,
    pub depth: Depth,
}

impl Default for Theme {
    /// `Theme()` — dark, depth detected from the environment.
    fn default() -> Self {
        Theme::new(false, None)
    }
}

impl Theme {
    pub fn new(light: bool, depth: Option<Depth>) -> Theme {
        Theme {
            light,
            depth: depth.unwrap_or_else(detect_depth),
        }
    }

    // -- resolution -----------------------------------------------------------

    fn color(&self, role: &Role) -> Option<Color> {
        match self.depth {
            Depth::Truecolor => Color::parse(if self.light { role.light } else { role.dark }),
            Depth::Ansi256 => Some(Color::from_ansi(if self.light {
                role.c256_light
            } else {
                role.c256_dark
            })),
            Depth::Ansi16 => role.c16.and_then(Color::parse),
            // NO_COLOR (or a role with no 16-color hue): carrier only
            Depth::None => None,
        }
    }

    /// `style(name)` — a role's foreground and attributes.
    pub fn style(&self, name: &str) -> Style {
        self.style_with(name, false, false)
    }

    /// `style(name, bold=…, italic=…)`.
    pub fn style_with(&self, name: &str, bold: bool, italic: bool) -> Style {
        let role = role_named(name);
        // the dim attribute is the low-depth stand-in for the faint tier: at
        // truecolor/256 the hex alone carries it (dim would double-fade)
        let dim = role.dim && matches!(self.depth, Depth::Ansi16 | Depth::None);
        let flag = |b: bool| if b { Some(true) } else { None }; // Python's `x or None`
        Style {
            color: self.color(role),
            bold: flag(bold || role.bold),
            dim: flag(dim),
            italic: flag(italic || role.italic),
            ..Style::default()
        }
    }

    /// A role as a background wash, or None where backgrounds don't exist (16
    /// colors and NO_COLOR — there the glyph is the only carrier). Sets bgcolor
    /// alone, so it composes with the foreground-only syntax spans in either
    /// order.
    pub fn background(&self, name: &str) -> Option<Style> {
        if !self.paints_backgrounds() {
            return None;
        }
        Some(Style {
            bgcolor: self.color(role_named(name)),
            ..Style::default()
        })
    }

    /// The truecolor value for CSS — bands and selection degrade to attributes
    /// below truecolor/256 (see `css_color`). The spec's spelling, verbatim.
    pub fn hex(&self, name: &str) -> &'static str {
        let role = role_named(name);
        if self.light {
            role.light
        } else {
            role.dark
        }
    }

    /// The identity hue of session lane `num` (1-based); past the palette the
    /// digit alone is the identity.
    pub fn session(&self, num: i64, bold: bool) -> Style {
        let bold = if bold { Some(true) } else { None };
        if (1..=SESSION_HUES.len() as i64).contains(&num)
            && matches!(self.depth, Depth::Truecolor | Depth::Ansi256)
        {
            return Style {
                color: self.color(&SESSION_HUES[(num - 1) as usize]),
                bold,
                ..Style::default()
            };
        }
        Style {
            bold,
            ..Style::default()
        }
    }

    // -- CSS hooks -------------------------------------------------------------

    /// Bands and the selection wash exist only at truecolor/256; at 16 colors
    /// and under NO_COLOR the selection falls back to reverse video and the
    /// bands to plain rows (the chip glyphs carry the state).
    pub fn paints_backgrounds(&self) -> bool {
        matches!(self.depth, Depth::Truecolor | Depth::Ansi256)
    }

    /// A role's colour for CSS: the 256 index's rgb (lowercase hex) at 256,
    /// the spec's hex otherwise.
    pub fn css_color(&self, name: &str) -> String {
        let role = role_named(name);
        if self.depth == Depth::Ansi256 {
            let n = if self.light {
                role.c256_light
            } else {
                role.c256_dark
            };
            return Color::from_ansi(n).hex();
        }
        self.hex(name).to_string()
    }
}
