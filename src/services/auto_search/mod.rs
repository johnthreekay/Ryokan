use std::collections::{HashMap, HashSet};

use futures_util::stream::{self, StreamExt};

use sqlx::SqlitePool;

use crate::models::config::Config;
use crate::services::custom_formats::CompiledCustomFormat;
use crate::services::source::{self, ClassificationResult, Resolution, Source};
use crate::services::{
    anilist::AnimeDetail,
    group_filter::{self, GroupFilter},
    identify, media,
    numbering::{AirDates, Numbering},
    nyaa::{self, SearchOptions, SearchResult},
    quality,
    release_title::{self, SeriesAnchors},
    rss,
};

mod aliases;
mod indexer_queries;
mod pack_detection;
mod provenance;
mod release_parse;
mod scoring;
mod seadex_lookup;
mod search_target;

use aliases::numbered_season_aliases;
use aliases::{GatePrecompute, names_before_a_number};
pub use aliases::{
    MatchOutcome, bracketed_words, can_be_a_season, classify_match_detailed, collect_aliases,
    collect_extended_aliases, collect_extended_aliases_for_episode,
    collect_extended_aliases_for_single, collect_sibling_aliases, dedupe_strings,
    distinctive_overlap_ratio, entry_name_segments, entry_names_for_single, franchise_names,
    is_generic_title_token, name_marks, name_words, names_beside_its_season,
    names_more_than_the_series, normalize_title, season_variant_aliases, sequel_base,
    sequel_variants_of, series_title_names_more, sole_bracket_group, token_overlap_ratio,
    token_set, with_alternate_titles,
};
#[cfg(test)]
use aliases::{classify_match, matches_target};
pub(crate) use aliases::{
    distinctive_words, is_distinctive_base, is_season_marker_token, normalized_parts,
};
use indexer_queries::{indexer_queries, native_script_wanted, title_query};
pub use pack_detection::{
    PackFacts, TRANSITIVE_WALK_MAX_FETCHES, detect_sibling_entries_in_pack,
    detect_siblings_by_subtitle, detect_siblings_numbered_from,
    expand_parent_with_transitive_relations, is_transitive_walk_source,
};
pub(crate) use pack_detection::{SiblingMatch, is_pack_candidate_relation};
pub use provenance::{
    AliasMatch, IdentityNote, IdentityVerdict, MatchKind, MatchPhase, MatchProvenance,
    history_summary,
};
pub(crate) use release_parse::{
    extract_part_number, is_media_filename, names_a_non_video_file, numbered_show, numbers_a_film,
    show_without_part_words,
};
pub use release_parse::{
    film_part_number, has_selective_discriminator, infer_season_from_detail, part_number_of_titles,
    pick_wanted_file_indices,
};
use release_parse::{normalize_subtitle, trailing_subtitle_of, within_episode_slack};
use scoring::{
    apply_cf_seadex_overlay, apply_cf_seadex_overlay_with_breakdown, rescore_for_auto_search,
    rescore_for_auto_search_with_breakdown,
};
use seadex_lookup::{fetch_seadex_payload, is_seadex_match};
pub use seadex_lookup::{prewarm_seadex_negative, seadex_warm_cache_from_db};
pub(crate) use seadex_lookup::{seadex_gates, seadex_hashes_for_rss};
pub use search_target::{
    SearchTarget, build_missing_targets, build_monitored_targets, build_upgrade_targets,
    searchable_episodes,
};

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct AutoSearchHit {
    pub target_label: String,
    pub release_title: String,
    pub release_group: String,
    pub quality_tier: String,
    pub url: String,
    pub score: i32,
}

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct AutoSearchReport {
    pub grabbed: Vec<AutoSearchHit>,
    pub skipped: Vec<String>,
    /// Set when the per-target loop was stopped from outside (the series
    /// was removed). `emit_auto_search_terminal` then sends no terminal
    /// event, so the "cancelled" toast isn't overwritten.
    #[serde(default)]
    pub cancelled: bool,
    /// Advisory lines the terminal toast shows above the per-target
    /// reasons (an adult title with no indexer configured). Carried here,
    /// not emitted mid-search, because the progress toast shows one event
    /// at a time.
    #[serde(default)]
    pub notes: Vec<String>,
}

/// What the automatic title gate and the release filter turned away during
/// one search, for the report. `inexact`: titles that named the series
/// only loosely (an alternate title would admit them).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateDiagnostics {
    pub inexact: Vec<String>,
    /// `(release title, the entry it looked like)`.
    pub looked_like: Vec<(String, String)>,
    /// `(release title, the other library series it fits as well)`.
    pub shared: Vec<(String, String)>,
    /// `(release title, the later show of the series' name it may be)`
    /// (`identify::later_namesake`).
    pub later_show: Vec<(String, String)>,
    /// `(release title, the day it was posted)`: releases posted too long
    /// before the episode aired to be it (`Numbering::posted_too_early`).
    pub too_early: Vec<(String, String)>,
    /// Packs whose episode range runs past the end of the season they name
    /// and fits no offset (`Numbering::for_release`).
    pub past_the_end: Vec<String>,
    /// Releases without room for one episode
    /// (`quality::too_small_for_an_episode`).
    pub too_small: Vec<String>,
    /// `(release title, why)`: releases turned away from a film or
    /// one-episode entry because they hold more than one episode, or name
    /// none and something else can claim them as well
    /// (`rss::WholeEntryRefusal::reason`).
    pub unnumbered: Vec<(String, String)>,
    /// `(release title, the number)`: titles that count past a film or
    /// one-episode entry (`rss::WholeEntryRefusal::PastTheEntry`).
    pub past_the_entry: Vec<(String, String)>,
    /// `(release title, why)`: packs of a season the series is not
    /// (`identify::names_another_season`), or of earlier ones too
    /// (`identify::holds_an_earlier_season`).
    pub other_season: Vec<(String, &'static str)>,
    /// Packs that may be another part of the series' season, by their
    /// names, and why their files don't make them the series' own
    /// (`rss::LaterPart`).
    pub earlier_part: Vec<(String, rss::PackRefusal)>,
    /// `(release title, why the group filter refused it)`
    /// (`group_filter::Refusal::reason`).
    pub outside_group_filter: Vec<(String, String)>,
    /// Dubs without the original audio, turned away because subs are
    /// preferred (`group_filter::Refusal::DubOnly`).
    pub dub_only: Vec<String>,
    /// Releases from allowed groups that a later stage (BD only, the
    /// Custom Format minimum score, the blocklist) turned away. Reported
    /// only beside `outside_group_filter`, so the group filter never
    /// reads as the whole explanation. Not counted by `len` / `is_empty`.
    pub dropped_after_group_filter: usize,
}

impl GateDiagnostics {
    pub fn is_empty(&self) -> bool {
        self.inexact.is_empty()
            && self.looked_like.is_empty()
            && self.shared.is_empty()
            && self.later_show.is_empty()
            && self.too_early.is_empty()
            && self.past_the_end.is_empty()
            && self.too_small.is_empty()
            && self.unnumbered.is_empty()
            && self.past_the_entry.is_empty()
            && self.other_season.is_empty()
            && self.earlier_part.is_empty()
            && self.outside_group_filter.is_empty()
            && self.dub_only.is_empty()
    }

    fn note_unnumbered(&mut self, title: &str, reason: String) {
        if !self
            .unnumbered
            .iter()
            .any(|(t, _)| t.eq_ignore_ascii_case(title))
        {
            self.unnumbered.push((title.to_string(), reason));
        }
    }

    fn note_past_the_entry(&mut self, title: &str, number: String) {
        if !self
            .past_the_entry
            .iter()
            .any(|(t, _)| t.eq_ignore_ascii_case(title))
        {
            self.past_the_entry.push((title.to_string(), number));
        }
    }

    fn note_other_season(&mut self, title: &str, why: &'static str) {
        if !self
            .other_season
            .iter()
            .any(|(t, _)| t.eq_ignore_ascii_case(title))
        {
            self.other_season.push((title.to_string(), why));
        }
    }

    fn note_earlier_part(&mut self, title: &str, refusal: rss::PackRefusal) {
        if !self
            .earlier_part
            .iter()
            .any(|(t, _)| t.eq_ignore_ascii_case(title))
        {
            self.earlier_part.push((title.to_string(), refusal));
        }
    }

    fn note_outside_group_filter(&mut self, title: &str, reason: String) {
        if !self
            .outside_group_filter
            .iter()
            .any(|(t, _)| t.eq_ignore_ascii_case(title))
        {
            self.outside_group_filter.push((title.to_string(), reason));
        }
    }

    fn note_dub_only(&mut self, title: &str) {
        if !self.dub_only.iter().any(|t| t.eq_ignore_ascii_case(title)) {
            self.dub_only.push(title.to_string());
        }
    }

    fn note_shared(&mut self, title: &str, entry: &str) {
        if !self
            .shared
            .iter()
            .any(|(t, _)| t.eq_ignore_ascii_case(title))
        {
            self.shared.push((title.to_string(), entry.to_string()));
        }
    }

    fn note_later_show(&mut self, title: &str, entry: &str) {
        if !self
            .later_show
            .iter()
            .any(|(t, _)| t.eq_ignore_ascii_case(title))
        {
            self.later_show.push((title.to_string(), entry.to_string()));
        }
    }

    fn note_too_early(&mut self, title: &str, posted: &str) {
        if !self
            .too_early
            .iter()
            .any(|(t, _)| t.eq_ignore_ascii_case(title))
        {
            self.too_early.push((title.to_string(), posted.to_string()));
        }
    }

    fn note_past_the_end(&mut self, title: &str) {
        if !self
            .past_the_end
            .iter()
            .any(|t| t.eq_ignore_ascii_case(title))
        {
            self.past_the_end.push(title.to_string());
        }
    }

    fn note_too_small(&mut self, title: &str) {
        if !self.too_small.iter().any(|t| t.eq_ignore_ascii_case(title)) {
            self.too_small.push(title.to_string());
        }
    }

    fn note_inexact(&mut self, title: &str) {
        if !self.inexact.iter().any(|t| t.eq_ignore_ascii_case(title)) {
            self.inexact.push(title.to_string());
        }
    }

    fn note_looked_like(&mut self, title: &str, entry: &str) {
        if !self
            .looked_like
            .iter()
            .any(|(t, _)| t.eq_ignore_ascii_case(title))
        {
            self.looked_like
                .push((title.to_string(), entry.to_string()));
        }
    }

    /// One user-facing sentence per kind, `noun` naming what was
    /// searched for (`release`, `batch release`). `None` when nothing was
    /// turned away.
    pub fn describe(&self, noun: &str) -> Option<String> {
        let mut parts = Vec::new();
        if !self.inexact.is_empty() {
            let sample = self
                .inexact
                .iter()
                .take(2)
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) looked close but none named the series exactly, for example {}. Add an alternate title on the series page if one of them is right.",
                self.inexact.len(),
                sample
            ));
        }
        if !self.looked_like.is_empty() {
            let sample = self
                .looked_like
                .iter()
                .take(2)
                .map(|(t, entry)| format!("\"{t}\" (looks like {entry})"))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) named the series but fit another entry of it better, for example {}.",
                self.looked_like.len(),
                sample
            ));
        }
        if !self.shared.is_empty() {
            let sample = self
                .shared
                .iter()
                .take(2)
                .map(|(t, entry)| format!("\"{t}\" (also {entry})"))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) fit another series in the library just as well, for example {}. An alternate title on the series page that the release uses tells them apart.",
                self.shared.len(),
                sample
            ));
        }
        if !self.later_show.is_empty() {
            let sample = self
                .later_show
                .iter()
                .take(2)
                .map(|(t, entry)| format!("\"{t}\" (or {entry})"))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) could be a later show of the same name, for example {}. Interactive search still lists them.",
                self.later_show.len(),
                sample
            ));
        }
        if !self.too_early.is_empty() {
            let sample = self
                .too_early
                .iter()
                .take(2)
                .map(|(t, posted)| format!("\"{t}\" (posted {posted})"))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) were posted long before the episode aired, so their number counts on from an earlier season, for example {}. Interactive search still lists them.",
                self.too_early.len(),
                sample
            ));
        }
        if !self.past_the_end.is_empty() {
            let sample = self
                .past_the_end
                .iter()
                .take(2)
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) had an episode range that runs past the last episode of the season, for example {}. Interactive search still lists them.",
                self.past_the_end.len(),
                sample
            ));
        }
        if !self.too_small.is_empty() {
            let sample = self
                .too_small
                .iter()
                .take(2)
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) are too small to hold an episode, for example {}. Interactive search still lists them.",
                self.too_small.len(),
                sample
            ));
        }
        if !self.unnumbered.is_empty() {
            let sample = self
                .unnumbered
                .iter()
                .take(2)
                .map(|(t, why)| format!("\"{t}\" ({why})"))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) could be a whole series, or another show or film of the same name, for example {}. Interactive search still lists them.",
                self.unnumbered.len(),
                sample
            ));
        }
        if !self.past_the_entry.is_empty() {
            let sample = self
                .past_the_entry
                .iter()
                .take(2)
                .map(|(t, number)| format!("\"{t}\" ({number})"))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) had an episode number this one-episode entry does not reach, for example {}. Interactive search still lists them.",
                self.past_the_entry.len(),
                sample
            ));
        }
        if !self.other_season.is_empty() {
            let sample = self
                .other_season
                .iter()
                .take(2)
                .map(|(t, why)| format!("\"{t}\" ({why})"))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) held other seasons than this one, for example {}. Interactive search still lists them.",
                self.other_season.len(),
                sample
            ));
        }
        if !self.earlier_part.is_empty() {
            let sample = self
                .earlier_part
                .iter()
                .take(2)
                .map(|(t, why)| format!("\"{t}\" ({})", why.reason()))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) could be another part of the season, for example {}. Interactive search still lists them.",
                self.earlier_part.len(),
                sample
            ));
        }
        if !self.outside_group_filter.is_empty() {
            let sample = self
                .outside_group_filter
                .iter()
                .take(2)
                .map(|(t, why)| format!("\"{t}\" ({why})"))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) came from a group the group filter leaves out, for example {}. Interactive search still lists them.",
                self.outside_group_filter.len(),
                sample
            ));
            if self.dropped_after_group_filter > 0 {
                parts.push(format!(
                    "Another {} {noun}(s) from allowed groups were turned away by the quality settings or the blocklist.",
                    self.dropped_after_group_filter
                ));
            }
        }
        if !self.dub_only.is_empty() {
            let sample = self
                .dub_only
                .iter()
                .take(2)
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) are dubs without the original audio, and Audio preference is Prefer Subs, for example {}. Interactive search still lists them.",
                self.dub_only.len(),
                sample
            ));
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    /// Every title turned away, for a log line's detail.
    pub fn log_detail(&self) -> String {
        self.inexact
            .iter()
            .cloned()
            .chain(
                self.looked_like
                    .iter()
                    .map(|(t, entry)| format!("{t} (looks like {entry})")),
            )
            .chain(
                self.shared
                    .iter()
                    .map(|(t, entry)| format!("{t} (also {entry})")),
            )
            .chain(
                self.later_show
                    .iter()
                    .map(|(t, entry)| format!("{t} (or {entry})")),
            )
            .chain(
                self.too_early
                    .iter()
                    .map(|(t, posted)| format!("{t} (posted {posted})")),
            )
            .chain(
                self.past_the_end
                    .iter()
                    .map(|t| format!("{t} (runs past the end of the season)")),
            )
            .chain(
                self.too_small
                    .iter()
                    .map(|t| format!("{t} (too small to hold an episode)")),
            )
            .chain(
                self.unnumbered
                    .iter()
                    .map(|(t, why)| format!("{t} ({why})")),
            )
            .chain(
                self.past_the_entry
                    .iter()
                    .map(|(t, number)| format!("{t} ({number})")),
            )
            .chain(
                self.other_season
                    .iter()
                    .map(|(t, why)| format!("{t} ({why})")),
            )
            .chain(
                self.earlier_part
                    .iter()
                    .map(|(t, why)| format!("{t} ({})", why.reason())),
            )
            .chain(
                self.outside_group_filter
                    .iter()
                    .map(|(t, why)| format!("{t} ({why})")),
            )
            .chain(
                self.dub_only
                    .iter()
                    .map(|t| format!("{t} ({})", group_filter::Refusal::DubOnly.reason(""))),
            )
            .collect::<Vec<_>>()
            .join(" | ")
    }

    pub fn len(&self) -> usize {
        self.inexact.len()
            + self.looked_like.len()
            + self.shared.len()
            + self.later_show.len()
            + self.too_early.len()
            + self.past_the_end.len()
            + self.too_small.len()
            + self.unnumbered.len()
            + self.past_the_entry.len()
            + self.other_season.len()
            + self.earlier_part.len()
            + self.outside_group_filter.len()
            + self.dub_only.len()
    }
}

/// Drop every candidate `filter` refuses (a SeaDex pick included) and
/// note it for the report, so "nothing found" can say a release was there.
fn drop_refused(
    candidates: &mut Vec<SearchResult>,
    filter: &GroupFilter,
    diag: &std::sync::Mutex<GateDiagnostics>,
) {
    candidates.retain(|c| match filter.check(&c.title, &c.group) {
        Ok(()) => true,
        Err(group_filter::Refusal::DubOnly) => {
            diag.lock().unwrap().note_dub_only(&c.title);
            false
        }
        Err(refusal) => {
            diag.lock()
                .unwrap()
                .note_outside_group_filter(&c.title, refusal.reason(&c.group));
            false
        }
    });
}

/// Drop every candidate without room for one episode, and note it for the
/// report.
fn drop_too_small(
    candidates: &mut Vec<SearchResult>,
    episode_minutes: Option<i32>,
    diag: &std::sync::Mutex<GateDiagnostics>,
) {
    candidates.retain(|c| {
        let too_small = quality::too_small_for_an_episode(c.size_bytes, episode_minutes);
        if too_small {
            diag.lock().unwrap().note_too_small(&c.title);
        }
        !too_small
    });
}

/// Whether the title's episode range, if it gives one, can be the season's
/// own numbers or fits its offset (`Numbering::for_release`).
fn range_is_placed(title: &str, anchors: &SeriesAnchors, numbering: Numbering) -> bool {
    let release = release_title::parse(title);
    let numbers = release.for_series(anchors).episodes;
    numbering.for_release(&release, &numbers).is_some()
}

/// Drop every pack whose episode range is not placed ([`range_is_placed`]),
/// and note it for the report. The import would file it under the numbers
/// its files carry. A SeaDex pick is dropped too: SeaDex vouches for the
/// series, not for how the files are numbered. The franchise pass reads its
/// releases with a numbering that knows no episode count, so its packs are
/// first judged here.
fn drop_unplaced_ranges(
    candidates: &mut Vec<SearchResult>,
    anchors: &SeriesAnchors,
    numbering: Numbering,
    diag: &std::sync::Mutex<GateDiagnostics>,
) {
    candidates.retain(|c| {
        let placed = range_is_placed(&c.title, anchors, numbering);
        if !placed {
            tracing::debug!(
                "auto-search: {:?} runs past the last episode of the season",
                c.title
            );
            diag.lock().unwrap().note_past_the_end(&c.title);
        }
        placed
    });
}

/// Every scored candidate for a target, for interactive search. More
/// permissive than auto-search: batches pass and title matching is relaxed.
pub async fn find_all_for_target(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers: &crate::IndexerCache,
) -> Vec<SearchResult> {
    find_all_for_target_with_probes(db, detail, config, target, cfs, indexers, &[]).await
}

/// `find_all_for_target` plus one `"<alias> NN"` query per probe episode
/// (the first two canonical aliases), run through the same gate. The
/// episode-set search needs them: series-level queries see only page 1,
/// which for anything not airing is mostly packs and later seasons.
async fn find_all_for_target_with_probes(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers: &crate::IndexerCache,
    probe_episodes: &[i32],
) -> Vec<SearchResult> {
    // Clone the inner Arc and drop the read lock before any HTTP, so a
    // slow indexer can't hold off a Settings save.
    let indexers_snapshot = indexers.read().await.clone();
    let indexer_slice: &[std::sync::Arc<dyn crate::services::indexers::Indexer>] =
        indexers_snapshot.as_slice();
    let series_ctx = resolve_search_overrides(db, detail, config).await;
    let (aliases, canonical_aliases, variant_aliases) = series_ctx.aliases(detail);
    // Queries name the number releases carry for the target.
    let query_target = query_target(series_ctx.numbering, target);
    let queries = append_custom_tokens(
        build_queries_mixed(
            &canonical_aliases,
            &variant_aliases,
            &query_target,
            !series_ctx.restrict_user.is_empty(),
        ),
        &series_ctx.custom_tokens,
    );
    let preferred_groups = quality::parse_group_list(&config.preferred_groups);
    let preferred_res = preferred_resolution_search_value(config);
    let is_finished = detail.is_finished();
    let finished_mode = quality::FinishedSeriesMode::from_str(&config.finished_series_quality);
    let preferred_source_enum = Source::from_str(&config.preferred_source);
    let preferred_resolution_enum = Resolution::from_str(&config.preferred_resolution);
    // Scoring only looks at Source rank, so drop the BluRay sub-tier.
    let (cutoff_source_enum, _, _) = source::parse_cutoff_source(&config.cutoff_source);
    let cutoff_resolution_enum = Resolution::from_str(&config.cutoff_resolution);

    // One SeaDex lookup per call. `seadex_gates` turns the built-in boost
    // off when a `SeaDexBestSpecification` CF exists (no double counting).
    let (seadex_needs_lookup, seadex_boost_enabled) = seadex_gates(config, cfs);
    let seadex_payload = fetch_seadex_payload(
        db,
        seadex_needs_lookup,
        detail.id,
        display_title(detail),
        &preferred_groups,
        &preferred_res,
        config.prefer_subs,
    )
    .await;
    let seadex_hashes = seadex_payload.hashes;

    let expected_season = infer_season_from_detail(detail);
    let franchise = identify::load_franchise(
        db,
        detail,
        series_ctx.numbering.offset,
        &series_ctx.alternate_titles,
    )
    .await;
    let tracked = std::sync::Arc::new(identify::tracked_entries(db, &franchise).await);
    let whole_entry = whole_entry_for(db, detail, target, &franchise).await;
    let gate = GatePrecompute::build(&aliases)
        .with_series_format(&detail.format)
        .with_franchise(franchise.clone())
        .with_tracked(tracked.clone())
        .with_whole_entry(whole_entry.clone());
    let categories = nyaa_search_categories(config, &detail.format);
    let mut seen = HashSet::new();
    let mut candidates: Vec<SearchResult> = Vec::new();

    // Seed with SeaDex picks: Nyaa's text search can miss them entirely
    // (megapacks titled by season rather than entry).
    for mut result in seadex_payload.candidates {
        unmark_one_episode(&mut result, gate.anchors());
        let dedupe_key = if !result.info_hash.is_empty() {
            result.info_hash.clone()
        } else {
            result.title.to_lowercase()
        };
        if seen.insert(dedupe_key) {
            result.match_provenance = Some(MatchProvenance::seadex(MatchPhase::SeadexSeed));
            candidates.push(result);
        }
    }

    let indexer_categories =
        crate::services::indexers::search_categories(&detail.format, detail.is_adult);
    let ctx = InteractiveQueryCtx {
        phase: MatchPhase::Primary,
        aliases: &aliases,
        indexer_categories: &indexer_categories,
        gate: &gate,
        preferred_groups: &preferred_groups,
        preferred_resolution: &preferred_res,
        target,
        expected_season,
        seadex_hashes: &seadex_hashes,
        restrict_user: &series_ctx.restrict_user,
        prefer_revisions: series_ctx.prefer_revisions,
        prefer_subs: config.prefer_subs,
        numbering: series_ctx.numbering,
        own_reading: None,
        categories: &categories,
        indexers: indexer_slice,
        native_script_to_indexers: native_script_wanted(config, &series_ctx),
        asked: nyaa::Asked::by_person(),
    };

    run_queries_interactive(&queries, ctx, &mut seen, &mut candidates).await;

    if !probe_episodes.is_empty() {
        let probe_aliases: Vec<String> = canonical_aliases.iter().take(2).cloned().collect();
        let mut probe_queries = Vec::new();
        for ep in probe_episodes {
            probe_queries.extend(build_queries_from_aliases(
                &probe_aliases,
                &SearchTarget::Episode(series_ctx.numbering.query_episode(*ep)),
                true,
            ));
        }
        let probe_queries =
            append_custom_tokens(dedupe_strings(probe_queries), &series_ctx.custom_tokens);
        run_queries_interactive(&probe_queries, ctx, &mut seen, &mut candidates).await;
    }

    // Try extended aliases if primary queries found nothing. The names in a
    // relative's spelling are always asked for: no query above can find
    // those releases, whatever it did find. The gate is rebuilt so the
    // episode check reads the extended aliases and the franchise names as
    // the series' names.
    let extended = if candidates.is_empty() {
        collect_extended_aliases(detail)
    } else {
        Vec::new()
    };
    let respelled = respelled_aliases(&franchise, &aliases, detail);
    if !extended.is_empty() || !respelled.is_empty() {
        let ext_queries = append_custom_tokens(
            build_queries_mixed(
                &extended,
                &respelled,
                &query_target,
                !series_ctx.restrict_user.is_empty(),
            ),
            &series_ctx.custom_tokens,
        );
        let all_aliases = [aliases.clone(), extended, respelled].concat();
        let ext_precompute =
            GatePrecompute::build_with_anchors(&all_aliases, &franchise_names(detail))
                .with_series_format(&detail.format)
                .with_franchise(franchise.clone())
                .with_tracked(tracked.clone())
                .with_whole_entry(whole_entry.clone());
        let ext_ctx = InteractiveQueryCtx {
            phase: MatchPhase::Extended,
            aliases: &all_aliases,
            gate: &ext_precompute,
            ..ctx
        };
        run_queries_interactive(&ext_queries, ext_ctx, &mut seen, &mut candidates).await;
    }

    // Skipped under a Nyaa uploader restriction: every request is already
    // scoped to `/user/<name>`, where another group's name finds nothing.
    // The series' own group list is queried beside the preferred groups.
    let query_groups = series_ctx
        .group_filter
        .interactive_query_groups(&preferred_groups);
    if !query_groups.is_empty() && series_ctx.restrict_user.is_empty() {
        let group_queries = append_custom_tokens(
            build_group_queries(detail, &query_target, &query_groups, &series_ctx),
            &series_ctx.custom_tokens,
        );
        run_queries_interactive(
            &group_queries,
            InteractiveQueryCtx {
                phase: MatchPhase::PreferredGroup,
                ..ctx
            },
            &mut seen,
            &mut candidates,
        )
        .await;
    }

    // Franchise pass: franchise-root aliases plus the absolute episode.
    // SubsPlease-style releases ("Jujutsu Kaisen - 56" for JJK S3 E9) use
    // the base title, which the cour's own aliases don't match. `identify`
    // then places the hit by its absolute number.
    let franchise_precompute;
    let franchise_pass;
    if let Some(pass) = series_ctx.franchise_pass(target) {
        franchise_pass = pass;
        franchise_precompute = GatePrecompute::build(&franchise_pass.aliases)
            .with_series_format(&detail.format)
            .with_franchise(franchise.clone())
            .with_tracked(tracked.clone());
        let franchise_ctx = InteractiveQueryCtx {
            phase: MatchPhase::Franchise,
            aliases: &franchise_pass.aliases,
            gate: &franchise_precompute,
            target: &franchise_pass.target,
            numbering: franchise_pass.numbering,
            own_reading: Some(franchise_pass.own_reading),
            ..ctx
        };
        run_queries_interactive(
            &franchise_pass.queries,
            franchise_ctx,
            &mut seen,
            &mut candidates,
        )
        .await;
    }

    // A release that names the show and nothing of what it holds is
    // usually the whole series: mark it a batch, as the batch list does,
    // so it scores below a single and is grabbed through the file picker.
    if matches!(target, SearchTarget::Episode(_)) {
        mark_unnumbered_packs(&mut candidates, gate.anchors());
    }

    // No CF minimum score here (`i32::MIN`): the user sees releases an
    // automatic path would drop, ranked as the auto-picker would rank them.
    let mut scored: Vec<SearchResult> = Vec::with_capacity(candidates.len());
    let score_anchors = scoring_anchors(detail, &aliases, &series_ctx.franchise_aliases);
    for mut c in candidates.drain(..) {
        let classification = source::classify_release(
            db,
            &c.title,
            Some(&c.resolution),
            Some(source::NyaaContext {
                info_hash: &c.info_hash,
                view_url: &c.link,
                is_batch: c.is_batch,
            }),
            Some(source::SeriesContext {
                status: &detail.status,
                season_year: detail.season_year,
                end_year: detail.end_year,
            }),
        )
        .await;
        // The breakdown variants keep `score_breakdown` in step with the
        // displayed score.
        let (base, mut auto_parts) = rescore_for_auto_search_with_breakdown(
            &c,
            &classification,
            config,
            &aliases,
            &score_anchors,
            target,
            expected_season,
            is_finished,
            finished_mode,
            preferred_source_enum,
            preferred_resolution_enum,
            cutoff_source_enum,
            cutoff_resolution_enum,
            series_ctx.numbering,
            false, // batch_search_mode: an episode target
        );
        if let Some((final_score, cf_parts)) = apply_cf_seadex_overlay_with_breakdown(
            base,
            &c,
            &classification,
            cfs,
            &seadex_hashes,
            seadex_boost_enabled,
            i32::MIN,
        ) {
            c.score = final_score;
            c.score_breakdown.append(&mut auto_parts);
            c.score_breakdown.extend(cf_parts);
            scored.push(c);
        }
    }

    scored.sort_by(|a, b| b.score.cmp(&a.score).then(b.seeders.cmp(&a.seeders)));
    // Releases the filter refuses stay listed, below the rest.
    group_filter::sink_refused(&mut scored, &series_ctx.group_filter);
    scored
}

/// A result's batch flag is read off its title with no series in hand.
/// `Digimon Adventure 02 - 25` looks like a pack there, and is one episode
/// of the series whose name ends in that number.
fn unmark_one_episode(result: &mut SearchResult, anchors: &SeriesAnchors) {
    if result.is_batch && release_title::parse(&result.title).is_one_episode_of(anchors) {
        crate::services::scoring::unmark_batch(result);
    }
}

fn mark_unnumbered_packs(candidates: &mut [SearchResult], anchors: &release_title::SeriesAnchors) {
    for c in candidates.iter_mut().filter(|c| !c.is_batch) {
        c.is_batch = release_title::parse(&c.title).is_unnumbered_pack_for(anchors);
    }
}

/// One hit of the episode-set interactive search: the release plus the
/// wanted episodes its title names, in the series' own numbering.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct EpisodeSetHit {
    pub result: SearchResult,
    pub episodes: Vec<i32>,
}

/// How many wanted episodes the episode-set search probes with their own
/// `"<alias> NN"` query. Past this only the series-level sweep runs: a
/// series missing hundreds of episodes is a batch case, and Nyaa tarpits
/// query bursts.
pub const EPISODE_SET_PROBE_CAP: usize = 12;

/// Interactive search for several episodes of one series in one sweep
/// (the Wanted page's "Episodes 3-11" entry): the series-level queries
/// plus up to [`EPISODE_SET_PROBE_CAP`] per-episode probes. The handler
/// caches these results and runs [`select_episode_set`] over them. The
/// per-episode search stays more thorough (extended-alias, preferred-group
/// and franchise passes).
pub async fn search_episode_set(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    episodes: &[i32],
    cfs: &[CompiledCustomFormat],
    indexers: &crate::IndexerCache,
) -> Vec<SearchResult> {
    let wanted: HashSet<i32> = episodes.iter().copied().filter(|e| *e > 0).collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let mut probes: Vec<i32> = wanted.iter().copied().collect();
    probes.sort_unstable();
    probes.truncate(EPISODE_SET_PROBE_CAP);
    let mut results = find_all_for_target_with_probes(
        db,
        detail,
        config,
        &SearchTarget::Single,
        cfs,
        indexers,
        &probes,
    )
    .await;
    nyaa::enrich_results_with_group_map(db, &mut results).await;
    results
}

/// The releases of an episode-set search that name a wanted episode.
/// Batches are left out on purpose: the batch list is its own menu entry.
pub async fn select_episode_set(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    results: Vec<SearchResult>,
    episodes: &[i32],
) -> Vec<EpisodeSetHit> {
    let wanted: HashSet<i32> = episodes.iter().copied().filter(|e| *e > 0).collect();
    if wanted.is_empty() {
        return Vec::new();
    }
    let series_ctx = resolve_search_overrides(db, detail, config).await;
    let (aliases, _, _) = series_ctx.aliases(detail);
    let anchors = scoring_anchors(detail, &aliases, &series_ctx.franchise_aliases);
    let mut hits = select_episode_set_hits(results, &wanted, series_ctx.numbering, &anchors);
    // Within each episode, releases the filter refuses come last (the sort
    // is stable, so score order holds on each side).
    hits.sort_by_key(|h| (h.episodes[0], !series_ctx.group_filter.admits(&h.result)));
    hits
}

/// Drop batches and releases that name no wanted episode (read as the
/// per-episode gate reads them), keep the wanted episodes each covers, and
/// order by first episode then score.
pub(crate) fn select_episode_set_hits(
    results: Vec<SearchResult>,
    wanted: &HashSet<i32>,
    numbering: impl Into<Numbering>,
    anchors: &SeriesAnchors,
) -> Vec<EpisodeSetHit> {
    let numbering = numbering.into();
    let mut hits: Vec<EpisodeSetHit> = results
        .into_iter()
        .filter(|r| !r.is_batch)
        .filter_map(|result| {
            // The series-aware reading: `Chihayafuru 2 - 05v2` is episode
            // 5, a special of a TV series is no wanted episode, and a run
            // longer than one file holds is a pack, not a hit.
            let release = release_title::parse(&result.title);
            let parsed = release.for_series(anchors).episodes;
            if parsed.len() > media::MAX_FILE_SPAN as usize {
                return None;
            }
            // One reading per number where the series has one (a split
            // part's `- 07` is episode 6, never also 7).
            let reading = numbering.for_release(&release, &parsed)?;
            let mut episodes: Vec<i32> = wanted
                .iter()
                .copied()
                .filter(|ep| episode_match(&parsed, *ep, reading))
                .collect();
            if episodes.is_empty() {
                return None;
            }
            episodes.sort_unstable();
            Some(EpisodeSetHit { result, episodes })
        })
        .collect();
    hits.sort_by(|a, b| {
        a.episodes[0]
            .cmp(&b.episodes[0])
            .then_with(|| b.result.score.cmp(&a.result.score))
    });
    hits
}

/// Packs whose file lists the search for one series looks into, best first.
/// A season has a handful of packs worth grabbing, and each list is a
/// request.
const FILE_LISTS_READ: usize = 15;

/// Whether the packs an automatic search ranks are the series' own part of
/// its season (`rss::LaterPart`). One for all of a series' targets, which
/// rank the same packs: nothing is loaded before the first pack is asked
/// about, and each is judged once.
#[derive(Default)]
pub struct LaterPartPacks {
    /// `None` until loaded, then `None` inside for a series that is no
    /// later part.
    later_part: Option<Option<rss::LaterPart>>,
    /// By info hash, or by title where the result has none.
    judged: HashMap<String, Result<(), rss::PackRefusal>>,
}

impl LaterPartPacks {
    /// Why `pack` is not taken: by its name it may be another part, and
    /// its files don't make it the series'. `Err(None)` when enough file
    /// lists were read already. A SeaDex pick is curated for the series and
    /// not asked.
    pub async fn check(
        &mut self,
        db: &SqlitePool,
        detail: &AnimeDetail,
        pack: &SearchResult,
        indexers_cache: &crate::IndexerCache,
    ) -> Result<(), Option<rss::PackRefusal>> {
        let curated = pack
            .match_provenance
            .as_ref()
            .is_some_and(|p| p.kind == MatchKind::SeadexCurated);
        if curated || !pack.is_batch {
            return Ok(());
        }
        if self.later_part.is_none() {
            self.later_part = Some(later_part_for(db, detail).await);
        }
        let Some(Some(later_part)) = &self.later_part else {
            return Ok(());
        };
        if !later_part.is_asked_about(&pack.title) {
            return Ok(());
        }
        let key = if pack.info_hash.is_empty() {
            pack.title.to_lowercase()
        } else {
            pack.info_hash.to_lowercase()
        };
        if let Some(judged) = self.judged.get(&key) {
            return judged.map_err(Some);
        }
        if self.judged.len() == FILE_LISTS_READ {
            return Err(None);
        }
        let indexers = indexers_cache.read().await.clone();
        let indexer_kind = pack
            .indexer_id
            .and_then(|id| indexers.iter().find(|i| i.id() == id))
            .map(|i| i.kind());
        let judged = later_part.check(db, pack, indexer_kind).await;
        self.judged.insert(key, judged);
        judged.map_err(Some)
    }
}

/// The batch releases for a target, best first, each looked into only when
/// it is asked for.
pub struct FoundBatches<'a> {
    db: &'a SqlitePool,
    detail: &'a AnimeDetail,
    indexers_cache: &'a crate::IndexerCache,
    ranked: std::vec::IntoIter<SearchResult>,
    later_part: LaterPartPacks,
    /// What the gate turned away, and the packs passed over so far.
    pub turned_away: GateDiagnostics,
}

impl FoundBatches<'_> {
    /// The next best one. For a later part of a season, an earlier part's
    /// pack is passed over ([`LaterPartPacks`]).
    pub async fn next(&mut self) -> Option<SearchResult> {
        for pack in self.ranked.by_ref() {
            let judged = self
                .later_part
                .check(self.db, self.detail, &pack, self.indexers_cache)
                .await;
            match judged {
                Ok(()) => return Some(pack),
                Err(None) => {}
                Err(Some(refusal)) => {
                    tracing::debug!("auto-search: {:?}: {refusal}", pack.title);
                    self.turned_away.note_earlier_part(&pack.title, refusal);
                }
            }
        }
        None
    }
}

/// The batch releases an automatic grab may take for a target. Non-batches
/// are dropped before selection (picking the best and then filtering
/// returned `None` whenever a weekly single topped the list), and
/// batch-probe queries ("X batch", "X complete") run beside the standard
/// sweep, since page 1 of a plain title query on a popular show is all
/// weekly singles.
pub async fn find_batches_for_target<'a>(
    db: &'a SqlitePool,
    detail: &'a AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &'a crate::IndexerCache,
) -> FoundBatches<'a> {
    let (scored, turned_away) = collect_scored_batches_for_target_with_diag(
        db,
        detail,
        config,
        target,
        cfs,
        indexers_cache,
        BatchList::AutoGrab,
    )
    .await;
    FoundBatches {
        db,
        detail,
        indexers_cache,
        ranked: scored.into_iter(),
        later_part: LaterPartPacks::default(),
        turned_away,
    }
}

/// Who a batch list is for. The automatic batch grab takes only releases
/// whose titles say they are packs and name the series exactly (or a
/// SeaDex pick). The interactive list also takes fuzzy matches and
/// unnumbered packs (`ParsedTitle::is_unnumbered_pack_for`), whose files
/// the user sees in the picker. The interactive list is a person's search
/// and reads Nyaa's HTML page; the automatic grab reads the RSS form and
/// waits out a Nyaa cooldown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchList {
    AutoGrab,
    Interactive,
}

/// Scored batch releases for a target, best first: the standard query
/// sweep plus `quality::batch_probe_queries`, non-batches dropped before
/// scoring.
pub async fn collect_scored_batches_for_target(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
    list: BatchList,
) -> Vec<SearchResult> {
    collect_scored_batches_for_target_with_diag(
        db,
        detail,
        config,
        target,
        cfs,
        indexers_cache,
        list,
    )
    .await
    .0
}

/// `collect_scored_batches_for_target` plus the titles the exact title
/// gate turned away (empty for the interactive list).
pub async fn collect_scored_batches_for_target_with_diag(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
    list: BatchList,
) -> (Vec<SearchResult>, GateDiagnostics) {
    let require_verbatim = list == BatchList::AutoGrab;
    let series_ctx = resolve_search_overrides(db, detail, config).await;
    let (aliases, canonical_aliases, variant_aliases) = series_ctx.aliases(detail);
    let preferred_groups = quality::parse_group_list(&config.preferred_groups);
    let preferred_res = preferred_resolution_search_value(config);
    let is_finished = detail.is_finished();
    let finished_mode = quality::FinishedSeriesMode::from_str(&config.finished_series_quality);
    let preferred_source_enum = Source::from_str(&config.preferred_source);
    let preferred_resolution_enum = Resolution::from_str(&config.preferred_resolution);
    let (cutoff_source_enum, _, _) = source::parse_cutoff_source(&config.cutoff_source);
    let cutoff_resolution_enum = Resolution::from_str(&config.cutoff_resolution);

    let (seadex_needs_lookup, seadex_boost_enabled) = seadex_gates(config, cfs);
    let seadex_payload = fetch_seadex_payload(
        db,
        seadex_needs_lookup,
        detail.id,
        display_title(detail),
        &preferred_groups,
        &preferred_res,
        config.prefer_subs,
    )
    .await;
    let seadex_hashes = seadex_payload.hashes;

    let expected_season = infer_season_from_detail(detail);
    let franchise = identify::load_franchise(
        db,
        detail,
        series_ctx.numbering.offset,
        &series_ctx.alternate_titles,
    )
    .await;
    let tracked = std::sync::Arc::new(identify::tracked_entries(db, &franchise).await);
    let whole_entry = whole_entry_for(db, detail, target, &franchise).await;
    let gate = GatePrecompute::build(&aliases)
        .with_series_format(&detail.format)
        .with_franchise(franchise.clone())
        .with_tracked(tracked.clone())
        .with_whole_entry(whole_entry.clone());
    let mut seen = HashSet::new();
    let mut candidates: Vec<SearchResult> = Vec::new();

    // Seed with SeaDex picks: the text queries can't find batches whose
    // titles don't carry the target's aliases.
    for mut result in seadex_payload.candidates {
        unmark_one_episode(&mut result, gate.anchors());
        let dedupe_key = if !result.info_hash.is_empty() {
            result.info_hash.clone()
        } else {
            result.title.to_lowercase()
        };
        if seen.insert(dedupe_key) {
            result.match_provenance = Some(MatchProvenance::seadex(MatchPhase::SeadexSeed));
            candidates.push(result);
        }
    }

    let categories = nyaa_search_categories(config, &detail.format);
    let indexers_arc = indexers_cache.read().await.clone();
    let indexers: &[std::sync::Arc<dyn crate::services::indexers::Indexer>] = &indexers_arc[..];

    let fuzzy_rejected = std::sync::Mutex::new(GateDiagnostics::default());
    let indexer_categories =
        crate::services::indexers::search_categories(&detail.format, detail.is_adult);
    let ctx = AutoQueryCtx {
        phase: MatchPhase::Primary,
        require_verbatim,
        fuzzy_rejected: &fuzzy_rejected,
        aliases: &aliases,
        own_aliases: &aliases,
        indexer_categories: &indexer_categories,
        gate: &gate,
        preferred_groups: &preferred_groups,
        preferred_resolution: &preferred_res,
        target,
        allow_batch: true,
        expected_season,
        categories: &categories,
        batch_episode_match: false,
        seadex_hashes: &seadex_hashes,
        restrict_user: &series_ctx.restrict_user,
        prefer_revisions: series_ctx.prefer_revisions,
        prefer_subs: config.prefer_subs,
        episode_count: detail.effective_episode_count(),
        numbering: series_ctx.numbering,
        own_reading: None,
        air_dates: &series_ctx.air_dates,
        indexers,
        memo: None,
        native_script_to_indexers: native_script_wanted(config, &series_ctx),
        skip_native_script: config.skip_native_script_queries
            && require_verbatim
            && !series_ctx
                .alternate_titles
                .iter()
                .any(|t| native_script_query(t)),
        asked: match list {
            BatchList::AutoGrab => nyaa::Asked::Automatically,
            BatchList::Interactive => nyaa::Asked::by_person(),
        },
        nyaa_rss: list == BatchList::AutoGrab,
    };

    let queries = append_custom_tokens(
        build_queries_mixed(
            &canonical_aliases,
            &variant_aliases,
            target,
            !series_ctx.restrict_user.is_empty(),
        ),
        &series_ctx.custom_tokens,
    );
    run_queries(&queries, ctx, &mut seen, &mut candidates).await;

    // "batch" / "complete" probes reach listings a plain title query
    // pushes off page 1.
    let batch_queries = append_custom_tokens(
        quality::batch_probe_queries(&aliases),
        &series_ctx.custom_tokens,
    );
    run_queries(
        &batch_queries,
        AutoQueryCtx {
            phase: MatchPhase::BatchProbe,
            ..ctx
        },
        &mut seen,
        &mut candidates,
    )
    .await;

    // The names in a relative's spelling, asked for whatever was found: a
    // part of the season in the series' own spelling (`Aoashi (12-17)`) is no
    // reason to miss the whole of it in the other. Their variants name the
    // season, so a pack is on the first page without a probe.
    let mut names = aliases.clone();
    let mut names_gate = None;
    let respelled = respelled_names(&franchise, &canonical_aliases);
    if !respelled.is_empty() {
        let variants = sequel_variants_of(detail, &respelled);
        let probes = quality::batch_probe_queries(&respelled);
        let respelled = [respelled, variants].concat();
        let queries = append_custom_tokens(
            [build_queries_from_aliases(&respelled, target, true), probes].concat(),
            &series_ctx.custom_tokens,
        );
        names.extend(respelled);
        let gate = names_gate.insert(
            GatePrecompute::build(&names)
                .with_series_format(&detail.format)
                .with_franchise(franchise.clone())
                .with_tracked(tracked.clone())
                .with_whole_entry(whole_entry.clone()),
        );
        run_queries(
            &queries,
            AutoQueryCtx {
                phase: MatchPhase::Extended,
                aliases: &names,
                gate,
                ..ctx
            },
            &mut seen,
            &mut candidates,
        )
        .await;
    }
    let anchors = names_gate.as_ref().unwrap_or(&gate).anchors();

    // Preferred-group queries, only when no such group has a usable hit yet. A
    // series' own group list replaces the preferred list on the automatic
    // grab and joins it on the interactive list.
    let query_groups: Vec<String> = match list {
        BatchList::AutoGrab => series_ctx
            .group_filter
            .query_groups(&preferred_groups)
            .to_vec(),
        BatchList::Interactive => series_ctx
            .group_filter
            .interactive_query_groups(&preferred_groups),
    };
    let has_preferred_hit = !query_groups.is_empty()
        && candidates.iter().any(|c| {
            (list == BatchList::Interactive || series_ctx.group_filter.admits(c))
                && query_groups
                    .iter()
                    .any(|g| g.eq_ignore_ascii_case(&c.group))
        });
    // Redundant under a `/user/<name>` scope (see `find_all_for_target`).
    if !has_preferred_hit && !query_groups.is_empty() && series_ctx.restrict_user.is_empty() {
        let group_queries = append_custom_tokens(
            build_group_queries(detail, target, &query_groups, &series_ctx),
            &series_ctx.custom_tokens,
        );
        run_queries(
            &group_queries,
            AutoQueryCtx {
                phase: MatchPhase::PreferredGroup,
                ..ctx
            },
            &mut seen,
            &mut candidates,
        )
        .await;
    }

    // Drop non-batches before classifying. SeaDex picks are exempt: batch
    // detection misses shapes common there (Roman-numeral seasons, "Mob
    // Psycho 100 III").
    //
    // The interactive list also offers a release that names the series
    // exactly and nothing of what it holds (`[UTW] Angel Beats! [BD]`) as a
    // batch whose grab opens the file picker. Not a sequel named by its
    // subtitle, nor a remake whose year the title gives (`Fruits Basket
    // (2019)` for the 2001 series). A SeaDex pick of that shape is marked
    // the same way.
    if list == BatchList::Interactive {
        let start = detail.season_year;
        let end = detail.end_year.or(start);
        for c in candidates.iter_mut() {
            if c.is_batch {
                continue;
            }
            let kind = c.match_provenance.as_ref().map(|p| p.kind);
            let named =
                kind == Some(MatchKind::Verbatim) && !names_more_than_the_series(&c.title, &names);
            if !named && kind != Some(MatchKind::SeadexCurated) {
                continue;
            }
            let parsed = release_title::parse(&c.title);
            let year_fits = match (parsed.year, start, end) {
                (Some(y), Some(s), Some(e)) => (s - 1..=e + 1).contains(&y),
                _ => true,
            };
            if year_fits && parsed.is_unnumbered_pack_for(anchors) {
                c.is_batch = true;
            }
        }
    }
    candidates.retain(|c| c.is_batch || is_seadex_match(&c.info_hash, &seadex_hashes));
    // The batch auto-grab takes only a pack the filter admits; the
    // interactive list keeps the rest, sunk below. A `Single` target asks
    // the gate for no episode, so the pack's range is judged here.
    if list == BatchList::AutoGrab {
        drop_refused(&mut candidates, &series_ctx.group_filter, &fuzzy_rejected);
        drop_too_small(&mut candidates, detail.duration, &fuzzy_rejected);
        drop_unplaced_ranges(
            &mut candidates,
            anchors,
            series_ctx.numbering,
            &fuzzy_rejected,
        );
    }
    let past_group_filter = candidates.len();

    let mut scored: Vec<SearchResult> = Vec::with_capacity(candidates.len());
    let score_anchors = scoring_anchors(detail, &aliases, &series_ctx.franchise_aliases);
    for mut c in candidates.drain(..) {
        let classification = source::classify_release(
            db,
            &c.title,
            Some(&c.resolution),
            Some(source::NyaaContext {
                info_hash: &c.info_hash,
                view_url: &c.link,
                is_batch: c.is_batch,
            }),
            Some(source::SeriesContext {
                status: &detail.status,
                season_year: detail.season_year,
                end_year: detail.end_year,
            }),
        )
        .await;

        if is_finished
            && finished_mode == quality::FinishedSeriesMode::BdOnly
            && !source::passes_bd_only_filter(&classification)
        {
            continue;
        }

        // The interactive list needs the breakdown; building it on the
        // auto path too is cheap next to classification.
        let (base, mut auto_parts) = rescore_for_auto_search_with_breakdown(
            &c,
            &classification,
            config,
            &aliases,
            &score_anchors,
            target,
            expected_season,
            is_finished,
            finished_mode,
            preferred_source_enum,
            preferred_resolution_enum,
            cutoff_source_enum,
            cutoff_resolution_enum,
            series_ctx.numbering,
            true, // batch_search_mode: every candidate is a batch
        );
        if let Some((final_score, cf_parts)) = apply_cf_seadex_overlay_with_breakdown(
            base,
            &c,
            &classification,
            cfs,
            &seadex_hashes,
            seadex_boost_enabled,
            config.custom_format_minimum_score,
        ) {
            c.score = final_score;
            c.score_breakdown.append(&mut auto_parts);
            c.score_breakdown.extend(cf_parts);
            scored.push(c);
        }
    }

    scored.sort_by(|a, b| b.score.cmp(&a.score).then(b.seeders.cmp(&a.seeders)));
    if list == BatchList::Interactive {
        group_filter::sink_refused(&mut scored, &series_ctx.group_filter);
    }
    // Never hand back a blocklisted release, by hash (any series) or exact
    // title (this series). The interactive picker deliberately skips this
    // so its "unblock and continue" flow keeps working.
    let blocklist = crate::models::grabbed_torrents::blocklist_snapshot(db, detail.id).await;
    if !blocklist.is_empty() {
        let before = scored.len();
        scored.retain(|c| !blocklist.rejects(&c.info_hash, &c.title, c.usenet.as_ref()));
        if scored.len() != before {
            tracing::debug!(
                "blocklist: dropped {} candidate(s) for anilist_id={}",
                before - scored.len(),
                detail.id
            );
        }
    }
    let mut diag = fuzzy_rejected.into_inner().unwrap_or_default();
    diag.dropped_after_group_filter = past_group_filter - scored.len();
    (scored, diag)
}

/// The full auto-search sweep (primary, extended aliases, preferred
/// groups, BD probe, franchise), each candidate classified once, filtered
/// by BD only and the release filter, rescored and sorted best first. The
/// whole list, since a caller may have to pass over the best one
/// (`upgrade::judge_release_coverage`), plus what the title gate turned
/// away, so the caller can tell the user what it saw.
///
/// `memo`: the series' [`SearchMemo`] when the caller searches several
/// targets of one series. `asked`: whether a person waits on the search,
/// which sends it to Nyaa during a cooldown that was running when it began.
#[allow(clippy::too_many_arguments)]
pub async fn find_ranked_for_target(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    allow_batch: bool,
    batch_episode_match: bool,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
    memo: Option<&SearchMemo>,
    asked: nyaa::Asked,
) -> (Vec<SearchResult>, GateDiagnostics) {
    let require_verbatim = true;
    let series_ctx = resolve_search_overrides(db, detail, config).await;
    let (aliases, canonical_aliases, variant_aliases) = series_ctx.aliases(detail);
    // Queries name the number releases carry for the target.
    let query_target = query_target(series_ctx.numbering, target);
    let queries = append_custom_tokens(
        build_queries_mixed(
            &canonical_aliases,
            &variant_aliases,
            &query_target,
            !series_ctx.restrict_user.is_empty(),
        ),
        &series_ctx.custom_tokens,
    );
    let preferred_groups = quality::parse_group_list(&config.preferred_groups);
    let preferred_res = preferred_resolution_search_value(config);
    let is_finished = detail.is_finished();
    let finished_mode = quality::FinishedSeriesMode::from_str(&config.finished_series_quality);
    let preferred_source_enum = Source::from_str(&config.preferred_source);
    let preferred_resolution_enum = Resolution::from_str(&config.preferred_resolution);
    // Scoring only looks at Source rank, so drop the BluRay sub-tier.
    let (cutoff_source_enum, _, _) = source::parse_cutoff_source(&config.cutoff_source);
    let cutoff_resolution_enum = Resolution::from_str(&config.cutoff_resolution);

    let (seadex_needs_lookup, seadex_boost_enabled) = seadex_gates(config, cfs);
    let seadex_payload = fetch_seadex_payload(
        db,
        seadex_needs_lookup,
        detail.id,
        display_title(detail),
        &preferred_groups,
        &preferred_res,
        config.prefer_subs,
    )
    .await;
    let seadex_hashes = seadex_payload.hashes;

    let expected_season = infer_season_from_detail(detail);
    let franchise = identify::load_franchise(
        db,
        detail,
        series_ctx.numbering.offset,
        &series_ctx.alternate_titles,
    )
    .await;
    let tracked = std::sync::Arc::new(identify::tracked_entries(db, &franchise).await);
    let whole_entry = whole_entry_for(db, detail, target, &franchise).await;
    let gate = GatePrecompute::build(&aliases)
        .with_series_format(&detail.format)
        .with_franchise(franchise.clone())
        .with_tracked(tracked.clone())
        .with_whole_entry(whole_entry.clone());
    let mut seen = HashSet::new();
    let mut candidates: Vec<SearchResult> = Vec::new();

    // Seed with SeaDex picks, which text queries may never find
    // (`[smol] Monogatari (Season 9)` for Kizumonogatari Part 2). SeaDex
    // overrides the title gate, not `allow_batch = false`.
    for mut result in seadex_payload.candidates {
        unmark_one_episode(&mut result, gate.anchors());
        if !allow_batch && result.is_batch {
            continue;
        }
        // Curated for the series, not for this episode.
        if seadex_pick_is_another_episode(
            &result.title,
            gate.anchors(),
            target,
            series_ctx.numbering,
            detail.effective_episode_count(),
        ) {
            continue;
        }
        let dedupe_key = if !result.info_hash.is_empty() {
            result.info_hash.clone()
        } else {
            result.title.to_lowercase()
        };
        if seen.insert(dedupe_key) {
            result.match_provenance = Some(MatchProvenance::seadex(MatchPhase::SeadexSeed));
            candidates.push(result);
        }
    }

    let categories = nyaa_search_categories(config, &detail.format);
    let indexers_arc = indexers_cache.read().await.clone();
    let indexers: &[std::sync::Arc<dyn crate::services::indexers::Indexer>] = &indexers_arc[..];

    let fuzzy_rejected = std::sync::Mutex::new(GateDiagnostics::default());
    let indexer_categories =
        crate::services::indexers::search_categories(&detail.format, detail.is_adult);
    let ctx = AutoQueryCtx {
        phase: MatchPhase::Primary,
        require_verbatim,
        fuzzy_rejected: &fuzzy_rejected,
        aliases: &aliases,
        own_aliases: &aliases,
        indexer_categories: &indexer_categories,
        gate: &gate,
        preferred_groups: &preferred_groups,
        preferred_resolution: &preferred_res,
        target,
        allow_batch,
        expected_season,
        categories: &categories,
        batch_episode_match,
        seadex_hashes: &seadex_hashes,
        restrict_user: &series_ctx.restrict_user,
        prefer_revisions: series_ctx.prefer_revisions,
        prefer_subs: config.prefer_subs,
        episode_count: detail.effective_episode_count(),
        numbering: series_ctx.numbering,
        own_reading: None,
        air_dates: &series_ctx.air_dates,
        indexers,
        memo,
        native_script_to_indexers: native_script_wanted(config, &series_ctx),
        skip_native_script: config.skip_native_script_queries
            && require_verbatim
            && !series_ctx
                .alternate_titles
                .iter()
                .any(|t| native_script_query(t)),
        asked,
        nyaa_rss: true,
    };

    // Phase 1: primary aliases and episode variants.
    run_queries(&queries, ctx, &mut seen, &mut candidates).await;

    // The fallback phases below run when nothing usable was found, and a
    // release that will be dropped after them is not usable.
    let filter = &series_ctx.group_filter;
    let score_anchors = scoring_anchors(detail, &aliases, &series_ctx.franchise_aliases);
    let admitted = |c: &SearchResult| {
        filter.admits(c) && range_is_placed(&c.title, &score_anchors, series_ctx.numbering)
    };

    // Phase 1.5: extended aliases (synonyms, sub-phrases), with the gate
    // rebuilt so the episode check reads them as the series' names.
    if !candidates.iter().any(admitted) {
        let extended = match target {
            SearchTarget::Single => collect_extended_aliases_for_single(detail),
            SearchTarget::Episode(_) => collect_extended_aliases_for_episode(detail),
        };
        let respelled = respelled_aliases(&franchise, &aliases, detail);
        if !extended.is_empty() || !respelled.is_empty() {
            let ext_queries = append_custom_tokens(
                build_queries_mixed(
                    &extended,
                    &respelled,
                    &query_target,
                    !series_ctx.restrict_user.is_empty(),
                ),
                &series_ctx.custom_tokens,
            );
            let all_aliases = [aliases.clone(), extended, respelled].concat();
            let ext_precompute =
                GatePrecompute::build_with_anchors(&all_aliases, &names_before_a_number(detail))
                    .with_series_format(&detail.format)
                    .with_franchise(franchise.clone())
                    .with_tracked(tracked.clone())
                    .with_whole_entry(whole_entry.clone());
            let ext_ctx = AutoQueryCtx {
                phase: MatchPhase::Extended,
                aliases: &all_aliases,
                gate: &ext_precompute,
                ..ctx
            };
            run_queries(&ext_queries, ext_ctx, &mut seen, &mut candidates).await;
        }
    }

    // Phase 2: group-prefixed queries when no preferred group has a usable hit.
    // A series' own group list replaces the preferred list here.
    let query_groups = series_ctx.group_filter.query_groups(&preferred_groups);
    let has_preferred_hit = !query_groups.is_empty()
        && candidates.iter().any(|c| {
            admitted(c)
                && query_groups
                    .iter()
                    .any(|g| g.eq_ignore_ascii_case(&c.group))
        });

    // Redundant under a `/user/<name>` scope (see `find_all_for_target`).
    if !has_preferred_hit && !query_groups.is_empty() && series_ctx.restrict_user.is_empty() {
        let group_queries = append_custom_tokens(
            build_group_queries(detail, &query_target, query_groups, &series_ctx),
            &series_ctx.custom_tokens,
        );
        run_queries(
            &group_queries,
            AutoQueryCtx {
                phase: MatchPhase::PreferredGroup,
                ..ctx
            },
            &mut seen,
            &mut candidates,
        )
        .await;
    }

    // Phase 3: BD probe for a finished series that prefers BD. The "any BD
    // candidate" check reads names only, before classification.
    if is_finished && finished_mode != quality::FinishedSeriesMode::SameAsAiring {
        let has_bd_candidate = candidates
            .iter()
            .any(|c| admitted(c) && source::looks_like_bluray_filename(&c.title));

        if !has_bd_candidate {
            let bd_queries = append_custom_tokens(
                quality::bd_probe_queries(&aliases),
                &series_ctx.custom_tokens,
            );
            // The probe names no episode, so every target of the series
            // sends the same queries: the caller's memo answers them after
            // the first.
            run_queries(
                &bd_queries,
                AutoQueryCtx {
                    phase: MatchPhase::BdProbe,
                    ..ctx
                },
                &mut seen,
                &mut candidates,
            )
            .await;
        }
    }

    // Franchise pass: see `find_all_for_target`.
    let franchise_precompute;
    let franchise_pass;
    if let Some(pass) = series_ctx.franchise_pass(target) {
        franchise_pass = pass;
        franchise_precompute = GatePrecompute::build(&franchise_pass.aliases)
            .with_series_format(&detail.format)
            .with_franchise(franchise.clone())
            .with_tracked(tracked.clone());
        let franchise_ctx = AutoQueryCtx {
            phase: MatchPhase::Franchise,
            aliases: &franchise_pass.aliases,
            gate: &franchise_precompute,
            target: &franchise_pass.target,
            numbering: franchise_pass.numbering,
            own_reading: Some(franchise_pass.own_reading),
            ..ctx
        };
        run_queries(
            &franchise_pass.queries,
            franchise_ctx,
            &mut seen,
            &mut candidates,
        )
        .await;
    }

    // Automatic paths take only what the filter admits. A SeaDex pick gets
    // no pass: the filter is the user's explicit choice.
    drop_refused(&mut candidates, &series_ctx.group_filter, &fuzzy_rejected);
    drop_too_small(&mut candidates, detail.duration, &fuzzy_rejected);
    drop_unplaced_ranges(
        &mut candidates,
        &score_anchors,
        series_ctx.numbering,
        &fuzzy_rejected,
    );
    let past_group_filter = candidates.len();

    let mut scored: Vec<SearchResult> = Vec::with_capacity(candidates.len());
    for mut c in candidates.drain(..) {
        let classification = source::classify_release(
            db,
            &c.title,
            Some(&c.resolution),
            Some(source::NyaaContext {
                info_hash: &c.info_hash,
                view_url: &c.link,
                is_batch: c.is_batch,
            }),
            Some(source::SeriesContext {
                status: &detail.status,
                season_year: detail.season_year,
                end_year: detail.end_year,
            }),
        )
        .await;

        // BD only: unknown sources pass.
        if is_finished
            && finished_mode == quality::FinishedSeriesMode::BdOnly
            && !source::passes_bd_only_filter(&classification)
        {
            continue;
        }

        let base = rescore_for_auto_search(
            &c,
            &classification,
            config,
            &aliases,
            &score_anchors,
            target,
            expected_season,
            is_finished,
            finished_mode,
            preferred_source_enum,
            preferred_resolution_enum,
            cutoff_source_enum,
            cutoff_resolution_enum,
            series_ctx.numbering,
        );
        if let Some(final_score) = apply_cf_seadex_overlay(
            base,
            &c,
            &classification,
            cfs,
            &seadex_hashes,
            seadex_boost_enabled,
            config.custom_format_minimum_score,
        ) {
            c.score = final_score;
            scored.push(c);
        }
    }

    scored.sort_by(|a, b| b.score.cmp(&a.score).then(b.seeders.cmp(&a.seeders)));
    // Never hand back a blocklisted release, by hash (any series) or exact
    // title (this series). The interactive picker deliberately skips this
    // so its "unblock and continue" flow keeps working.
    let blocklist = crate::models::grabbed_torrents::blocklist_snapshot(db, detail.id).await;
    if !blocklist.is_empty() {
        let before = scored.len();
        scored.retain(|c| !blocklist.rejects(&c.info_hash, &c.title, c.usenet.as_ref()));
        if scored.len() != before {
            tracing::debug!(
                "blocklist: dropped {} candidate(s) for anilist_id={}",
                before - scored.len(),
                detail.id
            );
        }
    }
    let mut diag = fuzzy_rejected.into_inner().unwrap_or_default();
    diag.dropped_after_group_filter = past_group_filter - scored.len();
    (scored, diag)
}

impl AutoQueryCtx<'_> {
    /// The gate's decision for one release: accepted with its provenance,
    /// or turned away (`None`). A release turned away for a reason the
    /// report names is noted once; the same release comes back from
    /// every query and category of a sweep.
    fn gate(&self, result: &SearchResult) -> Option<MatchProvenance> {
        if is_another_of_its_season(&result.title, self.gate.anchors(), self.own_reading) {
            return None;
        }
        // A pick that plainly holds other episodes than the target is
        // read by the ordinary gate below, which turns it away.
        if is_seadex_match(&result.info_hash, self.seadex_hashes)
            && !seadex_pick_is_another_episode(
                &result.title,
                self.gate.anchors(),
                self.target,
                self.numbering,
                self.episode_count,
            )
        {
            tracing::debug!(
                "seadex: bypassing heuristic filters for SeaDex-best release title={:?} hash={}",
                result.title,
                result.info_hash
            );
            return Some(MatchProvenance::seadex(self.phase));
        }
        let outcome = classify_match_detailed(
            &result.title,
            self.aliases,
            self.gate,
            self.target,
            self.expected_season,
            self.batch_episode_match && result.is_batch,
            self.numbering,
        );
        let (alias_match, identity) = match outcome {
            MatchOutcome::NoMatch => return None,
            MatchOutcome::NamesMore(alias) => {
                tracing::debug!(
                    "auto-search: {:?} says more than {alias:?}, so it is taken for another show's",
                    result.title
                );
                return None;
            }
            MatchOutcome::Rival(alias_match, rival) => {
                // An automatic path never takes another entry's release.
                // The interactive batch list keeps one the person may
                // still want, unless its names say outright that it is
                // the other entry's.
                if self.require_verbatim || rival.tier == identify::Tier::NamesMore {
                    tracing::debug!(
                        "identify: {:?} looks like {} ({}: {})",
                        result.title,
                        rival.title,
                        rival.tier.as_str(),
                        rival.reason
                    );
                    if self.require_verbatim {
                        self.fuzzy_rejected
                            .lock()
                            .unwrap()
                            .note_looked_like(&result.title, &rival.title);
                    }
                    return None;
                }
                let note = IdentityNote::from_verdict(&identify::Verdict::Rival(rival));
                (alias_match, Some(note))
            }
            MatchOutcome::Matched(alias_match, identity) => {
                if self.require_verbatim
                    && let Some(note) = &identity
                    && note.verdict == IdentityVerdict::Ambiguous
                    && let Some(entry) = note.entry
                {
                    // A tie with another library series: neither series
                    // takes it automatically (Sonarr's rule). Of a pack for
                    // the next part as well, the files are asked first
                    // (`LaterPartPacks`).
                    if self.gate.is_tracked(entry)
                        && !(result.is_batch && self.gate.is_the_next_part(entry))
                    {
                        tracing::debug!(
                            "identify: {:?} fits {} as well, also in the library",
                            result.title,
                            note.entry_title
                        );
                        self.fuzzy_rejected
                            .lock()
                            .unwrap()
                            .note_shared(&result.title, &note.entry_title);
                        return None;
                    }
                    // A tie between two names that are both only the start
                    // of the title's: it is a third entry's.
                    if self.gate.names_past_a_tie(&result.title, entry) {
                        tracing::debug!(
                            "identify: {:?} fits {} as well, and says more than either name",
                            result.title,
                            note.entry_title
                        );
                        self.fuzzy_rejected
                            .lock()
                            .unwrap()
                            .note_inexact(&result.title);
                        return None;
                    }
                }
                (alias_match, identity)
            }
        };
        // Matched by a looser name than the series' own titles, a release
        // whose name goes on without the series' words is another show's,
        // and so is one that says the show's half of a film's title.
        let names_something_else = || {
            !self.own_aliases.contains(&alias_match.alias)
                && (aliases::tail_names_something_else(
                    &result.title,
                    &[self.own_aliases, self.aliases].concat(),
                ) || self.gate.says_only_the_end(
                    &result.title,
                    &alias_match.alias,
                    self.aliases,
                    self.target,
                ))
        };
        if self.require_verbatim
            && (alias_match.kind == MatchKind::Fuzzy
                || alias_match.kind == MatchKind::Verbatim
                    && (aliases::names_more_than_the_series(&result.title, self.aliases)
                        || names_something_else()))
        {
            tracing::debug!(
                "auto-search: {:?} does not name the series exactly ({} match on {:?})",
                result.title,
                alias_match.kind.as_str(),
                alias_match.alias
            );
            self.fuzzy_rejected
                .lock()
                .unwrap()
                .note_inexact(&result.title);
            return None;
        }
        // A film or one-episode entry, and a season or a run of episodes,
        // a later film, or a title that names no episode: a series of the
        // same name can claim it as well, or it is the series with its OVA.
        // Or a title that counts past the entry, or an OVA of several
        // episodes and a season of its show. An automatic path leaves it; the
        // interactive batch list keeps it, as the tie it is.
        let mut identity = identity;
        if let Some(refusal) = self.gate.whole_entry_refusal(&result.title, self.target) {
            if self.require_verbatim {
                let reason = refusal.reason();
                tracing::debug!(
                    "auto-search: {:?} is not known to be the entry's one release ({reason})",
                    result.title
                );
                let mut report = self.fuzzy_rejected.lock().unwrap();
                if matches!(refusal, rss::WholeEntryRefusal::PastTheEntry(_)) {
                    report.note_past_the_entry(&result.title, reason);
                } else {
                    report.note_unnumbered(&result.title, reason);
                }
                return None;
            }
            note_claim(&mut identity, refusal);
        }
        // A later episode's number, by a name the show has too: an alternate
        // title or a piece of a title.
        if self.require_verbatim
            && alias_match.kind == MatchKind::Verbatim
            && let Some(number) =
                self.gate
                    .names_a_later_episode(&result.title, &alias_match.alias, self.target)
        {
            self.fuzzy_rejected.lock().unwrap().note_past_the_entry(
                &result.title,
                rss::WholeEntryRefusal::PastTheEntry(number).reason(),
            );
            return None;
        }
        if self.require_verbatim
            && release_title::parse(&result.title).is_the_films_of(self.gate.anchors())
        {
            tracing::debug!("auto-search: {:?} holds only films", result.title);
            self.fuzzy_rejected
                .lock()
                .unwrap()
                .note_looked_like(&result.title, "the show's films");
            return None;
        }
        if self.require_verbatim
            && let Some(why) = self.other_seasons(&result.title)
        {
            tracing::debug!("auto-search: {:?} {why}", result.title);
            self.fuzzy_rejected
                .lock()
                .unwrap()
                .note_other_season(&result.title, why);
            return None;
        }
        // Exactly the name of another season that only its marks tell from
        // this one's.
        if self.require_verbatim
            && let Some(other) = self.gate.named_by_marks_alone(&result.title)
        {
            tracing::debug!(
                "identify: {:?} is {other}'s name exactly, marks and all",
                result.title
            );
            self.fuzzy_rejected
                .lock()
                .unwrap()
                .note_looked_like(&result.title, &other);
            return None;
        }
        // Posted since a remake of the same name began, and the title
        // doesn't say which of the two it is.
        if self.require_verbatim
            && let Some(later) = self
                .gate
                .later_namesake(&result.title, result.upload_year())
        {
            tracing::debug!(
                "identify: {:?} (posted {:?}) may be {}",
                result.title,
                result.upload_date,
                later.title
            );
            self.fuzzy_rejected
                .lock()
                .unwrap()
                .note_later_show(&result.title, &later.title);
            return None;
        }
        // Posted long before the episode it is numbered as had aired: its
        // group counts on from an earlier season.
        if self.require_verbatim && self.posted_too_early(result) {
            tracing::debug!(
                "auto-search: {:?} (posted {:?}) is out too early for {:?}",
                result.title,
                result.upload_date,
                self.target
            );
            self.fuzzy_rejected
                .lock()
                .unwrap()
                .note_too_early(&result.title, result.upload_date_short());
            return None;
        }
        let mut provenance = alias_match.into_provenance(self.phase);
        provenance.identity = identity;
        Some(provenance)
    }

    /// What makes a release that names the series another season's, or
    /// earlier ones' too, if anything.
    fn other_seasons(&self, title: &str) -> Option<&'static str> {
        let franchise = self.gate.franchise()?;
        let release = release_title::parse(title);
        // An episode search has compared the seasons by now. A season only
        // its TVDB tag names is the series' own.
        if matches!(self.target, SearchTarget::Single)
            && !self
                .numbering
                .season_allowed(&release, self.expected_season, self.gate.anchors())
            && identify::names_another_season(franchise, &release)
        {
            return Some("names another season");
        }
        // The import would read the earlier season's files as this one's,
        // find two for one episode and refuse the pack. The franchise pass
        // searches by another numbering than the series'.
        let own = self.own_reading.map_or(self.numbering, |(own, _)| own);
        let numbers = release.for_series(self.gate.anchors()).episodes;
        (own.pack_spans_entries(&release, &numbers)
            && !identify::holds_the_target_and_the_next(franchise, &release, &numbers)
            || identify::holds_an_earlier_season(franchise, &release))
        .then_some("holds earlier seasons too")
    }

    /// [`Numbering::posted_too_early`] for the episode searched for.
    fn posted_too_early(&self, result: &SearchResult) -> bool {
        let SearchTarget::Episode(episode) = self.target else {
            return false;
        };
        let Some(posted) = crate::services::datetime::parse_date(result.upload_date_short()) else {
            return false;
        };
        let release = release_title::parse(&result.title);
        let numbers = release.for_series(self.gate.anchors()).episodes;
        self.numbering
            .posted_too_early(&release, &numbers, *episode, posted, self.air_dates)
    }
}

/// Mark a release the one-episode rule refuses
/// (`GatePrecompute::whole_entry_refusal`) on a list a person picks from:
/// a tie with the entry that can claim it as well, unless `identify`
/// already named a rival for it.
fn note_claim(identity: &mut Option<IdentityNote>, refusal: rss::WholeEntryRefusal) {
    let rss::WholeEntryRefusal::Claimed(tie) = refusal else {
        return;
    };
    if identity
        .as_ref()
        .is_some_and(|note| note.verdict == IdentityVerdict::Rival)
    {
        return;
    }
    *identity = Some(IdentityNote::from_verdict(&identify::Verdict::Ambiguous {
        entry: tie.entry,
        title: tie.title,
    }));
}

/// What stays constant across one pass of `run_queries`. `Copy`, so a
/// later pass can override a few fields with `..ctx`.
#[derive(Clone, Copy)]
struct AutoQueryCtx<'a> {
    /// Which query pass this context runs; stamped on every candidate.
    phase: MatchPhase,
    /// Automatic paths take only verbatim (or SeaDex-curated) matches;
    /// a fuzzy hit is dropped and its title kept for the report. The
    /// interactive batch list passes `false` and keeps fuzzy matches
    /// for the person choosing.
    require_verbatim: bool,
    fuzzy_rejected: &'a std::sync::Mutex<GateDiagnostics>,
    aliases: &'a [String],
    /// The series' own titles (its alternate titles and season variants
    /// included) in every pass. The fallback passes match by looser names
    /// too (`aliases`).
    own_aliases: &'a [String],
    /// Torznab / newznab categories to ask indexers for (see
    /// `indexers::search_categories`).
    indexer_categories: &'a [i32],
    /// The series' names for the episode check and its franchise for
    /// `identify`, built once per pass (see `GatePrecompute`).
    gate: &'a GatePrecompute,
    preferred_groups: &'a [String],
    preferred_resolution: &'a str,
    target: &'a SearchTarget,
    allow_batch: bool,
    expected_season: i32,
    categories: &'a [String],
    batch_episode_match: bool,
    /// Lowercase info hashes SeaDex picks for this AniList id. A match
    /// skips the title and season checks, which would reject
    /// `Monogatari (Season 9)` for Kizumonogatari Part 2 (the episode
    /// check still applies: `seadex_pick_is_another_episode`).
    seadex_hashes: &'a HashSet<String>,
    /// Nyaa uploader to restrict searches to (`SearchOptions.user`), from
    /// the series override or the global default. Empty: no restriction.
    restrict_user: &'a str,
    /// Score a `v2` / PROPER / REPACK above the plain release; off
    /// under the `do_not_prefer` proper policy. Goes straight into
    /// `SearchOptions.prefer_revisions`.
    prefer_revisions: bool,
    /// `config.prefer_subs`, for the base score.
    prefer_subs: bool,
    /// The series' own episode count (0 when unknown), for
    /// [`seadex_pick_is_another_episode`].
    episode_count: i32,
    /// How the target's release numbers read (`SeriesSearchCtx::numbering`).
    /// Relative for the franchise pass, whose target already carries the
    /// absolute number.
    numbering: Numbering,
    /// On the franchise pass, the series' own numbering and the episode
    /// searched for ([`is_another_of_its_season`]).
    own_reading: Option<(Numbering, i32)>,
    /// See [`SeriesSearchCtx::air_dates`].
    air_dates: &'a AirDates,
    /// Torznab / newznab indexers to fan out to beside Nyaa, snapshot once
    /// per collector. Empty: Nyaa only.
    indexers: &'a [std::sync::Arc<dyn crate::services::indexers::Indexer>],
    /// The series' [`SearchMemo`], when the caller searches several of its
    /// episodes.
    memo: Option<&'a SearchMemo>,
    /// See [`native_script_wanted`].
    native_script_to_indexers: bool,
    /// Send no `native_script_query` to Nyaa's English-translated
    /// category. True on the automatic paths when
    /// `config.skip_native_script_queries` is on, unless an alternate
    /// title is in such a script (the user asked for that name); false
    /// for the interactive batch list, which sends every query.
    skip_native_script: bool,
    /// Whether a person waits on the Nyaa searches; theirs go out during a
    /// cooldown that was running when they began.
    asked: nyaa::Asked,
    /// Read Nyaa's RSS form of page 1 (about half the bytes) instead of
    /// the HTML page. False for the interactive batch list, which wants
    /// the newest listing (Nyaa's edge may serve RSS up to 5 minutes old).
    nyaa_rss: bool,
}

/// `AutoQueryCtx` for `run_queries_interactive`.
#[derive(Clone, Copy)]
struct InteractiveQueryCtx<'a> {
    /// Which query pass this context runs; stamped on every candidate.
    phase: MatchPhase,
    aliases: &'a [String],
    /// Torznab / newznab categories to ask indexers for (see
    /// `indexers::search_categories`).
    indexer_categories: &'a [i32],
    gate: &'a GatePrecompute,
    preferred_groups: &'a [String],
    preferred_resolution: &'a str,
    target: &'a SearchTarget,
    expected_season: i32,
    /// See `AutoQueryCtx::indexers`.
    indexers: &'a [std::sync::Arc<dyn crate::services::indexers::Indexer>],
    /// See [`native_script_wanted`].
    native_script_to_indexers: bool,
    /// Nyaa categories from `quality::nyaa_categories_for_format`. Never
    /// hardcode `1_0`: it lets raws in with "Allow non-English" off.
    categories: &'a [String],
    /// See `AutoQueryCtx::seadex_hashes`. Here the season check runs even
    /// for `Single` targets, so a pick needs the bypass all the more.
    seadex_hashes: &'a HashSet<String>,
    /// See `AutoQueryCtx::restrict_user`.
    restrict_user: &'a str,
    /// See `AutoQueryCtx::prefer_revisions`.
    prefer_revisions: bool,
    /// See `AutoQueryCtx::prefer_subs`.
    prefer_subs: bool,
    /// See `AutoQueryCtx::numbering`.
    numbering: Numbering,
    /// See `AutoQueryCtx::own_reading`.
    own_reading: Option<(Numbering, i32)>,
    /// A person's search (`nyaa::Asked::by_person`), taken when the
    /// context was built.
    asked: nyaa::Asked,
}

/// Raw answers one series' search keeps for its next episode, so a question
/// that names no episode is sent once: the BD probe's, and to the indexers
/// each title alone ([`SearchMemo::search_indexers`]). Answers only: gating,
/// scoring and `seen` stay per target. Only successful answers are kept, so
/// a failed search is asked again and still reaches
/// `nyaa::search_failure_since`. Bound: one series' titles and probe
/// queries.
#[derive(Default)]
pub struct SearchMemo {
    nyaa: std::sync::Mutex<HashMap<NyaaMemoKey, Vec<SearchResult>>>,
    /// Per (query, categories, indexer id): a failed indexer is asked
    /// again while the others answer from here.
    indexers:
        std::sync::Mutex<HashMap<IndexerMemoKey, crate::services::indexers::IndexerSearchOutcome>>,
}

type IndexerMemoKey = (String, Vec<i32>, i64);

/// An indexer's answer with fewer items than this is all it has for the
/// query. Trackers cut their pages at 20 to 100 items and nothing in an
/// answer says that one was cut.
const WHOLE_ANSWER: usize = 20;

/// What a Nyaa answer depends on: the search Nyaa is sent (category,
/// filter, user, `nyaa::query_key`) and the options its rows are scored
/// with.
#[derive(PartialEq, Eq, Hash)]
struct NyaaMemoKey {
    category: String,
    filter: String,
    user: String,
    query: String,
    preferred_groups: Vec<String>,
    preferred_resolution: String,
    prefer_subs: bool,
    prefer_revisions: bool,
}

impl SearchMemo {
    /// The kept answer for `opts`, or `search`'s, kept when it worked.
    async fn nyaa_search(
        &self,
        opts: &SearchOptions,
        search: impl std::future::Future<Output = Result<Vec<SearchResult>, String>>,
    ) -> Result<Vec<SearchResult>, String> {
        let key = NyaaMemoKey {
            category: opts.category.clone(),
            filter: opts.filter.clone(),
            user: opts.user.clone(),
            query: nyaa::query_key(&opts.query),
            preferred_groups: opts.preferred_groups.clone(),
            preferred_resolution: opts.preferred_resolution.clone(),
            prefer_subs: opts.prefer_subs,
            prefer_revisions: opts.prefer_revisions,
        };
        if let Some(results) = self.nyaa.lock().unwrap().get(&key) {
            return Ok(results.clone());
        }
        let results = search.await?;
        self.nyaa.lock().unwrap().insert(key, results.clone());
        Ok(results)
    }

    /// The indexers' answers to `query`. One that names the episode
    /// `number` is asked only of the indexers that have something under its
    /// title: an indexer matches every word, so one with nothing for `Show`
    /// has no `Show 09`. Releases below its minimum seeders are something:
    /// a live one may be past the end of the page. The title's own answers
    /// count too, for the episodes they hold (`S01E09` is no word `09`), and
    /// an indexer whose whole answer lists the episode (`lists_episode`) is
    /// not asked for it again. Out of a page that may be cut it still is:
    /// the copy listed there need not be its best. A title that could not be
    /// searched is a failed search, not an empty one.
    async fn search_indexers(
        &self,
        all: &[std::sync::Arc<dyn crate::services::indexers::Indexer>],
        query: crate::services::indexers::SearchQuery,
        number: Option<i32>,
        lists_episode: impl Fn(&crate::services::indexers::Release) -> bool,
    ) -> Vec<crate::services::indexers::IndexerSearchOutcome> {
        let Some(title) = number.and_then(|number| title_query(&query.q, number)) else {
            return self.fan_out_search(all, &query).await;
        };
        let by_title = crate::services::indexers::SearchQuery {
            q: title,
            ..query.clone()
        };
        let mut outcomes = self.fan_out_search(all, &by_title).await;
        let may_have_more = |o: &crate::services::indexers::IndexerSearchOutcome| {
            let lists_it = |releases: &Vec<_>| releases.iter().any(&lists_episode);
            o.answered >= WHOLE_ANSWER || (o.answered > 0 && !o.result.as_ref().is_ok_and(lists_it))
        };
        let ask: Vec<_> = all
            .iter()
            .filter(|idx| {
                outcomes
                    .iter()
                    .any(|o| o.indexer_id == idx.id() && may_have_more(o))
            })
            .cloned()
            .collect();
        if !ask.is_empty() {
            outcomes.extend(crate::services::indexers::fan_out_search(&ask, &query).await);
        }
        outcomes
    }

    /// `indexers::fan_out_search`, asking only the indexers with no
    /// answer kept for the query. The outcomes keep the indexers' order.
    async fn fan_out_search(
        &self,
        all: &[std::sync::Arc<dyn crate::services::indexers::Indexer>],
        query: &crate::services::indexers::SearchQuery,
    ) -> Vec<crate::services::indexers::IndexerSearchOutcome> {
        use crate::services::indexers::{IndexerSearchOutcome, fan_out_search};
        let key = |id: i64| (query.q.clone(), query.categories.clone(), id);
        let mut outcomes: Vec<Option<IndexerSearchOutcome>> = {
            let memo = self.indexers.lock().unwrap();
            all.iter()
                .map(|idx| memo.get(&key(idx.id())).cloned())
                .collect()
        };
        let ask: Vec<_> = all
            .iter()
            .zip(&outcomes)
            .filter(|(_, kept)| kept.is_none())
            .map(|(idx, _)| idx.clone())
            .collect();
        if !ask.is_empty() {
            let mut fresh = fan_out_search(&ask, query).await.into_iter();
            let mut memo = self.indexers.lock().unwrap();
            for slot in outcomes.iter_mut().filter(|o| o.is_none()) {
                let outcome = fresh.next();
                if let Some(o) = &outcome
                    && o.result.is_ok()
                {
                    memo.insert(key(o.indexer_id), o.clone());
                }
                *slot = outcome;
            }
        }
        outcomes.into_iter().flatten().collect()
    }
}

/// Whether a query names a title in a script of its own: a kana, kanji or
/// hangul letter, or letters under half Latin. Nyaa's English-translated
/// category almost never holds such a release without its romaji or
/// English title too (14 of 22,868 AnimeTosho corpus titles), hence
/// `config.skip_native_script_queries`. A Greek letter in a romaji title
/// (`Kidou Senshi Ζ Gundam`) does not count; a query with no letters
/// (`86 05`) is not one.
fn native_script_query(query: &str) -> bool {
    /// Kana, kanji and hangul.
    const EAST_ASIAN: [std::ops::RangeInclusive<char>; 11] = [
        '\u{1100}'..='\u{11FF}',   // Hangul Jamo
        '\u{3005}'..='\u{3007}',   // 々 〆 〇
        '\u{3040}'..='\u{30FF}',   // Hiragana, Katakana
        '\u{3130}'..='\u{318F}',   // Hangul Compatibility Jamo
        '\u{31F0}'..='\u{31FF}',   // Katakana Phonetic Extensions
        '\u{3400}'..='\u{4DBF}',   // CJK Extension A
        '\u{4E00}'..='\u{9FFF}',   // CJK Unified Ideographs
        '\u{AC00}'..='\u{D7AF}',   // Hangul Syllables
        '\u{F900}'..='\u{FAFF}',   // CJK Compatibility Ideographs
        '\u{FF66}'..='\u{FF9F}',   // Halfwidth Katakana
        '\u{20000}'..='\u{3134F}', // CJK Extensions B and later
    ];
    let (mut letters, mut latin) = (0usize, 0usize);
    for c in query.chars().filter(|c| c.is_alphabetic()) {
        if EAST_ASIAN.iter().any(|range| range.contains(&c)) {
            return true;
        }
        letters += 1;
        if c <= '\u{024F}' || ('\u{1E00}'..='\u{1EFF}').contains(&c) {
            latin += 1;
        }
    }
    latin * 2 < letters
}

/// The queries sent to Nyaa: one of each set that asks Nyaa the same
/// question (`nyaa::query_key`), at the place of the set's first, and
/// the one Nyaa is sent as written when there is one (`Show 05` over
/// `Show - 05`). The indexers' list is [`indexer_queries`].
fn unique_nyaa_queries(queries: &[String]) -> Vec<&String> {
    let mut slot: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<&String> = Vec::new();
    for query in queries {
        let key = nyaa::query_key(query);
        match slot.get(&key) {
            Some(&i) => {
                if !nyaa::sent_as_written(out[i]) && nyaa::sent_as_written(query) {
                    out[i] = query;
                }
            }
            None => {
                slot.insert(key, out.len());
                out.push(query);
            }
        }
    }
    out
}

/// Run queries against Nyaa page 1 and the indexers, collecting the
/// candidates the gate accepts.
///
/// `buffer_unordered` starts up to `NYAA_BUFFER` searches, each taking a
/// `nyaa::NYAA_CONCURRENCY` permit, so in-flight requests stay under
/// `NYAA_MAX_CONCURRENCY` process-wide. The buffer is larger than the
/// semaphore so a freed permit always goes to a waiting future. Which
/// query's copy of a release wins `seen` depends on arrival order, which
/// scoring does not care about.
async fn run_queries(
    queries: &[String],
    ctx: AutoQueryCtx<'_>,
    seen: &mut HashSet<String>,
    candidates: &mut Vec<SearchResult>,
) {
    let nyaa_queries = unique_nyaa_queries(queries);
    let opts_list: Vec<SearchOptions> = ctx
        .categories
        .iter()
        .flat_map(|category| {
            // The English-translated category gets no native-script query
            // (`native_script_query`); other categories do.
            let english_only = ctx.skip_native_script && category == "1_2";
            nyaa_queries
                .iter()
                .filter(move |query| !(english_only && native_script_query(query)))
                .map(move |query| SearchOptions {
                    query: (*query).clone(),
                    category: category.clone(),
                    filter: "0".to_string(),
                    user: ctx.restrict_user.to_string(),
                    preferred_groups: ctx.preferred_groups.to_vec(),
                    preferred_resolution: ctx.preferred_resolution.to_string(),
                    prefer_subs: ctx.prefer_subs,
                    prefer_revisions: ctx.prefer_revisions,
                })
        })
        .collect();

    let nyaa_half = stream::iter(opts_list)
        .map(|opts| async move {
            let search = async {
                let page = if ctx.nyaa_rss {
                    nyaa::search_rss(&opts, ctx.asked).await
                } else {
                    nyaa::search(&opts, 1, ctx.asked).await
                };
                page.map(|r| r.results)
            };
            // Only the BD probe asks Nyaa the same for every episode.
            match ctx.memo.filter(|_| ctx.phase == MatchPhase::BdProbe) {
                Some(memo) => memo.nyaa_search(&opts, search).await,
                None => search.await,
            }
        })
        .buffer_unordered(nyaa::NYAA_BUFFER)
        .collect::<Vec<_>>();

    // Indexer fan-out. Raw `Release`s are collected so
    // `dedup_for_auto_search` can attribute across indexers.
    let number = match ctx.target {
        SearchTarget::Episode(episode) => Some(ctx.numbering.query_episode(*episode)),
        SearchTarget::Single => None,
    };
    let lists_episode = |release: &crate::services::indexers::Release| {
        let SearchTarget::Episode(episode) = ctx.target else {
            return false;
        };
        let release = release_title::parse(&release.title);
        let parsed = release.for_series(ctx.gate.anchors()).episodes;
        holds_episode(&release, &parsed, *episode, ctx.numbering)
    };
    let indexer_half = async {
        if ctx.indexers.is_empty() {
            return Vec::new();
        }
        let asked = indexer_queries(queries, ctx.native_script_to_indexers);
        let outcome_streams: Vec<_> = stream::iter(asked)
            .map(|query| async move {
                let search_query = crate::services::indexers::SearchQuery {
                    q: query.clone(),
                    categories: ctx.indexer_categories.to_vec(),
                    limit: None,
                    offset: None,
                };
                let outcomes = match ctx.memo {
                    Some(memo) => {
                        memo.search_indexers(ctx.indexers, search_query, number, lists_episode)
                            .await
                    }
                    None => {
                        crate::services::indexers::fan_out_search(ctx.indexers, &search_query).await
                    }
                };
                (query, outcomes)
            })
            .buffer_unordered(nyaa::NYAA_BUFFER)
            .collect()
            .await;
        let mut releases: Vec<crate::services::indexers::Release> = Vec::new();
        for (query, outcomes) in outcome_streams {
            for outcome in outcomes {
                match outcome.result {
                    Ok(rs) => releases.extend(rs),
                    Err(e) => {
                        tracing::debug!(
                            "indexer fan-out failed for '{}' on indexer #{} ({}): {}",
                            query,
                            outcome.indexer_id,
                            outcome.indexer_name,
                            e
                        );
                    }
                }
            }
        }
        // Before the dedup, so a copy another indexer files as TV stands.
        // The interactive lists keep every row for the person choosing.
        if ctx.require_verbatim {
            releases.retain(|release| {
                let fits = crate::services::indexers::filed_for_series(
                    &release.categories,
                    ctx.indexer_categories,
                );
                if !fits {
                    tracing::debug!(
                        "auto-search: skipping a release filed under {:?} {:?}",
                        release.categories,
                        release.title
                    );
                }
                fits
            });
        }
        // Same infohash from two indexers: the lowest priority number wins
        // attribution and seeders take the max. Left to `seen` below, the
        // winner would depend on arrival order.
        crate::services::indexers::dedup_for_auto_search(releases)
    };
    // Both halves run at once, each under its own limits. Nyaa's results
    // merge first, then the indexers'.
    let (responses, indexer_releases): (Vec<_>, Vec<crate::services::indexers::Release>) =
        tokio::join!(nyaa_half, indexer_half);
    let indexer_opts = indexer_score_options(
        ctx.preferred_groups,
        ctx.preferred_resolution,
        ctx.prefer_subs,
        ctx.prefer_revisions,
    );
    let indexer_responses: Vec<crate::services::nyaa::SearchResult> = indexer_releases
        .into_iter()
        .map(|r| scored_indexer_result(r, &indexer_opts, ctx.indexers))
        .collect();

    // Releases the gate turned away in this call: kept out of `seen` so a
    // later pass with more aliases can admit them, but not re-classified
    // when another query of this call returns them.
    let mut rejected_here: HashSet<String> = HashSet::new();
    for resp in responses {
        let results = match resp {
            Ok(v) => v,
            Err(_) => continue,
        };
        for mut result in results {
            let dedupe_key = if !result.info_hash.is_empty() {
                result.info_hash.clone()
            } else {
                result.title.to_lowercase()
            };
            if seen.contains(&dedupe_key) || rejected_here.contains(&dedupe_key) {
                continue;
            }
            unmark_one_episode(&mut result, ctx.gate.anchors());
            // Applies to SeaDex picks too: SeaDex skips the title gate,
            // not the user's batch setting.
            if !ctx.allow_batch && result.is_batch {
                continue;
            }
            if ctx.require_verbatim && release_parse::names_a_non_video_file(&result.title) {
                tracing::debug!(
                    "auto-search: skipping a release that is no video {:?}",
                    result.title
                );
                rejected_here.insert(dedupe_key);
                continue;
            }
            if ctx.require_verbatim
                && ctx
                    .gate
                    .is_a_special_beside(&release_title::parse(&result.title))
            {
                tracing::debug!("auto-search: skipping special release {:?}", result.title);
                rejected_here.insert(dedupe_key);
                continue;
            }
            let Some(provenance) = ctx.gate(&result) else {
                rejected_here.insert(dedupe_key);
                continue;
            };
            // Only an accepted candidate counts as seen, so a later pass
            // can still admit a release rejected here.
            seen.insert(dedupe_key);
            result.match_provenance = Some(provenance);
            candidates.push(result);
        }
    }

    // Indexer results take the same dedup and gate. A hash drops a release
    // Nyaa already returned (Prowlarr's Nyaa).
    for mut result in indexer_responses {
        let dedupe_key = result.dedupe_key();
        if seen.contains(&dedupe_key) || rejected_here.contains(&dedupe_key) {
            continue;
        }
        unmark_one_episode(&mut result, ctx.gate.anchors());
        if !ctx.allow_batch && result.is_batch {
            continue;
        }
        if ctx.require_verbatim && release_parse::names_a_non_video_file(&result.title) {
            tracing::debug!(
                "auto-search: skipping a release that is no video {:?}",
                result.title
            );
            rejected_here.insert(dedupe_key);
            continue;
        }
        if ctx.require_verbatim
            && ctx
                .gate
                .is_a_special_beside(&release_title::parse(&result.title))
        {
            tracing::debug!("auto-search: skipping special release {:?}", result.title);
            rejected_here.insert(dedupe_key);
            continue;
        }
        let Some(provenance) = ctx.gate(&result) else {
            rejected_here.insert(dedupe_key);
            continue;
        };
        // See the Nyaa loop above.
        seen.insert(dedupe_key);
        result.match_provenance = Some(provenance);
        candidates.push(result);
    }
}

/// Run queries for interactive search: relaxed alias matching, batches
/// allowed, season and episode still checked.
async fn run_queries_interactive(
    queries: &[String],
    ctx: InteractiveQueryCtx<'_>,
    seen: &mut HashSet<String>,
    candidates: &mut Vec<SearchResult>,
) {
    let nyaa_queries = unique_nyaa_queries(queries);
    let opts_list: Vec<SearchOptions> = ctx
        .categories
        .iter()
        .flat_map(|category| {
            nyaa_queries.iter().map(move |query| SearchOptions {
                query: (*query).clone(),
                category: category.clone(),
                filter: "0".to_string(),
                user: ctx.restrict_user.to_string(),
                preferred_groups: ctx.preferred_groups.to_vec(),
                preferred_resolution: ctx.preferred_resolution.to_string(),
                prefer_subs: ctx.prefer_subs,
                prefer_revisions: ctx.prefer_revisions,
            })
        })
        .collect();

    // A person waits on these: the HTML page, Nyaa's newest listing,
    // sent even while Nyaa cools down.
    let nyaa_half = stream::iter(opts_list)
        .map(|opts| async move { nyaa::search(&opts, 1, ctx.asked).await })
        .buffer_unordered(nyaa::NYAA_BUFFER)
        .collect::<Vec<_>>();

    let asked = indexer_queries(queries, ctx.native_script_to_indexers);
    let indexer_opts = indexer_score_options(
        ctx.preferred_groups,
        ctx.preferred_resolution,
        ctx.prefer_subs,
        ctx.prefer_revisions,
    );
    let (responses, indexer_responses): (Vec<_>, Vec<SearchResult>) = tokio::join!(
        nyaa_half,
        fan_out_indexers_for_interactive(
            &asked,
            ctx.indexers,
            ctx.indexer_categories,
            &indexer_opts
        )
    );

    for resp in responses {
        let results = match resp {
            Ok(v) => v.results,
            Err(_) => continue,
        };
        for result in results {
            apply_interactive_filter_and_push(result, &ctx, seen, candidates);
        }
    }

    // Indexer results take the same gate as Nyaa's.
    for result in indexer_responses {
        apply_interactive_filter_and_push(result, &ctx, seen, candidates);
    }
}

/// The options an indexer's results are scored with: the ones a Nyaa
/// search's rows are (`run_queries`), minus the search itself.
fn indexer_score_options(
    preferred_groups: &[String],
    preferred_resolution: &str,
    prefer_subs: bool,
    prefer_revisions: bool,
) -> SearchOptions {
    SearchOptions {
        preferred_groups: preferred_groups.to_vec(),
        preferred_resolution: preferred_resolution.to_string(),
        prefer_subs,
        prefer_revisions,
        ..SearchOptions::default()
    }
}

/// Whether `indexer_id` is a newznab (Usenet) indexer of `indexers`.
fn is_usenet_indexer(
    indexers: &[std::sync::Arc<dyn crate::services::indexers::Indexer>],
    indexer_id: Option<i64>,
) -> bool {
    indexer_id.is_some_and(|id| {
        indexers
            .iter()
            .any(|i| i.id() == id && i.kind() == crate::models::indexers::KIND_NEWZNAB)
    })
}

/// A torznab / newznab release as a search result with the base score a
/// Nyaa row gets from its scraper (`scoring::score_indexer_result`). The
/// conversion alone leaves the score at zero.
fn scored_indexer_result(
    release: crate::services::indexers::Release,
    opts: &SearchOptions,
    indexers: &[std::sync::Arc<dyn crate::services::indexers::Indexer>],
) -> SearchResult {
    // A count the indexer doesn't report is no "no seeders" either.
    let has_peers =
        release.seeders.is_some() && !is_usenet_indexer(indexers, Some(release.indexer_id));
    let mut result = release.into_search_result();
    let (score, breakdown) =
        crate::services::scoring::score_indexer_result(&result, opts, has_peers);
    result.score = score;
    result.score_breakdown = breakdown;
    result
}

/// Whether a SeaDex pick plainly holds other episodes than the one
/// searched for. SeaDex vouches for the series, not the episode. Only the
/// series' own numbers are judged: a run past its episode count (a
/// megapack, an absolute-numbered cour) or no episode at all leaves the
/// pick standing.
fn seadex_pick_is_another_episode(
    title: &str,
    anchors: &SeriesAnchors,
    target: &SearchTarget,
    numbering: Numbering,
    episode_count: i32,
) -> bool {
    let SearchTarget::Episode(target_ep) = target else {
        return false;
    };
    let release = release_title::parse(title);
    let parsed = release.for_series(anchors).episodes;
    if parsed.is_empty() || parsed.iter().any(|n| *n < 1 || *n > episode_count) {
        return false;
    }
    !holds_episode(&release, &parsed, *target_ep, numbering)
}

/// Whether `release`, holding the numbers `parsed`, has episode `episode`
/// as `numbering` reads it: a pack by [`pack_episode_match`], anything else
/// by [`episode_match`].
fn holds_episode(
    release: &release_title::ParsedTitle,
    parsed: &HashSet<i32>,
    episode: i32,
    numbering: Numbering,
) -> bool {
    let Some(reading) = numbering.for_release(release, parsed) else {
        return false;
    };
    if parsed.len() > 2 && release.is_batch() {
        pack_episode_match(parsed, episode, reading)
    } else {
        episode_match(parsed, episode, reading)
    }
}

/// Whether a release the franchise pass found is another episode than the
/// one searched for because it names its season. The pass looks for the
/// counted-on number (12 for episode 1 after a season of 11), which is
/// right for the franchise's name alone (`Oshi no Ko - 12`). `Oshi no Ko -
/// S02E12` counts within the season, so the series' own numbering decides,
/// as on every other pass. A `Part 2` alone names no season: groups number
/// the parts of a show through. Two titles that name a season stay counted
/// on: one with a number the series doesn't have (`S2 (13-25)` for a season
/// of 13), and one naming the season the offset counts in
/// ([`Numbering::tag_season`]: `Season 1 - 13` for a second cour).
fn is_another_of_its_season(
    title: &str,
    anchors: &SeriesAnchors,
    own_reading: Option<(Numbering, i32)>,
) -> bool {
    let Some((numbering, episode)) = own_reading else {
        return false;
    };
    let release = release_title::parse(title);
    let own_season = release
        .season_hint()
        .is_some_and(|season| !numbering.tag_counts_on(season));
    if release.seasons.hint_only || !own_season {
        return false;
    }
    let parsed = release.for_series(anchors).episodes;
    let past_its_count = |n: &i32| numbering.own_count.is_some_and(|count| *n > count);
    !parsed.is_empty()
        && !parsed.iter().any(past_its_count)
        && !holds_episode(&release, &parsed, episode, numbering)
}

/// Fan interactive-search queries out to the indexers, dedup the releases
/// and convert them to scored `SearchResult`s for the caller's gate. Separate
/// so it can be tested against a mock indexer without mocking Nyaa.
async fn fan_out_indexers_for_interactive(
    queries: &[String],
    indexers: &[std::sync::Arc<dyn crate::services::indexers::Indexer>],
    indexer_categories: &[i32],
    opts: &SearchOptions,
) -> Vec<SearchResult> {
    if indexers.is_empty() {
        return Vec::new();
    }
    let outcome_streams: Vec<_> = stream::iter(queries.iter().cloned())
        .map(|query| async move {
            let search_query = crate::services::indexers::SearchQuery {
                q: query.clone(),
                categories: indexer_categories.to_vec(),
                limit: None,
                offset: None,
            };
            crate::services::indexers::fan_out_search(indexers, &search_query).await
        })
        .buffer_unordered(nyaa::NYAA_BUFFER)
        .collect()
        .await;
    let mut releases: Vec<crate::services::indexers::Release> = Vec::new();
    for outcomes in outcome_streams {
        for outcome in outcomes {
            match outcome.result {
                Ok(rs) => releases.extend(rs),
                Err(e) => {
                    tracing::debug!(
                        "interactive indexer fan-out failed for indexer #{} ({}): {}",
                        outcome.indexer_id,
                        outcome.indexer_name,
                        e
                    );
                }
            }
        }
    }
    crate::services::indexers::dedup_for_auto_search(releases)
        .into_iter()
        .map(|r| scored_indexer_result(r, opts, indexers))
        .collect()
}

/// The interactive gate for one result (relaxed alias, season, episode,
/// identify), shared by the Nyaa and indexer loops.
fn apply_interactive_filter_and_push(
    mut result: SearchResult,
    ctx: &InteractiveQueryCtx<'_>,
    seen: &mut HashSet<String>,
    candidates: &mut Vec<SearchResult>,
) {
    // Dedup per source (`nyaa:<hash>`, `<indexer id>:<hash>`): a release
    // from both Nyaa and an indexer is two rows, so the user can pick the
    // tracker. Keyed on the hash alone, every indexer row collapsed into
    // its Nyaa twin.
    let source_tag = match result.indexer_id {
        Some(id) => id.to_string(),
        None => "nyaa".to_string(),
    };
    if !seen.insert(format!("{source_tag}:{}", result.dedupe_key())) {
        return;
    }
    unmark_one_episode(&mut result, ctx.gate.anchors());
    // A SeaDex pick skips every check below (see
    // `InteractiveQueryCtx::seadex_hashes`).
    if is_seadex_match(&result.info_hash, ctx.seadex_hashes) {
        tracing::debug!(
            "seadex: bypassing heuristic filters for SeaDex-best release title={:?} hash={}",
            result.title,
            result.info_hash
        );
        result.match_provenance = Some(MatchProvenance::seadex(ctx.phase));
        candidates.push(result);
        return;
    }
    let release = release_title::parse(&result.title);
    // Relaxed alias matching: a lower threshold than auto search and no
    // surplus budget. The fuzzy half scores distinctive tokens only, so a
    // "The Animation" release can't ride in on format words.
    let Some(alias_match) = aliases::best_alias_match(
        &aliases::TitleWords::of(&result.title, &release),
        ctx.aliases,
        aliases::RELAXED_ALIAS_POLICY,
    ) else {
        return;
    };
    // Reject results clearly from another season.
    if !ctx
        .numbering
        .season_allowed(&release, ctx.expected_season, ctx.gate.anchors())
    {
        return;
    }
    // Episode check for episode targets (batches pass), read through the
    // series' `Numbering`.
    if let SearchTarget::Episode(target_ep) = ctx.target
        && !result.is_batch
    {
        // A half episode or an extra reads no episode and would sit on
        // every episode's list; the import gives it no slot either.
        if release.half_episode || release.extra {
            return;
        }
        if is_another_of_its_season(&result.title, ctx.gate.anchors(), ctx.own_reading) {
            return;
        }
        let parsed = release.for_series(ctx.gate.anchors()).episodes;
        let holds = |reading| episode_match(&parsed, *target_ep, reading);
        if !parsed.is_empty()
            && !ctx
                .numbering
                .for_release(&release, &parsed)
                .is_some_and(holds)
        {
            return;
        }
    }
    let mut provenance = alias_match.into_provenance(ctx.phase);
    if let Some(franchise) = ctx.gate.franchise() {
        let verdict = identify::identify_parsed(franchise, &release);
        // The person choosing still sees a release another entry fits
        // better, labeled and scored below this series' own; one whose
        // names say outright that it is the other entry's is dropped.
        if let identify::Verdict::Rival(rival) = &verdict
            && rival.tier == identify::Tier::NamesMore
        {
            return;
        }
        provenance.identity = Some(IdentityNote::from_verdict(&verdict));
    }
    // A film's list keeps a title that names no episode and that a series
    // of the same name can claim as well, scored as the tie it is.
    if let Some(refusal) = ctx.gate.whole_entry_refusal(&result.title, ctx.target) {
        note_claim(&mut provenance.identity, refusal);
    }
    result.match_provenance = Some(provenance);
    candidates.push(result);
}

/// The anchors scoring reads episodes with: every alias a gate pass can
/// admit a release through, franchise and extended aliases included, or
/// scoring reads no episode from such a release.
fn scoring_anchors(
    detail: &AnimeDetail,
    aliases: &[String],
    franchise_aliases: &[String],
) -> SeriesAnchors {
    let extended = collect_extended_aliases(detail);
    let franchise = franchise_names(detail);
    SeriesAnchors::new(&[aliases, franchise_aliases, &extended, &franchise].concat())
        .with_specials_as_episodes(!media::is_tv_format(&detail.format))
}

/// Whether a release's parsed episodes carry the number `numbering` reads
/// as the target (`Numbering::accepts`). A caller holding the parsed title
/// passes `numbering.for_release(..)`, so a season tag stays relative.
pub(super) fn episode_match(
    parsed: &HashSet<i32>,
    target_ep: i32,
    numbering: impl Into<Numbering>,
) -> bool {
    numbering.into().accepts(parsed, target_ep)
}

/// [`episode_match`] for a pack (`Numbering::pack_accepts`): the upgrade
/// sweep's batch-to-episode matching, and scoring a batch.
pub(super) fn pack_episode_match(
    parsed: &HashSet<i32>,
    target_ep: i32,
    numbering: impl Into<Numbering>,
) -> bool {
    numbering.into().pack_accepts(parsed, target_ep)
}

/// The target a search query names: under `Reading::Absolute` an episode
/// target carries the absolute number (Steel Ball Run 2nd - 3rd STAGE's
/// episode 6 is queried as `07`, or the release is never fetched).
fn query_target(numbering: Numbering, target: &SearchTarget) -> SearchTarget {
    match target {
        SearchTarget::Episode(ep) => SearchTarget::Episode(numbering.query_episode(*ep)),
        other => other.clone(),
    }
}

/// [`SeriesSearchCtx::franchise_offset`] for a library row.
pub(crate) fn franchise_offset(series: &crate::models::series::Series) -> i32 {
    use crate::services::numbering::OffsetSource;
    match OffsetSource::from_str(&series.cumulative_offset_source) {
        OffsetSource::Split => 0,
        _ => series.numbering().absolute_offset(),
    }
}

/// Group-prefixed queries for the fallback search ("SubsPlease Jujutsu
/// Kaisen - 01", "SubsPlease Jujutsu Kaisen 01").
fn build_group_queries(
    detail: &AnimeDetail,
    target: &SearchTarget,
    preferred_groups: &[String],
    series_ctx: &SeriesSearchCtx,
) -> Vec<String> {
    let (_, canonical_aliases, _) = series_ctx.aliases(detail);
    let mut variant_aliases = sequel_variants_of(detail, &canonical_aliases);
    variant_aliases.extend(series_ctx.numbered_names.iter().cloned());
    let mut queries = Vec::new();

    for group in preferred_groups {
        for alias in &canonical_aliases {
            match target {
                SearchTarget::Single => {
                    queries.push(format!("{} {}", group, alias));
                }
                SearchTarget::Episode(ep) => {
                    queries.push(format!("{} {} - {:02}", group, alias, ep));
                    queries.push(format!("{} {} {:02}", group, alias, ep));
                }
            }
        }
        // Variants run collapsed (zero-padded form only) to bound the
        // query count; the canonical aliases already cover the dash form.
        for variant in &variant_aliases {
            match target {
                SearchTarget::Single => {
                    queries.push(format!("{} {}", group, variant));
                }
                SearchTarget::Episode(ep) => {
                    queries.push(format!("{} {} {:02}", group, variant, ep));
                }
            }
        }
    }

    dedupe_strings(queries)
}

/// The best available classification for an on-disk episode: the stored
/// tag, else its release title, else the file name.
pub fn resolve_existing_classification(
    file: &media::EpisodeFile,
    tag: Option<&crate::models::episode_tags::EpisodeQualityTag>,
) -> ClassificationResult {
    if let Some(tag) = tag {
        if !tag.source.is_empty() || !tag.resolution.is_empty() {
            return source::classification_from_stored_full(
                &tag.source,
                &tag.resolution,
                tag.is_remux,
                tag.is_bdmv,
                source::WebKind::from_str(&tag.web_kind),
                tag.classification_confidence,
                tag.needs_review,
                &tag.classification_evidence,
            );
        }
        if !tag.release_title.is_empty() {
            return source::classify_release_sync(&tag.release_title, None);
        }
    }
    source::classify_release_sync(&file.filename, Some(&file.quality))
}

pub fn target_label(target: &SearchTarget) -> String {
    match target {
        SearchTarget::Single => "Single".to_string(),
        SearchTarget::Episode(ep) => format!("Episode {}", ep),
    }
}

/// Per-series search context from the `series` row, with global `config`
/// defaults for the user overrides.
struct SeriesSearchCtx {
    /// Extra tokens appended verbatim to every query.
    custom_tokens: String,
    /// Nyaa uploader filter (`?u=<name>`). Empty: no restriction.
    restrict_user: String,
    /// From `config.proper_policy`; see `AutoQueryCtx::prefer_revisions`.
    prefer_revisions: bool,
    /// How the series' release numbers map onto its own episodes
    /// (`Series::numbering`).
    numbering: Numbering,
    /// When the episodes air, for a series whose numbers read both ways
    /// (`Numbering::reads_both_ways`). Empty for any other.
    air_dates: AirDates,
    /// The offset the franchise pass and the franchise-name aliases run
    /// with: a rule's or a TV walk's absolute offset. 0 for a split
    /// (groups name a split by its own MAL entry, and the franchise head
    /// would pull in every other part) and for AniList numbering.
    franchise_offset: i32,
    /// The names absolute-numbered releases carry (`Jujutsu Kaisen 56`),
    /// which the cour's own titles don't: `franchise_aliases_for_row`.
    /// Empty for first-season entries.
    franchise_aliases: Vec<String>,
    /// The user's alternate titles: primary aliases for queries and the
    /// gate. Read off the row, not the metadata detail, so a new one
    /// counts on the next search.
    alternate_titles: Vec<String>,
    /// The names that give the season a title only numbers
    /// ([`numbered_season_aliases`]).
    numbered_names: Vec<String>,
    /// Which release groups the automatic paths may take. The automatic
    /// collectors drop what it refuses; the interactive lists sink it.
    group_filter: GroupFilter,
}

/// The search for an episode by its absolute number
/// ([`SeriesSearchCtx::franchise_pass`]).
struct FranchisePass {
    /// The absolute episode.
    target: SearchTarget,
    /// How a release's numbers are held against that target
    /// ([`Numbering::counted_on`]).
    numbering: Numbering,
    /// The series' own numbering and the episode searched for
    /// ([`is_another_of_its_season`]).
    own_reading: (Numbering, i32),
    /// The names the gate takes with that number.
    aliases: Vec<String>,
    queries: Vec<String>,
}

impl SeriesSearchCtx {
    /// [`collect_aliases_with_variants`] with the row's alternate titles and
    /// the season's names, which are variants.
    fn aliases(&self, detail: &AnimeDetail) -> (Vec<String>, Vec<String>, Vec<String>) {
        let (aliases, canonical, variants) = collect_aliases_with_variants(detail);
        let (aliases, canonical) =
            add_alternate_aliases(aliases, canonical, &self.alternate_titles);
        let named =
            |names: Vec<String>| dedupe_strings([names, self.numbered_names.clone()].concat());
        (named(aliases), canonical, named(variants))
    }

    /// The season `franchise` says the title's bare number is, for the
    /// queries and the gate.
    fn with_numbered_season(mut self, franchise: &identify::Franchise) -> Self {
        if let Some(numbered) = franchise.numbered_season() {
            self.numbering.numbered_season = Some(numbered.season);
            self.numbered_names = numbered_season_aliases(numbered);
        }
        self
    }

    /// `None` for a series no other comes before, and for a target that is
    /// no episode.
    fn franchise_pass(&self, target: &SearchTarget) -> Option<FranchisePass> {
        let SearchTarget::Episode(ep) = target else {
            return None;
        };
        if self.franchise_offset <= 0 || self.franchise_aliases.is_empty() {
            return None;
        }
        let target = SearchTarget::Episode(ep.saturating_add(self.franchise_offset));
        // A cour whose numbers go on from another cour of its season is
        // released under the season's tag: `S4 - 12` is the first episode
        // of the entry after the 11 of "Danmachi IV".
        let seasons = season_variant_aliases(&self.franchise_aliases);
        let queries = append_custom_tokens(
            build_queries_mixed(
                &self.franchise_aliases,
                &seasons,
                &target,
                !self.restrict_user.is_empty(),
            ),
            &self.custom_tokens,
        );
        Some(FranchisePass {
            target,
            numbering: self.numbering.counted_on(self.franchise_offset),
            own_reading: (self.numbering, *ep),
            aliases: dedupe_strings([self.franchise_aliases.clone(), seasons].concat()),
            queries,
        })
    }
}

/// Resolve the per-series search context. Non-empty series overrides win
/// over `config`'s defaults.
async fn resolve_search_overrides(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
) -> SeriesSearchCtx {
    let row = series_row_for_detail(db, detail).await;
    let ctx = match row {
        Some(s) => {
            let mut ctx = resolve_search_overrides_from_row_async(db, &s, config).await;
            // The franchise name is no extended alias of a later entry,
            // but the franchise pass may use it: there it matches only
            // the absolute number ("Mushoku Tensei - 12" for the second
            // cour's episode 1).
            if ctx.franchise_offset > 0 {
                ctx.franchise_aliases = dedupe_strings(
                    std::mem::take(&mut ctx.franchise_aliases)
                        .into_iter()
                        .chain(franchise_names(detail))
                        .collect(),
                );
            }
            ctx
        }
        None => SeriesSearchCtx {
            custom_tokens: config.default_custom_query_tokens.clone(),
            restrict_user: config.default_restrict_to_uploader.clone(),
            prefer_revisions: crate::services::source::ProperPolicy::from_str(
                &config.proper_policy,
            )
            .prefers_revisions(),
            // Not in the library: no offset, so relative numbering.
            numbering: Numbering::relative(),
            air_dates: AirDates::default(),
            franchise_offset: 0,
            franchise_aliases: Vec::new(),
            alternate_titles: Vec::new(),
            numbered_names: Vec::new(),
            group_filter: GroupFilter::new(config, ""),
        },
    };
    let franchise =
        identify::load_franchise(db, detail, ctx.numbering.offset, &ctx.alternate_titles).await;
    ctx.with_numbered_season(&franchise)
}

/// The library row a search's detail belongs to, by AniList id first. A
/// MAL-fallback detail (`id = -mal_id`) finds an AniList row by MAL id,
/// but only when one row has it: AniList splits some MAL entries, and a
/// guessed part would apply the wrong part's overrides.
async fn series_row_for_detail(
    db: &SqlitePool,
    detail: &AnimeDetail,
) -> Option<crate::models::series::Series> {
    use crate::models::series;
    if let Ok(Some(row)) = series::get_by_anilist_id(db, detail.id).await {
        return Some(row);
    }
    if detail.id >= 0 {
        return None;
    }
    let mal_id = detail.id_mal.filter(|m| *m > 0).unwrap_or(-detail.id);
    let mut rows = series::get_all_by_mal_id(db, mal_id).await.ok()?;
    if rows.len() == 1 { rows.pop() } else { None }
}

/// Whether RSS has a rule of its own for the entry (`rss::WholeEntry`): a
/// film or one-episode entry searched as one release, and an OVA or special
/// of several episodes. Not for one episode of the former, nor for a series,
/// whose unnumbered titles are its packs (a batch list or an episode-set
/// sweep runs the `Single` target over one).
fn asks_the_matcher(detail: &AnimeDetail, target: &SearchTarget) -> bool {
    if media::EntryShape::of(&detail.format, detail.episodes).is_single() {
        matches!(target, SearchTarget::Single)
    } else {
        !can_be_a_season(&detail.format, detail.episodes)
    }
}

/// [`rss::WholeEntry`] for a search it applies to ([`asks_the_matcher`]).
async fn whole_entry_for(
    db: &SqlitePool,
    detail: &AnimeDetail,
    target: &SearchTarget,
    franchise: &std::sync::Arc<identify::Franchise>,
) -> Option<std::sync::Arc<rss::WholeEntry>> {
    if !asks_the_matcher(detail, target) {
        return None;
    }
    let row = series_row_for_detail(db, detail).await;
    Some(std::sync::Arc::new(
        rss::WholeEntry::load(db, detail, row, franchise.clone()).await,
    ))
}

/// The library series as a later part of its season (`rss::LaterPart`),
/// `None` for any other and for one that is not in the library. A film or
/// one-episode entry is no part of a season: a trilogy's pack is its second
/// film's too, and [`whole_entry_for`] judges the titles it takes.
async fn later_part_for(db: &SqlitePool, detail: &AnimeDetail) -> Option<rss::LaterPart> {
    if media::EntryShape::of(&detail.format, detail.episodes).is_single() {
        return None;
    }
    let row = series_row_for_detail(db, detail).await?;
    let franchise = identify::load_franchise(
        db,
        detail,
        row.numbering().offset,
        &row.alternate_title_list(),
    )
    .await;
    rss::LaterPart::load(db, detail, row, franchise).await
}

/// Nyaa categories for one series, or none when the built-in Nyaa search
/// is switched off (the collectors then run on the indexers alone).
fn nyaa_search_categories(config: &Config, format: &str) -> Vec<String> {
    if !config.nyaa_enabled {
        return Vec::new();
    }
    quality::nyaa_categories_for_format(format, config.allow_non_english)
}

/// `resolve_search_overrides_from_row` plus the franchise aliases and the
/// air dates.
async fn resolve_search_overrides_from_row_async(
    db: &SqlitePool,
    series: &crate::models::series::Series,
    config: &Config,
) -> SeriesSearchCtx {
    let mut ctx = resolve_search_overrides_from_row(series, config);
    ctx.franchise_aliases = franchise_aliases_for_row(db, series).await;
    if ctx.numbering.reads_both_ways() {
        ctx.air_dates = crate::models::local_metadata::episode_air_dates(db, series.id)
            .await
            .unwrap_or_default();
    }
    ctx
}

/// The names absolute-numbered releases of a library row carry, when it
/// has a franchise offset ([`franchise_offset`]): the titles of the
/// entries before it. Empty otherwise.
pub(crate) async fn franchise_aliases_for_row(
    db: &SqlitePool,
    series: &crate::models::series::Series,
) -> Vec<String> {
    if franchise_offset(series) <= 0 || series.anilist_id == 0 {
        return Vec::new();
    }
    // An anime-relations rule names the entry whose title the releases
    // carry, not always the PREQUEL root. Its titles come from the
    // provider cache; an uncached source falls back to the walk.
    let mut aliases = Vec::new();
    if let Some(rule) =
        crate::services::anime_relations::offset_for(series.anilist_id, series.mal_id)
    {
        aliases = crate::services::anime_relations::source_titles(db, &rule).await;
    }
    if aliases.is_empty() {
        aliases =
            crate::models::local_metadata::resolve_franchise_aliases(db, series.anilist_id).await;
    }
    aliases
}

fn resolve_search_overrides_from_row(
    series: &crate::models::series::Series,
    config: &Config,
) -> SeriesSearchCtx {
    let custom_tokens = if series.custom_query_tokens.is_empty() {
        config.default_custom_query_tokens.clone()
    } else {
        series.custom_query_tokens.clone()
    };
    let restrict_user = if series.restrict_to_uploader.is_empty() {
        config.default_restrict_to_uploader.clone()
    } else {
        series.restrict_to_uploader.clone()
    };
    SeriesSearchCtx {
        custom_tokens,
        restrict_user,
        prefer_revisions: crate::services::source::ProperPolicy::from_str(&config.proper_policy)
            .prefers_revisions(),
        numbering: series.numbering(),
        // Filled by `resolve_search_overrides_from_row_async`.
        air_dates: AirDates::default(),
        franchise_offset: franchise_offset(series),
        // Filled by `resolve_search_overrides_from_row_async`.
        franchise_aliases: Vec::new(),
        alternate_titles: series.alternate_title_list(),
        // Filled by `resolve_search_overrides`.
        numbered_names: Vec::new(),
        group_filter: GroupFilter::new(config, &series.only_groups),
    }
}

/// Fold the series' alternate titles into both alias lists: the
/// combined list the title gate matches against and the canonical list
/// the queries are built from.
fn add_alternate_aliases(
    aliases: Vec<String>,
    canonical: Vec<String>,
    alternate_titles: &[String],
) -> (Vec<String>, Vec<String>) {
    if alternate_titles.is_empty() {
        return (aliases, canonical);
    }
    (
        dedupe_strings([aliases, alternate_titles.to_vec()].concat()),
        dedupe_strings([canonical, alternate_titles.to_vec()].concat()),
    )
}

/// Append the user's custom query tokens verbatim to every query (any
/// Nyaa syntax: quoted phrases, `-` exclusions).
fn append_custom_tokens(queries: Vec<String>, tokens: &str) -> Vec<String> {
    let trimmed = tokens.trim();
    if trimmed.is_empty() {
        return queries;
    }
    queries
        .into_iter()
        .map(|q| format!("{} {}", q, trimmed))
        .collect()
}

/// `(combined, canonical, variants)` aliases for a detail. The canonical
/// ones get the full query fan-out, the sequel variants one query each
/// (`build_queries_mixed`), to bound the request count.
fn collect_aliases_with_variants(detail: &AnimeDetail) -> (Vec<String>, Vec<String>, Vec<String>) {
    let canonical = collect_aliases(detail);
    let variants = sequel_variants_of(detail, &canonical);
    let combined = if variants.is_empty() {
        canonical.clone()
    } else {
        dedupe_strings(canonical.iter().chain(variants.iter()).cloned().collect())
    };
    (combined, canonical, variants)
}

/// The names of `names` a relative's name spaces otherwise, as it does
/// (`identify::respelled`), for a franchise whose cached names hold both
/// spellings.
fn respelled_names(franchise: &identify::Franchise, names: &[String]) -> Vec<String> {
    dedupe_strings(
        names
            .iter()
            .filter_map(|name| identify::respelled(franchise, name))
            .collect(),
    )
}

/// [`respelled_names`] with their sequel variants.
fn respelled_aliases(
    franchise: &identify::Franchise,
    aliases: &[String],
    detail: &AnimeDetail,
) -> Vec<String> {
    let mut respelled = respelled_names(franchise, aliases);
    respelled.extend(sequel_variants_of(detail, &respelled));
    dedupe_strings(respelled)
}

/// The query list: canonical aliases at full fan-out, variants collapsed.
fn build_queries_mixed(
    canonical: &[String],
    variants: &[String],
    target: &SearchTarget,
    collapsed: bool,
) -> Vec<String> {
    let mut queries = build_queries_from_aliases(canonical, target, collapsed);
    if !variants.is_empty() {
        queries.extend(build_queries_from_aliases(variants, target, true));
    }
    dedupe_strings(queries)
}

/// Query variants per alias. Episode targets get four (`title 9`,
/// `title - 09`, `title 09`, `"title" 09`) for uploaders' punctuation and
/// padding, Single targets two (bare and phrase). `collapsed` emits one
/// (`title 09`, or the bare alias): under an uploader restriction the rest
/// add nothing, since Nyaa's tokenizer ignores punctuation.
fn build_queries_from_aliases(
    aliases: &[String],
    target: &SearchTarget,
    collapsed: bool,
) -> Vec<String> {
    let mut queries = Vec::new();

    for alias in aliases {
        match target {
            SearchTarget::Single => {
                queries.push(alias.clone());
                if !collapsed {
                    queries.push(format!("\"{}\"", alias));
                }
            }
            SearchTarget::Episode(ep) => {
                if collapsed {
                    queries.push(format!("{} {:02}", alias, ep));
                } else {
                    queries.push(format!("{} {}", alias, ep));
                    queries.push(format!("{} - {:02}", alias, ep));
                    queries.push(format!("{} {:02}", alias, ep));
                    queries.push(format!("\"{}\" {:02}", alias, ep));
                }
            }
        }
    }

    dedupe_strings(queries)
}

/// The series' English title, else romaji, for SeaDex log rows.
fn display_title(detail: &AnimeDetail) -> &str {
    if !detail.title_english.is_empty() {
        &detail.title_english
    } else {
        &detail.title_romaji
    }
}

/// The preferred resolution as `SearchOptions` expects it ("1080").
fn preferred_resolution_search_value(config: &Config) -> String {
    match Resolution::from_str(&config.preferred_resolution) {
        Resolution::R480p => "480".to_string(),
        Resolution::R576p => "576".to_string(),
        Resolution::R720p => "720".to_string(),
        Resolution::R1080p => "1080".to_string(),
        Resolution::R2160p => "2160".to_string(),
        Resolution::Unknown => "1080".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::numbering;

    // ── fan_out_indexers_for_interactive ─────────────────────────────

    /// No indexers configured: no HTTP, empty result.
    #[tokio::test]
    async fn fan_out_skips_when_no_indexers_configured() {
        let result = fan_out_indexers_for_interactive(
            &["any query".to_string()],
            &[], // no indexers configured,
            &[],
            &SearchOptions::default(),
        )
        .await;
        assert!(
            result.is_empty(),
            "empty indexer slice must short-circuit to an empty Vec without firing any HTTP"
        );
    }

    /// An adult title asks for the XXX parent category beside anime:
    /// Prowlarr and Jackett file sukebei there. The mock answers only
    /// `cat=5070,6000`.
    #[tokio::test]
    async fn fan_out_asks_for_the_adult_category_when_requested() {
        use crate::services::indexers::torznab::TorznabIndexer;
        use std::sync::Arc;
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .and(query_param("cat", "5070,6000"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
<channel>
<item>
  <title>[sukebei] Adult Show - 01</title>
  <guid>g-adult</guid>
  <enclosure url="http://server/dl/adult" length="1000000000" type="application/x-bittorrent"/>
  <torznab:attr name="seeders" value="3"/>
  <torznab:attr name="leechers" value="0"/>
  <torznab:attr name="infohash" value="ABCDEF1234567890"/>
  <torznab:attr name="category" value="6070"/>
</item>
</channel>
</rss>"#,
            ))
            .expect(1)
            .mount(&server)
            .await;

        let row = crate::models::indexers::Indexer {
            id: 8,
            name: "sukebei-via-prowlarr".to_string(),
            kind: crate::models::indexers::KIND_TORZNAB.to_string(),
            url: format!("{}/api", server.uri()),
            api_key: "k".to_string(),
            priority: 25,
            enabled: true,
            is_private_tracker: false,
            whole_torrents: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: Some(5),
            download_client_id: None,
            rss_enabled: false,
            rss_last_polled_at: None,
            rss_last_poll_error: String::new(),
            rss_last_item_count: 0,
            categories: String::new(),
            caps_json: String::new(),
            caps_refreshed_at: None,
            created_at: 0,
            updated_at: 0,
        };
        let indexer = TorznabIndexer::from_row_arc(&row).expect("indexer must build");
        let indexers: Vec<Arc<dyn crate::services::indexers::Indexer>> = vec![indexer];

        let categories = crate::services::indexers::search_categories("OVA", true);
        let results = fan_out_indexers_for_interactive(
            &["Adult Show".to_string()],
            &indexers,
            &categories,
            &SearchOptions::default(),
        )
        .await;
        assert_eq!(results.len(), 1, "the XXX-tagged release comes back");
        assert_eq!(results[0].title, "[sukebei] Adult Show - 01");
    }

    /// The UI's Indexer column needs the indexer's name on the result.
    #[tokio::test]
    async fn fan_out_torznab_indexer_results_carry_indexer_name() {
        use crate::services::indexers::torznab::TorznabIndexer;
        use std::sync::Arc;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
<channel>
<item>
  <title>[nekoBT] Test Show - 01</title>
  <guid>g1</guid>
  <enclosure url="http://server/dl/abc" length="1000000000" type="application/x-bittorrent"/>
  <torznab:attr name="seeders" value="42"/>
  <torznab:attr name="leechers" value="0"/>
  <torznab:attr name="infohash" value="ABCDEF1234567890"/>
</item>
</channel>
</rss>"#,
            ))
            .mount(&server)
            .await;

        let row = crate::models::indexers::Indexer {
            id: 7,
            name: "nekoBT".to_string(),
            kind: crate::models::indexers::KIND_TORZNAB.to_string(),
            url: format!("{}/api", server.uri()),
            api_key: "k".to_string(),
            priority: 25,
            enabled: true,
            is_private_tracker: false,
            whole_torrents: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: Some(5),
            download_client_id: None,
            rss_enabled: false,
            rss_last_polled_at: None,
            rss_last_poll_error: String::new(),
            rss_last_item_count: 0,
            categories: String::new(),
            caps_json: String::new(),
            caps_refreshed_at: None,
            created_at: 0,
            updated_at: 0,
        };
        let indexer = TorznabIndexer::from_row_arc(&row).expect("indexer must build");
        let indexers: Vec<Arc<dyn crate::services::indexers::Indexer>> = vec![indexer];

        let results = fan_out_indexers_for_interactive(
            &["Test Show".to_string()],
            &indexers,
            &[],
            &SearchOptions::default(),
        )
        .await;
        assert_eq!(
            results.len(),
            1,
            "expected one result from the wiremock'd torznab"
        );
        assert_eq!(results[0].title, "[nekoBT] Test Show - 01");
        assert_eq!(
            results[0].indexer_name, "nekoBT",
            "indexer_name must propagate end-to-end (Release → SearchResult) so the \
             UI 'Indexer' column attributes the row to nekoBT"
        );
        assert_eq!(results[0].indexer_id, Some(7));
    }

    /// One infohash from Nyaa and an indexer is two rows, one per source.
    #[tokio::test]
    async fn interactive_filter_dedup_is_per_source_not_per_hash() {
        use std::collections::HashSet;
        let nyaa_result = SearchResult {
            usenet: None,
            match_provenance: None,
            title: "[Group] Nisemonogatari".to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders: 50,
            leechers: 0,
            downloads: 0,
            group: "Group".to_string(),
            resolution: "1080".to_string(),
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: true,
            is_trusted: true,
            score: 100,
            info_hash: "deadbeef".to_string(),
            score_breakdown: Vec::new(),
            upload_date: String::new(),
            indexer_id: None,
            indexer_name: String::new(),
        };
        let mut indexer_result = nyaa_result.clone();
        indexer_result.indexer_id = Some(7);
        indexer_result.indexer_name = "nekoBT".to_string();

        // A permissive ctx, so the gate after the dedup rejects nothing.
        let aliases = vec!["Monogatari".to_string(), "Nisemonogatari".to_string()];
        let gate = GatePrecompute::build(&aliases);
        let preferred_groups: Vec<String> = Vec::new();
        let target = SearchTarget::Single;
        let seadex_hashes = std::collections::HashSet::new();
        let categories = vec!["1_2".to_string()];
        let ctx = InteractiveQueryCtx {
            phase: MatchPhase::Primary,
            aliases: &aliases,
            indexer_categories: &[],
            gate: &gate,
            preferred_groups: &preferred_groups,
            preferred_resolution: "1080p",
            target: &target,
            expected_season: 0,
            seadex_hashes: &seadex_hashes,
            restrict_user: "",
            prefer_revisions: true,
            prefer_subs: true,
            numbering: Numbering::relative(),
            own_reading: None,
            categories: &categories,
            indexers: &[],
            native_script_to_indexers: false,
            asked: nyaa::Asked::by_person(),
        };

        let mut seen: HashSet<String> = HashSet::new();
        let mut candidates: Vec<SearchResult> = Vec::new();

        apply_interactive_filter_and_push(nyaa_result, &ctx, &mut seen, &mut candidates);
        apply_interactive_filter_and_push(indexer_result, &ctx, &mut seen, &mut candidates);

        assert_eq!(
            candidates.len(),
            2,
            "Same infohash from Nyaa + nekoBT must produce two rows so the user \
             can pick a preferred source. A regression here would hide every \
             nekoBT-attributed row whose hash also lives on Nyaa."
        );
        assert!(
            candidates.iter().any(|c| c.indexer_name.is_empty()),
            "Nyaa-direct row (empty indexer_name) must be present"
        );
        assert!(
            candidates.iter().any(|c| c.indexer_name == "nekoBT"),
            "nekoBT-attributed row must be present"
        );
    }

    /// One source returning one hash twice (overlapping queries) is one
    /// row.
    #[tokio::test]
    async fn interactive_filter_still_dedups_within_a_single_source() {
        use std::collections::HashSet;
        let nyaa_result = SearchResult {
            usenet: None,
            match_provenance: None,
            title: "[Group] Nisemonogatari".to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders: 50,
            leechers: 0,
            downloads: 0,
            group: "Group".to_string(),
            resolution: "1080".to_string(),
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: true,
            is_trusted: true,
            score: 100,
            info_hash: "deadbeef".to_string(),
            score_breakdown: Vec::new(),
            upload_date: String::new(),
            indexer_id: None,
            indexer_name: String::new(),
        };

        let aliases = vec!["Nisemonogatari".to_string()];
        let gate = GatePrecompute::build(&aliases);
        let preferred_groups: Vec<String> = Vec::new();
        let target = SearchTarget::Single;
        let seadex_hashes = std::collections::HashSet::new();
        let categories = vec!["1_2".to_string()];
        let ctx = InteractiveQueryCtx {
            phase: MatchPhase::Primary,
            aliases: &aliases,
            indexer_categories: &[],
            gate: &gate,
            preferred_groups: &preferred_groups,
            preferred_resolution: "1080p",
            target: &target,
            expected_season: 0,
            seadex_hashes: &seadex_hashes,
            restrict_user: "",
            prefer_revisions: true,
            prefer_subs: true,
            numbering: Numbering::relative(),
            own_reading: None,
            categories: &categories,
            indexers: &[],
            native_script_to_indexers: false,
            asked: nyaa::Asked::by_person(),
        };

        let mut seen: HashSet<String> = HashSet::new();
        let mut candidates: Vec<SearchResult> = Vec::new();

        apply_interactive_filter_and_push(nyaa_result.clone(), &ctx, &mut seen, &mut candidates);
        apply_interactive_filter_and_push(nyaa_result, &ctx, &mut seen, &mut candidates);

        assert_eq!(
            candidates.len(),
            1,
            "Two Nyaa hits with identical infohash must collapse to one row \
             (otherwise alias-query overlap floods the candidate pool)"
        );
    }

    /// The same for a newznab indexer.
    #[tokio::test]
    async fn fan_out_newznab_indexer_results_carry_indexer_name() {
        use crate::services::indexers::torznab::TorznabIndexer;
        use std::sync::Arc;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"<?xml version="1.0"?>
<rss version="2.0">
<channel>
<item>
  <title>Test.Show.S01E01.WEB-DL</title>
  <guid>nzb-g1</guid>
  <enclosure url="http://server/nzb/abc" length="500000000" type="application/x-nzb"/>
  <torznab:attr name="size" value="500000000"/>
</item>
</channel>
</rss>"#,
            ))
            .mount(&server)
            .await;

        let row = crate::models::indexers::Indexer {
            id: 9,
            name: "NZBGeek".to_string(),
            kind: crate::models::indexers::KIND_NEWZNAB.to_string(),
            url: format!("{}/api", server.uri()),
            api_key: "k".to_string(),
            priority: 30,
            enabled: true,
            is_private_tracker: false,
            whole_torrents: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: Some(5),
            download_client_id: None,
            rss_enabled: false,
            rss_last_polled_at: None,
            rss_last_poll_error: String::new(),
            rss_last_item_count: 0,
            categories: String::new(),
            caps_json: String::new(),
            caps_refreshed_at: None,
            created_at: 0,
            updated_at: 0,
        };
        let indexer = TorznabIndexer::from_row_arc(&row).expect("indexer must build");
        let indexers: Vec<Arc<dyn crate::services::indexers::Indexer>> = vec![indexer];

        let results = fan_out_indexers_for_interactive(
            &["Test Show".to_string()],
            &indexers,
            &[],
            &SearchOptions::default(),
        )
        .await;
        assert_eq!(
            results.len(),
            1,
            "expected one result from the wiremock'd newznab"
        );
        assert_eq!(
            results[0].indexer_name, "NZBGeek",
            "newznab indexers must surface their name through the same plumbing as \
             torznab — the UI Indexer column needs to attribute usenet hits too"
        );
        assert_eq!(results[0].indexer_id, Some(9));
    }

    // ── detect_sibling_entries_in_pack ──────────────────────────────

    fn pinned_720p_web_tag(
        manual_override: bool,
    ) -> crate::models::episode_tags::EpisodeQualityTag {
        crate::models::episode_tags::EpisodeQualityTag {
            episode_number: 1,
            quality_tag: "WEB-720p".to_string(),
            release_title: "[Group] Show - 01 [WEB-DL 720p].mkv".to_string(),
            release_group: "Group".to_string(),
            state: "completed".to_string(),
            source: "Web".to_string(),
            resolution: "720p".to_string(),
            is_remux: false,
            is_bdmv: false,
            web_kind: "WEBDL".to_string(),
            classification_confidence: 1.0,
            needs_review: false,
            manual_override,
            classification_evidence: String::new(),
            classification_attempted_at: None,
            picked_by_ryokan: false,
            fell_short: Vec::new(),
            grabbed_release: true,
        }
    }

    fn dummy_720p_episode_file(episode_number: i32) -> media::EpisodeFile {
        media::EpisodeFile {
            filename: "[Group] Show - 01 [WEB-DL 720p].mkv".to_string(),
            episode_number,
            episode_last: episode_number,
            season_number: None,
            quality: "720p".to_string(),
            size_bytes: 0,
            size_display: String::new(),
            modified_secs: None,
            is_special: false,
        }
    }

    // A pinned (manual override) row is never an upgrade target: the
    // import would replace the pinned file with no tag write to show it.
    #[test]
    fn build_upgrade_targets_skips_manual_override_rows() {
        let file = dummy_720p_episode_file(1);
        let mut tags = std::collections::HashMap::new();
        tags.insert(1_i32, pinned_720p_web_tag(true));

        let targets = build_upgrade_targets(
            &[file],
            &[1],
            &source::UpgradePolicy::from_config(&Config::default()),
            &tags,
        );
        assert!(
            targets.is_empty(),
            "manual_override row should be skipped, got {} target(s)",
            targets.len()
        );
    }

    // Control for the test above: unpinned, the target is produced.
    #[test]
    fn build_upgrade_targets_yields_target_when_not_manual_override() {
        let file = dummy_720p_episode_file(1);
        let mut tags = std::collections::HashMap::new();
        tags.insert(1_i32, pinned_720p_web_tag(false));

        let targets = build_upgrade_targets(
            &[file],
            &[1],
            &source::UpgradePolicy::from_config(&Config::default()),
            &tags,
        );
        assert_eq!(targets.len(), 1, "auto-classified row should be upgraded");
    }

    // An upgrade already downloading is not searched for again.
    #[test]
    fn build_upgrade_targets_skips_slots_whose_tag_row_is_grabbed() {
        let file = dummy_720p_episode_file(1);
        let mut tag = pinned_720p_web_tag(false);
        tag.state = "grabbed".to_string();
        let mut tags = std::collections::HashMap::new();
        tags.insert(1_i32, tag);

        let targets = build_upgrade_targets(
            &[file],
            &[1],
            &source::UpgradePolicy::from_config(&Config::default()),
            &tags,
        );
        assert!(
            targets.is_empty(),
            "a grabbed slot is an upgrade in flight, got {} target(s)",
            targets.len()
        );
    }

    // A 2160p web file is a target only while the BluRay the cutoff asks for
    // may replace it, which is when Ryokan picked it.
    #[test]
    fn build_upgrade_targets_takes_a_file_above_the_cutoff_only_when_ryokan_picked_it() {
        for picked_by_ryokan in [true, false] {
            let mut tag = pinned_720p_web_tag(false);
            tag.release_title = "[Group] Show - 01 [WEB-DL 2160p].mkv".to_string();
            tag.resolution = "2160p".to_string();
            tag.picked_by_ryokan = picked_by_ryokan;
            let targets = build_upgrade_targets(
                &[dummy_720p_episode_file(1)],
                &[1],
                &source::UpgradePolicy::from_config(&Config::default()),
                &std::collections::HashMap::from([(1_i32, tag)]),
            );
            assert_eq!(targets.len(), usize::from(picked_by_ryokan));
        }
    }

    // ── Search override resolver + token append ──────────────────────

    fn series_with_overrides(tokens: &str, user: &str) -> crate::models::series::Series {
        crate::models::series::Series {
            is_adult: false,
            id: 1,
            anilist_id: 1,
            mal_id: None,
            title: String::new(),
            title_romaji: String::new(),
            title_english: String::new(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".to_string(),
            status: String::new(),
            episodes: None,
            season_year: None,
            end_year: None,
            folder_name: String::new(),
            monitor_mode: "future".to_string(),
            allow_upgrades: true,
            allow_pt_upgrades: false,
            custom_query_tokens: tokens.to_string(),
            restrict_to_uploader: user.to_string(),
            alternate_titles: String::new(),
            only_groups: String::new(),
            cumulative_prior_episodes: 0,
            cumulative_offset_source: String::new(),
            cumulative_offset_season: None,
            cumulative_offset_season_prior: None,
            episode_numbering: String::new(),
            monitor_mode_manual_override: false,
            user_score: None,
            added_at: String::new(),
        }
    }

    fn cfg_with_defaults(tokens: &str, user: &str) -> Config {
        Config {
            default_custom_query_tokens: tokens.to_string(),
            default_restrict_to_uploader: user.to_string(),
            ..Config::default()
        }
    }

    #[test]
    fn resolve_overrides_per_series_wins_over_global() {
        let series = series_with_overrides("bd 1080p", "SubsPlease");
        let cfg = cfg_with_defaults("web 720p", "Erai-raws");
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(ctx.custom_tokens, "bd 1080p");
        assert_eq!(ctx.restrict_user, "SubsPlease");
    }

    #[test]
    fn resolve_overrides_falls_back_to_global_when_series_blank() {
        let series = series_with_overrides("", "");
        let cfg = cfg_with_defaults("web 720p", "Erai-raws");
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(ctx.custom_tokens, "web 720p");
        assert_eq!(ctx.restrict_user, "Erai-raws");
    }

    #[test]
    fn resolve_overrides_per_field_independent_fallback() {
        // One field set, the other blank: blank inherits, set wins.
        let series = series_with_overrides("", "SubsPlease");
        let cfg = cfg_with_defaults("web 720p", "Erai-raws");
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(
            ctx.custom_tokens, "web 720p",
            "blank field should inherit global"
        );
        assert_eq!(
            ctx.restrict_user, "SubsPlease",
            "set field should beat global"
        );
    }

    #[test]
    fn resolve_overrides_surfaces_absolute_offset_from_series_row() {
        let mut series = series_with_overrides("", "");
        series.cumulative_prior_episodes = 47; // e.g. JJK S3 = S1(24) + S2(23)
        let cfg = cfg_with_defaults("", "");
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(ctx.numbering, Numbering::either(47));
        assert_eq!(ctx.franchise_offset, 47);
    }

    #[test]
    fn resolve_overrides_reads_a_split_part_absolute_only() {
        // Steel Ball Run 2nd - 3rd STAGE: offset 1 from its split.
        // One reading, its absolute number queried, no franchise pass.
        let mut series = series_with_overrides("", "");
        series.cumulative_prior_episodes = 1;
        series.cumulative_offset_source = "split".to_string();
        let cfg = cfg_with_defaults("", "");
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(ctx.numbering.reading, numbering::Reading::Absolute);
        assert_eq!(ctx.franchise_offset, 0);
        assert!(matches!(
            query_target(ctx.numbering, &SearchTarget::Episode(6)),
            SearchTarget::Episode(7)
        ));
        // AniList numbering on a TV sequel turns the franchise pass off.
        series.cumulative_prior_episodes = 47;
        series.cumulative_offset_source = "walk".to_string();
        series.episode_numbering = "anilist".to_string();
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(ctx.numbering.reading, numbering::Reading::Relative);
        assert_eq!(ctx.franchise_offset, 0);
        // Absolute numbering keeps it, and queries the absolute number.
        series.episode_numbering = "absolute".to_string();
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(ctx.franchise_offset, 47);
        assert!(matches!(
            query_target(ctx.numbering, &SearchTarget::Episode(5)),
            SearchTarget::Episode(52)
        ));
    }

    #[test]
    fn resolve_overrides_negative_offset_clamped_to_zero() {
        // A bad stored offset must not produce negative episode numbers.
        let mut series = series_with_overrides("", "");
        series.cumulative_prior_episodes = -5;
        let cfg = cfg_with_defaults("", "");
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(ctx.numbering, Numbering::relative());
        assert_eq!(ctx.franchise_offset, 0);
    }

    #[test]
    fn append_tokens_is_noop_when_empty() {
        let qs = vec!["Frieren 01".to_string(), "Frieren - 01".to_string()];
        assert_eq!(append_custom_tokens(qs.clone(), ""), qs);
        assert_eq!(append_custom_tokens(qs.clone(), "   "), qs);
    }

    #[test]
    fn append_tokens_adds_to_each_query() {
        let qs = vec!["Frieren 01".to_string(), "Frieren - 01".to_string()];
        let out = append_custom_tokens(qs, "bd 1080p");
        assert_eq!(
            out,
            vec![
                "Frieren 01 bd 1080p".to_string(),
                "Frieren - 01 bd 1080p".to_string(),
            ]
        );
    }

    // ── Collapsed query variants ────

    #[test]
    fn build_queries_full_mode_emits_four_episode_variants() {
        // Each variant covers uploaders with another padding or separator.
        let aliases = vec!["Frieren".to_string()];
        let out = build_queries_from_aliases(&aliases, &SearchTarget::Episode(9), false);
        assert_eq!(
            out.len(),
            4,
            "full-sweep episode target should emit 4 per alias, got {out:?}"
        );
        assert!(out.contains(&"Frieren 9".to_string()));
        assert!(out.contains(&"Frieren - 09".to_string()));
        assert!(out.contains(&"Frieren 09".to_string()));
        assert!(out.contains(&"\"Frieren\" 09".to_string()));
    }

    /// `Show - 05` and `Show 05` reach Nyaa as one search once its
    /// client drops the lone `-`, so the Nyaa half sends one of them.
    #[test]
    fn nyaa_queries_hold_no_two_that_ask_the_same_search() {
        let canonical = vec!["Frieren".to_string(), "Sousou no Frieren".to_string()];
        let variants = vec!["Frieren 2nd Season".to_string()];
        for ep in [5, 12] {
            let target = SearchTarget::Episode(ep);
            let built = build_queries_mixed(&canonical, &variants, &target, false);
            assert!(built.contains(&format!("Frieren - {ep:02}")), "{built:?}");
            assert!(built.contains(&format!("Frieren {ep:02}")), "{built:?}");

            let sent = unique_nyaa_queries(&built);
            let keys: Vec<String> = sent.iter().map(|q| nyaa::query_key(q)).collect();
            let distinct: HashSet<&String> = keys.iter().collect();
            assert_eq!(distinct.len(), keys.len(), "duplicate at Nyaa: {sent:?}");
            // Nothing the built list asks is lost: every key is sent.
            let all: HashSet<String> = built.iter().map(|q| nyaa::query_key(q)).collect();
            assert_eq!(distinct.len(), all.len());
            assert!(sent.len() < built.len(), "the `- NN` form was dropped");
            // Of a pair, the one Nyaa is sent as written goes.
            assert!(sent.contains(&&format!("Frieren {ep:02}")), "{sent:?}");
            assert!(!sent.contains(&&format!("Frieren - {ep:02}")), "{sent:?}");
            // A quoted phrase is a different search and stays.
            assert!(sent.contains(&&format!("\"Frieren\" {ep:02}")), "{sent:?}");
        }
    }

    /// Native titles (Solo Leveling's has an English subtitle in it, and
    /// is more Latin than not by letters) and mostly non-Latin synonyms
    /// are native-script queries; a romaji or English title with a Greek
    /// letter or a macron, or one with no letters, is not.
    #[test]
    fn native_script_queries_are_told_from_romaji_and_english_ones() {
        for query in [
            "進撃の巨人 05",
            "Re:ゼロから始める異世界生活 4th season bluray",
            "俺だけレベルアップな件 Season 2 -Arise from the Shadow- 01",
            "\"나 혼자만 레벨업\" 01",
            "สตีล บอล รัน 12",
            "Моб Психо 100 III",
        ] {
            assert!(native_script_query(query), "{query}");
        }
        for query in [
            "Kidou Senshi Ζ Gundam 05",
            "Saiki Kusuo no Ψ-nan 2 bluray",
            "Steins;Gate 0: 23β -Divide by Zero- 01",
            "Hōseki no Kuni - 05",
            "SPY×FAMILY 05",
            "86 05",
        ] {
            assert!(!native_script_query(query), "{query}");
        }
    }

    #[test]
    fn build_queries_collapsed_mode_emits_one_episode_variant() {
        let aliases = vec!["Frieren".to_string()];
        let out = build_queries_from_aliases(&aliases, &SearchTarget::Episode(9), true);
        assert_eq!(out, vec!["Frieren 09".to_string()]);
    }

    #[test]
    fn build_queries_collapsed_mode_emits_one_single_variant() {
        let aliases = vec!["Jujutsu Kaisen 0".to_string()];
        let out = build_queries_from_aliases(&aliases, &SearchTarget::Single, true);
        assert_eq!(out, vec!["Jujutsu Kaisen 0".to_string()]);
    }

    #[test]
    fn build_queries_collapsed_scales_with_alias_count() {
        // One per alias, after a case-insensitive dedupe.
        let aliases = vec![
            "Jujutsu Kaisen".to_string(),
            "JUJUTSU KAISEN".to_string(),
            "呪術廻戦".to_string(),
        ];
        let out = build_queries_from_aliases(&aliases, &SearchTarget::Episode(56), true);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|q| q.ends_with(" 56")));
    }

    // ─── Pure helpers ───────────────────

    fn detail(id: i64, romaji: &str, english: &str, native: &str) -> AnimeDetail {
        AnimeDetail {
            is_adult: false,
            id,
            id_mal: None,
            title_romaji: romaji.into(),
            title_english: english.into(),
            title_native: native.into(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: "Finished".into(),
            episodes: Some(12),
            duration: Some(24),
            season: String::new(),
            season_year: Some(2024),
            end_year: Some(2024),
            description: String::new(),
            genres: vec![],
            average_score: None,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode: None,
            next_airing_at: None,
            synonyms: vec![],
            streaming_episodes: vec![],
            relations: vec![],
        }
    }

    fn related_anime(
        relation: &str,
        romaji: &str,
        english: &str,
    ) -> crate::services::anilist::RelatedEntry {
        crate::services::anilist::RelatedEntry {
            id: 1,
            id_mal: None,
            title_romaji: romaji.into(),
            title_english: english.into(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: None,
            relation_type: relation.into(),
            season_year: None,
            media_type: "ANIME".into(),
        }
    }

    /// AniList 170068 as the demo cached it.
    fn frieren_minis() -> AnimeDetail {
        let mut d = detail(
            170068,
            "Sousou no Frieren: ●● no Mahou",
            "",
            "葬送のフリーレン ～●●の魔法～",
        );
        d.format = "ONA".into();
        d.synonyms = vec![
            "Sousou no Frieren Mini Anime".into(),
            "Frieren: Beyond Journey’s End Mini Anime".into(),
            "Sousou no Frieren Marumaru no Mahou".into(),
            "Frieren: Beyond Journey's End: Magic of ??".into(),
        ];
        d.relations = vec![
            related_anime(
                "PARENT",
                "Sousou no Frieren",
                "Frieren: Beyond Journey’s End",
            ),
            related_anime("SEQUEL", "Sousou no Frieren: ●● no Mahou Part 2", ""),
        ];
        d
    }

    #[test]
    fn extended_aliases_skip_a_head_that_is_a_related_title() {
        let extended = collect_extended_aliases(&frieren_minis());
        for parent in ["Sousou no Frieren", "Beyond Journey's End", "Frieren"] {
            assert!(
                !extended.iter().any(|a| a.eq_ignore_ascii_case(parent)),
                "{parent} names the parent series: {extended:?}"
            );
        }
        // The minis' own subtitle survives.
        assert!(extended.iter().any(|a| a == "●● no Mahou"), "{extended:?}");
    }

    #[test]
    fn the_parent_batch_matches_no_alias_of_the_minis_verbatim() {
        // The grab that went wrong: the extended pass matched the
        // parent's BD batch on "Sousou no Frieren", its trailing words.
        // This season batch ends the same way.
        let release = normalize_title(
            "[LostYears] Frieren: Beyond Journey’s End Season 1 v2 (WEBRip 1080p HEVC 10-bit Opus) [Dual Audio] | Sousou no Frieren",
        );
        let detail = frieren_minis();
        let aliases: Vec<String> = collect_aliases(&detail)
            .into_iter()
            .chain(collect_extended_aliases(&detail))
            .collect();
        for alias in &aliases {
            let normalized = normalize_title(alias);
            assert!(
                normalized.is_empty() || !release.contains(&normalized),
                "{alias} matches the parent's batch"
            );
        }
    }

    #[test]
    fn a_synonym_that_is_a_related_title_is_not_an_alias() {
        let mut d = frieren_minis();
        d.synonyms.push("Frieren: Beyond Journey's End".into());
        let extended = collect_extended_aliases(&d);
        assert!(
            !extended
                .iter()
                .any(|a| normalize_title(a) == "frieren beyond journey s end"),
            "{extended:?}"
        );
    }

    #[test]
    fn a_head_no_related_entry_is_titled_stays() {
        let mut d = detail(
            108465,
            "Mushoku Tensei: Isekai Ittara Honki Dasu",
            "Mushoku Tensei: Jobless Reincarnation",
            "",
        );
        d.relations = vec![
            related_anime(
                "SEQUEL",
                "Mushoku Tensei: Isekai Ittara Honki Dasu Part 2",
                "",
            ),
            related_anime("SEQUEL", "Mushoku Tensei II: Isekai Ittara Honki Dasu", ""),
        ];
        let extended = collect_extended_aliases(&d);
        assert!(
            extended.iter().any(|a| a == "Mushoku Tensei"),
            "{extended:?}"
        );
    }

    /// AniList 210482 and its relations as AniList answered on
    /// 2026-10-31. The 1st STAGE is its PREQUEL; the manga
    /// is an ADAPTATION, which is no anime relation.
    fn steel_ball_run_stage_2() -> AnimeDetail {
        let mut d = detail(
            210482,
            "JoJo no Kimyou na Bouken: Steel Ball Run - 2nd & 3rd STAGE",
            "STEEL BALL RUN JoJo's Bizarre Adventure 2nd - 3rd STAGE",
            "ジョジョの奇妙な冒険 スティール・ボール・ラン 2nd＆3rd STAGE",
        );
        d.format = "ONA".into();
        d.episodes = Some(11);
        d.synonyms = vec![
            "JoJo's Bizarre Adventure: Part 7\u{2013}Steel Ball Run".into(),
            "SBR".into(),
        ];
        let mut stage_1 = related_anime(
            "PREQUEL",
            "JoJo no Kimyou na Bouken: Steel Ball Run - 1st STAGE",
            "STEEL BALL RUN JoJo's Bizarre Adventure 1st STAGE",
        );
        stage_1.id = 190327;
        stage_1.format = "ONA".into();
        let mut manga = related_anime(
            "ADAPTATION",
            "JoJo no Kimyou na Bouken: Steel Ball Run",
            "JoJo's Bizarre Adventure: Part 7\u{2013}Steel Ball Run",
        );
        manga.id = 31706;
        manga.format = "MANGA".into();
        manga.media_type = "MANGA".into();
        d.relations = vec![stage_1, manga];
        d
    }

    #[test]
    fn a_number_is_a_later_episode_unless_it_is_the_films_place_in_a_set() {
        const PART_7: &str = "JoJo's Bizarre Adventure: Part 7\u{2013}Steel Ball Run";
        for (name, title, later) in [
            (
                "Steel Ball Run",
                "[Group] Steel Ball Run - 05 [1080p]",
                true,
            ),
            (
                "Steel Ball Run",
                "[Group] Steel Ball Run - 01 [1080p]",
                false,
            ),
            (
                "Steel Ball Run",
                "[Group] Steel Ball Run - S07E03 [1080p]",
                true,
            ),
            // The name's own number is not the episode's.
            (
                PART_7,
                "[Group] JoJo's Bizarre Adventure Part 7 - Steel Ball Run - 07 [1080p]",
                true,
            ),
            (
                "Mujun Rasen",
                "[Group] Kara no Kyoukai 5 - Mujun Rasen [BD 1080p]",
                false,
            ),
            (
                "Mujun Rasen",
                "[Group] Kara no Kyoukai - 05 - Mujun Rasen [BD 1080p FLAC 5.1]",
                false,
            ),
            (
                "Kara no Kyoukai - 05",
                "[Group] Kara no Kyoukai - 05 [BD 1080p]",
                false,
            ),
            (
                "Kara no Kyoukai",
                "[Group] Kara no Kyoukai - 05 [BD 1080p]",
                true,
            ),
            (
                "Valentine's of Crystal Polymorphism",
                "[Arid] Steins;Gate 0 - 24 - Valentine`s of Crystal Polymorphism - Bittersweet Intermedio",
                false,
            ),
            // A season's episode, or a range, is the show's wherever it stands.
            (
                "Kusuriya no Hitorigoto",
                "[LostYears] The Apothecary Diaries - S01E23 (WEB 1080p x264 E-AC-3 AAC) [Dual-Audio] | Kusuriya no Hitorigoto",
                true,
            ),
            (
                "One Piece",
                "0051-0090 One Piece (Kaizoku Fansubs) BATCH",
                true,
            ),
        ] {
            let film = AnimeDetail {
                format: "MOVIE".into(),
                episodes: Some(1),
                ..detail(1, name, "", "")
            };
            let gate = GatePrecompute::build(&[name.to_string()]).with_whole_entry(Some(
                std::sync::Arc::new(rss::WholeEntry::for_tests(&film, None, &[])),
            ));
            assert_eq!(
                gate.names_a_later_episode(title, name, &SearchTarget::Single)
                    .is_some(),
                later,
                "{name:?} in {title}"
            );
        }
    }

    /// AniList titles and relations: the entry's romaji title, its other
    /// titles, its relations, the pieces that name it and the ones that
    /// don't.
    #[test]
    fn a_single_release_is_not_searched_by_a_piece_that_leaves_the_entry_out() {
        type Relation = (&'static str, &'static str, &'static str);
        type Case = (
            &'static str,
            &'static [&'static str],
            &'static [Relation],
            &'static [&'static str],
            &'static [&'static str],
        );
        let cases: &[Case] = &[
            (
                "Meitantei Conan: Conan vs. Kid - Shikkoku no Sniper",
                &["Detective Conan: Conan vs. Kid - Jet Black Sniper"],
                &[("PARENT", "Meitantei Conan", "Case Closed")],
                &["Shikkoku no Sniper"],
                &["Conan vs. Kid", "Detective Conan"],
            ),
            (
                "Dragon Ball Z: The Real 4-D at Super Tenkaichi Budokai",
                &[],
                &[("PARENT", "Dragon Ball Super", "Dragon Ball Super")],
                &["The Real 4-D at Super Tenkaichi Budokai"],
                &["Dragon Ball Z"],
            ),
            (
                "Kusuriya no Hitorigoto: Bouhi no Hihou",
                &[
                    "The Apothecary Diaries Movie",
                    "The Apothecary Diaries: The Late Lady\u{2019}s Treasure",
                ],
                &[],
                &["Bouhi no Hihou", "The Apothecary Diaries Movie"],
                &["Kusuriya no Hitorigoto", "The Apothecary Diaries"],
            ),
            // A piece with no word of its own.
            (
                "Uchuu no Tabibito",
                &["Space Travelers: The Animation"],
                &[],
                &["Space Travelers"],
                &["The Animation"],
            ),
            // Chapter 4 has the piece too, and "Love is War" is every
            // earlier season's.
            (
                "Princess Principal: Crown Handler - Chapter 5",
                &[],
                &[(
                    "PREQUEL",
                    "Princess Principal: Crown Handler - Chapter 4",
                    "",
                )],
                &[],
                &["Crown Handler"],
            ),
            (
                "Kaguya-sama wa Kokurasetai: Kanketsu-hen",
                &["Kaguya-sama: Love is War - Final Chapter"],
                &[(
                    "PREQUEL",
                    "Kaguya-sama wa Kokurasetai: Otona e no Kaidan",
                    "Kaguya-sama: Love Is War -Stairway to Adulthood-",
                )],
                &[],
                &["Love is War"],
            ),
            // Only a later entry has the piece too, or an earlier one whose
            // title goes on from it.
            (
                "JoJo no Kimyou na Bouken: Steel Ball Run - 1st STAGE",
                &[],
                &[
                    (
                        "PREQUEL",
                        "JoJo no Kimyou na Bouken: Stone Ocean Part 2",
                        "",
                    ),
                    (
                        "SEQUEL",
                        "JoJo no Kimyou na Bouken: Steel Ball Run - 2nd & 3rd STAGE",
                        "",
                    ),
                ],
                &["Steel Ball Run"],
                &["JoJo no Kimyou na Bouken"],
            ),
            (
                "ONE PIECE FILM: STRONG WORLD",
                &[],
                &[("PREQUEL", "ONE PIECE FILM: STRONG WORLD - EPISODE:0", "")],
                &["STRONG WORLD"],
                &[],
            ),
            // The film cut from a series has the series' subtitle, and the
            // show's name still leaves it out.
            (
                "Uma Musume: Pretty Derby - ROAD TO THE TOP Movie",
                &[
                    "Uma Musume: Pretty Derby RTTT",
                    "Umamusume: Pretty Derby - Road to the Top Theatrical Cut",
                ],
                &[(
                    "ALTERNATIVE",
                    "Uma Musume: Pretty Derby - ROAD TO THE TOP",
                    "Umamusume: Pretty Derby - Road to the Top",
                )],
                &["Uma Musume: Pretty Derby RTTT"],
                &["Uma Musume", "Pretty Derby"],
            ),
            (
                "Soukyuu no Fafner: Dead Aggressor - THE BEYOND",
                &[],
                &[
                    ("PREQUEL", "Soukyuu no Fafner: EXODUS 2", "Fafner Exodus 2"),
                    (
                        "SEQUEL",
                        "Soukyuu no Fafner: Dead Aggressor - THE BEYOND Part 2",
                        "Fafner THE BEYOND Part 2",
                    ),
                ],
                &[],
                &["Dead Aggressor"],
            ),
            // Every part of the set is titled "das Finale".
            (
                "Girls und Panzer: Saishuushou 1",
                &["Girls und Panzer das Finale: Part 1"],
                &[(
                    "SEQUEL",
                    "Girls und Panzer: Saishuushou 2",
                    "Girls und Panzer das Finale: Part 2",
                )],
                &[],
                &["Girls und Panzer das Finale"],
            ),
            // One word of its own, and another show is "B: The Beginning".
            (
                "TIGER & BUNNY: The Beginning",
                &[],
                &[("ALTERNATIVE", "TIGER & BUNNY", "Tiger & Bunny")],
                &[],
                &["The Beginning"],
            ),
            // A marker is all that sets the film apart from the show.
            (
                "Uchuu Senkan Yamato: Kanketsu-hen",
                &["Space Battleship Yamato - Final Chapter", "Final Yamato"],
                &[(
                    "PREQUEL",
                    "Uchuu Senkan Yamato III",
                    "Star Blazers: The Bolar Wars",
                )],
                &["Final Yamato"],
                &["Space Battleship Yamato", "Uchuu Senkan Yamato"],
            ),
            // A synonym ends on the show's name, which the season before
            // has with its number.
            (
                "Saishuu Gakushou Hibike! Euphonium - Zenpen",
                &[
                    "Sound! Euphonium, The Final Movie Part 1",
                    "Final Movement: Sound! Euphonium",
                ],
                &[("PREQUEL", "Hibike! Euphonium 3", "Sound! Euphonium 3")],
                &["Final Movement: Sound! Euphonium"],
                &["Sound! Euphonium"],
            ),
            // The number tells the films of the set apart.
            (
                "PSYCHO-PASS Sinners of the System Case 1: Tsumi to Batsu",
                &[],
                &[(
                    "SEQUEL",
                    "PSYCHO-PASS Sinners of the System Case 2: First Guardian",
                    "",
                )],
                &["PSYCHO-PASS Sinners of the System Case 1"],
                &[],
            ),
        ];
        for (romaji, synonyms, relations, kept, dropped) in cases {
            let mut entry = detail(1, romaji, "", "");
            entry.synonyms = synonyms.iter().map(|s| s.to_string()).collect();
            entry.relations = relations
                .iter()
                .map(|(relation, romaji, english)| related_anime(relation, romaji, english))
                .collect();
            let single = collect_extended_aliases_for_single(&entry);
            for piece in *kept {
                assert!(single.iter().any(|a| a == piece), "{piece}: {single:?}");
            }
            for piece in *dropped {
                assert!(!single.iter().any(|a| a == piece), "{piece}: {single:?}");
            }
            // It only ever leaves names out.
            let all = collect_extended_aliases(&entry);
            assert!(single.iter().all(|a| all.contains(a)), "{romaji}");
        }
    }

    #[test]
    fn a_franchise_name_is_no_alias_of_a_later_entry() {
        // "JoJo no Kimyou na Bouken" (the head of a synonym) would match
        // the 2012 series' "01-03" pack verbatim for Steel Ball Run's
        // episode 1.
        let d = steel_ball_run_stage_2();
        let heads = franchise_names(&d);
        for head in ["JoJo no Kimyou na Bouken", "JoJo's Bizarre Adventure"] {
            assert!(heads.iter().any(|h| h == head), "{heads:?}");
        }
        let extended = collect_extended_aliases(&d);
        for head in &heads {
            assert!(!extended.contains(head), "{head}: {extended:?}");
        }
        // The synonym and the subtitle still are aliases.
        for own in [
            "JoJo's Bizarre Adventure: Part 7\u{2013}Steel Ball Run",
            "Steel Ball Run",
        ] {
            assert!(extended.iter().any(|a| a == own), "{own}: {extended:?}");
        }

        let aliases: Vec<String> = collect_aliases(&d).into_iter().chain(extended).collect();
        // The extended pass's gate: the franchise names are anchors.
        let precompute =
            GatePrecompute::build_with_anchors(&aliases, &heads).with_series_format(&d.format);
        let season = infer_season_from_detail(&d);
        let gate = |title: &str, ep: i32| {
            matches_target(
                title,
                &aliases,
                &precompute,
                &SearchTarget::Episode(ep),
                season,
                true,
                0,
            )
        };
        // The number right after the franchise is the episode, and the
        // title names nothing but the series.
        let some_stuffs =
            "[Some-Stuffs] Steel Ball Run - JoJo's Bizarre Adventure 02 (1080p) [34ED0FF1]";
        assert!(gate(some_stuffs, 2));
        assert!(!gate(some_stuffs, 1));
        assert!(!names_more_than_the_series(some_stuffs, &aliases));
        for (other, ep) in [
            (
                "[RH] JoJo no Kimyou na Bouken - 01-03 (JoJo's Bizarre Adventure) [Dual Audio] [BDRip] [Hi10] [1080p] [FLAC]",
                1,
            ),
            (
                "[Windstorm] JoJo's Bizarre Adventure - S01E01 (BD 1080p HEVC x265 10-bit FLAC) [Dual Audio] [Multi Subs]",
                1,
            ),
            (
                "[RH] JoJo no Kimyou na Bouken - 04-06 (JoJo's Bizarre Adventure) [Dual Audio] [BDRip] [Hi10] [1080p] [FLAC]",
                6,
            ),
            (
                "[Hirune] JoJo's Bizarre Adventure - Diamond's Unbreakable - 06 [BD 1080p]",
                6,
            ),
            (
                "[YYDF]_JoJo_no_Kimyou_na_Bouken_01-06_[BD][1280x720][PT-BR]",
                6,
            ),
        ] {
            assert!(!gate(other, ep), "another part of JoJo: {other}");
        }
        assert!(gate(
            "[Erai-raws] JoJo no Kimyou na Bouken: Steel Ball Run - 06 [1080p NF WEBRip HEVC AAC][MultiSub][01519664]",
            6
        ));
    }

    #[test]
    fn the_first_stage_has_the_franchise_names_too() {
        // AniList 190327: its PREQUEL is Stone Ocean Part 2.
        let mut d = detail(
            190327,
            "JoJo no Kimyou na Bouken: Steel Ball Run - 1st STAGE",
            "STEEL BALL RUN JoJo's Bizarre Adventure 1st STAGE",
            "",
        );
        d.format = "ONA".into();
        d.synonyms = vec!["JoJo's Bizarre Adventure: Part 7\u{2013}Steel Ball Run".into()];
        let mut stone_ocean = related_anime(
            "PREQUEL",
            "JoJo no Kimyou na Bouken: Stone Ocean Part 2",
            "JoJo's Bizarre Adventure: STONE OCEAN Part 2",
        );
        stone_ocean.format = "ONA".into();
        d.relations = vec![stone_ocean];
        let heads = franchise_names(&d);
        for head in ["JoJo no Kimyou na Bouken", "JoJo's Bizarre Adventure"] {
            assert!(heads.iter().any(|h| h == head), "{heads:?}");
        }
    }

    /// MAL 61469 as Tenrai answered on 2026-10-31, mapped the way the
    /// Jikan fallback maps it (no synonyms, anime relations only): the
    /// subtitle comes first and the franchise second.
    fn steel_ball_run_mal(prequel_english: &str, relation: &str) -> AnimeDetail {
        let mut d = detail(
            -61469,
            "Steel Ball Run: JoJo no Kimyou na Bouken",
            "Steel Ball Run: JoJo's Bizarre Adventure",
            "スティール・ボール・ラン ジョジョの奇妙な冒険",
        );
        d.id_mal = Some(61469);
        d.format = "ONA".into();
        d.episodes = None;
        let mut stone_ocean = related_anime(
            relation,
            "JoJo no Kimyou na Bouken Part 6: Stone Ocean Part 3",
            prequel_english,
        );
        stone_ocean.id = -53273;
        stone_ocean.format = "ONA".into();
        d.relations = vec![stone_ocean];
        d
    }

    #[test]
    fn mal_titles_put_the_franchise_second_and_it_is_still_found() {
        // Taking the first segment as the franchise would drop "Steel
        // Ball Run" and keep "JoJo no Kimyou na Bouken" for a MAL detail.
        for d in [
            steel_ball_run_mal("JoJo's Bizarre Adventure: Stone Ocean Part 3", "PREQUEL"),
            // A relation card that came back without its English title.
            steel_ball_run_mal("", "PREQUEL"),
            // MAL's parent relation.
            steel_ball_run_mal("", "PARENT_STORY"),
        ] {
            let names = franchise_names(&d);
            let mut sorted = names.clone();
            sorted.sort();
            assert_eq!(
                sorted,
                ["JoJo no Kimyou na Bouken", "JoJo's Bizarre Adventure"],
                "{:?}",
                d.relations
            );
            let extended = collect_extended_aliases(&d);
            assert!(
                extended.iter().any(|a| a == "Steel Ball Run"),
                "{extended:?}"
            );
            for name in &names {
                assert!(!extended.contains(name), "{name}: {extended:?}");
            }

            let aliases: Vec<String> = collect_aliases(&d).into_iter().chain(extended).collect();
            let precompute = GatePrecompute::build(&aliases).with_series_format(&d.format);
            let gate = |title: &str, ep: i32| {
                matches_target(
                    title,
                    &aliases,
                    &precompute,
                    &SearchTarget::Episode(ep),
                    0,
                    true,
                    0,
                )
            };
            assert!(!gate(
                "[RH] JoJo no Kimyou na Bouken - 01-03 (JoJo's Bizarre Adventure) [Dual Audio] [BDRip] [Hi10] [1080p] [FLAC]",
                1
            ));
            assert!(!gate(
                "[Windstorm] JoJo's Bizarre Adventure - S01E01 (BD 1080p HEVC x265 10-bit FLAC) [Dual Audio] [Multi Subs]",
                1
            ));
            assert!(gate(
                "[Erai-raws] JoJo no Kimyou na Bouken: Steel Ball Run - 06 [1080p NF WEBRip HEVC AAC][MultiSub][01519664]",
                6
            ));
        }
    }

    #[test]
    fn a_subtitle_shared_with_a_split_prequel_is_the_entry_name() {
        // AniList's 1st STAGE carries "Steel Ball Run" too, after the
        // franchise; it is the entry's own name, never a franchise name.
        let names = franchise_names(&steel_ball_run_stage_2());
        assert!(!names.iter().any(|n| n == "Steel Ball Run"), "{names:?}");
    }

    #[test]
    fn entry_name_segments_are_the_primary_titles_minus_the_franchise() {
        let d = steel_ball_run_stage_2();
        let segments = entry_name_segments(&d);
        assert!(
            segments.iter().any(|s| s == "Steel Ball Run"),
            "{segments:?}"
        );
        assert!(
            segments.iter().any(|s| s == "2nd & 3rd STAGE"),
            "{segments:?}"
        );
        // Never the franchise's name, and never a segment of a synonym:
        // "Part 7" is one only in "JoJo's Bizarre Adventure: Part
        // 7–Steel Ball Run".
        for name in franchise_names(&d) {
            assert!(!segments.contains(&name), "{name}: {segments:?}");
        }
        assert!(!segments.iter().any(|s| s == "Part 7"), "{segments:?}");
        // Each once, though the romaji and English titles both hold it.
        let mut deduped = segments.clone();
        deduped.sort();
        deduped.dedup();
        assert_eq!(deduped.len(), segments.len(), "{segments:?}");

        // A title with no delimiter has no segments.
        let plain = detail(1, "Cowboy Bebop", "Cowboy Bebop", "");
        assert!(entry_name_segments(&plain).is_empty());
    }

    #[test]
    fn a_franchise_root_has_no_franchise_names() {
        // Mushoku Tensei's first cour has no PREQUEL: its head is its
        // own short name.
        let mut d = detail(
            108465,
            "Mushoku Tensei: Isekai Ittara Honki Dasu",
            "Mushoku Tensei: Jobless Reincarnation",
            "",
        );
        d.relations = vec![related_anime(
            "SEQUEL",
            "Mushoku Tensei: Isekai Ittara Honki Dasu Part 2",
            "",
        )];
        assert!(franchise_names(&d).is_empty());

        // The second cour's head names the franchise.
        let mut cour_2 = detail(
            127720,
            "Mushoku Tensei: Isekai Ittara Honki Dasu Part 2",
            "Mushoku Tensei: Jobless Reincarnation Cour 2",
            "",
        );
        cour_2.relations = vec![related_anime(
            "PREQUEL",
            "Mushoku Tensei: Isekai Ittara Honki Dasu",
            "Mushoku Tensei: Jobless Reincarnation",
        )];
        assert_eq!(franchise_names(&cour_2), ["Mushoku Tensei"]);
        assert!(
            !collect_extended_aliases(&cour_2)
                .iter()
                .any(|a| a == "Mushoku Tensei")
        );
    }

    #[test]
    fn a_segment_that_is_the_series_own_title_is_not_a_franchise_name() {
        // A sequel carrying the head as a synonym of its own answers
        // to it.
        let mut d = steel_ball_run_stage_2();
        d.synonyms.push("JoJo's Bizarre Adventure".into());
        let heads = franchise_names(&d);
        assert!(
            !heads.iter().any(|h| h == "JoJo's Bizarre Adventure"),
            "{heads:?}"
        );
    }

    /// The extended pass's automatic gate: a verbatim match on the
    /// series' aliases plus its extended ones, naming nothing more.
    fn extended_auto_gate(d: &AnimeDetail, title: &str, target: &SearchTarget) -> bool {
        let aliases: Vec<String> = collect_aliases(d)
            .into_iter()
            .chain(collect_extended_aliases(d))
            .collect();
        let precompute = GatePrecompute::build_with_anchors(&aliases, &franchise_names(d))
            .with_series_format(&d.format);
        classify_match(
            title,
            &aliases,
            &precompute,
            target,
            infer_season_from_detail(d),
            true,
            0,
        )
        .is_some_and(|m| m.kind == MatchKind::Verbatim)
            && !names_more_than_the_series(title, &aliases)
    }

    #[test]
    fn a_prequel_named_whole_is_the_franchise() {
        // AniList 112151 (titles as AniList answered on 2026-10-31). The
        // prequel is "Kimetsu no Yaiba"; the French synonym splits the
        // franchise into two segments, which made "Kimetsu no Yaiba" the
        // movie's own name and "Mugen Ressha-hen" the franchise.
        let mut d = detail(
            112151,
            "Kimetsu no Yaiba: Mugen Ressha-hen",
            "Demon Slayer -Kimetsu no Yaiba- The Movie: Mugen Train",
            "鬼滅の刃 無限列車編",
        );
        d.format = "MOVIE".into();
        d.episodes = Some(1);
        d.synonyms = vec![
            "KnY Movie".into(),
            "Demon Slayer: Mugen Treni".into(),
            "Demon Slayer: Kimetsu no Yaiba - Le film : Le train de l'Infini".into(),
        ];
        d.relations = vec![related_anime(
            "PREQUEL",
            "Kimetsu no Yaiba",
            "Demon Slayer: Kimetsu no Yaiba",
        )];
        let names = franchise_names(&d);
        assert!(names.iter().any(|n| n == "Kimetsu no Yaiba"), "{names:?}");
        assert!(!names.iter().any(|n| n == "Mugen Ressha-hen"), "{names:?}");
        let extended = collect_extended_aliases(&d);
        assert!(
            extended.iter().any(|a| a == "Mugen Ressha-hen"),
            "{extended:?}"
        );
        for title in [
            "[Lulu] Demon Slayer - Infinity Train [BD 1080p x264 FLAC][Dual-Audio] | Kimetsu no Yaiba Movie: Mugen Ressha-hen",
            "[Naruto-Kun.Hu] Kimetsu no Yaiba Movie (v2) - Mugen Ressha-hen [1080p].mkv.torrent",
        ] {
            assert!(
                extended_auto_gate(&d, title, &SearchTarget::Single),
                "{title}"
            );
        }
    }

    #[test]
    fn a_first_segment_with_a_word_of_its_own_names_the_entry() {
        // AniList 172463. Its prequels have no "3": "JUJUTSU KAISEN
        // Season 3" is the entry's own name, not the franchise's.
        let mut d = detail(
            172463,
            "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen",
            "JUJUTSU KAISEN Season 3: The Culling Game Part 1",
            "呪術廻戦 死滅回游 前編",
        );
        d.synonyms = vec!["Jujutsu Kaisen 3rd Season".into(), "JJK3".into()];
        d.relations = vec![
            related_anime(
                "PREQUEL",
                "Jujutsu Kaisen 2nd Season",
                "JUJUTSU KAISEN Season 2",
            ),
            related_anime(
                "PREQUEL",
                "Jujutsu Kaisen: Shibuya Jihen Tokubetsu Henshuu-ban × Shimetsu Kaiyuu Senkou Jouei",
                "JUJUTSU KAISEN: Execution -Shibuya Incident x The Culling Game Begins-",
            ),
        ];
        assert_eq!(franchise_names(&d), ["Jujutsu Kaisen"]);
        let extended = collect_extended_aliases(&d);
        assert!(
            extended.iter().any(|a| a == "JUJUTSU KAISEN Season 3"),
            "{extended:?}"
        );
        assert!(extended_auto_gate(
            &d,
            "[SonicMaster] Jujutsu Kaisen Season 3 01-03 (2026) [BD Remux 1080p AVC FLAC 2.0]",
            &SearchTarget::Episode(1)
        ));

        // AniList 21399: the numeral is the entry's.
        let mut kizu = detail(
            21399,
            "Kizumonogatari II: Nekketsu-hen",
            "Kizumonogatari Part 2: Nekketsu",
            "",
        );
        kizu.format = "MOVIE".into();
        kizu.synonyms = vec!["Wound Tale 2: Hot Blood".into()];
        kizu.relations = vec![related_anime(
            "PREQUEL",
            "Kizumonogatari I: Tekketsu-hen",
            "Kizumonogatari Part 1: Tekketsu",
        )];
        assert!(franchise_names(&kizu).is_empty());
    }

    #[test]
    fn a_tail_that_is_a_related_title_is_not_an_alias() {
        // Brotherhood's romaji ends in the 2003 series' English title:
        // tail segments are checked too, not only a head run.
        let mut d = detail(
            5114,
            "Hagane no Renkinjutsushi: FULLMETAL ALCHEMIST",
            "Fullmetal Alchemist: Brotherhood",
            "鋼の錬金術師 FULLMETAL ALCHEMIST",
        );
        d.relations = vec![related_anime(
            "ALTERNATIVE",
            "Hagane no Renkinjutsushi",
            "Fullmetal Alchemist",
        )];
        let extended = collect_extended_aliases(&d);
        for other in ["Fullmetal Alchemist", "Hagane no Renkinjutsushi"] {
            assert!(
                !extended.iter().any(|a| a.eq_ignore_ascii_case(other)),
                "{other} names the 2003 series: {extended:?}"
            );
        }
    }

    #[test]
    fn a_title_this_series_shares_with_a_related_entry_stays_an_alias() {
        // A remake carries its original's title, here as its English
        // title and as the tail of its romaji. The related-title filter
        // only ever drops extended aliases, so the series still answers
        // to it.
        let mut d = detail(
            9001,
            "Fruits Basket (2019): Fruits Basket",
            "Fruits Basket",
            "",
        );
        d.relations = vec![related_anime("ALTERNATIVE", "Fruits Basket", "")];
        let all: Vec<String> = collect_aliases(&d)
            .into_iter()
            .chain(collect_extended_aliases(&d))
            .collect();
        for own in ["Fruits Basket", "Fruits Basket (2019): Fruits Basket"] {
            assert!(all.iter().any(|a| a == own), "{own}: {all:?}");
        }
    }

    #[test]
    fn display_title_prefers_english_when_present() {
        let d = detail(
            1,
            "Sousou no Frieren",
            "Frieren: Beyond Journey's End",
            "葬送のフリーレン",
        );
        assert_eq!(display_title(&d), "Frieren: Beyond Journey's End");
    }

    #[test]
    fn display_title_falls_back_to_romaji_when_english_empty() {
        let d = detail(2, "Sousou no Frieren", "", "葬送のフリーレン");
        assert_eq!(display_title(&d), "Sousou no Frieren");
    }

    #[rstest::rstest]
    #[case::ep_target_relative(5, 5, 0, true)] // direct hit on relative number
    #[case::ep_target_absolute_offset(52, 5, 47, true)] // parsed=52 = target(5)+offset(47)
    #[case::ep_neither_relative_nor_absolute(99, 5, 0, false)] // no match
    #[case::offset_not_active_returns_false_for_absolute(52, 5, 0, false)] // offset=0 → no absolute branch
    fn episode_match_pins_target_and_absolute_branches(
        #[case] parsed_value: i32,
        #[case] target_ep: i32,
        #[case] absolute_offset: i32,
        #[case] expected: bool,
    ) {
        let mut parsed = HashSet::new();
        parsed.insert(parsed_value);
        assert_eq!(episode_match(&parsed, target_ep, absolute_offset), expected);
    }

    #[rstest::rstest]
    #[case::r480("480p", "480")]
    #[case::r576("576p", "576")]
    #[case::r720("720p", "720")]
    #[case::r1080("1080p", "1080")]
    #[case::r2160("2160p", "2160")]
    #[case::unknown_defaults_to_1080("garbage", "1080")]
    #[case::empty_defaults_to_1080("", "1080")]
    fn preferred_resolution_search_value_maps_each_band(
        #[case] preferred: &str,
        #[case] expected: &str,
    ) {
        let cfg = Config {
            preferred_resolution: preferred.into(),
            ..Default::default()
        };
        assert_eq!(preferred_resolution_search_value(&cfg), expected);
    }

    #[test]
    fn build_queries_mixed_returns_canonical_only_when_variants_empty() {
        let canonical = vec!["Show".to_string()];
        let variants: Vec<String> = vec![];
        let out = build_queries_mixed(&canonical, &variants, &SearchTarget::Episode(1), true);
        // collapsed=true with one alias and Episode(1) → one query.
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], "Show 01");
    }

    #[test]
    fn build_queries_mixed_includes_variant_queries_when_present() {
        // Variants run collapsed whatever the call site's flag.
        let canonical = vec!["Show".to_string()];
        let variants = vec!["Show 2".to_string()];
        let out = build_queries_mixed(&canonical, &variants, &SearchTarget::Single, false);
        // Canonical Single non-collapsed: bare + quoted = 2.
        // Variants collapsed=true: bare = 1.
        // Total = 3 (no overlap because the strings differ).
        assert_eq!(out.len(), 3, "got {out:?}");
        assert!(out.iter().any(|q| q == "Show"));
        assert!(out.iter().any(|q| q == "\"Show\""));
        assert!(out.iter().any(|q| q == "Show 2"));
    }

    /// A film's numeral is its place in the set. A season's or special's is
    /// the season, and the number behind the show's name is an episode of the
    /// first one. "Part 2" is the entry's own.
    #[test]
    fn a_numeral_gives_a_bare_number_only_to_a_film() {
        let numbered = |title: &str, format: &str, episodes| {
            let mut entry = detail(1, title, "", "");
            entry.format = format.to_string();
            entry.episodes = episodes;
            let mut variants = sequel_variants_of(&entry, &collect_aliases(&entry));
            assert!(variants.iter().any(|v| v.contains(" S0")), "{title}");
            variants.retain(|variant| variant.contains(" - "));
            variants
        };
        for (title, format, episodes) in [
            (
                "Mushoku Tensei II: Isekai Ittara Honki Dasu - Shugo Jutsushi Fitz",
                "TV_SPECIAL",
                Some(1),
            ),
            (
                "Mushoku Tensei II: Isekai Ittara Honki Dasu",
                "TV",
                Some(12),
            ),
            ("Date A Live II: Kurumi Star Festival", "OVA", Some(1)),
            ("Strike the Blood II", "OVA", Some(8)),
            ("Overlord IV", "TV", Some(13)),
            ("Some Long Title II", "", None),
        ] {
            assert_eq!(
                numbered(title, format, episodes),
                Vec::<String>::new(),
                "{title}"
            );
        }
        for (title, format, episodes, variant) in [
            (
                "Kizumonogatari II: Nekketsu-hen",
                "MOVIE",
                Some(1),
                "Kizumonogatari - 02",
            ),
            (
                "Kizumonogatari III: Reiketsu-hen",
                "MOVIE",
                None,
                "Kizumonogatari - 03",
            ),
            (
                "Some Long Title Part 3",
                "OVA",
                Some(1),
                "Some Long Title - 03",
            ),
        ] {
            assert_eq!(numbered(title, format, episodes), [variant], "{title}");
        }
    }

    #[test]
    fn collect_aliases_with_variants_returns_non_empty_combined_canonical_variants() {
        let d = detail(
            1,
            "Sousou no Frieren",
            "Frieren: Beyond Journey's End",
            "葬送のフリーレン",
        );
        let (combined, canonical, variants) = collect_aliases_with_variants(&d);

        assert!(
            !combined.is_empty(),
            "combined alias list must not be empty"
        );
        assert!(
            !canonical.is_empty(),
            "canonical alias list must not be empty"
        );
        // Combined must include canonical entries.
        for c in &canonical {
            assert!(
                combined.iter().any(|x| x == c),
                "combined missing canonical alias {c:?}"
            );
        }
        // A title with no sequel marker has no variants.
        let _: Vec<String> = variants;

        assert!(
            canonical
                .iter()
                .any(|a| a.contains("Frieren") || a.contains("Sousou")),
            "canonical must carry a recognizable token from the input"
        );
    }

    #[test]
    fn interactive_filter_stamps_provenance_kind_and_phase() {
        use std::collections::HashSet;
        fn mk(title: &str, hash: &str) -> SearchResult {
            SearchResult {
                usenet: None,
                match_provenance: None,
                title: title.to_string(),
                link: String::new(),
                magnet: String::new(),
                torrent: String::new(),
                size: String::new(),
                size_bytes: 0,
                seeders: 10,
                leechers: 0,
                downloads: 0,
                group: "G".to_string(),
                resolution: "1080".to_string(),
                quality_label: String::new(),
                source: String::new(),
                web_kind: String::new(),
                is_remux: false,
                is_bdmv: false,
                is_batch: false,
                is_trusted: false,
                score: 0,
                info_hash: hash.to_string(),
                score_breakdown: Vec::new(),
                upload_date: String::new(),
                indexer_id: None,
                indexer_name: String::new(),
            }
        }
        let aliases = vec!["Sousou no Frieren".to_string()];
        let gate = GatePrecompute::build(&aliases);
        let preferred_groups: Vec<String> = Vec::new();
        let target = SearchTarget::Single;
        let seadex_hashes: HashSet<String> = ["cafebabe".to_string()].into_iter().collect();
        let categories = vec!["1_2".to_string()];
        let ctx = InteractiveQueryCtx {
            phase: MatchPhase::Extended,
            aliases: &aliases,
            gate: &gate,
            preferred_groups: &preferred_groups,
            preferred_resolution: "1080p",
            target: &target,
            expected_season: 0,
            seadex_hashes: &seadex_hashes,
            restrict_user: "",
            prefer_revisions: true,
            prefer_subs: true,
            numbering: Numbering::relative(),
            own_reading: None,
            categories: &categories,
            indexers: &[],
            native_script_to_indexers: false,
            indexer_categories: &[],
            asked: nyaa::Asked::by_person(),
        };
        let mut seen: HashSet<String> = HashSet::new();
        let mut candidates: Vec<SearchResult> = Vec::new();

        apply_interactive_filter_and_push(
            mk("[G] Sousou no Frieren - 01 [1080p]", "aaaa"),
            &ctx,
            &mut seen,
            &mut candidates,
        );
        // "sousou frieren 02": 2 of 2 distinctive tokens but not a
        // substring, so fuzzy at 1.0 under the relaxed policy.
        apply_interactive_filter_and_push(
            mk("[G] Sousou Frieren - 02 [1080p]", "bbbb"),
            &ctx,
            &mut seen,
            &mut candidates,
        );
        apply_interactive_filter_and_push(
            mk("[G] Something Else Entirely", "cafebabe"),
            &ctx,
            &mut seen,
            &mut candidates,
        );
        apply_interactive_filter_and_push(
            mk("[G] Unrelated Show - 01", "dddd"),
            &ctx,
            &mut seen,
            &mut candidates,
        );

        assert_eq!(candidates.len(), 3, "the unrelated title must be rejected");
        let p0 = candidates[0].match_provenance.as_ref().expect("stamped");
        assert_eq!(
            (p0.kind, p0.phase),
            (MatchKind::Verbatim, MatchPhase::Extended)
        );
        assert_eq!(p0.alias, "Sousou no Frieren");
        let p1 = candidates[1].match_provenance.as_ref().expect("stamped");
        assert_eq!(p1.kind, MatchKind::Fuzzy);
        assert!((p1.ratio - 1.0).abs() < f32::EPSILON);
        let p2 = candidates[2].match_provenance.as_ref().expect("stamped");
        assert_eq!(p2.kind, MatchKind::SeadexCurated);
        assert!(p2.alias.is_empty());
    }

    // ── is_another_of_its_season ─────────────────────────────────────

    /// The franchise pass's hits for episode 1 of a sequel, by whether
    /// their number is the season's own.
    #[test]
    fn a_title_that_names_the_season_is_read_by_the_series_own_numbering() {
        let anchors = SeriesAnchors::new(&["Some Show".to_string()]);
        // 13 episodes after 12.
        let sequel = Numbering::either(12).with_own_count(Some(13));
        // The same as a second cour TVDB keeps in season 1.
        let cour = sequel.with_tag_season(Some(numbering::TagSeason {
            season: 1,
            prior: 12,
        }));
        for (title, numbering, another) in [
            ("[Group] Some Show - S02E13 (1080p)", sequel, true),
            ("[Group] Some Show S2 - 13 (1080p)", sequel, true),
            // The franchise's name alone, and a part of a show.
            ("[Group] Some Show - 13 (1080p)", sequel, false),
            ("[Group] Some Show Part 2 - 13 (1080p)", sequel, false),
            // The season has no episode 25, so the pack counts on.
            ("[Group] Some Show S2 (13-25) (BD 1080p)", sequel, false),
            // Counted within the season the cour is in.
            ("[Group] Some Show Season 1 - 13 (1080p)", cour, false),
            ("[Group] Some Show - S01E13 (1080p)", cour, false),
            ("[Group] Some Show S2 - 13 (1080p)", cour, true),
        ] {
            assert_eq!(
                is_another_of_its_season(title, &anchors, Some((numbering, 1))),
                another,
                "{title}"
            );
            // Only the franchise pass asks.
            assert!(!is_another_of_its_season(title, &anchors, None), "{title}");
        }
    }
}

#[cfg(test)]
mod nyaa_gate_tests {
    use super::*;

    #[test]
    fn nyaa_off_builds_no_categories_and_on_matches_the_quality_table() {
        let mut config = Config {
            allow_non_english: true,
            ..Default::default()
        };
        assert_eq!(
            nyaa_search_categories(&config, "TV"),
            quality::nyaa_categories_for_format("TV", true)
        );
        config.allow_non_english = false;
        assert_eq!(
            nyaa_search_categories(&config, "MUSIC"),
            quality::nyaa_categories_for_format("MUSIC", false)
        );
        config.nyaa_enabled = false;
        assert!(nyaa_search_categories(&config, "TV").is_empty());
        assert!(nyaa_search_categories(&config, "MUSIC").is_empty());
    }
}

#[cfg(test)]
mod episode_set_tests {
    use super::*;

    fn hit(title: &str, score: i32, is_batch: bool) -> SearchResult {
        SearchResult {
            usenet: None,
            match_provenance: None,
            title: title.to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders: 1,
            leechers: 0,
            downloads: 0,
            group: String::new(),
            resolution: "1080".to_string(),
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch,
            is_trusted: false,
            score,
            info_hash: String::new(),
            score_breakdown: Vec::new(),
            upload_date: String::new(),
            indexer_id: None,
            indexer_name: String::new(),
        }
    }

    /// Under a split part's single reading a release labels one wanted
    /// episode, never two (`- 07` is not `E06-E07`).
    #[test]
    fn a_split_part_labels_each_release_with_one_episode() {
        use crate::services::numbering::{NumberingSetting, OffsetSource};
        let wanted: HashSet<i32> = [5, 6, 7].into_iter().collect();
        let anchors = SeriesAnchors::new(&["Steel Ball Run"]);
        let sbr = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic);
        let releases = || {
            vec![
                hit("[Group] Steel Ball Run - 06 (1080p)", 50, false),
                hit("[Group] Steel Ball Run - 07 (1080p)", 50, false),
                hit("[Group] Steel Ball Run - 08 (1080p)", 50, false),
                hit("[Group] Steel Ball Run - 01 (1080p)", 50, false),
            ]
        };
        let hits = select_episode_set_hits(releases(), &wanted, sbr, &anchors);
        let labels: Vec<(&str, Vec<i32>)> = hits
            .iter()
            .map(|h| (h.result.title.as_str(), h.episodes.clone()))
            .collect();
        assert_eq!(
            labels,
            vec![
                ("[Group] Steel Ball Run - 06 (1080p)", vec![5]),
                ("[Group] Steel Ball Run - 07 (1080p)", vec![6]),
                ("[Group] Steel Ball Run - 08 (1080p)", vec![7]),
            ]
        );
        // A bare offset still reads both ways.
        let either = select_episode_set_hits(releases(), &wanted, 1, &anchors);
        assert_eq!(either[1].episodes, vec![6, 7]);
    }

    /// The scraper's flag and its points go together, and only for the
    /// series the number is the name of.
    #[test]
    fn a_batch_flag_the_series_name_disproves_goes_with_its_points() {
        let opts = SearchOptions::default();
        let scored = |title: &str, is_batch| {
            let mut found = hit(title, 0, is_batch);
            found.size_bytes = 1 << 30;
            (found.score, found.score_breakdown) =
                crate::services::scoring::score_result_with_breakdown(&found, &opts, true);
            found
        };
        let title = "[Group] Digimon Adventure 02 - 25 [1080p]";
        let single = scored(title, false);
        let mut found = scored(title, true);
        assert!(found.score > single.score);
        unmark_one_episode(&mut found, &SeriesAnchors::new(&["Digimon Adventure"]));
        assert!(found.is_batch);
        unmark_one_episode(&mut found, &SeriesAnchors::new(&["Digimon Adventure 02"]));
        assert!(!found.is_batch);
        assert_eq!(found.score, single.score);
        assert_eq!(found.score_breakdown.len(), single.score_breakdown.len());
    }

    /// Titles that name the show and nothing of what they hold, from the
    /// list for Death Note's episode 1: whole-season packs of up to
    /// 59 GB that were listed as singles above the episode's own
    /// release.
    #[test]
    fn a_release_naming_no_episode_is_a_batch_in_an_episodes_list() {
        let mut found = vec![
            hit(
                "[Nep_Blanc] Death Note [1080p] [x265] [10Bit] [Dual Audio] [Subbed]",
                0,
                false,
            ),
            hit("[224] Death Note [BDRip 1080p x265 FLAC]", 0, false),
            hit("[Group] Death Note - 01 [1080p]", 0, false),
            hit("[Group] Death Note 01 [1080p].mkv", 0, false),
            hit("[Group] Death Note - NCOP1 [1080p]", 0, false),
            hit("[Group] Death Note Movie [1080p]", 0, false),
            hit("[Group] Death Note (01-37) [Batch]", 0, true),
        ];
        mark_unnumbered_packs(&mut found, &SeriesAnchors::new(&["Death Note"]));
        let batch: Vec<bool> = found.iter().map(|r| r.is_batch).collect();
        assert_eq!(batch, [true, true, false, false, false, false, true]);
    }

    #[test]
    fn keeps_wanted_singles_drops_batches_orders_by_episode_then_score() {
        let wanted: HashSet<i32> = [3, 4, 5].into_iter().collect();
        let hits = select_episode_set_hits(
            vec![
                hit("[A] Show - 04 (1080p)", 50, false),
                hit("[B] Show - 03 (1080p)", 40, false),
                hit("[C] Show - 03 (720p)", 90, false),
                hit("[D] Show - 01-12 (Batch)", 999, true),
                hit("[E] Show - 07 (1080p)", 80, false),
                hit("[F] Show - 04-05 (1080p)", 10, false),
                hit("[G] Show (Movie)", 70, false),
            ],
            &wanted,
            0,
            &SeriesAnchors::new(&["Show"]),
        );
        let titles: Vec<&str> = hits.iter().map(|h| h.result.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "[C] Show - 03 (720p)",
                "[B] Show - 03 (1080p)",
                "[A] Show - 04 (1080p)",
                "[F] Show - 04-05 (1080p)",
            ]
        );
        assert_eq!(
            hits[3].episodes,
            vec![4, 5],
            "a multi-episode file lists every wanted episode it holds"
        );
    }

    #[test]
    fn absolute_numbering_reaches_the_relative_target() {
        // JJK S3 E9 shipped as "Jujutsu Kaisen - 56" with offset 47.
        let wanted: HashSet<i32> = [9].into_iter().collect();
        let hits = select_episode_set_hits(
            vec![hit("[S] Jujutsu Kaisen - 56 (1080p)", 1, false)],
            &wanted,
            47,
            &SeriesAnchors::new(&["Jujutsu Kaisen"]),
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].episodes, vec![9]);
    }

    #[test]
    fn a_title_ending_in_a_digit_with_a_revision_names_one_episode() {
        // `Chihayafuru 2 - 05v2` is episode 5, not the range 2-5.
        let wanted: HashSet<i32> = [2, 3, 4, 5].into_iter().collect();
        let hits = select_episode_set_hits(
            vec![
                hit("[Group] Chihayafuru 2 - 05v2 [720p].mkv", 1, false),
                hit("[Group] Chihayafuru 2 - 5 [720p].mkv", 1, false),
                hit("[Group] Show - OVA 02 (1080p).mkv", 1, false),
            ],
            &wanted,
            0,
            &SeriesAnchors::new(&["Chihayafuru 2", "Show"]),
        );
        assert_eq!(
            hits.len(),
            2,
            "{:?}",
            hits.iter().map(|h| &h.result.title).collect::<Vec<_>>()
        );
        assert_eq!(hits[0].episodes, vec![5]);
        assert_eq!(hits[1].episodes, vec![5]);
    }

    #[test]
    fn a_bare_number_counts_only_after_the_series_name() {
        // EternalAnimes' `_24_` is episode 24 of Dark Gathering;
        // `Mob Psycho 100 (BD)` names no episode 100.
        let wanted: HashSet<i32> = [24, 100].into_iter().collect();
        let hits = select_episode_set_hits(
            vec![
                hit(
                    "[EA]Dark_Gathering_24_[1920x1080][HEVC][831E9094].mkv",
                    1,
                    false,
                ),
                hit("[Group] Mob Psycho 100 (BD 1080p)", 1, false),
            ],
            &wanted,
            0,
            &SeriesAnchors::new(&["Dark Gathering", "Mob Psycho 100"]),
        );
        let titles: Vec<&str> = hits.iter().map(|h| h.result.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["[EA]Dark_Gathering_24_[1920x1080][HEVC][831E9094].mkv"]
        );
    }
}

#[cfg(test)]
mod gate_diagnostics_tests {
    use super::GateDiagnostics;

    #[test]
    fn the_report_separates_loose_names_from_other_entries() {
        let mut d = GateDiagnostics::default();
        assert!(d.is_empty() && d.describe("release").is_none());
        d.note_inexact("[G] Deluxe Show - 03");
        d.note_inexact("[g] deluxe show - 03");
        assert_eq!(d.len(), 1, "noted once, case-insensitively");
        let only_inexact = d.describe("release").unwrap();
        assert!(only_inexact.contains("alternate title"), "{only_inexact}");
        d.note_looked_like("[G] Show: Sequel - 03", "Show: Sequel");
        let both = d.describe("batch release").unwrap();
        assert!(
            both.contains("1 batch release(s) named the series but fit another entry of it better, for example \"[G] Show: Sequel - 03\" (looks like Show: Sequel)."),
            "{both}"
        );
        assert_eq!(
            d.log_detail(),
            "[G] Deluxe Show - 03 | [G] Show: Sequel - 03 (looks like Show: Sequel)"
        );
        let mut looked = GateDiagnostics::default();
        looked.note_looked_like("[G] Show: Sequel - 03", "Show: Sequel");
        assert!(
            !looked
                .describe("release")
                .unwrap()
                .contains("alternate title")
        );
    }
}

#[cfg(test)]
mod group_filter_tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_series};

    #[test]
    fn the_report_names_later_drops_only_beside_group_refusals() {
        let mut d = GateDiagnostics {
            dropped_after_group_filter: 3,
            ..Default::default()
        };
        // On its own the count is no report: those stages never had one.
        assert!(d.is_empty() && d.describe("release").is_none());
        d.note_outside_group_filter(
            "[Other] Show - 03",
            "Group not in the group filter: Other".into(),
        );
        let message = d.describe("release").unwrap();
        assert!(
            message.contains("1 release(s) came from a group the group filter leaves out"),
            "{message}"
        );
        assert!(
            message.contains(
                "Another 3 release(s) from allowed groups were turned away by the quality settings or the blocklist."
            ),
            "{message}"
        );
        assert_eq!(d.len(), 1);
    }

    #[test]
    fn a_refused_dub_is_reported_and_logged_with_its_reason() {
        let mut d = GateDiagnostics::default();
        d.note_dub_only("[G] Show - 03 [English Dub]");
        d.note_dub_only("[g] show - 03 [english dub]");
        assert_eq!((d.is_empty(), d.len()), (false, 1));
        assert_eq!(
            d.describe("release").unwrap(),
            "1 release(s) are dubs without the original audio, and Audio preference is Prefer Subs, for example \"[G] Show - 03 [English Dub]\". Interactive search still lists them."
        );
        assert_eq!(
            d.log_detail(),
            "[G] Show - 03 [English Dub] (Dub without the original audio, and Audio preference is Prefer Subs)"
        );
    }

    fn fallback_detail(mal_id: i64) -> AnimeDetail {
        // What the MAL fallback hands back: the negative-id sentinel.
        AnimeDetail {
            is_adult: false,
            id: -mal_id,
            id_mal: Some(mal_id),
            title_romaji: "Fallback Show".into(),
            title_english: "Fallback Show".into(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: "Finished".into(),
            episodes: Some(12),
            duration: Some(24),
            season: String::new(),
            season_year: Some(2024),
            end_year: Some(2024),
            description: String::new(),
            genres: vec![],
            average_score: None,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode: None,
            next_airing_at: None,
            synonyms: vec![],
            streaming_episodes: vec![],
            relations: vec![],
        }
    }

    #[tokio::test]
    async fn a_mal_fallback_detail_still_finds_its_anilist_row() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 3305, "Fallback Show").await;
        sqlx::query("UPDATE series SET mal_id = 9305, only_groups = 'Judas' WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let ctx = resolve_search_overrides(&db, &fallback_detail(9305), &Config::default()).await;
        assert_eq!(
            ctx.group_filter.allowed(),
            ["Judas"],
            "the row's own list applies"
        );
    }

    #[tokio::test]
    async fn a_mal_id_two_rows_share_is_not_guessed() {
        // AniList splits some MAL entries: which part a MAL-only detail is
        // cannot be told, so neither row's overrides apply.
        let db = in_memory_pool().await;
        for (anilist_id, groups) in [(3306, "Judas"), (3307, "MTBB")] {
            let id = seed_series(&db, anilist_id, "Split Show").await;
            sqlx::query("UPDATE series SET mal_id = 9306, only_groups = ? WHERE id = ?")
                .bind(groups)
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
        }
        let ctx = resolve_search_overrides(&db, &fallback_detail(9306), &Config::default()).await;
        assert!(ctx.group_filter.allowed().is_empty());
    }
}

#[cfg(test)]
mod one_episode_entry_tests {
    use std::sync::Arc;

    use super::*;
    use crate::services::anilist::RelatedEntry;
    use crate::test_support::{in_memory_pool, seed_series};

    /// `(AniList id, title, format, episodes, year)`.
    type Entry<'a> = (i64, &'a str, &'a str, i32, i32);

    fn related(relation: &str, (id, title, format, episodes, year): Entry<'_>) -> RelatedEntry {
        RelatedEntry {
            id,
            id_mal: None,
            title_romaji: title.into(),
            title_english: title.into(),
            title_native: String::new(),
            cover_url: String::new(),
            format: format.into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: Some(episodes),
            relation_type: relation.into(),
            season_year: Some(year),
            media_type: "ANIME".into(),
        }
    }

    fn detail(
        (id, title, format, episodes, year): Entry<'_>,
        relations: Vec<RelatedEntry>,
    ) -> AnimeDetail {
        AnimeDetail {
            is_adult: false,
            id,
            id_mal: None,
            title_romaji: title.into(),
            title_english: title.into(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: format.into(),
            status: "FINISHED".into(),
            status_display: "Finished".into(),
            episodes: Some(episodes),
            duration: None,
            season: String::new(),
            season_year: Some(year),
            end_year: Some(year),
            description: String::new(),
            genres: vec![],
            average_score: None,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode: None,
            next_airing_at: None,
            synonyms: vec![],
            streaming_episodes: vec![],
            relations,
        }
    }

    const LWA_FILM: Entry<'static> = (14349, "Little Witch Academia", "MOVIE", 1, 2013);
    const LWA_TV: Entry<'static> = (21858, "Little Witch Academia (TV)", "TV", 25, 2017);

    /// The 2013 film, with the 2017 series as AniList relates and titles it.
    fn lwa_film() -> AnimeDetail {
        detail(LWA_FILM, vec![related("ALTERNATIVE", LWA_TV)])
    }

    fn hit(title: &str, info_hash: &str) -> SearchResult {
        let fields = release_title::release_fields(title);
        SearchResult {
            usenet: None,
            match_provenance: None,
            title: title.to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders: 1,
            leechers: 0,
            downloads: 0,
            group: fields.group,
            resolution: fields.resolution,
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: fields.is_batch,
            is_trusted: false,
            score: 0,
            info_hash: info_hash.to_string(),
            score_breakdown: Vec::new(),
            upload_date: String::new(),
            indexer_id: None,
            indexer_name: String::new(),
        }
    }

    /// One search of `entry` as its collector sets the gate up: the
    /// franchise its own relations give, and `library` beside it.
    struct Search {
        /// The entry's own titles, and what the pass matches by.
        own_aliases: Vec<String>,
        aliases: Vec<String>,
        gate: GatePrecompute,
        expected_season: i32,
        seadex: HashSet<String>,
    }

    impl Search {
        fn of(entry: &AnimeDetail, target: &SearchTarget, library: &[AnimeDetail]) -> Self {
            let franchise = Arc::new(identify::Franchise::from_detail(entry, &[]));
            Self::within(entry, target, library, franchise)
        }

        fn within(
            entry: &AnimeDetail,
            target: &SearchTarget,
            library: &[AnimeDetail],
            franchise: Arc<identify::Franchise>,
        ) -> Self {
            // `whole_entry_for`, with no database behind it.
            let whole_entry = asks_the_matcher(entry, target).then(|| {
                Arc::new(rss::WholeEntry::for_tests(
                    entry,
                    Some(franchise.clone()),
                    library,
                ))
            });
            let (aliases, _, _) = collect_aliases_with_variants(entry);
            Self {
                gate: GatePrecompute::build(&aliases)
                    .with_series_format(&entry.format)
                    .with_franchise(franchise)
                    .with_whole_entry(whole_entry),
                own_aliases: aliases.clone(),
                aliases,
                expected_season: infer_season_from_detail(entry),
                seadex: HashSet::new(),
            }
        }

        /// The extended pass of the same search: the synonyms and the title
        /// segments that name the entry, and every name for the episode
        /// check.
        fn extended(entry: &AnimeDetail, target: &SearchTarget) -> Self {
            let mut search = Self::of(entry, target, &[]);
            search.aliases.extend(match target {
                SearchTarget::Single => collect_extended_aliases_for_single(entry),
                SearchTarget::Episode(_) => collect_extended_aliases_for_episode(entry),
            });
            let franchise = search.gate.franchise().unwrap().clone();
            search.gate =
                GatePrecompute::build_with_anchors(&search.aliases, &names_before_a_number(entry))
                    .with_series_format(&entry.format)
                    .with_whole_entry(Some(Arc::new(rss::WholeEntry::for_tests(
                        entry,
                        Some(franchise.clone()),
                        &[],
                    ))))
                    .with_franchise(franchise);
            search
        }

        /// What an automatic path (`automatic`) or the interactive batch
        /// list makes of a release: its provenance when it is kept, and
        /// what the report would say.
        fn gate(
            &self,
            target: &SearchTarget,
            automatic: bool,
            result: &SearchResult,
        ) -> (Option<MatchProvenance>, GateDiagnostics) {
            let diag = std::sync::Mutex::new(GateDiagnostics::default());
            let ctx = AutoQueryCtx {
                phase: MatchPhase::Primary,
                require_verbatim: automatic,
                fuzzy_rejected: &diag,
                aliases: &self.aliases,
                own_aliases: &self.own_aliases,
                indexer_categories: &[],
                gate: &self.gate,
                preferred_groups: &[],
                preferred_resolution: "",
                target,
                allow_batch: true,
                expected_season: self.expected_season,
                categories: &[],
                batch_episode_match: false,
                seadex_hashes: &self.seadex,
                restrict_user: "",
                prefer_revisions: true,
                prefer_subs: true,
                episode_count: 1,
                numbering: Numbering::relative(),
                own_reading: None,
                air_dates: &AirDates::default(),
                indexers: &[],
                native_script_to_indexers: false,
                memo: None,
                skip_native_script: false,
                asked: nyaa::Asked::Automatically,
                nyaa_rss: true,
            };
            let kept = ctx.gate(result);
            (kept, diag.into_inner().unwrap())
        }

        fn takes(&self, title: &str) -> bool {
            self.gate(&SearchTarget::Single, true, &hit(title, ""))
                .0
                .is_some()
        }

        /// One episode's interactive list for the entry.
        fn listed(&self, target: &SearchTarget, title: &str) -> Option<SearchResult> {
            let ctx = InteractiveQueryCtx {
                phase: MatchPhase::Primary,
                aliases: &self.aliases,
                indexer_categories: &[],
                gate: &self.gate,
                preferred_groups: &[],
                preferred_resolution: "",
                target,
                expected_season: self.expected_season,
                indexers: &[],
                native_script_to_indexers: false,
                categories: &[],
                seadex_hashes: &self.seadex,
                restrict_user: "",
                prefer_revisions: true,
                prefer_subs: true,
                numbering: Numbering::relative(),
                own_reading: None,
                asked: nyaa::Asked::by_person(),
            };
            let mut candidates = Vec::new();
            apply_interactive_filter_and_push(
                hit(title, ""),
                &ctx,
                &mut HashSet::new(),
                &mut candidates,
            );
            candidates.pop()
        }
    }

    /// AniList 183231 as it stood while episode 37 was the newest, and what
    /// Nyaa listed for `Rilakkuma 37`.
    #[test]
    fn a_one_word_show_takes_every_groups_release_of_its_episode() {
        let mut show = detail(
            (183231, "Rilakkuma", "TV_SHORT", 0, 2026),
            vec![
                related(
                    "CHARACTER",
                    (99230, "Rilakkuma to Kaoru-san", "ONA", 13, 2019),
                ),
                related(
                    "CHARACTER",
                    (125440, "Rilakkuma to Yuuenchi", "ONA", 8, 2022),
                ),
            ],
        );
        show.title_english = "RILAKKUMA".into();
        show.title_native = "リラックマ".into();
        show.episodes = None;
        show.status = "RELEASING".into();
        let target = SearchTarget::for_episode(&show, 37);
        assert!(matches!(target, SearchTarget::Episode(37)));
        let search = Search::of(&show, &target, &[]);
        let kept = |target: &SearchTarget, title: &str| {
            let (kept, diag) = search.gate(target, true, &hit(title, ""));
            assert!(diag.is_empty(), "{title}: {}", diag.log_detail());
            kept.is_some()
        };
        for title in [
            "RILAKKUMA S01E37 1080p CR WEB-DL DUAL AAC2.0 H.264-VARYG (Dual-Audio, Multi-Subs)",
            "[ToonsHub] RILAKKUMA S01E37 1080p CR WEB-DL DUAL AAC2.0 H.264 (Dual-Audio, Multi-Subs)",
            "[AnoZu] RILAKKUMA S01E37 1080p CR WEB-DL Dual-Audio DDP 2.0 H.264",
            "[Gecko] Rilakkuma - S01E37 (リラックマ) [CTHP.WEB-DL 1080P AVC, AAC, D-SUB][AAF9F67C]",
            "[Erai-raws] Rilakkuma - 37 [1080p CR WEBRip HEVC AAC][MultiSub][C6A3705D]",
            "[SubsPlease] Rilakkuma - 37 (1080p) [352CD88B].mkv",
        ] {
            assert!(kept(&target, title), "{title}");
            assert!(!kept(&SearchTarget::Episode(36), title), "{title}");
        }
    }

    /// The sequel's packs carry the first series' name and a season tag, and
    /// AniList relates the two to nothing.
    #[test]
    fn a_short_named_shows_sequel_pack_is_not_its_own() {
        let show = detail(
            (120377, "Cyberpunk: Edgerunners", "ONA", 10, 2022),
            Vec::new(),
        );
        let search = Search::of(&show, &SearchTarget::Single, &[]);
        for title in [
            "Cyberpunk Edgerunners S02 1080p NF WEB-DL DUAL DDP5.1 H.264-VARYG (Cyberpunk: Edgerunners 2, Dual-Audio, Multi-Subs, Batch)",
            "[ToonsHub] Cyberpunk Edgerunners S02 1080p NF WEB-DL DUAL DDP5.1 H.264 (Dual-Audio, Multi-Subs) [BATCH]",
        ] {
            assert!(!search.takes(title), "{title}");
            assert!(search.takes(&title.replace("S02", "S01")), "{title}");
        }
        // The sequel by its number.
        for name in [
            "2",
            "(2)",
            "- 2",
            "#2",
            "2 (2026)",
            "(2026) 2",
            "2 (01-10)",
            "2.0",
            "1 & 2",
        ] {
            let title = format!(
                "Cyberpunk Edgerunners {name} 1080p NF WEB-DL DUAL DDP5.1 H.264-VARYG (Batch)"
            );
            assert!(!search.takes(&title), "{title}");
        }
        for name in ["", "2022", "(2022)", "01-10", "Complete"] {
            let title = format!(
                "Cyberpunk Edgerunners {name} 1080p NF WEB-DL DUAL DDP5.1 H.264-VARYG (Batch)"
            );
            assert!(search.takes(&title), "{title}");
        }

        // An episode's number can stand there too.
        let target = SearchTarget::Episode(5);
        let takes = |name: &str| {
            let title =
                format!("Cyberpunk Edgerunners {name} 1080p NF WEB-DL DUAL DDP5.1 H.264-VARYG");
            search.gate(&target, true, &hit(&title, "")).0.is_some()
        };
        for name in ["05", "- 05", "EP05", "S01E05", "(2022) S01E05"] {
            assert!(takes(name), "{name}");
        }
        for name in ["2 S01E05", "2 (2026) S01E05", "(2022) Other Story S01E05"] {
            assert!(!takes(name), "{name}");
        }
    }

    /// A name behind a bar says whose release it is as much as the one in
    /// front.
    #[test]
    fn a_short_named_show_leaves_a_pack_with_another_name_behind_a_bar() {
        let named = |id, romaji, english: &str, year| {
            let mut show = detail((id, romaji, "TV", 12, year), Vec::new());
            show.title_english = english.into();
            show
        };
        let single = SearchTarget::Single;
        let girls = named(8277, "Hyakka Ryouran: Samurai Girls", "Samurai Girls", 2010);
        let girls = Search::of(&girls, &single, &[]);
        for title in [
            "[GetItTwisted] Samurai Girls S00E14-E19 [BD Remux 1080p AVC FLAC Dual-Audio] | Hyakka Ryouran: Samurai Bride | Season 2 BD Specials",
            "[GetItTwisted] Samurai Girls S00E20-E21 [BD 1080p AVC Opus] | Hyakka Ryouran: Samurai After | OVA",
            "[GetItTwisted] Samurai Girls S00E22-E23 [BD Remux 1080p AVC FLAC] | Hyakka Ryouran: Samurai After Specials",
            "Samurai Girls Complete 1080p BluRay DUAL FLAC2.0 x264-GRP | Samurai Girls 2",
            "Samurai Girls Complete 1080p BluRay DUAL FLAC2.0 x264-GRP | Season 2",
        ] {
            assert!(!girls.takes(title), "{title}");
        }
        assert!(girls.takes(
            "Samurai Girls S01 1080p BluRay DUAL FLAC2.0 x264-GRP | Hyakka Ryouran: Samurai Girls"
        ));

        // WataMote is a synonym of this show, and the other's own name.
        let mut kiss = named(
            21686,
            "Watashi ga Motete Dousunda",
            "Kiss Him, Not Me",
            2016,
        );
        kiss.synonyms = vec!["WatashiMote".into(), "WataMote".into()];
        let title = "[smol] WataMote (Season 1) (BD 1080p HEVC Opus) [Dual Audio] | Watashi ga Motenai no wa Dou Kangaete mo Omaera ga Warui! | No Matter How I Look At It, It's You Guys' Fault I'm Not Popular!";
        let kiss = Search::extended(&kiss, &single);
        assert!(!kiss.takes(title));
        assert!(kiss.takes("[smol] WataMote (Season 1) (BD 1080p HEVC Opus) [Dual Audio]"));

        // The season again, or the name in another script, is no other show.
        for (show, title) in [
            (
                named(178025, "Gachiakuta", "Gachiakuta", 2025),
                "[Starbez] Gachiakuta - S01 (BD 1080p HEVC Opus) [Dual Audio] | Season 01",
            ),
            (
                named(184639, "Anne Shirley", "Anne Shirley", 2025),
                "[Trix] Anne Shirley S01 v2 (COMPLETE) [Dual Audio] (WEB 1080p AV1) [Multi Subs] | アン・シャーリー Season 1 (VOSTFR) (Batch)",
            ),
        ] {
            assert!(Search::of(&show, &single, &[]).takes(title), "{title}");
        }
    }

    /// A pack of a show's films says the show's name and nothing of a season.
    #[test]
    fn a_shows_batch_is_no_pack_of_its_films() {
        let mut show = detail((11061, "HUNTER×HUNTER (2011)", "TV", 148, 2011), Vec::new());
        show.title_english = "Hunter x Hunter (2011)".into();
        show.end_year = Some(2014);
        let search = Search::of(&show, &SearchTarget::Single, &[]);
        let title = "[Lumen] Hunter x Hunter (2013) 1080p movies Ven Vostfr Vosten AV1";
        assert!(!search.takes(title));
        assert!(search.takes("Hunter x Hunter (2011) Complete 1080p Ven Vostfr Vosten AV1"));
    }

    /// `Show (Season 2)` names the second season as `Show Season 2` does.
    #[test]
    fn a_later_season_in_brackets_is_part_of_the_name() {
        let first: Entry = (140960, "SPY x FAMILY", "TV", 12, 2022);
        let second: Entry = (158927, "SPY x FAMILY Season 2", "TV", 12, 2023);
        let single = SearchTarget::Single;
        let entry = detail(second, vec![related("PREQUEL", first)]);
        let first = detail(first, vec![related("SEQUEL", second)]);
        let first = Search::of(&first, &single, &[]);
        let second = Search::of(&entry, &single, &[]);
        for title in [
            "[EMBER] Spy x Family (2023) (Season 2) [BDRip] [1080p Dual Audio HEVC 10 bits DDP] (Batch)",
            "[Judas] Spy x Family (Season 02) [BD 1080p][HEVC x265 10bit] (Batch)",
            "[smol] Spy x Family (S2) (BD 1080p HEVC Opus) [Dual Audio]",
        ] {
            assert!(second.takes(title), "{title}");
            assert!(!first.takes(title), "{title}");
        }
        let title = "[EMBER] Spy x Family (2022) (Season 1) [1080p] [HEVC WEBRip] (Batch)";
        assert!(first.takes(title));
        assert!(!second.takes(title));

        // However AniList writes the season.
        for (name, title) in [
            (
                "Kage no Jitsuryokusha ni Naritakute! 2nd season",
                "[Judas] Kage no Jitsuryokusha ni Naritakute! (The Eminence in Shadow) (Season 2) [1080p][HEVC x265 10bit][Dual-Audio] (Batch)",
            ),
            (
                "Overlord IV",
                "[Anime Time] Overlord (Season 4) [1080p][HEVC 10bit x265][AAC][Multi Sub] [Batch]",
            ),
            (
                "Ishura Season 2",
                "[EMBER] Ishura (2025) (Season 2) [1080p] [Dual Audio HEVC WEBRip] (Batch)",
            ),
        ] {
            let show = detail((1, name, "TV", 12, 2025), Vec::new());
            assert!(Search::of(&show, &single, &[]).takes(title), "{title}");
        }

        // Said outside the brackets too, it is said once.
        let third = detail((101215, "Chihayafuru 3", "TV", 24, 2019), Vec::new());
        assert!(Search::of(&third, &single, &[]).takes(
            "[hchcsen] Chihayafuru (2011) - Season 3 (S03) (BD 1080p HEVC x265 FLAC 2.0) [Dual-Audio] | Chihayafuru 3"
        ));
    }

    #[test]
    fn a_pack_of_the_shows_films_is_not_the_show() {
        let single = SearchTarget::Single;
        for (id, name, episodes, year, title) in [
            (
                20,
                "Naruto",
                220,
                2002,
                "[uP] Naruto - Movies (BDRip 1080p x264 AC3 Multi)",
            ),
            (
                11061,
                "Hunter x Hunter (2011)",
                148,
                2011,
                "[Cleo] Hunter x Hunter (2011) Movies [Dual Audio 10bit BD1080p][HEVC-x265]",
            ),
        ] {
            let show = detail((id, name, "TV", episodes, year), Vec::new());
            let search = Search::of(&show, &single, &[]);
            let (kept, report) = search.gate(&single, true, &hit(title, ""));
            assert!(kept.is_none(), "{title}");
            let why = (title.to_string(), "the show's films".to_string());
            assert_eq!(report.looked_like, [why]);
            // A person's batch list still has it.
            let listed = search.gate(&single, false, &hit(title, "")).0;
            assert!(listed.is_some(), "{title}");
        }
    }

    /// A one-word film takes its release by the year, and neither another
    /// year's film nor a series that starts with the word.
    #[test]
    fn a_one_word_film_takes_no_other_years_film_and_no_season() {
        let film = |id, title, year| {
            let film = detail((id, title, "MOVIE", 1, year), Vec::new());
            Search::of(&film, &SearchTarget::Single, &[])
        };
        let belle = film(131518, "Belle", 2021);
        let title = "Belle.2021.MULTI.BDMV.2160p.HEVC-MaitreAnonyme";
        assert!(belle.takes(title));
        assert!(!belle.takes(&title.replace("2021", "2013")));
        let cleopatra = film(2755, "Cleopatra", 1970);
        for title in [
            "Cleopatra D.C. S01 1080p BluRay REMUX AVC FLAC 2.0-Headpatter",
            "[Kawatare] Cleopatra D.C. S01 v2 (BD 1080p FLAC x265)",
        ] {
            assert!(!cleopatra.takes(title), "{title}");
        }
        let cyborg = film(6872, "Cyborg 009", 1966);
        for title in [
            "[BDMV] Cyborg 009: The Cyborg Soldier (2001)",
            "[BDMV] Cyborg 009: The Cyborg Soldier - Complete {2001, Dual Audio, w/ subs} (US, Discotek) [SD.Blu-ray - 480i]",
        ] {
            assert!(!cyborg.takes(title), "{title}");
        }
    }

    /// `The Bubble` and Bubble are two films of one year, and an indexer's
    /// Movies hold both.
    #[test]
    fn a_word_ahead_of_a_one_word_name_makes_it_another() {
        let film = |id, title, year| {
            let film = detail((id, title, "MOVIE", 1, year), Vec::new());
            Search::of(&film, &SearchTarget::Single, &[])
        };
        for (film, own, ahead) in [
            (
                film(145064, "Bubble", 2022),
                "Bubble.2022.1080p.NF.WEB-DL.DUAL.DDP5.1.H.264-GRP",
                "The",
            ),
            (
                film(20932, "Harmony", 2015),
                "Harmony.2015.1080p.BluRay.DTS-HD.MA.5.1.x264-GRP",
                "In",
            ),
        ] {
            assert!(film.takes(own), "{own}");
            let other = format!("{ahead}.{own}");
            assert!(!film.takes(&other), "{other}");
        }
        let monster = detail((19, "Monster", "TV", 74, 2004), Vec::new());
        let target = SearchTarget::Episode(4);
        let monster = Search::of(&monster, &target, &[]);
        let takes = |title: &str| monster.gate(&target, true, &hit(title, "")).0.is_some();
        assert!(takes("Monster S01E04 1080p NF WEB-DL AAC2.0 H.264-GRP"));
        assert!(!takes(
            "The Monster S01E04 1080p NF WEB-DL AAC2.0 H.264-GRP"
        ));
        assert!(!takes("A Monster S01E04 1080p NF WEB-DL AAC2.0 H.264-GRP"));
        // An article the name does have.
        let mut show = detail((1, "The Shortname", "TV", 12, 2020), Vec::new());
        show.title_english = "The Shortname".into();
        let show = Search::of(&show, &target, &[]);
        let title = "The Shortname S01E04 1080p CR WEB-DL AAC2.0 H.264-GRP";
        assert!(show.gate(&target, true, &hit(title, "")).0.is_some());
    }

    /// A plus says that a pack holds the films beside the series. Without
    /// one they are all it holds.
    #[test]
    fn a_series_pack_may_have_its_films_with_it() {
        let show = |id, title, episodes, year| {
            let show = detail((id, title, "TV", episodes, year), Vec::new());
            Search::of(&show, &SearchTarget::Single, &[])
        };
        let initial_d = show(185, "Initial D", 26, 1998);
        for (title, taken) in [
            ("[Group] Initial D S01 + Movies [BD 1080p]", true),
            (
                "[Group] Initial D Complete Series + Movies + OVAs [BD 1080p]",
                true,
            ),
            ("[Group] Initial D S01 [BD 1080p]", true),
            ("[Group] Initial D Movies [BD 1080p]", false),
            ("[Group] Initial D S01 - Movies [BD 1080p]", false),
        ] {
            assert_eq!(initial_d.takes(title), taken, "{title}");
        }
        let hunter = show(11061, "Hunter x Hunter (2011)", 148, 2011);
        let title = "[Suki Desu] Hunter x Hunter (2011) (Complete Series + Movies) [BD 1080p][HEVC x265 10bit][Eng-Subs][Judas]";
        assert!(hunter.takes(title));
    }

    #[test]
    fn a_language_behind_the_year_is_no_other_name() {
        let show = detail((11837, "Zetman", "TV", 13, 2012), Vec::new());
        let search = Search::of(&show, &SearchTarget::Single, &[]);
        for title in [
            "Zetman S01 (2012) MULTi-FRENCH 1080p BluRay x264",
            "Zetman S01 (2012) MULTi-FRENCH/VOSTFR 1080p 10bits BluRay AV1 Opus -Punisher694 (VF)",
            "Zetman S01 (2012) VOSTFR 1080p BluRay x264",
        ] {
            assert!(search.takes(title), "{title}");
        }
    }

    /// A pack of the series' specials under Prowlarr's `S01` is the series'
    /// by its season, and never the film's of the same name.
    #[test]
    fn a_pack_of_a_series_specials_is_not_the_film_of_its_name() {
        let search = Search::of(&lwa_film(), &SearchTarget::Single, &[]);
        for title in [
            "[Group] Little Witch Academia Specials S01 (01-05) (1080p) [Batch]",
            "[Group] Little Witch Academia OAD S01  - 01 ~ 08 [1080p][BATCH]",
            "[Group] Little Witch Academia Specials S01 [BD 1080p]",
        ] {
            assert!(!search.takes(title), "{title}");
        }
    }

    #[test]
    fn a_final_seasons_special_leaves_its_parts_packs() {
        let graph: identify::FranchiseGraph = serde_json::from_str(include_str!(
            "../../../tests/fixtures/franchises/shingeki-no-kyojin.json"
        ))
        .unwrap();
        let alternates = ["Shingeki no Kyojin".to_string()];
        for id in [146984, 162314] {
            let node = graph.nodes.iter().find(|n| n.id == id).unwrap();
            let mut entry = detail((id, &node.title_romaji, "SPECIAL", 1, 2023), Vec::new());
            entry.title_english = node.title_english.clone();
            entry.title_native = node.title_native.clone();
            let franchise = Arc::new(graph.build(id, &alternates).unwrap());
            let whole_entry = Arc::new(rss::WholeEntry::for_tests(
                &entry,
                Some(franchise.clone()),
                &[],
            ));
            let (aliases, canonical, _) = collect_aliases_with_variants(&entry);
            let (aliases, _) = add_alternate_aliases(aliases, canonical, &alternates);
            let search = Search {
                gate: GatePrecompute::build(&aliases)
                    .with_series_format(&entry.format)
                    .with_franchise(franchise)
                    .with_whole_entry(Some(whole_entry)),
                own_aliases: aliases.clone(),
                aliases,
                expected_season: infer_season_from_detail(&entry),
                seadex: HashSet::new(),
            };
            for title in [
                "[BlurayDesuYo] Shingeki no Kyojin (The Final Season) - Part 1 (BD 1920x1080 x265 10bit FLAC)",
                "[ShouryuuReppa] Shingeki no Kyojin (The Final Season Part 2) 1080p [HEVC][x265][10bit][AAC]",
            ] {
                assert!(!search.takes(title), "{id}: {title}");
            }
        }
    }

    /// MAL 55818, the second season's episode 0: its name holds the season's
    /// Roman numeral. `<show> - 02` is the first season's second episode.
    #[test]
    fn a_special_named_with_its_seasons_numeral_takes_no_episode_of_season_one() {
        let mut special = detail(
            (
                -55818,
                "Mushoku Tensei II: Isekai Ittara Honki Dasu - Shugo Jutsushi Fitz",
                "TV_SPECIAL",
                1,
                2023,
            ),
            vec![
                related(
                    "PARENT",
                    (
                        -39535,
                        "Mushoku Tensei: Isekai Ittara Honki Dasu",
                        "TV",
                        11,
                        2021,
                    ),
                ),
                related(
                    "SEQUEL",
                    (
                        -51179,
                        "Mushoku Tensei II: Isekai Ittara Honki Dasu",
                        "TV",
                        12,
                        2023,
                    ),
                ),
            ],
        );
        special.title_english =
            "Mushoku Tensei: Jobless Reincarnation Season 2 - Episode 0 \"Guardian Fitz\"".into();
        let single = SearchTarget::Single;
        for search in [
            Search::of(&special, &single, &[]),
            Search::extended(&special, &single),
        ] {
            for title in [
                "[SubsPlease] Mushoku Tensei - 02 (1080p) [467969E0].mkv",
                "[SSA] Mushoku Tensei - 02 [1080p].mkv",
                "[SubsPlease] Mushoku Tensei S2 - 01 (1080p) [11111111].mkv",
                "[Judas] Mushoku Tensei - S02E01",
                "[ASW] Mushoku Tensei S2 - 01 [1080p HEVC x265 10Bit][AAC]",
            ] {
                assert!(!search.takes(title), "{title}");
            }
            for title in [
                "[SubsPlease] Mushoku Tensei S2 - 00 (1080p) [11111111].mkv",
                "[Judas] Mushoku Tensei - S02E00",
                "[ASW] Mushoku Tensei S2 - 00 [1080p HEVC x265 10Bit][AAC]",
            ] {
                assert!(search.takes(title), "{title}");
            }
        }
    }

    /// The OVA goes by `Mob Psycho 100 S2`, for the numeral in its name.
    #[test]
    fn an_ova_named_after_its_season_takes_no_episode_of_it() {
        let season = (101338, "Mob Psycho 100 II", "TV", 13, 2019);
        let romaji =
            "Mob Psycho 100: Daiikkai Rei toka Soudansho Ian Ryokou - Kokoro Mitasu Iyashi no Tabi";
        let mut ova = detail(
            (109819, romaji, "OVA", 1, 2019),
            vec![related("PARENT", season)],
        );
        ova.title_english = "Mob Psycho 100 II: The First Spirits and Such Company Trip ~A Journey that Mends the Heart and Heals the Soul~".into();
        let search = Search::of(&ova, &SearchTarget::Single, &[]);
        for title in [
            "[MTBB] Mob Psycho 100 II - 01 (BD 1080p HEVC FLAC) [9E1B40E5].mkv",
            "[ShafinKun] Mob Psycho 100 S2 - 01 720p Dual Audio x265.mkv",
        ] {
            assert!(!search.takes(title), "{title}");
        }
        let own = "[BlackRose] Mob Psycho 100 S2 - S00E08 (BD 1080p HEVC 10-bit Opus) [Dual-Audio] | Spirits and Such Company Trip";
        assert!(search.takes(own));
    }

    /// `Urusei Yatsura (2022) - 02` is the first season's second episode, and
    /// says no word of the second season, whether or not the first is known.
    /// Beside its season or its own year the number is the entry's.
    #[test]
    fn a_later_seasons_number_alone_names_no_episode_of_it() {
        const URUSEI: Entry<'static> = (143277, "Urusei Yatsura (2022)", "TV", 23, 2022);
        const KIMI: Entry<'static> = (6045, "Kimi ni Todoke", "TV", 25, 2009);
        const UBW: Entry<'static> = (
            19603,
            "Fate/stay night: Unlimited Blade Works",
            "TV",
            12,
            2014,
        );
        let second = SearchTarget::Episode(2);
        for (id, first, episodes, year, wrong, right) in [
            (
                155645,
                URUSEI,
                23,
                2024,
                "[Yameii] Urusei Yatsura (2022) - 02 [English Dub] [CR WEB-DL 1080p] [ABCD1234]",
                "[Group] Urusei Yatsura (2024) - 02 [1080p].mkv",
            ),
            (
                9656,
                KIMI,
                12,
                2011,
                "[Group] Kimi ni Todoke - 02 [720p].mkv",
                "[Group] Kimi ni Todoke (2nd Season) - 02 [720p].mkv",
            ),
            (
                20792,
                UBW,
                13,
                2015,
                "[Group] Fate/stay night: Unlimited Blade Works - 02 [720p].mkv",
                "[Group] Fate/stay night: Unlimited Blade Works (2015) - 02 [720p].mkv",
            ),
        ] {
            let title = format!("{} 2nd Season", first.1);
            for relations in [vec![related("PREQUEL", first)], Vec::new()] {
                let known = relations.len();
                let entry = detail((id, &title, "TV", episodes, year), relations);
                let search = Search::of(&entry, &second, &[]);
                let takes = |release| search.gate(&second, true, &hit(release, "")).0.is_some();
                assert!(!takes(wrong), "{wrong}, {known} known");
                assert!(takes(right), "{right}, {known} known");
            }
        }
    }

    /// The film follows an OVA series titled "Armitage III", which is all that
    /// is left of its releases' names with `Dual` read as an audio word. The
    /// other film's name then differs from it by no word it lacks.
    #[test]
    fn a_film_with_dual_in_its_name_takes_its_own_releases() {
        const OVAS: Entry<'static> = (1079, "Armitage III", "OVA", 4, 1995);
        const POLY: Entry<'static> = (493, "Armitage III: POLY-MATRIX", "MOVIE", 1, 1996);
        const DUAL: Entry<'static> = (492, "Armitage III: DUAL-MATRIX", "MOVIE", 1, 2002);
        let mut film = detail(DUAL, vec![related("PREQUEL", OVAS)]);
        film.title_english = "Armitage III: Dual Matrix".to_string();
        film.synonyms = vec!["Amiteeji the Third Gekijouban".to_string()];
        let poly = detail(POLY, vec![related("PARENT", OVAS)]);
        let ovas = detail(
            OVAS,
            vec![related("SEQUEL", DUAL), related("SUMMARY", POLY)],
        );
        let episode = SearchTarget::Episode(1);
        let taken_by = |title: &str| {
            let mut ids = Vec::new();
            for entry in [&film, &poly] {
                if Search::of(entry, &SearchTarget::Single, &[]).takes(title) {
                    ids.push(entry.id);
                }
            }
            let ova = Search::of(&ovas, &episode, &[]);
            if ova.gate(&episode, true, &hit(title, "")).0.is_some() {
                ids.push(ovas.id);
            }
            ids
        };
        for title in [
            "Armitage III Dual Matrix (DVD x264 Dual-Audio Opus) [eva]",
            "[Exiled-Destiny] Armitage III Dual Matrix (Movie) [Dual Audio]",
            "[Exiled-Destiny] Armitage III: Dual Matrix [640x480 AC3 5.1 Dual Audio]",
            "Armitage III Dual Matrix (2002) (BDRip 1440x1080p x265 HEVC FLACx4 2.0x2+5.1x2)(Dual Audio)[sxales]",
            "Armitage III Dual-Matrix (Dual Audio and SRT File)",
        ] {
            assert_eq!(taken_by(title), [492], "{title}");
        }
        for title in [
            "Armitage III (DVD x264 Dual-Audio AC3) [eva]",
            "[Exiled-Destiny] Armitage III [DVD Dual-audio]",
            "[Exiled-Destiny] Armitage III Poly Matrix (Movie) [Dub]",
        ] {
            assert!(!taken_by(title).contains(&492), "{title}");
        }
    }

    /// The automatic search's fallback pass, by the looser names too.
    fn takes_by_any_name(entry: &AnimeDetail, title: &str) -> bool {
        Search::extended(entry, &SearchTarget::Single).takes(title)
    }

    /// A film or special that has the show's name, by its title or once the
    /// bracket is gone from it, takes no season, no run of episodes and no
    /// episode of the show, whether AniList relates the two or not.
    #[test]
    fn an_automatic_search_takes_no_season_or_run_for_one_episode() {
        let one_piece = |mut film: AnimeDetail| {
            film.title_english = "ONE PIECE: The Movie".to_string();
            film
        };
        let film = one_piece(detail(
            (459, "ONE PIECE (Movie)", "MOVIE", 1, 2000),
            vec![related("PARENT", (21, "ONE PIECE", "TV", 0, 1999))],
        ));
        let piano = detail((2594, "Piano no Mori", "MOVIE", 1, 2007), vec![]);
        let sao = detail(
            (
                208754,
                "Unanswered//butterfly: Sword Art Online",
                "MOVIE",
                1,
                2026,
            ),
            vec![],
        );
        let mut armitage = detail(
            (492, "Armitage III: DUAL-MATRIX", "MOVIE", 1, 2002),
            vec![related("PREQUEL", (1079, "Armitage III", "OVA", 4, 1995))],
        );
        armitage.title_english = "Armitage III: Dual Matrix".to_string();
        let mut handler = detail(
            (
                101595,
                "Princess Principal: Crown Handler - Chapter 1",
                "MOVIE",
                1,
                2021,
            ),
            vec![related(
                "PREQUEL",
                (98505, "Princess Principal", "TV", 12, 2017),
            )],
        );
        handler.title_english = "Princess Principal: ~Crown Handler~ 1".to_string();
        // Eight shorts AniList lists as a film.
        let mut shorts = detail((198188, "Fujimoto Tatsuki 17-26", "MOVIE", 8, 2025), vec![]);
        shorts.title_english = "Tatsuki Fujimoto 17-26".to_string();
        for (entry, title, taken) in [
            (&film, "0051-0090 One Piece (Kaizoku Fansubs) BATCH", false),
            (
                &film,
                "[df68] One Piece Season 19 (Whole Cake Island) - Part 5 [1080p][x264][JPN][SUB]",
                false,
            ),
            (
                &film,
                "[Yameii] ONE PIECE - S23E01 [English Dub] [CR WEB-DL 1080p H264 AAC] [48610B33]",
                false,
            ),
            (
                &film,
                "[Delta] One Piece - S23E22 [1080p CR-WEB-DL H.264].mkv",
                false,
            ),
            (&film, "[Group] One Piece The Movie [BD 1080p]", true),
            (
                &piano,
                "[neoHEVC] Forest of Piano - Piano no Mori [Season 2] [BD 1080p x265 HEVC AAC] [Dual Audio]",
                false,
            ),
            (&piano, "[Group] Piano no Mori - 05 [1080p]", false),
            (&piano, "[Group] Piano no Mori (2007) [BD 1080p]", true),
            (
                &sao,
                "[Netaro] Sword Art Online S02 (BD 1080p Hi10 Opus) [Dual-Audio]",
                false,
            ),
            (
                &sao,
                "[Beatrice-Raws] Sword Art Online [BDRip 1920x1080 x264 FLAC]",
                false,
            ),
            (
                &sao,
                "[Group] Sword Art Online - Unanswered butterfly [BD 1080p]",
                true,
            ),
            // The entry's own numeral is no season.
            (
                &armitage,
                "Armitage III Dual Matrix (2002) (BDRip 1440x1080p x265 HEVC FLACx4 2.0x2+5.1x2)(Dual Audio)[sxales]",
                true,
            ),
            // The films of its set, and the episodes a film does have.
            (
                &handler,
                "[Pekomux] Princess Principal Crown Handler 1-4 + OVAs [BDRemux 1080p FLAC]",
                true,
            ),
            (
                &shorts,
                "[Erai-raws] Tatsuki Fujimoto 17-26 - 01 ~ 08 [1080p AMZN WEB-DL AVC EAC3][MultiSub] [BATCH]",
                true,
            ),
            (
                &shorts,
                "[Mira] Tatsuki Fujimoto 17-26 - Season 1 - (BD 1080p DD+ x265)",
                true,
            ),
        ] {
            assert_eq!(takes_by_any_name(entry, title), taken, "{title}");
        }
    }

    /// A film whose titles are the show's name and `Movie` is the first of
    /// the show's films, or the one its synonyms number. A title that says
    /// which film it is keeps any number a group gives it.
    #[test]
    fn an_automatic_search_takes_no_later_film_for_one_with_the_shows_name() {
        let titled = |entry: Entry<'_>, english: &str, show: Entry<'_>| {
            let mut film = detail(entry, vec![related("PARENT", show)]);
            film.title_english = english.to_string();
            film
        };
        let one_piece = titled(
            (459, "ONE PIECE (Movie)", "MOVIE", 1, 2000),
            "ONE PIECE: The Movie",
            (21, "ONE PIECE", "TV", 0, 1999),
        );
        let mut shippuuden = titled(
            (2472, "NARUTO: Shippuuden Movie", "MOVIE", 1, 2007),
            "Naruto Shippuden the Movie",
            (1735, "NARUTO: Shippuuden", "TV", 500, 2007),
        );
        shippuuden.relations[0].title_english = "Naruto: Shippuden".to_string();
        shippuuden.synonyms = vec![
            "Naruto Movie 4".to_string(),
            "Naruto Shippuden Movie 01: L'esercito fantasma".to_string(),
        ];
        let sakura = titled(
            (371, "Cardcaptor Sakura Movie", "MOVIE", 1, 1999),
            "Cardcaptor Sakura: The Movie",
            (232, "Cardcaptor Sakura", "TV", 70, 1998),
        );
        // AniList relates it to nothing.
        let mut precure = detail(
            (
                1930,
                "Futari wa Precure: Max Heart (Movie)",
                "MOVIE",
                1,
                2005,
            ),
            vec![],
        );
        precure.title_english = String::new();
        // Named by a group as the second of the TV show's, AniList's third.
        let guardians = titled(
            (
                2144,
                "NARUTO: Dai Koufun! Mikazukijima no Animal Panic Dattebayo!",
                "MOVIE",
                1,
                2006,
            ),
            "Naruto the Movie: Guardians of the Crescent Moon Kingdom",
            (20, "NARUTO", "TV", 220, 2002),
        );
        let conan = titled(
            (
                780,
                "Meitantei Conan: Juuyonbanme no Target",
                "MOVIE",
                1,
                1998,
            ),
            "Detective Conan: The Fourteenth Target",
            (235, "Detective Conan", "TV", 0, 1996),
        );
        // A show's second film, which AniList numbers in its synonyms alone.
        let mut second = titled(
            (9021, "Blue Summer Movie", "MOVIE", 1, 2014),
            "Blue Summer the Movie",
            (9020, "Blue Summer", "TV", 12, 2012),
        );
        second.synonyms = vec!["Blue Summer Movie 02".to_string()];
        for (film, title, taken) in [
            (
                &one_piece,
                "[A&C] One Piece - Movie 9 - (BD 1080p HEVC) [Multi-Subs]",
                false,
            ),
            (
                &one_piece,
                "[A&C] One Piece - Movie 10 - (BD 1080p HEVC) [Multi-Audio-Subs]",
                false,
            ),
            (
                &one_piece,
                "[A&C] One Piece - S00E04 - Movie 02 (BD 1080p HEVC) [Multi-Subs] [v2]",
                false,
            ),
            (
                &one_piece,
                "[A&C] One Piece - Movie 01 (BD 1080p HEVC) [Multi-Subs] [v2]",
                true,
            ),
            (
                &one_piece,
                "[A&C] One Piece - S00E02 - Movie 01 (BD 1080p HEVC) [Multi-Subs] [v2]",
                true,
            ),
            (
                &shippuuden,
                "[Doki] Naruto Shippuuden Movie 6 - Road to Ninja (1920x1038 Hi10P BD FLAC) [E720944A].mkv",
                false,
            ),
            // The fourth of the show's own, not of all Naruto films.
            (
                &shippuuden,
                "Naruto Shippuden the Movie 4 - The Lost Tower [BD 720p][Kametsu]",
                false,
            ),
            (
                &shippuuden,
                "[youshikibi] Naruto Shippuden - The Movie 1 (BD 1280x688 H.264 AC3).mp4",
                true,
            ),
            (
                &precure,
                "Futari wa Precure Max Heart Movie 2 [BD 1080p][HugMan]",
                false,
            ),
            (&sakura, "[8bit] Cardcaptor Sakura the Movie 2", false),
            (
                &sakura,
                "[Koten_Gars] Cardcaptor Sakura: The Movie [JP.BD][Hi10][1080p][AC3+DTS-HD MA] (Dual Audio)",
                true,
            ),
            (
                &guardians,
                "Naruto Movie 2 - Guardians Of The Crescent Moon Kingdom [BD 1080p]",
                true,
            ),
            (
                &conan,
                "Detective Conan Movie 02 The Fourteenth Target [BD 1080p]",
                true,
            ),
            (&second, "[Group] Blue Summer - Movie 2 [BD 1080p]", true),
            (&second, "[Group] Blue Summer - Movie 3 [BD 1080p]", false),
        ] {
            assert_eq!(takes_by_any_name(film, title), taken, "{title}");
        }

        // The report says which film it is, and a person still sees it.
        let search = Search::of(&one_piece, &SearchTarget::Single, &[]);
        let title = "[A&C] One Piece - Movie 9 - (BD 1080p HEVC) [Multi-Subs]";
        let (_, diag) = search.gate(&SearchTarget::Single, true, &hit(title, ""));
        assert_eq!(
            diag.unnumbered,
            vec![(title.to_string(), "movie 9 of the show".to_string())]
        );
        assert!(
            search
                .gate(&SearchTarget::Single, false, &hit(title, ""))
                .0
                .is_some()
        );
    }

    /// A title that ends with `Movie` is the first film of what stands before
    /// it, also when the show has another name on AniList, the release spells
    /// the name apart, or the number is written another way.
    #[test]
    fn an_automatic_search_takes_no_later_film_by_any_spelling() {
        let titled = |entry: Entry<'_>, english: &str, synonyms: &[&str], other| {
            let mut film = detail(entry, vec![other]);
            film.title_english = english.to_string();
            film.synonyms = synonyms.iter().map(|s| s.to_string()).collect();
            film
        };
        let patlabor = titled(
            (1095, "Kidou Keisatsu Patlabor: The Movie", "MOVIE", 1, 1989),
            "Patlabor: The Movie",
            &[
                "Kidou Keisatsu Patlabor Gekijouban",
                "Patlabor 1: The Movie",
                "Patlabor: The Mobile Police",
                "Mobile Police Patlabor: The Movie",
            ],
            related("PREQUEL", (1288, "Kidou Keisatsu Patlabor", "OVA", 7, 1988)),
        );
        let sakura = titled(
            (371, "Cardcaptor Sakura Movie", "MOVIE", 1, 1999),
            "Cardcaptor Sakura: The Movie",
            &["Card Captor Sakura"],
            related("PARENT", (232, "Cardcaptor Sakura", "TV", 70, 1998)),
        );
        let yamato = titled(
            (711, "Uchuu Senkan Yamato (Movie)", "MOVIE", 1, 1977),
            "Space Battleship Yamato",
            &[],
            related("PARENT", (1650, "Uchuu Senkan Yamato", "TV", 26, 1974)),
        );
        let psycho = titled(
            (20514, "PSYCHO-PASS Movie", "MOVIE", 1, 2015),
            "PSYCHO-PASS: The Movie",
            &[],
            related("PREQUEL", (20513, "PSYCHO-PASS 2", "TV", 11, 2014)),
        );
        let keroro = titled(
            (2407, "Keroro Gunsou Movie 1", "MOVIE", 1, 2006),
            "Sergeant Keroro: The Super Duper Movie",
            &["Keroro Gunsou the Movie"],
            related("PARENT", (516, "Keroro Gunsou", "TV", 358, 2004)),
        );
        let one_piece = titled(
            (459, "ONE PIECE (Movie)", "MOVIE", 1, 2000),
            "ONE PIECE: The Movie",
            &[],
            related("PARENT", (21, "ONE PIECE", "TV", 0, 1999)),
        );
        // A name of its own beside the show's, and a group's number for it.
        let the_last = titled(
            (16870, "THE LAST: NARUTO THE MOVIE", "MOVIE", 1, 2014),
            "The Last: Naruto the Movie",
            &[],
            related("PARENT", (1735, "NARUTO: Shippuuden", "TV", 500, 2007)),
        );
        // A second film with no other title, by its synonym.
        let second = titled(
            (9021, "Kidou Blue Summer Movie", "MOVIE", 1, 2014),
            "Blue Summer the Movie",
            &["Blue Summer Movie 02"],
            related("PARENT", (9020, "Kidou Blue Summer", "TV", 12, 2012)),
        );
        for (film, title, taken) in [
            (&patlabor, "[Group] Patlabor the Movie 2 [BD 1080p]", false),
            (&patlabor, "[Group] Patlabor the Movie 1 [BD 1080p]", true),
            (
                &patlabor,
                "Patlabor the Movie (1989) (BDRip 1912x1036p x265 HEVC TrueHD, FLAC, AAC 5.1x2+2.0)(Triple Audio)[sxales](v2)",
                true,
            ),
            (
                &sakura,
                "[Group] Card Captor Sakura Movie 2 [BD 1080p]",
                false,
            ),
            (
                &sakura,
                "[naiyas] Cardcaptor Sakura | Card Captor Sakura Movie - I 1999 (BD 1080p HEVC - 10 FLAC-AC3 Dual Audio).mkv",
                true,
            ),
            (
                &yamato,
                "[Group] Space Battleship Yamato Movie 2 [BD 1080p]",
                false,
            ),
            (
                &yamato,
                "[Group] Space Battleship Yamato Movie [BD 1080p]",
                true,
            ),
            (&psycho, "[Group] Psycho-Pass Movie 2 [BD 1080p]", false),
            (
                &psycho,
                "[Judas] Psycho-Pass - Movie 01 [BD 1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs]",
                true,
            ),
            (&keroro, "[Group] Keroro Gunsou Movie 2 [BD 1080p]", false),
            (&keroro, "[Group] Keroro Gunsou Movie 1 [BD 1080p]", true),
            (&one_piece, "[Group] One Piece Movie - 09 [BD 1080p]", false),
            (&one_piece, "[Group] One Piece 9th Movie [BD 1080p]", false),
            (
                &one_piece,
                "[Group] One Piece Movie No. 9 [BD 1080p]",
                false,
            ),
            (&one_piece, "[Group] One Piece Movie (9) [BD 1080p]", false),
            (&one_piece, "[Group] One Piece Movie - 01 [BD 1080p]", true),
            (
                &the_last,
                "[Group] The Last - Naruto the Movie (Movie 10) [BD 1080p]",
                true,
            ),
            (&second, "[Group] Blue Summer the Movie 2 [BD 1080p]", true),
            (&second, "[Group] Blue Summer the Movie 3 [BD 1080p]", false),
        ] {
            assert_eq!(takes_by_any_name(film, title), taken, "{title}");
        }
    }

    /// The older OVA series has the first half of the film's title, and
    /// groups number its episodes. A run of them is not the film.
    #[test]
    fn an_automatic_search_for_a_film_takes_no_run_of_ovas() {
        let mut film = detail(
            (492, "Armitage III: DUAL-MATRIX", "MOVIE", 1, 2002),
            vec![related("PREQUEL", (1079, "Armitage III", "OVA", 4, 1995))],
        );
        film.title_english = "Armitage III: Dual Matrix".to_string();
        film.synonyms = vec!["Amiteeji the Third Gekijouban".to_string()];
        let search = Search::of(&film, &SearchTarget::Single, &[]);
        for (title, taken) in [
            ("[TOMA] Armitage III OVA 1-4 MKV", false),
            ("[Sasuke] Armitage III All Ovas [DVD]", false),
            ("[Exiled-Destiny] Armitage III OAV [Dual Audio]", false),
            ("Armitage III (DVD x264 Dual-Audio AC3) [eva]", false),
            ("Armitage III Dual-Matrix (Dual Audio and SRT File)", true),
            (
                "Armitage III Dual Matrix (2002) (BDRip 1440x1080p x265 HEVC FLACx4 2.0x2+5.1x2)(Dual Audio)[sxales]",
                true,
            ),
        ] {
            assert_eq!(search.takes(title), taken, "{title}");
            assert_eq!(takes_by_any_name(&film, title), taken, "{title}");
        }
    }

    /// The same for a one-episode OVA or special: a pack of the show's others
    /// is not it, whatever its synonyms say.
    #[test]
    fn an_automatic_search_for_a_special_takes_no_run_of_specials() {
        let titled = |entry: Entry<'_>, english: &str, synonyms: &[&str], relations| {
            let mut special = detail(entry, relations);
            special.title_english = english.to_string();
            special.synonyms = synonyms.iter().map(ToString::to_string).collect();
            special
        };
        let one_punch = titled(
            (21386, "One Punch Man: Road to Hero", "OVA", 1, 2015),
            "One-Punch Man: Road to Hero",
            &["One Punch Man OVA 1"],
            vec![related("SEQUEL", (21087, "One Punch Man", "TV", 12, 2015))],
        );
        let tamayura = titled(
            (
                11793,
                "Tamayura: hitotose - Attakai Kaze no Omoide Nanode",
                "SPECIAL",
                1,
                2012,
            ),
            "",
            &["Tamayura: Hitotose OVA", "Tamayura (TV) OVA"],
            vec![related(
                "PARENT",
                (10232, "Tamayura: hitotose", "TV", 12, 2011),
            )],
        );
        let love_ru = titled(
            (
                100659,
                "To LOVE-Ru: Multiplication - Mae kara Ushiro kara",
                "OVA",
                1,
                2017,
            ),
            "",
            &["To LOVE-Ru (2017)"],
            vec![related(
                "PREQUEL",
                (21853, "To LOVE-Ru Darkness 2nd OVA", "OVA", 3, 2016),
            )],
        );
        let yamada = titled(
            (20359, "Yamada-kun to 7-nin no Majo (ONA)", "ONA", 1, 2013),
            "",
            &["Yamada-kun and the 7 Witches"],
            vec![],
        );
        // The pack holds this one, and its title doesn't say so.
        let haganai = titled(
            (
                10897,
                "Boku wa Tomodachi ga Sukunai Episode 0: Yaminabe wa Bishoujo ga Zannen na Nioi",
                "OVA",
                1,
                2011,
            ),
            "Haganai: Episode 0",
            &["Boku wa Tomodachi ga Sukunai OVA", "Haganai OVA"],
            vec![related(
                "SEQUEL",
                (10719, "Boku wa Tomodachi ga Sukunai", "TV", 12, 2011),
            )],
        );
        for (special, title, taken) in [
            (
                &one_punch,
                "[Group] One Punch Man OVA 1-6 [BD 1080p]",
                false,
            ),
            (&one_punch, "[Group] One Punch Man OVA 1 [BD 1080p]", true),
            (
                &one_punch,
                "[Group] One Punch Man - Road to Hero [BD 1080p]",
                true,
            ),
            (&tamayura, "[Group] Tamayura OVA - 01-02 [BD 1080p]", false),
            (&love_ru, "[Group] To LOVE-Ru OVA 1-6 [DVD]", false),
            (
                &love_ru,
                "[Group] To LOVE-Ru: Multiplication - Mae kara Ushiro kara [BD 1080p]",
                true,
            ),
            (
                &yamada,
                "[Group] Yamada-kun to 7-nin no Majo OVA - 01 ~ 02 [1080p]",
                false,
            ),
            (&haganai, "[Group] Haganai OVA 1 - 2 [BD 1080p]", false),
        ] {
            assert_eq!(takes_by_any_name(special, title), taken, "{title}");
        }
    }

    /// A film with a name of its own keeps the number a group puts behind it,
    /// also when another of its titles ends with `Movie`, and a tag behind the
    /// title is no number.
    #[test]
    fn an_automatic_search_takes_a_later_film_by_its_own_name_and_number() {
        let titled = |entry: Entry<'_>, english: &str, show: (&str, Entry<'_>, &str)| {
            let (relation, show, show_english) = show;
            let mut film = detail(entry, vec![related(relation, show)]);
            film.title_english = english.to_string();
            film.relations[0].title_english = show_english.to_string();
            film
        };
        let jujutsu = titled(
            (
                192809,
                "Jujutsu Kaisen: Kaigyoku・Gyokusetsu",
                "MOVIE",
                1,
                2025,
            ),
            "JUJUTSU KAISEN: Hidden Inventory / Premature Death – The Movie",
            (
                "ALTERNATIVE",
                (145064, "Jujutsu Kaisen 2nd Season", "TV", 23, 2023),
                "JUJUTSU KAISEN Season 2",
            ),
        );
        let evangelion = titled(
            (3786, "Shin Evangelion Movie:||", "MOVIE", 1, 2021),
            "Evangelion: 3.0+1.0 Thrice Upon a Time",
            (
                "PREQUEL",
                (3785, "Evangelion Shin Movie: Kyuu", "MOVIE", 1, 2012),
                "Evangelion: 3.0 You Can (Not) Redo",
            ),
        );
        let entei = titled(
            (
                1118,
                "Pocket Monsters: Kesshoutou no Teiou ENTEI",
                "MOVIE",
                1,
                2000,
            ),
            "Pokémon 3: The Movie",
            (
                "PARENT",
                (527, "Pocket Monsters", "TV", 276, 1997),
                "Pokémon",
            ),
        );
        let the_last = titled(
            (16870, "THE LAST: NARUTO THE MOVIE", "MOVIE", 1, 2014),
            "The Last: Naruto the Movie",
            (
                "PARENT",
                (1735, "NARUTO: Shippuuden", "TV", 500, 2007),
                "Naruto: Shippuden",
            ),
        );
        // The name behind the colon is the show's too.
        let milky = titled(
            (
                204949,
                "Ginga Tokkyuu Milky☆Subway: Kakueki Teisha Gekijou Yuki",
                "MOVIE",
                1,
                2026,
            ),
            "Milky☆Subway: The Galactic Limited Express – the Movie",
            (
                "ALTERNATIVE",
                (189069, "Ginga Tokkyuu Milky☆Subway", "TV_SHORT", 12, 2025),
                "Milky☆Subway: The Galactic Limited Express",
            ),
        );
        // The second is "The Super Duper Movie 2".
        let keroro = titled(
            (2407, "Keroro Gunsou Movie 1", "MOVIE", 1, 2006),
            "Sergeant Keroro: The Super Duper Movie",
            (
                "PARENT",
                (516, "Keroro Gunsou", "TV", 358, 2004),
                "Sgt. Frog",
            ),
        );
        // "The Motion Picture" says no more than `Movie`.
        let clannad = titled(
            (1723, "Clannad Movie", "MOVIE", 1, 2007),
            "Clannad: The Motion Picture",
            ("PARENT", (2167, "Clannad", "TV", 23, 2007), "Clannad"),
        );
        for (film, title, taken) in [
            (
                &jujutsu,
                "[Group] Jujutsu Kaisen - Kaigyoku Gyokusetsu (Movie 2) [BD 1080p]",
                true,
            ),
            (
                &jujutsu,
                "[Group] Jujutsu Kaisen - Kaigyoku Gyokusetsu Movie 2 [BD 1080p]",
                true,
            ),
            (
                &jujutsu,
                "[Group] Jujutsu Kaisen - Hidden Inventory Premature Death (Movie 2) [BD 1080p]",
                true,
            ),
            (&jujutsu, "[Group] Jujutsu Kaisen Movie 3 [BD 1080p]", false),
            (
                &evangelion,
                "[Group] Evangelion 3.0+1.0 Thrice Upon a Time (Movie 4) [BD 1080p]",
                true,
            ),
            (
                &entei,
                "[Group] Pocket Monsters - Kesshoutou no Teiou Entei (Movie 3) [BD 1080p]",
                true,
            ),
            (
                &the_last,
                "[Group] Naruto Movie 10 - The Last - Naruto the Movie [10bit BD 1080p]",
                true,
            ),
            (
                &the_last,
                "[Group] Naruto Movie 10 - The Last - Naruto the Movie [10-bit BD 1080p]",
                true,
            ),
            (
                &milky,
                "[Group] Milky Subway - The Galactic Limited Express (Movie 2) [BD 1080p]",
                false,
            ),
            (
                &milky,
                "[Group] Milky Subway The Galactic Limited Express the Movie 2 [10bit BD]",
                false,
            ),
            (
                &keroro,
                "[Group] Sergeant Keroro The Super Duper Movie 2 [BD 1080p]",
                false,
            ),
            (
                &clannad,
                "[Group] Clannad The Motion Picture (Movie 2) [BD 1080p]",
                false,
            ),
        ] {
            assert_eq!(takes_by_any_name(film, title), taken, "{title}");
        }
    }

    /// A film that one of its titles calls `Movie 1` takes no later one by its
    /// other title, which is the later films' name too.
    #[test]
    fn an_automatic_search_takes_no_later_film_for_one_called_movie_1() {
        let training = related(
            "PREQUEL",
            (166240, "Kimetsu no Yaiba: Hashira Geiko-hen", "TV", 8, 2024),
        );
        let mut second = related(
            "SEQUEL",
            (
                195200,
                "Kimetsu no Yaiba: Mugenjou-hen Movie 2",
                "MOVIE",
                1,
                2027,
            ),
        );
        second.title_english = "Demon Slayer: Kimetsu no Yaiba Infinity Castle Part 2".to_string();
        for relations in [vec![training.clone()], vec![training, second]] {
            let title = "Kimetsu no Yaiba: Mugenjou-hen Movie 1 - Akaza Sairai";
            let mut film = detail((178788, title, "MOVIE", 1, 2025), relations);
            film.title_english = "Demon Slayer: Kimetsu no Yaiba Infinity Castle".to_string();
            let search = Search::of(&film, &SearchTarget::Single, &[]);
            for (title, taken) in [
                (
                    "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle Movie 2 [BD 1080p]",
                    false,
                ),
                (
                    "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle (Movie 2) [BD 1080p]",
                    false,
                ),
                (
                    "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle Movie 3 [BD 1080p]",
                    false,
                ),
                (
                    "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle 2 [BD 1080p]",
                    false,
                ),
                (
                    "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle 1 [BD 1080p]",
                    true,
                ),
                (
                    "Demon Slayer Kimetsu no Yaiba Infinity Castle 1080p WEB-DL AAC2.0 H.264-Group (Kimetsu no Yaiba: Mugenjou-hen Movie 2, Multi-Subs)",
                    false,
                ),
                (
                    "Demon Slayer Kimetsu No Yaiba Infinity Castle 2025 1080p WEB-DL H 264-Cassu",
                    true,
                ),
                (
                    "[ToonsHub] Demon Slayer Kimetsu no Yaiba Infinity Castle (2025) 1080p BILI WEB-DL AAC2.0 H.264 (Kimetsu no Yaiba: Mugenjou-hen Movie 1 - Akaza Sairai, Multi-Subs)",
                    true,
                ),
                (
                    "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle (Movie 2) (Kimetsu no Yaiba: Mugenjou-hen Movie 1) [BD 1080p]",
                    true,
                ),
            ] {
                assert_eq!(search.takes(title), taken, "{title}");
                assert_eq!(takes_by_any_name(&film, title), taken, "{title}");
            }
            // A person still sees it.
            let later = "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle Movie 2 [BD 1080p]";
            assert!(search.listed(&SearchTarget::Single, later).is_some());
        }
    }

    /// The first recap film is called `Re:`, which the word `Recap` in the
    /// second one's releases begins with. A tag before the film's own name
    /// keeps its part from `identify`.
    #[test]
    fn an_automatic_search_takes_no_second_recap_for_the_first() {
        let show = related("PARENT", (130003, "Bocchi the Rock!", "TV", 12, 2022));
        let film = |id, title: &str, english: &str, synonyms: [&str; 3], relations| {
            let mut film = detail((id, title, "MOVIE", 1, 2024), relations);
            film.title_english = english.to_string();
            film.synonyms = synonyms.map(String::from).to_vec();
            film
        };
        let as_related = |relation, film: &AnimeDetail| {
            let entry = (film.id, film.title_romaji.as_str(), "MOVIE", 1, 2024);
            let mut entry = related(relation, entry);
            entry.title_english = film.title_english.clone();
            entry
        };
        let mut first = film(
            165253,
            "Bocchi the Rock! Re:",
            "BOCCHI THE ROCK! Recap Part 1",
            [
                "Gekijou Soushuu-hen Bocchi the Rock! - Zenpen",
                "BOCCHI THE ROCK! Movie 1",
                "BOCCHI THE ROCK! THEATER COMPILATION",
            ],
            vec![show.clone()],
        );
        let mut second = film(
            171099,
            "Bocchi the Rock! Re:Re:",
            "BOCCHI THE ROCK! Recap Part 2",
            [
                "Gekijou Soushuu-hen Bocchi the Rock! - Kouhen",
                "BOCCHI THE ROCK! Movie 2",
                "BOCCHI THE ROCK! THEATER COMPILATION",
            ],
            vec![show],
        );
        let sequel = as_related("SEQUEL", &second);
        second.relations.push(as_related("PREQUEL", &first));
        first.relations.push(sequel);

        for (title, part) in [
            (
                "BOCCHI THE ROCK S06E00 BOCCHI THE ROCK Recap Part 1 1080p CR WEB-DL AAC2.0 H 264-VARYG (Bocchi the Rock!, Multi-Subs)",
                1,
            ),
            (
                "BOCCHI THE ROCK S06E00 BOCCHI THE ROCK Recap Part 2 1080p CR WEB-DL AAC2.0 H 264-VARYG (Bocchi the Rock!, Multi-Subs)",
                2,
            ),
            (
                "[ToonsHub] BOCCHI THE ROCK! Recap Part 1 (2024) 1080p CR WEB-DL AAC2.0 H.264 (Bocchi the Rock! Re:, Multi-Subs)",
                1,
            ),
            (
                "[ToonsHub] BOCCHI THE ROCK! Recap Part 2 (2024) 1080p CR WEB-DL AAC2.0 H.264 (Bocchi the Rock! Re:Re:, Multi-Subs)",
                2,
            ),
            (
                "Bocchi the Rock! Re (2024) 1080p WEB H.265 E-AC-3 -Tsundere-Raws (AMZN) (VOSTFR, Multi-Subs, Bocchi the Rock! Movie)",
                1,
            ),
            (
                "Bocchi the Rock! Re Re (2024) 1080p WEB H.265 E-AC-3 -Tsundere-Raws (AMZN) (VOSTFR, Multi-Subs, Bocchi the Rock! Movie)",
                2,
            ),
        ] {
            for (film, own) in [(&first, 1), (&second, 2)] {
                let search = Search::of(film, &SearchTarget::Single, &[]);
                assert_eq!(search.takes(title), part == own, "film {own}: {title}");
                assert_eq!(
                    takes_by_any_name(film, title),
                    part == own,
                    "film {own}: {title}"
                );
            }
        }
    }

    /// A name a user gives the first part is the set's, and the numbers after
    /// it are the later parts', also when AniList relates none.
    #[test]
    fn an_alternate_title_lets_no_later_episode_through() {
        let first = |relations| {
            let title = "JoJo no Kimyou na Bouken: Steel Ball Run - 1st STAGE";
            let entry = detail((190327, title, "ONA", 1, 2026), relations);
            let mut search = Search::of(&entry, &SearchTarget::Single, &[]);
            search.own_aliases.push("Steel Ball Run".to_string());
            search.aliases.push("Steel Ball Run".to_string());
            search
        };
        let sequel = "JoJo no Kimyou na Bouken: Steel Ball Run - 2nd & 3rd STAGE";
        let alone = first(vec![]);
        let related = first(vec![related("SEQUEL", (210482, sequel, "ONA", 11, 2026))]);
        for search in [&alone, &related] {
            assert!(!search.takes("[Some-Stuffs] Steel Ball Run - 05 (1080p) [A96A9DB2]"));
            assert!(search.takes("[Some-Stuffs] Steel Ball Run - 01 (1080p) [A96A9DB2]"));
        }
        // Its own title in full is no other part's.
        assert!(related.takes(
            "[Group] JoJo no Kimyou na Bouken: Steel Ball Run - 1st STAGE - S06E02 [1080p]"
        ));
    }

    /// A batch search for an OVA of several episodes. A pack of the show's
    /// season is the show's, whatever extras it lists.
    #[test]
    fn a_batch_search_for_an_ova_takes_no_season_of_the_show() {
        let mut punch = detail(
            (21416, "One Punch Man OVA", "OVA", 6, 2016),
            vec![related("PARENT", (21087, "One Punch Man", "TV", 12, 2015))],
        );
        punch.title_english = "One-Punch Man OVA".to_string();
        let mut show = related(
            "PREQUEL",
            (149939, "Ranma 1/2: Nettou-hen", "TV", 143, 1989),
        );
        show.title_english = "Ranma ½ (1989)".to_string();
        let mut ranma = detail((1007, "Ranma 1/2 (OVA)", "OVA", 6, 1993), vec![show]);
        ranma.title_english = "Ranma ½ (OVA)".to_string();
        for (ova, title, taken) in [
            (
                &punch,
                "[0x539] One Punch Man S01 (Season 1 + OVAs + OAD)",
                false,
            ),
            (&punch, "[Group] One Punch Man OVA 01-06 [BD 1080p]", true),
            (
                &ranma,
                "[BBT-RMX] Ranma ½ Season 1 (BD 1080p x264 Hi10P FLAC) | Ranma 1/2",
                false,
            ),
            (&ranma, "[Group] Ranma ½ OVA 01-06 [DVD 480p]", true),
        ] {
            let search = Search::of(ova, &SearchTarget::Single, &[]);
            assert_eq!(search.takes(title), taken, "{title}");
        }
    }

    /// An OVA or special of several episodes right after it was added, with no
    /// more than AniList's own relations known: the show of its name is not
    /// among them. A season's pack is the show's in every automatic search,
    /// and the entry's own releases, named `S01` or not, stay its.
    #[test]
    fn an_ova_of_several_episodes_takes_no_season_before_its_show_is_known() {
        let mut quintuplets = detail(
            (177191, "Go-toubun no Hanayome *", "SPECIAL", 2, 2024),
            vec![related(
                "PREQUEL",
                (131520, "Go-toubun no Hanayome Movie", "MOVIE", 1, 2022),
            )],
        );
        quintuplets.title_english = "The Quintessential Quintuplets Specials 2".to_string();
        let mut magus = detail((148584, "Mahoyome Specials", "SPECIAL", 6, 2018), vec![]);
        magus.title_english = String::new();
        magus.synonyms = vec!["The Ancient Magus' Bride".to_string()];
        let hellsing = detail(
            (777, "Hellsing Ultimate", "OVA", 10, 2006),
            vec![related("ALTERNATIVE", (270, "Hellsing", "TV", 13, 2001))],
        );
        let macross = detail((194, "Macross Zero", "OVA", 5, 2002), vec![]);
        let mut diebuster = detail(
            (1002, "Top wo Nerae 2! DIEBUSTER", "OVA", 6, 2004),
            vec![related(
                "PREQUEL",
                (949, "Top wo Nerae! GunBuster", "OVA", 6, 1988),
            )],
        );
        diebuster.title_english = "Gunbuster 2: Diebuster".to_string();
        let arrest = detail(
            (1577, "You're Under Arrest!", "OVA", 4, 1994),
            vec![related(
                "SEQUEL",
                (1372, "You're Under Arrest! (TV)", "TV", 47, 1996),
            )],
        );
        for (entry, title, taken) in [
            (
                &quintuplets,
                "[Judas] Go-toubun no Hanayome (The Quintessential Quintuplets) (Season 1) [BD 1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs]",
                false,
            ),
            (
                &quintuplets,
                "[SubsPlease] Go-toubun no Hanayome S2 (01-12) (1080p) [Batch]",
                false,
            ),
            (
                &quintuplets,
                "[Group] Go-toubun no Hanayome * [BD 1080p] [Batch]",
                true,
            ),
            (
                &magus,
                "The.Ancient.Magus'.Bride.S01.1080p.Blu-Ray.10-Bit.Dual-Audio.TrueHD.x265-iAHD",
                false,
            ),
            (
                &hellsing,
                "[Anime Time] Hellsing Ultimate (Season 01) [BD] [Dual Audio][1080p][HEVC 10bit x265][Opus][Eng Sub]",
                true,
            ),
            // A season by TVDB's count, and the entry's own title.
            (
                &diebuster,
                "[Okay-Subs] Gunbuster S2 (BD 1080p) | Top wo Nerae 2! Diebuster",
                true,
            ),
            // The show has the same title. The year says which it is.
            (
                &arrest,
                "You're.Under.Arrest.1994.S01.1080p.BluRay.Dual-Audio.Opus.2.0.x265-YURASUKA (Taiho Shichau zo OVA)",
                true,
            ),
            (
                &arrest,
                "[Exiled-Destiny] You're Under Arrest Season 2 (Subbed)",
                false,
            ),
            (
                &macross,
                "[NOGRP] Macross Zero Season 1 (BD 1080p x264 Hi10P TrueHD)",
                true,
            ),
        ] {
            // The batch search and an entry with no episode count yet look for
            // the whole entry, by every name in the fallback pass.
            let mut search = Search::of(entry, &SearchTarget::Single, &[]);
            search.aliases.extend(collect_extended_aliases(entry));
            assert_eq!(search.takes(title), taken, "{title}");
        }

        // The upgrade search looks for one episode and takes packs too.
        let refused = |entry: &AnimeDetail, title: &str| {
            let target = SearchTarget::Episode(1);
            Search::of(entry, &target, &[])
                .gate
                .whole_entry_refusal(title, &target)
        };
        assert_eq!(
            refused(
                &quintuplets,
                "[SubsPlease] Go-toubun no Hanayome S1 (01-12) (1080p) [Batch]"
            ),
            Some(rss::WholeEntryRefusal::MoreThanOne)
        );
        for title in [
            "[Group] Go-toubun no Hanayome S01E01 [1080p]",
            "[Group] Go-toubun no Hanayome * - 01 [1080p]",
        ] {
            assert_eq!(refused(&quintuplets, title), None, "{title}");
        }
    }

    /// AniList lists the titles of its three episodes as the OVA's synonyms,
    /// and the show's short name as a film's.
    #[test]
    fn a_one_word_synonym_of_a_side_entry_is_not_its_name() {
        let mut ova = detail(
            (124756, "Golden Kamuy 2nd Season OVA", "OVA", 3, 2019),
            vec![related(
                "PARENT",
                (102977, "Golden Kamuy 2nd Season", "TV", 12, 2018),
            )],
        );
        ova.synonyms = vec![
            "モンスター".into(),
            "Monster".into(),
            "Shidon Doubutsuki".into(),
            "Golden Kamui 2nd Season OVA".into(),
        ];
        let first = SearchTarget::Episode(1);
        let search = Search::extended(&ova, &first);
        let takes = |title: &str| search.gate(&first, true, &hit(title, "")).0.is_some();
        for title in [
            "[sam] Monster (2004) - 01 (DVD 572p HEVC x265 10-bit AC-3) [Dual-Audio]",
            "[Group] Monster - 01 [DVD 480p]",
            "[Group] モンスター - 01 [DVD 480p]",
        ] {
            assert!(!takes(title), "{title}");
        }
        for title in [
            "[Group] Golden Kamui 2nd Season OVA - 01 [1080p]",
            "[Group] Shidon Doubutsuki - 01 [1080p]",
        ] {
            assert!(takes(title), "{title}");
        }

        let mut film = detail(
            (21706, "High School Fleet Movie", "MOVIE", 1, 2020),
            vec![related(
                "PREQUEL",
                (21514, "High School Fleet", "TV", 12, 2016),
            )],
        );
        film.synonyms = vec!["Haifuri".into(), "Haifuri Movie".into()];
        let search = Search::extended(&film, &SearchTarget::Single);
        assert!(!search.takes("[Group] Haifuri [BD 1080p]"));
        assert!(search.takes("[Group] Haifuri Movie [BD 1080p]"));
    }

    /// The word is a name where no series comes before the entry, where the
    /// entry can be a season itself, and where only its own titles have it.
    #[test]
    fn a_one_word_synonym_names_an_entry_that_comes_beside_no_series() {
        let relation = |id, title, format, episodes| {
            vec![related("PREQUEL", (id, title, format, episodes, 1988))]
        };
        for (entry, synonym) in [
            (
                detail(
                    (820, "Ginga Eiyuu Densetsu", "OVA", 110, 1988),
                    relation(
                        3014,
                        "Ginga Eiyuu Densetsu: Waga Yuku wa Hoshi no Taikai",
                        "MOVIE",
                        1,
                    ),
                ),
                "LoGH",
            ),
            (
                detail(
                    (5114, "Tensei Alpha 2", "TV", 12, 1990),
                    relation(1, "Tensei Alpha", "TV", 12),
                ),
                "Tenal",
            ),
            (
                detail(
                    (1002, "Top wo Nerae 2! DIEBUSTER", "OVA", 6, 2004),
                    relation(949, "Top wo Nerae! GunBuster", "OVA", 6),
                ),
                "DieBuster",
            ),
        ] {
            let mut entry = entry;
            entry.synonyms = vec![synonym.into()];
            let aliases = collect_extended_aliases_for_episode(&entry);
            assert!(aliases.iter().any(|alias| alias == synonym), "{synonym}");
        }
    }

    /// A series' disc release names no episode, like a film's one
    /// release, and the `Single` target asks for no episode: the
    /// 25-episode series' BD was grabbed for the 2013 film of the same
    /// name, and for a one-episode OVA or special of a series.
    #[test]
    fn an_automatic_search_leaves_a_title_a_series_of_the_same_name_can_claim() {
        let film = lwa_film();
        let search = Search::of(&film, &SearchTarget::Single, &[]);
        for title in [
            "[Asenshi] Little Witch Academia [BD 810p AAC]",
            "[Cleo] Little Witch Academia [Dual Audio 10bit BD1080p][HEVC-x265]",
            // Titled as a pack, it is the series' all the same.
            "[MiniMTBB] Little Witch Academia S1 (BD 1080p)",
        ] {
            let (kept, diag) = search.gate(&SearchTarget::Single, true, &hit(title, ""));
            assert!(kept.is_none(), "{title}");
            assert_eq!(
                diag.unnumbered,
                vec![(
                    title.to_string(),
                    "also Little Witch Academia (TV)".to_string()
                )],
                "{title}"
            );
        }

        // A one-episode OVA and special beside the series they belong to.
        for (entry, series, title) in [
            (
                (102090, "Yuru Yuri,", "OVA", 1, 2019),
                (10495, "Yuru Yuri", "TV", 12, 2011),
                "[Yousei-raws] Yuru Yuri [BDrip 1920x1080 x264 FLAC]",
            ),
            (
                (140700, "Sorairo Utility", "SPECIAL", 1, 2021),
                (174596, "Sorairo Utility (TV)", "TV", 12, 2025),
                "[Polarwindz] Sorairo Utility (BD 1080p HEVC Opus)",
            ),
        ] {
            let entry = detail(entry, vec![related("ALTERNATIVE", series)]);
            let search = Search::of(&entry, &SearchTarget::Single, &[]);
            assert!(!search.takes(title), "{title}");
        }

        // A series with its OVA is a pack, whoever it is named like.
        let ova = detail(
            (107138, "Watashi ni Tenshi ga Maiorita! OVA", "OVA", 1, 2019),
            vec![],
        );
        let search = Search::of(&ova, &SearchTarget::Single, &[]);
        let title = "BD Watashi ni Tenshi ga Maiorita! + OVA";
        let (kept, diag) = search.gate(&SearchTarget::Single, true, &hit(title, ""));
        assert!(kept.is_none(), "{title}");
        assert_eq!(
            diag.unnumbered,
            vec![(title.to_string(), "a series with its specials".to_string())]
        );
        let report = diag.describe("release").expect("a report line");
        assert_eq!(
            report,
            "1 release(s) could be a whole series, or another show or film of the same name, for example \"BD Watashi ni Tenshi ga Maiorita! + OVA\" (a series with its specials). Interactive search still lists them."
        );
    }

    /// A remake on the air under the name of a series that has ended: the
    /// upload date says whose a release with no year can be.
    #[test]
    fn an_automatic_search_leaves_a_release_a_later_show_can_claim() {
        let mut original = detail(
            (516, "Keroro Gunsou", "TV", 358, 2004),
            vec![related(
                "ALTERNATIVE",
                (216557, "Keroro Gunsou☆", "TV", 0, 2026),
            )],
        );
        original.end_year = Some(2011);
        original.relations[0].episodes = None;
        let target = SearchTarget::Episode(11);
        let search = Search::of(&original, &target, &[]);
        let gate = |automatic, title: &str, posted: &str| {
            let mut release = hit(title, "");
            release.upload_date = posted.to_string();
            search.gate(&target, automatic, &release)
        };
        let title = "[Doomdos] - Keroro Gunsou - S01E11 [1080p IQ WEB-DL] [Keroro]";
        // An indexer need not say when it was posted.
        for posted in ["2026-12-12 03:12", ""] {
            let (kept, diag) = gate(true, title, posted);
            assert!(kept.is_none(), "{posted:?}");
            assert_eq!(
                diag.describe("release").expect("a report line"),
                "1 release(s) could be a later show of the same name, for example \"[Doomdos] - Keroro Gunsou - S01E11 [1080p IQ WEB-DL] [Keroro]\" (or Keroro Gunsou☆ (2026)). Interactive search still lists them."
            );
        }
        // A person choosing from the list still sees it.
        assert!(gate(false, title, "2026-12-12 03:12").0.is_some());
        // Before the remake there was one show of the name.
        let own = "Keroro Gunsou - 011 (DVD 640x480 wmv9).avi";
        assert!(gate(true, own, "2010-04-08 12:00").0.is_some());
    }

    /// `K-ON! - 05` is the first season's exact name, and nothing else in the
    /// title says the second.
    #[test]
    fn an_automatic_search_leaves_another_seasons_exact_name() {
        let mut second = detail(
            (7791, "K-ON!!", "TV", 26, 2010),
            vec![related("PREQUEL", (5680, "K-ON!", "TV", 13, 2009))],
        );
        second.title_english = "K-ON! Season 2".to_string();
        let target = SearchTarget::Episode(5);
        let search = Search::of(&second, &target, &[]);
        let gate = |automatic, title: &str| search.gate(&target, automatic, &hit(title, ""));
        let title = "[Group] K-ON! - 05 [BD 1080p]";
        let (kept, diag) = gate(true, title);
        assert!(kept.is_none());
        assert_eq!(diag.looked_like, [(title.to_string(), "K-ON!".to_string())]);
        // A person choosing from the list still sees it.
        assert!(gate(false, title).0.is_some());
        for own in [
            "[Group] K-ON!! - 05 [BD 1080p]",
            "[Group] K-ON! S2 - 05 [BD 1080p]",
            "[Group] K-ON! (2010) - 05 [BD 1080p]",
            "[Group] K-ON - 05 [BD 1080p]",
        ] {
            assert!(gate(true, own).0.is_some(), "{own}");
        }
    }

    /// What says which of the two it is still goes to the film, and a
    /// film nothing else is named like keeps every release of its name.
    #[test]
    fn a_one_episode_entry_keeps_the_releases_only_it_can_claim() {
        let search = Search::of(&lwa_film(), &SearchTarget::Single, &[]);
        for title in [
            "[Group] Little Witch Academia (2013) [BD 1080p]",
            "[Group] Little Witch Academia Movie [BD 1080p]",
            "[Group] Little Witch Academia The Movie [BD 1080p]",
        ] {
            assert!(search.takes(title), "{title}");
        }

        // The second film is named by its subtitle, which the series is not.
        let parade = detail(
            (
                19489,
                "Little Witch Academia: The Enchanted Parade",
                "MOVIE",
                1,
                2015,
            ),
            vec![related("PREQUEL", LWA_FILM), related("ALTERNATIVE", LWA_TV)],
        );
        let search = Search::of(&parade, &SearchTarget::Single, &[]);
        let title = "[Group] Little Witch Academia - The Enchanted Parade [BD 1080p AAC]";
        assert!(search.takes(title), "{title}");

        // No namesake at all: the unnumbered BD is the film.
        let suzume = detail((142770, "Suzume no Tojimari", "MOVIE", 1, 2022), vec![]);
        let search = Search::of(&suzume, &SearchTarget::Single, &[]);
        let title = "[Group] Suzume no Tojimari (BD 1080p)";
        assert!(search.takes(title), "{title}");

        // A film whose series is named differently.
        let dawn = detail(
            (
                100643,
                "Made in Abyss: Dawn of the Deep Soul",
                "MOVIE",
                1,
                2020,
            ),
            vec![related("PREQUEL", (97986, "Made in Abyss", "TV", 13, 2017))],
        );
        let search = Search::of(&dawn, &SearchTarget::Single, &[]);
        let title = "[Vodes] Made in Abyss - Dawn of the Deep Soul [BD 1080p HEVC Opus]";
        assert!(search.takes(title), "{title}");

        // Erai-raws tags a film `[BATCH]`; the series is not named that.
        let ame = detail(
            (
                182158,
                "Senpai wa Otokonoko: Ame Nochi Hare",
                "MOVIE",
                1,
                2025,
            ),
            vec![related(
                "PREQUEL",
                (163133, "Senpai wa Otokonoko", "TV", 12, 2024),
            )],
        );
        let search = Search::of(&ame, &SearchTarget::Single, &[]);
        let title = "[Erai-raws] Senpai wa Otokonoko - Ame Nochi Hare [1080p CR WEB-DL AVC AAC][MultiSub] [BATCH]";
        assert!(search.takes(title), "{title}");
    }

    /// The franchise says nothing of a library series it does not hold.
    /// One that has several episodes and the film's name claims the
    /// title too, unless the title's year rules it out.
    #[test]
    fn a_library_series_outside_the_franchise_claims_the_title_too() {
        let film = detail((9001, "Blue Summer", "MOVIE", 1, 2012), vec![]);
        let series = detail((9002, "Blue Summer", "TV", 12, 2020), vec![]);
        let alone = Search::of(&film, &SearchTarget::Single, &[]);
        let beside = Search::of(&film, &SearchTarget::Single, &[series]);
        let title = "[Group] Blue Summer [BD 1080p]";
        assert!(alone.takes(title), "nothing else is named like it");
        let (kept, diag) = beside.gate(&SearchTarget::Single, true, &hit(title, ""));
        assert!(kept.is_none());
        assert_eq!(
            diag.unnumbered,
            vec![(title.to_string(), "also Blue Summer".to_string())]
        );
        let title = "[Group] Blue Summer (2012) [BD 1080p]";
        assert!(beside.takes(title), "{title}");
    }

    /// Another film of the same name, from a general indexer's Movies:
    /// its year is not the entry's. A year either side of it is.
    #[test]
    fn a_title_dated_another_year_is_not_the_film() {
        let film = detail((9003, "Kaze Tachinu", "MOVIE", 1, 2013), vec![]);
        let mut film = film;
        film.title_english = "The Wind Rises".to_string();
        let search = Search::of(&film, &SearchTarget::Single, &[]);
        let title = "The Wind Rises 1976 1080p WEB-DL AAC2.0 H.264-NOGRP";
        let (kept, diag) = search.gate(&SearchTarget::Single, true, &hit(title, ""));
        assert!(kept.is_none(), "{title}");
        assert_eq!(diag.unnumbered.len(), 1, "{title}");
        assert!(diag.unnumbered[0].1.starts_with("dated "), "{title}");
        // A year past the entry's end is `identify`'s to refuse.
        let title = "The.Wind.Rises.2019.1080p.BluRay.x264-GRP";
        let (kept, diag) = search.gate(&SearchTarget::Single, true, &hit(title, ""));
        assert!(kept.is_none(), "{title}");
        assert_eq!(diag.looked_like.len(), 1, "{title}");
        for title in [
            "The.Wind.Rises.2013.1080p.BluRay.x264-GRP",
            "The.Wind.Rises.2014.1080p.BluRay.x264-GRP",
            "[Group] Kaze Tachinu [BD 1080p]",
        ] {
            assert!(search.takes(title), "{title}");
        }
        // A year the film's own name holds is no date.
        let pokemon = detail((9004, "Pokemon: The Movie 2000", "MOVIE", 1, 1999), vec![]);
        let search = Search::of(&pokemon, &SearchTarget::Single, &[]);
        assert!(search.takes("[Group] Pokemon The Movie 2000 [BD 1080p]"));
    }

    /// The gate's `Single` target is also what a batch list and the
    /// episode-set sweep run with for a series with several episodes,
    /// whose unnumbered titles are its own packs.
    #[tokio::test]
    async fn the_rule_is_for_a_one_episode_entry_searched_as_one_release() {
        let db = in_memory_pool().await;
        let film = lwa_film();
        let series = detail(LWA_TV, vec![related("ALTERNATIVE", LWA_FILM)]);
        let franchise = |d: &AnimeDetail| Arc::new(identify::Franchise::from_detail(d, &[]));
        let single = SearchTarget::Single;
        assert!(
            whole_entry_for(&db, &film, &single, &franchise(&film))
                .await
                .is_some()
        );
        assert!(
            whole_entry_for(&db, &series, &single, &franchise(&series))
                .await
                .is_none(),
            "a batch list over the series"
        );
        let episode = SearchTarget::Episode(1);
        assert!(
            whole_entry_for(&db, &film, &episode, &franchise(&film))
                .await
                .is_none()
        );
        // An OVA of several episodes has the rule for the show's seasons.
        let ova = detail((21416, "One Punch Man OVA", "OVA", 6, 2016), vec![]);
        for target in [&single, &episode] {
            let entry = whole_entry_for(&db, &ova, target, &franchise(&ova)).await;
            assert!(entry.is_some_and(|e| !e.is_one_episode()), "{target:?}");
        }

        // So the series' own search keeps its packs, the film in its
        // franchise or not.
        let search = Search::of(&series, &single, &[]);
        for title in [
            "[Asenshi] Little Witch Academia [BD 810p AAC]",
            "[MiniMTBB] Little Witch Academia S1 (BD 1080p)",
        ] {
            let (kept, diag) = search.gate(&single, false, &hit(title, ""));
            assert!(kept.is_some() && diag.unnumbered.is_empty(), "{title}");
        }

        // A title that names an episode is `identify`'s to judge, by its
        // number.
        let search = Search::of(&film, &single, &[]);
        assert_eq!(
            search
                .gate
                .whole_entry_refusal("[Group] Little Witch Academia - 01 [BD 1080p]", &single),
            None
        );
    }

    /// A&C's films of One Piece (AnimeTosho 628783) go by the show's name and
    /// TVDB's number. By the number, the second is not the first.
    #[tokio::test]
    async fn an_automatic_search_takes_no_other_film_by_tvdbs_number() {
        use crate::services::anibridge;
        let _held = anibridge::TEST_CACHE_LOCK.lock().await;
        let first = "[A&C] One Piece - S00E02 - Movie 01 (BD 1080p HEVC) [Multi-Subs] [v2]";
        let second = "[A&C] One Piece - S00E04 - Movie 02 (BD 1080p HEVC) [Multi-Subs] [v2]";
        let single = SearchTarget::Single;
        let show = related("PARENT", (21, "ONE PIECE", "TV", 0, 1999));
        let mut film = detail((459, "ONE PIECE (Movie)", "MOVIE", 1, 2000), vec![show]);
        film.title_english = "ONE PIECE: The Movie".to_string();
        anibridge::clear_cache_for_tests().await;
        let places = [(81797, 0, 2, 2, 459, 1), (81797, 0, 4, 4, 460, 1)];
        anibridge::add_tvdb_episode_spans_for_tests(&places).await;
        let db = in_memory_pool().await;
        let franchise = identify::load_franchise(&db, &film, 0, &[]).await;
        anibridge::clear_cache_for_tests().await;
        let search = Search::within(&film, &single, &[], franchise);
        assert!(search.takes(first));
        let (kept, diag) = search.gate(&single, true, &hit(second, ""));
        assert!(kept.is_none());
        assert_eq!(diag.past_the_entry.len(), 1);
        // A person still sees it.
        assert!(search.listed(&single, second).is_some());
        // Without the mappings its name still says so.
        assert!(!Search::of(&film, &single, &[]).takes(second));
    }

    /// TVDB has the three parts of "Attack on Titan: Lost Girls" at `S00E20`,
    /// `E22` and `E23`. One of several says nothing against the entry.
    #[tokio::test]
    async fn a_later_part_of_an_ova_is_no_other_entrys_special() {
        use crate::services::anibridge;
        let _held = anibridge::TEST_CACHE_LOCK.lock().await;
        let show = related("PARENT", (16498, "Shingeki no Kyojin", "TV", 25, 2013));
        let girls = (99634, "Shingeki no Kyojin: Lost Girls", "OVA", 3, 2017);
        let ova = detail(girls, vec![show]);
        anibridge::clear_cache_for_tests().await;
        let places = [(267440, 0, 20, 20, 99634, 1), (267440, 0, 22, 23, 99634, 2)];
        anibridge::add_tvdb_episode_spans_for_tests(&places).await;
        let db = in_memory_pool().await;
        let franchise = identify::load_franchise(&db, &ova, 0, &[]).await;
        anibridge::clear_cache_for_tests().await;
        let target = SearchTarget::Episode(3);
        let search = Search::within(&ova, &target, &[], franchise);
        let last = "[Group] Shingeki no Kyojin S00E23 [BD 1080p]";
        assert_eq!(search.gate.whole_entry_refusal(last, &target), None);
    }

    /// The library row beside the film is read from the database, with
    /// the film's own row left out.
    #[tokio::test]
    async fn the_library_rows_beside_the_entry_come_from_the_database() {
        let db = in_memory_pool().await;
        let film = detail((9011, "Blue Summer", "MOVIE", 1, 2012), vec![]);
        let film_id = seed_series(&db, 9011, "Blue Summer").await;
        sqlx::query("UPDATE series SET format = 'MOVIE', episodes = 1 WHERE id = ?")
            .bind(film_id)
            .execute(&db)
            .await
            .unwrap();
        let franchise = Arc::new(identify::Franchise::from_detail(&film, &[]));
        let single = SearchTarget::Single;
        let title = "[Group] Blue Summer [BD 1080p]";
        let refusal = |whole_entry: Option<Arc<rss::WholeEntry>>| {
            GatePrecompute::build(&["Blue Summer".to_string()])
                .with_series_format("MOVIE")
                .with_whole_entry(whole_entry)
                .whole_entry_refusal(title, &single)
        };
        // Its own row is no namesake.
        let alone = whole_entry_for(&db, &film, &single, &franchise).await;
        assert_eq!(refusal(alone), None);

        let series_id = seed_series(&db, 9012, "Blue Summer").await;
        sqlx::query("UPDATE series SET format = 'TV', episodes = 12 WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let beside = whole_entry_for(&db, &film, &single, &franchise).await;
        assert_eq!(
            refusal(beside),
            Some(rss::WholeEntryRefusal::Claimed(identify::Tie {
                entry: 9012,
                title: "Blue Summer".to_string(),
            }))
        );
    }

    /// A list a person picks from keeps the release, scored as the tie
    /// it is; and SeaDex's pick for the entry is the entry's.
    #[test]
    fn a_person_still_sees_the_release_and_a_curated_pick_stays() {
        let film = lwa_film();
        let single = SearchTarget::Single;
        let mut search = Search::of(&film, &single, &[]);
        let title = "[Asenshi] Little Witch Academia [BD 810p AAC]";
        let tie = |provenance: &MatchProvenance| {
            let note = provenance.identity.as_ref().expect("an identity note");
            (note.verdict, note.entry, note.entry_title.clone())
        };
        let wanted = (
            IdentityVerdict::Ambiguous,
            Some(21858),
            "Little Witch Academia (TV)".to_string(),
        );

        // One episode's list, and the batch list.
        let listed = search.listed(&single, title).expect("still listed");
        assert_eq!(tie(listed.match_provenance.as_ref().unwrap()), wanted);
        let (kept, diag) = search.gate(&single, false, &hit(title, ""));
        assert_eq!(tie(&kept.expect("still listed")), wanted);
        assert!(diag.unnumbered.is_empty());
        // The film's own release carries no such note.
        let own = search
            .listed(&single, "[Group] Little Witch Academia (2013) [BD 1080p]")
            .expect("listed");
        assert_eq!(
            own.match_provenance.unwrap().identity.unwrap().verdict,
            IdentityVerdict::Target
        );

        let hash = "a".repeat(40);
        search.seadex.insert(hash.clone());
        let (kept, _) = search.gate(&single, true, &hit(title, &hash));
        assert_eq!(
            kept.expect("the curated pick").kind,
            MatchKind::SeadexCurated
        );
    }

    /// `entry` with a romaji and an English title of its own.
    fn titled(entry: Entry<'_>, english: &str, relations: Vec<RelatedEntry>) -> AnimeDetail {
        AnimeDetail {
            title_english: english.into(),
            ..detail(entry, relations)
        }
    }

    fn related_as(relation: &str, entry: Entry<'_>, english: &str) -> RelatedEntry {
        RelatedEntry {
            title_english: english.into(),
            ..related(relation, entry)
        }
    }

    /// AniList splits Steel Ball Run into a one-episode 1st STAGE and the
    /// rest, and releases count through.
    fn steel_ball_run_first_stage(relations: Vec<RelatedEntry>) -> AnimeDetail {
        AnimeDetail {
            title_native: "ジョジョの奇妙な冒険 スティール・ボール・ラン 1st STAGE".into(),
            synonyms: vec![
                "JoJo's Bizarre Adventure: Part 7\u{2013}Steel Ball Run".into(),
                "SBR".into(),
            ],
            ..titled(
                (
                    190327,
                    "JoJo no Kimyou na Bouken: Steel Ball Run - 1st STAGE",
                    "ONA",
                    1,
                    2026,
                ),
                "STEEL BALL RUN JoJo's Bizarre Adventure 1st STAGE",
                relations,
            )
        }
    }

    fn steel_ball_run_relations() -> Vec<RelatedEntry> {
        vec![
            related_as(
                "PREQUEL",
                (
                    146722,
                    "JoJo no Kimyou na Bouken: Stone Ocean Part 2",
                    "ONA",
                    26,
                    2022,
                ),
                "JoJo's Bizarre Adventure: STONE OCEAN Part 2",
            ),
            related_as(
                "SEQUEL",
                (
                    210482,
                    "JoJo no Kimyou na Bouken: Steel Ball Run - 2nd & 3rd STAGE",
                    "ONA",
                    11,
                    2026,
                ),
                "STEEL BALL RUN JoJo's Bizarre Adventure 2nd - 3rd STAGE",
            ),
        ]
    }

    /// The number past a one-episode entry is the next entry's episode,
    /// whether or not the relations say there is a next entry.
    #[test]
    fn a_one_episode_entry_takes_no_later_episode_of_its_show() {
        let single = SearchTarget::Single;
        let relations = steel_ball_run_relations();
        let prequel_only = vec![relations[0].clone()];
        for relations in [relations, prequel_only, Vec::new()] {
            let known = relations.len();
            let entry = steel_ball_run_first_stage(relations);
            let search = Search::extended(&entry, &single);
            for (title, number) in [
                (
                    "[Some-Stuffs] Steel Ball Run - JoJo's Bizarre Adventure 06 (1080p) [3D378B86]",
                    "numbered 6",
                ),
                (
                    "[Some-Stuffs] Steel Ball Run - JoJo's Bizarre Adventure 02 (1080p) [34ED0FF1]",
                    "numbered 2",
                ),
                (
                    "[Anime Chap] JoJo's Bizarre Adventure Part 7: Steel Ball Run S06E04 [WEB 1080p] {Corrected Names} Episode 04 [Dual Audio]",
                    "numbered 4",
                ),
            ] {
                let (kept, diag) = search.gate(&single, true, &hit(title, ""));
                assert!(kept.is_none(), "{known} relations: {title}");
                // With the next entry known its number may already have
                // made it a rival's.
                if diag.looked_like.is_empty() && diag.inexact.is_empty() {
                    assert_eq!(
                        diag.past_the_entry,
                        [(title.to_string(), number.to_string())],
                        "{known} relations"
                    );
                }
            }
            for title in [
                "[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E01 [1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs][weekly]",
                "[Anime Chap] JoJo's Bizarre Adventure Part 7: Steel Ball Run S06E01 [WEB 1080p] {Corrected Names} Episode 01 [Dual Audio]",
            ] {
                assert!(search.takes(title), "{known} relations: {title}");
            }
        }
    }

    /// A film counted by its place in its series, a special that is the
    /// second of two, and a number that is a group's own or part of the
    /// name: none of them is another entry's episode.
    #[test]
    fn a_one_episode_entry_keeps_the_releases_numbered_its_own_way() {
        let single = SearchTarget::Single;
        let kizu = |id: i64, title| (id, title, "MOVIE", 1, 2016);
        let first = kizu(9260, "Kizumonogatari I: Tekketsu-hen");
        let second = kizu(21399, "Kizumonogatari II: Nekketsu-hen");
        let third = kizu(21400, "Kizumonogatari III: Reiketsu-hen");
        let third_film = Search::of(
            &detail(third, vec![related("PREQUEL", second)]),
            &single,
            &[],
        );
        let first_film = Search::of(
            &detail(first, vec![related("SEQUEL", second)]),
            &single,
            &[],
        );
        let title = "(HI10)_Kizumonogatari_-_03_(BD_1080p)_(ReinForce-Tactical).mkv";
        assert!(third_film.takes(title));
        assert!(!first_film.takes(title));

        let zenpen = (
            146984,
            "Shingeki no Kyojin: The Final Season - Kanketsu-hen Zenpen",
            "SPECIAL",
            1,
            2023,
        );
        let kouhen = (
            162314,
            "Shingeki no Kyojin: The Final Season - Kanketsu-hen Kouhen",
            "SPECIAL",
            1,
            2023,
        );
        let part_two = (
            131681,
            "Shingeki no Kyojin: The Final Season Part 2",
            "TV",
            12,
            2022,
        );
        let special = |entry, relations| {
            let mut entry = detail(entry, relations);
            entry.synonyms = vec!["Shingeki no Kyojin: The Final Season Part 3".into()];
            Search::extended(&entry, &single)
        };
        let title =
            "[SubsPlease] Shingeki no Kyojin - The Final Season Part 3 - 02 (1080p) [49B60365].mkv";
        assert!(special(kouhen, vec![related("PREQUEL", zenpen)]).takes(title));
        assert!(
            !special(
                zenpen,
                vec![related("PREQUEL", part_two), related("SEQUEL", kouhen)]
            )
            .takes(title)
        );

        // Named in full, and by nothing else.
        let slayers = related("PARENT", (534, "Slayers", "TV", 26, 1995));
        for (entry, relations, title) in [
            (
                (866, "Slayers Premium", "MOVIE", 1, 2001),
                vec![slayers],
                "[Mangamannn] Slayers Premium 2001 - 063 (480i DVD)",
            ),
            (
                (1270, "Black Magic M-66", "OVA", 1, 1987),
                vec![],
                "Black Magic M-66 (1987) (DVDRip 720x480p x265 HEVC AC3x3 2.0x2+5.1)(Dual Audio)[sxales]",
            ),
        ] {
            assert!(
                Search::of(&detail(entry, relations), &single, &[]).takes(title),
                "{title}"
            );
        }
    }

    /// A film's bare name with a later number is the series', which the
    /// number does not have to fit a claim to say.
    #[test]
    fn a_numbered_title_named_as_well_by_a_series_is_not_the_film() {
        let single = SearchTarget::Single;
        let search = Search::of(&lwa_film(), &single, &[]);
        assert!(!search.takes("[Group] Little Witch Academia - 05 [1080p]"));
        assert!(!search.takes("[Group] Little Witch Academia 05 [1080p]"));
        // The first film of a series named as one: another part's number.
        let part = |id: i64, title| (id, title, "MOVIE", 1, 2017);
        let first = titled(
            part(99938, "Girls und Panzer: Saishuushou 1"),
            "Girls und Panzer das Finale - Part 1",
            vec![related_as(
                "SEQUEL",
                part(124115, "Girls und Panzer: Saishuushou 3"),
                "Girls und Panzer das Finale - Part 3",
            )],
        );
        let search = Search::extended(&first, &single);
        assert!(!search.takes(
            "[ReinForce+AK-Submarines] Girls und Panzer Das Finale 03 (+02v2 OP) Retime v2"
        ));
    }

    /// The set's short name as an alternate title brings the film's own
    /// release, and no other film's.
    #[test]
    fn a_film_takes_no_other_film_of_its_set_by_an_alternate_title() {
        let single = SearchTarget::Single;
        let film = |id, title| (id, title, "MOVIE", 1, 2021);
        let films = [
            (
                film(101595, "Princess Principal: Crown Handler - Chapter 1"),
                "Princess Principal: ~Crown Handler~ 1",
            ),
            (
                film(129759, "Princess Principal: Crown Handler - Chapter 2"),
                "Princess Principal: ~Crown Handler~ 2",
            ),
        ];
        let searches = [("SEQUEL", 0, 1), ("PREQUEL", 1, 0)].map(|(relation, own, other)| {
            let ((film, english), (other, others_english)) = (films[own], films[other]);
            let relations = vec![related_as(relation, other, others_english)];
            let entry = titled(film, english, relations);
            let short = "Princess Principal: Crown Handler";
            Search::extended(&aliases::with_alternate_titles(entry, short), &single)
        });
        for (title, takes) in [
            (
                "[SubsPlease] Princess Principal - Crown Handler - 01 (1080p) [332032C1].mkv",
                [true, false],
            ),
            (
                "[Yarashii] Princess Principal - Crown Handler 02 VOSTFR (BDRip 1920x1080 x264 AAC 10 bits)",
                [false, true],
            ),
        ] {
            assert_eq!([0, 1].map(|n| searches[n].takes(title)), takes, "{title}");
        }
    }
}
