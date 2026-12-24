# How Ryokan works

This is a tour for anyone who wants to change the code. [CONTRIBUTING.md](CONTRIBUTING.md) covers building it and sending a pull request.

## Seasons and episodes

Ryokan gets its series from AniList, which has no seasons. When a show gets a second season, AniList adds a separate page for it, so Ryokan treats it as a separate series too. It gets its own folder, and its episodes start again at `S01E01`.

Release groups don't work that way. If the first season had 12 episodes, the first episode of the second one could come out as `S02E01`, as `S2 - 01`, or as `- 13`. A large part of the code exists to work out which series and episode a release really holds, and that's why so much of it deals with numbers and titles.

## What happens to a grab

1. Ryokan finds a release through a search (`services/auto_search`), an RSS feed (`services/rss`) or autobrr (`handlers/webhook/autobrr.rs`), or someone picks one by hand (`handlers/search.rs`, `handlers/grab.rs`).
2. It reads the release's title (`crates/release-title`) to work out which series it belongs to (`services/identify`) and which episodes it holds (`services/numbering.rs`).
3. It gives the release a score (`services/scoring.rs`). If you already have the episode, it also decides whether the release is better than your file (`services/source`).
4. It records the grab and sends it to the download client. Every grab goes through `services/grab_send.rs`, whichever way it was found.
5. When the client knows which files are in the download, Ryokan checks their names against the series (`services/misgrab`), because a title doesn't always match what's inside.
6. When the download finishes, Ryokan imports it into the library (`services/post_processing`). If it replaces a file, the old one goes to the recycle bin (`services/recycle`).
7. If the download fails or is removed before that, `services/grab_end.rs` closes the grab and frees its episodes, so they can be searched for again.

[`src/services/mod.rs`](src/services/mod.rs) has a line about each of the other services.

## Where things are

The pages and the API are in `src/handlers`, the work they start is in `src/services`, and everything that touches the database is in `src/models`. The interface is HTML from the server with a little htmx, so there's no frontend build: the pages are in `templates`, and the CSS and JavaScript are in `static`.

[`schema.sql`](src/models/migrations/schema.sql) lists every table. A test writes that file from the migrations, so after you change a migration, run `RYOKAN_WRITE_SCHEMA=1 cargo t schema_file` instead of editing it.

The `AGENTS.md` files are written for coding agents, but they're also the most detailed notes there are. Read the one in the folder you're changing, because it explains the code that looks wrong and isn't.

Some tests read the source code itself and fail when it breaks a rule, such as a color written outside a theme or a grab that skips `grab_send.rs`. The error tells you what to use instead.

## Words used in the code

| Word | Meaning |
|---|---|
| Entry | One AniList page. A season, a film and an OVA each have their own. |
| Cour | About 12 weeks of episodes. A season with two cours can be one entry or two. |
| Offset | How many episodes came before an entry's first one. With an offset of 12, the release numbered `- 13` is episode 1. |
| Batch or pack | A release with several episodes, sometimes from several series. |
| Special | An episode outside the normal count, such as an OVA on a disc. It goes in `Specials/`. |
| Grab | A release that was sent to a download client, and its row in `grabbed_torrents`. |
| Hash | A torrent's id, which a grab uses to find its download. SABnzbd uses job ids instead. |
| Tag | The row in `episode_quality_tags` that says what quality an episode's file is, or that it's still downloading. |
| Source | Where the video came from: Blu-ray, web, TV or DVD. |
| Custom Format | A rule that raises or lowers a release's score, as in Sonarr. |
| SeaDex | [releases.moe](https://releases.moe), a list of the best release of each anime. |
| Misgrab | A download that turns out to hold a different series than the one it was grabbed for. |
| Shim | The part of the API that answers like Sonarr or Radarr, for apps such as Seerr. |
