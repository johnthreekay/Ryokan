# services/indexers/AGENTS.md

Torznab/newznab indexer abstraction. The `Indexer` trait, `Release` / `SearchQuery` / `IndexerCaps` data model, dedup helpers, and concrete impls (`torznab/`). Lives **alongside** the direct Nyaa scraper in `services::nyaa`, not in place of it.

## Why Nyaa stays out-of-band

The search pipeline dispatches to Nyaa-direct + fans out to `Indexer` impls in parallel and merges. Conforming Nyaa to this trait would have meant adding `Release` fields like `nyaa_description: Option<String>` that only one impl populates — a noisy contract — and the source-classification pipeline reads Nyaa's description body directly. Pretending the sources are uniform would have hidden that coupling.

When adding new release sources: add an `Indexer` impl. Don't refactor Nyaa.

## Wire shape (torznab/newznab — research notes)

- **URL is opaque to Ryokan.** Prowlarr emits `http://host:9696/{N}/api?apikey={KEY}&t=...`; Jackett emits `http://host:9117/api/v2.0/indexers/{slug}/results/torznab/api?apikey={KEY}&t=...`. Both end in `/api` and accept torznab params after `?`. The user pastes the full base URL verbatim from each tool's "Copy Torznab Url" button. **Don't parse or reconstruct it.**
- **Errors come back as HTTP 200** with `<error code="N" description="..."/>` bodies. Real impls (Prowlarr, Jackett) also return non-200 in some paths (Prowlarr 401 on bad apikey before the torznab layer); both must be handled.
- **Anime category is `5070`** in the standard torznab namespace. AnimeTosho via Prowlarr historically mis-tagged anime as `5999` (Other) — title-parse fallback is required if the cat doesn't include `5070`.
- **Per-indexer rate limits live inside Prowlarr/Jackett**, not the indexer itself. They surface as `429 Retry-After`. The torznab client honors them via the per-id `cooldown` table in this module: on 429 it stamps `until = now + Retry-After` (capped at `cooldown::COOLDOWN_MAX = 300s`, defaulted to `cooldown::COOLDOWN_DEFAULT = 60s` when the header is missing) and subsequent calls for that indexer short-circuit at the top of `fetch()` until the window lifts. **Per-id rather than global**: a 429 on AB doesn't silence a healthy NZBGeek for the same window — each Prowlarr-fronted indexer has its own budget. Auto-search fan-outs see the cooldown error in the same string-prefix shape as Jikan's (`"Indexer rate-limited (cooldown Ns remaining)"`).
- **Requests to one indexer are paced** (`pacing::turn`, called at the top of the client's `fetch`): at most 2 at a time, started 250 ms apart, by indexer id and process-wide, so a series search, the upgrade sweep, RSS and a caps probe share one budget and a settings save starts no new one. The cooldown is read before the wait and again after it, so what queued up behind a 429 is not sent. A new request path goes through `fetch`.
- **Parsing is bounded and linear** (`torznab/parser.rs`). The item path (items, tags, enclosure, `torznab:attr`) uses a hand-written tag scanner (`next_open_tag` / `next_close_tag`: jump from `<` to `<`, compare the name without ASCII case), never a regex per tag: regex-lite has no literal prefilter, and the old per-call patterns took ~146 ms for a 1,000-item page in a release build (now ~16 ms). Caps categories find every open tag first and give a paired tag's body only the text before the next open tag; the single `<category ...>(.*?)</category>` pattern was quadratic on an unclosed tag (12 s for a 218 KB body). A page is read up to `MAX_ITEMS` (1,000) and an item whose title is over `media::MAX_RELEASE_TITLE_BYTES` is dropped. Bodies are capped in `client.rs` (search 10 MB, caps 2 MB, error / 429 excerpts 16 KB) and both parses run under `spawn_blocking`.
- **`tvsearch` with `cat=5070&q=<title>` is the right anime path.** `season`/`ep` params don't translate cleanly because anime trackers key on absolute episode numbers in titles, so `SearchQuery` deliberately omits them.
- **Categories are asked for and then checked.** `resolve_request_categories` never falls back to a category that can't hold video (`video_categories`: Movies, TV, XXX, and Other only for an indexer that files everything there); with nothing left the client sends no request and `is_searched` is false, which the Test buttons say. What comes back is judged by `filed_for_series`, because a manga volume and an adult parody carry the show's own name: automatic paths (`Gates::judge` in RSS, `run_queries` when `require_verbatim`) refuse a release filed only under Audio / Books / PC / Console, and one filed only under XXX for a series that isn't adult, even when the row's own Categories asks for them. The interactive lists keep both. A release with no category (Nyaa, a plain RSS feed) or only custom ids is not judged; an item an indexer leaves unlabeled gets the categories the request asked for.
- **The row's kind decides what an item is** (`parse_item_block`). An indexer that mirrors torrents to usenet (AnimeTosho) puts the `.torrent` and the `.nzb` in one item, with the torrent's magnet and hash on either address. A newznab row reads the NZB enclosure and leaves `magnet` and `info_hash` empty, and skips an item that offers only a torrent: sent to SABnzbd with the torrent's hash, a job was never matched to its grab. A torznab row prefers the torrent. An enclosure `length` under 1 MiB is the `.torrent`'s own size and not the release's (`parser.rs`), so it counts as unknown.
- **The RSS poll asks for the library's categories** (`rss_categories`: the union of `search_categories` over every tracked series, so `2000` once a film is tracked and `6000` once an adult title is), passed to `fetch_indexer_rss` and resolved by the client like a search's (row override wins, else narrowed to the caps). It used to send an empty list, which the client reads as `5070` alone, so a Movies- or XXX-filed release never reached RSS on an indexer that carries all three. The Settings test buttons fetch the same set (`rss_categories_for_library`).

## Failed searches

`fan_out_search` is the one place a search reaches the indexers, and the collectors that call it keep only the hits. Each indexer whose search failed is therefore stamped in `LAST_SEARCH_FAILURES` (by id, with the time and the error), and `search_failures_since(started, indexers)` lists those of the given indexers that failed since. The interactive searches read it to tell an outage from an empty result and to keep the outage's empty list out of their cache (`src/services/auto_search/AGENTS.md`, "Search failures"). A test that makes an indexer fail gives it an id of its own, as the cooldown tests do.

## Constants

- `TORZNAB_CAT_ANIME = 5070`
- `DEFAULT_REQUEST_TIMEOUT_SECS = 30` — overridable via `RYOKAN_INDEXER_DEFAULT_TIMEOUT_SECS`. Tighter than Sonarr's 100s default because Ryokan's interactive search needs lower user-perceived latency.
- `CAPS_TTL_SECONDS = 7 * 24 * 60 * 60` — indexer caps cache TTL, matches Sonarr's `NewznabCapabilitiesProvider.cs`. Not enforced yet: `rebuild_cache` probes caps in the background only for rows whose `caps_json` is empty (`models::indexers::update_caps`), so stored caps never refresh and there is no "Refresh caps" control. A probing client keeps the categories it read (`TorznabIndexer::known_categories`), so a new row searches with them at once.

## `Release` snapshot fields

`indexer_priority` and `indexer_name` are **snapshotted at search time** rather than read live, so a later DB edit (rename, priority change) can't retroactively rewrite past `Release` records that callers kept around. The dedup pass attributes each `(infohash, indexer)` pair to the lowest-priority-number indexer based on the snapshot.

`info_hash` may be empty (some private trackers omit it) — dedup falls back to `guid` (the `<guid>` element). With no `infohash` attribute it is read from the item's magnet (`magneturl`, the enclosure or the link): a magnet-only result used to be grabbed with an empty hash and then looked for in the client by title. `link` is a Prowlarr-proxied URL with the apikey appended; **stale on Prowlarr restart, so don't cache across days**.

A converted result (`into_search_result`) has no score. Both collectors give it the base score a Nyaa row gets (`auto_search::scored_indexer_result`, `scoring::score_indexer_result`: seeders, preferred group and resolution, revision, audio), without the seeder line for a newznab result, which has no peers, or a torrent with no seeder count.

`extra: HashMap<String, String>` is inspector-friendly only — the scoring path **must not** key off these fields. New first-class fields go on the struct.

## Source classification on torznab releases

The Nyaa-description-body signal is unavailable here; classification degrades to **four layers** (filename + ffprobe + temporal + group-map). When editing the source pipeline, don't assume `description` is always populated.

## `IndexerCache` on `AppState`

`Arc<RwLock<Arc<Vec<Arc<dyn Indexer>>>>>` — same swap-on-write shape as `CompiledCfCache`. Rebuilt by Settings → Indexers add/edit/delete handlers. The inner `Arc<Vec<_>>` is cheap-cloned out under read lock so the search hot path runs lock-free; this avoids rebuilding `reqwest::Client` instances per fan-out.

## What only a torrent has

`min_seeders`, `seed_ratio`, `seed_time_minutes`, `is_private_tracker` and `whole_torrents` mean nothing for a newznab row, and the indexer dialog hides their rows while the type is newznab (`data-indexer-torrent-only`; the fields are still posted). `apply_min_seeders` therefore skips a newznab row: a usenet item has no seeders attribute and a blank field saves as 1. A torrent whose indexer states no count (`Release::seeders` is `None`) passes the floor and takes no "no seeders" penalty: not known is not none. The interactive lists show a dash for it (`scoring::seeders_unknown`). `priority` is not a search order or a score: when two indexers list the same release (`dedup`), the lower number's copy is kept.

**`is_private_tracker` is asked through `indexers::private_tracker_ids`, by every automatic upgrade path**: the daily upgrade search, the series and Wanted searches' upgrade targets (`UpgradeContext.allow_pt_upgrades` in the search handler) and RSS (`UpgradeGate.private_tracker_blocked`). Each skips a find from a private tracker unless the series has `allow_pt_upgrades` (`UpgradeRejection::PrivateTracker`); the chosen release is judged, with no fall-back to the next one. Only the daily search asked until 2026-12. A missing episode's first grab and anything picked by hand are not upgrades and are never asked about.

**`whole_torrents`: no file of the indexer's torrents is ever skipped in the client** (`models::indexers::sends_whole_torrents`), for trackers that count a partial download as a hit and run. The import is told instead which files are the grab's (`grabbed_torrents.own_files`), by the narrowing (`services::grab_narrowing`) and by the file picker (`grab_commit::files_to_download`), so a new path that skips files asks it too. Separate from `is_private_tracker`, whose rows got it on when the column was added.

## Per-indexer download client pin

Each indexer row carries an optional `download_client_id`. Resolution chain at grab time (`AppState::client_for_indexer_with_id`): pin → per-protocol default (torznab → torrent default; newznab → usenet default). A pin whose client is turned off, or takes the other protocol, is an error and not the default. Deep dive: `src/services/download_client/AGENTS.md`.
