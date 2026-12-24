# Configuration

This page describes Ryokan's settings. It follows the sections under **Settings**, in sidebar order.

General, Connections and Quality & Releases each have a **Save** button at the top of the page, and Ryokan asks before you leave with unsaved changes. In the other sections, Ryokan saves each add, edit or delete as you make it. Nothing needs a restart.

A dimmed setting doesn't do anything because a setting it depends on is off. Hover over it to see which one.

## General

### Media Library

- **Media root path**: where imported episodes go, as a path inside Ryokan's container. In the quick start it is `/srv/media/anime`, the same path as on the host.

### Post-Processing

- **Enable post-processing**: rename finished downloads and place them in the library, with artwork and the [files your media server reads](#media-server-files). It needs a media root and a download client.
- **File operation mode**:
    - `hardlink` (default): the torrent keeps seeding and no extra space is used. Across filesystems, Ryokan copies instead.
    - `copy`
    - `move`
- **Import subtitle files**: off by default. When it's on, Ryokan places subtitles that come with a download next to the episode and names them after it, keeping their language, for example `Show - S01E05 - Title.en.ass`. Deleting or replacing the episode removes them too. **Subtitle file extensions** sets which files count (`srt` and `ass` by default).

    A subtitle belongs to a video when one of these is true:

    - its name starts with the video's name
    - its folder is named after the video, as in a pack's `Subs/` layout
    - it has the same episode number (a special's number isn't an episode's) and isn't named after another video in the download

    Otherwise, if a download has only one video, every subtitle goes with it. When two videos have the same name in different folders, a subtitle goes with the nearer one. Ryokan numbers duplicates.

- **Give up on stuck imports after (hours)**: if Ryokan still can't find a video file to import this long after a download finished, it marks the download failed and puts the release on the blocklist under **Activity → Blocklist**. Remove it from there to grab it again. Default 24. `0` means it never gives up. The usual cause is that Ryokan can't see the download folder. The same limit applies to a grab Ryokan can't match to a download in the client, which can happen when an indexer gives no info hash. Ryokan then stops waiting for it without blocklisting the release, leaves the client alone, and the episode can be searched for again.

### File naming

Three templates set where an import goes:

| Template | Default | Applies |
|---|---|---|
| Series folder | `{series.title}` | once, when the series is added |
| Season folder | `Season {season.number:00}` | on every import |
| Episode file | `{series.title} - S{season.number:00}E{episode.number:00} - {episode.title}{ext}` | on every import |

**Reset** restores the default. Changing a template never renames what's already in the library.

The episode template must include `{episode.number}` and end with `{ext}`. Ryokan won't accept a template it can't read the episode number back from. Some templates work for most series but not for every one with a number in its name. Ryokan accepts those with a warning, and gives the files it would misread the default name.

| Token | Renders |
|---|---|
| `{series.title}` | Series title in your preferred title language |
| `{series.year}` | Premiere year |
| `{season.number}` | Season number, always 1. `{season.number:00}` pads to `01` |
| `{episode.number}` | Episode number. `:00` pads to `01`, `:000` to `001` |
| `{episode.absolute}` | Episode number counted across all seasons: `019` for episode 7 of a second season that follows 12 episodes. `:000` pads |
| `{episode.title}` | Episode title |
| `{quality.full}` | Resolution and source, like `1080p WEB-DL` |
| `{quality.resolution}` | `1080p`, `720p`, etc. |
| `{quality.source}` | `BluRay`, `BluRay Remux`, `WEB-DL`, `WEBRip`, `DVD`, `HDTV` |
| `{group}` | Release group |
| `{ext}` | File extension, including the dot |

Ryokan renders names by these rules:

- Ryokan leaves out a token with no value, along with its brackets or separator, so `[{group}]` never leaves an empty `[]`.
- `{episode.absolute}` is empty for specials, and for a sequel until its metadata has refreshed once. Put it after the episode number, as in `S01E07 - 019`.
- A file holding several episodes gets the range in its name: `S01E05-E06`, or `05-06` after a dash.
- Characters that file names can't contain (`/ \ : * ? " < > |`) become `_`.
- If a name is too long for the filesystem, Ryokan shortens it at the series title.
- On Windows, a warning appears when the sample path is longer than 260 characters.
- Quality and group come from the grabbed release, or from a manual quality override on the episode.

### Grabbing

- **Interactive file picker**: **Batches only** (default) opens the file picker when you grab a multi-file torrent. **Never** grabs everything with one click. Usenet releases always download whole.
- **Search for monitored episodes when a series is added**: on by default.
- **Search when monitoring is widened**: search for episodes that become monitored when you change a series' monitoring. Off by default.
- **Add the series to the library when grabbing from Search**: on by default. When it's off, Ryokan sends the grab but doesn't track the series.
- **Remove and blocklist detected misgrabs**: on by default. When the files in a download clearly belong to a different series, Ryokan removes the download, blocklists the release and searches again. When it's off, the download stays in the client and isn't imported, and System → Misgrabs lists it.
- **Search again after a failed download**: on by default. When the download client reports a download as failed, Ryokan blocklists the release, removes the download and searches for another. An episode that already has a file only gets an upgrade of it. It stops after three failures for one series in a day. Downloads that fail together, as when your news server is down, count as one failure.

Ryokan leaves a download alone when the client only flags it with a warning, such as qBittorrent's "missing files", or when SABnzbd fails a job but doesn't blame the release, such as on a full disk. It stays in **Activity → Queue**.

When SABnzbd couldn't get a release's NZB file, for example because you reached the indexer's daily limit, Ryokan searches for another release but doesn't blocklist this one.

For the first 15 minutes after a restart, Ryokan doesn't mark anything failed or give up on it.

Ryokan doesn't retry a failed *import*. Check the logs for what went wrong.

A SABnzbd client has a **Remove failed downloads** box (on by default) that also removes a failed download from it, and a **Remove wrong downloads** box (on by default) that does the same for a misgrab.

### RSS

- **Enable automatic RSS sync**: check RSS feeds on a schedule and grab matching releases. Each indexer also has its own RSS switch under **Settings → Indexers**. While this one is off, Ryokan doesn't check any of them.
- **RSS sync interval (minutes)**: default 15, minimum 1, maximum 60.

### Display

- **Preferred title language**: `romaji`, `english` or `native`. This sets the title the UI shows and `{series.title}` uses. Searches match all three. If the [Nyaa card](#nyaa)'s **Skip Japanese, Chinese and Korean titles in automatic searches** is on, automatic searches don't look for the native title in Nyaa's English-translated category. Ryokan asks your other indexers for a title in Japanese, Chinese, Korean or another non-Latin script only when the Nyaa card is set to all anime, or when a custom query token, release group or alternate title of yours is in such a script.

### Backups

- **Scheduled backups**: off by default. Daily or weekly, Ryokan saves its database, encryption key and, if you tick it, cached artwork to the backup folder. Manual backups and restores are under [System → Backup](system.md#backup).
- **Backup folder**: a path inside Ryokan's container. Empty means a `backups` folder next to the database (`/data/backups` in Docker). A folder on another disk is safer.
- **Backups to keep**: older scheduled backups are deleted after each new one. Default 7. Ryokan never deletes the backups it takes automatically before a restore.

### Recycle Bin

- **Recycle bin path**: empty by default, which makes deletes permanent. Set a folder (a path inside the container) and Ryokan moves deleted episodes, removed series, and files replaced by an upgrade there instead. Restore them or delete them permanently from **Library → Recycle Bin**.
- **Purge after (days)**: recycled items older than this are deleted. Default 14. `0` keeps them until you empty the bin.

How the recycle bin behaves:

- Put the bin on the same filesystem as the media root, so the move is instant and keeps hardlinks to seeding torrents. In Docker, that means a folder under the same volume line as the media root, for example `/srv/media/recycle` next to `/srv/media/anime`. With a volume line of its own, the bin gets a full copy of every file, even on the same disk.
- If Ryokan can't write to the path, it refuses deletes until you fix or clear it. A finished upgrade waits too, with the old file still in your library, and is imported once the bin works again. The same goes for a bin on another disk with no room for the old file. If it's the old file itself that can't be moved, such as one in a folder Ryokan can't write to, Ryokan tries again after 15 minutes, and then less often, up to every 2 hours.
- If an episode in your library is a symlink, only the link is moved or deleted. The file it points to stays where it is, and so does its download.
- If part of a series folder can't be deleted, such as a folder your media server made as another user, everything else still goes to the bin and Ryokan tells you what stayed. Delete the files that stayed before you restore the series folder.
- An item that can't be deleted from the bin doesn't stop the others from being purged. The **Cleanup** task on the System page names it.
- Restoring puts the files back. It doesn't re-add a torrent that was removed from the download client.

### About

This shows the Ryokan version and the licenses of what it includes.

## Connections

- **External Accounts**: link an AniList or MAL account to add the shows on your watch list to the library. See [External accounts](external-accounts.md).
- **Sync interval (minutes)**: how often the watch list is checked. Default 30, minimum 15, maximum 10080 (7 days).
- **Media Server**: your Jellyfin, Emby or Plex server, which Ryokan asks to refresh its library after each import. Pick the **Type**, then enter its URL and API key. For Jellyfin in the same compose file, the URL is `http://jellyfin:8096`. Otherwise use the address you open the server with in a browser. Emby keys are under **API Keys** in its server settings. For Plex, paste your X-Plex-Token in the API key field. Ryokan connects to one media server at a time.
- **Sonarr API** and **Radarr API**: let Seerr request anime from Ryokan as if it were Sonarr or Radarr. Prowlarr, Bazarr and [other tools](other-tools.md) use the same keys. The APIs are at `/api/v3/` and `/radarr/api/v3/`, and each has its own key. Turn on **Enable Scan** in Seerr to see download progress there.
    - **Season numbers** (Sonarr API): the site Seerr takes its series metadata from. Leave it on **TMDB** unless you changed the metadata provider in Seerr to TheTVDB. The two sites number seasons differently: season 2 of Bleach is Thousand-Year Blood War on TMDB and part of the first series on TheTVDB. With the wrong one, a request can add another season than the one you asked for.
    - A request for one season of a show that is a single entry on AniList, like One Piece, monitors that season's episodes only.
    - Ryokan refuses a request that isn't for an anime, and Seerr shows it as failed. A new anime can be refused too, until the ID lists Ryokan uses have it: Ryokan then adds it only when AniList has exactly the same title (and the same year, for a film). Add it from **Add New** instead. Leave **Anime Series Type** on **Anime** in Seerr's Sonarr server, since Ryokan can't tell a new anime from other shows without it.

### Media server files

Ryokan keeps every season as its own show, numbered from episode 1. Media servers look shows up on TMDB or TVDB, where a second season is usually season 2 of the first one's show. Left alone, they show a sequel under its first season's episodes or don't recognize it at all. So Ryokan writes small files into the library that tell the server what each folder is.

The switch for them is on the **Media Server** card, and it's on by default. Turn it off and Ryokan stops writing them. The ones already in the library stay, and artwork is still written.

- **Write NFO files**, for Jellyfin and Emby: a `tvshow.nfo` and a `season.nfo` in each series folder and an `.nfo` next to each episode.
- **Write Plex match files**, for Plex, which doesn't read NFO files: a `.plexmatch` in each series folder. It tells Plex which show on TMDB the folder belongs to, and the season and episode of each file there, so a sequel shows up as a later season of its show. For a film, or a series Ryokan can't place on TMDB, the file only gives the year and Plex goes by the folder name.

Ryokan writes these files after every import. For a show that's already in the library, press **Refresh and scan** on its page, or select shows in the library and press **Refresh selected**.

A `tvshow.nfo`, `season.nfo` or `.plexmatch` that you or another program wrote is left alone, and so are pictures such as `poster.jpg`. Ryokan only replaces its own. To get Ryokan's version, delete the file. The next import writes it.

!!! note "Shows numbered differently on TMDB"
    A show whose episodes have other numbers on TMDB, which is most sequels, has no episode descriptions in Jellyfin and Emby. Ryokan tells the server not to look them up, because it would fetch the first season's.

If your media server shows a sequel's episodes wrong, see [Media server](troubleshooting.md#media-server).

### Saved passwords and keys

Ryokan never shows a saved password or key again. The field shows **[set; leave blank to keep]**.

- Leave it blank to keep the saved value.
- Type a new value to replace it.
- Press **Clear** to remove it.

If you change a service's address (host, port, or http to https), type the password or key again. Ryokan won't send a saved secret to a new address.

For a webhook, a saved header shows `********` for its value, and a saved URL shows only its host.

## Download Clients

Add one or more of qBittorrent, Deluge, Transmission, rTorrent and SABnzbd. Setup notes for each are on the [Download clients](download-clients.md) page.

There is one **Default client** for torrents and one for Usenet. Grabs from Nyaa and torznab indexers go to the torrent default, and grabs from newznab indexers go to the Usenet default.

## Indexers

An indexer is a place Ryokan searches. Nyaa is built in. Add torznab and newznab indexers (usually through Prowlarr or Jackett) and direct RSS feeds, such as SubsPlease, here. [Prowlarr](other-tools.md#prowlarr) can add its indexers for you.

Each indexer has some optional fields:

- **Categories**: leave blank and Ryokan asks for Anime (5070), plus Movies (2000) for a film and XXX (6000) for an adult title. If the indexer offers none of those, Ryokan asks for its movie, TV or adult categories, and leaves an indexer alone when it only has music, books or games. If you fill it in, Ryokan sends these comma-separated category ids on every search and RSS poll. Click a category in the edit form's list to add or remove it. Automatic grabs skip music, books, games and software whatever the title says, and take a release filed only as adult for an adult title alone. Interactive search still lists them, so you can pick one yourself.
- **Download client**: sends this indexer's grabs to a specific client, for example one with its own seeding rules.
- **Download whole torrents**: for trackers that don't allow partial downloads. Everything in a torrent is downloaded and seeded, and only the episodes you need are imported. It's on for AnimeBytes, BakaBT and U2 when you add them from the list, and for the indexers you had marked as a private tracker when you updated to 2.6.0.

### Nyaa

You can't remove the Nyaa card, but you can click it to:

- turn it off. Automatic and interactive searches then skip Nyaa and its RSS feed stops. The Search page keeps working.
- turn its RSS feed on or off
- choose between English-translated releases and all anime for automatic grabs
- skip Japanese, Chinese and Korean titles in automatic searches. It's off by default. When it's on, automatic searches don't look for a title written in those scripts (or mostly in other non-Latin letters, such as Thai or Cyrillic) in the English-translated category, which saves many requests to Nyaa. A release there named only in Japanese, Chinese or Korean is then missed by automatic searches. RSS sync still catches one when it's posted, and interactive search finds it. To have automatic searches look for such a name anyway, add it under **Alternate titles** in the series' **Edit** dialog.
- send its grabs to a specific torrent client
- restrict searches to one uploader. A series can set its own under **Restrict to Nyaa uploader** in its **Edit** dialog.

### autobrr webhook

[autobrr](https://autobrr.com) can push new releases from tracker announce channels to Ryokan. The webhook has its own API key. Without one it's off.

1. Under **Settings → Indexers**, generate the API key.
2. In autobrr, add a **Webhook** action to your filter.
3. In its **Endpoint** field, enter the address autobrr reaches Ryokan at, followed by the **Webhook URL** from Ryokan. It looks like `http://ryokan:8978/api/webhook/autobrr?apikey=<your key>`. The key has to be in the address, because autobrr's Webhook action can't send it as a header.
4. Paste the **autobrr webhook body template** from Ryokan into the action's **Payload** field.

If you generate a new key later, change the address in autobrr too.

Name the indexer in Ryokan the same as autobrr's identifier for it, such as `animebytes`, so a push uses its download client and seed rules. A push from `nyaa` uses the Nyaa card's client.

A push is checked like an RSS release. Ryokan takes it only when its title names a series in your library, and the episode is monitored, isn't already downloading, and is missing or better than your file. A release you marked as failed is skipped, whatever hash it comes with.

A torrent push from an unknown indexer goes to the default torrent client without seed rules. Ryokan skips a push that isn't a torrent.

## Quality & Releases

These settings decide which release Ryokan picks when several match an episode. [How releases are scored](scoring.md) explains how they combine.

- **Preferred / blocked groups**: releases from preferred groups score higher, the first group on the list the most. Ryokan never grabs releases from blocked groups automatically. They still show in manual search, and last in interactive search on a series page.
- **Only grab from preferred groups**: RSS, automatic search, upgrades, batches and autobrr only pick up releases from preferred groups. Interactive search lists the others last. A series can have its own list instead, under **Only grab from groups** in its **Edit** dialog. See [Only grabbing from certain groups](scoring.md#only-grabbing-from-certain-groups).
- **Preferred resolution / source**: releases at the preferred resolution and source score highest. Others still match, with a lower score. Resolution outweighs source.
- **Cutoff source / resolution**: once a file reaches the cutoff, Ryokan stops looking for a better one. Upgrades don't go above the cutoff resolution, or the preferred resolution if that's higher.
- **Finished series**: a second cutoff for series AniList marks as finished. A common setup is WEB while a show airs and BluRay afterwards.
- **Propers and repacks**: what to do with a v2, PROPER or REPACK of a release you already have. See [Replacing a file you already have](scoring.md#replacing-a-file-you-already-have).
    - *Prefer and upgrade* (default): scores it higher, and replaces your file when it comes from the same group.
    - *Prefer, do not upgrade*: scores it higher only.
    - *Do not prefer*: ignores revisions.
- **Minimum Custom Format score**: automatic searches ignore releases that score below this. They still appear in interactive search. Blank means no minimum.
- **Upgrade until Custom Format score**: even at the quality cutoff, Ryokan replaces a file with a same-quality release that has a higher Custom Format score, until the file's score reaches this number. The default, 0, turns this off for any file scoring 0 or more.
- **Minimum Custom Format score increment**: how much higher the new release has to score for that kind of upgrade. Default 1.
- **Audio preference**: whether you want subs or dubs.
    - *Prefer Subs* (default): Ryokan never grabs a dub on its own, even when it's the only release of an episode. Dual-audio releases are fine, with a slightly lower score. See [Dubs](scoring.md#dubs).
    - *Prefer Dubs*: dubs and dual-audio releases score higher. Nothing is left out.
- **Automatic upgrade search**: once a day, Ryokan looks for better releases of the episodes you have.
- **Enable SeaDex release boost**: gives a large score bonus to the releases [SeaDex](https://releases.moe) recommends. A Custom Format that uses `SeaDexBest` overrides this switch.
- **Default custom query tokens**: words added to every search, such as `bd 1080p`. A series can set its own under **Custom query tokens** in its **Edit** dialog.
- **Search page order**: the Search page's starting order. **Best score** ranks each page of Nyaa's newest results by Ryokan's score. **Upload date** is Nyaa's own order, newest first. The menu also has seeders, leechers, downloads and size.

## Custom Formats

Custom Formats are [Sonarr-style](https://wiki.servarr.com/sonarr/settings#custom-formats) scoring rules. A release's score is the sum of the formats it matches.

- **Custom Formats list**: paste a release title into the test box to see which formats match and the total score. **Install Defaults** loads a set made for anime.
- **Import / Export**: Ryokan reads and writes Sonarr v4 Custom Format JSON, so you can paste formats from [TRaSH-Guides](https://trash-guides.info) or from Sonarr.

## Release Groups

This page lists what each release group usually releases, for example BluRay encodes for VCB-Studio. Ryokan uses it when a file name doesn't say whether the release is BluRay or WEB.

**Add Group** adds a row, and the pencil on a row changes it. You can also accept **Suggested mappings**. Rows you add or change override the built-in ones.

## API Keys

These are keys for other tools that connect to Ryokan. A key's scopes set what it can do. Each key's card has **Show** and **Copy** buttons.

- **calendar**: read the calendar subscription feed. The [Calendar](calendar.md) page builds the subscription URL for you.
- **search**: search Nyaa from another tool. It can't download anything.
- **library:read**: list the series in your library from another tool, or check whether one is there.
- **library:write**: add a series from another tool.
- **admin**: everything the other scopes allow.

For the requests the search and library scopes allow, see [Can I use the API directly?](faq.md#can-i-use-the-api-directly)

## Reset or wipe

- **Remove one series**: open its series page, click **Delete** in the toolbar, and confirm with **Remove from library**. Its files stay where they are unless you tick **Delete files**. Then its folder goes to the recycle bin if you have one, or is deleted if you don't, and its downloads are removed from the download client. If the folder also holds other seasons of the show, only this season's episodes go, with the artwork and trickplay images left in its season folder, and the rest stays. A file named after a different show stays too. The dialog says which before you confirm. For several at once, click **Select** on the Library page and tick the series (**Select all** appears beside it). **Delete** then asks whether to remove them from Ryokan, delete their files, or both, and can add them to your sync exclusions so a linked account doesn't add them back.
- **Wipe everything**: stop Ryokan, delete its data folder (`/srv/docker/ryokan` in the [quick start](quick-start.md)), and start it again. First-run setup runs again.
- **Forgot your password**: see [Reset auth](docker.md#reset-auth), or [the steps without Docker](from-source.md#reset-auth). Your library and linked accounts are kept.

## See also

- [Debug](system.md#debug): the **Force MAL/Tenrai fallback** and **Force Kitsu fallback** switches, on the System page.

---

*Page last edited: 2026-12-23.*
