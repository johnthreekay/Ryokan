# FAQ

This page answers common questions about Ryokan: how it compares with Sonarr, what it manages, its API, and backups.

## How is this different from Sonarr?

Sonarr treats anime as a special case of TV, while Ryokan only does anime.

- **Batches.** Ryokan finds a season pack with one search. Sonarr searches every episode separately.
- **Release names.** Ryokan reads fansub and BluRay-pack naming, absolute episode numbers and revisions (v2) by default.
- **Metadata.** Ryokan uses AniList, so seasons and titles match how anime is listed.
- **[SeaDex](https://releases.moe).** Ryokan can prefer the releases SeaDex recommends.
- **BluRay or WEB.** Ryokan tells them apart by the title and also by the release group, the file itself and whether the show is still airing.

## Is this a fork of Sonarr?

No. Ryokan is written from scratch in Rust. It follows some Sonarr conventions to better integrate with the existing *arr ecosystem.

## Can it manage manga, light novels, or webtoons?

No, only anime. They may come later.

## Can I run multiple Ryokan instances?

Yes, but each has its own database and library. If two use the same AniList account, they share its rate limit and will hit it. See [Troubleshooting](troubleshooting.md#anilist-per-account-cooldown-stuck-past-60s).

To use one library from several machines, run one instance and reach it over your network.

## Is Ryokan multi-user?

No, and there are no plans for it. To share your library with other people, use your media server. Jellyfin, Emby and Plex each have their own users, watch progress and parental controls.

## Can I use the API directly?

Yes. The API documentation is at `/api-docs`, and the OpenAPI file is at `/api-docs/openapi.json`. You need to be logged in to see either.

There are three ways to authenticate:

- **Your login session**, for the same endpoints the web UI uses.
- **The Sonarr / Radarr API keys** from **Settings → Connections**, for the endpoints Seerr and [other tools](other-tools.md) call. Send the key in the `X-Api-Key` header or as `?apikey=`.
- **Keys from Settings → API Keys**, for specific features. Send the key the same way. A **calendar** key reads the calendar feed at `/api/calendar.ics` (see [Calendar](calendar.md)). A **library:read** key, a **library:write** key and a **search** key are for the requests in the sections below. An **admin** key does everything the others do. Every other endpoint needs your login session.

### Listing your library with a key

`GET /api/library` lists every series with its AniList and MAL ids, whether it's monitored, and how many of its episodes have aired, are downloaded and are missing. Add `?search=frieren` to list only the series with that text in a title. This needs a **library:read** key.

### Searching with a key

`GET /api/search/page?query=frieren` searches Nyaa, like the Search page. Add `&p=2` for the second page of results. This needs a **search** key. It doesn't search your indexers and it can't download anything. While Nyaa is limiting requests, Ryokan refuses the search, so try again a few minutes later.

### Checking for a series and adding it with a key

Both requests take the series' AniList id as `anilist_id`, its MAL id as `mal_id`, or both.

- `GET /api/library/contains?anilist_id=154587` tells you whether the series is in the library. Check `in_library` in the response. This needs a **library:read** key.
- `POST /api/library/add` with the JSON body `{"anilist_id": 154587}` adds it. This needs a **library:write** key. To choose what's monitored, add `"monitor_mode"` with one of `all`, `future`, `missing`, `existing`, `future_seasons`, `sync` or `none`.

Adding a series that's already in the library changes nothing and returns `"created": false`, so a script can send its whole list every time.

If a MAL entry maps to two or more AniList entries, Ryokan refuses the add and lists them, so you can add the one you want by its `anilist_id`.

## Does Ryokan handle a file that holds two episodes?

Yes. Ryokan imports a release like `Title - 05-06` or `S01E05-E06` as one file named with the range, and both episodes count as present. Deleting the file removes both.

Only a release that covers both episodes will replace a file like that.

## Where do OVAs and specials go?

A special that comes inside a batch for a TV series, such as `Show - OVA 01` or `Show - SP1`, goes into a `Specials` folder in the series folder and is named `S00E01` style, which Jellyfin, Emby, Plex and Kodi recognize. It doesn't appear in the episode list.

Automatic search and RSS don't grab specials for a TV series. Use interactive search when you want one.

A series that is itself an OVA on AniList is treated like any other series.

## Can a .strm file stand in for an episode?

Yes. A `.strm` file is a small text file containing a link to a stream, which Jellyfin, Emby and Kodi play in place of a video. Ryokan counts a `.strm` in the series folder as that episode, so it won't search for it. **Library → Library Import** picks them up too.

Ryokan never opens the link. The series page shows **Stream link** where the file size would be.

An upgrade replaces a `.strm` like any other file. To prevent that, open the series page, click **Edit** in the toolbar, untick **Automatic upgrades** and click **Save**.

## How do I back up?

Use [System → Backup](system.md#backup). From there you can download, save, schedule and restore backups.

To back up the files yourself, stop Ryokan first and copy the whole data folder: `/srv/docker/ryokan` in the [quick start](quick-start.md), or the Docker volume otherwise. A copy taken while Ryokan is running can miss recent changes.

The data folder contains a hidden `.ryokan-key` file. Keep it with the database. Without it you have to link your AniList and MAL accounts again.

---

*Page last edited: 2026-12-23.*
