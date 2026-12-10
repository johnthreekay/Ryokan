//! Themes: the colors the interface is drawn in.
//!
//! A theme is a stylesheet with one job: it gives the names in the
//! theme block of `static/css/base.css` other values. The base
//! stylesheet's own values are the default theme (named Default; it is
//! a dark one), so a page with no theme stylesheet, or one that failed
//! to load, is a whole page and never a half-drawn one. Three more
//! ship in `static/css/themes/` (Light, Kuroblack, and Kokuyo, the
//! cream one), and a person's own are the `.css` files
//! in the data folder's `themes/` ([`paths::themes_dir`]), served at
//! `/themes/<name>.css` by `handlers::themes`. A file there is listed
//! in Settings the next time the page is opened; nothing is installed
//! or registered.
//!
//! The server reads three things off a theme and nothing more: its
//! `color-scheme`, `--bg` and `--text`, for the page shell's first
//! paint (`templates/partials/shell/theme_first_paint.html`), which
//! happens before any stylesheet has arrived. For the themes that ship
//! they are read out of the stylesheets compiled into the binary, so
//! no color is written down twice, in CSS and again in Rust.
//!
//! The one in force is `config.theme` (`models::config::get_theme`),
//! held here as a snapshot ([`current`]) because every page's shell
//! needs it and a template has no database to ask.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};

use sqlx::SqlitePool;

use crate::models::config;
use crate::services::paths;

/// The theme an install starts with, and the one every other falls
/// back to: the base stylesheet's own values.
pub const DEFAULT_ID: &str = "default";

const BASE_CSS: &str = include_str!("../../static/css/base.css");

/// The themes that ship beside the default, in the order Settings
/// lists them: id, name, stylesheet.
const SHIPPED: &[(&str, &str, &str)] = &[
    (
        "light",
        "Light",
        include_str!("../../static/css/themes/light.css"),
    ),
    (
        "kuroblack",
        "Kuroblack",
        include_str!("../../static/css/themes/kuroblack.css"),
    ),
    (
        "kokuyo",
        "Kokuyo",
        include_str!("../../static/css/themes/kokuyo.css"),
    ),
];

/// A theme file larger than this is not read: a theme is a few dozen
/// lines, and the file is read whole.
pub const MAX_THEME_BYTES: u64 = 512 * 1024;

/// One theme, as the page shell and the Settings picker need it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Theme {
    /// `dark`, a shipped theme's name, or a file's name without `.css`.
    pub id: String,
    /// The name Settings shows.
    pub label: String,
    /// Its stylesheet's address; empty for the default, which has none.
    pub href: String,
    /// `dark` or `light`: the browser's own look that goes with it.
    pub scheme: String,
    /// The page's fill and text color, for the first paint.
    pub bg: String,
    pub text: String,
    /// One of the person's own, from the data folder.
    pub custom: bool,
}

/// What the shell paints before a stylesheet arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FirstPaint {
    scheme: String,
    bg: String,
    text: String,
}

/// The default theme's first paint, read out of the base stylesheet.
static DEFAULT_PAINT: LazyLock<FirstPaint> = LazyLock::new(|| {
    let css = without_comments(BASE_CSS);
    FirstPaint {
        scheme: declared(&css, "color-scheme")
            .filter(|v| is_scheme(v))
            .expect("base.css states its color-scheme"),
        bg: declared(&css, "--bg")
            .filter(|v| is_plain_color(v))
            .expect("base.css states --bg"),
        text: declared(&css, "--text")
            .filter(|v| is_plain_color(v))
            .expect("base.css states --text"),
    }
});

/// A stylesheet's first paint. What it does not state is the default
/// theme's, which is also what the browser will use: the theme's rule
/// only replaces the names it gives.
fn first_paint(css: &str) -> FirstPaint {
    let css = without_comments(css);
    let default = &*DEFAULT_PAINT;
    FirstPaint {
        scheme: declared(&css, "color-scheme")
            .filter(|v| is_scheme(v))
            .unwrap_or_else(|| default.scheme.clone()),
        bg: declared(&css, "--bg")
            .filter(|v| is_plain_color(v))
            .unwrap_or_else(|| default.bg.clone()),
        text: declared(&css, "--text")
            .filter(|v| is_plain_color(v))
            .unwrap_or_else(|| default.text.clone()),
    }
}

/// `css` with every `/* ... */` taken out, so a property named in a
/// comment is not read as set.
fn without_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        match rest[start + 2..].find("*/") {
            Some(end) => rest = &rest[start + 2 + end + 2..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// The value of the first declaration of `property` in `css`: the text
/// between its colon and the `;` or `}` that ends it. The name has to
/// stand alone, so `--bg` is not found inside `--bg-card`, nor
/// `color-scheme` inside a media query's `prefers-color-scheme`.
fn declared(css: &str, property: &str) -> Option<String> {
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    let mut from = 0;
    while let Some(at) = css[from..].find(property) {
        let start = from + at;
        let end = start + property.len();
        from = end;
        if css[..start].chars().next_back().is_some_and(is_name) {
            continue;
        }
        let after = css[end..].trim_start();
        let Some(value) = after.strip_prefix(':') else {
            continue;
        };
        let value = value.split([';', '}']).next().unwrap_or("");
        let value = value.trim().trim_end_matches("!important").trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

fn is_scheme(value: &str) -> bool {
    matches!(value, "dark" | "light")
}

/// Whether `value` may be written into the shell's inline style as a
/// color: a hex or a color function of plain numbers, and nothing that
/// could close the rule, open another, or name an address. A theme
/// file is the owner's own, but it is still text that ends up in every
/// page's `<head>`, the sign-in page included.
fn is_plain_color(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "#(),.%/ -".contains(c))
        && !lower.contains("url")
        && !lower.contains("var")
        && !lower.contains("expression")
}

/// Whether `id` can name a theme of the person's own: lower-case
/// letters, digits, `-` and `_`, starting with a letter or a digit. It
/// is a file name and part of an address, so nothing else.
pub fn valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id.len() <= 64
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn is_shipped(id: &str) -> bool {
    id == DEFAULT_ID || SHIPPED.iter().any(|(shipped, _, _)| *shipped == id)
}

/// `tokyo-night` as `Tokyo Night`.
fn label_for(id: &str) -> String {
    id.split(['-', '_'])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The default theme: the base stylesheet's own values, which are dark.
pub fn default_theme() -> Theme {
    let paint = &*DEFAULT_PAINT;
    Theme {
        id: DEFAULT_ID.to_string(),
        label: "Default".to_string(),
        href: String::new(),
        scheme: paint.scheme.clone(),
        bg: paint.bg.clone(),
        text: paint.text.clone(),
        custom: false,
    }
}

/// The default and the three that ship with it.
fn shipped() -> Vec<Theme> {
    let mut themes = vec![default_theme()];
    for (id, label, css) in SHIPPED {
        let paint = first_paint(css);
        themes.push(Theme {
            id: (*id).to_string(),
            label: (*label).to_string(),
            href: format!("/static/css/themes/{id}.css?v={}", crate::asset_version()),
            scheme: paint.scheme,
            bg: paint.bg,
            text: paint.text,
            custom: false,
        });
    }
    themes
}

/// The person's own themes in `dir`, by name. A file whose name is not
/// a valid id, or is a shipped theme's, is not one: the shipped names
/// are taken, so `light` always means the same thing.
fn custom_in(dir: &Path) -> Vec<Theme> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut themes: Vec<Theme> = entries
        .flatten()
        .filter_map(|entry| custom_theme(&entry.path()))
        .collect();
    themes.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
    themes
}

/// The theme a file is, if it is one.
fn custom_theme(path: &Path) -> Option<Theme> {
    if path.extension().and_then(|e| e.to_str()) != Some("css") {
        return None;
    }
    let id = path.file_stem()?.to_str()?;
    if !valid_id(id) || is_shipped(id) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_THEME_BYTES {
        return None;
    }
    let css = std::fs::read_to_string(path).ok()?;
    let paint = first_paint(&css);
    Some(Theme {
        id: id.to_string(),
        label: label_for(id),
        href: format!("/themes/{id}.css"),
        scheme: paint.scheme,
        bg: paint.bg,
        text: paint.text,
        custom: true,
    })
}

/// Every theme there is, with the files in `dir` as the person's own.
pub fn list_in(dir: &Path) -> Vec<Theme> {
    let mut themes = shipped();
    themes.extend(custom_in(dir));
    themes
}

/// Every theme there is. Reads the themes folder, so off the async
/// threads.
pub async fn list() -> Vec<Theme> {
    let dir = paths::themes_dir();
    tokio::task::spawn_blocking(move || list_in(&dir))
        .await
        .unwrap_or_else(|_| shipped())
}

/// A person's own theme file in `dir`, when `id` can be one. The path
/// is built from the id, never from a request, and the id's letters
/// cannot leave the folder.
pub fn custom_path_in(dir: &Path, id: &str) -> Option<PathBuf> {
    (valid_id(id) && !is_shipped(id)).then(|| dir.join(format!("{id}.css")))
}

/// The stylesheet of the person's own theme `id` in `dir`: what
/// `/themes/<id>.css` answers with. `None` for a name that cannot be a
/// theme, a file that is not there, one too large to be a theme, and
/// one that is not text.
pub async fn custom_css_in(dir: &Path, id: &str) -> Option<String> {
    let path = custom_path_in(dir, id)?;
    let bytes = tokio::fs::read(&path).await.ok()?;
    if bytes.len() as u64 > MAX_THEME_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// What the Settings picker draws: the themes and the one in force.
#[derive(Debug, Clone)]
pub struct Picker {
    pub themes: Vec<Theme>,
    pub current: String,
}

pub async fn picker() -> Picker {
    Picker {
        themes: list().await,
        current: current().id.clone(),
    }
}

/// The theme in force. A snapshot: set at start ([`load`]) and by a
/// save ([`choose`]), so reading it costs nothing.
static CURRENT: LazyLock<RwLock<Arc<Theme>>> =
    LazyLock::new(|| RwLock::new(Arc::new(default_theme())));

/// The theme every page is drawn in right now.
pub fn current() -> Arc<Theme> {
    CURRENT.read().unwrap().clone()
}

fn set_current(theme: Theme) -> Arc<Theme> {
    let theme = Arc::new(theme);
    *CURRENT.write().unwrap() = theme.clone();
    theme
}

/// Put the saved theme in force. One whose file has gone (a custom
/// theme deleted from the folder) leaves the default in force and the
/// setting as it is, so the file coming back brings the theme back.
pub async fn load(db: &SqlitePool) -> Arc<Theme> {
    let id = config::get_theme(db).await;
    let theme = list()
        .await
        .into_iter()
        .find(|t| t.id == id)
        .unwrap_or_else(default_theme);
    set_current(theme)
}

/// Save `id` as the theme and put it in force. An id that names no
/// theme is refused, and the one in force stays.
pub async fn choose(db: &SqlitePool, id: &str) -> Result<Arc<Theme>, String> {
    let Some(theme) = list().await.into_iter().find(|t| t.id == id) else {
        return Err(format!("There is no theme named \"{id}\"."));
    };
    config::set_theme(db, &theme.id)
        .await
        .map_err(|e| format!("Failed to save the theme: {e}"))?;
    Ok(set_current(theme))
}

/// Read a custom theme's first paint again from its stylesheet, when it
/// is the one in force. `handlers::themes` calls this with the text it
/// is about to serve, so a page loaded after the file was edited paints
/// first in the colors it then turns out to have.
pub fn refresh_first_paint(id: &str, css: &str) {
    let now = current();
    if now.id != id || !now.custom {
        return;
    }
    let paint = first_paint(css);
    if (
        paint.scheme.as_str(),
        paint.bg.as_str(),
        paint.text.as_str(),
    ) != (now.scheme.as_str(), now.bg.as_str(), now.text.as_str())
    {
        set_current(Theme {
            scheme: paint.scheme,
            bg: paint.bg,
            text: paint.text,
            ..(*now).clone()
        });
    }
}

/// Put the default back in force. For a test host that runs many apps
/// in one process: the snapshot is the process's, not an app's.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_for_tests() {
    set_current(default_theme());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_theme_is_read_out_of_the_base_stylesheet() {
        let default = default_theme();
        assert_eq!(
            (default.id.as_str(), default.label.as_str()),
            ("default", "Default")
        );
        assert_eq!(default.href, "");
        assert_eq!(
            (
                default.scheme.as_str(),
                default.bg.as_str(),
                default.text.as_str()
            ),
            ("dark", "#0f0f13", "#d4d4e0")
        );
    }

    #[test]
    fn the_shipped_themes_state_their_own_first_paint() {
        let themes = shipped();
        let ids: Vec<&str> = themes.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, vec!["default", "light", "kuroblack", "kokuyo"]);
        let of = |id: &str| themes.iter().find(|t| t.id == id).unwrap();
        assert_eq!(of("light").scheme, "light");
        assert_eq!(of("kokuyo").scheme, "light");
        assert_eq!(of("kuroblack").scheme, "dark");
        // Kuroblack is true black; the light ones are not the default's.
        assert_eq!(of("kuroblack").bg, "#000000");
        for theme in &themes[1..] {
            assert!(
                theme
                    .href
                    .starts_with(&format!("/static/css/themes/{}.css?v=", theme.id)),
                "{}",
                theme.href
            );
            assert!(!theme.custom);
            assert!(is_plain_color(&theme.bg) && is_plain_color(&theme.text));
        }
        assert_ne!(of("light").bg, of("default").bg);
        assert_ne!(of("kokuyo").bg, of("light").bg);
    }

    #[test]
    fn a_declaration_is_found_by_its_whole_name() {
        let css = "/* --bg: red; */ @media (prefers-color-scheme: dark) { } \
                   :root { --bg-card: #111; --bg : #222 ; color-scheme: light !important; \
                   --text:#333 }";
        let css = without_comments(css);
        assert_eq!(declared(&css, "--bg").as_deref(), Some("#222"));
        assert_eq!(declared(&css, "--bg-card").as_deref(), Some("#111"));
        assert_eq!(declared(&css, "color-scheme").as_deref(), Some("light"));
        // The last declaration of a rule needs no semicolon.
        assert_eq!(declared(&css, "--text").as_deref(), Some("#333"));
        assert_eq!(declared(&css, "--accent"), None);
        // A comment that never ends hides the rest.
        assert_eq!(without_comments("a /* b"), "a ");
    }

    #[test]
    fn what_a_theme_leaves_out_is_the_defaults() {
        let paint = first_paint(":root { --accent: #f00; }");
        assert_eq!(paint, *DEFAULT_PAINT);
        let paint = first_paint(":root { color-scheme: light; --bg: #fff; }");
        assert_eq!(
            (
                paint.scheme.as_str(),
                paint.bg.as_str(),
                paint.text.as_str()
            ),
            ("light", "#fff", "#d4d4e0")
        );
        // A scheme the shell has no word for, and a fill that is not a
        // plain color, are left out the same way.
        let paint = first_paint(":root { color-scheme: light dark; --bg: url(x.png); }");
        assert_eq!(paint, *DEFAULT_PAINT);
    }

    #[test]
    fn only_a_plain_color_reaches_the_page_shell() {
        for ok in [
            "#000",
            "#0f0f13",
            "#0f0f13cc",
            "rgb(15, 15, 19)",
            "hsl(240 12% 7%)",
            "oklch(0.2 0.02 280 / 0.9)",
            "black",
        ] {
            assert!(is_plain_color(ok), "{ok}");
        }
        for bad in [
            "",
            "red; } body { display: none",
            "#fff</style><script>",
            "url(https://example.com/x)",
            "var(--other)",
            "expression(alert(1))",
            "\"#fff\"",
            "#fff\\9",
            &"a".repeat(65),
        ] {
            assert!(!is_plain_color(bad), "{bad}");
        }
    }

    #[test]
    fn a_theme_of_ones_own_is_a_css_file_in_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, css: &str| std::fs::write(dir.path().join(name), css).unwrap();
        write(
            "tokyo-night.css",
            ":root { color-scheme: dark; --bg: #1a1b26; --text: #a9b1d6; }",
        );
        write(
            "paper_2.css",
            ":root { color-scheme: light; --bg: #fffdf5; }",
        );
        // Not themes: another kind of file, a name that is not an id, a
        // shipped theme's name, and a folder.
        write("notes.txt", "--bg: #fff;");
        write("My Theme.css", ":root { --bg: #fff; }");
        write("Loud.css", ":root { --bg: #fff; }");
        write("light.css", ":root { --bg: #123456; }");
        write("default.css", ":root { --bg: #123456; }");
        write("kokuyo.css", ":root { --bg: #123456; }");
        std::fs::create_dir(dir.path().join("folder.css")).unwrap();

        let themes = list_in(dir.path());
        let ids: Vec<&str> = themes.iter().map(|t| t.id.as_str()).collect();
        // The shipped ones first, then one's own by name.
        assert_eq!(
            ids,
            vec![
                "default",
                "light",
                "kuroblack",
                "kokuyo",
                "paper_2",
                "tokyo-night"
            ]
        );
        let tokyo = themes.iter().find(|t| t.id == "tokyo-night").unwrap();
        assert_eq!(tokyo.label, "Tokyo Night");
        assert_eq!(tokyo.href, "/themes/tokyo-night.css");
        assert!(tokyo.custom);
        assert_eq!(
            (
                tokyo.scheme.as_str(),
                tokyo.bg.as_str(),
                tokyo.text.as_str()
            ),
            ("dark", "#1a1b26", "#a9b1d6")
        );
        let paper = themes.iter().find(|t| t.id == "paper_2").unwrap();
        assert_eq!(paper.label, "Paper 2");
        assert_eq!(
            (paper.scheme.as_str(), paper.bg.as_str()),
            ("light", "#fffdf5")
        );
        // The shipped Light is still the shipped one.
        let light = themes.iter().find(|t| t.id == "light").unwrap();
        assert!(!light.custom);
        assert_ne!(light.bg, "#123456");

        // No folder at all is no themes of one's own, not an error.
        assert_eq!(list_in(&dir.path().join("missing")).len(), 4);
    }

    #[test]
    fn an_id_is_a_file_name_and_nothing_else() {
        for ok in ["a", "tokyo-night", "paper_2", "9lives"] {
            assert!(valid_id(ok), "{ok}");
        }
        for bad in [
            "",
            "-dash",
            "_under",
            "Caps",
            "has space",
            "dot.css",
            "../up",
            "a/b",
            &"a".repeat(65),
        ] {
            assert!(!valid_id(bad), "{bad}");
        }
        // A shipped name is never a file of one's own.
        let dir = Path::new("/data/themes");
        assert!(custom_path_in(dir, "light").is_none());
        assert!(custom_path_in(dir, "default").is_none());
        assert!(custom_path_in(dir, "kokuyo").is_none());
        assert!(custom_path_in(dir, "../secret").is_none());
        assert_eq!(
            custom_path_in(dir, "tokyo-night").unwrap(),
            Path::new("/data/themes/tokyo-night.css")
        );
    }

    #[tokio::test]
    async fn a_theme_file_is_served_and_nothing_else_in_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let css = ":root { --bg: #1a1b26; }";
        std::fs::write(dir.path().join("tokyo-night.css"), css).unwrap();
        std::fs::write(dir.path().join("secret.txt"), "not a theme").unwrap();
        std::fs::write(dir.path().join("light.css"), ":root { --bg: #123; }").unwrap();
        std::fs::write(dir.path().join("binary.css"), [0xff, 0xfe, 0x00]).unwrap();
        std::fs::write(
            dir.path().join("huge.css"),
            vec![b' '; MAX_THEME_BYTES as usize + 1],
        )
        .unwrap();
        // Something outside the folder that a path could try for.
        std::fs::write(dir.path().parent().unwrap().join("outside.css"), "x").ok();

        assert_eq!(
            custom_css_in(dir.path(), "tokyo-night").await.as_deref(),
            Some(css)
        );
        for id in [
            "missing",
            "secret",
            "secret.txt",
            "light",
            "binary",
            "huge",
            "../outside",
            "",
        ] {
            assert_eq!(custom_css_in(dir.path(), id).await, None, "{id}");
        }
    }

    /// A color's relative luminance, by WCAG's formula.
    fn luminance(hex: &str) -> f64 {
        let channel = |i: usize| {
            let c = f64::from(u8::from_str_radix(&hex[i..i + 2], 16).unwrap()) / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(1) + 0.7152 * channel(3) + 0.0722 * channel(5)
    }

    fn contrast(a: &str, b: &str) -> f64 {
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    /// Every color a stylesheet's theme rule gives, by name.
    fn colors(css: &str) -> std::collections::HashMap<String, String> {
        let css = without_comments(css);
        THEME_COLORS
            .iter()
            .filter_map(|name| {
                let value = declared(&css, name)?;
                (value.len() == 7 && value.starts_with('#')).then(|| ((*name).to_string(), value))
            })
            .collect()
    }

    /// The names a theme gives a color to: the theme block of base.css.
    const THEME_COLORS: &[&str] = &[
        "--bg",
        "--bg-card",
        "--bg-elevated",
        "--border",
        "--border-accent",
        "--text",
        "--text-bright",
        "--text-dim",
        "--accent",
        "--accent-hover",
        "--green",
        "--blue",
        "--red",
        "--red-hover",
        "--orange",
        "--yellow",
        "--lavender",
        "--signal-continuing",
        "--signal-ended",
        "--signal-missing",
        "--signal-unmonitored",
        "--signal-downloading",
        "--signal-ink",
        "--shadow-color",
        "--scrim-color",
    ];

    #[test]
    fn every_shipped_theme_gives_every_color_and_reads() {
        let base = colors(BASE_CSS);
        assert_eq!(
            base.len(),
            THEME_COLORS.len(),
            "base.css gives every theme color as a hex"
        );
        let mut sheets = vec![("default", base.clone())];
        for (id, _, css) in SHIPPED {
            let mut theme = base.clone();
            let own = colors(css);
            // A shipped theme states the whole palette itself, so a
            // change to the default's never leaks into it.
            for name in THEME_COLORS {
                if *name == "--signal-ink" {
                    continue;
                }
                assert!(own.contains_key(*name), "{id} does not set {name}");
            }
            theme.extend(own);
            sheets.push((id, theme));
        }
        for (id, theme) in &sheets {
            let c = |name: &str| theme[name].as_str();
            for surface in ["--bg", "--bg-card", "--bg-elevated"] {
                // What is read, and what stands out.
                assert!(
                    contrast(c("--text"), c(surface)) >= 7.0,
                    "{id}: text on {surface}"
                );
                assert!(
                    contrast(c("--text-bright"), c(surface)) >= 7.0,
                    "{id}: bright text on {surface}"
                );
            }
            // What steps back still reads on the page, and nearly as
            // well on a card (the default theme's own is 4.33 there).
            assert!(
                contrast(c("--text-dim"), c("--bg")) >= 4.5,
                "{id}: dim text on the page"
            );
            assert!(
                contrast(c("--text-dim"), c("--bg-card")) >= 4.3,
                "{id}: dim text on a card"
            );
            // The accent and the palette as text on the page and a card.
            for color in [
                "--accent",
                "--green",
                "--blue",
                "--red",
                "--orange",
                "--yellow",
                "--lavender",
            ] {
                for surface in ["--bg", "--bg-card"] {
                    assert!(
                        contrast(c(color), c(surface)) >= 4.5,
                        "{id}: {color} on {surface} is {:.2}",
                        contrast(c(color), c(surface))
                    );
                }
            }
            // A solid button's label is the page's color on the accent
            // or on red, and the count on a bar is the signal ink.
            for fill in ["--accent", "--accent-hover", "--red", "--green"] {
                assert!(
                    contrast(c("--bg"), c(fill)) >= 4.5,
                    "{id}: a button's label on {fill}"
                );
            }
            for signal in [
                "--signal-continuing",
                "--signal-ended",
                "--signal-missing",
                "--signal-unmonitored",
                "--signal-downloading",
            ] {
                assert!(
                    contrast(c("--signal-ink"), c(signal)) >= 3.0,
                    "{id}: the count on {signal} is {:.2}",
                    contrast(c("--signal-ink"), c(signal))
                );
            }
        }
    }
}
