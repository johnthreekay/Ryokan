# services/download_client/AGENTS.md

`DownloadClient` is the trait abstraction over **five supported clients**: four BT clients (qBittorrent, Deluge, Transmission, rTorrent) and one Usenet client (SABnzbd). Multiple clients can be configured simultaneously and routed per-grab. Concrete impls live in `qbittorrent/`, `deluge/`, `transmission/`, `rtorrent/`, `sabnzbd/`, each with a `wiremock_tests/` sibling directory of HTTP-mock tests (distinct from the env-gated `live_smoke` tests in the parent `mod.rs`).

## Trait identity contract

- BT clients address torrents by **v1 infohash, lowercase hex at the trait boundary** — each impl case-munges internally for its wire format.
- SABnzbd has no infohash. SAB hands back an opaque **`nzo_id`** (e.g. `"SABnzbd_nzo_abc123def"`) when an NZB is added, and every subsequent op keys off that. There's no formula to derive `nzo_id` from the NZB URL.
- The trait method **`add_torrent_returning_id`** captures whatever opaque id the wire format uses and returns it — BT impls return the precomputed infohash unchanged; SAB returns the captured `nzo_id`. Callers persist the returned id on `grabbed_torrents.hash`. Subsequent ops receive that string as the trait's `info_hash` parameter and use it verbatim. Pattern lifted from Sonarr's `Download(...) -> string`.
- The 40-char-hex contract only applies inside the four BT impls' add paths.
- The `pick` callback in `add_torrent_with_file_filter` is `&mut dyn FnMut` (not generic) to keep the trait object-safe for `Arc<dyn DownloadClient>` storage on `AppState`.

**Every add method calls `check_release_url(url)?` first**, before any request: `add_torrent`, `add_torrent_paused`, `add_torrent_with_file_filter`, and any `*_returning_id` override. The URL comes from feeds, indexers and autobrr, and Transmission's `filename` / rTorrent's `load.start_verbose` would also read a local path on the client's machine. `test_helpers::assert_refuses_non_url_releases` is the per-client test; a new client gets one in its `wiremock_tests/add.rs`.

**Info-hashes are only ever real hashes.** Every source normalizes through `normalize_info_hash` (40 or 64 hex, lowercased; anything else becomes `""` or a 400): `nyaa::extract_hash`, the Nyaa RSS `nyaa:infohash` tag, the torznab `infohash` attribute, the autobrr payload, the interactive grab bodies. qBittorrent reads `hashes=all` as every torrent and `a|b` as a list, so its client also runs `check_info_hash` before any call that sends a hash (an empty hash on pause / resume / delete / seed rules stays a no-op, for hashless grabs). `wiremock_tests/control.rs::hashes_qbit_reads_as_many_torrents_are_refused_before_any_request` pins it.

## Multi-client routing pool

`AppState.download_clients` is a `DownloadClientsCache = Arc<RwLock<Arc<DownloadClientPool>>>`. The pool holds `clients: HashMap<i64, Arc<dyn DownloadClient>>` keyed by `download_clients.id`, plus `default_torrent_id` and `default_usenet_id` (the `is_default = 1` rows scoped per protocol — both can coexist).

Resolution helpers on `AppState`:

- `client_for_indexer(indexer_id)` — indexer's `download_client_id` pin → per-protocol default → None.
- `client_for_nyaa(nyaa_pin)` — `config.nyaa_download_client_id` → torrent default. **Always falls back to torrent** (Nyaa items are magnets / .torrent URLs).
- `client_for_release_with_id(indexer_id, nyaa_pin)` — the one a search result goes through: its indexer's client, or the Nyaa card's for a result with no indexer row. The automatic paths (series search, upgrade sweep, batch auto-grab) passed `None` to the indexer resolver for a Nyaa result, which reads no pin, so they sent it to the torrent default whatever the card said.
- `default_download_client()` — returns the **torrent** default. Every internal default-only call site is torrent-flavored; usenet routing always goes through an indexer pin or its protocol default.
- `client_by_id(id)` — direct lookup; returns None if the row was deleted from the pool mid-request.
- `resolve_grab_client(download_client_id, hash)` — used by post-processing's per-grab routing. Three-layer fallback: stamped id → SAB hash-shape heuristic (`hash.starts_with("SABnzbd_nzo_")` routes to ANY usenet client in the pool) → torrent default. **The hash-shape heuristic is load-bearing** for grabs predating the `download_client_id` stamp migration: without it, a NULL-stamped SAB nzo_id falls through to qBit's `delete` endpoint, qBit silently 200s on unknown hashes, and the symptom is "delete-from-disk leaves the SAB job alive forever."

`grabbed_torrents.download_client_id` is stamped at grab time so post-processing routes back through the same client even after defaults change. Don't introduce a "current active client" abstraction — the single-slot pre-pool shape is gone deliberately.

## `services::download_client::rebuild_clients_cache`

Call this from any handler that mutates the `download_clients` table (Settings → Connections add/edit/delete) so the pool sees the change. Reads all rows, builds an `Arc<dyn DownloadClient>` for each enabled row via the per-kind dispatcher, captures per-protocol defaults, and atomic-swaps the `Arc<DownloadClientPool>`.

**One rebuild at a time, from the table read to the swap** (a `REBUILD_ORDER` mutex inside the function; the Custom Format, indexer and notification-provider rebuilds have their own). Two saves a moment apart each rebuilt on their own, and the earlier save's rebuild, which had read the table before the later save committed, could swap in last: Settings showed the later save and every grab used the earlier one until the next save or a restart.

`download_clients::update` answers `RowNotFound` for a row that is gone and changes nothing (it used to clear the protocol's other defaults first), and `delete` / `set_default` start with `BEGIN IMMEDIATE`: both read before they write, and a deferred transaction that has read is refused the write lock at once in WAL mode ("database is locked") when another connection wrote meanwhile.

**"Download client unreachable" has three senders**, all through `notifications::emit_download_client_unreachable` (once an hour for each client): the Settings card's status probe, the probe at startup (`prewarm_dc_status_cache`, whose answer the card then shows from its cache for ten minutes), and `post_processing::run_once` when it cannot list a client that holds pending grabs. The card's probe was the only one, so a client down at startup, or one that died with nobody on that page, was never reported. **None is sent in the first 90 seconds after a start** (`notifications::DC_UNREACHABLE_STARTUP_GRACE_SECS`, against `AppState.start_time`, checked inside the function so it holds for every sender, and leaving no dedup stamp): Ryokan and its client usually start together, and each start of a compose stack reported a client that was listening seconds later. A client still down when that is over is reported by whoever asks next: the startup probe asks the ones that failed once more right then, and stores that answer in place of the first, and post-processing asks at its next pass.

**The Queue's Pause, Resume and Remove go to the client that listed the row** (`data-client`, sent back as `client_id`; `handlers::downloads::resolve_client_for_hash`). By the hash alone an item with no grab row went to the torrent default, which answers 200 for a hash it does not hold.

## Per-client scoping

Every impl has a distinct "things Ryokan added" filter so `list_scoped` never returns items from other tooling:

- **qBit**: `?category=<config.qbit_category>` (default `anime`)
- **Deluge**: Label plugin (auto-enabled on first connect; see Deluge quirks)
- **Transmission**: native labels, 3.00 or later (see Transmission quirks). There is no save-path fallback
- **rtorrent**: `custom1` field (the ruTorrent label convention)
- **SAB**: `cat=<label>` — same field doubles as the post-processing target directory selector; mirrors the qBit category convention

Set at add-time, read at list-time. The label / category / custom1 string comes from the `download_clients` row, NOT a global setting — multi-client setups can give each client its own label.

## Per-client `download_path`

Ryokan and the client don't always see the same filesystem (Docker volumes on different host paths, seedbox over SSHFS/NFS/rclone). Each `download_clients` row has a `download_path`: Ryokan's view of that client's download folder. Blank means both see the same paths and nothing is rewritten.

Post-processing maps a client's paths through `post_processing::client_paths` (`resolve`, then `ClientPathMap::apply`), which works out the client's side of the folder per item so a torrent saved in a subfolder of it keeps the subfolder: **`src/services/post_processing/AGENTS.md`** ("The Download path"). A path outside the client's download folder comes back unchanged, never silently rewritten, which would mask a wrong setting as a later "file not found".

`translate_client_path(path, client_save_path, local_download_path)` is the older, plain prefix swap and `per_client_download_path(&config)` reads `config.<client>_download_path`, the field of the single client slot from before rows. Their one caller left is the episode delete's inode-match fallback (`handlers::library::episodes`). Passing an item's own save path as the prefix, as post-processing used to, drops whatever lies between the download folder and the item.

Do not reintroduce a single shared global remote-path mapping.

## Selective downloads — two flows

There are two ways to add a torrent and pick a subset of files. Don't conflate them.

**1. Automated (callback): `add_torrent_with_file_filter`.** Adds the torrent running, waits up to **10s** for its file list (the user is waiting), runs the caller's `pick` closure over the file names and sets the rest to skip. Never added paused: a paused magnet fetches no metadata in Transmission. Callers send the `.torrent` link when the release has one, since it carries the file list (`grab_url` in `src/handlers/library/search/grab.rs`, auto-search's batch branch). Each impl handles its own wait-and-narrow loop and **must be idempotent on retry**: read each file's `wanted` flag back before changing it so a re-narrow doesn't clobber user edits.

**A list that has not come in time is `SelectiveOutcome::AwaitingFiles`, not the whole pack**, whose other films or seasons nobody grabbed. Grab paths add through `services::grab_narrowing::add`: it puts `narrowing_owed` on the grab's row, narrows and starts the download once the list is in (a task for 3 minutes, then every post-processing pass) and no import takes it before that. The grab is not refused instead, because a slow magnet of one episode comes this way too. Only qBittorrent holds the torrent meanwhile (quirks below); elsewhere all its files download until then.

**2. Interactive (preview→confirm): `add_torrent_paused` + `get_files` + `set_file_wanted` + `resume`.** Used by the grab picker (`handlers/grab.rs:329`). Preview adds the torrent paused, `get_files` lists what's inside, the user picks via the modal UI, confirm calls `set_file_wanted` then `resume`. Reads through `models::pending_grabs` (the preview persists rows there until confirmed/cancelled). The grab-sweep task GC's previews after `HEARTBEAT_TTL_SECS + SWEEP_INTERVAL ≈ 2 min` of inactivity. `pending_grabs::reserve` stamps the heartbeat before the paused add and `finish_add` stamps it again when the add answers, since rTorrent's add can wait 60 s for metadata; a row the sweep dropped mid-add makes the preview delete the torrent it added (unless another preview holds the hash) and answer 504. SAB has a private `add_torrent_paused_returning_id` so the impl can capture the `nzo_id` from the paused-add path.

**Neither flow narrows a download that is a grab's already.** Both change which files of a torrent are wanted, so their callers ask whose the release is first (`grabbed_torrents::pending_series_for_hash`): another series' download is refused before the client hears of it, and the series' own is added plainly, or in the picker only added to. The rule and its callers: **`src/handlers/library/AGENTS.md`** ("Removing a series", the second-grab line).

Distinct from `services::auto_expand` (sibling-series detection inside a batch pack — different problem, different code path).

## `Warning` vs `Errored` (the client's failure report)

`DownloadItemState::Errored` is the client's own failed-download verdict, Sonarr's `DownloadItemStatus::Failed`, and post-processing acts on it (the grab fails with `failure_reason = 'client_error'`, the release is blocklisted, the item is removed **with its data** when the client row's `remove_failed` switch is on (Sonarr's per-client Remove Failed Downloads, default on, `set_remove_failed`), a replacement is searched for; see the root AGENTS.md). Only a SABnzbd `Failed` that is a verdict on the release earns it. qBittorrent `error` did until the owner moved it to `Warning` (2026-12-18). Everything a client reports as a problem it may recover from is `DownloadItemState::Warning` (Sonarr's `Warning`): neither `is_complete` nor `is_errored`, so post-processing waits, the stall clock does not start, and the Downloads page shows the client's own state string. The mapping per client:

| Client | `Errored` | `Warning` |
|---|---|---|
| qBittorrent | never | `error` (a full or read-only disk puts every active torrent there at once) and `missingFiles` (what every torrent flips to when the download path is unmounted) |
| SABnzbd | history `Failed`, but for the next cell and `NotFetched` (`HistorySlot::failure`) | `Failed` for want of disk room, for a folder or a move SAB could not make in the completed folder, or for an abort of its own. An unknown history status is `PausedComplete`, so the import runs and the #205 stall timer is the backstop |
| Transmission | never | `error == 3`, a local error ("No data found! Ensure your drives are connected", disk full, permissions). Tracker warnings and errors (1, 2) map by status as usual, and `tx_seeding_done` uses the same split: class 3 holds the finished-seed sweep back, a tracker warning does not |
| Deluge | never | `Error` |
| rTorrent | never | stopped in every sense (`!is_active && !hashing && !is_open`) with a non-empty `d.message` |

A new state that Sonarr does not fail belongs in `Warning`; the errored branch deletes data, and a false positive there costs the user a download that a remount would have brought back.

**`NotFetched`** (SABnzbd only) is a job whose NZB never came: an indexer's daily grab limit, an indexer that is down. `run_once` ends it in the errored branch, but the row is `removed` with `failure_reason = 'not_fetched'`: nobody tried the release, so it is not blocklisted. It counts for the loop breaker, and `redownload::search_replacement` blocks that release, and the series' others grabbed in the last 24 h, for its own search only (`block_not_fetched`), or it would take the same one again. Every start lifts a block a restart left.

## Seed rules and `seeding_done` (#28, #228)

`set_seed_rules(hash, SeedRules { ratio, time_minutes })` is called by `apply_indexer_seed_rules` right after an add from an indexer row that has a Seed ratio / Seed time. **Every grab path ends on `stamp_seed_rules`**, which makes that call and stamps the indexer and the flag on the grab's row: the automatic search, autobrr, RSS, the three interactive grabs, the file picker's commit, the upgrade search and misgrab Restore (which gives the re-added torrent its rules again). Until 2026-12 the two steps were written out at the first two only, so a tracker's ratio held or not depending on which path grabbed; `tests/grab_paths_audit.rs` fails on a file that writes a grab's row without the call (the Search page is exempt: Nyaa is not an indexer row). A newznab row's values are ignored: usenet has nothing to seed, and the flag would keep Ryokan from ever removing the job. `grabbed_torrents.respect_seed_rules` is set whenever the indexer has rules, whether or not the client has them yet, and every Ryokan-initiated client delete (episode delete, series remove, upgrade replace) skips a torrent carrying it. The #228 removal paths are the deliberate exception: `seeding_done` means the client's own rule is satisfied, and a move-mode import has nothing left to seed.

**Rules the client could not be given at the grab are owed** (`grabbed_torrents.seed_rules_owed`): a release listed without an info-hash, which most private trackers are, has no hash to set them by until post-processing adopts one, and a link slower than `SESSION_WAIT` fails the call at the grab (Prowlarr sends a site one request every 2 s, so a grab clicked during another search waits behind it). **The row owes them before the client is asked**: `AheadGrab::write` puts the indexer, `respect_seed_rules` and the owed mark on the row (`GrabAhead::indexer_id`), `stamp_seed_rules` writes them again first (for a row recorded after the send) and clears the mark once the client has the rules. The add and the wait for the session take up to 20 s inside the request, and a page reloaded or a process stopped in that time used to leave a row with no indexer, whose torrent the sweep deleted. `post_processing::seed_rules::deliver_owed` ends every `run_once` pass (post-processing off included): it sets them on each owed torrent the client lists, and one the client already stopped at its own limit (`seeding_done`) is resumed and given them again, because Transmission lifts the ratio limit of a torrent started past it. A torrent paused by hand is never resumed, nor one whose imported files are gone from the download folder (move mode). The finished-seed sweep leaves an owed row's torrent alone, since the limit it stopped at is not the tracker's. Owed ends with the indexer, its rules, or the torrent. A client with no per-torrent limits says so in `takes_seed_rules` (rTorrent) and is owed nothing.

What each impl can honor:

| Client | ratio | time_minutes | `seeding_done` |
|---|---|---|---|
| qBit | `setShareLimits ratioLimit` | `seedingTimeLimit` (minutes) | `pausedUP` / `stoppedUP` **and** `ratio >= max_ratio`, `seeding_time >= max_seeding_time*60`, or `now - last_activity >= max_inactive_seeding_time*60`; the `max_*` fields are the *effective* limits (-1 = none) |
| Transmission | `seedRatioMode=1` + `seedRatioLimit` | `seedIdleMode=1` + `seedIdleLimit`, which is **inactivity** minutes, not total seed time (never stops earlier than N minutes, can stop later) | `isFinished` (requested in the `torrent-get` field list), **or** stopped + complete + `uploadRatio` at the effective ratio limit (`seedRatioMode` 1 → `seedRatioLimit`, 0 → the daemon's `seedRatioLimit` from a best-effort `session-get`, 2 → never). 4.x sets `finished` for idle **or** ratio stops; 3.x only for idle, hence the ratio arithmetic (`tx_seeding_done`) |
| Deluge | `stop_at_ratio=true` + `stop_ratio` | not supported (debug log) | `Paused` + `is_finished` + `stop_at_ratio` + `ratio >= stop_ratio`; Deluge copies the global `stop_seed_*` config into each torrent's options at add time so these are effective values |
| rTorrent | **not supported**: the only per-item ratio command is the read-only `d.ratio`; ratio handling is per group in `.rtorrent.rc` (`group.seeding.ratio.enable`, `group2.seeding.ratio.max.set`, action in `group.seeding.ratio.command`). `set_seed_rules` returns `Err` without an RPC call (the earlier `d.ratio.max.set` did not exist and faulted on every grab) | same | `d.complete && !d.is_open && !d.is_active && d.ignore_commands && d.message == ""`: the default group action is `d.try_close= ; d.ignore_commands.set=1`, and the ignore flag is what tells a ratio close from a ruTorrent Stop (open) or a restart (closed, no flag); an item with a message is the errored shape. `d.ignore_commands=` is the optional 14th multicall column |
| SAB | n/a | n/a | always `false`; usenet leaves at import |

`DownloadItem::seeding_done` is what post-processing's finished-seed sweep acts on; it must only be true when the client itself ended seeding, never for a plain user pause or stop, because the sweep deletes the item with files. The switch is per client: `download_clients.remove_completed` (default on), set through `set_remove_completed` rather than the upsert form.

## qBit quirks (`qbittorrent/mod.rs`)

- `content_path` is exposed natively (≥2.6.1) — no common-prefix computation.
- File-priority scale is **0/1/6/7**; Ryokan only writes 0 (skip) or 1 (normal).
- qBit 5.x renamed pause/resume → stop/start. Impl tries the new names first and falls back to old without a version probe so 4.x and 5.x both work.
- **qBit 5.x duplicate-add returns `200 "Fails."`** indistinguishable from the body it uses for a malformed magnet. `add_torrent` disambiguates by probing `/torrents/info?hashes=<hash>` after a `Fails.` and reports `AddOutcome::AlreadyPresent` when the hash is in the session. Without this, every re-grab of an already-present torrent (RSS re-emissions, upgrade-sweep collisions, post-crash regrabs) hard-fails.
- `list_scoped` uses a 2s coalescing cache with single-flight election via `AtomicBool` + `Notify` + RAII `FetchFlightGuard`. The guard clears the in-flight flag on drop including the panic path so a panic inside the fetcher can't wedge the flag forever.
- Re-auth on 403 via session cookie.
- **A login is `200` with `Ok.` or `Fails.`; any other status is an error** (`403` is qBittorrent's ban on an address after repeated bad passwords, anything else a proxy or another server at the URL), and `test()` wants a 2xx from `/app/version` with a short, tag-free body. Only the `Fails.` body used to count, so the Test button answered "Connected: <error page text>" for a banned address, a 500, or a URL pointing at some other web app.
- **A refused login is remembered for 60 s** (`LOGIN_FAILURE_HOLD`, per client object): `Fails.`, 401 and 403 are answered from memory, and transport errors are not kept. A good login, `test()` and a Settings save (a new client) clear it. qBittorrent's failure count does not decay, so this slows a ban rather than preventing it, and every `test()` (the upgrade sweep and Wanted pre-checks included) is one real attempt.
- **`set_seed_rules` on a current qBittorrent, found against a real 5.3.0 (Web API 2.16.2) in 2026-12.** Two things kept every limit from landing while the grab was still flagged `respect_seed_rules`. (1) `setShareLimits` answers 400 "Missing required parameters: shareLimitAction, shareLimitsMode" without those two; the impl sends `Default` for both, which is what `torrents/info` reports for an untouched torrent (`share_limit_action`, `share_limits_mode`) and leaves the client's own choice in force. An older qBittorrent ignores them. (2) `torrents/add` answers before the torrent is in the session, and `setShareLimits` for a hash the session does not hold is a 200 that changes nothing, so a straight grab's limits went nowhere (the file picker's landed, its torrent having sat paused since the preview). `set_seed_rules` waits for the hash first (`wait_until_in_session`, up to `SESSION_WAIT`, 10 s) and is an `Err` when it never appears, which leaves the rules owed (above). Neither shows against a mock: check a change here against a real client (the scratch stack, `/mnt/media/demo-redesign/compose.yaml`) and read `ratio_limit` / `seeding_time_limit` back from `torrents/info`.
- **A request whose `Host` header names another port than qBittorrent listens on is a 401**, the same answer as a wrong password (host header validation; the domain list does not cover the port). Publishing the Web UI as `18080:8080` makes every login from the host fail: set `WEBUI_PORT` to the published port.
- **`setShareLimits` sentinels are `-2` = use the global limit, `-1` = no limit** (per the WebUI API docs). Before #228 the impl sent `-1` for every unset dimension, which switched off the user's global seeding-time and inactivity limits on each grab from a ratio-only indexer. `torrents/info` also carries `ratio`, `max_ratio`, `seeding_time` (seconds), `max_seeding_time` and `max_inactive_seeding_time` (minutes), `last_activity` (unix); all `#[serde(default)]` to "no limit" for old builds.
- **A release held under another category is refused, not adopted** (`already_present`). The list is the category's alone, so a duplicate add of a torrent under another one (added by hand, another app's, Ryokan's own category renamed since) was "already there" to the add and "not in the client" to everything after: recorded, then marked removed a minute later, on every search. The add answers with an error naming both categories and the torrent is left as it is. Deluge, Transmission and rTorrent re-label a duplicate instead; qBittorrent's is not moved because the torrent may be another app's, and what Ryokan follows it also removes. A client with no category lists everything and takes any.
- **The narrowing add is held at its file list** (`STOP_AT_FILE_LIST`): `stopCondition=MetadataReceived` stops the torrent the moment the list is in, before any file downloads, and `resume` starts it once the files are picked. `torrents/add` answers before the `.torrent` link is fetched, which may take 30 s. Read in the 4.6.7 and 5.3.0 sources; 4.5.0 stops only a magnet, 4.4 nothing.
- **When grabs vanish silently**: qBit's `POST /torrents/add` returns `Ok.` and fetches the `.torrent` async server-side. A silent fetch failure (tracker timeout, 404, etc.) masquerades as a Ryokan bug — check qBit's own logs first.

## Deluge quirks (`deluge/mod.rs`)

- **Two-step connect.** `auth.login(password)` establishes a session cookie but the freshly-authenticated session isn't connected to any daemon; every `core.*` call fails with `"Unknown method"` (NOT "not connected" — methods aren't even registered on the web process) until `web.connect(host_id)` runs. The single most common first-time integration failure.
- **An expired session answers `"Not authenticated"`** (code 1), not `"Unknown method"`: the web UI drops a session after `session_timeout` (3600 s) with no call and keeps the daemon, which is its own connection. `is_disconnect_error` logs in again and retries once.
- **A daemon that restarts alone leaves the web UI unconnected for good** (a crash, Stop Daemon, separate systemd units), and every daemon call then hangs. Only `web.connected`, which the web process answers itself, tells. `connected_rpc` asks it before a call when the last answer is over 5 s old (callers with a shorter limit than the 15 s request timeout would never reach a retry) and after a transport error. A hang with the daemon connected is not retried. `web.connect` answers `null` and no error when the daemon is down, so the handshake asks again and names it ("Deluge daemon not connected", a `client_unreachable` sign).
- **The handshake runs `web.connect` only when the web UI has no daemon**, since each one over a live connection leaks a daemon connection. The exceptions, an "Unknown method" answer and a Label plugin just enabled, need it to reload the method list.
- **No list in a daemon's first 30 seconds** (`check_settled`, "Deluge daemon still starting"). Deluge takes calls before its torrents are loaded and lists the rest as absent, which ended every grab on it as removed. `net.on_tick_counter` (two a second) gives its age, whoever connected it. Adds, removes and Test don't wait.
- **Removing an unfinished torrent can break Deluge** (2.2.0, `TorrentManager.remove`). A torrent with nothing left to download leaves the `queued_torrents` set; a file wanted again while it is paused or queued makes it unfinished without putting it back, and `core.remove_torrent` then raises halfway. The dead entry hangs every list and stops Deluge saving its torrent list, so its restart loses the torrents added since. So the picker's preview only pauses (skipping every file, as on qBit, counts as finished), and `delete` pauses and rechecks an unfinished torrent first (`make_removable`: Deluge puts back a torrent it sees checking). Known gap: with the whole session paused Deluge never sees it checking.
- **Label plugin required for scoping.** Bundled but disabled by default; the connection test enables it via `core.enable_plugin` when it sees `Label` in `available_plugins` but not `enabled_plugins`. Upstream Deluge bug: an enabled-but-not-restarted Label plugin leaves RPC methods unregistered on the web process for one session — re-call `web.connect` after enabling to force method re-registration.
- File-priority scale is **0/1/4/7** (Skip/Low/Normal/High), **NOT** qBit's 0/1/6/7. Writing `1` for "wanted" would set the file to Low priority. Ryokan writes 0 for skip and 4 for wanted.
- Duplicate-add detection is substring-matching on `"Torrent already in session"` / `"Torrent already being added"` (deluge-dev/#3507 — error code fluctuates across versions).
- **No `has_metadata` field** in `core.get_torrent_status` (live-probed against 2.x + Label plugin 0.3); proxy: `files` array non-empty.
- Every deserializer uses `#[serde(default)]` because `get_torrent_status` silently drops unknown keys rather than returning an error.
- `list_scoped` asks `core.get_torrents_status` for every key (empty key list), which is how `stop_at_ratio` / `stop_ratio` / `ratio` arrive for `seeding_done` (#228).

## Transmission quirks (`transmission/mod.rs`)

- **CSRF session handshake.** Every first request returns 409 + `X-Transmission-Session-Id` header that must echo on every subsequent request. Session ID rotates on daemon restart; mid-stream 409 means re-capture and retry once. The `send` helper handles both transparently.
- Auth is **HTTP Basic**, not RPC-level — wrong creds surface as 401, not an RPC envelope error.
- **Labels came in two steps.** 3.00 (rpc-version 16, still Debian 12's and Ubuntu 22.04's package) has them on `torrent-get` / `torrent-set` but silently drops them from `torrent-add`; 4.0 (17) takes them there too. An add asks `session-get` first and, below 17, labels the new torrent itself; a torrent that can't be labeled is taken back out (files kept) and the add fails. 2.94 and older have no labels, so Test and every add refuse them before anything is sent. Ryokan filters `labels.contains(self.label)` client-side (RPC has no server-side label filter).
- File-selection is **0/1 (unwanted/wanted)** via parallel `files-wanted: [idx]` / `files-unwanted: [idx]` arrays. Priority high/normal/low is a *separate* axis Ryokan deliberately doesn't touch.
- Duplicate-add surfaces as `torrent-duplicate` key inside `result: "success"` envelope (not as an error). No message parsing.
- **Completion is `percentDone >= 1.0`**, NOT `isFinished`. `isFinished` means "hit seed ratio/time target" (user-defined stop condition), not "download complete." It feeds `DownloadItem::seeding_done` together with the ratio fields (#228); `list_scoped` also makes a best-effort `session-get` for the daemon's global ratio limit.
- Status codes 0..=6: 0=Stopped, 1=Queued-to-verify, 2=Verifying, 3=Queued-to-download, 4=Downloading, 5=Queued-to-seed, 6=Seeding.

## rtorrent quirks (`rtorrent/mod.rs`)

- Speaks **XML-RPC** over HTTP to `/RPC2`.
- **Hashes are UPPERCASE on the wire.** Every `d.<method>` / `f.<method>` call keyed by hash takes uppercase-hex; conversion happens inside every helper, not at call sites — trait contract says callers pass lowercase hex.
- Every method takes a target, even `d.multicall2` (empty string as target).
- **Duplicate-add is silent** — `load.start_verbose` returns `0` on both fresh and duplicate adds. Ryokan pre-checks by listing hashes and returns `AddOutcome::AlreadyPresent` when known.
- **`d.complete` is never 1 for a torrent with a file skipped** (the picker, a narrowed pack): it counts every chunk. Such an item is finished once `d.is_partially_done=1`, `d.wanted_chunks=0` and `d.completed_chunks>0` (the last rules out the picker's all-skipped preview); the three are the optional 15th to 17th multicall columns and hold when stopped, closed and reloaded (0.16.29). Done seeding stays on `d.complete`.
- File priority is binary 0/1 (NOT Deluge's 0/4), BUT after setting priorities **you MUST call `d.update_priorities(<hash>)`** or the new priorities don't take effect. The single most common "my script sets priorities and nothing happens" bug in rtorrent automation.
- **`d.erase` does NOT touch disk** — per cmd-ref verbatim: "the data stored for the item is not touched in any way." Read `content_path` first, call `d.erase`, then recursively remove the FS path. Guard with `content_path != d.directory` so a multi-file torrent dumped at the save root doesn't nuke the entire download dir. Recursive remove runs in `tokio::task::spawn_blocking`.
- **A multi-file item's own folder is the one exception to that guard** (`safe_delete_target`, `d.is_multi_file=` in the delete's lookup). `d.directory.set` appends the item's name for a multi-file item, so a pack's `d.directory` is its own folder, the same path as its `d.base_path`: the guard read every pack as "dumped at the save root", erased it from the client and left all its files. The folder goes only when rTorrent says the item is multi-file **and** the directory's last part is the item's name; files put straight into a save root (`d.directory_base.set`) are still refused. Should the lookup with `d.is_multi_file=` fault, it is made without, and every item reads as single-file. **Written from the command reference in 2026-12 with no rTorrent to check against**: run `live_smoke_narrowed` against a real one and look at the folder on disk before trusting it.
- **A pack is reported in the other clients' shape** (`pack_save_path`): rTorrent's `d.directory` is the pack's own folder and `f.path` starts below it, so `list_scoped` gives the folder above as the save path, and `get_files` and the narrowing's `pick` put `d.name` in front of every file. The misgrab verdict, auto-expand and the import count that folder as part of a file's name; without it a right pack whose files carry only a group's short name was a misgrab. The three must change together: the import joins the save path and the file name. Same condition as the delete's own folder, so files put straight into a save root keep their bare names.
- `d.base_path` is empty on closed/stopped torrents and after rtorrent restart; fall back to `d.directory + "/" + d.name` when empty (a pack in its own folder: `d.directory` itself).
- During metadata fetch, `base_path` ends in `.meta` (also the signal metadata hasn't arrived); post-metadata it rewrites to actual content name. Poll `!base_path.ends_with(".meta")` at 500ms cadence, **60s budget** (longer than other clients — cold DHT legitimately takes longer).
- Wire tags: rtorrent returns `<i8>` for sizes / rates / most counters; the decoder accepts both `<i4>` and `<i8>`.
- Empty values come self-closed: rtorrent 0.16 answers a list call on an empty client with `<array><data/></array>`, and `<string/>` is legal too. `Parser::open_tag_or_empty` takes both forms; requiring `<data>` made every client with no torrents read as unreachable on the Downloads page.
- **No per-torrent seed limits.** See the seed-rules table above; do not reintroduce a `d.ratio.*.set` call, none exists in `command_download.cc`.

## SAB quirks (`sabnzbd/mod.rs`)

- **Endpoint shape**: `GET <base>/api?apikey=…&mode=…&output=json` for every call. The user's configured base IS the base — impl appends `/api`. `/sabnzbd` URL_BASE prefix is per-install (not default on linuxserver/sabnzbd, Ubuntu .deb, or most bare installs); users on the legacy prefix configure the base as `http://host:8080/sabnzbd`. Live-probed against linuxserver 2026-04-27.
- **No session/cookie auth** — apikey on every request; no equivalent to qBit's re-auth path.
- **Add response**: `mode=addurl` returns `{"status":true,"nzo_ids":["SABnzbd_nzo_..."]}`. **Empty `nzo_ids` array is ambiguous** — could be SAB's pre-queue dup detection (so we report `AddOutcome::AlreadyPresent` when a `mode=queue` scan finds a slot whose `url` matches) or could be a real failure (malformed URL, indexer auth issue) which we surface as an error rather than silent success.
- **No per-file selection** — NZBs are opaque blobs until SAB's post-processing extraction runs (outside Ryokan's reach). Impl no-ops `set_file_wanted` and returns `SelectiveOutcome::FullDownload` from `add_torrent_with_file_filter` — better than crashing the picker UI.
- **A narrowing add returns no `nzo_id`**, so a job sent through it would be recorded under a hash that never matches and marked removed after 60s. The grabs that narrow a pack to one series ask `search::grab::narrows_to_series` first, which is false for a usenet client, and `grab_narrowing::add` sends every other grab through `add_torrent_returning_id`. Only the file picker has no id: it opens only for a release with an info hash, which a newznab result never has.
- **Add paused**: `mode=addurl&priority=-1` adds at SAB's "Paused" priority (queue still processes but doesn't actively download). Suitable for the picker's metadata-wait + selection flow because the file list arrives instantly — NZB describes the file set up-front, no metadata handshake.
- **Storage path**: SAB returns `storage` on completed history slots — absolute path to the unpacked output dir. Queue slots have no `storage` until they move to history; `content_path` reads as empty until then. Post-processing's stale-mark grace window already handles this.
- **Auto-creates the configured category in SAB** if it isn't already there. Two entry points — both call the same `ensure_category` (`mode=get_cats`; if missing, `mode=set_config&section=categories&keyword=<cat>&name=<cat>&dir=<cat>`):
  - **`test()`** (Settings → Test connection button; also `upgrade::unreachable_routes` before every upgrade sweep and every Wanted Search all, so the check runs on a schedule too) — explicit, surfaces "(created category 'X' in SAB)" or "(warning: …)" in the version-string toast. Always probes; never short-circuits.
  - **First add per process** (`add_torrent_returning_id` / `add_torrent_paused_returning_id`) — defensive safety net for users who saved their SAB row without clicking Test. Cached via the `category_ensured` `AtomicBool` on `SabClient` so only the first grab pays the `get_cats` round-trip; subsequent grabs early-return. Failure (network blip, read-only `nzb_key`) is logged at `warn` and swallowed — the add succeeds and a process restart re-attempts.
- **Defensive `change_cat` after auto-create-on-add.** SAB's `set_config` writes the category to its config file with no documented guarantee that the write is visible to the very next `addurl` call in the same process (config reload propagation). When `ensure_category_cached_once` reports it just created the category, the add path follows up with `mode=change_cat&value=<nzo_id>&value2=<cat>` to re-tag the just-added queue slot. Without this, a fresh-install first grab can land in SAB's default bucket despite passing `cat=…` on `addurl`, repeating the very symptom auto-create is meant to fix. `change_cat` is queue-only per SAB 5.0 docs; for the add-path use case the just-added job is in queue. `change_cat` failure is logged but never fails the add. The `AlreadyPresent` path skips `change_cat` deliberately — the slot pre-existed our addurl call, so it's either tagged correctly already or was added by another tool we shouldn't overstep.
- **`set_config` parameter shape**: pass both `keyword=` (4.x) and `name=` (5.x) for the category identifier. SAB ignores unknown params, so passing both is safe across versions and removes the version-detection footgun. Live-probed against 5.0.1 (2026-05-02). Full SAB API key required (read-only `nzb_api_key` returns 401/403 on `set_config`); error surfaces with a hint to swap keys.
- **Post-import removal (#228)** is `delete(nzo_id, true)` (queue first, then `mode=history&name=delete&del_files=1`) plus unlinking the stamped `imported_source_paths`, because `del_files=1` no-ops when the history `storage` is the parent complete dir. Same belt and braces as the episode delete path.
- **History is paged** (`fetch_history`). `mode=history` with no `limit` answers one page of SAB's own `history_limit` (10 by default, jobs waiting to unpack counted in), and a grab whose job is past it reads as removed by the user. So Ryokan's category is paged to its end (`cat=` is exact, so the configured name and its lower case; SAB stores lower case), plus one unfiltered page for jobs SAB filed with no category. The queue has no such limit (`limit` 0 is all).
- **`Failed` jobs** (`HistorySlot::failure`). A job with no NZB has `report: "future"` and the link as its name. A plain `.mkv` that could not be moved has an empty `fail_message`: only `stage_log`'s `Unpack` entry tells, by naming the job's incomplete folder (`path`). An archive with no room says so in `fail_message`, translated to SAB's interface language, so only the English text is known (Sonarr's gap too). "Post-processing was aborted" is an exception in SAB's own code (the job's folder could not be made) or a person's abort, and "Failed to move files" is its sorter's: neither judges the release, so both are `Warning`.
- **Retry gives a job a new `nzo_id`** and drops the old one, but it keeps the job's name (and its link, which queue slots don't show). That name is the NZB's file name, often not the indexer's title, so `retried::remember` keeps it on the row (`client_name`) while the job is listed, and `retried::follow` moves a pending grab whose id is gone to the one listed usenet job of that name, or of the release's, whose id no grab ever had.
- **`list_scoped` diagnostic dumps `seen_categories=…`** when SAB returned slots but the filter dropped all of them — the actionable bit users compare against `configured_category=…` to spot the mismatch from logs alone. Cheap (one `String` allocation per dropped slot, only on the unhappy path).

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

`AppState::client_for_indexer_with_id` resolves:

1. **Indexer's `download_client_id` pin** if set and present in the pool.
2. **Per-protocol default** — torznab indexer with no pin → `default_torrent_id`; newznab → `default_usenet_id`. Unknown indexer kind / not in cache snapshot → torrent default.
3. None — caller surfaces "no download client configured."

`client_for_nyaa` reads `config.nyaa_download_client_id` then **always falls back to torrent default** (Nyaa items are magnets / .torrent URLs; usenet fallback would just trip the protocol guard at add-time).

`default_download_client` returns the **torrent** default — every internal default-only call site is torrent-flavored (manual grabs, library re-grab, RSS's "is anything configured" gate). Usenet routing always goes through an indexer pin or its protocol default. **A search's "is anything configured" check is `upgrade::grab_routes(state, &cfg)`**, the clients a grab could go to (the Nyaa card's while Nyaa is searched, and each indexer's): asking for the torrent default refused every auto-search and upgrade pass of a setup with SABnzbd alone. A found release with no client to go to (a Nyaa torrent in that setup) is passed over for the next one.

**`resolve_grab_client(download_client_id, hash)`** — used by post-processing's per-grab routing. Three-layer fallback:
1. The stamped client id, if it still exists in the pool.
2. **Hash-shape heuristic** — `hash.starts_with("SABnzbd_nzo_")` routes to ANY usenet client in the pool. Old grabs predating the `download_client_id` stamp migration have NULL stamps; without this branch, a SAB nzo_id sent to qBit's `delete` endpoint silently 200s (qBit ignores unknown hashes), and the user's symptom is "delete-from-disk leaves the SAB job alive forever."
3. The torrent default (legacy fall-through; correct for BT v1 infohashes).

`grabbed_torrents.download_client_id` is stamped at grab time so post-processing routes back through the same client even if defaults change.
