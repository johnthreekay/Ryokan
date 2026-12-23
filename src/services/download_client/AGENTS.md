# services/download_client/AGENTS.md

`DownloadClient` is the trait abstraction over **five supported clients**: four BT clients (qBittorrent, Deluge, Transmission, rTorrent) and one Usenet client (SABnzbd). Several can be configured at once, routed per grab. The impls live in `qbittorrent/`, `deluge/`, `transmission/`, `rtorrent/`, `sabnzbd/`, each with a `wiremock_tests/` sibling directory of HTTP-mock tests (distinct from the env-gated `live_smoke` tests in the parent `mod.rs`).

## Trait identity contract

- BT clients address torrents by **v1 infohash, lowercase hex at the trait boundary** — each impl case-munges internally for its wire format.
- SABnzbd has no infohash. SAB hands back an opaque **`nzo_id`** (`"SABnzbd_nzo_abc123def"` up to 4.x, a UUID since 5.x) when an NZB is added, and every subsequent op keys off that.
- The trait method **`add_torrent_returning_id`** captures whatever opaque id the wire format uses and returns it — BT impls return the torrent's own infohash (the client's answer, or read from the release), else the caller's; SAB returns the captured `nzo_id`. Callers persist the returned id on `grabbed_torrents.hash`. Subsequent ops receive that string as the trait's `info_hash` parameter and use it verbatim.
- The 40-char-hex contract only applies inside the four BT impls' add paths.
- The `pick` callback in `add_torrent_with_file_filter` is `&mut dyn FnMut` (not generic) to keep the trait object-safe for `Arc<dyn DownloadClient>` storage on `AppState`.

**Every add method calls `check_release_url(url)?` first**, before any request: `add_torrent`, `add_torrent_paused`, `add_torrent_with_file_filter`, and any `*_returning_id` override. The URL comes from feeds, indexers and autobrr, and Transmission's `filename` / rTorrent's `load.start_verbose` would also read a local path on the client's machine. A control character inside the URL is refused as well: qBittorrent takes one source per line. `test_helpers::assert_refuses_non_url_releases` is the per-client test; a new client gets one in its `wiremock_tests/add.rs`.

**Info-hashes are only ever real hashes.** Every source normalizes through `normalize_info_hash` (40 or 64 hex, lowercased; anything else becomes `""` or a 400): `nyaa::extract_hash`, the Nyaa RSS `nyaa:infohash` tag, the torznab `infohash` attribute, the autobrr payload, the interactive grab bodies. qBittorrent reads `hashes=all` as every torrent and `a|b` as a list, so its client also runs `check_info_hash` before any call that sends a hash (an empty hash on pause / resume / delete / seed rules stays a no-op, for hashless grabs). `wiremock_tests/control.rs::hashes_qbit_reads_as_many_torrents_are_refused_before_any_request` pins it.

## Multi-client routing pool

`AppState.download_clients` is a `DownloadClientsCache = Arc<RwLock<Arc<DownloadClientPool>>>`. The pool holds `clients: HashMap<i64, Arc<dyn DownloadClient>>` keyed by `download_clients.id`, plus `default_torrent_id` and `default_usenet_id` (the `is_default = 1` rows scoped per protocol — both can coexist).

Resolution helpers on `AppState`:

- `client_for_source(source, pin, protocol)`: every new grab's rule: the pin → per-protocol default. A `ClientRoute`: the client with its id, or the reason there is none. **A pin that can't be followed is an error, never the default**: a client that is turned off (not in the pool, row still there) or of the other protocol. Only a deleted client's pin falls through. `client_for_indexer_with_id`, `client_for_nyaa_with_id` (torrent, always) and `client_for_release_with_id` (its indexer's client, or the Nyaa card's for a result with no indexer row) wrap it.
- `client_for_grab(info_hash, indexer_id, nyaa_pin)`, and `client_for_pick` for a person's pick: what a grab path calls: **the client already downloading the release** (`client_downloading`, by its pending grab), else the source's. A second grab joins the first one's row, so sent anywhere else it would download twice with one row. That client turned off is an error too.
- `default_download_client()` — returns the **torrent** default. Every internal default-only call site is torrent-flavored; usenet routing always goes through an indexer pin or its protocol default.
- `client_by_id(id)`: direct lookup; None for a client that was deleted or is turned off. `client_name(id)` tells the two apart (None once deleted).
- `resolve_grab_client(download_client_id, hash)`: an existing grab's client: stamped id → a usenet client for a usenet job's id (`is_usenet_job_id`: any that is no info-hash, never told by a prefix) → torrent default. **None for a stamp whose client is only turned off** (`why_no_grab_client` has the text): the default would be asked to delete a hash it never had, and qBit answers 200. The id check is for grabs with no stamp: without it a SAB id reaches qBit's `delete` the same way and the job stays.
- `DownloadClientPool::could_hold(id)`: the clients an unstamped download can be in, by its id's protocol (`protocol_of_id`, known shapes only: an id of another shape rules no client out). Only when every one of them has answered is it gone (the import pass, the pass with post-processing off and the series page's poll), and for an hour after its client's entry was deleted not even then: the user may be adding it again (`may_get_its_client_back`).

`grabbed_torrents.download_client_id` is stamped at grab time so post-processing routes back through the same client even after defaults change. Don't introduce a "current active client": the single slot is gone deliberately.

## `services::download_client::rebuild_clients_cache`

Call this from any handler that mutates the `download_clients` table (Settings → Connections add/edit/delete) so the pool sees the change. It builds a client for each enabled row and swaps the whole pool.

**One rebuild at a time, from the table read to the swap** (a `REBUILD_ORDER` mutex inside the function; the Custom Format, indexer and notification-provider rebuilds have their own). Without it the earlier of two saves could swap in last, and every grab used its settings while the page showed the later ones.

`download_clients::update` answers `RowNotFound` for a row that is gone and changes nothing, and `delete` / `set_default` start with `BEGIN IMMEDIATE`: both read before they write, and a deferred transaction that has read is refused the write lock at once in WAL mode ("database is locked") when another connection wrote meanwhile.

**"Download client unreachable" has three senders**, all through `notifications::emit_download_client_unreachable` (once an hour for each client): the Settings card's status probe, the probe at startup (`prewarm_dc_status_cache`, whose answer the card then shows from its cache for ten minutes), and `post_processing::run_once` when it cannot list a client that holds pending grabs. **None is sent in the first 90 seconds after a start** (`notifications::DC_UNREACHABLE_STARTUP_GRACE_SECS`, against `AppState.start_time`, checked inside the function so it holds for every sender, and leaving no dedup stamp): Ryokan and its client usually start together. A client still down when that is over is reported by whoever asks next: the startup probe asks the failed ones once more right then and stores that answer, and post-processing asks at its next pass.

**The Queue's Pause, Resume and Remove go to the client that listed the row** (`data-client`, sent back as `client_id`; `handlers::downloads::resolve_client_for_hash`). By the hash alone an item with no grab row went to the torrent default, which answers 200 for a hash it does not hold.

## Per-client scoping

Every impl has a distinct "things Ryokan added" filter so `list_scoped` never returns items from other tooling:

- **qBit**: `?category=<config.qbit_category>` (default `anime`)
- **Deluge**: Label plugin (auto-enabled on first connect; see Deluge quirks)
- **Transmission**: native labels, 3.00 or later (see Transmission quirks). There is no save-path fallback
- **rtorrent**: `custom1` field (the ruTorrent label convention)
- **SAB**: `cat=<label>` — same field doubles as the post-processing target directory selector; mirrors the qBit category convention

Set at add-time, read at list-time. The label / category / custom1 string comes from the `download_clients` row, NOT a global setting — multi-client setups can give each client its own label.

`list_all` is the same list without the filter, for showing that something is not there: someone else's claim on files about to be deleted (`post_processing::client_cleanup::another_downloads`), or the download of a grab picked again (`handlers::grab::grab_without_download`). Nothing is followed, shown or removed by it, and its trait default is an error, which keeps the files.

## Per-client `download_path`

Ryokan and the client don't always see the same filesystem (Docker volumes on different host paths, seedbox over SSHFS/NFS/rclone). Each `download_clients` row has a `download_path`: Ryokan's view of that client's download folder. Blank means both see the same paths and nothing is rewritten.

Post-processing maps a client's paths through `post_processing::client_paths` (`resolve`, then `ClientPathMap::apply`), which works out the client's side of the folder per item so a torrent saved in a subfolder of it keeps the subfolder: **`src/services/post_processing/AGENTS.md`** ("The Download path"). A path outside the client's download folder comes back unchanged, never silently rewritten, which would mask a wrong setting as a later "file not found".

`translate_client_path`, the older plain prefix swap, and `per_client_download_path(&config)` have one caller left, the episode delete's inode-match fallback (`handlers::library::episodes`). An item's own save path as the prefix drops whatever lies between the download folder and the item.

Do not reintroduce a single shared global remote-path mapping.

## Selective downloads — two flows

Two ways to add a torrent and pick a subset of its files. Don't conflate them.

**1. Automated (callback): `add_torrent_with_file_filter`.** Adds the torrent running, waits up to **10s** for its file list (the user is waiting), runs the caller's `pick` closure over the file names and sets the rest to skip. Never added paused: a paused magnet fetches no metadata in Transmission. Callers send the `.torrent` link when the release has one, since it carries the file list (`grab_url` in `src/handlers/library/search/grab.rs`, auto-search's batch branch, the upgrade search, autobrr; RSS always does). Each impl handles its own wait-and-narrow loop and **must be idempotent on retry**: read each file's `wanted` flag back before changing it so a re-narrow doesn't clobber user edits.

**A list that has not come in time is `SelectiveOutcome::AwaitingFiles`, not the whole pack**, whose other films or seasons nobody grabbed. Grab paths add through `services::grab_narrowing::add`: it puts `narrowing_owed` on the grab's row, narrows and starts the download once the list is in (a task for 3 minutes, then every post-processing pass) and no import takes it before that. The grab is not refused instead, because a slow magnet of one episode comes this way too. Only qBittorrent holds the torrent meanwhile (quirks below); elsewhere all its files download until then.

**Every automatic path narrows** (`grab_narrowing::detail_to_narrow_by`): a pack, or any release for one film of several, by the cached metadata. **A torrent an earlier grab took other files of keeps those wanted**, so the later grab records its own (`grabbed_torrents.own_files`), and its import reads no other. `add` asks the client what is wanted, never the grab rows: a torrent outlives its row. Files confirmed in the picker join `own_files`, an abandoned picker's don't (it opens with every file ticked).

**2. Interactive (preview→confirm): `add_torrent_paused` + `get_files` + `set_file_wanted` + `resume`.** Used by the grab picker (`handlers/grab.rs`). Preview adds the torrent paused, `get_files` lists what's inside, the user picks via the modal UI, confirm calls `set_file_wanted` then `resume`. Reads through `models::pending_grabs` (the preview persists rows there until confirmed/cancelled). The grab-sweep task GC's previews after `HEARTBEAT_TTL_SECS + SWEEP_INTERVAL ≈ 2 min` of inactivity. `pending_grabs::reserve` stamps the heartbeat before the paused add and `finish_add` stamps it again when the add answers, since rTorrent's add can wait 60 s for metadata; a row a cancel or the sweep dropped mid-add makes the preview take its torrent back (unless another preview holds the hash) and answer 504. That needs the add to outlive its page: `grab_preview` and the handlers that grab a picked release run in a task of their own (`handlers::grab::outlive_request`), since axum drops a handler with its request. **A torrent with no label that was there before the preview gets none on rTorrent**, since Cancel puts nothing back. Confirm and the walkaway commit call `take_over`, last, before the grab is recorded. SAB has a private `add_torrent_paused_returning_id` so the impl can capture the `nzo_id` from the paused-add path.

**Neither flow narrows a download that is a grab's already.** Both change which files of a torrent are wanted, so their callers ask whose the release is first (`grabbed_torrents::pending_series_for_hash`): another series' download is refused before the client hears of it, and the series' own is added plainly, or in the picker only added to. The rule and its callers: **`src/handlers/library/AGENTS.md`** ("Removing a series", the second-grab line).

## `Warning` vs `Errored` (the client's failure report)

`DownloadItemState::Errored` is the client's own failed-download verdict, Sonarr's `DownloadItemStatus::Failed`, and post-processing acts on it (the grab fails with `failure_reason = 'client_error'`, the release is blocklisted, the item is removed **with its data** when the client row's `remove_failed` switch is on (Sonarr's per-client Remove Failed Downloads, default on, `set_remove_failed`), a replacement is searched for; see the root AGENTS.md). Only a SABnzbd `Failed` that is a verdict on the release earns it. qBittorrent `error` did until the owner moved it to `Warning` (2026-12-18). Everything a client reports as a problem it may recover from is `DownloadItemState::Warning` (Sonarr's `Warning`): neither `is_complete` nor `is_errored`, so post-processing waits, the stall clock does not start, and the Downloads page shows the client's own state string. The mapping per client:

| Client | `Errored` | `Warning` |
|---|---|---|
| qBittorrent | never | `error` (a full or read-only disk puts every active torrent there at once) and `missingFiles` (what every torrent flips to when the download path is unmounted) |
| SABnzbd | history `Failed`, but for the next cell and `NotFetched` (`HistorySlot::failure`) | `Failed` for want of disk room, for a folder or a move SAB could not make in the completed folder, or for an abort of its own. An unknown history status is `PausedComplete`, so the import runs and the #205 stall timer is the backstop |
| Transmission | never | `error == 3`, a local error ("No data found! Ensure your drives are connected", disk full, permissions). Tracker warnings and errors (1, 2) map by status as usual, and `tx_seeding_done` uses the same split: class 3 holds the finished-seed sweep back, a tracker warning does not |
| Deluge | never | `Error` |
| rTorrent | never | unfinished and stopped in every sense (`!is_active && !hashing && !is_open`) with a non-empty `d.message`. A finished one is `PausedComplete`: `d.message` is the last tracker error, kept for as long as the item is stopped |

A new state that Sonarr does not fail belongs in `Warning`; the errored branch deletes data, and a false positive there costs the user a download that a remount would have brought back.

**`NotFetched`** (SABnzbd only) is a job whose NZB never came: an indexer's daily grab limit, an indexer that is down. `run_once` ends it in the errored branch, but the row is `removed` with `failure_reason = 'not_fetched'`: nobody tried the release, so it is not blocklisted. It counts for the loop breaker, and `redownload::search_replacements` blocks that release, and the series' others grabbed in the last 24 h, for its own search only (`block_not_fetched`), or it would take the same one again. Every start lifts a block a restart left.

## Seed rules and `seeding_done` (#28, #228)

`set_seed_rules(hash, SeedRules { ratio, time_minutes })` is called by `apply_indexer_seed_rules` right after an add from an indexer row that has a Seed ratio / Seed time. **Every grab path ends on `stamp_seed_rules`**, which makes that call and stamps the indexer and the flag on the grab's row: the automatic search, autobrr, RSS, the three interactive grabs, the file picker's commit, the upgrade search and misgrab Restore (which gives the re-added torrent its rules again). `tests/grab_paths_audit.rs` fails on a file that writes a grab's row without the call (the Search page is exempt: Nyaa is not an indexer row). A newznab row's values are ignored: usenet has nothing to seed, and the flag would keep Ryokan from ever removing the job. `grabbed_torrents.respect_seed_rules` is set whenever the indexer has rules, whether or not the client has them yet, and every Ryokan-initiated client delete (episode delete, series remove, upgrade replace) skips a torrent carrying it. The #228 removal paths are the deliberate exception: `seeding_done` means the client's own rule is satisfied, and a move-mode import has nothing left to seed.

**Rules the client could not be given at the grab are owed** (`grabbed_torrents.seed_rules_owed`): a release listed without an info-hash, which most private trackers are, has no hash to set them by until post-processing adopts one, and a link slower than `SESSION_WAIT` fails the call at the grab (Prowlarr sends a site one request every 2 s, so a grab clicked during another search waits behind it). **The row owes them before the client is asked**: `AheadGrab::write` puts the indexer, `respect_seed_rules` and the owed mark on the row (`GrabAhead::indexer_id`), `stamp_seed_rules` writes them again first (for a row recorded after the send) and clears the mark once the client has the rules. The add and the wait for the session take up to 20 s inside the request, and a page reloaded or a process stopped in that time used to leave a row with no indexer, whose torrent the sweep deleted. `post_processing::seed_rules::deliver_owed` ends every `run_once` pass (post-processing off included): it sets them on each owed torrent the client lists, and one the client already stopped at its own limit (`seeding_done`) is resumed and given them again, because Transmission lifts the ratio limit of a torrent started past it. A torrent paused by hand is never resumed, nor one whose imported files are gone from the download folder (move mode). The finished-seed sweep leaves an owed row's torrent alone, since the limit it stopped at is not the tracker's. Owed ends with the indexer, its rules, or the torrent. A client with no per-torrent limits says so in `takes_seed_rules` (rTorrent) and is owed nothing.

What each impl can honor:

| Client | ratio | time_minutes | `seeding_done` |
|---|---|---|---|
| qBit | `setShareLimits ratioLimit` | `seedingTimeLimit` (minutes) | `pausedUP` / `stoppedUP` **and** `ratio >= max_ratio`, `seeding_time >= max_seeding_time*60`, or `now - last_activity >= max_inactive_seeding_time*60`; the `max_*` fields are the *effective* limits (-1 = none) |
| Transmission | `seedRatioMode=1` + `seedRatioLimit` | `seedIdleMode=1` + `seedIdleLimit`, which is **inactivity** minutes, not total seed time (never stops earlier than N minutes, can stop later). It is kept in 16 bits, the rest dropped with no error, so over 65,535 goes out as `seedIdleMode=2` (none): a wrapped or clamped limit stops too early, and the sweep then removes the data | `isFinished` (requested in the `torrent-get` field list), **or** stopped + complete + `uploadRatio` at the effective ratio limit (`seedRatioMode` 1 → `seedRatioLimit`, 0 → the daemon's `seedRatioLimit` from a best-effort `session-get`, 2 → never). 4.x sets `finished` for idle **or** ratio stops; 3.x only for idle, hence the ratio arithmetic (`tx_seeding_done`) |
| Deluge | `stop_at_ratio=true` + `stop_ratio` | not supported (debug log) | `Paused` + `is_finished` + `stop_at_ratio` + `ratio >= stop_ratio`; Deluge copies the global `stop_seed_*` config into each torrent's options at add time so these are effective values |
| rTorrent | **not supported**: the only per-item ratio command is the read-only `d.ratio`; ratio handling is per group in `.rtorrent.rc` (`group.seeding.ratio.enable`, `group2.seeding.ratio.max.set`, action in `group.seeding.ratio.command`). `set_seed_rules` returns `Err` without an RPC call (the earlier `d.ratio.max.set` did not exist and faulted on every grab) | same | `d.complete && !d.is_open && !d.is_active && d.ignore_commands && d.message == ""`: the default group action is `d.try_close= ; d.ignore_commands.set=1`, and the ignore flag is what tells a ratio close from a ruTorrent Stop (open) or a restart (closed, no flag); an item with a message is the errored shape. `d.ignore_commands=` is the optional 14th multicall column |
| SAB | n/a | n/a | always `false`; usenet leaves at import |

`DownloadItem::seeding_done` is what post-processing's finished-seed sweep acts on; it must only be true when the client itself ended seeding, never for a plain user pause or stop, because the sweep deletes the item with files. The switch is per client: `download_clients.remove_completed` (default on), set through `set_remove_completed` rather than the upsert form.

## qBit quirks (`qbittorrent/mod.rs`)

- `content_path` is exposed natively (≥2.6.1) — no common-prefix computation.
- Every add sends `contentLayout=Original` (`CONTENT_LAYOUT`): the user's "Don't create subfolder" drops a pack's folder from the file paths, and the misgrab verdict and auto-expand read the show's name there.
- File-priority scale is **0/1/6/7**; Ryokan only writes 0 (skip) or 1 (normal).
- qBit 5.x renamed pause/resume → stop/start. Impl tries the new names first and falls back to old without a version probe so 4.x and 5.x both work.
- **qBit 5.x duplicate-add returns `200 "Fails."`** (5.3: a 409), indistinguishable from the answer it gives for a malformed magnet. `add_answer` disambiguates by probing `/torrents/info?hashes=<hash>` and reports `AddOutcome::AlreadyPresent` when the hash is in the session.
- `list_scoped` uses a 2s coalescing cache with one fetch in flight. `FetchFlightGuard` clears the in-flight flag on drop, so a panic in the fetcher can't wedge it.
- `?category=X` also answers `X/...`, so `list_scoped` drops subcategories: a torrent filed in one has left Ryokan's category, and what is listed Ryokan may delete.
- **`settings_warning`**: a seeding limit whose action removes the torrent can take a download before it is imported. Test and the "Item removed" log line say so. Not an `Err` of `test()`, which the sweeps ask before they search.
- Re-auth on 403 via session cookie.
- **A login is `200` with `Ok.` or `Fails.`; any other status is an error** (`403` is qBittorrent's ban on an address after repeated bad passwords, anything else a proxy or another server at the URL), and `test()` wants a 2xx from `/app/version` with a short, tag-free body.
- **A refused login is remembered for 60 s** (`LOGIN_FAILURE_HOLD`, per client object): `Fails.`, 401 and 403 are answered from memory, and transport errors are not kept. A good login, `test()` and a Settings save (a new client) clear it. qBittorrent's failure count does not decay, so this slows a ban rather than preventing it, and every `test()` (the upgrade sweep and Wanted pre-checks included) is one real attempt.
- **`set_seed_rules` on a current qBittorrent, found against a real 5.3.0 (Web API 2.16.2) in 2026-12.** Two things kept every limit from landing while the grab was still flagged `respect_seed_rules`. (1) `setShareLimits` answers 400 "Missing required parameters: shareLimitAction, shareLimitsMode" without those two; the impl sends `Default` for both, which is what `torrents/info` reports for an untouched torrent (`share_limit_action`, `share_limits_mode`) and leaves the client's own choice in force. An older qBittorrent ignores them. (2) `torrents/add` answers before the torrent is in the session, and `setShareLimits` for a hash the session does not hold is a 200 that changes nothing, so a straight grab's limits went nowhere (the file picker's landed, its torrent having sat paused since the preview). `set_seed_rules` waits for the hash first (`wait_until_in_session`, up to `SESSION_WAIT`, 10 s) and is an `Err` when it never appears, which leaves the rules owed (above). Neither shows against a mock: check a change against a real client (the scratch stack, `/mnt/media/demo-redesign/compose.yaml`) and read `ratio_limit` / `seeding_time_limit` back from `torrents/info`.
- **A request whose `Host` header names another port than qBittorrent listens on is a 401**, the same answer as a wrong password (host header validation; the domain list does not cover the port). Publishing the Web UI as `18080:8080` makes every login from the host fail: set `WEBUI_PORT` to the published port.
- **`setShareLimits` sentinels are `-2` = use the global limit, `-1` = no limit** (per the WebUI API docs). Before #228 the impl sent `-1` for every unset dimension, which switched off the user's global seeding-time and inactivity limits on each grab from a ratio-only indexer. `torrents/info` also carries `ratio`, `max_ratio`, `seeding_time` (seconds), `max_seeding_time` and `max_inactive_seeding_time` (minutes), `last_activity` (unix); all `#[serde(default)]` to "no limit" for old builds.
- **A release held under another category is refused, not adopted** (`already_present`). The list is the category's alone, so a duplicate add of a torrent under another one (added by hand, another app's, Ryokan's own category renamed since) was "already there" to the add and "not in the client" to everything after: recorded, then marked removed a minute later, on every search. The add answers with an error naming both categories and the torrent is left as it is. It is not moved because it may be another app's, and what Ryokan follows it also removes. Deluge, Transmission and rTorrent do the same, but take a torrent with no label (`adopt`). A client with no category lists everything and takes any.
- **Priority 0 in a fresh add is qBittorrent's own doing** ("Excluded file names"), not an earlier narrowing. The late narrowing can't tell a fresh add, so it goes by a skipped video that is no sample.
- **A queued magnet never gets its file list**, and `torrents/start` leaves it queued. The picker's add lifts it with `setForceStart` for its wait and always puts it back (`skip_files_once_listed`; read in the 5.1.4 source). A preview still queued at its timeout says so, on any client.
- **Every add sends `stopped=false` and `paused=false`** (`START`; `paused` is the name before 5.0), as Sonarr's does: with "Do not start the download automatically" on, nothing else starts a grab.
- **The narrowing add is held at its file list** (`STOP_AT_FILE_LIST`): `stopCondition=MetadataReceived` stops the torrent the moment the list is in, before any file downloads, and `resume` starts it once the files are picked. Read in the 4.6.7 and 5.3.0 sources; 4.5.0 stops only a magnet, 4.4 nothing.
- **A category it does not allow is dropped, not refused** (`isValidCategoryName`: `/` at either end, `//`, `\`): the add succeeds with no category, outside the list Ryokan reads. The client form's Save and Test refuse one (`settings::download_clients::check_label`).
- **Ryokan fetches an http(s) link itself and uploads the `.torrent`** (`QbitClient::add`, behind every add; `torrent_file::fetch_release`), as Sonarr does: qBit answers `torrents/add` before it fetches a link, so its answer never says whether the link worked. A link that redirects to a magnet (Prowlarr and Jackett, magnet-only trackers) is added by the magnet. The hash read either way is the id returned, except for a torrent with a v2 hash, which libtorrent 2 lists under that. A 413 to the upload falls back to the link. An NZB, a web page (when the indexer gave no hash), an error status (404, 429, 5xx) and silence for `LINK_TIMEOUT` (60 s, every client's) are an `Err`: the grab's row goes and RSS writes no `grabbed` tombstone. Anything else unreadable (no connection, 401 / 403, bytes that don't parse) is sent as the link, since qBit may hold the cookie or reach the host, and is `Added` only once a torrent turns up (`add_unread_link`: 35 s, or until the log of qBit 5 warns of the link). On every client a link failure with nothing sent is a `link_error`: `is_link_error` keeps a narrowed grab from asking twice, and none may match `upgrade::client_unreachable`, or the sweep stops as if qBit were down.

## Deluge quirks (`deluge/mod.rs`)

- **Two-step connect.** `auth.login(password)` establishes a session cookie but the freshly-authenticated session isn't connected to any daemon; every `core.*` call fails with `"Unknown method"` (NOT "not connected" — methods aren't even registered on the web process) until `web.connect(host_id)` runs. The single most common first-time integration failure.
- **An expired session answers `"Not authenticated"`** (code 1), not `"Unknown method"`: the web UI drops a session after `session_timeout` (3600 s) with no call and keeps the daemon, which is its own connection. `is_disconnect_error` logs in again and retries once.
- **The daemon connection is shared by everyone on that web UI**, and a `web.connect` over a live one never closes the old: only a web UI that still answers "Unknown method" after 2 s gets one, to read the method list again (`rpc_once_known`). The handshake asks `web.connected` first and uses the daemon the web UI is on. With none, and several listed: the one last used (`download_clients.deluge_daemon`, which a start and Test go by too), else `default_daemon`, else an error. Never the first, nor another because that one is down: its list would read as every download removed. Each add looks again, since the browser can switch it. `web.get_host_status` may never say "Connected" of a name with several addresses (`localhost`).
- **A daemon that restarts alone leaves the web UI unconnected for good** (a crash, Stop Daemon, separate systemd units), and every daemon call then hangs. Only `web.connected`, which the web process answers itself, tells. `connected_rpc` asks it before a call when the last answer is over 5 s old (callers with a shorter limit than the 15 s request timeout would never reach a retry) and after a transport error. A hang with the daemon connected is not retried. `web.connect` answers `null` and no error when the daemon is down, so the handshake asks again and names it ("Deluge daemon not connected", a `client_unreachable` sign).
- **No list in a daemon's first 30 seconds** (`check_settled`, "Deluge daemon still starting"). Deluge takes calls before its torrents are loaded and lists the rest as absent, which ended every grab on it as removed. `net.on_tick_counter` (two a second) gives its age, whoever connected it. Adds, removes and Test don't wait.
- **Removing an unfinished torrent can break Deluge** (2.2.0, `TorrentManager.remove`). A torrent with nothing left to download leaves the `queued_torrents` set; a file wanted again while it is paused or queued makes it unfinished without putting it back, and `core.remove_torrent` then raises halfway. The dead entry hangs every list and stops Deluge saving its torrent list, so its restart loses the torrents added since. So the picker only pauses, in the preview and when the metadata came late (`handlers::grab::stop_until_confirmed`): skipping every file, as on qBit, counts as finished. And `delete` pauses and rechecks an unfinished torrent first (`make_removable`: Deluge puts back a torrent it sees checking). Known gap: with the whole session paused Deluge never sees it checking.
- **Label plugin required for scoping.** Off by default; the handshake turns it on. Ask `core.get_enabled_plugins`: `web.get_plugins` still names the last daemon's after a move. The web process learns the new methods by itself a moment later (`rpc_once_known` waits).
- **A label is lower case and `[a-z0-9_-.]`** (`label_id`, `label_error`; the plugin's error text leaves out the dot).
- **An empty list has to prove itself** (`label_state`). With the plugin off or the label removed it is `{}` and no error, and `label.*` still answers with the plugin off; only `core.get_filter_tree` tells. A removed label is made again and put on the torrents last seen under it (in memory, so not across a restart). A list is short until the last one has it: `label_lock` keeps lists out meanwhile, and `label_owed` has the next list finish a repair that was cut off.
- **Ryokan reads an http(s) link and sends the file** (`read_release`). `core.add_torrent_url` waits for the link, adds the torrent even after the caller gave up, unlabeled, and can't follow a redirect to a magnet (Prowlarr's for a magnet-only release). It is left for links Ryokan can't open.
- **A resume is skipped, with no error, for a finished torrent at its stop ratio**, going by a copy of the state up to 5 s old: after a file is wanted again, read the state first. `resume` does, and looks whether it took. A mock doesn't show it.
- File-priority scale is **0/1/4/7** (Skip/Low/Normal/High), **NOT** qBit's 0/1/6/7. Writing `1` for "wanted" would set the file to Low priority. Ryokan writes 0 for skip and 4 for wanted.
- Duplicate-add detection is substring-matching on `"Torrent already in session"` / `"Torrent already being added"` (deluge-dev/#3507 — error code fluctuates across versions).
- **No `has_metadata` field** in `core.get_torrent_status` (live-probed against 2.x + Label plugin 0.3); proxy: `files` array non-empty.
- Every deserializer uses `#[serde(default)]` because `get_torrent_status` silently drops unknown keys rather than returning an error.
- `list_scoped` asks `core.get_torrents_status` for every key (empty key list), which is how `stop_at_ratio` / `stop_ratio` / `ratio` arrive for `seeding_done` (#228).

## Transmission quirks (`transmission/mod.rs`)

- **CSRF session handshake.** Every first request returns 409 + `X-Transmission-Session-Id` header that must echo on every subsequent request. Session ID rotates on daemon restart; mid-stream 409 means re-capture and retry once. The `send` helper handles both transparently.
- Auth is **HTTP Basic**, not RPC-level — wrong creds surface as 401, not an RPC envelope error.
- **Ryokan reads an http(s) link and sends the file** (`read_release`, `metainfo`). `torrent-add` with a link answers only once Transmission has read it, and adds the torrent, labeled, after the caller gave up: downloaded with no grab. A link goes along only when Ryokan can't open it. Every call also waits while Transmission moves a finished download to another disk, so an add gets 100 s (`ADD_TIMEOUT`), and one whose answer is lost is looked up by its hash.
- **Labels came in two steps.** 3.00 (rpc-version 16, still Debian 12's and Ubuntu 22.04's package) has them on `torrent-get` / `torrent-set` but silently drops them from `torrent-add`; 4.0 (17) takes them there too. An add asks `session-get` first and, below 17, labels the new torrent itself; a torrent that can't be labeled is taken back out (files kept) and the add fails. 2.94 and older have no labels, so Test and every add refuse them before anything is sent. Ryokan filters `labels.contains(self.label)` client-side (RPC has no server-side label filter).
- **Labels, file selection and seed limits are saved minutes after they are set** (352 s on 4.1.5): a daemon killed before that has the bare torrent. Both reconciles ask `why_unlisted` (`post_processing::unlabeled`) before ending a grab the list lacks: a torrent with no label, on a daemon younger than the grab, is owed the rest and then labeled again. One picked by hand (`files_picked`) ends instead. **A stop is saved at once**, so the picker's torrent comes back labeled, complete and wanting no file: `lost_pick` sends the row's `picked_files` again, unless a pass saw a person untick them all (`drop_pick`). `files-wanted: []` means every file.
- File-selection is **0/1 (unwanted/wanted)** via parallel `files-wanted: [idx]` / `files-unwanted: [idx]` arrays. Priority high/normal/low is a *separate* axis Ryokan deliberately doesn't touch.
- Duplicate-add surfaces as `torrent-duplicate` key inside `result: "success"` envelope (not as an error). No message parsing.
- **Completion is `percentDone >= 1.0`**, NOT `isFinished`. `isFinished` means "hit seed ratio/time target" (user-defined stop condition), not "download complete." It feeds `DownloadItem::seeding_done` together with the ratio fields (#228); `list_scoped` also makes a best-effort `session-get` for the daemon's global ratio limit.
- Status codes 0..=6: 0=Stopped, 1=Queued-to-verify, 2=Verifying, 3=Queued-to-download, 4=Downloading, 5=Queued-to-seed, 6=Seeding.

## rtorrent quirks (`rtorrent/mod.rs`)

In **`src/services/download_client/rtorrent/AGENTS.md`**: what a load answers, a release's link, a pack's own folder, when an item is finished, and removing its files.

## SAB quirks (`sabnzbd/mod.rs`)

In **`src/services/download_client/sabnzbd/AGENTS.md`**: the add and its category, history paging, what a `Failed` job is, and a Retry's new `nzo_id`.

## Live-smoke tests

Each impl ships a `#[ignore]`d `live_smoke` test that exercises the full trait surface against a real client on localhost. Run with `--ignored` *and* the corresponding env var set:

| Var | Default password / config |
|---|---|
| `RYOKAN_QBIT_E2E=1` | `QBIT_PASS=adminadmin` (qBit-on-first-start default) |
| `RYOKAN_DELUGE_E2E=1` | password from settings |
| `RYOKAN_TRANSMISSION_E2E=1` | settings creds |
| `RYOKAN_RTORRENT_E2E=1` | (no auth) |
| `RYOKAN_SAB_E2E=1` | `RYOKAN_SAB_URL=http://localhost:8080`, `RYOKAN_SAB_API_KEY=<key>`, `RYOKAN_SAB_CAT=ryokan-test` (no usable default for the API key — SAB requires one) |

CI never runs these — they're for hand-validation when touching a client impl.

## Routing, resolution order in full

The same ground as "Multi-client routing pool" above, as the root notes had it, with the fallbacks spelled out.

`AppState::client_for_source` resolves, for an indexer, the Nyaa card or a direct feed:

1. **The source's pin**, if its client is in the pool and takes the source's protocol. Turned off, or of the other protocol: an `Err`, logged once in six hours. The client form also refuses a Type change that would strand a pin (`pins_it_would_strand`), and `download_clients::update` clears the grab stamps of a client that changed protocol.
2. **Per-protocol default**: torznab and Nyaa → `default_torrent_id`; newznab → `default_usenet_id`. Unknown indexer kind / not in cache snapshot → torrent default.
3. `Err(NO_DOWNLOAD_CLIENT)`, "Download client not configured".

`default_download_client` returns the **torrent** default: every caller that wants only a default is torrent-flavored (manual grabs, library re-grab, RSS's "is anything configured" gate). **A search's "is anything configured" check is `upgrade::grab_routes(state, &cfg)`**, the clients a grab could go to (the Nyaa card's while Nyaa is searched, and each indexer's): asking for the torrent default refused every auto-search and upgrade pass of a setup with SABnzbd alone. A found release with no client to go to (a Nyaa torrent in that setup) is passed over for the next one.

`grabbed_torrents.download_client_id` is stamped at grab time so post-processing routes back through the same client even if defaults change.
