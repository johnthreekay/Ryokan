//! Source classification: the evidence aggregator and the two orchestrators.
//! The layers live in sibling modules (`source_filename`, `source_groups`,
//! `source_description`, `source_temporal`, `source_ffprobe`, `source_dir`).
//!
//! - Pre-download ([`classify_release`]): layers 1 to 4 against a release
//!   title. L2 fetches the Nyaa description only for what L1 and L3 left
//!   ambiguous (cached by info hash, one request a second process-wide).
//! - Post-download ([`classify_post_download`]): ffprobe (L5) and the series
//!   directory's BD markers (L6), plus L1, L3 and L4 again so the
//!   aggregator sees all evidence at once. ffprobe's resolution overrides
//!   the file name's.
//!
//! Both produce a [`ClassificationResult`] through the same aggregator.

use std::collections::HashMap;

use sqlx::SqlitePool;

use crate::services::source_description::classify_description;
use crate::services::source_dir::classify_dir;
use crate::services::source_ffprobe::{ProbeJson, classify_ffprobe_with};
use crate::services::source_filename::classify_filename;
use crate::services::source_groups::classify_group;
use crate::services::source_temporal::classify_temporal;

mod types;
pub use types::*;
pub mod upgrade_policy;
pub use upgrade_policy::{
    ExistingFile, FellShort, ProperPolicy, UpgradeCandidate, UpgradeKind, UpgradePolicy,
    UpgradeRejection, UpgradeSettings, judge_upgrade, upgrade_settings_fingerprint,
};

// ───────────────────────────────────────────────────────────────────────────
// Aggregator
// ───────────────────────────────────────────────────────────────────────────

/// A single evidence at or above this wins outright (rule 1).
const STRONG_THRESHOLD: f32 = 0.90;

/// Below this lead over the runner-up, a strong disagreeing signal flags
/// the result for review (rule 4).
const MIN_LEAD: f32 = 0.30;

/// A disagreeing signal at or above this counts as a conflict (rule 4).
const CONFLICT_THRESHOLD: f32 = 0.70;

/// Minimum total evidence mass to avoid falling back to Unknown.
const MIN_TOTAL: f32 = 0.50;

/// Cap on one origin's contribution to one source's sum (rule 2), so a
/// layer firing several agreeing sub-signals (a "BDRip" keyword plus FLAC)
/// can't alone swamp a contradicting ground-truth layer. 1.3 still lets
/// agreeing tokens in one title count for more than one token.
const ORIGIN_MAX: f32 = 1.3;

/// Tie-break order among strong signals of equal confidence (rule 1 only).
/// Filename is first: the title drives the decision and the other layers
/// supplement it (`source_filename`'s confidence budget). Rule 2's sum
/// weighs every origin equally on purpose.
fn origin_priority(origin: Origin) -> u8 {
    // Exhaustive on purpose: a new `Origin` must get a priority, not 0.
    match origin {
        Origin::Filename => 5,
        Origin::Ffprobe => 4,
        Origin::Dir => 4,
        Origin::Description => 3,
        Origin::Group => 2,
        Origin::Temporal => 1,
    }
}

/// Whether this evidence is the title naming its source in words (`BDRip`,
/// `WEB-DL`, `(WEB 1080p)`). A codec, a DVD height and a platform tag (`CR`
/// and `Disney` are title words too) are only signs of one.
pub(crate) fn states_source(e: &SourceEvidence) -> bool {
    e.origin == Origin::Filename
        && (e.detail.ends_with(" keyword") || e.detail.starts_with("keyword: "))
}

/// Fold evidence into a classification. A source the title names in words
/// first drops the guesses that disagree with it (see the body). Rules, in
/// order:
/// 1. When every strong signal (at least `STRONG_THRESHOLD`) agrees on one
///    source and rule 2's sum leads with that source, the highest-confidence
///    strong signal wins, ties by [`origin_priority`]. The sum cross-check
///    stops one strong signal (a user-seeded group at 0.95) from overruling
///    several sub-strong ones that agree with each other. Strong signals
///    that disagree fall through so rule 4 can flag the conflict.
/// 2. Sum confidences per source, each origin's share capped at
///    `ORIGIN_MAX`. The highest sum leads.
/// 3. A leader under `MIN_TOTAL` is `Unknown`, flagged for review.
/// 4. A lead under `MIN_LEAD` with a disagreeing signal at
///    `CONFLICT_THRESHOLD` or above flags for review, keeping the guess.
/// 5. Ground-truth veto: a strong ffprobe or dir signal disagreeing with
///    the leader flags for review whatever the lead. File names, groups and
///    descriptions are labels; ffprobe and dir measure the bytes.
/// 6. Otherwise the leader, not flagged.
///
/// `resolution` and `is_remux` are left at their defaults for the
/// `classify_*` callers to fill in.
pub fn aggregate(evidence: &[SourceEvidence]) -> ClassificationResult {
    if evidence.is_empty() {
        return ClassificationResult::unknown();
    }

    // What a title says in words beats every guess about it. The group table,
    // the air dates and the codec in the title are there to place a title
    // that names no source, and a group listed for one source ships others
    // too (NH's `(WEB 1080p x265 10-bit)`, EMBER's `[BDRip]`). A title that
    // names two sources keeps the guesses that side with either. Evidence
    // from the bytes or the description still counts against the title.
    let stated: Vec<Source> = evidence
        .iter()
        .filter(|e| states_source(e))
        .map(|e| e.source)
        .collect();
    let overruled_guess = |e: &SourceEvidence| {
        let guess = match e.origin {
            Origin::Group | Origin::Temporal => true,
            Origin::Filename => {
                e.detail.starts_with("web audio (") || e.detail.starts_with("lossless audio (")
            }
            Origin::Ffprobe | Origin::Dir | Origin::Description => false,
        };
        guess && !stated.is_empty() && !stated.contains(&e.source)
    };

    // BD encoders often use AAC for size, and take a dub from the streaming
    // release as it is (E-AC-3), so with a strong BD keyword in the file name
    // the codec-means-Web evidence is a codec choice, not a source signal:
    // it would tie a `[BD]` title and trip rule 4, or outvote it.
    let has_strong_bd_filename_keyword = evidence.iter().any(|e| {
        e.source == Source::BluRay
            && e.origin == Origin::Filename
            && e.confidence >= 0.90
            && (e.detail.contains("BD keyword")
                || e.detail.contains("Remux keyword")
                || e.detail.contains("BluRay keyword"))
    });
    let bd_codec_choice = |e: &SourceEvidence| {
        has_strong_bd_filename_keyword
            && e.source == Source::Web
            && (e.detail.starts_with("web audio (")
                || e.detail == "AAC audio without lossless track"
                || e.detail == "E-AC-3 / DD+ audio codec")
    };
    let evidence: Vec<SourceEvidence> = evidence
        .iter()
        .filter(|e| !overruled_guess(e) && !bd_codec_choice(e))
        .cloned()
        .collect();
    let evidence = evidence.as_slice();

    // Rule 2's sums come first so rule 1 can check against them.
    let mut per_origin: HashMap<(Source, Origin), f32> = HashMap::new();
    for e in evidence {
        *per_origin.entry((e.source, e.origin)).or_insert(0.0) += e.confidence;
    }
    let mut sums: HashMap<Source, f32> = HashMap::new();
    for ((source, _origin), sum) in per_origin {
        *sums.entry(source).or_insert(0.0) += sum.min(ORIGIN_MAX);
    }

    let mut ranked: Vec<(Source, f32)> = sums.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.0.rank().cmp(&a.0.rank()))
    });

    let (leader, evidence_mass) = ranked[0];
    let runner_sum = ranked.get(1).map(|(_, s)| *s).unwrap_or(0.0);
    let lead = evidence_mass - runner_sum;

    // Rule 1.
    let strong: Vec<&SourceEvidence> = evidence
        .iter()
        .filter(|e| e.confidence >= STRONG_THRESHOLD)
        .collect();
    if !strong.is_empty() {
        let first_source = strong[0].source;
        let all_agree = strong.iter().all(|e| e.source == first_source);
        if all_agree && leader == first_source {
            let winner = strong
                .iter()
                .max_by(|a, b| {
                    a.confidence
                        .partial_cmp(&b.confidence)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| origin_priority(a.origin).cmp(&origin_priority(b.origin)))
                })
                .expect("strong is non-empty");
            return ClassificationResult {
                source: winner.source,
                resolution: Resolution::Unknown,
                is_remux: false,
                web_kind: WebKind::Unknown,
                is_bdmv: false,
                confidence: winner.confidence,
                needs_review: false,
                evidence: evidence.to_vec(),
                decision_rule: DecisionRule::Rule1Strong,
            };
        }
        // Strong signals disagree, or the sum leads elsewhere: fall through.
    }

    // Rule 3: total mass too weak, fall back to Unknown.
    if evidence_mass < MIN_TOTAL {
        return ClassificationResult {
            source: Source::Unknown,
            resolution: Resolution::Unknown,
            is_remux: false,
            web_kind: WebKind::Unknown,
            is_bdmv: false,
            confidence: evidence_mass,
            needs_review: true,
            evidence: evidence.to_vec(),
            decision_rule: DecisionRule::Rule3Weak,
        };
    }

    // Rule 4.
    let has_strong_conflict = evidence
        .iter()
        .any(|e| e.confidence >= CONFLICT_THRESHOLD && e.source != leader);
    let rule4_fires = has_strong_conflict && lead < MIN_LEAD;

    // Rule 5.
    let rule5_fires = evidence.iter().any(|e| {
        e.confidence >= STRONG_THRESHOLD
            && e.source != leader
            && matches!(e.origin, Origin::Ffprobe | Origin::Dir)
    });

    // Rule 5 is the more specific failure, so its tag wins when both fire.
    // The tag is for the audit trail; both set `needs_review`.
    let (decision_rule, needs_review) = if rule5_fires {
        (DecisionRule::Rule5GroundTruthVeto, true)
    } else if rule4_fires {
        (DecisionRule::Rule4Conflict, true)
    } else {
        (DecisionRule::Rule2Sum, false)
    };

    ClassificationResult {
        source: leader,
        resolution: Resolution::Unknown,
        is_remux: false,
        web_kind: WebKind::Unknown,
        is_bdmv: false,
        // The leader's share of leader plus runner-up (capped sums), not a probability.
        confidence: evidence_mass / (evidence_mass + runner_sum).max(evidence_mass),
        needs_review,
        evidence: evidence.to_vec(),
        decision_rule,
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Orchestrator
// ───────────────────────────────────────────────────────────────────────────

/// Nyaa listing data for Layers 2 and 4. `None` (an on-disk file name, a
/// synthesized cutoff) skips Layer 2.
#[derive(Debug, Clone, Copy)]
pub struct NyaaContext<'a> {
    /// Content-addressed cache key for description bodies.
    pub info_hash: &'a str,
    /// The view page (`https://nyaa.si/view/{id}`), fetched only on a cache
    /// miss when the cheap layers were unsure.
    pub view_url: &'a str,
    /// Batch or season pack, for Layer 4.
    pub is_batch: bool,
}

/// Series metadata for Layer 4. `None` skips it.
#[derive(Debug, Clone, Copy)]
pub struct SeriesContext<'a> {
    /// AniList status (`"RELEASING"`, `"FINISHED"`, ...), matched
    /// case-insensitively.
    pub status: &'a str,
    /// Start year, the fallback when `end_year` is unknown.
    pub season_year: Option<i32>,
    /// End year, when known. Layer 4's "finished a year or more ago" rules
    /// prefer it, so a long-running show that ended last year doesn't read as
    /// off the air for a decade.
    pub end_year: Option<i32>,
}

/// Classify a release title before download: Layer 1 (title tokens),
/// Layer 3 (group table), Layer 4 when `series` is given, and Layer 2
/// (the Nyaa description) when `nyaa` is given and the cheap layers are
/// unsure or uncorroborated.
///
/// `resolution_hint` (a Nyaa listing's resolution column) is used only when
/// the title names no resolution, and never in source aggregation.
///
/// Layer 4 is capped at 0.75, so it breaks ties but never overrides.
pub async fn classify_release(
    db: &SqlitePool,
    title: &str,
    resolution_hint: Option<&str>,
    nyaa: Option<NyaaContext<'_>>,
    series: Option<SeriesContext<'_>>,
) -> ClassificationResult {
    let filename = classify_filename(title);

    let mut evidence = filename.evidence.clone();
    let mut group_web_kind = WebKind::Unknown;
    if let Some(group) = filename.release_group.as_deref()
        && let Some(group_cls) = classify_group(db, group).await
    {
        evidence.push(group_cls.evidence);
        group_web_kind = group_cls.web_kind;
    }

    // Layer 4 has no I/O, so it runs up front when series context is given.
    if let Some(series_ctx) = series {
        let is_batch = nyaa.map(|n| n.is_batch).unwrap_or(false);
        let today_year = current_year();
        if let Some(temporal_ev) = classify_temporal(
            series_ctx.status,
            series_ctx.season_year,
            series_ctx.end_year,
            is_batch,
            today_year,
        ) {
            evidence.push(temporal_ev);
        }
    }

    let mut result = aggregate(&evidence);

    // Layer 2 runs when the cheap pass is unsure, or when only filename
    // evidence backs the winner while other layers point elsewhere: that is
    // what a mislabeled title looks like. Confident, corroborated results never
    // touch the network.
    if let Some(ctx) = nyaa {
        let only_filename_backs_winner = !evidence.is_empty()
            && evidence
                .iter()
                .filter(|e| e.source == result.source)
                .all(|e| e.origin == Origin::Filename)
            && evidence.iter().any(|e| e.origin != Origin::Filename);
        if result.source == Source::Unknown || result.needs_review || only_filename_backs_winner {
            let extra = classify_description(db, ctx.info_hash, ctx.view_url).await;
            if !extra.is_empty() {
                evidence.extend(extra);
                result = aggregate(&evidence);
            }
        }
    }

    // Resolution is observed, not aggregated: the title's, else the hint.
    result.resolution = if filename.resolution != Resolution::Unknown {
        filename.resolution
    } else if let Some(hint) = resolution_hint {
        Resolution::from_str(hint)
    } else {
        Resolution::Unknown
    };
    result.is_remux = filename.is_remux;
    result.is_bdmv = filename.is_bdmv;
    // A web kind only on a Web verdict: the file name's explicit `WEB-DL` /
    // `WEBRip`, else the group table's hint (SubsPlease is WEB-DL), so
    // token-less releases don't fall to the generic "WEB" tier.
    if result.source == Source::Web {
        result.web_kind = if filename.web_kind != WebKind::Unknown {
            filename.web_kind
        } else {
            group_web_kind
        };
    }

    log_classification("classify_release", title, &result);
    log_classification_to_db(db, "classify_release", title, &result).await;

    result
}

/// `read`, a release about to be judged against a file on disk, with its
/// page asked when it is a BluRay by guess alone: that replaces no WEB file
/// ([`judge_upgrade`]), and the page may state what the title leaves out.
///
/// Not part of [`classify_release`], which reads whole lists. Batches that
/// name no source are common, and pages are read one a second.
pub async fn ask_page_of_guessed_bluray(
    db: &SqlitePool,
    read: ClassificationResult,
    info_hash: &str,
    view_url: &str,
) -> ClassificationResult {
    if read.source != Source::BluRay || !read.source_is_a_guess() {
        return read;
    }
    let said = classify_description(db, info_hash, view_url).await;
    as_its_page_states(read, said)
}

/// `read`, a finished download, with what its page said if a search read it.
/// No request. The import would otherwise refuse, or record as WEB, what the
/// search took for the BluRay its page states. Any guess is asked about
/// here: with the files at hand, AAC audio has often made it WEB. So is a
/// source only the library folder speaks for, whose `Specials` say nothing of
/// this download.
pub async fn with_cached_page(
    db: &SqlitePool,
    read: ClassificationResult,
    info_hash: &str,
) -> ClassificationResult {
    let stated =
        |e: &SourceEvidence| e.source == read.source && !e.is_guess() && e.origin != Origin::Dir;
    if !read.source_is_a_guess() && read.evidence.iter().any(stated) {
        return read;
    }
    let said = crate::services::source_description::cached_signals(db, info_hash).await;
    as_its_page_states(read, said)
}

/// `read`, whose source is a guess, as the BluRay its page states it is.
/// Guesses have no say against the page, evidence that is more than one
/// does. Unchanged when the page states no BluRay, or another source as well.
fn as_its_page_states(
    read: ClassificationResult,
    mut said: Vec<SourceEvidence>,
) -> ClassificationResult {
    said.retain(|e| !e.is_guess());
    if !said.iter().any(|e| e.source == Source::BluRay) {
        return read;
    }
    let known: Vec<SourceEvidence> = read
        .evidence
        .iter()
        .filter(|e| !e.is_guess())
        .chain(&said)
        .cloned()
        .collect();
    let verdict = aggregate(&known);
    if verdict.source != Source::BluRay || verdict.needs_review {
        return read;
    }
    let mut evidence = read.evidence;
    evidence.extend(said);
    ClassificationResult {
        resolution: read.resolution,
        is_remux: read.is_remux,
        is_bdmv: read.is_bdmv,
        evidence,
        ..verdict
    }
}

/// Classify a file after import, once it sits at its library path. Layers
/// 1, 3 and 4 re-run with Layers 5 (ffprobe) and 6 (directory walk).
/// Layer 2 is skipped: no view URL after import ([`with_cached_page`] adds
/// a page already read).
///
/// - `series_root`: the series folder, for L6's `BDMV/` and similar
///   markers. `None` skips the walk (a file outside a managed folder).
/// - `original_title`: the grab's title when known, else the file name.
/// - `is_batch`: the grab's flag (`grabbed_torrents::get_is_batch_by_name`),
///   `false` for a file Ryokan never grabbed.
///
/// ffprobe's measured resolution wins over the file name's.
pub async fn classify_post_download(
    db: &SqlitePool,
    file_path: &std::path::Path,
    series_root: Option<&std::path::Path>,
    original_title: &str,
    series: Option<SeriesContext<'_>>,
    is_batch: bool,
) -> ClassificationResult {
    classify_post_download_with_probe(
        db,
        file_path,
        series_root,
        original_title,
        series,
        is_batch,
        None,
    )
    .await
}

/// [`classify_post_download`] with Layer 5's ffprobe output already in
/// hand: a probe of the download's source, the same bytes as
/// `file_path` (see `source_ffprobe::classify_ffprobe_with`). `None`
/// probes `file_path` as usual.
pub async fn classify_post_download_with_probe(
    db: &SqlitePool,
    file_path: &std::path::Path,
    series_root: Option<&std::path::Path>,
    original_title: &str,
    series: Option<SeriesContext<'_>>,
    is_batch: bool,
    probed: Option<ProbeJson>,
) -> ClassificationResult {
    let filename = classify_filename(original_title);
    let mut evidence = filename.evidence.clone();

    let mut group_web_kind = WebKind::Unknown;
    if let Some(group) = filename.release_group.as_deref()
        && let Some(group_cls) = classify_group(db, group).await
    {
        evidence.push(group_cls.evidence);
        group_web_kind = group_cls.web_kind;
    }

    // L4, fed the grab's `is_batch` so "finished long ago + batch → BluRay"
    // still fires on library-sweep reclassifies.
    if let Some(series_ctx) = series
        && let Some(temporal_ev) = classify_temporal(
            series_ctx.status,
            series_ctx.season_year,
            series_ctx.end_year,
            is_batch,
            current_year(),
        )
    {
        evidence.push(temporal_ev);
    }

    // L5 returns empty evidence on any failure (missing binary, unreadable
    // file), so extending is always safe.
    let ffprobe = classify_ffprobe_with(db, file_path, probed).await;
    evidence.extend(ffprobe.evidence);

    // L6, only with a series root.
    if let Some(root) = series_root {
        evidence.extend(classify_dir(root));
    }

    let mut result = aggregate(&evidence);

    // Resolution: ffprobe's measurement, else the file name's.
    result.resolution = if let Some(observed) = ffprobe.resolution {
        observed
    } else if filename.resolution != Resolution::Unknown {
        filename.resolution
    } else {
        Resolution::Unknown
    };
    result.is_remux = filename.is_remux;
    result.is_bdmv = filename.is_bdmv;
    // Web kind as in `classify_release`.
    if result.source == Source::Web {
        result.web_kind = if filename.web_kind != WebKind::Unknown {
            filename.web_kind
        } else {
            group_web_kind
        };
    }

    log_classification("classify_post_download", original_title, &result);
    log_classification_to_db(db, "classify_post_download", original_title, &result).await;

    result
}

/// Log a classification at DEBUG with the evidence trail on one line, and
/// at INFO as well when it needs review, so those show at the default level.
///
/// ```text
/// [source] classify_release: "Foo" → BluRay/1080p (conf=0.92) [layer1:BluRay:0.95 "BD tag"] [group:BluRay:0.90 "SubsPlease"]
/// ```
fn log_classification(phase: &str, title: &str, result: &ClassificationResult) {
    let trail = evidence_trail(result);
    tracing::debug!(
        target: "ryokan::source",
        "[source] {}: {:?} → {} (conf={:.2}) [rule={}] {}",
        phase,
        title,
        result.label(),
        result.confidence,
        result.decision_rule.as_str(),
        trail,
    );
    if result.needs_review {
        tracing::info!(
            target: "ryokan::source",
            "[source] {}: {:?} needs review → {} (conf={:.2}) [rule={}] {}",
            phase,
            title,
            result.label(),
            result.confidence,
            result.decision_rule.as_str(),
            trail,
        );
    }
}

/// Write a classification that needs review to the `logs` table
/// (`Quality`, info), with the evidence one entry per line in the detail.
async fn log_classification_to_db(
    db: &SqlitePool,
    phase: &str,
    title: &str,
    result: &ClassificationResult,
) {
    // Only review cases: a search classifies 50 to 200 candidates, and an
    // INSERT for each would cost more than the tracing line already gives.
    if !result.needs_review {
        return;
    }
    let detail = format!(
        "phase={}\nrule={}\nlabel={}\nconfidence={:.2}\nresolution={}\nis_remux={}\nis_bdmv={}\nweb_kind={}\nevidence:\n{}",
        phase,
        result.decision_rule.as_str(),
        result.label(),
        result.confidence,
        result.resolution.as_str(),
        result.is_remux,
        result.is_bdmv,
        result.web_kind.as_str(),
        result
            .evidence
            .iter()
            .map(|e| format!(
                "  - {}: {} (conf={:.2}) — {}",
                e.origin,
                e.source.as_str(),
                e.confidence,
                e.detail
            ))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    let summary = format!("Classified \"{}\" → {}", title, result.label());
    crate::services::logger::info(
        db,
        crate::models::log::LogCategory::Quality,
        &format!("Needs review: {}", summary),
        &detail,
    )
    .await;
}

/// One-line evidence trail, shared by both loggers.
fn evidence_trail(result: &ClassificationResult) -> String {
    result
        .evidence
        .iter()
        .map(|e| {
            format!(
                "[{}:{}:{:.2} {:?}]",
                e.origin,
                e.source.as_str(),
                e.confidence,
                e.detail
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Passed into Layer 4, which stays a pure function.
fn current_year() -> i32 {
    crate::services::datetime::today().year()
}

// ───────────────────────────────────────────────────────────────────────────
// Sync classification helpers
// ───────────────────────────────────────────────────────────────────────────

/// Classify from the title alone (no group lookup), synchronously, for
/// callers ranking many on-disk episodes without a DB query each. Weaker
/// than [`classify_release`] but the same shape.
pub fn classify_release_sync(title: &str, resolution_hint: Option<&str>) -> ClassificationResult {
    use crate::services::source_filename::classify_filename;
    let filename = classify_filename(title);
    let mut result = aggregate(&filename.evidence);
    result.resolution = if filename.resolution != Resolution::Unknown {
        filename.resolution
    } else if let Some(hint) = resolution_hint {
        Resolution::from_str(hint)
    } else {
        Resolution::Unknown
    };
    result.is_remux = filename.is_remux;
    result.is_bdmv = filename.is_bdmv;
    if result.source == Source::Web {
        result.web_kind = filename.web_kind;
    }
    result
}

/// A `ClassificationResult` from stored columns (`episode_quality_tags`),
/// for comparing an on-disk episode against a release. `evidence` is the
/// row's `classification_evidence` JSON; one that does not read is no
/// evidence. The decision rule is not stored.
#[allow(clippy::too_many_arguments)]
pub fn classification_from_stored_full(
    source: &str,
    resolution: &str,
    is_remux: bool,
    is_bdmv: bool,
    web_kind: WebKind,
    confidence: f32,
    needs_review: bool,
    evidence: &str,
) -> ClassificationResult {
    ClassificationResult {
        source: Source::from_str(source),
        resolution: Resolution::from_str(resolution),
        is_remux,
        web_kind,
        is_bdmv,
        confidence,
        needs_review,
        evidence: serde_json::from_str(evidence).unwrap_or_default(),
        decision_rule: DecisionRule::Empty,
    }
}

/// A synthetic result for the quality cutoff, so it compares by the same
/// rank. `is_remux` / `is_bdmv` give a BluRay cutoff its tier ("BD Remux",
/// "BD-Raw").
pub fn cutoff_classification(
    cutoff_source: Source,
    cutoff_resolution: Resolution,
    is_remux: bool,
    is_bdmv: bool,
) -> ClassificationResult {
    ClassificationResult {
        source: cutoff_source,
        resolution: cutoff_resolution,
        is_remux,
        web_kind: WebKind::Unknown,
        is_bdmv,
        confidence: 1.0,
        needs_review: false,
        evidence: Vec::new(),
        decision_rule: DecisionRule::Empty,
    }
}

/// Parse `config.cutoff_source` into `(Source, is_remux, is_bdmv)`,
/// including the BluRay tiers `bluray_remux` and `bluray_bdmv`.
pub fn parse_cutoff_source(s: &str) -> (Source, bool, bool) {
    match s {
        "bluray_remux" => (Source::BluRay, true, false),
        "bluray_bdmv" => (Source::BluRay, false, true),
        other => (Source::from_str(other), false, false),
    }
}

/// True when `incoming` is a quality upgrade over `existing`:
/// 1. `incoming.rank()` is strictly greater (resolution, source, BluRay
///    tier). Sidegrades are never upgrades, a WEB-DL over a WEBRip included.
/// 2. Never from a non-BDMV file to a BDMV release, though BDMV ranks above
///    Remux: about ten times the size and worse playback through the disc
///    structure on every frontend, and most users treat Remux as the
///    ceiling. A `bluray_bdmv` cutoff doesn't relax this (the cutoff only
///    decides whether an episode is eligible). A missing episode's first
///    grab and manual search don't come through here.
///
/// The quality half only: [`judge_upgrade`] adds the cutoff, revisions and
/// Custom Format score.
pub fn is_valid_upgrade(existing: &ClassificationResult, incoming: &ClassificationResult) -> bool {
    if incoming.rank() <= existing.rank() {
        return false;
    }
    if !existing.is_bdmv && incoming.is_bdmv {
        return false;
    }
    true
}

#[cfg(test)]
mod upgrade_policy_tests {
    use super::*;

    fn c(source: Source, res: Resolution, is_remux: bool, is_bdmv: bool) -> ClassificationResult {
        ClassificationResult {
            source,
            resolution: res,
            is_remux,
            web_kind: WebKind::Unknown,
            is_bdmv,
            confidence: 1.0,
            needs_review: false,
            evidence: Vec::new(),
            decision_rule: DecisionRule::Empty,
        }
    }

    #[test]
    fn upgrade_web_to_bluray_same_resolution_is_allowed() {
        let existing = c(Source::Web, Resolution::R1080p, false, false);
        let incoming = c(Source::BluRay, Resolution::R1080p, false, false);
        assert!(is_valid_upgrade(&existing, &incoming));
    }

    #[test]
    fn upgrade_plain_bluray_to_remux_is_allowed() {
        let existing = c(Source::BluRay, Resolution::R1080p, false, false);
        let incoming = c(Source::BluRay, Resolution::R1080p, true, false);
        assert!(is_valid_upgrade(&existing, &incoming));
    }

    #[test]
    fn upgrade_resolution_bump_is_allowed() {
        let existing = c(Source::BluRay, Resolution::R720p, false, false);
        let incoming = c(Source::Web, Resolution::R1080p, false, false);
        assert!(is_valid_upgrade(&existing, &incoming));
    }

    #[test]
    fn upgrade_remux_to_bdmv_is_blocked() {
        let existing = c(Source::BluRay, Resolution::R1080p, true, false);
        let incoming = c(Source::BluRay, Resolution::R1080p, false, true);
        assert!(!is_valid_upgrade(&existing, &incoming));
    }

    #[test]
    fn upgrade_plain_bluray_to_bdmv_is_blocked() {
        let existing = c(Source::BluRay, Resolution::R1080p, false, false);
        let incoming = c(Source::BluRay, Resolution::R1080p, false, true);
        assert!(!is_valid_upgrade(&existing, &incoming));
    }

    #[test]
    fn upgrade_bdmv_to_better_bdmv_is_allowed() {
        let existing = c(Source::BluRay, Resolution::R1080p, false, true);
        let incoming = c(Source::BluRay, Resolution::R2160p, false, true);
        assert!(is_valid_upgrade(&existing, &incoming));
    }

    #[test]
    fn sidegrade_is_blocked() {
        let existing = c(Source::BluRay, Resolution::R1080p, true, false);
        let incoming = c(Source::BluRay, Resolution::R1080p, true, false);
        assert!(!is_valid_upgrade(&existing, &incoming));
    }

    #[test]
    fn downgrade_is_blocked() {
        let existing = c(Source::BluRay, Resolution::R1080p, true, false);
        let incoming = c(Source::Web, Resolution::R1080p, false, false);
        assert!(!is_valid_upgrade(&existing, &incoming));
    }
}

// ───────────────────────────────────────────────────────────────────────────
// Finished-series filters
// ───────────────────────────────────────────────────────────────────────────

/// True when the title alone (Layer 1, no DB) aggregates to BluRay. For
/// inline collection filters that run before `classify_release`.
pub fn looks_like_bluray_filename(title: &str) -> bool {
    use crate::services::source_filename::classify_filename;
    let filename = classify_filename(title);
    let agg = aggregate(&filename.evidence);
    agg.source == Source::BluRay
}

/// The "BluRay only" filter for finished series. Unknown passes, so a
/// release that couldn't be classified still competes on score.
pub fn passes_bd_only_filter(c: &ClassificationResult) -> bool {
    matches!(c.source, Source::BluRay | Source::Unknown)
}

// ───────────────────────────────────────────────────────────────────────────
// Scoring
// ───────────────────────────────────────────────────────────────────────────

/// A score delta for a classification against the preferred and cutoff
/// source and resolution, added to `scoring::score_result_with_sub_pref`'s
/// baseline. Resolution weighs more, as it leads `ClassificationResult::rank`.
/// At or above preferred earns a bonus (more for an exact match), below it
/// a penalty growing with the gap, at or above cutoff a small bonus, and a
/// `needs_review` result a small penalty.
pub fn score_classification(
    c: &ClassificationResult,
    preferred_source: Source,
    preferred_resolution: Resolution,
    cutoff_source: Source,
    cutoff_resolution: Resolution,
) -> i32 {
    // Nothing known at all.
    if c.source == Source::Unknown && c.resolution == Resolution::Unknown {
        return -5;
    }

    let mut score: i32 = 0;

    // ── Resolution (dominates) ────────────────────────────────────────────
    if c.resolution != Resolution::Unknown {
        let det = c.resolution.rank() as i32;
        let pref = preferred_resolution.rank() as i32;
        if det >= pref {
            score += 25;
            if det == pref {
                score += 15;
            }
        } else {
            let gap = pref - det;
            score -= 10 + gap * 10;
        }
        if det >= cutoff_resolution.rank() as i32 {
            score += 10;
        }
    } else {
        score -= 10;
    }

    // ── Source ────────────────────────────────────────────────────────────
    if c.source != Source::Unknown {
        let det = c.source.rank() as i32;
        let pref = preferred_source.rank() as i32;
        if det >= pref {
            score += 15;
            if det == pref {
                score += 10;
            }
        } else {
            let gap = pref - det;
            score -= 5 + gap * 5;
        }
        if det >= cutoff_source.rank() as i32 {
            score += 5;
        }
    } else {
        score -= 5;
    }

    // A bonus only when BluRay is preferred, BDMV a little more than Remux.
    // Elsewhere they are just overkill, not penalized.
    if preferred_source.rank() >= Source::BluRay.rank() {
        if c.is_bdmv {
            score += 7;
        } else if c.is_remux {
            score += 5;
        }
    }

    // WEB-DL nudged ahead of WEBRip when an episode is still missing. Not a
    // quality step (`rank()`): it never replaces a file on disk.
    if c.source == Source::Web {
        match c.web_kind {
            WebKind::WebDl => score += 3,
            WebKind::WebRip => score -= 1,
            WebKind::Unknown => {}
        }
    }

    // Prefer confident results. Small, so it can't flip a clearly better one.
    if c.needs_review {
        score -= 3;
    }

    score
}

// ───────────────────────────────────────────────────────────────────────────
// Shared text helpers
// ───────────────────────────────────────────────────────────────────────────

/// Case-insensitive whole-word search, shared by Layer 1 and Layer 6.
/// Only letters break a word: `x264_2flac` matches `flac` and `NCOP01.mkv`
/// matches `NCOP`, while `SyncopationVol01` does not match `NCOP`.
pub(crate) fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if hb.len() < nb.len() {
        return false;
    }
    let mut i = 0;
    while i + nb.len() <= hb.len() {
        if hb[i..i + nb.len()].eq_ignore_ascii_case(nb) {
            let left_ok = i == 0 || !hb[i - 1].is_ascii_alphabetic();
            let right_ok = i + nb.len() == hb.len() || !hb[i + nb.len()].is_ascii_alphabetic();
            if left_ok && right_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

// ───────────────────────────────────────────────────────────────────────────
// Tests
// ───────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn ev(src: Source, conf: f32, origin: Origin) -> SourceEvidence {
        SourceEvidence::new(src, conf, origin, "")
    }

    #[test]
    fn rank_ordering_matches_expectations() {
        // Source ordering.
        assert!(Source::BluRay.rank() > Source::Web.rank());
        assert!(Source::Web.rank() > Source::Dvd.rank());
        assert!(Source::Dvd.rank() > Source::Hdtv.rank());
        assert!(Source::Hdtv.rank() > Source::Tv.rank());

        // Resolution ordering.
        assert!(Resolution::R2160p.rank() > Resolution::R1080p.rank());
        assert!(Resolution::R1080p.rank() > Resolution::R720p.rank());
    }

    #[test]
    fn resolution_from_int_maps_sonarr_values() {
        assert_eq!(Resolution::from_int(480), Resolution::R480p);
        assert_eq!(Resolution::from_int(576), Resolution::R576p);
        assert_eq!(Resolution::from_int(720), Resolution::R720p);
        assert_eq!(Resolution::from_int(1080), Resolution::R1080p);
        assert_eq!(Resolution::from_int(2160), Resolution::R2160p);
        // Sonarr's 360 and 540 fold to Unknown: anime rarely ships at either.
        assert_eq!(Resolution::from_int(360), Resolution::Unknown);
        assert_eq!(Resolution::from_int(540), Resolution::Unknown);
        // Nonsense input, including Sonarr's sentinel 0, also folds to Unknown.
        assert_eq!(Resolution::from_int(0), Resolution::Unknown);
        assert_eq!(Resolution::from_int(-1), Resolution::Unknown);
        assert_eq!(Resolution::from_int(9999), Resolution::Unknown);
    }

    #[test]
    fn classification_rank_prefers_resolution_over_source() {
        // Web-1080p should outrank BluRay-720p (resolution dominates).
        let web_1080 = ClassificationResult {
            source: Source::Web,
            resolution: Resolution::R1080p,
            is_remux: false,
            web_kind: WebKind::Unknown,
            is_bdmv: false,
            confidence: 1.0,
            needs_review: false,
            evidence: vec![],
            decision_rule: DecisionRule::Empty,
        };
        let bd_720 = ClassificationResult {
            source: Source::BluRay,
            resolution: Resolution::R720p,
            is_remux: false,
            web_kind: WebKind::Unknown,
            is_bdmv: false,
            confidence: 1.0,
            needs_review: false,
            evidence: vec![],
            decision_rule: DecisionRule::Empty,
        };
        assert!(web_1080.rank() > bd_720.rank());
    }

    #[test]
    fn bluray_tier_orders_plain_lt_remux_lt_bdmv() {
        let plain = ClassificationResult {
            source: Source::BluRay,
            resolution: Resolution::R1080p,
            is_remux: false,
            is_bdmv: false,
            web_kind: WebKind::Unknown,
            confidence: 1.0,
            needs_review: false,
            evidence: vec![],
            decision_rule: DecisionRule::Empty,
        };
        let remux = ClassificationResult {
            is_remux: true,
            ..plain.clone()
        };
        let bdmv = ClassificationResult {
            is_bdmv: true,
            ..plain.clone()
        };
        // Same source/resolution, the bluray_tier slot in rank() breaks the tie.
        assert!(remux.rank() > plain.rank(), "remux > plain encode");
        assert!(bdmv.rank() > remux.rank(), "BDMV > remux");
        // BDMV wins even when both flags are set.
        let both = ClassificationResult {
            is_remux: true,
            is_bdmv: true,
            ..plain.clone()
        };
        assert_eq!(both.bluray_tier(), 2);
        assert_eq!(both.label(), "BD-1080p RAW");
    }

    #[test]
    fn aggregate_empty_evidence_is_unknown() {
        let result = aggregate(&[]);
        assert_eq!(result.source, Source::Unknown);
        assert!(result.needs_review);
    }

    #[test]
    fn aggregate_rule_1_strong_signal_wins_immediately() {
        // Single strong signal ≥ 0.90 short-circuits the rest.
        let evidence = vec![
            ev(Source::Web, 0.95, Origin::Filename),
            ev(Source::BluRay, 0.40, Origin::Group),
            ev(Source::BluRay, 0.30, Origin::Temporal),
        ];
        let result = aggregate(&evidence);
        assert_eq!(result.source, Source::Web);
        assert!(!result.needs_review);
        assert!((result.confidence - 0.95).abs() < 1e-4);
    }

    #[test]
    fn aggregate_rule_2_highest_sum_wins_with_clear_lead() {
        // No single strong signal, but two weak Web signals outweigh one
        // moderate BluRay signal by more than MIN_LEAD.
        let evidence = vec![
            ev(Source::Web, 0.60, Origin::Filename),
            ev(Source::Web, 0.55, Origin::Group),
            ev(Source::BluRay, 0.50, Origin::Temporal),
        ];
        let result = aggregate(&evidence);
        assert_eq!(result.source, Source::Web);
        assert!(!result.needs_review);
    }

    #[test]
    fn aggregate_rule_3_conflict_flags_for_review() {
        // A runner-up at CONFLICT_THRESHOLD or above with a lead under MIN_LEAD:
        // a winner, flagged for review.
        let evidence = vec![
            ev(Source::Web, 0.75, Origin::Filename),
            ev(Source::BluRay, 0.70, Origin::Ffprobe),
        ];
        let result = aggregate(&evidence);
        assert_eq!(result.source, Source::Web); // Higher sum wins.
        assert!(result.needs_review, "conflict should trigger review");
    }

    #[test]
    fn aggregate_rule_4_all_weak_falls_to_unknown() {
        // Every signal below MIN_TOTAL (0.50): total mass too weak.
        let evidence = vec![
            ev(Source::Web, 0.20, Origin::Temporal),
            ev(Source::BluRay, 0.15, Origin::Temporal),
        ];
        let result = aggregate(&evidence);
        assert_eq!(result.source, Source::Unknown);
        assert!(result.needs_review);
    }

    #[test]
    fn aggregate_clean_win_despite_weak_conflict() {
        // Strong leader, weak opposing signal: no review needed.
        let evidence = vec![
            ev(Source::Web, 0.95, Origin::Filename),
            ev(Source::BluRay, 0.30, Origin::Temporal),
        ];
        let result = aggregate(&evidence);
        assert_eq!(result.source, Source::Web);
        assert!(!result.needs_review);
    }

    #[test]
    fn aggregate_rule_1_filename_wins_tie_against_ffprobe() {
        // Two strong BluRay signals tied at 0.95: filename wins the tie-break.
        let evidence = vec![
            ev(Source::BluRay, 0.95, Origin::Ffprobe),
            ev(Source::BluRay, 0.95, Origin::Filename),
        ];
        let result = aggregate(&evidence);
        assert_eq!(result.source, Source::BluRay);
        // The winner's own confidence, not a per-source sum.
        assert!((result.confidence - 0.95).abs() < 1e-4);
        assert!(!result.needs_review);
    }

    #[test]
    fn aggregate_origin_cap_prevents_filename_stacking_from_swamping_ffprobe() {
        // A mislabeled release: filename stacks a keyword and an audio codec for
        // BluRay (1.80 uncapped), ffprobe finds strong Web. Capped at 1.30, BluRay
        // still wins, and the veto flags it.
        let evidence = vec![
            ev(Source::BluRay, 0.95, Origin::Filename), // strong keyword
            ev(Source::BluRay, 0.85, Origin::Filename), // stacked audio codec
            ev(Source::Web, 0.90, Origin::Ffprobe),     // strong ground truth
        ];
        let result = aggregate(&evidence);
        assert_eq!(result.source, Source::BluRay);
        assert!(
            result.needs_review,
            "strong ffprobe disagreement must flag review even when capped filename sum wins"
        );
    }

    #[test]
    fn aggregate_ground_truth_veto_fires_on_dir_disagreement() {
        // Filename says Web strongly, the directory walk found `BDMV/`. Web wins
        // the sum cleanly (1.65 to 0.95), but the dir signal vetoes.
        let evidence = vec![
            ev(Source::Web, 0.95, Origin::Filename),
            ev(Source::Web, 0.70, Origin::Group),
            ev(Source::BluRay, 0.95, Origin::Dir),
        ];
        let result = aggregate(&evidence);
        assert_eq!(result.source, Source::Web);
        assert!(
            result.needs_review,
            "strong dir disagreement must flag review"
        );
    }

    #[test]
    fn aggregate_ground_truth_veto_does_not_fire_on_weak_disagreement() {
        // A sub-threshold measurement does not veto.
        let evidence = vec![
            ev(Source::BluRay, 0.85, Origin::Filename),
            ev(Source::BluRay, 0.70, Origin::Group),
            ev(Source::Web, 0.80, Origin::Ffprobe), // below STRONG_THRESHOLD
        ];
        let result = aggregate(&evidence);
        assert_eq!(result.source, Source::BluRay);
        assert!(
            !result.needs_review,
            "sub-threshold ground-truth should not fire the veto"
        );
    }

    #[test]
    fn aggregate_origin_cap_does_not_restrict_cross_origin_corroboration() {
        // The cap is per origin: two origins at 0.85 for one source stack.
        let evidence = vec![
            ev(Source::BluRay, 0.85, Origin::Filename),
            ev(Source::BluRay, 0.85, Origin::Ffprobe),
            ev(Source::Web, 0.40, Origin::Temporal),
        ];
        let result = aggregate(&evidence);
        assert_eq!(result.source, Source::BluRay);
        assert!(!result.needs_review);
    }

    #[test]
    fn aggregate_decision_rule_tagged_per_branch() {
        // Empty evidence → Empty.
        assert_eq!(aggregate(&[]).decision_rule, DecisionRule::Empty);

        // Single strong signal → Rule1Strong.
        let rule1 = aggregate(&[ev(Source::Web, 0.95, Origin::Filename)]);
        assert_eq!(rule1.decision_rule, DecisionRule::Rule1Strong);

        // Clean sum win with no strong signals → Rule2Sum.
        let rule2 = aggregate(&[
            ev(Source::Web, 0.60, Origin::Filename),
            ev(Source::Web, 0.55, Origin::Group),
            ev(Source::BluRay, 0.50, Origin::Temporal),
        ]);
        assert_eq!(rule2.decision_rule, DecisionRule::Rule2Sum);

        // Total mass below MIN_TOTAL → Rule3Weak.
        let rule3 = aggregate(&[
            ev(Source::Web, 0.20, Origin::Temporal),
            ev(Source::BluRay, 0.15, Origin::Temporal),
        ]);
        assert_eq!(rule3.decision_rule, DecisionRule::Rule3Weak);

        // Close strong conflict, no ground-truth layer → Rule4Conflict.
        let rule4 = aggregate(&[
            ev(Source::Web, 0.75, Origin::Filename),
            ev(Source::BluRay, 0.70, Origin::Group),
        ]);
        assert_eq!(rule4.decision_rule, DecisionRule::Rule4Conflict);

        // Ground-truth veto beats rule 4 when both would fire.
        let rule5 = aggregate(&[
            ev(Source::BluRay, 0.95, Origin::Filename),
            ev(Source::BluRay, 0.85, Origin::Filename),
            ev(Source::Web, 0.90, Origin::Ffprobe),
        ]);
        assert_eq!(rule5.decision_rule, DecisionRule::Rule5GroundTruthVeto);
    }

    #[test]
    fn aggregate_rule_1_yields_to_rule_2_when_sums_overrule_strong_signal() {
        // A user-seeded group mapping fires strong BluRay (0.95) while ffprobe and
        // temporal give sub-strong Web (1.60 summed). Rule 2 leads with Web, so
        // rule 1 must not short-circuit on the lone strong signal.
        let evidence = vec![
            ev(Source::BluRay, 0.95, Origin::Group),
            ev(Source::Web, 0.85, Origin::Ffprobe),
            ev(Source::Web, 0.75, Origin::Temporal),
        ];
        let result = aggregate(&evidence);
        assert_eq!(result.source, Source::Web);
        // Web leads by 0.65; ffprobe's 0.85 is under the veto threshold.
        assert!(
            !result.needs_review,
            "clean rule-2 win with sub-threshold ground truth should not flag review: {:#?}",
            result.evidence,
        );
        assert_eq!(result.decision_rule, DecisionRule::Rule2Sum);
    }

    #[test]
    fn aggregate_rule_1_disagreement_falls_through_and_flags_review() {
        // Strong signals disagree (WEB-DL in the title, `BDMV/` on disk): rule 1
        // must fall through so the conflict is flagged, not settled by rank.
        let evidence = vec![
            ev(Source::Web, 0.95, Origin::Filename),
            ev(Source::BluRay, 0.95, Origin::Dir),
        ];
        let result = aggregate(&evidence);
        assert!(
            result.needs_review,
            "disagreeing strong signals must flag needs_review"
        );
    }

    // Each threshold pinned on both sides, so a flipped `>=` or `<` fails.

    #[test]
    fn boundary_strong_threshold_exactly_090_fires_rule_1() {
        // 0.90 is the strong threshold; the filter uses `>= 0.90`, so an
        // evidence record at exactly 0.90 must take the rule-1 path.
        let result = aggregate(&[ev(Source::Web, 0.90, Origin::Filename)]);
        assert_eq!(result.decision_rule, DecisionRule::Rule1Strong);
        assert_eq!(result.source, Source::Web);
        assert!(!result.needs_review);
    }

    #[test]
    fn boundary_strong_threshold_just_below_falls_through_to_rule_2() {
        // 0.89 is not strong: it still wins, through rule 2.
        let result = aggregate(&[ev(Source::Web, 0.89, Origin::Filename)]);
        assert_eq!(result.decision_rule, DecisionRule::Rule2Sum);
        assert_eq!(result.source, Source::Web);
    }

    #[test]
    fn boundary_conflict_threshold_exactly_070_can_trigger_rule_4() {
        // A runner-up at exactly 0.70 arms rule 4.
        let result = aggregate(&[
            ev(Source::Web, 0.75, Origin::Filename),
            ev(Source::BluRay, 0.70, Origin::Group),
        ]);
        assert!(result.needs_review);
        assert_eq!(result.decision_rule, DecisionRule::Rule4Conflict);
    }

    #[test]
    fn boundary_conflict_threshold_just_below_does_not_trigger_rule_4() {
        // At 0.69 a narrow lead stays a clean win.
        let result = aggregate(&[
            ev(Source::Web, 0.75, Origin::Filename),
            ev(Source::BluRay, 0.69, Origin::Group),
        ]);
        assert!(!result.needs_review);
        assert_eq!(result.decision_rule, DecisionRule::Rule2Sum);
    }

    #[test]
    fn boundary_min_total_exactly_050_clears_rule_3() {
        // Exactly 0.50 is not weak (`< MIN_TOTAL`).
        let result = aggregate(&[
            ev(Source::Web, 0.30, Origin::Filename),
            ev(Source::Web, 0.20, Origin::Group),
        ]);
        assert_ne!(result.decision_rule, DecisionRule::Rule3Weak);
        assert_eq!(result.source, Source::Web);
    }

    #[test]
    fn boundary_min_total_just_below_triggers_rule_3() {
        // Sum to 0.49, strictly below MIN_TOTAL, so rule 3 fires.
        let result = aggregate(&[
            ev(Source::Web, 0.30, Origin::Filename),
            ev(Source::Web, 0.19, Origin::Group),
        ]);
        assert_eq!(result.decision_rule, DecisionRule::Rule3Weak);
        assert_eq!(result.source, Source::Unknown);
        assert!(result.needs_review);
    }

    #[test]
    fn boundary_min_lead_exactly_030_clears_rule_4() {
        // A lead of exactly 0.30 keeps rule 4 silent (`lead < MIN_LEAD`) though
        // the runner-up's 0.70 arms it. Web 1.00 (0.30 + 0.70), BluRay 0.70. The
        // 0.70 is under the veto threshold too.
        let result = aggregate(&[
            ev(Source::Web, 0.30, Origin::Filename),
            ev(Source::Web, 0.70, Origin::Group),
            ev(Source::BluRay, 0.70, Origin::Ffprobe),
        ]);
        assert_eq!(result.source, Source::Web);
        assert!(
            !result.needs_review,
            "lead of exactly 0.30 should clear rule 4 — the check is `lead < MIN_LEAD`"
        );
        assert_eq!(result.decision_rule, DecisionRule::Rule2Sum);
    }

    #[test]
    fn boundary_min_lead_just_below_triggers_rule_4() {
        // Lead 0.29 (Web 0.99, BluRay 0.70): rule 4 fires.
        let result = aggregate(&[
            ev(Source::Web, 0.29, Origin::Filename),
            ev(Source::Web, 0.70, Origin::Group),
            ev(Source::BluRay, 0.70, Origin::Ffprobe),
        ]);
        assert!(result.needs_review);
        assert_eq!(result.decision_rule, DecisionRule::Rule4Conflict);
    }

    #[test]
    fn boundary_origin_cap_exactly_130_kept_intact() {
        // A single origin at exactly 1.30 stays 1.30; a 0.90 lead is clean.
        let result = aggregate(&[
            ev(Source::BluRay, 0.65, Origin::Filename),
            ev(Source::BluRay, 0.65, Origin::Filename),
            ev(Source::Web, 0.40, Origin::Temporal),
        ]);
        assert_eq!(result.source, Source::BluRay);
        assert_eq!(result.decision_rule, DecisionRule::Rule2Sum);
    }

    #[test]
    fn boundary_origin_cap_above_130_is_clipped() {
        // Filename's 1.80 (0.95 + 0.85) is clipped to 1.30. Uncapped, BluRay would
        // lead the 0.90 ffprobe signal cleanly; capped, it leads by 0.40 and the
        // veto fires.
        let result = aggregate(&[
            ev(Source::BluRay, 0.95, Origin::Filename),
            ev(Source::BluRay, 0.85, Origin::Filename),
            ev(Source::Web, 0.90, Origin::Ffprobe),
        ]);
        assert_eq!(result.source, Source::BluRay);
        assert!(result.needs_review);
        assert_eq!(result.decision_rule, DecisionRule::Rule5GroundTruthVeto);
    }

    #[test]
    fn boundary_origin_cap_is_per_source_per_origin() {
        // The cap is keyed on `(source, origin)`: one filename layer at 0.90 for
        // BluRay and 0.90 for Web gives each source the full 0.90.
        let result = aggregate(&[
            ev(Source::BluRay, 0.90, Origin::Filename),
            ev(Source::Web, 0.90, Origin::Filename),
        ]);
        // A zero lead with both at 0.70 or above: rule 4 (no ffprobe or dir, so
        // no veto).
        assert!(result.needs_review);
        assert_eq!(result.decision_rule, DecisionRule::Rule4Conflict);
    }

    // End to end: `classify_release` against a real DB, the only test that
    // catches a layer no longer wired in.

    #[tokio::test]
    async fn end_to_end_pipeline_classifies_confidently_corroborated_release() {
        // `classify_release` may write to `logs`, so the full schema.
        let db = SqlitePool::connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        crate::models::migrate(&db).await.expect("full migrate");

        // Seeded by `migrate()` already, made explicit so the test doesn't depend
        // on the seed list.
        crate::models::group_source_map::upsert_user_edit(
            &db,
            "VCB-Studio",
            Source::BluRay,
            0.95,
            "e2e test fixture",
        )
        .await
        .expect("seed group");

        // Filename, group and temporal all agree on BluRay, so the Layer 2 gate
        // stays shut and nothing needs mocking.
        let title = "[VCB-Studio] Mobile Suit Gundam Seed Freedom [Ma10p_1080p][x265_flac].mkv";
        let nyaa = NyaaContext {
            // Empty strings keep `classify_description` a no-op if the gate fires.
            info_hash: "",
            view_url: "",
            is_batch: true,
        };
        let series = SeriesContext {
            status: "FINISHED",
            season_year: Some(2020),
            end_year: Some(2020),
        };

        let result = classify_release(&db, title, None, Some(nyaa), Some(series)).await;

        // Full pipeline lands on BluRay-1080p with a clean verdict.
        assert_eq!(
            result.source,
            Source::BluRay,
            "expected BluRay, got {:?} — evidence: {:#?}",
            result.source,
            result.evidence,
        );
        assert_eq!(result.resolution, Resolution::R1080p);
        assert!(
            !result.needs_review,
            "clean multi-layer agreement should not flag review: {:#?}",
            result.evidence,
        );
        // Any confident rule is fine.
        assert!(
            matches!(
                result.decision_rule,
                DecisionRule::Rule1Strong | DecisionRule::Rule2Sum
            ),
            "unexpected decision rule: {:?}",
            result.decision_rule,
        );

        // Evidence from every wired layer.
        let origins: std::collections::HashSet<_> =
            result.evidence.iter().map(|e| e.origin).collect();
        assert!(
            origins.contains(&Origin::Filename),
            "filename evidence missing: {:#?}",
            result.evidence,
        );
        assert!(
            origins.contains(&Origin::Group),
            "group evidence missing — Layer 3 lookup didn't fire: {:#?}",
            result.evidence,
        );
        assert!(
            origins.contains(&Origin::Temporal),
            "temporal evidence missing — Layer 4 didn't fire: {:#?}",
            result.evidence,
        );
    }

    // classify_release_sync

    #[test]
    fn classify_release_sync_uses_filename_resolution_over_hint() {
        // The title's 1080p wins over the hint.
        let r = classify_release_sync(
            "[Group] Show - 01 (1080p) [BluRay].mkv",
            Some("720p"), // hint deliberately wrong
        );
        assert_eq!(
            r.resolution,
            Resolution::R1080p,
            "filename's 1080p must win over the 720p hint"
        );
    }

    #[test]
    fn classify_release_sync_falls_back_to_hint_only_when_filename_unknown() {
        // No resolution token in the title: the hint takes over.
        let r = classify_release_sync("[Group] Show - 01.mkv", Some("1080p"));
        assert_eq!(r.resolution, Resolution::R1080p, "hint must fill the gap");
    }

    #[test]
    fn classify_release_sync_propagates_web_kind_only_when_source_is_web() {
        // BluRay carries no web kind.
        let bd = classify_release_sync("[Group] Show - 01 [BluRay].mkv", None);
        assert_eq!(bd.source, Source::BluRay);
        assert_eq!(
            bd.web_kind,
            WebKind::Unknown,
            "non-WEB source must not propagate web_kind"
        );

        // WEB-DL source DOES carry web_kind.
        let web = classify_release_sync("[Group] Show - 01 (WEB-DL 1080p).mkv", None);
        assert_eq!(web.source, Source::Web);
        assert_eq!(
            web.web_kind,
            WebKind::WebDl,
            "WEB source propagates web_kind"
        );
    }

    // score_classification: each rule pinned with a boundary case.

    fn cls(source: Source, resolution: Resolution) -> ClassificationResult {
        ClassificationResult {
            source,
            resolution,
            is_remux: false,
            is_bdmv: false,
            web_kind: WebKind::Unknown,
            confidence: 1.0,
            needs_review: false,
            evidence: vec![],
            decision_rule: DecisionRule::Empty,
        }
    }

    #[test]
    fn score_classification_unknown_unknown_returns_negative_five() {
        // Unknown on only one side must not take the early return.
        let c = cls(Source::Unknown, Resolution::Unknown);
        assert_eq!(
            score_classification(
                &c,
                Source::BluRay,
                Resolution::R1080p,
                Source::Web,
                Resolution::R720p
            ),
            -5
        );
    }

    /// Exact totals against one reference profile (preferred BluRay/1080p,
    /// cutoff Web/720p). Ordering checks alone let arithmetic mutations through.
    #[rstest]
    // Source: Unknown=0, Tv=1, Hdtv=2, Dvd=3, Web=4, BluRay=5
    // Resolution: Unknown=0, R480p=1, R576p=2, R720p=3, R1080p=4, R2160p=5
    //
    // BluRay/R1080p at preferred: res 50 (25+15+10), src 30 (15+10+5) = 80
    #[case::at_preferred(Source::BluRay, Resolution::R1080p, 80)]
    // BluRay/R2160p above preferred: res 35 (25+0+10), src 30 = 65
    #[case::above_preferred_resolution(Source::BluRay, Resolution::R2160p, 65)]
    // Web/R720p one below: res -10 (-(10+1*10)+10), src -5 (-(5+1*5)+5) = -15
    #[case::one_band_below(Source::Web, Resolution::R720p, -15)]
    // Tv/R480p well below: res -40 (-(10+3*10)+0), src -25 (-(5+4*5)+0) = -65
    #[case::well_below_preferred(Source::Tv, Resolution::R480p, -65)]
    // Web/Unknown: a partial unknown takes no early return.
    // Resolution Unknown: -10. Source Web: -10 (gap=1). Cutoff +5. = -15
    #[case::partial_unknown_resolution(Source::Web, Resolution::Unknown, -15)]
    // Unknown/R720p: partial unknown the other way.
    // Resolution -10 (gap=1, +10 cutoff). Source Unknown: -5. = -15
    #[case::partial_unknown_source(Source::Unknown, Resolution::R720p, -15)]
    fn score_classification_walks_match_documented_rules(
        #[case] source: Source,
        #[case] resolution: Resolution,
        #[case] expected: i32,
    ) {
        let c = cls(source, resolution);
        let s = score_classification(
            &c,
            Source::BluRay,
            Resolution::R1080p,
            Source::Web,
            Resolution::R720p,
        );
        assert_eq!(
            s, expected,
            "scoring rule walk failed for ({source:?}, {resolution:?})"
        );
    }

    #[test]
    fn score_classification_remux_and_bdmv_premiums_only_when_preferring_bluray() {
        // BD premiums only when BluRay is preferred. Exact values pin the
        // arithmetic, not just the order.
        let resolution = Resolution::R1080p;
        let plain = cls(Source::BluRay, resolution);
        let mut remux = plain.clone();
        remux.is_remux = true;
        let mut bdmv = plain.clone();
        bdmv.is_bdmv = true;

        // When preferring BluRay (gate fires).
        // Reference: plain BD@1080p = 80 (from the walk table above).
        let s_plain =
            score_classification(&plain, Source::BluRay, resolution, Source::Web, resolution);
        let s_remux =
            score_classification(&remux, Source::BluRay, resolution, Source::Web, resolution);
        let s_bdmv =
            score_classification(&bdmv, Source::BluRay, resolution, Source::Web, resolution);
        assert_eq!(s_plain, 80, "plain BD@1080p baseline");
        assert_eq!(s_remux, 85, "remux adds exactly +5 (line 1054)");
        assert_eq!(s_bdmv, 87, "BDMV adds exactly +7 (line 1052)");

        // When preferring WEB (gate skips premiums).
        // BluRay/R1080p with prefer Web/R1080p, cutoff Tv/R720p:
        // res 50, src (15+0+5)=20 → 70 base, no BD premium.
        let s_plain_w =
            score_classification(&plain, Source::Web, resolution, Source::Tv, resolution);
        let s_remux_w =
            score_classification(&remux, Source::Web, resolution, Source::Tv, resolution);
        let s_bdmv_w = score_classification(&bdmv, Source::Web, resolution, Source::Tv, resolution);
        assert_eq!(s_plain_w, 70, "plain BluRay scoring against Web preference");
        assert_eq!(s_remux_w, 70, "remux premium gated off when preferring Web");
        assert_eq!(s_bdmv_w, 70, "BDMV premium gated off when preferring Web");
    }

    #[test]
    fn score_classification_web_kind_subtier_pin() {
        // WebDl +3, WebRip -1, Unknown 0.
        let resolution = Resolution::R1080p;
        let mut webdl = cls(Source::Web, resolution);
        webdl.web_kind = WebKind::WebDl;
        let mut webrip = cls(Source::Web, resolution);
        webrip.web_kind = WebKind::WebRip;
        let mut webunk = cls(Source::Web, resolution);
        webunk.web_kind = WebKind::Unknown;

        let pref_source = Source::Web;
        let pref_res = resolution;
        let cutoff_s = Source::Tv;
        let cutoff_r = Resolution::R720p;

        let s_dl = score_classification(&webdl, pref_source, pref_res, cutoff_s, cutoff_r);
        let s_rip = score_classification(&webrip, pref_source, pref_res, cutoff_s, cutoff_r);
        let s_unk = score_classification(&webunk, pref_source, pref_res, cutoff_s, cutoff_r);
        assert_eq!(s_dl - s_unk, 3, "WebDl bonus must be exactly +3");
        assert_eq!(s_rip - s_unk, -1, "WebRip penalty must be exactly -1");
    }

    #[test]
    fn score_classification_needs_review_penalty_pin() {
        // needs_review subtracts exactly 3.
        let mut clean = cls(Source::BluRay, Resolution::R1080p);
        clean.needs_review = false;
        let mut review = clean.clone();
        review.needs_review = true;

        let pref_source = Source::BluRay;
        let pref_res = Resolution::R1080p;
        let cutoff_s = Source::Web;
        let cutoff_r = Resolution::R720p;

        let s_clean = score_classification(&clean, pref_source, pref_res, cutoff_s, cutoff_r);
        let s_review = score_classification(&review, pref_source, pref_res, cutoff_s, cutoff_r);
        assert_eq!(
            s_clean - s_review,
            3,
            "needs_review penalty must be exactly -3 (s_clean={s_clean} s_review={s_review})"
        );
    }

    // contains_word

    #[test]
    fn contains_word_returns_false_when_haystack_shorter_than_needle() {
        // Equal lengths: the length guard must allow them.
        assert!(!contains_word("ab", "abcd"));
        // Boundary: equal length and a real match should succeed.
        assert!(contains_word("flac", "flac"));
        // Boundary: equal length but mismatch should still be false.
        assert!(!contains_word("xxxx", "flac"));
    }

    #[test]
    fn contains_word_matches_at_start_with_left_boundary() {
        // A match at position 0.
        assert!(contains_word("flac on the start", "flac"));
        assert!(contains_word("FLAC matches case-insensitively", "flac"));
    }

    #[test]
    fn contains_word_matches_at_end_with_right_boundary() {
        // A match ending the haystack.
        assert!(contains_word("ends in flac", "flac"));
    }

    #[test]
    fn contains_word_rejects_alpha_boundary_on_either_side() {
        // Both sides must be non-letters.
        // Alpha LEFT, non-alpha right (digit) → reject.
        assert!(!contains_word("lemonflac01", "flac"));
        // Non-alpha left (space), alpha RIGHT → reject.
        assert!(!contains_word("the flacburst was loud", "flac"));
        // Both alpha → reject.
        assert!(!contains_word("xflacx", "flac"));
        // Neither alpha (digit, digit) → accept.
        assert!(contains_word("x264_2flac_2ch", "flac"));
    }

    #[test]
    fn contains_word_empty_needle_returns_false() {
        // An empty needle would otherwise match everywhere.
        assert!(!contains_word("anything goes here", ""));
    }

    /// A batch of an ended show whose title names no source, with `streams`
    /// on top of its age.
    fn unnamed_batch(streams: &[SourceEvidence]) -> ClassificationResult {
        let mut evidence = vec![SourceEvidence::new(
            Source::BluRay,
            0.65,
            Origin::Temporal,
            "finished 1+ year ago + batch",
        )];
        evidence.extend_from_slice(streams);
        let mut read = aggregate(&evidence);
        read.resolution = Resolution::R1080p;
        read
    }

    /// From the page of ASW's re-encodes of SubsPlease's web releases.
    const ASW_PAGE: &str = "| Source | Video| Audio | Subtitles |\n\
        | ```SubsPlease``` | ```1920x1080 HEVC``` | ```Japanese (A_AAC)``` | ```English subs``` |\n\
        ### Main account with blu-ray encodes: [AkihitoSenpai](https://nyaa.si/user/AkihitoSenpai)";

    #[tokio::test]
    async fn a_web_batch_whose_page_only_mentions_blu_ray_is_one_by_guess() {
        // The AAC and the show's age disagree, so the page is read, and its
        // mention of another account's encodes tips it to BluRay.
        let db = crate::test_support::in_memory_pool().await;
        let hash = "a".repeat(40);
        crate::models::nyaa_description_cache::upsert(&db, &hash, ASW_PAGE).await;
        let read = classify_release(
            &db,
            "[ASW] Love Live! Superstar!! S2 [1080p HEVC x265 10Bit][AAC] (Batch)",
            None,
            Some(NyaaContext {
                info_hash: &hash,
                view_url: "https://nyaa.si/view/1629868",
                is_batch: true,
            }),
            Some(SeriesContext {
                status: "FINISHED",
                season_year: Some(2022),
                end_year: Some(2022),
            }),
        )
        .await;
        assert_eq!(read.source, Source::BluRay);
        assert!(read.source_is_a_guess(), "{:?}", read.evidence);
        let read =
            ask_page_of_guessed_bluray(&db, read, &hash, "https://nyaa.si/view/1629868").await;
        assert!(read.source_is_a_guess(), "{:?}", read.evidence);
    }

    fn after_its_page(read: ClassificationResult, page: &str) -> ClassificationResult {
        as_its_page_states(
            read,
            crate::services::source_description::scan_description_for_signals(page),
        )
    }

    #[test]
    fn a_page_that_states_a_bluray_outweighs_every_guess() {
        let web = |detail: &str| SourceEvidence::new(Source::Web, 0.85, Origin::Ffprobe, detail);
        let aac = [
            web("AAC audio without lossless track"),
            web("H.264 + AAC + 8-bit streaming fingerprint"),
        ];
        for (streams, guess) in [(&aac[..0], Source::BluRay), (&aac[..], Source::Web)] {
            let read = unnamed_batch(streams);
            assert_eq!(read.source, guess);
            assert!(read.source_is_a_guess());
            for page in [
                "Video Source: BDMV",
                "Source: Blu-ray\nSubtitles from the WEB-DL",
                "Encoded from the JP BDMV",
            ] {
                let read = after_its_page(read.clone(), page);
                assert_eq!(read.label(), "BD-1080p", "{page}");
                assert!(!read.source_is_a_guess() && !read.needs_review, "{page}");
                // The guesses stay on record.
                assert_eq!(read.evidence.len(), streams.len() + 2, "{page}");
            }
        }
    }

    #[test]
    fn a_page_that_states_no_bluray_leaves_the_guess_a_guess() {
        for page in [
            "",
            "24 episodes, HEVC, AAC",
            // Not what this release is made from.
            ASW_PAGE,
            "Source: WEB-DL\nThe Bluray is out in May",
            // One of each: which is this file?
            "01-12 Source: BDMV\nSource: BDMV\nSubtitle source: Crunchyroll",
        ] {
            let read = after_its_page(unnamed_batch(&[]), page);
            assert_eq!(read.source, Source::BluRay, "{page}");
            assert!(read.source_is_a_guess(), "{page}");
        }
        // More than a guess still counts against the page.
        let dvd = SourceEvidence::new(
            Source::Dvd,
            0.90,
            Origin::Ffprobe,
            "native DVD dimensions 720x480",
        );
        let web = SourceEvidence::new(
            Source::Web,
            0.85,
            Origin::Ffprobe,
            "AAC audio without lossless track",
        );
        let read = after_its_page(aggregate(&[dvd, web.clone(), web]), "Source: BDMV");
        assert_eq!(read.source, Source::Web);
    }

    #[test]
    fn aggregate_suppresses_aac_web_when_filename_says_bd() {
        // A BD release with AAC audio (Anime Time) tied 1.60 to 1.60 and was
        // flagged as WEB. With a strong BD keyword the AAC evidence is dropped.
        let evidence = vec![
            SourceEvidence::new(Source::BluRay, 0.95, Origin::Filename, "BD keyword"),
            SourceEvidence::new(Source::Web, 0.75, Origin::Filename, "web audio (aac)"),
            SourceEvidence::new(
                Source::BluRay,
                0.65,
                Origin::Temporal,
                "finished 1+ year ago + batch",
            ),
            SourceEvidence::new(
                Source::Web,
                0.85,
                Origin::Ffprobe,
                "AAC audio without lossless track",
            ),
        ];
        let result = aggregate(&evidence);
        assert_eq!(result.source, Source::BluRay);
        assert!(
            !result.needs_review,
            "BD-with-AAC release should classify cleanly, not need review"
        );
        // Either confident rule; the point is no conflict.
        assert!(
            !matches!(
                result.decision_rule,
                DecisionRule::Rule4Conflict | DecisionRule::Rule5GroundTruthVeto
            ),
            "should land in a clean-win path, not a conflict path; got {:?}",
            result.decision_rule
        );
        // Filtered evidence should not include the dropped AAC-Web pieces.
        assert!(
            result.evidence.iter().all(|e| !(e.source == Source::Web
                && (e.detail.starts_with("web audio (")
                    || e.detail == "AAC audio without lossless track"))),
            "AAC-Web evidence should be filtered out when BD keyword is present"
        );
    }

    #[test]
    fn aggregate_keeps_aac_web_when_filename_lacks_bd() {
        // With no strong BD keyword, AAC still points at Web.
        let evidence = vec![
            SourceEvidence::new(Source::Web, 0.75, Origin::Filename, "web audio (aac)"),
            SourceEvidence::new(
                Source::Web,
                0.85,
                Origin::Ffprobe,
                "AAC audio without lossless track",
            ),
        ];
        let result = aggregate(&evidence);
        assert_eq!(result.source, Source::Web);
    }

    async fn migrated_db() -> SqlitePool {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        db
    }

    /// Every layer that needs no file, for a batch of a show long over: the
    /// air dates lean BluRay as far as they ever do.
    async fn classify_old_batch(db: &SqlitePool, title: &str) -> ClassificationResult {
        let show = SeriesContext {
            status: "FINISHED",
            season_year: Some(2001),
            end_year: Some(2002),
        };
        let missing = std::path::Path::new("/nonexistent/file.mkv");
        classify_post_download(db, missing, None, title, Some(show), true).await
    }

    /// Groups listed for BluRay whose title says WEB, some with a FLAC track
    /// or a bare `WEB`.
    #[rstest]
    #[case(
        "[Prof] Shoot! Goal to the Future (WEB 1080p HEVC) [Dual Audio]",
        "WEB-1080p"
    )]
    #[case(
        "[inid4c] JoJo's Bizarre Adventure - Stone Ocean WEB 01-12 (1080p)",
        "WEB-1080p"
    )]
    #[case(
        "[Metal] Paradise Kiss Season 1 (WEBRip 720p HEVC 10-bit FLAC)",
        "WEBRip-720p"
    )]
    #[case(
        "[Koten_Gars] Shaman King {2001, Complete - Uncut} [WEB-DL][h.264][1080p][FLAC]",
        "WEB-1080p"
    )]
    #[tokio::test]
    async fn a_title_that_says_web_is_web_from_a_bd_group(
        #[case] title: &str,
        #[case] label: &str,
    ) {
        let db = migrated_db().await;
        let group = classify_filename(title).release_group.expect("group");
        let prior = classify_group(&db, &group).await.expect("seeded");
        assert_eq!(prior.evidence.source, Source::BluRay, "{group}");

        let result = classify_old_batch(&db, title).await;
        assert_eq!(result.label(), label, "{result:?}");
        assert!(!result.needs_review, "{result:?}");
        assert!(!passes_bd_only_filter(&result));
    }

    #[rstest]
    // The word is in the show's name, or in the episode's.
    #[case("[BdGroup] Web Ghosts PiPoPa - 01 (1080p)", Source::BluRay)]
    #[case("[BdGroup] Web Ghosts PiPoPa [01-24][1080p]", Source::BluRay)]
    #[case("[BdGroup] Show Title - 05 - Web of Lies (1080p)", Source::BluRay)]
    // Both: the second one is the tag.
    #[case("[BdGroup] Web Ghosts PiPoPa - 01 (WEB 1080p)", Source::Web)]
    #[case("[BdGroup] Show Title - 05 - Web of Lies (Web 1080p)", Source::Web)]
    // A title that names both sources keeps the group's side.
    #[case("[BdGroup] Show Title (BD 1080p + WEB-DL Specials)", Source::BluRay)]
    // A platform tag can be a title word, so it states nothing.
    #[case("[BdGroup] Disney Show Title - 01 (1080p)", Source::BluRay)]
    #[tokio::test]
    async fn a_web_that_may_be_a_title_word_leaves_the_group_to_decide(
        #[case] title: &str,
        #[case] source: Source,
    ) {
        let db = migrated_db().await;
        crate::models::group_source_map::upsert_user_edit(&db, "BdGroup", Source::BluRay, 0.95, "")
            .await
            .unwrap();
        let result = classify_old_batch(&db, title).await;
        assert_eq!(result.source, source, "{result:?}");
    }

    /// NH ships BD and WEB encodes, and says which.
    #[rstest]
    #[case(
        "[NH] Frieren: Beyond Journey's End - Season 2 (WEB 1080p x265 10-bit) [Dual-Audio]",
        "WEB-1080p"
    )]
    #[case("[NH] Bad Girl (WEB 1080p x265 10-bit) [Dual-Audio]", "WEB-1080p")]
    #[case(
        "[NH] Dungeon People (WEB 1080p x264 10-bit) [Dual-Audio]",
        "WEB-1080p"
    )]
    #[tokio::test]
    async fn nh_web_encodes_are_web(#[case] title: &str, #[case] label: &str) {
        let db = migrated_db().await;
        let result = classify_old_batch(&db, title).await;
        assert_eq!(result.label(), label, "{result:?}");
        assert!(!result.needs_review, "{result:?}");
        // Not listed, so a title with no source is not called BD either.
        assert!(classify_group(&db, "NH").await.is_none());
    }

    /// EMBER's BD rips carry the streaming English dub as E-AC-3 beside an
    /// AAC track and ASS subtitles, so nothing in the bytes says BluRay.
    /// The title's `[BDRip]` decides.
    #[rstest]
    #[case(
        "[EMBER] Frieren: Beyond Journey`s End (2023) (Season 1) [BDRip] [1080p Dual Audio HEVC 10 bits DDP] (Sousou no Frieren) (Batch)"
    )]
    #[case(
        "[EMBER] Kaiju No. 8 (2024) (Season 1) [BDRip] [1080p Dual Audio HEVC 10 bits DDP] (Kaijuu 8-gou) (Batch)"
    )]
    #[tokio::test]
    async fn a_bdrip_with_a_streaming_dub_stays_bluray(#[case] title: &str) {
        let db = migrated_db().await;
        let probe = r#"{"streams": [
            {"codec_name": "hevc", "codec_type": "video", "width": 1920, "height": 1080, "pix_fmt": "yuv420p10le", "disposition": {"attached_pic": 0}, "tags": {}},
            {"codec_name": "eac3", "codec_type": "audio", "disposition": {"attached_pic": 0}, "tags": {}},
            {"codec_name": "aac", "codec_type": "audio", "disposition": {"attached_pic": 0}, "tags": {}},
            {"codec_name": "ass", "codec_type": "subtitle", "disposition": {"attached_pic": 0}, "tags": {}}]}"#;
        let filename = classify_filename(title);
        let group = classify_group(&db, "EMBER").await.expect("seeded");
        let measured = crate::services::source_ffprobe::scan_ffprobe_json(probe).evidence;
        assert!(!measured.is_empty());
        // As a season pack of a show long over, as a pack of one that ended
        // this year (no opinion), and as a single file (leans WEB).
        for (status, is_batch, years_ago) in [
            ("FINISHED", true, 3),
            ("", true, 0),
            ("RELEASING", false, 0),
        ] {
            let mut evidence = filename.evidence.clone();
            evidence.push(group.evidence.clone());
            evidence.extend(classify_temporal(
                status,
                Some(current_year() - years_ago),
                Some(current_year() - years_ago),
                is_batch,
                current_year(),
            ));
            evidence.extend(measured.clone());
            let result = aggregate(&evidence);
            assert_eq!(result.source, Source::BluRay, "{status}: {result:?}");
            assert!(!result.needs_review, "{status}: {result:?}");
        }
        // With no source in the title the same bytes are the WebRip that
        // the group mostly ships.
        let mut evidence = classify_filename("[EMBER] Show Title - 01 [1080p]").evidence;
        evidence.push(group.evidence.clone());
        evidence.extend(measured);
        assert_eq!(aggregate(&evidence).source, Source::Web);
    }

    /// Raw groups are not all BD encoders: most capture TV or a stream, and
    /// what their titles say comes first.
    #[rstest]
    #[case(
        "[New-raws] Oshi No Ko S2 - 12 [1080p] [ENG].mkv",
        Source::Web,
        Resolution::R1080p
    )]
    #[case(
        "[New-raws] Yu-Gi-Oh! Duel Monsters GX (Digital Remaster) - 50 [1080p] [WEB-DL].mkv",
        Source::Web,
        Resolution::R1080p
    )]
    #[case(
        "[NC-Raws] D4DJ All Mix / D4DJ All Mix - 04 (Baha 1920x1080 AVC AAC MP4)",
        Source::Web,
        Resolution::R1080p
    )]
    #[case(
        "[Pandoratv-raws] Doraemon[ドラえもん] (2005) 2022.03.12 - (697) (EX-BS 1280x720).mp4",
        Source::Hdtv,
        Resolution::R720p
    )]
    #[case(
        "[Raws-Maji] Love Live! Superstar!! / ラブライブ！スーパースター!! - 04 [TVRip 1920x1080 HEVC AAC]",
        Source::Tv,
        Resolution::R1080p
    )]
    #[case(
        "[Ohys-Raws] [Exiled-Destiny] Yoake Mae yori Ruriiro na (DVD 1024x576 x264 AAC)",
        Source::Dvd,
        Resolution::R576p
    )]
    #[case(
        "[LowPower-Raws] MIX MEISEI STORY 2ND SEASON ~二度目の夏、空の向こうへ~ (BD 1080P x265 Ma10p FLAC)",
        Source::BluRay,
        Resolution::R1080p
    )]
    #[case(
        "[neko-raws] Sword Art Online Alicization [BD][1080p][FLAC]",
        Source::BluRay,
        Resolution::R1080p
    )]
    #[tokio::test]
    async fn raw_groups_are_placed_by_what_they_release(
        #[case] title: &str,
        #[case] source: Source,
        #[case] resolution: Resolution,
    ) {
        let db = migrated_db().await;
        let result = classify_release(&db, title, None, None, None).await;
        assert_eq!(
            (result.source, result.resolution),
            (source, resolution),
            "{result:?}"
        );
        assert!(!result.needs_review, "{result:?}");
    }

    /// A TV capture with no source word is never called BD, whatever group
    /// made it.
    #[rstest]
    #[case("[Ohys-Raws] Boku no Tsuma wa Kanjou ga Nai - 06 (AT-X 1280x720 x264 AAC).mp4")]
    #[case("[Koi-Raws] Beheneko - 05 「エルフ娘とドラゴン娘」 (MX 1920x1080 x264 AAC).mp4")]
    #[case("[Fumi-Raws] One Piece - 1094 (UHB 1920x1080 x264 AAC).mkv")]
    #[tokio::test]
    async fn a_tv_capture_from_a_raw_group_is_not_bd(#[case] title: &str) {
        let db = migrated_db().await;
        let result = classify_release(&db, title, None, None, None).await;
        assert!(!passes_bd_only_filter(&result), "{result:?}");
    }
}
