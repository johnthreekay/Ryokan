pub mod airing_refresh;
pub mod anilist;
pub mod anime_relations;
pub mod calendar;
pub mod cour_tags;
pub mod crypto;
pub mod datetime;
pub mod download_client;
pub mod external_sync;
pub mod future_seasons;
pub mod http_body;
pub mod indexer_catalog;
pub mod indexers;
pub mod jikan;
pub mod kitsu;
pub mod library_add;
pub mod mal;
pub mod media;
pub mod numbering;
pub mod nyaa;
pub mod oauth_state;
pub mod own_season;
pub mod paths;
pub mod sanitize;
pub mod scoring;
pub mod shutdown;
pub mod theme;
pub mod ticks;

pub mod jellyfin;

pub mod auto_expand;
pub mod auto_search;
pub mod backup;
pub mod grab_commit;
pub mod grab_end;
pub mod grab_narrowing;
pub mod grab_send;
pub mod grab_sweep;
pub mod group_filter;
pub mod health;
pub mod healthcheck;
pub mod identify;
pub mod interactive_search_cache;
pub mod library_link;
pub mod library_root;
pub mod logger;
pub mod manual_import;
pub mod progress;
pub mod quality;
pub mod relative_time;
pub use ::release_title;
pub mod task_registry;

pub mod rss;

pub mod monitoring;

pub mod metadata_sync;
pub mod misgrab;
pub mod redownload;

pub mod artwork;

pub mod html;

pub mod naming;
pub mod nfo;
pub mod notifications;
pub mod plexmatch;
pub mod post_processing;
pub mod recycle;

pub mod anibridge;
pub mod torrent_file;
pub mod upgrade;

pub mod custom_formats;
pub mod seadex;

// Source classification pipeline.
pub mod source;
pub mod source_description;
pub mod source_dir;
pub mod source_ffprobe;
pub mod source_filename;
pub mod source_groups;
pub mod source_temporal;

pub mod user_score;

/// A metadata provider's address. The unit tests get a closed port, so that
/// none of them asks the real one.
pub(crate) const fn provider_address(live: &'static str) -> &'static str {
    if cfg!(test) {
        "http://127.0.0.1:9"
    } else {
        live
    }
}
