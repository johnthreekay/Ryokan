//! What Ryokan does, a module for each part. The line above each says what it is
//! for. How it works is in its own docs, or in the `AGENTS.md` of its folder.

// ---- Metadata: AniList, else MyAnimeList (`jikan`), else Kitsu ----

// Writes AniList's air dates into `episode_airings`.
pub mod airing_refresh;
// AniList: search, details, relations, and the rate limit they all share.
pub mod anilist;
// The cache of posters, banners and covers.
pub mod artwork;
// Reads the air dates for the Calendar page and the iCal feed.
pub mod calendar;
// Brings a linked AniList or MyAnimeList watch list into the library.
pub mod external_sync;
// Adds a sequel once AniList lists one.
pub mod future_seasons;
// MyAnimeList without an account, through Tenrai or Jikan.
pub mod jikan;
// Kitsu, the last fallback. Also gives episode titles.
pub mod kitsu;
// The steps that put a series into the library.
pub mod library_add;
// The MyAnimeList calls the watch list sync makes.
pub mod mal;
// Fetches a series' details, and refreshes those of the whole library.
pub mod metadata_sync;
// Which episodes are monitored.
pub mod monitoring;
// Account links someone has started and not finished.
pub mod oauth_state;
// The score badge, in the format the account uses.
pub mod user_score;

// ---- What a release is, and which series and episodes it holds ----

// Reads release titles and file names. A crate: `crates/release-title`.
pub use ::release_title;
// How many episodes came before a sequel's first one.
pub mod anime_relations;
// Which season an `S02` means, for one release.
pub mod cour_tags;
// Which entry of a franchise a release belongs to.
pub mod identify;
// Video files on disk: the folder scan and what counts as an episode.
pub mod media;
// Turns a release's episode numbers into the series' own.
pub mod numbering;
// Which files in a series' folder are its own.
pub mod own_season;
// Blu-ray, web or TV: adds up what the `source_*` modules find.
pub mod source;
// Source, from the text of the Nyaa page.
pub mod source_description;
// Source, from the folders a disc rip comes in.
pub mod source_dir;
// Source, from the streams of the file.
pub mod source_ffprobe;
// Source, from the words in the name.
pub mod source_filename;
// Source, from what the group is known for.
pub mod source_groups;
// Source, from whether a disc can be out yet.
pub mod source_temporal;

// ---- Finding and choosing releases ----

// Automatic searches: what to ask for and what may be taken.
pub mod auto_search;
// Custom Formats, as Sonarr has them.
pub mod custom_formats;
// The groups and dubs automatic grabs refuse.
pub mod group_filter;
// The indexers Settings offers to add.
pub mod indexer_catalog;
// Torznab and Newznab indexers (Prowlarr, Jackett).
pub mod indexers;
// Keeps the last few release lists a person opened.
pub mod interactive_search_cache;
// The Nyaa search.
pub mod nyaa;
// Nyaa categories, and the queries that look for Blu-rays and packs.
pub mod quality;
// Searches again after a download failed.
pub mod redownload;
// The feeds, and which of their releases to take.
pub mod rss;
// The score releases are ranked by.
pub mod scoring;
// The best releases, as picked on releases.moe.
pub mod seadex;
// Searches for better releases of episodes that have a file.
pub mod upgrade;

// ---- A grab: `grab_send` starts it, `post_processing` imports it, `grab_end` ends one
// that is not imported ----

// Finds the other series a pack holds.
pub mod auto_expand;
// qBittorrent, Deluge, Transmission, rTorrent and SABnzbd.
pub mod download_client;
// The end of the file picker: confirmed, or left alone.
pub mod grab_commit;
// Ends a grab that is not imported, and frees its episodes.
pub mod grab_end;
// Downloads only the wanted files of a pack.
pub mod grab_narrowing;
// Writes the grab's row and sends the release. Every grab does.
pub mod grab_send;
// Finishes a picker whose browser went away.
pub mod grab_sweep;
// Checks that a download holds the series it was grabbed for.
pub mod misgrab;
// Which files of a pack Ryokan chose are needed.
pub(crate) mod pack_needs;
// Imports finished downloads and cleans up after them.
pub mod post_processing;
// Fetches what a release's link holds and reads its hash.
pub mod torrent_file;

// ---- The library on disk ----

// Asks Jellyfin, Emby or Plex to scan.
pub mod jellyfin;
// The series a grab from the Search page goes to.
pub mod library_link;
// Whether the library is there. A network share can be gone.
pub mod library_root;
// Library Import: files Ryokan did not download.
pub mod manual_import;
// Folder and file names, from the templates in Settings.
pub mod naming;
// The files Jellyfin, Emby and Kodi read a series by.
pub mod nfo;
// The file Plex reads a series by.
pub mod plexmatch;
// The recycle bin. Every delete in the library goes through it.
pub mod recycle;

// ---- Ids of other apps ----

// TMDB and TVDB ids to AniList's, for the Sonarr and Radarr APIs.
pub mod anibridge;

// ---- Ryokan itself ----

// Backup and restore.
pub mod backup;
// Encrypts the stored account tokens.
pub mod crypto;
// System, Health: what is wrong with the setup.
pub mod health;
// `ryokan --healthcheck`, which the container runs.
pub mod healthcheck;
// The log: the `logs` table and the console.
pub mod logger;
// Discord, webhooks, Kodi and custom scripts.
pub mod notifications;
// Where Ryokan keeps its own files.
pub mod paths;
// How far a job someone started has come.
pub mod progress;
// Makes a copy of the database without its secrets.
pub mod sanitize;
// Stops Ryokan without cutting an import in half.
pub mod shutdown;
// Which background tasks keep ending.
pub mod task_registry;
// The themes.
pub mod theme;
// When the background tasks run.
pub mod ticks;

// ---- Helpers ----

// Every date and time format, in one place.
pub mod datetime;
// Makes descriptions and links from elsewhere safe to show.
pub mod html;
// Reads a response, up to a size limit.
pub mod http_body;
// "5h ago".
pub mod relative_time;

/// A metadata provider's address. The unit tests get a closed port, so that
/// none of them asks the real one.
pub(crate) const fn provider_address(live: &'static str) -> &'static str {
    if cfg!(test) {
        "http://127.0.0.1:9"
    } else {
        live
    }
}
