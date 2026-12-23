//! The upgrade decision: may a candidate release replace the file already
//! on disk for an episode?
//!
//! [`judge_upgrade`] mirrors the parts of Sonarr's decision engine that look
//! at the existing file: `UpgradableSpecification.IsUpgradable` (quality,
//! then revision, then Custom Format score, each gated by its cutoff), the
//! RSS-only `ProperSpecification` (no revision upgrade for a file older
//! than a week) and `AnimeVersionUpgradeSpecification` (a revision must
//! come from the file's own group). Ryokan's no-BDMV-crossing rule
//! ([`super::is_valid_upgrade`]) sits on top.
//!
//! Every automatic path that can replace a file asks here, and the import
//! asks again for a grab Ryokan chose itself
//! (`post_processing::automatic_replacement_refusal`), since the file on
//! disk can change before the download finishes. A release a person picked
//! is not judged.

use sqlx::SqlitePool;

use super::{ClassificationResult, Origin, Resolution, Source, SourceEvidence};
use crate::models::config::{self, Config};
use crate::models::episode_tags::EpisodeQualityTag;
use crate::services::media::ReleaseRevision;
use crate::services::release_title::VIDEO_EXTENSIONS;

/// Sonarr's "Propers and Repacks" setting, `config.proper_policy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProperPolicy {
    /// Score a newer revision above the plain release and replace a
    /// file on disk with its revision. The default.
    #[default]
    PreferAndUpgrade,
    /// Score it higher when both are on offer, but never replace a
    /// file that is already on disk.
    DoNotUpgrade,
    /// Ignore revisions entirely: no score, no upgrade, and a v1
    /// arriving after a v2 is not rejected as a downgrade either.
    DoNotPrefer,
}

impl ProperPolicy {
    pub fn from_str(value: &str) -> Self {
        match value.trim() {
            "do_not_upgrade" => Self::DoNotUpgrade,
            "do_not_prefer" => Self::DoNotPrefer,
            _ => Self::PreferAndUpgrade,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PreferAndUpgrade => "prefer_and_upgrade",
            Self::DoNotUpgrade => "do_not_upgrade",
            Self::DoNotPrefer => "do_not_prefer",
        }
    }

    /// Whether a newer revision counts for anything at all.
    pub fn prefers_revisions(self) -> bool {
        self != Self::DoNotPrefer
    }
}

/// Sonarr's `ProperSpecification` window: a revision arriving through
/// RSS replaces a file only while the file is this young. The search
/// paths (upgrade sweep, interactive) are not subject to it.
pub const PROPER_MAX_AGE_DAYS: i64 = 7;

/// The user's upgrade settings, read once per sweep or sync.
#[derive(Debug, Clone)]
pub struct UpgradePolicy {
    /// Quality cutoff: a file at or above this rank is only replaced by
    /// a revision or a better Custom Format score, never by quality.
    pub cutoff: ClassificationResult,
    /// The highest resolution an upgrade may bring: the cutoff's, or the
    /// preferred one when that is higher. `Unknown` is no limit (the cutoff
    /// names no resolution).
    pub resolution_ceiling: Resolution,
    pub propers: ProperPolicy,
    /// "Upgrade until Custom Format score": a file whose score reaches
    /// this is not replaced for score. Sonarr's `CutoffFormatScore`.
    pub format_cutoff_score: i32,
    /// The least a candidate's score has to gain over the file on disk
    /// for a score-only upgrade. Sonarr's `MinUpgradeFormatScore`.
    pub format_increment: i32,
}

impl UpgradePolicy {
    pub fn from_config(cfg: &Config) -> Self {
        let (cutoff_source, cutoff_is_remux, cutoff_is_bdmv) =
            super::parse_cutoff_source(&cfg.cutoff_source);
        let cutoff_resolution = Resolution::from_str(&cfg.cutoff_resolution);
        let preferred = Resolution::from_str(&cfg.preferred_resolution);
        Self {
            cutoff: super::cutoff_classification(
                cutoff_source,
                cutoff_resolution,
                cutoff_is_remux,
                cutoff_is_bdmv,
            ),
            resolution_ceiling: if cutoff_resolution != Resolution::Unknown
                && preferred.rank() > cutoff_resolution.rank()
            {
                preferred
            } else {
                cutoff_resolution
            },
            propers: ProperPolicy::from_str(&cfg.proper_policy),
            format_cutoff_score: cfg.custom_format_cutoff_score,
            format_increment: cfg.custom_format_upgrade_increment,
        }
    }

    /// True when no quality cutoff is configured at all, which the
    /// upgrade sweep treats as "do not run".
    pub fn has_quality_cutoff(&self) -> bool {
        self.cutoff.source != Source::Unknown || self.cutoff.resolution != Resolution::Unknown
    }

    /// Above every resolution the settings name.
    pub fn past_ceiling(&self, quality: &ClassificationResult) -> bool {
        self.resolution_ceiling != Resolution::Unknown
            && quality.resolution.rank() > self.resolution_ceiling.rank()
    }

    /// Whether the file is still to be replaced by a better quality.
    ///
    /// A file past the ceiling outranks the cutoff by its resolution alone,
    /// so a 2160p web file would keep out the 1080p BluRay the cutoff asks
    /// for. When Ryokan chose that file itself, its source decides instead.
    /// One a person chose is theirs to keep.
    pub fn below_cutoff(&self, file: &ClassificationResult, picked_by_ryokan: bool) -> bool {
        if picked_by_ryokan && self.past_ceiling(file) && file.source != Source::Unknown {
            return source_rank(file) < source_rank(&self.cutoff);
        }
        file.rank() < self.cutoff.rank()
    }

    /// Whether the release is known to have all the cutoff asks for, within
    /// the ceiling.
    fn reaches_cutoff(&self, release: &ClassificationResult) -> bool {
        !self.past_ceiling(release)
            && names_its_source(release)
            && release.resolution.rank() >= self.cutoff.resolution.rank()
            && source_rank(release) >= source_rank(&self.cutoff)
    }
}

/// Whether the release itself says what its source is, by more than a guess
/// ([`SourceEvidence::is_guess`]): its title, group, page or tracks. An
/// untagged pack reads as BluRay when its show ended last year, and at import
/// also when the series' library folder has a `Specials` folder, and is as
/// often a web one.
fn names_its_source(release: &ClassificationResult) -> bool {
    let own: Vec<SourceEvidence> = release
        .evidence
        .iter()
        .filter(|e| !e.is_guess() && e.origin != Origin::Dir)
        .cloned()
        .collect();
    !release.needs_review && super::aggregate(&own).source == release.source
}

/// The rank without its resolution.
fn source_rank(quality: &ClassificationResult) -> (u8, u8) {
    (quality.source.rank(), quality.bluray_tier())
}

/// The settings every series shares that decide whether a release may
/// replace a file (the upgrade settings, and the Custom Formats with their
/// scores), as they were when a search read them. A search judges all it
/// finds by what it read at its start and can grab half an hour later, so
/// it takes this along for the fingerprint of its grabs.
#[derive(Clone)]
pub struct UpgradeSettings(Option<sha2::Sha256>);

impl UpgradeSettings {
    /// Read together with the `policy` and the Custom Formats the search
    /// judges by.
    pub async fn read(db: &SqlitePool, policy: &UpgradePolicy) -> Self {
        use sha2::{Digest, Sha256};

        let Ok(mut formats) = crate::models::custom_formats::list_with_scores(db).await else {
            return Self(None);
        };
        formats.sort_by_key(|format| format.id);
        // Taken apart by name, so a new setting can't be left out.
        let UpgradePolicy {
            cutoff,
            resolution_ceiling,
            propers,
            format_cutoff_score,
            format_increment,
        } = policy;
        let mut hasher = Sha256::new();
        hasher.update(format!(
            "{:?} {} {} {format_cutoff_score} {format_increment}\n",
            cutoff.rank(),
            resolution_ceiling.rank(),
            propers.as_str(),
        ));
        for format in &formats {
            hasher.update(format!(
                "{} {}\n{}\n",
                format.score,
                format.json.len(),
                format.json
            ));
        }
        Self(Some(hasher))
    }

    /// The fingerprint for one series, from its Upgrades switch and its
    /// episodes' tag rows as the search read them. `None` when the
    /// settings could not be read.
    pub fn for_series<'a>(
        &self,
        allow_upgrades: bool,
        tags: impl IntoIterator<Item = &'a EpisodeQualityTag>,
    ) -> Option<String> {
        self.fingerprint(
            allow_upgrades,
            tags.into_iter()
                .filter(|tag| tag.manual_override)
                .map(|tag| i64::from(tag.episode_number))
                .collect(),
        )
    }

    fn fingerprint(&self, allow_upgrades: bool, mut pinned: Vec<i64>) -> Option<String> {
        use sha2::Digest;

        pinned.sort_unstable();
        let mut hasher = self.0.clone()?;
        hasher.update(format!("{allow_upgrades} {pinned:?}\n"));
        Some(hex::encode(hasher.finalize()))
    }
}

/// A fingerprint of everything the user sets that decides whether a
/// release may replace a file of the series, as it is now: the
/// [`UpgradeSettings`], the series' Upgrades switch and its pinned
/// episodes. An automatic grab's row keeps the one it was chosen under
/// (`grabbed_torrents::upgrade_settings_changed`). `None` when a read
/// fails.
pub async fn upgrade_settings_fingerprint(db: &SqlitePool, series_id: i64) -> Option<String> {
    let policy = UpgradePolicy::from_config(&config::get_config(db).await.ok()??);
    let allow_upgrades: i64 = sqlx::query_scalar("SELECT allow_upgrades FROM series WHERE id = ?")
        .bind(series_id)
        .fetch_optional(db)
        .await
        .ok()??;
    let pinned: Vec<i64> = sqlx::query_scalar(
        "SELECT episode_number FROM episode_quality_tags \
         WHERE series_id = ? AND manual_override = 1",
    )
    .bind(series_id)
    .fetch_all(db)
    .await
    .ok()?;
    UpgradeSettings::read(db, &policy)
        .await
        .fingerprint(allow_upgrades != 0, pinned)
}

/// What is on disk for the episode, as far as the tag row and the
/// file itself can say.
#[derive(Debug, Clone, Copy)]
pub struct ExistingFile<'a> {
    pub classification: &'a ClassificationResult,
    /// What the tag row says the file came from: the grabbed release's
    /// title, or the name a file Ryokan did not grab had when it was found.
    /// Empty with no record.
    pub release_title: &'a str,
    /// Parsed from the tag row's release title (the Nyaa title of the
    /// grab), never from the renamed library file.
    pub revision: ReleaseRevision,
    pub release_group: &'a str,
    /// Custom Format total for the release that produced the file. `None`
    /// with no release record (no tag row): scoring the renamed library file
    /// would make every pre-Ryokan file a score-upgrade target.
    pub cf_score: Option<i32>,
    /// Age of the file for the RSS revision window. `None` when the
    /// caller has no file date (the manual-import preview).
    pub age_days: Option<i64>,
    /// Ryokan chose the release the file came from
    /// (`grabbed_torrents::titles_picked_by_ryokan`). False when a person
    /// did, and when nothing says.
    pub picked_by_ryokan: bool,
    /// What the episode's refused upgrades had for their resolution
    /// ([`EpisodeQualityTag::fell_short`]).
    pub fell_short: &'a [FellShort],
}

/// A release Ryokan took to upgrade an episode, whose file had less
/// resolution than the title named, and which the import refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FellShort {
    pub named: Resolution,
    pub measured: Resolution,
}

impl ExistingFile<'_> {
    /// Whether the record names a release, rather than the file itself. A
    /// name ending in a video extension is taken as the file's: the title of
    /// the release it came from may have said more (`Show (BD 1080p)` over
    /// `Show - 02.mkv`), and is lost.
    fn names_a_release(&self) -> bool {
        !self.release_title.trim().is_empty()
            && without_video_extension(self.release_title).is_none()
    }
}

/// A name less its video extension, or `None` when it has none.
fn without_video_extension(name: &str) -> Option<&str> {
    let (stem, ext) = name.trim().rsplit_once('.')?;
    VIDEO_EXTENSIONS
        .iter()
        .any(|video| ext.eq_ignore_ascii_case(video))
        .then_some(stem)
}

/// The release under consideration.
#[derive(Debug, Clone, Copy)]
pub struct UpgradeCandidate<'a> {
    pub classification: &'a ClassificationResult,
    pub title: &'a str,
    pub revision: ReleaseRevision,
    pub release_group: &'a str,
    pub cf_score: i32,
}

/// Why a candidate is an upgrade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeKind {
    /// Better rank tuple while the file on disk is below the cutoff.
    Quality,
    /// Same quality, newer revision from the same group.
    Revision,
    /// Same quality, better Custom Format score.
    FormatScore,
}

impl UpgradeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quality => "quality",
            Self::Revision => "revision",
            Self::FormatScore => "custom format score",
        }
    }
}

/// Why a candidate is not an upgrade. `as_str` is the user-facing
/// reason, written into RSS decisions and upgrade-sweep debug lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpgradeRejection {
    /// The file came from this very release.
    SameRelease,
    /// The series' Upgrades switch is off: nothing automatic replaces
    /// a file it already has.
    SeriesUpgradesOff,
    ExistingUnclassified,
    /// Nothing states the file's source, so it may already be as good as
    /// the release or better.
    ExistingSourceUnsure,
    /// The file's resolution could not be read, and the release's source is
    /// no better than the file's.
    ExistingResolutionUnread,
    /// The release is a BluRay by guess alone, and the file is as good if
    /// it is not one.
    BluRayNotStated,
    /// The release is better only by a resolution that an earlier one named
    /// too and did not have ([`FellShort`]).
    ResolutionFellShort,
    /// The file is pinned (`manual_override`): nothing automatic
    /// replaces it.
    Pinned,
    /// The file holds episodes the release does not cover.
    SpanNotCovered,
    /// The file has the episode's number and may not be the episode
    /// (`services::own_season`): its tag, its number or its folder may be
    /// another season's, or its name says it is a special. The import
    /// leaves it where it is.
    SeasonUnclear,
    /// The episode is on record, and its file could not be looked at
    /// (`services::library_root`).
    FileNotSeen,
    BdmvCrossing,
    LowerQuality,
    CutoffMet,
    /// The release is past [`UpgradePolicy::resolution_ceiling`].
    AboveResolutionCeiling,
    RevisionUpgradesDisabled,
    RevisionGroupUnknown,
    RevisionGroupMismatch,
    RevisionForOldFile,
    LowerRevision,
    FormatScoreNotHigher,
    FormatCutoffMet,
    FormatIncrementNotMet,
    /// The existing side has no release title to score.
    FormatScoreUnknown,
    /// The release comes from an indexer marked as a private tracker
    /// and the series does not allow upgrades from those.
    PrivateTracker,
    /// Another release holding the episode is downloading.
    Downloading,
}

impl UpgradeRejection {
    /// The user-facing reason.
    pub fn message(self) -> String {
        match self {
            Self::SameRelease => "Existing file is from this release".to_string(),
            Self::SeriesUpgradesOff => "Upgrades are turned off for this series".to_string(),
            Self::PrivateTracker => {
                "The release is from a private tracker, which this series does not take upgrades from"
                    .to_string()
            }
            Self::Downloading => "Another release of the episode is downloading".to_string(),
            Self::ExistingUnclassified => "Existing file quality is unknown".to_string(),
            Self::ExistingSourceUnsure => {
                "Existing file's source is not known, so it may already be a BluRay".to_string()
            }
            Self::ExistingResolutionUnread => {
                "Existing file's resolution could not be read, so it may already be as good"
                    .to_string()
            }
            Self::BluRayNotStated => "The release does not say it is a BluRay".to_string(),
            Self::ResolutionFellShort => {
                "An earlier release named this resolution and turned out to be lower".to_string()
            }
            Self::Pinned => "Existing file is pinned".to_string(),
            Self::SpanNotCovered => {
                "Existing file holds episodes this release does not cover".to_string()
            }
            Self::SeasonUnclear => {
                "Existing file may not be this series' episode".to_string()
            }
            Self::FileNotSeen => {
                "Episode is already downloaded, but its file can't be seen now".to_string()
            }
            Self::BdmvCrossing => {
                "Existing file is not a BDMV release; BDMV upgrades are manual only".to_string()
            }
            Self::LowerQuality => "Existing file is higher quality".to_string(),
            Self::CutoffMet => "Existing file meets the quality cutoff".to_string(),
            Self::AboveResolutionCeiling => {
                "Release is above the cutoff and preferred resolution".to_string()
            }
            Self::RevisionUpgradesDisabled => "Revision upgrades are disabled".to_string(),
            Self::RevisionGroupUnknown => {
                "Release group is unknown; a revision must come from the group that made the file"
                    .to_string()
            }
            Self::RevisionGroupMismatch => "Revision is from a different release group".to_string(),
            Self::RevisionForOldFile => {
                format!("Revision for a file older than {PROPER_MAX_AGE_DAYS} days")
            }
            Self::LowerRevision => "Existing file is a newer revision".to_string(),
            Self::FormatScoreNotHigher => {
                "Custom Format score does not improve on the existing file".to_string()
            }
            Self::FormatCutoffMet => "Existing file meets the Custom Format cutoff".to_string(),
            Self::FormatIncrementNotMet => {
                "Custom Format score gain is below the minimum increment".to_string()
            }
            Self::FormatScoreUnknown => "Existing file has no release record to score".to_string(),
        }
    }

    /// Whether other settings ([`upgrade_settings_fingerprint`]) could
    /// have let the same release replace the same file. `false` is a
    /// refusal the release and the file settle between them.
    pub fn rests_on_settings(self) -> bool {
        match self {
            Self::SameRelease
            | Self::ExistingUnclassified
            | Self::ExistingResolutionUnread
            | Self::SpanNotCovered
            | Self::SeasonUnclear
            | Self::FileNotSeen
            | Self::BdmvCrossing
            | Self::LowerQuality
            | Self::Downloading
            | Self::ResolutionFellShort
            | Self::FormatScoreUnknown => false,
            // The two guesses are not asked about a revision, which the
            // Propers setting makes of the same pair.
            Self::ExistingSourceUnsure
            | Self::BluRayNotStated
            | Self::SeriesUpgradesOff
            | Self::Pinned
            | Self::CutoffMet
            | Self::AboveResolutionCeiling
            | Self::RevisionUpgradesDisabled
            | Self::RevisionGroupUnknown
            | Self::RevisionGroupMismatch
            | Self::RevisionForOldFile
            | Self::LowerRevision
            | Self::FormatScoreNotHigher
            | Self::FormatCutoffMet
            | Self::FormatIncrementNotMet
            | Self::PrivateTracker => true,
        }
    }

    /// Whether the refusal is about this release, or ones like it, alone, so
    /// a search asks about the one ranked behind it. A search ranks by what
    /// the titles suggest, so these come out on top and would hide a real
    /// upgrade.
    pub fn tries_the_next(self) -> bool {
        matches!(
            self,
            Self::SameRelease
                | Self::ExistingSourceUnsure
                | Self::ExistingResolutionUnread
                | Self::BluRayNotStated
                | Self::ResolutionFellShort
        )
    }
}

impl std::fmt::Display for UpgradeRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

/// Decide whether `candidate` may replace `existing`.
///
/// The order is Sonarr's, read through `UpgradeDiskSpecification`:
///
/// 1. A file the classifier could not place is never replaced
///    automatically.
/// 2. Higher quality: allowed while the file is below the cutoff, the
///    candidate is not a BDMV crossing and its resolution is not past
///    [`UpgradePolicy::resolution_ceiling`]; rejected as "cutoff met"
///    otherwise, even when the Custom Format cutoff is unmet (only a
///    same-quality release can satisfy that one).
/// 3. Lower quality: rejected, except that a file past the ceiling which
///    Ryokan chose gives way to a release known to reach the cutoff, when the
///    file's own source does not ([`UpgradePolicy::below_cutoff`]).
/// 4. Same quality, newer revision (with the proper policy on):
///    allowed when it comes from the same release group as the file,
///    the policy permits upgrades, and, through RSS, the file is not
///    older than [`PROPER_MAX_AGE_DAYS`]. The revision bypasses both
///    cutoffs.
/// 5. Same quality, older revision: rejected.
/// 6. Same quality: the Custom Format score has to be higher, below
///    the format cutoff on the existing side, and higher by at least
///    the configured increment.
///
/// Before any of it, a release is never an upgrade of the file it produced:
/// the import reads the file itself and can store less than the title
/// suggested, and the release would be taken again for good. Afterwards, an
/// upgrade by quality or score has to rest on what is known, not on a guess
/// ([`source_too_unsure`], [`better_by_unread_resolution`],
/// [`bluray_by_guess`]).
///
/// Last, once a release that named the same resolution had less
/// ([`FellShort`]), the others are taken to have no more. Every `1080p` web
/// release of a show streamed at 900p is one, and each would be downloaded in
/// turn, only to be refused at import.
///
/// `from_rss` turns on the age window. `existing.age_days` of `None`
/// never trips it.
pub fn judge_upgrade(
    policy: &UpgradePolicy,
    existing: &ExistingFile<'_>,
    candidate: &UpgradeCandidate<'_>,
    from_rss: bool,
) -> Result<UpgradeKind, UpgradeRejection> {
    let kind = judge_as_named(policy, existing, candidate, from_rss)?;
    let named = candidate.classification.resolution;
    let last_had = existing
        .fell_short
        .iter()
        .filter(|past| past.named == named)
        .map(|past| past.measured)
        .max_by_key(|measured| measured.rank());
    if kind == UpgradeKind::Quality
        && let Some(resolution) = last_had
    {
        let as_the_last_one = ClassificationResult {
            resolution,
            ..candidate.classification.clone()
        };
        let candidate = UpgradeCandidate {
            classification: &as_the_last_one,
            ..*candidate
        };
        // A better score is not enough: it may count the resolution.
        if !matches!(
            judge_as_named(policy, existing, &candidate, from_rss),
            Ok(UpgradeKind::Quality | UpgradeKind::Revision)
        ) {
            return Err(UpgradeRejection::ResolutionFellShort);
        }
    }
    Ok(kind)
}

/// [`judge_upgrade`], with the release taken to be what it says it is.
fn judge_as_named(
    policy: &UpgradePolicy,
    existing: &ExistingFile<'_>,
    candidate: &UpgradeCandidate<'_>,
    from_rss: bool,
) -> Result<UpgradeKind, UpgradeRejection> {
    if is_same_release(existing.release_title, candidate.title) {
        return Err(UpgradeRejection::SameRelease);
    }
    let kind = compare(policy, existing, candidate, from_rss)?;
    // A revision is its own group's fix of the same release, and more
    // resolution is an improvement whatever the source. One that could not
    // be read ranks lowest, but is not known to be lower.
    let resolution = existing.classification.resolution;
    let not_lower = resolution == Resolution::Unknown
        || resolution.rank() >= candidate.classification.resolution.rank();
    if kind != UpgradeKind::Revision && not_lower {
        if source_too_unsure(existing, candidate) {
            return Err(UpgradeRejection::ExistingSourceUnsure);
        }
        if better_by_unread_resolution(existing, candidate) {
            return Err(UpgradeRejection::ExistingResolutionUnread);
        }
        if bluray_by_guess(existing, candidate) {
            return Err(UpgradeRejection::BluRayNotStated);
        }
    }
    Ok(kind)
}

/// [`judge_upgrade`]'s numbered rules.
fn compare(
    policy: &UpgradePolicy,
    existing: &ExistingFile<'_>,
    candidate: &UpgradeCandidate<'_>,
    from_rss: bool,
) -> Result<UpgradeKind, UpgradeRejection> {
    let existing_cls = existing.classification;
    let candidate_cls = candidate.classification;
    if existing_cls.source == Source::Unknown && existing_cls.resolution == Resolution::Unknown {
        return Err(UpgradeRejection::ExistingUnclassified);
    }
    let existing_rank = existing_cls.rank();
    let candidate_rank = candidate_cls.rank();
    let below_cutoff = policy.below_cutoff(existing_cls, existing.picked_by_ryokan);
    match candidate_rank.cmp(&existing_rank) {
        std::cmp::Ordering::Greater => {
            // The rank is higher, so the only thing `is_valid_upgrade`
            // can still refuse is the BDMV crossing.
            if !super::is_valid_upgrade(existing_cls, candidate_cls) {
                return Err(UpgradeRejection::BdmvCrossing);
            }
            if !below_cutoff {
                Err(UpgradeRejection::CutoffMet)
            } else if policy.past_ceiling(candidate_cls) {
                Err(UpgradeRejection::AboveResolutionCeiling)
            } else {
                Ok(UpgradeKind::Quality)
            }
        }
        std::cmp::Ordering::Less => {
            // Below the cutoff and yet the higher rank: past the ceiling.
            if !(below_cutoff && policy.reaches_cutoff(candidate_cls)) {
                Err(UpgradeRejection::LowerQuality)
            } else if candidate_cls.is_bdmv && !existing_cls.is_bdmv {
                Err(UpgradeRejection::BdmvCrossing)
            } else {
                Ok(UpgradeKind::Quality)
            }
        }
        std::cmp::Ordering::Equal => {
            let prefer = policy.propers.prefers_revisions();
            if prefer && candidate.revision.is_newer_than(existing.revision) {
                if policy.propers == ProperPolicy::DoNotUpgrade {
                    return Err(UpgradeRejection::RevisionUpgradesDisabled);
                }
                let existing_group = existing.release_group.trim();
                let candidate_group = candidate.release_group.trim();
                if existing_group.is_empty() || candidate_group.is_empty() {
                    return Err(UpgradeRejection::RevisionGroupUnknown);
                }
                if !existing_group.eq_ignore_ascii_case(candidate_group) {
                    return Err(UpgradeRejection::RevisionGroupMismatch);
                }
                if from_rss && existing.age_days.is_some_and(|d| d > PROPER_MAX_AGE_DAYS) {
                    return Err(UpgradeRejection::RevisionForOldFile);
                }
                return Ok(UpgradeKind::Revision);
            }
            if prefer && existing.revision.is_newer_than(candidate.revision) {
                return Err(UpgradeRejection::LowerRevision);
            }
            let Some(existing_score) = existing.cf_score else {
                return Err(UpgradeRejection::FormatScoreUnknown);
            };
            if candidate.cf_score <= existing_score {
                return Err(UpgradeRejection::FormatScoreNotHigher);
            }
            if existing_score >= policy.format_cutoff_score {
                return Err(UpgradeRejection::FormatCutoffMet);
            }
            if candidate.cf_score < existing_score.saturating_add(policy.format_increment) {
                return Err(UpgradeRejection::FormatIncrementNotMet);
            }
            Ok(UpgradeKind::FormatScore)
        }
    }
}

/// Whether too little is known about the file's source for `candidate` to be
/// an improvement on it, when the file's resolution is the same or could not
/// be read. Libraries hold BluRay encodes named `Show - 02.mkv` with AAC
/// audio, which read as WEB or as nothing, and each web release of the
/// episode would replace one.
///
/// - Source unknown: no such release replaces the file.
/// - WEB by guess alone, on a file known only by its own name: a release
///   that states it is a BluRay does, unless the resolution is unknown too
///   (no ffprobe, or a file it cannot read): then nothing is known of the
///   file. A grabbed release's title was read with everything its page
///   said, so a guess on one stands.
fn source_too_unsure(existing: &ExistingFile<'_>, candidate: &UpgradeCandidate<'_>) -> bool {
    let (file, release) = (existing.classification, candidate.classification);
    match file.source {
        Source::Unknown => true,
        Source::Web => {
            !existing.names_a_release()
                && file.source_is_a_guess()
                && (file.resolution == Resolution::Unknown
                    || release.source != Source::BluRay
                    || release.source_is_a_guess())
        }
        _ => false,
    }
}

/// Whether only a resolution that could not be read makes `candidate` the
/// better one. `Show - 02 [BD].mkv` with no ffprobe to ask ranks below every
/// web release that names its resolution. A better source still replaces it.
fn better_by_unread_resolution(
    existing: &ExistingFile<'_>,
    candidate: &UpgradeCandidate<'_>,
) -> bool {
    let (file, release) = (existing.classification, candidate.classification);
    file.resolution == Resolution::Unknown
        && release.resolution != Resolution::Unknown
        && source_rank(release) <= source_rank(file)
}

/// Whether `candidate` is a BluRay by guess alone, and no improvement if the
/// guess is wrong, on a file not known to be of a lower resolution.
/// "Finished a year ago, and a batch" is all that makes
/// `Show (1-24) [1080p][Batch]` one, and web batches are named like that too.
/// Over HDTV or DVD a web batch is better as well.
fn bluray_by_guess(existing: &ExistingFile<'_>, candidate: &UpgradeCandidate<'_>) -> bool {
    candidate.classification.source == Source::BluRay
        && candidate.classification.source_is_a_guess()
        && matches!(
            existing.classification.source,
            Source::Unknown | Source::Web | Source::BluRay
        )
}

/// Whether a file's record names the release `title`. A single file's
/// release is listed with its extension or without.
fn is_same_release(record: &str, title: &str) -> bool {
    let name = |s: &str| {
        without_video_extension(s)
            .unwrap_or(s)
            .trim()
            .to_lowercase()
    };
    let record = name(record);
    !record.is_empty() && record == name(title)
}

/// Same quality, newer revision, no group or age rule. The
/// manual-import preview's would-replace check, where the user sees
/// the outcome before anything moves.
pub fn is_revision_upgrade(
    existing: &ClassificationResult,
    existing_title: &str,
    incoming: &ClassificationResult,
    incoming_title: &str,
) -> bool {
    existing.rank() == incoming.rank()
        && crate::services::media::parse_release_revision(incoming_title).is_newer_than(
            crate::services::media::parse_release_revision(existing_title),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::source::{
        DecisionRule, Origin, SourceEvidence, WebKind, aggregate, classify_release_sync,
    };

    fn cls(source: Source, res: Resolution, is_remux: bool, is_bdmv: bool) -> ClassificationResult {
        ClassificationResult {
            source,
            resolution: res,
            is_remux,
            web_kind: WebKind::Unknown,
            is_bdmv,
            confidence: 1.0,
            needs_review: false,
            evidence: vec![SourceEvidence::new(source, 0.95, Origin::Filename, "title")],
            decision_rule: DecisionRule::Empty,
        }
    }

    fn rev(version: u32) -> ReleaseRevision {
        ReleaseRevision {
            version,
            repack: false,
        }
    }

    fn policy(cutoff: ClassificationResult) -> UpgradePolicy {
        UpgradePolicy {
            resolution_ceiling: cutoff.resolution,
            cutoff,
            propers: ProperPolicy::PreferAndUpgrade,
            format_cutoff_score: 0,
            format_increment: 1,
        }
    }

    fn bd1080() -> ClassificationResult {
        cls(Source::BluRay, Resolution::R1080p, false, false)
    }

    fn web1080() -> ClassificationResult {
        cls(Source::Web, Resolution::R1080p, false, false)
    }

    fn existing<'a>(c: &'a ClassificationResult, version: u32, group: &'a str) -> ExistingFile<'a> {
        ExistingFile {
            classification: c,
            release_title: "",
            revision: rev(version),
            release_group: group,
            cf_score: Some(0),
            age_days: Some(1),
            picked_by_ryokan: false,
            fell_short: &[],
        }
    }

    fn candidate<'a>(
        c: &'a ClassificationResult,
        version: u32,
        group: &'a str,
    ) -> UpgradeCandidate<'a> {
        UpgradeCandidate {
            classification: c,
            title: "",
            revision: rev(version),
            release_group: group,
            cf_score: 0,
        }
    }

    #[test]
    fn quality_upgrade_below_cutoff_is_allowed() {
        let p = policy(bd1080());
        let (e, c) = (web1080(), bd1080());
        assert_eq!(
            judge_upgrade(&p, &existing(&e, 1, "A"), &candidate(&c, 1, "B"), false),
            Ok(UpgradeKind::Quality)
        );
    }

    #[test]
    fn quality_upgrade_at_cutoff_is_cutoff_met() {
        // Cutoff WEB-1080p, file WEB-1080p, candidate BD-1080p: Sonarr's
        // "existing file meets quality cutoff".
        let p = policy(web1080());
        let (e, c) = (web1080(), bd1080());
        assert_eq!(
            judge_upgrade(&p, &existing(&e, 1, "A"), &candidate(&c, 1, "B"), false),
            Err(UpgradeRejection::CutoffMet)
        );
    }

    fn web2160() -> ClassificationResult {
        cls(Source::Web, Resolution::R2160p, false, false)
    }

    #[test]
    fn a_release_above_the_cutoff_and_preferred_resolution_is_no_upgrade() {
        // `[Doomdos] ... [2160p IQ WEB-DL]` with the default settings, over
        // Erai-raws' WEB 1080p and over an older 720p file.
        let default = UpgradePolicy::from_config(&Config::default());
        assert_eq!(default.cutoff.rank(), bd1080().rank());
        assert_eq!(default.resolution_ceiling, Resolution::R1080p);
        let uhd_bd = cls(Source::BluRay, Resolution::R2160p, false, false);
        for on_disk in [
            web1080(),
            cls(Source::Web, Resolution::R720p, false, false),
            cls(Source::Dvd, Resolution::R480p, false, false),
        ] {
            for offered in [web2160(), uhd_bd.clone()] {
                assert_eq!(
                    judge_upgrade(
                        &default,
                        &existing(&on_disk, 1, "A"),
                        &candidate(&offered, 1, "B"),
                        true
                    ),
                    Err(UpgradeRejection::AboveResolutionCeiling),
                    "{} over {}",
                    offered.label(),
                    on_disk.label()
                );
            }
        }
    }

    #[test]
    fn a_2160p_release_is_an_upgrade_when_the_settings_name_2160p() {
        for (cutoff, preferred) in [("2160", "1080"), ("1080", "2160"), ("", "1080")] {
            let p = UpgradePolicy::from_config(&Config {
                cutoff_resolution: cutoff.into(),
                preferred_resolution: preferred.into(),
                ..Config::default()
            });
            assert!(!p.past_ceiling(&web2160()), "{cutoff} / {preferred}");
        }
        let p = UpgradePolicy::from_config(&Config {
            preferred_resolution: "2160".into(),
            ..Config::default()
        });
        let (e, c) = (web1080(), web2160());
        assert_eq!(
            judge_upgrade(&p, &existing(&e, 1, "A"), &candidate(&c, 1, "B"), true),
            Ok(UpgradeKind::Quality)
        );
        // Asked for, the 2160p file is not past anything: a 1080p BluRay
        // doesn't replace it.
        let mut file = existing(&c, 1, "B");
        file.picked_by_ryokan = true;
        assert_eq!(
            judge_upgrade(&p, &file, &candidate(&bd1080(), 1, "C"), true),
            Err(UpgradeRejection::LowerQuality)
        );
    }

    #[test]
    fn the_cutoff_replaces_a_file_above_it_only_when_ryokan_chose_that_file() {
        let p = policy(bd1080());
        let e = web2160();
        let bd = bd1080();
        let remux = cls(Source::BluRay, Resolution::R1080p, true, false);
        let mut ours = existing(&e, 1, "Doomdos");
        ours.picked_by_ryokan = true;
        for reaches in [&bd, &remux] {
            assert_eq!(
                judge_upgrade(&p, &ours, &candidate(reaches, 1, "B"), true),
                Ok(UpgradeKind::Quality),
                "{}",
                reaches.label()
            );
        }
        // Nothing short of the cutoff does, nor another 2160p release, nor
        // a disc image.
        let bd720 = cls(Source::BluRay, Resolution::R720p, false, false);
        let bdmv = cls(Source::BluRay, Resolution::R1080p, false, true);
        let bd2160 = cls(Source::BluRay, Resolution::R2160p, false, false);
        for (offered, why) in [
            (web1080(), UpgradeRejection::LowerQuality),
            (bd720, UpgradeRejection::LowerQuality),
            (bdmv, UpgradeRejection::BdmvCrossing),
            (bd2160, UpgradeRejection::AboveResolutionCeiling),
        ] {
            assert_eq!(
                judge_upgrade(&p, &ours, &candidate(&offered, 1, "B"), true),
                Err(why),
                "{}",
                offered.label()
            );
        }
        // A person's 2160p file stays, and so does one of unknown origin.
        assert_eq!(
            judge_upgrade(
                &p,
                &existing(&e, 1, "Doomdos"),
                &candidate(&bd, 1, "B"),
                true
            ),
            Err(UpgradeRejection::LowerQuality)
        );
        // Once the BluRay is there, the 2160p release doesn't come back.
        assert_eq!(
            judge_upgrade(
                &p,
                &existing(&bd, 1, "B"),
                &candidate(&e, 1, "Doomdos"),
                true
            ),
            Err(UpgradeRejection::CutoffMet)
        );
    }

    #[test]
    fn only_a_release_that_names_its_source_replaces_a_file_above_the_cutoff() {
        let p = policy(bd1080());
        let e = web2160();
        let mut ours = existing(&e, 1, "A");
        ours.picked_by_ryokan = true;
        let verdict = |evidence: &[(Source, f32, Origin)]| {
            let evidence: Vec<SourceEvidence> = evidence
                .iter()
                .map(|(source, mass, origin)| SourceEvidence::new(*source, *mass, *origin, ""))
                .collect();
            let mut offered = crate::services::source::aggregate(&evidence);
            offered.resolution = Resolution::R1080p;
            assert_eq!(offered.rank(), bd1080().rank(), "{evidence:?}");
            judge_upgrade(&p, &ours, &candidate(&offered, 1, "B"), true)
        };
        let age = (Source::BluRay, 0.65, Origin::Temporal);
        let folder = (Source::BluRay, 0.80, Origin::Dir);
        for known in [
            (Source::BluRay, 0.95, Origin::Filename),
            (Source::BluRay, 0.95, Origin::Group),
            (Source::BluRay, 0.85, Origin::Description),
            (Source::BluRay, 0.90, Origin::Ffprobe),
        ] {
            assert_eq!(verdict(&[known]), Ok(UpgradeKind::Quality), "{known:?}");
            assert_eq!(verdict(&[known, age, folder]), Ok(UpgradeKind::Quality));
        }
        let opus_pack = [age, folder];
        // The tracks say web, outvoted by the age and the folder.
        let web_tracks = (Source::Web, 0.80, Origin::Ffprobe);
        let web_pack = [age, folder, web_tracks];
        // A web release's page that links to the group's BluRay ones.
        let mention = [age, (Source::BluRay, 0.70, Origin::Description)];
        // BluRay in the title, web by its group: flagged for review.
        let disputed = [
            (Source::BluRay, 0.95, Origin::Filename),
            (Source::Web, 0.95, Origin::Group),
        ];
        for unknown in [
            &opus_pack[..1],
            &opus_pack[1..],
            &opus_pack,
            &web_pack,
            &mention,
            &disputed,
        ] {
            assert_eq!(
                verdict(unknown),
                Err(UpgradeRejection::LowerQuality),
                "{unknown:?}"
            );
        }
        // The age still counts where a web release would be better as well.
        let by_age = crate::services::source::aggregate(&[SourceEvidence::new(
            Source::BluRay,
            0.65,
            Origin::Temporal,
            "",
        )]);
        let by_age = ClassificationResult {
            resolution: Resolution::R1080p,
            ..by_age
        };
        for (e, answer) in [
            (
                cls(Source::Web, Resolution::R720p, false, false),
                Ok(UpgradeKind::Quality),
            ),
            (web1080(), Err(UpgradeRejection::BluRayNotStated)),
        ] {
            assert_eq!(
                judge_upgrade(&p, &existing(&e, 1, "A"), &candidate(&by_age, 1, "B"), true),
                answer
            );
        }
    }

    #[test]
    fn a_file_above_the_cutoff_with_the_cutoffs_source_has_met_it() {
        // Cutoff WEB 1080p: a 2160p web file Ryokan chose is not swapped
        // for a smaller one of the same kind, nor for a BluRay.
        let p = policy(web1080());
        let e = web2160();
        let mut file = existing(&e, 1, "A");
        file.picked_by_ryokan = true;
        assert!(!p.below_cutoff(&e, true));
        for offered in [web1080(), bd1080()] {
            assert_eq!(
                judge_upgrade(&p, &file, &candidate(&offered, 1, "B"), true),
                Err(UpgradeRejection::LowerQuality)
            );
        }
        // One whose source nobody could read is left alone too.
        let unread = cls(Source::Unknown, Resolution::R2160p, false, false);
        assert!(!policy(bd1080()).below_cutoff(&unread, true));
    }

    #[test]
    fn another_groups_web_kind_is_no_quality_upgrade() {
        // SubsPlease's title carries no web token, Erai-raws' says WEBRip and
        // Yameii's (the English dub) WEB-DL: one stream, one quality. The
        // Custom Format score decides, and these gain nothing by it.
        let mut p = policy(bd1080());
        p.format_cutoff_score = 1000;
        let kinds = [WebKind::Unknown, WebKind::WebRip, WebKind::WebDl];
        for on_disk in kinds {
            for offered in kinds {
                let (mut e, mut c) = (web1080(), web1080());
                e.web_kind = on_disk;
                c.web_kind = offered;
                let mut file = existing(&e, 1, "SubsPlease");
                file.cf_score = Some(500);
                let mut release = candidate(&c, 1, "Erai-raws");
                release.cf_score = 300;
                assert_eq!(
                    judge_upgrade(&p, &file, &release, true),
                    Err(UpgradeRejection::FormatScoreNotHigher),
                    "{offered:?} over {on_disk:?}"
                );
                // A better score still takes it, whichever way round.
                release.cf_score = 600;
                assert_eq!(
                    judge_upgrade(&p, &file, &release, true),
                    Ok(UpgradeKind::FormatScore),
                    "{offered:?} over {on_disk:?}"
                );
            }
        }
    }

    #[test]
    fn a_v2_with_another_web_token_is_still_a_revision() {
        let p = policy(bd1080());
        let (mut e, mut c) = (web1080(), web1080());
        e.web_kind = WebKind::WebDl;
        c.web_kind = WebKind::WebRip;
        assert_eq!(
            judge_upgrade(&p, &existing(&e, 1, "G"), &candidate(&c, 2, "G"), true),
            Ok(UpgradeKind::Revision)
        );
    }

    #[test]
    fn lower_quality_is_rejected_even_as_a_revision() {
        let p = policy(bd1080());
        let (e, c) = (bd1080(), web1080());
        assert_eq!(
            judge_upgrade(&p, &existing(&e, 1, "A"), &candidate(&c, 2, "A"), false),
            Err(UpgradeRejection::LowerQuality)
        );
    }

    #[test]
    fn bdmv_crossing_stays_blocked() {
        let p = policy(cls(Source::BluRay, Resolution::R1080p, false, true));
        let e = cls(Source::BluRay, Resolution::R1080p, true, false);
        let c = cls(Source::BluRay, Resolution::R1080p, false, true);
        assert_eq!(
            judge_upgrade(&p, &existing(&e, 1, "A"), &candidate(&c, 1, "A"), false),
            Err(UpgradeRejection::BdmvCrossing)
        );
    }

    #[test]
    fn revision_from_same_group_upgrades_past_the_cutoff() {
        // File already meets the cutoff; a v2 from the same group still
        // replaces it (Sonarr: a revision upgrade bypasses cutoff-met).
        let p = policy(web1080());
        let (e, c) = (web1080(), web1080());
        assert_eq!(
            judge_upgrade(
                &p,
                &existing(&e, 1, "SubsPlease"),
                &candidate(&c, 2, "subsplease"),
                true
            ),
            Ok(UpgradeKind::Revision)
        );
    }

    #[test]
    fn revision_from_another_group_is_rejected() {
        let p = policy(web1080());
        let (e, c) = (web1080(), web1080());
        assert_eq!(
            judge_upgrade(
                &p,
                &existing(&e, 1, "SubsPlease"),
                &candidate(&c, 2, "Erai-raws"),
                true
            ),
            Err(UpgradeRejection::RevisionGroupMismatch)
        );
    }

    #[test]
    fn revision_with_unknown_group_on_either_side_is_rejected() {
        let p = policy(web1080());
        let (e, c) = (web1080(), web1080());
        assert_eq!(
            judge_upgrade(
                &p,
                &existing(&e, 1, ""),
                &candidate(&c, 2, "SubsPlease"),
                true
            ),
            Err(UpgradeRejection::RevisionGroupUnknown)
        );
        assert_eq!(
            judge_upgrade(
                &p,
                &existing(&e, 1, "SubsPlease"),
                &candidate(&c, 2, " "),
                true
            ),
            Err(UpgradeRejection::RevisionGroupUnknown)
        );
    }

    #[test]
    fn rss_revision_for_an_old_file_is_rejected_but_a_search_takes_it() {
        let p = policy(web1080());
        let (e, c) = (web1080(), web1080());
        let mut old = existing(&e, 1, "G");
        old.age_days = Some(PROPER_MAX_AGE_DAYS + 1);
        assert_eq!(
            judge_upgrade(&p, &old, &candidate(&c, 2, "G"), true),
            Err(UpgradeRejection::RevisionForOldFile)
        );
        assert_eq!(
            judge_upgrade(&p, &old, &candidate(&c, 2, "G"), false),
            Ok(UpgradeKind::Revision)
        );
        // Exactly seven days is still inside the window.
        old.age_days = Some(PROPER_MAX_AGE_DAYS);
        assert_eq!(
            judge_upgrade(&p, &old, &candidate(&c, 2, "G"), true),
            Ok(UpgradeKind::Revision)
        );
    }

    #[test]
    fn do_not_upgrade_policy_scores_but_never_replaces() {
        let mut p = policy(web1080());
        p.propers = ProperPolicy::DoNotUpgrade;
        let (e, c) = (web1080(), web1080());
        assert_eq!(
            judge_upgrade(&p, &existing(&e, 1, "G"), &candidate(&c, 2, "G"), false),
            Err(UpgradeRejection::RevisionUpgradesDisabled)
        );
    }

    #[test]
    fn do_not_prefer_policy_ignores_revisions_both_ways() {
        let mut p = policy(web1080());
        p.propers = ProperPolicy::DoNotPrefer;
        let (e, c) = (web1080(), web1080());
        // A v2 is not an upgrade ...
        assert_eq!(
            judge_upgrade(&p, &existing(&e, 1, "G"), &candidate(&c, 2, "G"), false),
            Err(UpgradeRejection::FormatScoreNotHigher)
        );
        // ... and a v1 after a v2 is not rejected as a downgrade; it
        // falls through to the score compare like any same-quality file.
        let mut better = candidate(&c, 1, "G");
        better.cf_score = 50;
        let mut on_disk = existing(&e, 2, "G");
        on_disk.cf_score = Some(10);
        p.format_cutoff_score = 100;
        assert_eq!(
            judge_upgrade(&p, &on_disk, &better, false),
            Ok(UpgradeKind::FormatScore)
        );
    }

    #[test]
    fn older_revision_is_a_downgrade() {
        let p = policy(web1080());
        let (e, c) = (web1080(), web1080());
        assert_eq!(
            judge_upgrade(&p, &existing(&e, 2, "G"), &candidate(&c, 1, "G"), false),
            Err(UpgradeRejection::LowerRevision)
        );
    }

    #[test]
    fn format_score_upgrade_needs_higher_score_below_cutoff_and_the_increment() {
        let mut p = policy(web1080());
        p.format_cutoff_score = 100;
        p.format_increment = 20;
        let (e, c) = (web1080(), web1080());
        let mut on_disk = existing(&e, 1, "A");
        on_disk.cf_score = Some(10);
        let mut cand = candidate(&c, 1, "B");
        // Equal score: not higher.
        cand.cf_score = 10;
        assert_eq!(
            judge_upgrade(&p, &on_disk, &cand, false),
            Err(UpgradeRejection::FormatScoreNotHigher)
        );
        // Higher but under the increment.
        cand.cf_score = 25;
        assert_eq!(
            judge_upgrade(&p, &on_disk, &cand, false),
            Err(UpgradeRejection::FormatIncrementNotMet)
        );
        cand.cf_score = 30;
        assert_eq!(
            judge_upgrade(&p, &on_disk, &cand, false),
            Ok(UpgradeKind::FormatScore)
        );
        // Existing at the format cutoff: no score upgrade at all.
        on_disk.cf_score = Some(100);
        cand.cf_score = 500;
        assert_eq!(
            judge_upgrade(&p, &on_disk, &cand, false),
            Err(UpgradeRejection::FormatCutoffMet)
        );
    }

    #[test]
    fn default_format_cutoff_of_zero_means_no_score_upgrades_for_a_clean_file() {
        // Sonarr's default CutoffFormatScore is 0: a file scoring 0
        // already meets it. A negative score is below it and can be
        // replaced by a better one.
        let p = policy(web1080());
        let (e, c) = (web1080(), web1080());
        let mut on_disk = existing(&e, 1, "A");
        let mut cand = candidate(&c, 1, "B");
        cand.cf_score = 100;
        assert_eq!(
            judge_upgrade(&p, &on_disk, &cand, false),
            Err(UpgradeRejection::FormatCutoffMet)
        );
        on_disk.cf_score = Some(-50);
        cand.cf_score = 0;
        assert_eq!(
            judge_upgrade(&p, &on_disk, &cand, false),
            Ok(UpgradeKind::FormatScore)
        );
    }

    #[test]
    fn a_file_with_no_release_record_takes_no_score_upgrade() {
        let p = policy(web1080());
        let (e, c) = (web1080(), web1080());
        let mut on_disk = existing(&e, 1, "A");
        on_disk.cf_score = None;
        let mut cand = candidate(&c, 1, "B");
        cand.cf_score = 500;
        assert_eq!(
            judge_upgrade(&p, &on_disk, &cand, false),
            Err(UpgradeRejection::FormatScoreUnknown)
        );
        // Quality still replaces it.
        let bd = bd1080();
        assert_eq!(
            judge_upgrade(&policy(bd1080()), &on_disk, &candidate(&bd, 1, "B"), false),
            Ok(UpgradeKind::Quality)
        );
    }

    #[test]
    fn old_file_message_names_the_window() {
        assert!(
            UpgradeRejection::RevisionForOldFile
                .message()
                .contains(&PROPER_MAX_AGE_DAYS.to_string())
        );
    }

    #[test]
    fn unclassified_existing_is_never_replaced() {
        let p = policy(web1080());
        let e = ClassificationResult::unknown();
        let c = bd1080();
        assert_eq!(
            judge_upgrade(&p, &existing(&e, 1, "A"), &candidate(&c, 1, "B"), false),
            Err(UpgradeRejection::ExistingUnclassified)
        );
    }

    /// BluRay encodes as Anime Time names them, in batches whose own titles
    /// say `[BD]`: the first has Opus audio, the second AAC.
    const BD_FILE_OPUS: &str = "Jujutsu Kaisen - S03E03 - About The Culling Game.mkv";
    const BD_FILE_AAC: &str = "[Anime Time] Frieren Beyond Journey's End - 02.mkv";

    /// What a scan reads off a 1080p HEVC file's name and its streams.
    fn scanned(name: &str, streams: &[SourceEvidence]) -> ClassificationResult {
        let mut evidence = classify_release_sync(name, None).evidence;
        evidence.extend_from_slice(streams);
        let mut read = aggregate(&evidence);
        read.resolution = Resolution::R1080p;
        read
    }

    fn aac() -> SourceEvidence {
        SourceEvidence::new(
            Source::Web,
            0.85,
            Origin::Ffprobe,
            "AAC audio without lossless track",
        )
    }

    fn judge_scanned(
        policy: &UpgradePolicy,
        file: &ClassificationResult,
        name: &str,
        release: &str,
    ) -> Result<UpgradeKind, UpgradeRejection> {
        let offered = classify_release_sync(release, None);
        let on_disk = ExistingFile {
            classification: file,
            release_title: name,
            revision: crate::services::media::parse_release_revision(name),
            release_group: &crate::services::release_title::release_fields(name).group,
            cf_score: Some(0),
            age_days: None,
            picked_by_ryokan: false,
            fell_short: &[],
        };
        let release = UpgradeCandidate {
            classification: &offered,
            title: release,
            revision: crate::services::media::parse_release_revision(release),
            release_group: &crate::services::release_title::release_fields(release).group,
            cf_score: 500,
        };
        judge_upgrade(policy, &on_disk, &release, false)
    }

    #[test]
    fn a_resolution_that_did_not_hold_once_is_not_believed_again() {
        use Resolution::*;
        use Source::*;
        let once = |named, measured| vec![FellShort { named, measured }];
        let ceiling = UpgradePolicy {
            resolution_ceiling: R2160p,
            ..policy(cls(BluRay, R1080p, false, false))
        };
        let fell_short = Err(UpgradeRejection::ResolutionFellShort);
        // (the file, the past release, the one offered, the verdict)
        for (file, past, offered, verdict) in [
            (
                (Web, R720p),
                vec![],
                (Web, R1080p),
                Ok(UpgradeKind::Quality),
            ),
            ((Web, R720p), once(R1080p, R720p), (Web, R1080p), fell_short),
            ((Web, R720p), once(R1080p, R480p), (Web, R1080p), fell_short),
            (
                (Web, R720p),
                once(R1080p, R720p),
                (Hdtv, R1080p),
                fell_short,
            ),
            // The import refused the last one for the file's unknown source.
            (
                (Source::Unknown, R720p),
                once(R1080p, R720p),
                (Web, R1080p),
                fell_short,
            ),
            // A better source, or a resolution nobody has tried.
            (
                (Web, R720p),
                once(R1080p, R720p),
                (BluRay, R1080p),
                Ok(UpgradeKind::Quality),
            ),
            (
                (Web, R720p),
                once(R1080p, R720p),
                (Web, R2160p),
                Ok(UpgradeKind::Quality),
            ),
            // The file is now one the release would have improved on.
            (
                (Web, R480p),
                once(R1080p, R720p),
                (Web, R1080p),
                Ok(UpgradeKind::Quality),
            ),
        ] {
            let (e, c) = (
                cls(file.0, file.1, false, false),
                cls(offered.0, offered.1, false, false),
            );
            let on_disk = ExistingFile {
                fell_short: &past,
                ..existing(&e, 1, "A")
            };
            assert_eq!(
                judge_upgrade(&ceiling, &on_disk, &candidate(&c, 1, "B"), false),
                verdict,
                "{file:?} {past:?} {offered:?}"
            );
        }
        assert!(UpgradeRejection::ResolutionFellShort.tries_the_next());

        // The file's own group fixing it is no matter of resolution.
        let (e, c) = (
            cls(Web, R720p, false, false),
            cls(Web, R1080p, false, false),
        );
        let past = once(R1080p, R720p);
        let on_disk = ExistingFile {
            fell_short: &past,
            ..existing(&e, 1, "A")
        };
        let judge = |group| judge_upgrade(&ceiling, &on_disk, &candidate(&c, 2, group), false);
        assert_eq!(judge("A"), Ok(UpgradeKind::Quality));
        assert_eq!(judge("B"), fell_short);
    }

    #[test]
    fn a_file_of_unknown_source_is_not_replaced_at_its_own_resolution() {
        // A Custom Format cutoff no file reaches, so a score counts.
        let mut p = policy(bd1080());
        p.format_cutoff_score = 1000;
        p.resolution_ceiling = Resolution::R2160p;
        let file = scanned(BD_FILE_OPUS, &[]);
        assert_eq!(file.source, Source::Unknown);
        for release in [
            "[Erai-raws] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 03 [1080p CR WEB-DL AVC AAC][MultiSub][93F5CC80]",
            "[Anime Time] Jujutsu Kaisen Season 3 (Episodes 3,4,5 (Fixed),12) [BD] [Dual Audio][1080p][HEVC 10bit x265][OPUS]",
            // No source in the title, a better Custom Format score.
            "[SSA] Jujutsu Kaisen (1-24) [1080p][Batch]",
        ] {
            assert_eq!(
                judge_scanned(&p, &file, BD_FILE_OPUS, release),
                Err(UpgradeRejection::ExistingSourceUnsure),
                "{release}"
            );
        }
        // More resolution is an improvement whatever the source, less is none.
        let release = |res: &str| format!("[GroupB] Jujutsu Kaisen - S03E03 [{res} WEB-DL]");
        assert_eq!(
            judge_scanned(&p, &file, BD_FILE_OPUS, &release("2160p")),
            Ok(UpgradeKind::Quality)
        );
        assert_eq!(
            judge_scanned(&p, &file, BD_FILE_OPUS, &release("720p")),
            Err(UpgradeRejection::LowerQuality)
        );
    }

    #[test]
    fn a_file_that_only_looks_like_web_is_replaced_by_a_stated_bluray_alone() {
        let mut p = policy(bd1080());
        p.format_cutoff_score = 1000;
        let file = scanned(BD_FILE_AAC, &[aac()]);
        assert_eq!(
            (file.source, file.confidence, file.needs_review),
            (Source::Web, 1.0, false)
        );
        assert_eq!(
            judge_scanned(
                &p,
                &file,
                BD_FILE_AAC,
                "[EMBER] Sousou no Frieren S01E02 [1080p] [HEVC WEBRip DDP]"
            ),
            Err(UpgradeRejection::ExistingSourceUnsure)
        );
        assert_eq!(
            judge_scanned(
                &p,
                &file,
                BD_FILE_AAC,
                "[Anime Time] Frieren: Beyond Journey's End (Season 01) [Dual Audio] [BD] [1080p][HEVC 10bit x265][AAC]"
            ),
            Ok(UpgradeKind::Quality)
        );
    }

    #[test]
    fn a_resolution_that_could_not_be_read_is_not_a_lower_one() {
        // No ffprobe, or a file it cannot read: the show's dates alone made
        // this BluRay encode WEB.
        let mut p = policy(bd1080());
        p.resolution_ceiling = Resolution::R2160p;
        let dates = SourceEvidence::new(
            Source::Web,
            0.70,
            Origin::Temporal,
            "finished this year + single episode",
        );
        let mut file = scanned(BD_FILE_OPUS, &[dates]);
        file.resolution = Resolution::Unknown;
        assert_eq!(file.source, Source::Web);
        for release in [
            "[Erai-raws] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 03 [1080p CR WEB-DL AVC AAC][MultiSub][93F5CC80]",
            "[GroupB] Jujutsu Kaisen - S03E03 (480p)",
            // A BluRay, but the file may be a better one.
            "[GroupB] Jujutsu Kaisen - S03E03 [BD 480p]",
            "[GroupB] Jujutsu Kaisen - S03E03 [2160p WEB-DL]",
        ] {
            assert_eq!(
                judge_scanned(&p, &file, BD_FILE_OPUS, release),
                Err(UpgradeRejection::ExistingSourceUnsure),
                "{release}"
            );
        }
        // One whose name states the source is judged as before.
        let name = "[GroupB] Jujutsu Kaisen - S03E03 [WEB-DL].mkv";
        let mut file = scanned(name, &[]);
        file.resolution = Resolution::Unknown;
        assert_eq!(
            judge_scanned(
                &p,
                &file,
                name,
                "[GroupB] Jujutsu Kaisen - S03E03 [BD 1080p]"
            ),
            Ok(UpgradeKind::Quality)
        );
    }

    #[test]
    fn a_stated_source_with_an_unread_resolution_gives_way_only_to_a_better_source() {
        let mut p = policy(bd1080());
        p.resolution_ceiling = Resolution::R2160p;
        const CR: &str = "[Erai-raws] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 03 [1080p CR WEB-DL AVC AAC][MultiSub][93F5CC80]";
        const WEB_4K: &str = "[GroupB] Jujutsu Kaisen - S03E03 [2160p WEB-DL]";
        const BD_720: &str = "[GroupB] Jujutsu Kaisen - S03E03 [BD 720p]";
        const BD_1080: &str = "[GroupB] Jujutsu Kaisen - S03E03 [BD 1080p]";
        const REMUX: &str = "[GroupB] Jujutsu Kaisen - S03E03 [BD Remux 1080p]";
        let unread = Err(UpgradeRejection::ExistingResolutionUnread);
        let better = Ok(UpgradeKind::Quality);
        for (tag, release, verdict) in [
            ("BD", CR, unread),
            ("BD", WEB_4K, unread),
            ("BD", BD_720, unread),
            ("BD", BD_1080, unread),
            ("BD", REMUX, better),
            ("WEB-DL", CR, unread),
            ("WEB-DL", WEB_4K, unread),
            ("WEB-DL", BD_720, better),
            ("WEB-DL", BD_1080, better),
        ] {
            let name = format!("[GroupA] Jujutsu Kaisen - S03E03 [{tag}].mkv");
            let mut file = scanned(&name, &[]);
            file.resolution = Resolution::Unknown;
            assert!(!file.source_is_a_guess(), "{name}");
            assert_eq!(
                judge_scanned(&p, &file, &name, release),
                verdict,
                "{tag}: {release}"
            );
        }
        // A resolution that was read is compared as ever.
        let name = "[GroupA] Jujutsu Kaisen - S03E03 [BD 480p].mkv";
        let mut file = scanned(name, &[]);
        file.resolution = Resolution::R480p;
        assert_eq!(judge_scanned(&p, &file, name, CR), better);
    }

    #[test]
    fn a_file_known_to_be_web_still_takes_a_better_score() {
        let mut p = policy(bd1080());
        p.format_cutoff_score = 1000;
        let release = "[EMBER] Sousou no Frieren S01E02 [1080p] [HEVC WEBRip DDP]";
        // Its own name says so, or the title of the release it came from was
        // read with its page and still only looks like WEB.
        for name in [
            "Sousou no Frieren - S01E02 (WEB 1080p).mkv",
            "[SSA] Sousou no Frieren - 02 [1080p]",
        ] {
            let file = scanned(name, &[aac()]);
            assert_eq!(file.source, Source::Web, "{name}");
            assert_eq!(
                judge_scanned(&p, &file, name, release),
                Ok(UpgradeKind::FormatScore),
                "{name}"
            );
        }
        // A row from before evidence was stored says nothing against it.
        let old_row = web1080();
        assert_eq!(
            judge_scanned(&p, &old_row, BD_FILE_AAC, release),
            Ok(UpgradeKind::FormatScore)
        );
    }

    #[test]
    fn a_groups_revision_of_a_file_of_unsure_source_is_taken() {
        let p = policy(bd1080());
        for (name, streams, v2) in [
            (
                "[SSA] Jujutsu Kaisen - 05 [1080p].mkv",
                vec![],
                "[SSA] Jujutsu Kaisen - 05v2 [1080p]",
            ),
            (
                "[SSA] Jujutsu Kaisen - 05 [1080p][AAC].mkv",
                vec![aac()],
                "[SSA] Jujutsu Kaisen - 05v2 [1080p][AAC]",
            ),
        ] {
            let file = scanned(name, &streams);
            assert!(file.source_is_a_guess(), "{name}");
            assert_eq!(
                judge_scanned(&p, &file, name, v2),
                Ok(UpgradeKind::Revision),
                "{name}"
            );
            let other = v2.replace("[SSA]", "[GroupB]");
            assert_eq!(
                judge_scanned(&p, &file, name, &other),
                Err(UpgradeRejection::RevisionGroupMismatch),
                "{name}"
            );
        }
    }

    /// Real batches of a show that ended in 2021, as a search in 2026 reads
    /// them: no source in the title, so its age makes each a BluRay.
    const SSA_BATCH: &str = "[SSA] Jujutsu Kaisen (1-24) [1080p][Batch]";
    const RIP_TIME_WEB_BATCH: &str = "[Rip Time] Jujutsu kaisen - 1-24 [1080p][Multiple Subtitle]";

    fn old_batch(title: &str, streams: &[SourceEvidence]) -> ClassificationResult {
        let age = crate::services::source_temporal::classify_temporal(
            "FINISHED",
            Some(2020),
            Some(2021),
            true,
            2026,
        );
        let mut evidence = classify_release_sync(title, None).evidence;
        evidence.extend(age);
        evidence.extend_from_slice(streams);
        let mut read = aggregate(&evidence);
        read.resolution = Resolution::R1080p;
        read
    }

    /// `offered` against a file of the SSA batch, which the import read as
    /// `on_disk`.
    fn judge_over_ssa_file(
        on_disk: &ClassificationResult,
        offered: &ClassificationResult,
        title: &str,
    ) -> Result<UpgradeKind, UpgradeRejection> {
        let mut p = policy(bd1080());
        p.format_cutoff_score = 1000;
        let mut file = existing(on_disk, 1, "SSA");
        file.release_title = SSA_BATCH;
        let mut release = candidate(offered, 1, "B");
        release.title = title;
        release.cf_score = 500;
        judge_upgrade(&p, &file, &release, false)
    }

    #[test]
    fn a_release_is_no_upgrade_of_the_file_it_produced() {
        let offered = old_batch(SSA_BATCH, &[]);
        let on_disk = old_batch(SSA_BATCH, &[aac()]);
        assert_eq!(
            (offered.source, on_disk.source),
            (Source::BluRay, Source::Web)
        );
        for listed in [
            SSA_BATCH.to_string(),
            format!(" {} ", SSA_BATCH.to_uppercase()),
            format!("{SSA_BATCH}.mkv"),
        ] {
            assert_eq!(
                judge_over_ssa_file(&on_disk, &offered, &listed),
                Err(UpgradeRejection::SameRelease),
                "{listed}"
            );
        }
        // A file with no record is no release's.
        let web = web1080();
        assert_eq!(
            judge_upgrade(
                &policy(bd1080()),
                &existing(&web, 1, ""),
                &candidate(&bd1080(), 1, ""),
                false
            ),
            Ok(UpgradeKind::Quality)
        );
    }

    #[test]
    fn a_bluray_by_guess_does_not_replace_a_file_of_its_resolution() {
        let guessed = old_batch(RIP_TIME_WEB_BATCH, &[]);
        assert_eq!(guessed.source, Source::BluRay);
        // Over WEB as a better quality, over a BluRay for its score.
        for on_disk in [
            old_batch(SSA_BATCH, &[aac()]),
            web1080(),
            old_batch(SSA_BATCH, &[]),
            bd1080(),
        ] {
            assert_eq!(
                judge_over_ssa_file(&on_disk, &guessed, RIP_TIME_WEB_BATCH),
                Err(UpgradeRejection::BluRayNotStated),
                "{}",
                on_disk.label()
            );
            // Its files decide once they are here.
            let lossless =
                SourceEvidence::new(Source::BluRay, 0.90, Origin::Ffprobe, "flac audio codec");
            assert!(
                judge_over_ssa_file(
                    &on_disk,
                    &old_batch(RIP_TIME_WEB_BATCH, &[lossless]),
                    RIP_TIME_WEB_BATCH
                )
                .is_ok(),
                "{}",
                on_disk.label()
            );
        }
        // Better than these even as WEB.
        for on_disk in [
            cls(Source::Hdtv, Resolution::R1080p, false, false),
            cls(Source::Web, Resolution::R720p, false, false),
        ] {
            assert_eq!(
                judge_over_ssa_file(&on_disk, &guessed, RIP_TIME_WEB_BATCH),
                Ok(UpgradeKind::Quality),
                "{}",
                on_disk.label()
            );
        }
    }

    #[test]
    fn proper_policy_round_trips() {
        for p in [
            ProperPolicy::PreferAndUpgrade,
            ProperPolicy::DoNotUpgrade,
            ProperPolicy::DoNotPrefer,
        ] {
            assert_eq!(ProperPolicy::from_str(p.as_str()), p);
        }
        assert_eq!(
            ProperPolicy::from_str("garbage"),
            ProperPolicy::PreferAndUpgrade
        );
    }

    /// A refusal that does not rest on settings is one under any settings,
    /// Custom Format scores included. The import blocklists such a release
    /// whatever the user changed.
    #[test]
    fn a_refusal_no_setting_decides_stands_under_every_setting() {
        let mut qualities = vec![cls(Source::Unknown, Resolution::Unknown, false, false)];
        for source in [Source::Web, Source::BluRay] {
            for resolution in [Resolution::R720p, Resolution::R1080p] {
                qualities.push(cls(source, resolution, false, false));
            }
        }
        qualities.push(cls(Source::BluRay, Resolution::R1080p, true, false));
        qualities.push(cls(Source::BluRay, Resolution::R1080p, false, true));
        qualities.push(cls(Source::BluRay, Resolution::Unknown, false, false));

        let mut settings = Vec::new();
        for cutoff in &qualities {
            for propers in [
                ProperPolicy::PreferAndUpgrade,
                ProperPolicy::DoNotUpgrade,
                ProperPolicy::DoNotPrefer,
            ] {
                for format_cutoff_score in [0, 1000] {
                    for scores in [(0, 0), (0, 500), (500, 0)] {
                        for resolution_ceiling in [Resolution::Unknown, Resolution::R720p] {
                            let policy = UpgradePolicy {
                                cutoff: cutoff.clone(),
                                resolution_ceiling,
                                propers,
                                format_cutoff_score,
                                format_increment: 1,
                            };
                            settings.push((policy, scores));
                        }
                    }
                }
            }
        }
        let mut stood = 0;
        for on_disk in &qualities {
            for incoming in &qualities {
                for (old, new) in [(1, 1), (1, 2), (2, 1)] {
                    // A file from outside Ryokan has no group and no score.
                    for old_group in ["A", "B", ""] {
                        let verdicts: Vec<_> = settings
                            .iter()
                            .map(|(policy, (old_score, new_score))| {
                                let file = ExistingFile {
                                    cf_score: (!old_group.is_empty()).then_some(*old_score),
                                    ..existing(on_disk, old, old_group)
                                };
                                let release = UpgradeCandidate {
                                    cf_score: *new_score,
                                    ..candidate(incoming, new, "A")
                                };
                                judge_upgrade(policy, &file, &release, false)
                            })
                            .collect();
                        if verdicts
                            .iter()
                            .any(|v| v.is_err_and(|r| !r.rests_on_settings()))
                        {
                            stood += 1;
                            assert!(verdicts.iter().all(Result::is_err), "{verdicts:?}");
                        }
                    }
                }
            }
        }
        assert!(stood > 0);
    }
}
