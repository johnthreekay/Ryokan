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
    numbering::{self, Numbering},
    nyaa::{self, SearchOptions, SearchResult},
    quality,
    release_title::{self, SeriesAnchors},
    rss,
};

mod aliases;
mod pack_detection;
mod provenance;
mod release_parse;
mod scoring;
mod seadex_lookup;
mod search_target;

use aliases::GatePrecompute;
pub(crate) use aliases::is_season_marker_token;
pub use aliases::{
    MatchOutcome, classify_match, classify_match_detailed, collect_aliases,
    collect_extended_aliases, collect_sibling_aliases, dedupe_strings, distinctive_overlap_ratio,
    entry_name_segments, franchise_names, is_generic_title_token, matches_target, name_words,
    names_more_than_the_series, normalize_title, sequel_base, sequel_variant_aliases,
    series_title_names_more, sole_bracket_group, token_overlap_ratio, token_set,
    with_alternate_titles,
};
pub use pack_detection::{
    TRANSITIVE_WALK_MAX_FETCHES, detect_sibling_entries_in_pack, detect_siblings_numbered_from,
    expand_parent_with_transitive_relations, is_transitive_walk_source,
};
pub use provenance::{
    AliasMatch, IdentityNote, IdentityVerdict, MatchKind, MatchPhase, MatchProvenance,
    history_summary,
};
pub(crate) use release_parse::is_media_filename;
pub use release_parse::{
    has_selective_discriminator, infer_season_from_detail, pick_wanted_file_indices,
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
    pub quality_profile: String,
    /// Set when the per-target loop was stopped by an external
    /// signal (currently: series removed from library — see issue
    /// #102). The wrapper `emit_auto_search_terminal` short-circuits
    /// on this so the cascade-stop path's "cancelled" toast doesn't
    /// get overwritten by a generic terminal event.
    #[serde(default)]
    pub cancelled: bool,
    /// Issue #219 — advisory lines the terminal toast shows above the
    /// per-target reasons (currently: adult title with no indexer
    /// configured). Carried on the report rather than emitted mid-search
    /// because the sticky progress toast shows one event at a time.
    #[serde(default)]
    pub notes: Vec<String>,
}

/// What the automatic title gate turned away during one search, for the
/// report: titles that named the series only loosely (an alternate
/// title would admit them), and titles that named it but fit another
/// entry of its franchise better (`services::identify`), which no
/// alternate title should admit. Also the releases the series' group
/// filter (#330) turned away after the gate let them through.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateDiagnostics {
    pub inexact: Vec<String>,
    /// `(release title, the entry it looked like)`.
    pub looked_like: Vec<(String, String)>,
    /// `(release title, the other library series it fits as well)`.
    pub shared: Vec<(String, String)>,
    /// `(release title, why)`: titles that name no episode, turned away
    /// from a film or one-episode entry because something else can claim
    /// them as well (`rss::WholeEntryRefusal::reason`).
    pub unnumbered: Vec<(String, String)>,
    /// `(release title, why the group filter refused it)`
    /// (`group_filter::Refusal::reason`).
    pub outside_group_filter: Vec<(String, String)>,
    /// Releases from groups the filter allows that a later stage (BD
    /// only, the Custom Format minimum score, the blocklist) turned away.
    /// The report names them only beside `outside_group_filter`, so it
    /// never reads as if the group filter alone explained an empty
    /// result. Not counted by `len` / `is_empty`: those stages have never
    /// produced a report line of their own.
    pub dropped_after_group_filter: usize,
}

impl GateDiagnostics {
    pub fn is_empty(&self) -> bool {
        self.inexact.is_empty()
            && self.looked_like.is_empty()
            && self.shared.is_empty()
            && self.unnumbered.is_empty()
            && self.outside_group_filter.is_empty()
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

    fn note_outside_group_filter(&mut self, title: &str, reason: String) {
        if !self
            .outside_group_filter
            .iter()
            .any(|(t, _)| t.eq_ignore_ascii_case(title))
        {
            self.outside_group_filter.push((title.to_string(), reason));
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
        if !self.unnumbered.is_empty() {
            let sample = self
                .unnumbered
                .iter()
                .take(2)
                .map(|(t, why)| format!("\"{t}\" ({why})"))
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!(
                "{} {noun}(s) named no episode and could be a series of the same name, for example {}. Interactive search still lists them.",
                self.unnumbered.len(),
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
                self.unnumbered
                    .iter()
                    .map(|(t, why)| format!("{t} ({why})")),
            )
            .chain(
                self.outside_group_filter
                    .iter()
                    .map(|(t, why)| format!("{t} ({why})")),
            )
            .collect::<Vec<_>>()
            .join(" | ")
    }

    pub fn len(&self) -> usize {
        self.inexact.len()
            + self.looked_like.len()
            + self.shared.len()
            + self.unnumbered.len()
            + self.outside_group_filter.len()
    }
}

/// #330 — The automatic collectors' half of the group filter: drop every
/// candidate `filter` refuses (a SeaDex pick included) and note it for
/// the report, so "nothing found" can say a release was there.
fn drop_refused_groups(
    candidates: &mut Vec<SearchResult>,
    filter: &GroupFilter,
    diag: &std::sync::Mutex<GateDiagnostics>,
) {
    candidates.retain(|c| match filter.check(&c.group) {
        Ok(()) => true,
        Err(refusal) => {
            diag.lock()
                .unwrap()
                .note_outside_group_filter(&c.title, refusal.reason(&c.group));
            false
        }
    });
}

/// Return all scored candidates for an episode target without grabbing anything.
/// Used by the interactive search feature. More permissive than auto-search:
/// allows batch results and uses relaxed title matching so users see a broader
/// set of candidates to choose from.
pub async fn find_all_for_target(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    _allow_batch: bool,
    cfs: &[CompiledCustomFormat],
    indexers: &crate::IndexerCache,
) -> Vec<SearchResult> {
    find_all_for_target_with_probes(db, detail, config, target, cfs, indexers, &[]).await
}

/// `find_all_for_target` plus one collapsed `"<alias> NN"` query per
/// probe episode (the first two canonical aliases), run after the
/// primary pass through the same gate. The episode-set search needs
/// them: the series-level queries only see the first page of a title's
/// uploads, which for anything but a currently airing series is packs
/// and later seasons, so a request for episodes 3-11 of a 2023 show
/// found nothing without them.
async fn find_all_for_target_with_probes(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers: &crate::IndexerCache,
    probe_episodes: &[i32],
) -> Vec<SearchResult> {
    // Snapshot the indexer cache once. Same shape as the auto-search
    // entry points: we clone the inner Arc<Vec<...>> under the read
    // lock and release it before any HTTP work begins so a slow indexer
    // can't pin the lock against a concurrent Settings → Indexers save.
    let indexers_snapshot = indexers.read().await.clone();
    let indexer_slice: &[std::sync::Arc<dyn crate::services::indexers::Indexer>] =
        indexers_snapshot.as_slice();
    let (aliases, canonical_aliases, variant_aliases) = collect_aliases_with_variants(detail);
    let series_ctx = resolve_search_overrides(db, detail, config).await;
    // #303 — Queries name the number releases carry for the target.
    let query_target = query_target(series_ctx.numbering, target);
    let (aliases, canonical_aliases) =
        add_alternate_aliases(aliases, canonical_aliases, &series_ctx.alternate_titles);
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

    // Single SeaDex lookup per entry-point call, reused across every
    // candidate in the loop below. `seadex_gates` decides whether a
    // lookup is needed and whether the hardcoded boost is active —
    // it's suppressed automatically when the user has a
    // `SeaDexBestSpecification` CF to avoid double counting.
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

    // Seed the candidate pool with SeaDex-curated releases so they're
    // guaranteed to show up in the interactive search UI even when
    // Nyaa's text search would miss them entirely (smol-style
    // megapacks titled by season rather than entry).
    for mut result in seadex_payload.candidates {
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
        categories: &categories,
        indexers: indexer_slice,
        asked: nyaa::Asked::by_person(),
    };

    // Interactive search: allow batch results so user can see & pick them,
    // but filter by season and episode to avoid showing wrong-season results.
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

    // Try extended aliases if primary queries found nothing. The gate is
    // rebuilt so the episode check reads the extended aliases and the
    // franchise names as the series' names.
    if candidates.is_empty() {
        let extended = collect_extended_aliases(detail);
        if !extended.is_empty() {
            let ext_queries = append_custom_tokens(
                build_queries_from_aliases(
                    &extended,
                    &query_target,
                    !series_ctx.restrict_user.is_empty(),
                ),
                &series_ctx.custom_tokens,
            );
            let all_aliases = [aliases.clone(), extended].concat();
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
    }

    // #23 follow-up — When a Nyaa uploader restriction is active, every
    // Nyaa request is already scoped to `/user/<name>`, so a
    // preferred-group-prefixed query like "Erai-raws <title>" against the
    // SubsPlease user page can only return uploads SubsPlease happened to
    // name with "Erai-raws" in them — effectively never. Skip the whole
    // pass to avoid paying N × round-trip cost for zero coverage.
    // #330 — A series' own group list is queried for too, beside the
    // preferred groups, since this list shows every group.
    let query_groups = series_ctx
        .group_filter
        .interactive_query_groups(&preferred_groups);
    if !query_groups.is_empty() && series_ctx.restrict_user.is_empty() {
        let group_queries = append_custom_tokens(
            build_group_queries(
                detail,
                &query_target,
                &query_groups,
                &series_ctx.alternate_titles,
            ),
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

    // #30: franchise-root aliases + absolute episode number.
    // SubsPlease-style releases ("[SubsPlease] Jujutsu Kaisen - 56" for
    // JJK S3 E9) use the base franchise title and an absolute episode
    // number. Phase 1 drops them at the alias-match step because the
    // cour-specific aliases ("JJK: Shimetsu Kaiyuu - Zenpen",
    // "JUJUTSU KAISEN Season 3: The Culling Game Part 1") share only
    // 2 tokens with the release, below the 0.5 overlap threshold.
    //
    // This pass runs with a different ctx that treats franchise aliases
    // as the own-side and the computed absolute episode as the target.
    // `identify` judges each hit against the franchise: the absolute
    // number is what places `Jujutsu Kaisen - 56` in the third season.
    let franchise_precompute;
    let absolute_target;
    if series_ctx.franchise_offset > 0
        && !series_ctx.franchise_aliases.is_empty()
        && let SearchTarget::Episode(ep) = target
    {
        absolute_target = SearchTarget::Episode(ep.saturating_add(series_ctx.franchise_offset));
        franchise_precompute = GatePrecompute::build(&series_ctx.franchise_aliases)
            .with_series_format(&detail.format)
            .with_franchise(franchise.clone())
            .with_tracked(tracked.clone());
        let franchise_queries = append_custom_tokens(
            build_queries_from_aliases(
                &series_ctx.franchise_aliases,
                &absolute_target,
                !series_ctx.restrict_user.is_empty(),
            ),
            &series_ctx.custom_tokens,
        );
        let franchise_ctx = InteractiveQueryCtx {
            phase: MatchPhase::Franchise,
            aliases: &series_ctx.franchise_aliases,
            gate: &franchise_precompute,
            target: &absolute_target,
            // `target` already carries the absolute number, so no
            // secondary offset on top of that.
            numbering: Numbering::relative(),
            ..ctx
        };
        run_queries_interactive(
            &franchise_queries,
            franchise_ctx,
            &mut seen,
            &mut candidates,
        )
        .await;
    }

    // One episode of a series was asked for, and a release that names the
    // show and nothing of what it holds is usually the whole series. It
    // was listed as a single, above the episode's own releases, and its
    // Grab downloaded the pack and imported the one episode. It is a
    // batch here as it is in the batch list: tagged, scored below a
    // single, and grabbed through the file picker.
    if matches!(target, SearchTarget::Episode(_)) {
        mark_unnumbered_packs(&mut candidates, gate.anchors());
    }

    // Interactive search is user-driven — we want to *show* the
    // CF-filtered candidates even when they'd be dropped by an
    // auto-search path, so the minimum_score floor is suppressed here
    // (passed as `i32::MIN`). The CF score still contributes to ranking
    // so the user sees the same ordering the auto-picker would have used.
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
        // Interactive search uses the breakdown variants so each
        // candidate's `score_breakdown` stays in sync with its final
        // displayed score — the UI expander wants the full trail of
        // alias match / season penalty / CF contributions visible.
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
            false, // batch_search_mode — episode target, single-unit penalty applies
        );
        // No CF floor on the interactive path — see comment above.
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
    // #330 — Releases the group filter refuses stay listed, below the rest.
    group_filter::sink_refused(&mut scored, &series_ctx.group_filter);
    scored
}

fn mark_unnumbered_packs(candidates: &mut [SearchResult], anchors: &release_title::SeriesAnchors) {
    for c in candidates.iter_mut().filter(|c| !c.is_batch) {
        c.is_batch = release_title::parse(&c.title).is_unnumbered_pack_for(anchors);
    }
}

/// `memo`: the series' [`SearchMemo`] when the caller searches several
/// targets of one series (the upgrade sweep, the auto-search handler).
/// `asked`: whether a person waits on the search (one episode's
/// auto-search button, Mark failed's replacement search), which sends it
/// to Nyaa during a cooldown that was running when it began.
#[allow(clippy::too_many_arguments)]
pub async fn find_best_for_target(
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
) -> Option<SearchResult> {
    find_best_for_target_with_diag(
        db,
        detail,
        config,
        target,
        allow_batch,
        batch_episode_match,
        cfs,
        indexers_cache,
        memo,
        asked,
    )
    .await
    .0
}

/// `find_best_for_target` plus what the title gate turned away
/// ([`GateDiagnostics`]), so the caller can tell the user what it saw.
#[allow(clippy::too_many_arguments)]
pub async fn find_best_for_target_with_diag(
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
) -> (Option<SearchResult>, GateDiagnostics) {
    let (scored, fuzzy_only) = find_ranked_for_target_with_diag(
        db,
        detail,
        config,
        target,
        allow_batch,
        batch_episode_match,
        cfs,
        indexers_cache,
        memo,
        asked,
    )
    .await;
    (scored.into_iter().next(), fuzzy_only)
}

/// Every release `find_best_for_target_with_diag` chose from, best
/// first. For a caller that may have to pass over the best one: a pack
/// that would replace an episode it must not
/// (`upgrade::judge_release_coverage`) gives way to the next release.
#[allow(clippy::too_many_arguments)]
pub async fn find_ranked_for_target_with_diag(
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
    collect_scored_for_target(
        db,
        detail,
        config,
        target,
        allow_batch,
        batch_episode_match,
        cfs,
        indexers_cache,
        memo,
        asked,
    )
    .await
}

/// One hit of the episode-set interactive search: the release plus the
/// wanted episodes its title names, in the series' own numbering.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct EpisodeSetHit {
    pub result: SearchResult,
    pub episodes: Vec<i32>,
}

/// How many wanted episodes the episode-set search probes with their
/// own `"<alias> NN"` query (two aliases each). Past this, only the
/// series-level sweep runs: a series missing hundreds of episodes is
/// a batch case, and Nyaa tarpits query bursts.
pub const EPISODE_SET_PROBE_CAP: usize = 12;

/// Interactive search for several episodes of one series in one sweep
/// (the Wanted page's "Episodes 3-11" entry): the series-level query
/// set plus one probe query per wanted episode (the first
/// `EPISODE_SET_PROBE_CAP`), then every release that is not a batch and
/// whose parsed numbers name a wanted episode. Batches are left out on
/// purpose; the batch flow is its own menu entry, so a user who wants
/// a season pack picks it explicitly. The per-episode search stays the
/// thorough option for one gap: it also runs the extended-alias,
/// preferred-group, and franchise passes for that episode.
pub async fn find_all_for_episodes(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    episodes: &[i32],
    cfs: &[CompiledCustomFormat],
    indexers: &crate::IndexerCache,
) -> Vec<EpisodeSetHit> {
    let results = search_episode_set(db, detail, config, episodes, cfs, indexers).await;
    select_episode_set(db, detail, config, results, episodes).await
}

/// The search half of `find_all_for_episodes`: the `Single` sweep plus
/// the per-episode probes, group-map enriched, before any selection.
/// The interactive handler caches this part.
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

/// The selection half of `find_all_for_episodes` over already fetched
/// results: the series' search overrides (for the absolute offset),
/// then `select_episode_set_hits`.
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
    let (aliases, canonical_aliases, _) = collect_aliases_with_variants(detail);
    let (aliases, _) =
        add_alternate_aliases(aliases, canonical_aliases, &series_ctx.alternate_titles);
    let anchors = scoring_anchors(detail, &aliases, &series_ctx.franchise_aliases);
    let mut hits = select_episode_set_hits(results, &wanted, series_ctx.numbering, &anchors);
    // #330 — Within each episode, releases the group filter refuses come
    // last (the sort is stable, so score order holds on each side).
    hits.sort_by_key(|h| {
        (
            h.episodes[0],
            !series_ctx.group_filter.admits(&h.result.group),
        )
    });
    hits
}

/// The episode-set filter on its own: drop batches and releases whose
/// title names no wanted episode (relative or absolute numbering, the
/// per-episode gate's rule), keep the wanted episodes each release
/// covers, and order by first episode then score so the list reads as
/// "for episode 3, these; for episode 4, these".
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
            // 5 (the old loose reader read 2-5), a bare
            // number after the series' name counts, a special of a TV
            // series is no wanted episode, and a run longer than one
            // file holds is a pack, not a hit.
            let release = release_title::parse(&result.title);
            let parsed = release.for_series(anchors).episodes;
            if parsed.len() > media::MAX_FILE_SPAN as usize {
                return None;
            }
            // #303 — One reading per number where the series has one
            // (a split part's `- 07` is episode 6, never also 7).
            let reading = numbering.for_tag(numbering::season_tag(&release));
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

/// Same multi-phase auto-search as `find_best_for_target`, but picks the
/// best *batch* release instead of the best overall. Two things had to
/// change relative to the pre-existing `best + filter(is_batch)` approach
/// that this function replaces:
///
/// 1. Filtering to `is_batch` happens *before* selection. The old code
///    picked the overall best scored candidate and then filtered, which
///    returned `None` whenever the top-scored result was a single-episode
///    weekly release — i.e. for almost every popular currently- or
///    recently-finished show.
/// 2. An extra batch-probe query phase runs alongside the standard query
///    sweep. Nyaa page 1 for a plain title query on a popular show is
///    dominated by weekly single-episode uploads; batches get pushed off
///    the first page entirely. The "X batch" / "X complete" / "X 01-"
///    probes funnel toward listings whose titles carry those tokens, so
///    batches surface even when the generic queries would miss them.
pub async fn find_best_batch_for_target(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
) -> Option<SearchResult> {
    find_best_batch_for_target_with_diag(db, detail, config, target, cfs, indexers_cache)
        .await
        .0
}

/// `find_best_batch_for_target` plus the titles the exact title gate
/// turned away, so the caller can say "looked close" instead of
/// "nothing found".
pub async fn find_best_batch_for_target_with_diag(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
    target: &SearchTarget,
    cfs: &[CompiledCustomFormat],
    indexers_cache: &crate::IndexerCache,
) -> (Option<SearchResult>, GateDiagnostics) {
    let (scored, rejected) = collect_scored_batches_for_target_with_diag(
        db,
        detail,
        config,
        target,
        cfs,
        indexers_cache,
        BatchList::AutoGrab,
    )
    .await;
    (scored.into_iter().next(), rejected)
}

/// Who a batch list is for. The automatic batch grab takes only releases
/// whose titles say they are packs and name the series exactly (or a
/// SeaDex pick, as before); the interactive list also takes fuzzy title
/// matches and unnumbered packs (`ParsedTitle::is_unnumbered_pack_for`),
/// whose files the user sees in the picker before anything is grabbed.
/// The interactive list is a person's search (`nyaa::Asked::by_person`)
/// and reads Nyaa's HTML page; the automatic grab reads the RSS form and
/// waits out a Nyaa cooldown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchList {
    AutoGrab,
    Interactive,
}

/// Collection + scoring variant focused on batch releases.
///
/// Runs the same Phase 1/1.5/2/3 query sweep as the standard auto-search
/// but augments it with `quality::batch_probe_queries` to surface batches
/// that generic queries would miss on Nyaa page 1. Non-batch candidates
/// are dropped before scoring, so the returned `Vec` only contains batch
/// releases sorted by score descending.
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
    let (aliases, canonical_aliases, variant_aliases) = collect_aliases_with_variants(detail);
    let series_ctx = resolve_search_overrides(db, detail, config).await;
    let (aliases, canonical_aliases) =
        add_alternate_aliases(aliases, canonical_aliases, &series_ctx.alternate_titles);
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

    // Seed with SeaDex-curated candidates fetched directly from their
    // view URLs. See `find_all_for_target` for the rationale — the
    // text-query sweep can't find batches whose titles don't carry
    // the target's alias tokens.
    for mut result in seadex_payload.candidates {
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
        reject_specials: require_verbatim && media::is_tv_format(&detail.format),
        numbering: series_ctx.numbering,
        indexers,
        memo: None,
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

    // Standard query sweep — picks up any batches that happen to surface
    // on Nyaa page 1 alongside the singles.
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

    // Batch-targeted probes — the important addition for this function.
    // Explicit "batch" / "complete" keywords push the Nyaa search toward
    // listings that wouldn't appear on page 1 for a plain title query.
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

    // Preferred-group queries, scoped to batches. Same fallback rule as
    // `collect_scored_for_target`: only fire if no preferred-group hit
    // has surfaced yet. #330: a series' own group list stands in for the
    // preferred list on the automatic grab, and joins it on the
    // interactive list, which shows every group.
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
            query_groups
                .iter()
                .any(|g| g.eq_ignore_ascii_case(&c.group))
        });
    // #23 follow-up — see the note in `find_all_for_target`. Preferred-
    // group queries are redundant when the `/user/<name>` scope is
    // already active.
    if !has_preferred_hit && !query_groups.is_empty() && series_ctx.restrict_user.is_empty() {
        let group_queries = append_custom_tokens(
            build_group_queries(detail, target, &query_groups, &series_ctx.alternate_titles),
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

    // Drop non-batches before the classify/rescore pass so we don't pay
    // the classification cost on candidates we're going to throw away.
    // SeaDex-curated candidates are exempt: the curator has already
    // blessed the release for this entry, and `detect_batch` misses
    // title forms like Roman-numeral season markers ("Mob Psycho 100
    // III") which are common in SeaDex picks. Without this exemption,
    // a curated full-season BD pack gets dropped here before it can be
    // scored.
    //
    // The interactive list also offers a release that names the series
    // exactly and nothing of what it holds (`[UTW] Angel Beats! [BD]`):
    // usually the whole series, sometimes a movie or one file, so it is
    // offered as a batch whose grab always opens the file picker. A
    // sequel or spin-off named by its subtitle is not this series' pack,
    // nor is a remake whose year the title gives (`Fruits Basket (2019)`
    // for the 2001 series). A SeaDex pick of that shape, kept below
    // anyway, is marked the same way.
    if list == BatchList::Interactive {
        let anchors = gate.anchors();
        let start = detail.season_year;
        let end = detail.end_year.or(start);
        for c in candidates.iter_mut() {
            if c.is_batch {
                continue;
            }
            let kind = c.match_provenance.as_ref().map(|p| p.kind);
            let named = kind == Some(MatchKind::Verbatim)
                && !names_more_than_the_series(&c.title, &aliases);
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
    // #330 — The batch auto-grab takes a pack only from a group the
    // filter allows; the interactive list keeps the rest, sunk below.
    if list == BatchList::AutoGrab {
        drop_refused_groups(&mut candidates, &series_ctx.group_filter, &fuzzy_rejected);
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

        // `collect_scored_batches_for_target` feeds both the user-facing
        // `interactive_search_batches` and the auto-grab
        // `find_best_batch_for_target`. Populating the breakdown here
        // costs a small Vec allocation per candidate on the auto path
        // too, which is cheap enough vs. the classify+network work that
        // already dominates the per-candidate cost.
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
            true, // batch_search_mode — every candidate is a batch here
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
    // Misgrab guardrails: never hand back a release the blocklist knows,
    // by hash (any series) or by exact title (this series). One read per
    // search; the interactive picker deliberately skips this so its
    // "previously blocklisted, unblock and continue" flow keeps working.
    let blocklist = crate::models::grabbed_torrents::blocklist_snapshot(db, detail.id).await;
    if !blocklist.is_empty() {
        let before = scored.len();
        scored.retain(|c| !blocklist.rejects(&c.info_hash, &c.title));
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

/// Internal: run the full auto-search query sweep (Phase 1 primary →
/// Phase 1.5 extended aliases → Phase 2 preferred-group queries →
/// Phase 3 BD probe), classify each candidate exactly once, filter via
/// the BdOnly rule, rescore, and return the sorted `Vec<SearchResult>`.
///
/// Factored out so `find_best_for_target` (picks the top result) and
/// `find_best_batch_for_target` (picks the top batch) can share the
/// expensive collection pass. Filtering to batches post-sort gives the
/// same answer as filtering pre-scoring because `rescore_for_auto_search`
/// applies its per-target batch bump uniformly inside each target kind.
#[allow(clippy::too_many_arguments)]
async fn collect_scored_for_target(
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
    let (aliases, canonical_aliases, variant_aliases) = collect_aliases_with_variants(detail);
    let series_ctx = resolve_search_overrides(db, detail, config).await;
    // #303 — Queries name the number releases carry for the target.
    let query_target = query_target(series_ctx.numbering, target);
    let (aliases, canonical_aliases) =
        add_alternate_aliases(aliases, canonical_aliases, &series_ctx.alternate_titles);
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

    // Seed with SeaDex-curated candidates fetched directly from their
    // view URLs — this is how the smol Kizumonogatari pack (titled
    // `[smol] Monogatari (Season 9) ...`) gets into the pool for a
    // Kizumonogatari Part 2 target whose text queries would never
    // match the smol filename.
    //
    // Per-episode auto-search targets (`allow_batch=false`) mean "don't
    // add batches in this search" — the user has explicitly opted out
    // of batch grabs for episode search. Without this filter, every
    // episode search on a SeaDex-curated series with a megapack
    // top-hit would resurrect that batch into the candidate pool,
    // bypassing the setting. SeaDex curation does not override the
    // user's batch-allowed policy; it only overrides the heuristic
    // title-matching gate inside `run_queries`.
    for mut result in seadex_payload.candidates {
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
        reject_specials: require_verbatim && media::is_tv_format(&detail.format),
        numbering: series_ctx.numbering,
        indexers,
        memo: None,
        skip_native_script: config.skip_native_script_queries
            && require_verbatim
            && !series_ctx
                .alternate_titles
                .iter()
                .any(|t| native_script_query(t)),
        asked,
        nyaa_rss: true,
    };

    // Phase 1: standard queries (primary aliases + episode variants).
    run_queries(&queries, ctx, &mut seen, &mut candidates).await;

    // #330 — The fallback phases below run when nothing usable has been
    // found yet, and a release the group filter will drop is not usable:
    // counted, it kept an unlisted group's hit from sending the search on
    // to the extended aliases or the BD probe, where the allowed group's
    // release was.
    let filter = &series_ctx.group_filter;
    let admitted = |c: &SearchResult| filter.admits(&c.group);

    // Phase 1.5: if no candidates, try extended aliases (synonyms +
    // decomposed sub-phrases), with the gate rebuilt so the episode check
    // reads them as the series' names.
    if !candidates.iter().any(admitted) {
        let extended = collect_extended_aliases(detail);
        if !extended.is_empty() {
            let ext_queries = append_custom_tokens(
                build_queries_from_aliases(
                    &extended,
                    &query_target,
                    !series_ctx.restrict_user.is_empty(),
                ),
                &series_ctx.custom_tokens,
            );
            let all_aliases = [aliases.clone(), extended].concat();
            let ext_precompute =
                GatePrecompute::build_with_anchors(&all_aliases, &franchise_names(detail))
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

    // Phase 2: if no candidate from a preferred group, try group-prefixed
    // queries. #330: a series' own group list stands in for the preferred
    // list here.
    let query_groups = series_ctx.group_filter.query_groups(&preferred_groups);
    let has_preferred_hit = !query_groups.is_empty()
        && candidates.iter().any(|c| {
            query_groups
                .iter()
                .any(|g| g.eq_ignore_ascii_case(&c.group))
        });

    // #23 follow-up — see the note in `find_all_for_target`. Preferred-
    // group queries are redundant when the `/user/<name>` scope is
    // already active.
    if !has_preferred_hit && !query_groups.is_empty() && series_ctx.restrict_user.is_empty() {
        let group_queries = append_custom_tokens(
            build_group_queries(
                detail,
                &query_target,
                query_groups,
                &series_ctx.alternate_titles,
            ),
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

    // Phase 3: for finished series with BD preference, probe for BD releases.
    // The "any BD candidate" check uses a filename-only heuristic so we can
    // decide before running the full classification pass.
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
                    memo,
                    ..ctx
                },
                &mut seen,
                &mut candidates,
            )
            .await;
        }
    }

    // #30: franchise-root aliases + absolute episode number.
    // Mirrors the interactive path — see the equivalent block in
    // `find_all_for_target` for the full rationale. SubsPlease-style
    // absolute-numbered releases for sequel cours ("Jujutsu Kaisen -
    // 56" for JJK S3 E9) need this pass to surface, otherwise the
    // cour-specific aliases reject them at the overlap threshold even
    // when Phase 1 queried for the absolute number.
    let franchise_precompute;
    let absolute_target;
    if series_ctx.franchise_offset > 0
        && !series_ctx.franchise_aliases.is_empty()
        && let SearchTarget::Episode(ep) = target
    {
        absolute_target = SearchTarget::Episode(ep.saturating_add(series_ctx.franchise_offset));
        franchise_precompute = GatePrecompute::build(&series_ctx.franchise_aliases)
            .with_series_format(&detail.format)
            .with_franchise(franchise.clone())
            .with_tracked(tracked.clone());
        let franchise_queries = append_custom_tokens(
            build_queries_from_aliases(
                &series_ctx.franchise_aliases,
                &absolute_target,
                !series_ctx.restrict_user.is_empty(),
            ),
            &series_ctx.custom_tokens,
        );
        let franchise_ctx = AutoQueryCtx {
            phase: MatchPhase::Franchise,
            aliases: &series_ctx.franchise_aliases,
            gate: &franchise_precompute,
            target: &absolute_target,
            numbering: Numbering::relative(),
            ..ctx
        };
        run_queries(
            &franchise_queries,
            franchise_ctx,
            &mut seen,
            &mut candidates,
        )
        .await;
    }

    // #330 — Every automatic path behind this collector (auto-search, the
    // upgrade sweep, the Wanted searches, the re-search after a failed
    // download) takes a release only from a group the filter allows. A
    // SeaDex pick gets no pass: the filter is the user's explicit choice.
    drop_refused_groups(&mut candidates, &series_ctx.group_filter, &fuzzy_rejected);
    let past_group_filter = candidates.len();

    // Classify + filter + rescore in one pass. Each candidate is classified
    // exactly once, and both the BdOnly filter and the classification-aware
    // scoring reuse that single result.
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

        // BdOnly filter: drop non-BluRay releases for finished series when the
        // user has asked for BD only. Unknown sources get a pass.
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
    // Misgrab guardrails: never hand back a release the blocklist knows,
    // by hash (any series) or by exact title (this series). One read per
    // search; the interactive picker deliberately skips this so its
    // "previously blocklisted, unblock and continue" flow keeps working.
    let blocklist = crate::models::grabbed_torrents::blocklist_snapshot(db, detail.id).await;
    if !blocklist.is_empty() {
        let before = scored.len();
        scored.retain(|c| !blocklist.rejects(&c.info_hash, &c.title));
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

/// Shared context for `run_queries` — everything that stays constant
/// across the multi-phase query sweep inside `find_best_for_target`.
/// Bundling these into a struct (and away from the positional arg list)
/// closes a real foot-gun: the function used to take four back-to-back
/// `&[String]` slices (queries, aliases, preferred_groups, categories)
/// that the compiler would happily let you shuffle into the wrong
/// order. Named fields make the swap impossible. Derive `Copy` so the
/// Phase 1.5 alias override can reuse most fields via
/// `AutoQueryCtx { aliases: &all_aliases, ..ctx }`.
impl AutoQueryCtx<'_> {
    /// The gate's decision for one release: accepted with its provenance,
    /// or turned away (`None`). A release turned away for a reason the
    /// report names is noted once; the same release comes back from
    /// every query and category of a sweep.
    fn gate(&self, result: &SearchResult) -> Option<MatchProvenance> {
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
                // A tie with another library series is Sonarr's
                // ambiguous release: neither series takes it automatically.
                if self.require_verbatim
                    && let Some(note) = &identity
                    && note.verdict == IdentityVerdict::Ambiguous
                    && note.entry.is_some_and(|e| self.gate.is_tracked(e))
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
                (alias_match, identity)
            }
        };
        if self.require_verbatim
            && (alias_match.kind == MatchKind::Fuzzy
                || alias_match.kind == MatchKind::Verbatim
                    && aliases::names_more_than_the_series(&result.title, self.aliases))
        {
            self.fuzzy_rejected
                .lock()
                .unwrap()
                .note_inexact(&result.title);
            return None;
        }
        // A film or one-episode entry, and a title that names no episode:
        // a series of the same name can claim it as well, or it is the
        // series with its OVA. An automatic path leaves it; the
        // interactive batch list keeps it, as the tie it is.
        let mut identity = identity;
        if let Some(refusal) = self.gate.whole_entry_refusal(&result.title, self.target) {
            if self.require_verbatim {
                tracing::debug!(
                    "auto-search: {:?} names no episode ({})",
                    result.title,
                    refusal.reason()
                );
                self.fuzzy_rejected
                    .lock()
                    .unwrap()
                    .note_unnumbered(&result.title, refusal.reason());
                return None;
            }
            note_claim(&mut identity, refusal);
        }
        let mut provenance = alias_match.into_provenance(self.phase);
        provenance.identity = identity;
        Some(provenance)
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
    /// Lowercase info hashes SeaDex has flagged as "best" for this
    /// target's AniList ID. A candidate whose hash is in this set
    /// bypasses the title/season/episode heuristic filters — SeaDex
    /// has already confirmed the release by AniList ID, so any
    /// title-based check is strictly inferior. Without this bypass,
    /// a smol/neoDESU-style release titled `Monogatari (Season 9)`
    /// would be rejected for a Kizumonogatari Part 2 target because
    /// the season check would see "Season 9" and disagree
    /// with the Part-2 expected season.
    seadex_hashes: &'a HashSet<String>,
    /// #23 — Nyaa uploader name to restrict searches to. Goes straight
    /// into `SearchOptions.user`, which Nyaa translates to `?u=<name>`
    /// — server-side filter, so fewer/faster responses. Empty string
    /// means no restriction. Resolved from the per-series override or
    /// the global default at the entry point.
    restrict_user: &'a str,
    /// Score a `v2` / PROPER / REPACK above the plain release; off
    /// under the `do_not_prefer` proper policy. Goes straight into
    /// `SearchOptions.prefer_revisions`.
    prefer_revisions: bool,
    /// `config.prefer_subs`, for the base score: a dub or dual-audio
    /// release loses 15 when on and gains 15 when off. Every series
    /// search passed `true` whatever was saved.
    prefer_subs: bool,
    /// The series' own episode count (0 when unknown), for
    /// [`seadex_pick_is_another_episode`].
    episode_count: i32,
    /// Drop releases that name a special (`OVA 01`, `- SP1`): true for
    /// the automatic passes over a TV-format target, whose specials
    /// are never the episode being searched for. The interactive
    /// lists (`require_verbatim = false`) and an OVA / special entry
    /// keep them.
    reject_specials: bool,
    /// #30 / #303 — How the target's release numbers read
    /// (`SeriesSearchCtx::numbering`). Under `Reading::Either` the
    /// episode filter takes the relative number (target_ep, AL's own
    /// numbering) or the absolute one (target_ep + offset, what
    /// SubsPlease-style TV releases use for sequel cours); a split
    /// part reads the absolute one only. Relative for first-season
    /// entries and for series whose relation cache hasn't populated
    /// yet, and for the franchise pass, whose target already carries
    /// the absolute number.
    numbering: Numbering,
    /// Issue #28 — torznab/newznab indexers to fan out to
    /// alongside the Nyaa-direct fetch. Loaded once at the top of
    /// `collect_scored_for_target` so the per-`run_queries` call
    /// doesn't re-read the DB. Empty slice = Nyaa-only behavior
    /// (the v1.4 default; what every install sees until the user
    /// adds a row in Settings → Indexers).
    indexers: &'a [std::sync::Arc<dyn crate::services::indexers::Indexer>],
    /// The series' [`SearchMemo`], set on the BD probe pass only.
    memo: Option<&'a SearchMemo>,
    /// Send no `native_script_query` to Nyaa's English-translated
    /// category. True on the automatic paths when
    /// `config.skip_native_script_queries` is on, unless an alternate
    /// title is in such a script (the user asked for that name); false
    /// for the interactive batch list, which sends every query.
    skip_native_script: bool,
    /// Whether a person waits on the Nyaa searches (the interactive
    /// batch list, one episode's auto-search button, Mark failed's
    /// replacement search), which go out during a Nyaa cooldown that
    /// was running when they began, or not.
    asked: nyaa::Asked,
    /// Read Nyaa's RSS form of page 1 (about half the bytes) instead of
    /// the HTML page. True on the automatic paths; the interactive batch
    /// list reads the HTML page, the newest listing (Nyaa's edge may
    /// serve the RSS form up to 5 minutes old).
    nyaa_rss: bool,
}

/// Same idea, but for the interactive-search helper which has a
/// smaller shared context and no batch override.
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
    /// Configured torznab/newznab indexers to fan out to, snapshot-
    /// cloned out of `IndexerCache` once at the entry point. Empty
    /// slice = Nyaa-only behavior (matches the auto-search
    /// `AutoQueryCtx::indexers` contract). Without this the
    /// interactive picker per-episode flow only surfaces Nyaa-direct
    /// results — torznab matches that auto-search and the batch
    /// picker would surface stayed invisible.
    indexers: &'a [std::sync::Arc<dyn crate::services::indexers::Indexer>],
    /// Nyaa category filter set — one of `1_2` (English-translated),
    /// `1_0` (Anime All, includes raws/foreign subs), or the MUSIC
    /// pair. Computed from `config.allow_non_english` at the entry
    /// point via `quality::nyaa_categories_for_format`. Previously the
    /// interactive path hardcoded `1_0`, which silently leaked raw
    /// Japanese releases and non-English-sub foreign releases into
    /// results even when the user had left "Allow non-English" off.
    categories: &'a [String],
    /// See the note on `AutoQueryCtx::seadex_hashes`. The interactive
    /// path's consequences for failing the bypass are more severe
    /// than the auto path: `run_queries_interactive` applies
    /// the season check *unconditionally*, including for Single
    /// (movie) targets, where the auto path's `matches_target`
    /// skips it. That's why the smol Kizumonogatari II release
    /// vanished from interactive search even though auto search
    /// surfaced it.
    seadex_hashes: &'a HashSet<String>,
    /// #23 — see `AutoQueryCtx::restrict_user`.
    restrict_user: &'a str,
    /// See `AutoQueryCtx::prefer_revisions`.
    prefer_revisions: bool,
    /// See `AutoQueryCtx::prefer_subs`.
    prefer_subs: bool,
    /// #30 / #303 — see `AutoQueryCtx::numbering`.
    numbering: Numbering,
    /// A person's search (`nyaa::Asked::by_person`), begun when the
    /// entry point built this context: its Nyaa searches go out during
    /// a cooldown that was already running then.
    asked: nyaa::Asked,
}

/// The raw answers of one series' BD probe, shared by every target of
/// that series so each probe query is sent once. The probe's queries
/// (`quality::bd_probe_queries`) never name the episode, and a 13-episode
/// series sent the same ones 13 times; the other passes name the target
/// and are not memoized. The upgrade sweep makes one per series and the
/// auto-search handler one per request (one series). It holds answers
/// only: gating, scoring and `seen` stay per target. Only successful
/// answers are kept, so a failed search is asked again and still reaches
/// `nyaa::search_failure_since`. Bound: one series' distinct probe
/// queries, freed with the memo when that series is done.
#[derive(Default)]
pub struct SearchMemo {
    nyaa: std::sync::Mutex<HashMap<NyaaMemoKey, Vec<SearchResult>>>,
    /// Per (query, categories, indexer id): a failed indexer is asked
    /// again while the others answer from here.
    indexers: std::sync::Mutex<HashMap<IndexerMemoKey, Vec<crate::services::indexers::Release>>>,
}

type IndexerMemoKey = (String, Vec<i32>, i64);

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
                .map(|idx| {
                    memo.get(&key(idx.id()))
                        .map(|releases| IndexerSearchOutcome {
                            indexer_id: idx.id(),
                            indexer_name: idx.name().to_string(),
                            result: Ok(releases.clone()),
                        })
                })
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
                    && let Ok(releases) = &o.result
                {
                    memo.insert(key(o.indexer_id), releases.clone());
                }
                *slot = outcome;
            }
        }
        outcomes.into_iter().flatten().collect()
    }
}

/// Whether a query names a title in a script of its own: a kana, kanji
/// or hangul letter, or letters under half Latin (ASCII, Latin-1, Latin
/// Extended). Nyaa's English-translated category almost never holds a
/// release named that way without its romaji or English title too (14
/// of the 22,868 AnimeTosho corpus titles hold a series' CJK native
/// title with an English-sub marker and neither of those, mostly
/// Chinese donghua), so the automatic paths can be told to send no such
/// query there (`config.skip_native_script_queries`, off by default).
/// A Greek letter in a romaji title (`Kidou Senshi Ζ Gundam`) does not
/// count, and a query with no letters (`86 05`) is not one.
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
/// `Show - 05`). Only the Nyaa half is narrowed; the indexers still get
/// every query as built.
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

/// Run a set of queries against Nyaa page 1, collecting valid candidates.
///
/// Queries run concurrently under the process-wide `nyaa::NYAA_CONCURRENCY`
/// semaphore — `buffer_unordered` starts up to `NYAA_BUFFER` futures in
/// parallel, each acquires a Nyaa permit before its HTTP request, so the
/// actual in-flight outbound request count never exceeds
/// `nyaa::NYAA_MAX_CONCURRENCY` regardless of how many `run_queries`
/// callers are active simultaneously. The buffer is larger than the
/// semaphore so a freed permit is always handed off to an already-
/// polling future, keeping the pipeline saturated.
///
/// Response ordering changes vs. the previous sequential loop — two
/// queries that surface the same release may resolve in either order,
/// so the `seen.insert` dedup now attributes the "winning" copy to
/// whichever query happened to land first. Downstream code scores
/// candidates independently and sorts by score, so the attribution
/// shift is invisible in the final output.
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
            // (`native_script_query`); other categories and the indexers do.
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
            match ctx.memo {
                Some(memo) => memo.nyaa_search(&opts, search).await,
                None => search.await,
            }
        })
        .buffer_unordered(nyaa::NYAA_BUFFER)
        .collect::<Vec<_>>();

    // Issue #28 — fan out to configured torznab/newznab
    // indexers concurrently with the Nyaa stream. The indexer
    // results land in the same `candidates` Vec via the same
    // dedup/match pipeline; downstream scoring sees a unified
    // pool. Empty `ctx.indexers` (the v1.4 default) skips this
    // pass entirely so behavior is unchanged for users who
    // haven't configured any indexers.
    //
    // PR #107 review fix #1+#3: collect raw `Release` records
    // (not pre-converted to SearchResult) so `dedup_for_auto_search`
    // can apply priority-based attribution + max-seeders aggregation
    // across indexers reporting the same infohash. Per-query
    // fan-outs run concurrently via `buffer_unordered` so a slow
    // indexer holds up only its own slot, not subsequent queries.
    // The indexers get the queries as built (`queries`, not
    // `nyaa_queries`): `Show - 05` and `Show 05` are one search at Nyaa
    // only because Ryokan's own Nyaa client drops the lone `-`.
    let indexer_half = async {
        if ctx.indexers.is_empty() {
            return Vec::new();
        }
        let outcome_streams: Vec<_> = stream::iter(queries.iter().cloned())
            .map(|query| async move {
                let search_query = crate::services::indexers::SearchQuery {
                    q: query.clone(),
                    categories: ctx.indexer_categories.to_vec(),
                    limit: None,
                    offset: None,
                };
                let outcomes = match ctx.memo {
                    Some(memo) => memo.fan_out_search(ctx.indexers, &search_query).await,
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
        // Cross-indexer + cross-query dedup with priority attribution
        // (decision #3): when two indexers report the same infohash,
        // the lowest-priority-number indexer wins attribution and
        // seeders aggregate via `max`. Without this the per-`run_queries`
        // `seen` HashSet (further down) would attribute by HashMap
        // iteration order — nondeterministic.
        crate::services::indexers::dedup_for_auto_search(releases)
    };
    // Both halves run at once; each keeps its own limits (the Nyaa
    // semaphore, the fan-out's buffer). The merge below is unchanged:
    // Nyaa's results first, then the indexers'.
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

    // Releases the gate turned away in this call. They stay out of
    // `seen` so a later pass with more aliases can admit them, but the
    // same release comes back from every query and category here and
    // re-classifying it (a title parse plus the alias loop) each
    // time is pure waste.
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
            // SeaDex trusts its AniList-ID-based curation over any
            // title heuristic. A hash match here means the release
            // is the community-curated best for this series, even
            // if its Nyaa title carries a season marker that would
            // otherwise fail `matches_target` (e.g. smol's
            // `Monogatari (Season 9)` release for a Kizumonogatari
            // Part 2 target).
            //
            // Batch filter runs unconditionally even for SeaDex
            // matches: an episode-search target with `allow_batch=
            // false` is an explicit "don't pull batches during
            // per-episode search" request from the user, and
            // silently letting SeaDex-curated batches through would
            // bypass that setting. SeaDex bypasses *heuristic* title
            // matching, not the user's batch-allowed policy.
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
            if ctx.reject_specials
                && release_title::parse(&result.title).is_special_for(ctx.gate.anchors())
            {
                tracing::debug!("auto-search: skipping special release {:?}", result.title);
                rejected_here.insert(dedupe_key);
                continue;
            }
            let Some(provenance) = ctx.gate(&result) else {
                rejected_here.insert(dedupe_key);
                continue;
            };
            // Only an accepted candidate counts as seen: a release a later
            // pass can admit (an alternate title in the extended pass) must
            // not be shadowed by its rejection here.
            seen.insert(dedupe_key);
            result.match_provenance = Some(provenance);
            candidates.push(result);
        }
    }

    // Indexer results go through the same dedup + match gate as
    // Nyaa results so downstream scoring is uniform. The dedup
    // key (info_hash | title) catches the case of an indexer
    // surfacing a release Nyaa already returned via Prowlarr's
    // Nyaa indexer — no double-counting.
    for mut result in indexer_responses {
        let dedupe_key = if !result.info_hash.is_empty() {
            result.info_hash.clone()
        } else {
            result.title.to_lowercase()
        };
        if seen.contains(&dedupe_key) || rejected_here.contains(&dedupe_key) {
            continue;
        }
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
        if ctx.reject_specials
            && release_title::parse(&result.title).is_special_for(ctx.gate.anchors())
        {
            tracing::debug!("auto-search: skipping special release {:?}", result.title);
            rejected_here.insert(dedupe_key);
            continue;
        }
        let Some(provenance) = ctx.gate(&result) else {
            rejected_here.insert(dedupe_key);
            continue;
        };
        // Only an accepted candidate counts as seen: a release a later
        // pass can admit (an alternate title in the extended pass) must
        // not be shadowed by its rejection here.
        seen.insert(dedupe_key);
        result.match_provenance = Some(provenance);
        candidates.push(result);
    }
}

/// Run queries for interactive search with relaxed matching.
/// Uses relaxed alias matching (0.5 threshold) but still filters by season
/// and episode to avoid showing results from wrong seasons. Allows batch
/// results so users can see and pick them.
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

    // Fan out to configured torznab/newznab indexers in parallel with
    // the Nyaa stream. Empty `ctx.indexers` skips the pass entirely;
    // users without indexer rows configured see Nyaa-only results,
    // identical to v1.4 behavior. Helper is named so it can be
    // tested in isolation against a wiremock'd torznab/newznab. The
    // indexers get the queries as built, not `nyaa_queries`.
    let (responses, indexer_responses): (Vec<_>, Vec<SearchResult>) = tokio::join!(
        nyaa_half,
        fan_out_indexers_for_interactive(queries, ctx.indexers, ctx.indexer_categories)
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

    // Run torznab/newznab indexer results through the same relaxed-
    // alias / season / episode gate as Nyaa results. Dedup-key collision
    // (same infohash returned by both Nyaa and a torznab Prowlarr
    // mirror) takes the first-seen — Nyaa wins because its results are
    // merged first above, which is fine: per-component scoring is identical.
    let indexer_opts = indexer_score_options(
        ctx.preferred_groups,
        ctx.preferred_resolution,
        ctx.prefer_subs,
        ctx.prefer_revisions,
    );
    for mut result in indexer_responses {
        let usenet = is_usenet_indexer(ctx.indexers, result.indexer_id);
        let (score, breakdown) =
            crate::services::scoring::score_indexer_result(&result, &indexer_opts, !usenet);
        result.score = score;
        result.score_breakdown = breakdown;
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

/// A torznab / newznab release as a search result carrying the base
/// score a Nyaa row gets from its scraper (seeders, preferred group and
/// resolution, revision, audio: `scoring::score_indexer_result`). The
/// conversion alone leaves the score at zero with no breakdown, and both
/// collectors built on that: an indexer's `v1` tied with its `v2`, and a
/// result of the preferred resolution scored like any other.
fn scored_indexer_result(
    release: crate::services::indexers::Release,
    opts: &SearchOptions,
    indexers: &[std::sync::Arc<dyn crate::services::indexers::Indexer>],
) -> SearchResult {
    let mut result = release.into_search_result();
    let usenet = is_usenet_indexer(indexers, result.indexer_id);
    let (score, breakdown) = crate::services::scoring::score_indexer_result(&result, opts, !usenet);
    result.score = score;
    result.score_breakdown = breakdown;
    result
}

/// Whether a SeaDex pick plainly holds other episodes than the one
/// searched for. SeaDex vouches for the series, which is why a pick
/// skips the title gate (its Nyaa title may name the series as no alias
/// does), but not for the episode: a pick titled `- 01` was grabbed for
/// episode 2 over the episode 2 on offer, and recorded as it. Only
/// numbers that are the series' own are judged. A run past its episode
/// count counts on from an earlier season in a way this cannot place (a
/// megapack, an absolute-numbered cour), and such a pick stays the
/// curated release it was, as does one that names no episode.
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
    let reading = numbering.for_tag(numbering::season_tag(&release));
    let holds_target = if parsed.len() > 2 && release.is_batch() {
        pack_episode_match(&parsed, *target_ep, reading)
    } else {
        episode_match(&parsed, *target_ep, reading)
    };
    !holds_target
}

/// Fan out interactive-search queries to configured torznab/newznab
/// indexers, dedup the resulting Releases (cross-indexer + cross-
/// query), and convert each survivor to the `SearchResult` shape so
/// the caller can run the same relaxed-alias / season / episode gate
/// it runs over Nyaa results. Empty `indexers` returns an empty Vec
/// without firing any HTTP — preserves the v1.4 Nyaa-only baseline
/// for users who haven't configured any torznab/newznab rows.
///
/// Pulled out of `run_queries_interactive` so the indexer-side of
/// the bug fix can be tested directly against a wiremock without
/// also having to mock Nyaa. The auto-search path's `run_queries`
/// has the same shape inline; deduping the two would require
/// threading a `seen` HashSet through, and the savings aren't worth
/// the indirection.
async fn fan_out_indexers_for_interactive(
    queries: &[String],
    indexers: &[std::sync::Arc<dyn crate::services::indexers::Indexer>],
    indexer_categories: &[i32],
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
        .map(|r| r.into_search_result())
        .collect()
}

/// Per-result interactive filter. Pulled out of `run_queries_interactive`
/// so both the Nyaa loop and the indexer-fan-out loop apply the
/// same relaxed-alias / season / episode / identify gate
/// without code duplication.
fn apply_interactive_filter_and_push(
    mut result: SearchResult,
    ctx: &InteractiveQueryCtx<'_>,
    seen: &mut HashSet<String>,
    candidates: &mut Vec<SearchResult>,
) {
    // Dedup is namespaced by source: Nyaa-direct results dedup
    // against each other (Nyaa returns the same release across
    // multiple alias-query passes), and indexer results dedup
    // per-indexer (`<id>:<hash>`). A release that surfaces from
    // BOTH Nyaa and an indexer (e.g. a Prowlarr Nyaa-mirror, or a
    // tracker that re-uploads public releases) shows up as TWO
    // rows — once attributed to Nyaa, once to the indexer — so the
    // user can pick a preferred tracker.
    //
    // This implements the "interactive search policy (decision
    // #3)" called out in `services::indexers::dedup_for_auto_search`'s
    // doc comment: per-(indexer, infohash) rows so the user has
    // actual attribution to pick from. The pre-fix dedup keyed
    // only on `info_hash`, which silently collapsed indexer rows
    // into their Nyaa twin and made the new Indexer column always
    // read "Nyaa" for any release Nyaa also carried — exactly the
    // symptom that surfaced post-rollout when nekoBT searches
    // returned successful responses but the modal showed no
    // nekoBT-attributed rows.
    let source_tag = match result.indexer_id {
        Some(id) => id.to_string(),
        None => "nyaa".to_string(),
    };
    let dedupe_key = if !result.info_hash.is_empty() {
        format!("{source_tag}:{}", result.info_hash)
    } else {
        format!("{source_tag}:{}", result.title.to_lowercase())
    };
    if !seen.insert(dedupe_key) {
        return;
    }
    // SeaDex trusts its AniList-ID-based curation over any title
    // heuristic. If this hash is in the set, skip all alias / season /
    // episode checks below — the unconditional season check in
    // particular drops releases like smol's `Monogatari (Season 9)`
    // for a Kizumonogatari Part 2 target, even though SeaDex has
    // already confirmed the AniList ID match.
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
    // Relaxed alias matching: lower threshold than auto search. The
    // fuzzy half scores distinctive tokens only (#219) so a "The
    // Animation" release can't ride in on the format words alone.
    let normalized_title = aliases::gate_title(&result.title);
    let title_tokens = token_set(&normalized_title);
    // Relaxed alias matching: lower threshold than auto search and no
    // surplus budget, so users see a broader set of candidates to pick
    // from. The fuzzy half scores distinctive tokens only (#219).
    let Some(alias_match) = aliases::best_alias_match(
        &normalized_title,
        &title_tokens,
        ctx.aliases,
        aliases::RELAXED_ALIAS_POLICY,
    ) else {
        return;
    };
    // Season check: reject results clearly from a different season
    let release = release_title::parse(&result.title);
    if !ctx.numbering.season_allowed(&release, ctx.expected_season) {
        return;
    }
    // Episode check for single-episode targets (allow batches through).
    // #30 — A release passes if its parsed number matches either the
    // relative target (AL's per-cour numbering) OR the absolute number
    // `target + absolute_offset` (what SubsPlease-style TV releases use
    // for sequel cours, e.g. JJK S3 E9 shipped as "Jujutsu Kaisen -
    // 56" with offset 47). When offset is 0 this collapses to the
    // legacy strict-relative behavior.
    if let SearchTarget::Episode(target_ep) = ctx.target
        && !result.is_batch
    {
        // A half episode or an extra reads no episode and would sit on
        // every episode's list; the import gives it no slot either.
        if release.half_episode || release.extra {
            return;
        }
        let parsed = release.for_series(ctx.gate.anchors()).episodes;
        let reading = ctx.numbering.for_tag(numbering::season_tag(&release));
        if !parsed.is_empty() && !episode_match(&parsed, *target_ep, reading) {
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
/// admit a release through. The franchise aliases admit absolute-numbered
/// releases named only by the franchise (`Jujutsu Kaisen - 56` for a
/// sequel cour), the extended ones a release named by a synonym
/// (`[EA]<synonym>_09_`); without them scoring read no episode and took
/// the unparseable penalty.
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

/// #30 — Episode-filter acceptance check. A release's parsed episode
/// numbers match the target when they carry the number `numbering`
/// reads as the target: under `Reading::Either` (a bare offset, the #30
/// rule) the relative target number (AL's own per-cour numbering) or
/// the absolute one derived by adding the cumulative prior-cour episode
/// count; under the other readings that one alone (#303). An offset of
/// 0 reduces to the strict-relative path used for first-season entries
/// and for series whose relation cache hasn't populated yet. A caller
/// holding the parsed title passes `numbering.for_tag(..)`, so a season
/// tag stays relative.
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

/// The target a search query names: under `Reading::Absolute` an
/// episode target carries the absolute number (#303: Steel Ball Run
/// 2nd - 3rd STAGE's episode 6 is queried as `07`, or the release is
/// never fetched), otherwise the target as it is.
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

/// Build group-prefixed queries for the fallback search.
/// e.g. "SubsPlease Jujutsu Kaisen - 01", "SubsPlease Jujutsu Kaisen 01"
fn build_group_queries(
    detail: &AnimeDetail,
    target: &SearchTarget,
    preferred_groups: &[String],
    alternate_titles: &[String],
) -> Vec<String> {
    // Skip `collect_aliases_with_variants` here — that helper also
    // builds the combined own+variant list (for `matches_target`'s
    // alias pool), which `build_group_queries` never consumes. Fetch
    // the two pieces we actually need directly and leave the combined
    // allocation to the call sites that use it.
    let canonical_aliases = if alternate_titles.is_empty() {
        collect_aliases(detail)
    } else {
        dedupe_strings([collect_aliases(detail), alternate_titles.to_vec()].concat())
    };
    let variant_aliases = sequel_variant_aliases(&canonical_aliases);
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
        // Variants run collapsed: one query per (group × variant). Every
        // Nyaa query is a sequential HTTP round-trip, and the two-form
        // fan-out on canonical aliases already covers the hyphen vs
        // bare-number convention; variants emit the zero-padded form
        // only because it's the most common release-group shape.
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

/// Resolve the best-available classification for an on-disk episode. Public
/// so RSS upgrade detection can use the same hydration order.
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
            );
        }
        if !tag.release_title.is_empty() {
            return source::classify_release_sync(&tag.release_title, None);
        }
    }
    // No usable tag — fall back to the on-disk filename + parsed quality.
    source::classify_release_sync(&file.filename, Some(&file.quality))
}

pub fn target_label(target: &SearchTarget) -> String {
    match target {
        SearchTarget::Single => "Single".to_string(),
        SearchTarget::Episode(ep) => format!("Episode {}", ep),
    }
}

/// Per-series search context resolved from the `series` row (with
/// fallbacks to global `config` defaults for the user-controlled
/// overrides). One DB hit per entry-point call for the series row
/// plus one extra when `absolute_offset > 0` to walk the franchise
/// root titles.
struct SeriesSearchCtx {
    /// #23 — Extra tokens appended verbatim to every Nyaa query after
    /// the title aliases. Empty means no extra tokens.
    custom_tokens: String,
    /// #23 — Nyaa uploader name (`?u=<name>`) server-side filter.
    /// Empty means no restriction.
    restrict_user: String,
    /// From `config.proper_policy`; see `AutoQueryCtx::prefer_revisions`.
    prefer_revisions: bool,
    /// #30 / #303 — How the series' release numbers map onto its own
    /// episodes (`Series::numbering`): the stored offset and the reading
    /// its source and the user's choice give. The episode filter,
    /// scoring and the episode queries all read it.
    numbering: Numbering,
    /// The offset the franchise pass and the franchise-name aliases run
    /// with: the absolute offset of a rule or a TV walk, 0 for a split
    /// (#303: groups name a split by its own MAL entry, and the franchise
    /// head would pull in every other part of the franchise) and for
    /// AniList numbering.
    franchise_offset: i32,
    /// #30 — Titles of every TV-format ancestor on the PREQUEL chain.
    /// Used to build queries like `Jujutsu Kaisen 56` that a Nyaa text
    /// search will actually match against a SubsPlease-shaped release
    /// title. The cour-specific AL titles (e.g. "JUJUTSU KAISEN Season
    /// 3: The Culling Game Part 1", "Jujutsu Kaisen: Shimetsu Kaiyuu
    /// Zenpen") don't appear in SubsPlease release names, so without
    /// these franchise-root titles the absolute-numbered release is
    /// never in the candidate pool — loosening the filter alone is
    /// not enough. Empty for first-season entries.
    franchise_aliases: Vec<String>,
    /// The user's alternate titles for the series (one per line on the
    /// series page). First-class aliases: they drive the primary
    /// queries and count as an exact match at the title gate, the same
    /// as the AniList titles. Read off the series row here rather than
    /// the metadata detail so a title added a minute ago counts on the
    /// next search, cache or no cache.
    alternate_titles: Vec<String>,
    /// #330 — Which release groups the automatic paths may take: the
    /// series' own list, else the strict Preferred Group list, minus the
    /// Blocked Group list. The automatic collectors drop what it refuses
    /// before scoring; the interactive lists sink it to the bottom.
    group_filter: GroupFilter,
}

/// Resolve per-series search overrides + the cumulative-prior-episodes
/// offset, falling back to global defaults from `config`. Per-series
/// user overrides (`#23`) win when non-empty; the `#30` offset and
/// franchise aliases have no global default (both are derived from
/// the per-series relation cache).
async fn resolve_search_overrides(
    db: &SqlitePool,
    detail: &AnimeDetail,
    config: &Config,
) -> SeriesSearchCtx {
    let row = series_row_for_detail(db, detail).await;
    match row {
        Some(s) => {
            let mut ctx = resolve_search_overrides_from_row_async(db, &s, config).await;
            // Issue #300: the franchise name is not an extended alias of
            // a later entry, but with an absolute offset the franchise
            // pass can still take "Mushoku Tensei - 12" for the second
            // cour's episode 1, since there it is matched against the
            // absolute number only.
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
            // No series row means the entry isn't in the library yet;
            // no relation cache to pull an offset from, so the filter
            // stays strict-relative. This only affects provisional
            // Sonarr-shim searches for unadded series.
            numbering: Numbering::relative(),
            franchise_offset: 0,
            franchise_aliases: Vec::new(),
            alternate_titles: Vec::new(),
            group_filter: GroupFilter::new(config, ""),
        },
    }
}

/// The library row a search's detail belongs to. By AniList id first.
/// A detail from the MAL fallback (an AniList outage, or Force MAL
/// fallback) carries `id = -mal_id`, which matches only a MAL-sourced
/// row; an AniList row is then found by its MAL id, but only when one
/// library row has it (#292: AniList splits some MAL entries, and a
/// guessed part would apply the wrong part's overrides). Without this
/// the row's overrides, its group filter included (#330), were dropped
/// for as long as the outage lasted.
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

/// RSS's rule for a one-episode entry and a title that names no episode
/// (`rss::WholeEntry`), when `target` is a film or one-episode entry
/// searched as one release. `None` for an episode target, and for the
/// `Single` target a batch list or an episode-set sweep runs over a
/// series with several episodes, whose unnumbered titles are its packs.
async fn whole_entry_for(
    db: &SqlitePool,
    detail: &AnimeDetail,
    target: &SearchTarget,
    franchise: &std::sync::Arc<identify::Franchise>,
) -> Option<std::sync::Arc<rss::WholeEntry>> {
    if !matches!(target, SearchTarget::Single)
        || !media::EntryShape::of(&detail.format, detail.episodes).is_single()
    {
        return None;
    }
    let row = series_row_for_detail(db, detail).await;
    Some(std::sync::Arc::new(
        rss::WholeEntry::load(db, detail, row, franchise.clone()).await,
    ))
}

/// Nyaa categories for one series, or none at all when the built-in
/// Nyaa search is switched off on its Indexers-tab card. An empty list
/// builds no Nyaa queries, so every collector then runs on the
/// configured indexers alone; the fan-out and merge need no other
/// change.
fn nyaa_search_categories(config: &Config, format: &str) -> Vec<String> {
    if !config.nyaa_enabled {
        return Vec::new();
    }
    quality::nyaa_categories_for_format(format, config.allow_non_english)
}

/// Async entry-point variant — hits the DB for franchise aliases when
/// the series has a non-zero offset. The sync test variant below is
/// kept for unit tests that don't need the alias lookup.
async fn resolve_search_overrides_from_row_async(
    db: &SqlitePool,
    series: &crate::models::series::Series,
    config: &Config,
) -> SeriesSearchCtx {
    let mut ctx = resolve_search_overrides_from_row(series, config);
    ctx.franchise_aliases = franchise_aliases_for_row(db, series).await;
    ctx
}

/// The names absolute-numbered releases of a library row carry, when it
/// has a franchise offset ([`franchise_offset`]): the titles of the
/// entries before it. Empty otherwise. RSS reads the same list
/// (`rss::series_metas`).
pub(crate) async fn franchise_aliases_for_row(
    db: &SqlitePool,
    series: &crate::models::series::Series,
) -> Vec<String> {
    if franchise_offset(series) <= 0 || series.anilist_id == 0 {
        return Vec::new();
    }
    // #206 — When the offset came from an anime-relations rule the
    // rule names the entry whose title absolute-numbered releases
    // carry, which is not always the PREQUEL-chain root. Its titles
    // come from the provider cache (the metadata refresh hydrates
    // them); an uncached source falls back to the walk so this is
    // never worse than before.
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
        franchise_offset: franchise_offset(series),
        // Left empty in the sync variant — callers that need them use
        // the async variant. Tests pin the sync variant's behavior on
        // the other fields only.
        franchise_aliases: Vec::new(),
        alternate_titles: series.alternate_title_list(),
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

/// #23 — Append user-supplied custom query tokens to every query in
/// the list. Empty tokens is a no-op so the common path stays
/// allocation-free. Tokens are appended verbatim — users can pass any
/// Nyaa query syntax (quoted phrases, minus-prefix exclusions, etc.)
/// that `build_queries_from_aliases` didn't generate.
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

/// Build the Nyaa text-query variants for each alias. The full sweep
/// emits four variants per alias for Episode targets (`title 9`,
/// `title - 09`, `title 09`, `"title" 09`) to cover punctuation and
/// padding conventions across uploaders, plus two variants for Single
/// targets (bare + phrase-match).
///
/// #23 follow-up — When a Nyaa uploader restriction (`?u=<name>`) is
/// active those variants collapse to the same token set against a
/// single uploader's catalog: Nyaa's tokenizer ignores punctuation,
/// and the phrase-match variant narrows a result set that's already
/// narrowed by the server-side user filter. Running all four in
/// sequence burned 15–25s per sweep for no additional coverage.
/// `collapsed = true` emits a single canonical variant per alias —
/// the zero-padded episode form (`title 09`) for Episode targets, the
/// bare alias for Single targets — cutting the per-alias query count
/// 4→1 (Episode) and 2→1 (Single).
/// Compute canonical aliases, variant aliases, and the combined match
/// list for a detail. The canonical aliases run through the full query
/// fan-out (`build_queries_from_aliases` with the call-site's `collapsed`
/// flag); the variants run through a single-query collapsed path to keep
/// the per-sweep Nyaa HTTP round-trip count bounded — each query is a
/// sequential network hit inside `run_queries`, so a 6-extra-aliases ×
/// 4-queries-per-alias fan-out doubled the end-to-end search latency
/// visibly in the wild (issue #84 follow-up).
fn collect_aliases_with_variants(detail: &AnimeDetail) -> (Vec<String>, Vec<String>, Vec<String>) {
    let canonical = collect_aliases(detail);
    let variants = sequel_variant_aliases(&canonical);
    let combined = if variants.is_empty() {
        canonical.clone()
    } else {
        dedupe_strings(canonical.iter().chain(variants.iter()).cloned().collect())
    };
    (combined, canonical, variants)
}

/// Build the per-sweep query list — canonical aliases at full fan-out,
/// variants collapsed to one query each. See the docstring on
/// `collect_aliases_with_variants` for the latency rationale.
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

/// Human-readable short label for a series, used in SeaDex lookup log
/// rows. Prefers the English title and falls back to romaji so users
/// browsing the Log Viewer see the same title the Auto Search banner
/// uses.
fn display_title(detail: &AnimeDetail) -> &str {
    if !detail.title_english.is_empty() {
        &detail.title_english
    } else {
        &detail.title_romaji
    }
}

/// Map the config's resolution preference to the bare-number string form that
/// Nyaa search options expect ("480", "720", "1080", "2160").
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

/// Numbers that look like episode numbers but are actually technical metadata.
#[cfg(test)]
mod tests {
    use super::*;

    // ── fan_out_indexers_for_interactive ─────────────────────────────
    //
    // Regression coverage for the interactive-search bug where torznab/
    // newznab indexers were wired up correctly for auto-search and RSS
    // but completely skipped on the per-episode interactive picker.
    // `find_all_for_target` didn't accept an indexer cache and
    // `run_queries_interactive` didn't fan out — every result came
    // straight from Nyaa and the user saw no nekoBT hits even when
    // logs proved the indexer WAS being queried (by auto-search /
    // RSS, on a separate code path). These tests pin the helper that
    // closed the gap.

    /// Empty indexer slice = no-op + no HTTP. Preserves the v1.4
    /// Nyaa-only baseline for users who haven't configured any
    /// torznab/newznab rows. Without this guard, every interactive
    /// search would pay a futures-iter setup cost and the bug-fix
    /// would have landed as a regression for the majority of users.
    #[tokio::test]
    async fn fan_out_skips_when_no_indexers_configured() {
        let result = fan_out_indexers_for_interactive(
            &["any query".to_string()],
            &[], // no indexers configured,
            &[],
        )
        .await;
        assert!(
            result.is_empty(),
            "empty indexer slice must short-circuit to an empty Vec without firing any HTTP"
        );
    }

    /// Torznab indexer end-to-end: configure a wiremock'd torznab
    /// indexer, call the helper, assert that the resulting
    /// SearchResult carries the indexer's name (so the UI's
    /// "Indexer" column attributes it correctly).
    /// #219 follow-up: an adult title asks the indexer for the XXX
    /// parent category alongside anime, because Prowlarr and Jackett
    /// file sukebei there and a 5070-only request returns nothing.
    /// The mock only answers a request whose `cat` is exactly
    /// `5070,6000`, so a regression to the anime-only default fails
    /// the count.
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
        let results =
            fan_out_indexers_for_interactive(&["Adult Show".to_string()], &indexers, &categories)
                .await;
        assert_eq!(results.len(), 1, "the XXX-tagged release comes back");
        assert_eq!(results[0].title, "[sukebei] Adult Show - 01");
    }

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

        let results =
            fan_out_indexers_for_interactive(&["Test Show".to_string()], &indexers, &[]).await;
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

    /// Per-source dedup invariant: a release that surfaces from
    /// BOTH Nyaa and an indexer with the same infohash must appear
    /// as TWO rows in the candidate pool, one per source. This is
    /// the explicit "interactive search policy (decision #3)" from
    /// `services::indexers::dedup_for_auto_search`'s doc.
    ///
    /// Pre-fix the dedup keyed only on `info_hash`, which silently
    /// merged the indexer row into its Nyaa twin. Result: the
    /// "Indexer" column always read "Nyaa" for any release Nyaa
    /// also carried. nekoBT-attributable rows became invisible to
    /// the user even when nekoBT was returning identical results.
    /// The user reported this verbatim post-fan-out rollout.
    #[tokio::test]
    async fn interactive_filter_dedup_is_per_source_not_per_hash() {
        // Build a HashSet + candidates Vec by hand and exercise
        // `apply_interactive_filter_and_push` directly with two
        // SearchResults sharing an infohash but differing in
        // `indexer_id` (None = Nyaa, Some(7) = nekoBT). Pre-fix
        // both went through the same `seen.insert(hash)` and the
        // second got skipped; post-fix the source-namespaced key
        // lets both through.
        use std::collections::HashSet;
        let nyaa_result = SearchResult {
            match_provenance: None,
            title: "[smol] Nisemonogatari".to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders: 50,
            leechers: 0,
            downloads: 0,
            group: "smol".to_string(),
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

        // Build a permissive ctx so the alias / season / episode
        // gate downstream of the dedup doesn't reject anything.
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
            categories: &categories,
            indexers: &[],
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

    /// Counterpart: the SAME source returning the SAME hash twice
    /// (which happens because `run_queries_interactive` runs N
    /// alias-prefixed queries against Nyaa and they overlap) MUST
    /// still dedup. Without this branch surviving the per-source
    /// rewrite, every Nyaa result would land 3-5x in the candidate
    /// pool — the user would see massive duplication.
    #[tokio::test]
    async fn interactive_filter_still_dedups_within_a_single_source() {
        use std::collections::HashSet;
        let nyaa_result = SearchResult {
            match_provenance: None,
            title: "[smol] Nisemonogatari".to_string(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders: 50,
            leechers: 0,
            downloads: 0,
            group: "smol".to_string(),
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

        let aliases = vec!["Monogatari".to_string()];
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
            categories: &categories,
            indexers: &[],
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

    /// Newznab variant — identical wire format, identical client,
    /// just `kind = "newznab"`. Locks in that the indexer-name
    /// plumbing isn't accidentally torznab-specific. Without this,
    /// a future refactor that special-cased torznab would break
    /// usenet attribution silently.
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

        let results =
            fan_out_indexers_for_interactive(&["Test Show".to_string()], &indexers, &[]).await;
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

    // Regression: build_upgrade_targets must skip rows the user has pinned
    // via manual override. Otherwise the upgrade sweep selects a "better"
    // release, post-processing replaces the on-disk file, and the
    // manual_override SQL guards on record_grab / update_classification
    // silently drop the tag write — the user loses their pinned file with
    // no audit trail.
    #[test]
    fn build_upgrade_targets_skips_manual_override_rows() {
        let file = dummy_720p_episode_file(1);
        let mut tags = std::collections::HashMap::new();
        tags.insert(1_i32, pinned_720p_web_tag(true));

        let targets = build_upgrade_targets(
            &[file],
            &[1],
            Source::BluRay,
            Resolution::R1080p,
            false,
            false,
            &tags,
        );
        assert!(
            targets.is_empty(),
            "manual_override row should be skipped, got {} target(s)",
            targets.len()
        );
    }

    // Sanity check the regression test: with the same file but
    // manual_override = false, the upgrade target IS produced. Confirms the
    // skip is the new behavior, not an unrelated "everything skips" bug.
    #[test]
    fn build_upgrade_targets_yields_target_when_not_manual_override() {
        let file = dummy_720p_episode_file(1);
        let mut tags = std::collections::HashMap::new();
        tags.insert(1_i32, pinned_720p_web_tag(false));

        let targets = build_upgrade_targets(
            &[file],
            &[1],
            Source::BluRay,
            Resolution::R1080p,
            false,
            false,
            &tags,
        );
        assert_eq!(targets.len(), 1, "auto-classified row should be upgraded");
    }

    // An upgrade already downloading is not searched for again. The
    // Wanted cutoff tab hid such a slot while its "Search all" and the
    // daily sweep still targeted it and grabbed a second release.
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
            Source::BluRay,
            Resolution::R1080p,
            false,
            false,
            &tags,
        );
        assert!(
            targets.is_empty(),
            "a grabbed slot is an upgrade in flight, got {} target(s)",
            targets.len()
        );
    }

    // ── #23 — Search override resolver + token append ──────────────────────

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
        // One field set, the other blank — blank inherits, set wins.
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
        // #30 — series row carries the cached prior-cour episode count,
        // resolver lifts it verbatim onto the context used by the query
        // sweep.
        let mut series = series_with_overrides("", "");
        series.cumulative_prior_episodes = 47; // e.g. JJK S3 = S1(24) + S2(23)
        let cfg = cfg_with_defaults("", "");
        let ctx = resolve_search_overrides_from_row(&series, &cfg);
        assert_eq!(ctx.numbering, Numbering::either(47));
        assert_eq!(ctx.franchise_offset, 47);
    }

    #[test]
    fn resolve_overrides_reads_a_split_part_absolute_only() {
        // #303 — Steel Ball Run 2nd - 3rd STAGE: offset 1 from its split.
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
        // Defensive: a bad write somewhere upstream mustn't produce
        // negative episode numbers at the filter layer.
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

    // ── #23 follow-up — collapsed query variants when ?u= is active ────

    #[test]
    fn build_queries_full_mode_emits_four_episode_variants() {
        // Regression pin. The full sweep is what runs when no Nyaa
        // uploader filter is set; dropping any of these variants would
        // silently break coverage for uploaders that skip padding,
        // use a specific separator, etc.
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
    /// The built list (what the indexers get) keeps both.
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
        // With /user/<name> scope active, extra variants all return the
        // same uploader's catalog so we drop from 4→1 to cut wall-time.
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
        // One variant per alias — the case-insensitive dedupe on
        // `dedupe_strings` collapses romaji/english when they share a
        // lowercase key ("Jujutsu Kaisen" and "JUJUTSU KAISEN"), so a
        // typical three-field AL detail still produces two distinct
        // collapsed queries.
        let aliases = vec![
            "Jujutsu Kaisen".to_string(),
            "JUJUTSU KAISEN".to_string(),
            "呪術廻戦".to_string(),
        ];
        let out = build_queries_from_aliases(&aliases, &SearchTarget::Episode(56), true);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|q| q.ends_with(" 56")));
    }

    // ─── Tier 2 deferred — small testable helpers ───────────────────
    //
    // The audit flagged 139 missed mutants in this file. Most are in
    // `find_all_for_target`, `collect_scored_for_target`, and
    // `collect_scored_batches_for_target` — all of which call
    // `run_queries`/`run_queries_interactive` which makes live HTTP
    // requests to Nyaa and torznab indexers. Pinning those needs a
    // wiremock-Nyaa harness that doesn't exist yet (significant lift,
    // out of scope for this commit).
    //
    // The pure-function helpers ARE testable end-to-end without
    // network mocking. This block pins them.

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
        // The grab that went wrong: the extended pass matched this on
        // "Sousou no Frieren", its trailing words.
        let release = normalize_title(
            "[Tenrai-Sensei] Frieren: Beyond Journey's End (Season 1+OVAs) [BD][1080p][HEVC 10bit x265][Dual Audio] Sousou no Frieren",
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
    /// 2026-10-31 (issue #300). The 1st STAGE is its PREQUEL; the manga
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
    fn a_franchise_name_is_no_alias_of_a_later_entry() {
        // Issue #300: "JoJo no Kimyou na Bouken" (the head of a synonym)
        // matched the 2012 series' "01-03" pack verbatim for Steel Ball
        // Run's episode 1.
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
            "[Erai-raws] JoJo no Kimyou na Bouken: Steel Ball Run - 06 [1080p NF WEBRip HEVC AAC]",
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
        // Issue #300 follow-up. Taking the first segment as the
        // franchise would have dropped "Steel Ball Run" and kept "JoJo
        // no Kimyou na Bouken" for a series whose detail came from MAL.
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
                "[Erai-raws] JoJo no Kimyou na Bouken: Steel Ball Run - 06 [1080p NF WEBRip HEVC AAC]",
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
        // Brotherhood's romaji ends in the 2003 series' English title,
        // and only a head run of segments used to be checked.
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
        // Pin the English-first preference (line 1669). The
        // `replace -> "" / "xyzzy"` mutations are caught by asserting
        // the exact returned string, and `delete !` is caught by the
        // English-empty branch in the second test.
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
        // Empty title_english → `delete !` mutation at line 1669:8
        // would invert the guard and return romaji even when English
        // is present. Pin the empty-english fallback.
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
        // Pin line 1376's `absolute_offset > 0` guard. Mutating to
        // `>= 0` would activate the absolute-number branch even when
        // offset is zero, which is what the function explicitly avoids
        // (the offset=0 case must collapse to the strict-relative
        // path used for first-season entries).
        let mut parsed = HashSet::new();
        parsed.insert(parsed_value);
        assert_eq!(episode_match(&parsed, target_ep, absolute_offset), expected);
    }

    #[rstest::rstest]
    // Each band of `Resolution::from_str` mapped to the corresponding
    // bare-number string the Nyaa search pipeline expects. Pins both
    // return-substitution mutations at line 1679 (the function-level
    // replacement to `""` or `"xyzzy"`) and the Unknown→1080 default
    // (line 1685).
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
        // Pin line 1627's `!variants.is_empty()` guard. With empty
        // variants, the function MUST return the canonical query set
        // unchanged. Mutating `delete !` would call
        // `build_queries_from_aliases` with empty variants, which is
        // a no-op (returns empty) but the extend would still happen —
        // observationally identical, so this test pins the result
        // shape only.
        let canonical = vec!["Show".to_string()];
        let variants: Vec<String> = vec![];
        let out = build_queries_mixed(&canonical, &variants, &SearchTarget::Episode(1), true);
        // collapsed=true with one alias and Episode(1) → one query.
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], "Show 01");
    }

    #[test]
    fn build_queries_mixed_includes_variant_queries_when_present() {
        // Variants run collapsed=true regardless of the call-site's
        // `collapsed` flag (so a 4-variant fan-out doesn't multiply
        // the canonical 4-form sweep by 4 again). Pin both the
        // canonical AND variant query presence so the function-level
        // return-substitution mutations (`vec![]`, `vec!["xyzzy"]`,
        // `vec![String::new()]`) at line 1626 all flip MISSED → CAUGHT.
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

    #[test]
    fn collect_aliases_with_variants_returns_non_empty_combined_canonical_variants() {
        // The mutation surface (12 substitutions of the 3-tuple
        // return) all collapse to either an empty Vec, a single-
        // entry-with-empty-string Vec, or a single-entry-with-"xyzzy"
        // Vec. Asserting the function returns NON-empty content with
        // recognizable substrings of the input AnimeDetail kills all
        // 12 substitutions.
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
        // Variants are derived from canonical sequel-numbering, so they
        // may be empty for a one-shot title (no S2 / Part variants
        // detected). Just assert the field exists with its own type.
        let _: Vec<String> = variants;

        // Sanity: at least one alias contains a substring of the
        // input title fields, so the substitution-to-"xyzzy" or
        // empty-string would fail this check.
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
            categories: &categories,
            indexers: &[],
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
            mk("[smol] Something Else Entirely", "cafebabe"),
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

    /// #303: under a split part's single reading a release labels one
    /// wanted episode, never two (`- 07` used to read `E06-E07`).
    #[test]
    fn a_split_part_labels_each_release_with_one_episode() {
        use crate::services::numbering::{NumberingSetting, OffsetSource};
        let wanted: HashSet<i32> = [5, 6, 7].into_iter().collect();
        let anchors = SeriesAnchors::new(&["Steel Ball Run"]);
        let sbr = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic);
        let releases = || {
            vec![
                hit("[Erai-raws] Steel Ball Run - 06 (1080p)", 50, false),
                hit("[Erai-raws] Steel Ball Run - 07 (1080p)", 50, false),
                hit("[Erai-raws] Steel Ball Run - 08 (1080p)", 50, false),
                hit("[Erai-raws] Steel Ball Run - 01 (1080p)", 50, false),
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
                ("[Erai-raws] Steel Ball Run - 06 (1080p)", vec![5]),
                ("[Erai-raws] Steel Ball Run - 07 (1080p)", vec![6]),
                ("[Erai-raws] Steel Ball Run - 08 (1080p)", vec![7]),
            ]
        );
        // A bare offset still reads both ways (#30).
        let either = select_episode_set_hits(releases(), &wanted, 1, &anchors);
        assert_eq!(either[1].episodes, vec![6, 7]);
    }

    /// Titles that name the show and nothing of what they hold, from the
    /// list for Death Note's episode 1: whole-season packs of up to
    /// 59 GB that were listed as singles above the episode's own
    /// release.
    #[test]
    fn a_release_naming_no_episode_is_a_batch_in_an_episodes_list() {
        let mut found = vec![
            hit(
                "[Arid] Death Note [Dual-Audio][BDRip 1280x720 x264 FLAC]",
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
        // The loose release parser read `Chihayafuru 2 - 05v2` as the
        // range 2-5 and offered episodes 2-4 a file that holds only 5.
        let wanted: HashSet<i32> = [2, 3, 4, 5].into_iter().collect();
        let hits = select_episode_set_hits(
            vec![
                hit("[HorribleSubs] Chihayafuru 2 - 05v2 [720p].mkv", 1, false),
                hit("[HorribleSubs] Chihayafuru 2 - 5 [720p].mkv", 1, false),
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
        // EternalAnimes' `_24_` is episode 24 of Dark Gathering (#296);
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
        // #292: AniList splits some MAL entries; which part a MAL-only
        // detail is cannot be told, so neither row's overrides apply.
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
        aliases: Vec<String>,
        gate: GatePrecompute,
        format: String,
        seadex: HashSet<String>,
    }

    impl Search {
        fn of(entry: &AnimeDetail, target: &SearchTarget, library: &[AnimeDetail]) -> Self {
            let franchise = Arc::new(identify::Franchise::from_detail(entry, &[]));
            // `whole_entry_for`'s condition, with no database behind it.
            let whole_entry = (matches!(target, SearchTarget::Single)
                && media::EntryShape::of(&entry.format, entry.episodes).is_single())
            .then(|| {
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
                aliases,
                format: entry.format.clone(),
                seadex: HashSet::new(),
            }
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
                indexer_categories: &[],
                gate: &self.gate,
                preferred_groups: &[],
                preferred_resolution: "",
                target,
                allow_batch: true,
                expected_season: 1,
                categories: &[],
                batch_episode_match: false,
                seadex_hashes: &self.seadex,
                restrict_user: "",
                prefer_revisions: true,
                prefer_subs: true,
                episode_count: 1,
                reject_specials: automatic && media::is_tv_format(&self.format),
                numbering: Numbering::relative(),
                indexers: &[],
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
                expected_season: 1,
                indexers: &[],
                categories: &[],
                seadex_hashes: &self.seadex,
                restrict_user: "",
                prefer_revisions: true,
                prefer_subs: true,
                numbering: Numbering::relative(),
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
            "1 release(s) named no episode and could be a series of the same name, for example \"BD Watashi ni Tenshi ga Maiorita! + OVA\" (a series with its specials). Interactive search still lists them."
        );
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
        let title = "[Commie] Little Witch Academia - The Enchanted Parade [BD 1080p AAC]";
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
}
