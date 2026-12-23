//! Post-processing tests, one file per behavioral area.
//!
//! The cross-filesystem tests in `file_ops.rs` use `/dev/shm` as the second
//! filesystem and pass without running where it is the same device.

mod batch_import_live;
mod batch_preflight;
mod batch_search_pack;
mod classify_scan;
mod client_cleanup;
mod cut_short;
mod ended_grab_rows;
mod file_ops;
mod filed_elsewhere;
mod filenames;
mod film_extras;
mod film_in_a_pack;
mod grab_claims_episode;
mod hashless;
mod import_guards;
mod import_places;
mod label_by_hand;
mod library_import_at_once;
mod library_names;
#[cfg(unix)]
mod library_refuses;
#[cfg(unix)]
mod library_use;
#[cfg(unix)]
mod linked_library;
mod lone_video;
mod lost_pick;
mod media_server_files;
mod name_taken;
mod owed_narrowing;
mod own_season;
mod pack_corpus;
mod pack_names;
mod pack_subtitles;
mod restored_files;
mod retire_waits;
mod run_once;
mod sabnzbd_failures;
mod sabnzbd_output;
mod script_at_work;
mod seed_rules;
mod tvdb_tags;
mod unlabeled;
mod unstamped;
#[cfg(unix)]
mod unusable_files;
mod walk_video_files;

/// Serializes every test that takes the production `POST_PROC_LOCK`,
/// directly or through `run_once`. A peer holding it makes `run_once`
/// return early with nothing done, and its assertions fail with no useful
/// signal.
pub(super) static POST_PROC_TEST_SERIALIZER: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));
