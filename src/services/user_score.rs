//! User-score badges.
//!
//! AniList stores one number per entry and the user picks its display
//! format (`external_accounts.score_format`). The format is applied at
//! render time, so a format change on AniList reaches every badge on the
//! next sync without rewriting series rows. MAL scores (0 to 10) are
//! treated as POINT_10. A score of 0 means unrated and shows nothing, as
//! on AniList.

/// Format a `series.user_score` in the account's `score_format`.
///
/// `None` for no score, a score of 0 or less, NaN (which casts to 0), or
/// an empty format (no linked account: a leftover score would otherwise
/// show through the wrong scale).
///
/// - `POINT_3`: `Smiley(Sad | Neutral | Happy)`.
/// - `POINT_5`: stars, `★★★☆☆`.
/// - `POINT_10`, and any unknown format: `8`.
/// - `POINT_10_DECIMAL`: `8.5`.
/// - `POINT_100`: `85`.
pub fn format_user_score(score: Option<f64>, score_format: &str) -> Option<FormattedUserScore> {
    if score_format.is_empty() {
        return None;
    }
    let s = score?;
    if s.is_nan() || s <= 0.0 {
        return None;
    }
    Some(match score_format {
        "POINT_3" => format_point_3(s),
        "POINT_5" => FormattedUserScore::Text(format_point_5(s)),
        "POINT_10_DECIMAL" => FormattedUserScore::Text(format!("{s:.1}")),
        "POINT_100" => FormattedUserScore::Text(format!("{}", s.round() as i64)),
        _ => FormattedUserScore::Text(format!("{}", s.round() as i64)),
    })
}

/// A formatted score: text, or AniList's POINT_3 face drawn as inline SVG.
#[derive(Debug, Clone, PartialEq)]
pub enum FormattedUserScore {
    Text(String),
    Smiley(Smiley),
}

/// AniList's POINT_3 scale, stored as `1.0` / `2.0` / `3.0`. Any other
/// value renders as a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Smiley {
    Sad,
    Neutral,
    Happy,
}

impl FormattedUserScore {
    /// Markup for templates, used with `|safe`. The text variant is safe
    /// by construction (digits and stars).
    pub fn render_html(&self) -> String {
        match self {
            FormattedUserScore::Text(s) => s.clone(),
            FormattedUserScore::Smiley(s) => s.svg().to_string(),
        }
    }
}

impl Smiley {
    /// Inline outline SVG. The `currentColor` stroke takes the badge's
    /// color.
    pub fn svg(&self) -> &'static str {
        match self {
            Smiley::Sad => SAD_SVG,
            Smiley::Neutral => NEUTRAL_SVG,
            Smiley::Happy => HAPPY_SVG,
        }
    }
}

const SAD_SVG: &str = r#"<svg class="user-score-smiley" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-label="Score: sad"><circle cx="12" cy="12" r="10"/><path d="M16 16s-1.5-2-4-2-4 2-4 2"/><line x1="9" y1="9" x2="9.01" y2="9"/><line x1="15" y1="9" x2="15.01" y2="9"/></svg>"#;
const NEUTRAL_SVG: &str = r#"<svg class="user-score-smiley" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-label="Score: neutral"><circle cx="12" cy="12" r="10"/><line x1="8" y1="15" x2="16" y2="15"/><line x1="9" y1="9" x2="9.01" y2="9"/><line x1="15" y1="9" x2="15.01" y2="9"/></svg>"#;
const HAPPY_SVG: &str = r#"<svg class="user-score-smiley" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-label="Score: happy"><circle cx="12" cy="12" r="10"/><path d="M8 14s1.5 2 4 2 4-2 4-2"/><line x1="9" y1="9" x2="9.01" y2="9"/><line x1="15" y1="9" x2="15.01" y2="9"/></svg>"#;

fn format_point_3(s: f64) -> FormattedUserScore {
    let n = s.round() as i64;
    match n {
        1 => FormattedUserScore::Smiley(Smiley::Sad),
        2 => FormattedUserScore::Smiley(Smiley::Neutral),
        3 => FormattedUserScore::Smiley(Smiley::Happy),
        _ => FormattedUserScore::Text(format!("{n}")),
    }
}

/// Five stars, filled to the score. Out of range renders as a number.
fn format_point_5(s: f64) -> String {
    let n = s.round() as i64;
    if !(1..=5).contains(&n) {
        return format!("{n}");
    }
    let filled = n as usize;
    let empty = 5 - filled;
    format!("{}{}", "★".repeat(filled), "☆".repeat(empty))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn none_score_returns_none() {
        assert!(format_user_score(None, "POINT_10").is_none());
    }

    #[test]
    fn zero_score_returns_none_for_every_format() {
        // Unrated must never render as "You: 0", in any format.
        for fmt in [
            "POINT_3",
            "POINT_5",
            "POINT_10",
            "POINT_10_DECIMAL",
            "POINT_100",
            "GARBAGE",
        ] {
            assert!(
                format_user_score(Some(0.0), fmt).is_none(),
                "format {fmt} must hide score 0"
            );
        }
    }

    #[test]
    fn negative_scores_return_none() {
        assert!(format_user_score(Some(-1.0), "POINT_10").is_none());
        assert!(format_user_score(Some(-99.0), "POINT_100").is_none());
    }

    fn text(s: &str) -> FormattedUserScore {
        FormattedUserScore::Text(s.into())
    }

    #[test]
    fn point_10_renders_integer() {
        assert_eq!(format_user_score(Some(8.0), "POINT_10"), Some(text("8")));
        // Rounded, never "8.5".
        assert_eq!(format_user_score(Some(8.5), "POINT_10"), Some(text("9")));
        assert_eq!(format_user_score(Some(8.4), "POINT_10"), Some(text("8")));
    }

    #[test]
    fn point_10_decimal_renders_one_fraction() {
        assert_eq!(
            format_user_score(Some(8.5), "POINT_10_DECIMAL"),
            Some(text("8.5"))
        );
        assert_eq!(
            format_user_score(Some(7.0), "POINT_10_DECIMAL"),
            Some(text("7.0"))
        );
    }

    #[test]
    fn point_100_renders_integer() {
        assert_eq!(format_user_score(Some(85.0), "POINT_100"), Some(text("85")));
        assert_eq!(
            format_user_score(Some(99.7), "POINT_100"),
            Some(text("100"))
        );
    }

    #[test]
    fn point_3_renders_smiley_variants() {
        assert_eq!(
            format_user_score(Some(1.0), "POINT_3"),
            Some(FormattedUserScore::Smiley(Smiley::Sad))
        );
        assert_eq!(
            format_user_score(Some(2.0), "POINT_3"),
            Some(FormattedUserScore::Smiley(Smiley::Neutral))
        );
        assert_eq!(
            format_user_score(Some(3.0), "POINT_3"),
            Some(FormattedUserScore::Smiley(Smiley::Happy))
        );
        assert_eq!(format_user_score(Some(4.0), "POINT_3"), Some(text("4")));
    }

    #[test]
    fn smiley_svg_contains_currentcolor_stroke() {
        // A theme colors the badge: the SVG must not hardcode a color.
        for s in [Smiley::Sad, Smiley::Neutral, Smiley::Happy] {
            assert!(
                s.svg().contains(r#"stroke="currentColor""#),
                "{:?} SVG must use currentColor stroke",
                s
            );
            assert!(
                s.svg().starts_with("<svg"),
                "{:?} SVG must be a complete <svg> element",
                s
            );
        }
    }

    #[test]
    fn render_html_returns_text_or_svg_per_variant() {
        assert_eq!(text("8").render_html(), "8");
        let happy = FormattedUserScore::Smiley(Smiley::Happy);
        assert!(happy.render_html().contains("<svg"));
        assert!(happy.render_html().contains("Score: happy"));
    }

    #[test]
    fn point_5_stars() {
        assert_eq!(format_user_score(Some(1.0), "POINT_5"), Some(text("★☆☆☆☆")));
        assert_eq!(format_user_score(Some(3.0), "POINT_5"), Some(text("★★★☆☆")));
        assert_eq!(format_user_score(Some(5.0), "POINT_5"), Some(text("★★★★★")));
        assert_eq!(format_user_score(Some(6.0), "POINT_5"), Some(text("6")));
    }

    #[test]
    fn unknown_non_empty_format_falls_through_to_point_10() {
        assert_eq!(format_user_score(Some(8.0), "POINT_NEW"), Some(text("8")));
        assert_eq!(
            format_user_score(Some(8.0), "POINT_FUTURE_42"),
            Some(text("8"))
        );
    }

    #[test]
    fn empty_format_returns_none_to_hide_stale_scores() {
        // After an unlink the handler passes "" while rows may still carry
        // a POINT_100 score, which POINT_10 would show as "You: 85".
        assert!(format_user_score(Some(85.0), "").is_none());
        assert!(format_user_score(Some(8.5), "").is_none());
    }

    #[test]
    fn nan_score_returns_none() {
        assert!(format_user_score(Some(f64::NAN), "POINT_10").is_none());
    }

    #[test]
    fn mal_scores_render_via_point_10_fallback() {
        // Linking a MAL account stores "POINT_10" as its format.
        assert_eq!(format_user_score(Some(7.0), "POINT_10"), Some(text("7")));
    }
}
