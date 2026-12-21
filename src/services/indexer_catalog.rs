//! Seeded indexer catalog for the Settings → Indexers picker.
//!
//! Every indexer reaches Ryokan through Prowlarr or Jackett (or a
//! newznab endpoint), so an entry pre-fills defaults (name, private flag,
//! priority, min seeders) and leaves the URL and API key to the user.
//! Seed ratio and seed time stay `None`: the right value depends on each
//! tracker's rules and the user's buffer, so a baked-in number is wrong
//! as often as right. Picking a card sends `?tab=indexers&template=<slug>`
//! and the form re-renders pre-filled.

/// One curated indexer template: a card on the grid, and the form's
/// defaults when picked.
pub struct SeededIndexer {
    /// The `template=<slug>` query value. Unique and URL-safe.
    pub slug: &'static str,
    /// Card heading and the form's default name.
    pub display_name: &'static str,
    /// One line under the heading; must fit the grid's narrowest
    /// breakpoint.
    pub blurb: &'static str,
    /// Notes shown above the form once picked, for real gotchas only.
    /// Empty renders no panel.
    pub notes: &'static str,
    /// Private tracker: the upgrade sweep skips its releases unless the
    /// series opts in to private-tracker upgrades.
    pub is_private_tracker: bool,
    /// Sonarr-style priority, lower preferred. Range 1..=50, default 25.
    pub default_priority: i64,
    /// Seeder floor for the indexer's releases. 0 for Usenet, which has
    /// no peers.
    pub default_min_seeders: i64,
    pub default_seed_ratio: Option<f64>,
    /// Minutes.
    pub default_seed_time_minutes: Option<i64>,
    /// `torznab` or `newznab`: the form's Kind default.
    pub default_kind: &'static str,
    /// URL field placeholder, shaped like a real Prowlarr / Jackett URL.
    pub url_placeholder: &'static str,
    /// The catch-all Generic Torznab / Newznab cards, drawn apart from
    /// the curated ones.
    pub is_generic: bool,
}

/// The picker's cards in render order. Generic entries go last, as in
/// Sonarr.
pub const SEEDED: &[SeededIndexer] = &[
    SeededIndexer {
        slug: "animebytes",
        display_name: "AnimeBytes",
        blurb: "Anime private tracker",
        notes: "",
        is_private_tracker: true,
        default_priority: 15,
        default_min_seeders: 1,
        default_seed_ratio: None,
        default_seed_time_minutes: None,
        default_kind: "torznab",
        url_placeholder: "https://prowlarr.local/{N}/api",
        is_generic: false,
    },
    SeededIndexer {
        slug: "bakabt",
        display_name: "BakaBT",
        blurb: "Anime private tracker",
        notes: "",
        is_private_tracker: true,
        default_priority: 20,
        default_min_seeders: 1,
        default_seed_ratio: None,
        default_seed_time_minutes: None,
        default_kind: "torznab",
        url_placeholder: "https://prowlarr.local/{N}/api",
        is_generic: false,
    },
    SeededIndexer {
        slug: "u2",
        display_name: "U2",
        blurb: "Anime private tracker",
        notes: "",
        is_private_tracker: true,
        default_priority: 25,
        default_min_seeders: 1,
        default_seed_ratio: None,
        default_seed_time_minutes: None,
        default_kind: "torznab",
        url_placeholder: "https://prowlarr.local/{N}/api",
        is_generic: false,
    },
    SeededIndexer {
        slug: "nekobt",
        display_name: "nekoBT",
        blurb: "Public anime tracker",
        notes: "",
        is_private_tracker: false,
        default_priority: 30,
        default_min_seeders: 2,
        default_seed_ratio: None,
        default_seed_time_minutes: None,
        default_kind: "torznab",
        url_placeholder: "https://prowlarr.local/{N}/api",
        is_generic: false,
    },
    // Nyaa's adult side. The built-in Nyaa search never touches it, so
    // this is how an adult title gets an indexer at all.
    SeededIndexer {
        slug: "sukebei",
        display_name: "Sukebei",
        blurb: "Adult anime tracker",
        notes: "",
        is_private_tracker: false,
        default_priority: 35,
        default_min_seeders: 2,
        default_seed_ratio: None,
        default_seed_time_minutes: None,
        default_kind: "torznab",
        url_placeholder: "https://prowlarr.local/{N}/api",
        is_generic: false,
    },
    SeededIndexer {
        slug: "tokyotosho",
        display_name: "Tokyo Toshokan",
        blurb: "Public anime tracker",
        notes: "",
        is_private_tracker: false,
        default_priority: 40,
        default_min_seeders: 2,
        default_seed_ratio: None,
        default_seed_time_minutes: None,
        default_kind: "torznab",
        url_placeholder: "https://prowlarr.local/{N}/api",
        is_generic: false,
    },
    // The most used paid Usenet indexer in the *arr world.
    SeededIndexer {
        slug: "nzbgeek",
        display_name: "NZBGeek",
        blurb: "Usenet indexer (paid)",
        notes: "",
        is_private_tracker: false,
        default_priority: 30,
        default_min_seeders: 0,
        default_seed_ratio: None,
        default_seed_time_minutes: None,
        default_kind: "newznab",
        // NZBGeek's own endpoint (Sonarr's preset), for adding it
        // without Prowlarr.
        url_placeholder: "https://api.nzbgeek.info/api",
        is_generic: false,
    },
    SeededIndexer {
        slug: "generic-torznab",
        display_name: "Generic Torznab",
        blurb: "Any torznab-compatible indexer",
        notes: "",
        is_private_tracker: false,
        default_priority: 25,
        default_min_seeders: 1,
        default_seed_ratio: None,
        default_seed_time_minutes: None,
        default_kind: "torznab",
        url_placeholder: "https://prowlarr.local/{N}/api",
        is_generic: true,
    },
    SeededIndexer {
        slug: "generic-newznab",
        display_name: "Generic Newznab",
        blurb: "Any newznab-compatible Usenet indexer",
        notes: "",
        is_private_tracker: false,
        default_priority: 25,
        default_min_seeders: 0,
        default_seed_ratio: None,
        default_seed_time_minutes: None,
        default_kind: "newznab",
        url_placeholder: "https://nzb.indexer.example/api",
        is_generic: true,
    },
];

/// A seed by slug (case-sensitive). `None` reads as no template.
pub fn find_seed(slug: &str) -> Option<&'static SeededIndexer> {
    SEEDED.iter().find(|s| s.slug == slug)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// `find_seed` returns the first match, so a duplicate would shadow
    /// the later entry.
    #[test]
    fn slugs_are_unique() {
        let mut seen: HashSet<&'static str> = HashSet::new();
        for s in SEEDED {
            assert!(seen.insert(s.slug), "duplicate slug: {}", s.slug);
        }
    }

    /// Slugs go into a query param unescaped.
    #[test]
    fn slugs_are_url_safe() {
        for s in SEEDED {
            assert!(
                s.slug
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "slug {:?} contains a non-URL-safe character",
                s.slug
            );
            assert!(!s.slug.is_empty(), "empty slug not allowed");
        }
    }

    #[test]
    fn display_names_are_non_empty() {
        for s in SEEDED {
            assert!(
                !s.display_name.is_empty(),
                "empty display_name for slug {:?}",
                s.slug
            );
        }
    }

    #[test]
    fn generic_entries_come_last() {
        let mut seen_generic = false;
        for s in SEEDED {
            if s.is_generic {
                seen_generic = true;
            } else {
                assert!(
                    !seen_generic,
                    "non-generic seed {:?} appears after a generic entry; \
                     Generic cards must sit at the end of the grid",
                    s.slug
                );
            }
        }
        assert!(
            seen_generic,
            "catalog must include at least one generic fallback (Generic Torznab / Newznab)"
        );
    }

    #[test]
    fn catalog_covers_private_and_public_and_generic() {
        let private_count = SEEDED
            .iter()
            .filter(|s| s.is_private_tracker && !s.is_generic)
            .count();
        let public_count = SEEDED
            .iter()
            .filter(|s| !s.is_private_tracker && !s.is_generic)
            .count();
        let generic_count = SEEDED.iter().filter(|s| s.is_generic).count();
        assert!(private_count > 0, "expected at least one private tracker");
        assert!(public_count > 0, "expected at least one public tracker");
        assert!(generic_count >= 2, "expected the two generic fall-throughs");
    }

    /// The upsert handler accepts only these two kinds.
    #[test]
    fn default_kind_is_torznab_or_newznab() {
        for s in SEEDED {
            assert!(
                matches!(s.default_kind, "torznab" | "newznab"),
                "seed {:?} has invalid kind {:?}",
                s.slug,
                s.default_kind
            );
        }
    }

    /// The handler's accepted range.
    #[test]
    fn default_priority_in_range() {
        for s in SEEDED {
            assert!(
                (1..=50).contains(&s.default_priority),
                "seed {:?} priority {} out of [1, 50]",
                s.slug,
                s.default_priority
            );
        }
    }

    #[test]
    fn find_seed_resolves_known_slugs() {
        let ab = find_seed("animebytes").expect("animebytes seed exists");
        assert_eq!(ab.display_name, "AnimeBytes");
        assert!(ab.is_private_tracker);
        assert!(!ab.is_generic);

        let nekobt = find_seed("nekobt").expect("nekobt seed exists");
        // Public per the owner's own knowledge of the tracker, against
        // some published lists. Check its registration model before
        // flipping this: the flag gates private-tracker upgrades.
        assert!(!nekobt.is_private_tracker, "nekoBT is public");

        let generic = find_seed("generic-torznab").expect("generic torznab seed exists");
        assert!(generic.is_generic);
        assert_eq!(generic.default_kind, "torznab");

        let generic_nzb = find_seed("generic-newznab").expect("generic newznab seed exists");
        assert!(generic_nzb.is_generic);
        assert_eq!(generic_nzb.default_kind, "newznab");
    }

    #[test]
    fn find_seed_returns_none_for_unknown_slug() {
        assert!(find_seed("does-not-exist").is_none());
        assert!(find_seed("").is_none());
        // Case-sensitive: a hand-typed `AnimeBytes` falls through.
        assert!(find_seed("AnimeBytes").is_none());
    }
}
