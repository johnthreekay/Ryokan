# services/rss/AGENTS.md

What the RSS sync takes from a feed, and what a pushed release (autobrr) is judged by. The feed dedup key and its tombstone are in `src/services/AGENTS.md` ("Scoring and feeds"); the matcher's older rules (an item's title inside an alias, entry names, split parts) are in `src/services/auto_search/AGENTS.md` ("Title gate"); franchise identity is in `src/services/identify/AGENTS.md`.

Keep this file under 40,000 characters (`wc -m`). `tests/agents_md_audit.rs` enforces it.

## When it runs

- **The scheduled sync follows `rss_master_enabled`** (`scheduled_sync_enabled`, read by the loop in `main.rs`). `rss_enabled` is the Nyaa card's own box and decides only whether Nyaa's feed is among the sources (`nyaa_rss_enabled`). A Nyaa category that fails leaves the others' items standing. A sync asked for while one runs is refused before the task's row is touched (`is_running`). The loop used to ask `rss_enabled`, so with Nyaa's feed off no indexer or direct feed was polled on schedule.

## One set of gates for a feed item and a push

`Gates` is loaded once per sweep, or once per push, and `Gates::judge` is every check between "the title names this series exactly" and scoring: the group filter, a TV series' special, monitoring, BD only, the file on disk (`evaluate_candidate`), and what is already downloading. `sync_once_inner` calls it for each item; `judge_push` is the same matcher and the same `judge` for the autobrr receiver, plus the Custom Format minimum. **A new check goes into `judge`**, never into one caller: the autobrr receiver had its own copy of none of them, and grabbed a push for an unmonitored episode, for one on disk and for one already downloading.

- **What is on disk is `services::own_season`'s answer** (`src/handlers/library/AGENTS.md`, "Monitor rows"): `Season 02/... S02E05` is the episode in a sequel's folder and not in a first season's, and where that is unclear the episode is on disk and no release is an upgrade of it.
- **Nothing monitored is nothing to take.** A pack whose range is known and holds no monitored episode is refused. The finished-series path for a pack that names no range (nothing on disk, so nothing to overwrite) needs the series to monitor at least one episode (`UpgradeGate.series_monitors_episodes`). `parsed_eps` in `evaluate_candidate` is the monitored part of the range, so it is empty for a series set to None too; that used to read as "range unknown".
- **BD only and the Custom Format minimum apply as in the automatic search**: a finished series (`FINISHED`, `FINISHED_AIRING`, `CANCELLED`) takes no release classified as anything but BluRay, an unknown source passing (`source::passes_bd_only_filter`), and a release whose Custom Format total is under `custom_format_minimum_score` is not taken. The minimum is read after scoring, where the SeaDex hashes a SeaDex Custom Format needs are in.
- **A film or one-episode entry** (`media::EntryShape::Single`) takes a release that names no episode as its episode 1 (`resolve_episode_numbers`, mode `single_entry`), never an extra, a half episode, a special or a pack.

## What is already downloading (`CanonicalHistory`)

Built from live state, never from `rss_seen`: every pending grab that is not a flagged misgrab (`grabbed_torrents::get_all_pending`, whichever path made it), under its own series and episode list, and the torrents in the queue client that no grab of any state accounts for (`models::rss::grab_identities`, by hash, or by title for a grab with no hash). It was every title RSS had grabbed in 30 days, so a failed, removed or misgrabbed grab kept every other release of its episode out, and an imported one kept out the upgrade of its own file. **A file on disk is the file gate's to judge** (`episode_is_upgradeable`), the queue only what is in flight.

- `queued`: the item at this revision or a later one is in flight (a `v1` posting after its `v2` was queued). `lower_revision` is still the queue check for a `v2` over a queued `v1` (`judge_queued_revision`).
- `overlaps`: another item in flight holds some of the release's episodes (a single while the file holding it and its neighbor downloads, an episode while its pack does). Checked against the history when judging and again in the grab loop against what the sweep has sent, so `- 20`, `- 21` and `- 20-21` in one feed are two downloads.
- A pack that names no range is its series' own item (`logical_episode_key`: `family|series:<id>|all`) and holds every episode of the series. Keyed by nothing, every such pack in the library shared one bucket, and none left a trace for the next sync.

## The grab loop

Each logical item's candidates are tried best first (`compare_candidates`), items in feed order. A blocklisted release, one no client resolves for, or one the client refuses gives way to the next. The winner used to be fixed before any of that was known, so a blocklisted release that outscored the rest kept its episode from being grabbed at every sync. A client whose add could not reach it (`upgrade::client_unreachable`) is not asked again in that sweep.

- **A grab's hash** is the item's (`parse_feed`: the feed's `<nyaa:infoHash>`, else the `btih` of its magnet, a magnet in `<link>` included), else, for a torrent client, the `.torrent`'s own (`torrent_file::read_release_link`). A link that can't be read (no answer, an error status, bytes that don't parse) goes to the client without one, since the client may hold a cookie Ryokan doesn't. **A link that was read and is no torrent is not sent**: a web page or an NZB is refused and the next candidate tried. qBittorrent answered Ok to one and added nothing, and the item was recorded as grabbed for good. The autobrr receiver follows the same rule for a push with no hash and no magnet.
- **The dedup key** is the hash, and a grabbed hash counts whichever feed it came from. An item is also looked up under the key it would have without its hash (`feed::hashless_item_key`): magnet-only items were stored under their guid before the hash was read out of the magnet.
- **What is downloading is read again right before each grab** (`upgrade::GrabsSeen`, the sweep's and the searches' too): the judging used what stood when the sync started. A release that is another library series' download (`upgrade::downloading_for_another_series`) is not sent and writes no tags.
- **Routing** (`resolve_dispatch_for_item`): a direct feed's pin, else the default for what the item is (`item_protocol`, which the feed's Test button stores too: a magnet or `.torrent` is a torrent, a `.nzb` Usenet, anything else a torrent as before). "No client at all" is an empty pool, not a missing torrent default, so a setup with SABnzbd alone grabs.
- **`<enclosure>`** is the download when the feed has no `nyaa:downloadurl` or magnet of its own (`feed::enclosure_download`): type torrent or NZB, no type, or a URL ending `.torrent` / `.nzb`. A picture is not.

## The matcher (`match_against`)

Shared by the sweep, `judge_push`, `match_library_title` (the Search page's link) and the queue's titles.

- **An alias in a title counts on word boundaries** (`holds_whole_words`, and `collapsed_run_with_only` for the collapsed forms): NANA is not in "Banana Fish". A name outside ASCII still counts anywhere, since kanji and kana have no word breaks.
- **A title that names more than the series is not it** (`SeriesMeta::names_more`, the search gate's `auto_search::series_title_names_more`): "Death Note The Musical", "Toaru Majutsu no Index II" for the first series. The row's known words are its alias forms, its names cut at the season marker and its franchise names; a word some name accounts for when written together ("ReZero", "JoJos") is known too. Not asked when the title sits inside an alias. A row with no cached detail has no franchise words, so a release naming entry and franchise both then needs an alternate title.
- **Season name** (`named_by_season`): a release naming the season the row's own names give (`named_season`) is named by the row's name cut at its season marker (`auto_search::sequel_base`): `Mob Psycho 100 S3 - 07` and `Mob Psycho 100 S03E07 ...` for "Mob Psycho 100 III". Without the season, or with another one, the cut name names no entry.
- **Franchise name plus absolute number** (`named_by_franchise`): only for a row with a rule or walk offset (`auto_search::franchise_offset`: never a split, never AniList numbering), and only when the number maps past the offset into the row's count. The names are the cut names, `auto_search::franchise_names` of the cached detail, and the search's franchise aliases (`auto_search::franchise_aliases_for_row`, added by `series_metas`).
- **Own title** (`own_name`): a release that holds one of the row's own titles whole keeps a number at or below the offset (Erai-raws' `Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 08`). The "a season-named sequel takes no bare number at or below its offset" rule is for a release named by the franchise. A split part's numbers always count on.

For every title a rule newly accepts, a test holds a close wrong one that is still refused (`tests/matcher.rs`, the end of the file; `tests/rss_sync_rules_e2e.rs` for the sweep).
