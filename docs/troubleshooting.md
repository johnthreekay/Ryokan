# Troubleshooting

This page lists common problems and their fixes, grouped by where they show up: downloads, searching, AniList, the library, the media server and startup.

## Things to check first

Most questions can be answered in one of four places:

- **System → Health.** Lists what's wrong with your setup, such as a download client that doesn't answer or a folder Ryokan can't write to. See [Health](system.md#health).
- **System → Logs.** Filter by the category for whatever went wrong: Grab, Auto Search, Nyaa, Download Client, Post-Process, AniList, and so on. See [Logs](system.md#logs).
- **Test** in each download client and indexer under Settings. Click a client or indexer to open it.
- **An episode's history.** Click an episode on its series page to see every release grabbed for it.

## Downloads

**Activity** in the sidebar has three pages:

- **Queue** shows what's downloading.
- **History** lists past grabs.
- **Blocklist** lists releases Ryokan won't grab again.

### SABnzbd downloads disappear from Ryokan but still download in SABnzbd

Open the SABnzbd client under Settings → Download Clients and click **Test**. It checks for the two usual causes:

- **SABnzbd doesn't have the category Ryokan uses.** It put the download in its default category, so the download isn't in Ryokan's queue. Ryokan still imports it, but leaves it in SABnzbd. Ryokan creates the category when you click Test, and again before a grab if you remove it in SABnzbd.
- **SABnzbd keeps no finished downloads in its history**, so Ryokan never sees them finish. In SABnzbd, set **History Retention** under **Config → Switches** to keep all jobs.

If the test reports `SAB rejected category creation: HTTP 403`, you gave Ryokan the NZB key. Use the full API key from SABnzbd's **Config → General → Security**.

### Episode shows "Importing…" forever

The download finished but the file hasn't been placed in your library yet.

- **Post-processing is off.** Turn it on under Settings → General. If it's off on purpose and the row still says "Importing…", reload the page.
- **The import is failing.** Check System → Logs, category `Post-Process`. The usual causes:
    - Ryokan can't write to the media root
    - the disk is full
    - Ryokan can't see the download folder at the path the client reports. See [Per-client download paths](download-clients.md#per-client-download-paths).
    - SABnzbd puts downloads into a folder they share. See the SABnzbd notes under [Download clients](download-clients.md). **Test** on the client tells you if this is the cause.

If it still can't find or read the files after 24 hours, Ryokan marks the download failed and blocklists the release. You can change that limit with **Give up on stuck imports after (hours)** under Settings → General. To try again, fix the cause, remove the release from **Activity → Blocklist**, and search again. The download itself stays in the client, so delete it there if you no longer want it.

If the problem is your library, Ryokan waits as long as it takes and imports once it is fixed. That covers a media root that is missing, like a network share that isn't mounted, a full disk, and a folder Ryokan can't write to. For a full disk or a folder it can't write to, **Activity → Queue** says so on the download. If the disk fills up in the middle of a pack, the episodes that fit stay in your library and Ryokan adds the missing ones once there is room. See [The library's disk or share isn't mounted](#the-librarys-disk-or-share-isnt-mounted).

Ryokan also waits when another video in the series folder already has the name the new file would get, and it isn't sure that it's the same episode. This can happen if your **Episode file** template leaves out the series name and the series is a second part: if your files are numbered through from the first part, `S01E12` can be its first episode. **System → Logs** names the file. If it's another episode, rename it to that episode's own number. If it's the same one, delete it. You can also add `{series.title}` to the template under Settings → General. Ryokan then imports the download.

### The library's disk or share isn't mounted

A share that isn't mounted often leaves an empty folder in its place. If your media root is missing or empty, or holds far fewer folders than it did, Ryokan takes it for an unmounted share. Until the library is back:

- finished downloads wait, and are imported once it's there
- episodes already in the library are not downloaded again
- Library Import and restoring from the recycle bin are refused.

Mount the library again, and restart the container if you use Docker. Nothing else is needed.

If the folder is right as it is, for example because you started over on a new disk:

1. Open Settings → General, change **Media root path** to a path that doesn't exist, such as `/none`, and save. Ryokan says it isn't accessible, which is fine here.
2. Change it back and save again.

Don't use another real folder for the first step, and don't leave the path blank. Ryokan would import finished downloads into that folder, or mark them as done without importing them.

**Files under the mount point.** Older versions of Ryokan could import into that empty folder. Those episodes are on the local disk, and you can't see them while the share is mounted. To find them, stop Ryokan, unmount the share, and look in the folder it's mounted on. In Docker, that's the folder on the host. Move what you find somewhere else, mount the share, and then move it into the library or delete it.

### Episode shows as downloading with nothing in the queue

The download ended, but the episode still says it's downloading. Ryokan won't search for it again while it does.

- **Wait, or press Refresh and scan** on the series page. Ryokan checks for this a few times a day and marks the episode missing again.
- **The download's client is turned off** under Settings → Download Clients. Ryokan keeps the episode as downloading until you turn the client back on.

### Finished downloads stay in the client

Ryokan removes a download once it has been imported and has finished seeding. If one is still there:

- **Remove completed downloads is off** for that client. Edit the client under Settings → Download Clients.
- **It's still seeding.** Ryokan only removes a torrent after the client stops it at a ratio or time limit. Set a limit in the client, and make pause or stop the action rather than delete. rTorrent needs a ratio group in `.rtorrent.rc`.
- **You paused it yourself.** Ryokan leaves those alone.
- **The import failed, or left files behind.** A download stays when some of its files were not placed in your library. That can be an import that failed part way, another season's episodes in a pack, extra episodes whose length doesn't fit the season their numbers point to, or episodes of a series you removed while the pack was downloading. The download holds the only copy of those files. System → Logs names them, under the categories `Post-Process` and `Library`.
- **It only just finished.** Ryokan checks every five minutes.

### Ryokan removed a download it decided was the wrong series

When the file names in a download clearly belong to another show, Ryokan removes the download, blocklists the release and searches again. **System → Misgrabs** shows what was caught.

If the release was right, click **Restore**. Ryokan adds it back and won't flag it again.

If one series keeps getting misgrabs, release groups probably call it something different from AniList. Open the series page, click **Edit** in the toolbar, add the name they use under **Alternate titles**, and click **Save**. Ryokan stops searching again automatically after three misgrabs for a series in a day.

To decide each case yourself, turn off **Remove and blocklist detected misgrabs** under Settings → General.

### A download is on the blocklist as "Unusable file"

Ryokan checks each file before it goes into the library. It refuses a file that has no video ffprobe can read, which is usually a broken or fake upload. It also refuses a release it chose by itself when the video is far shorter than an episode of the series.

The download stays in the client, so you can play the file and see. If it's fine, bring it in with [Library Import](manual-import.md).

### Files ending in .ryokan-tmp or .ryokan-new in the library

An interrupted import leaves these behind, for example after a power cut. Ryokan cleans them up once they're more than two hours old. A newer one may be a copy in progress, so leave it.

A `.ryokan-new` file is a complete episode that was about to replace an older one. When it came from a download that is still being imported, Ryokan finishes the job at its next start. Any other goes to the recycle bin if you have one. To keep it, rename it in the season folder: remove the leading dot and the `.ryokan-new` ending.

## Searching

### Search returns no results

Check System → Logs, categories `Search` and `Auto Search`. Common causes:

- **Your quality settings exclude everything on offer.** Loosen them under Settings → Quality & Releases, or use **Interactive search** on the episode to see everything.
- **Minimum Custom Format score** under Settings → Quality & Releases is filtering releases out of automatic searches. Interactive search still shows them.
- **An indexer is down.** Open each indexer under Settings → Indexers and click **Test**.

### Auto search saw releases but grabbed none

Automatic search only picks a release whose name contains one of the series' titles exactly. When it skips releases that came close, the toast says "looked close but none named the series exactly" and lists some of them. System → Logs has the full list.

If one is right, open the series page, click **Edit** in the toolbar, add that name under **Alternate titles**, and click **Save**. Then search again. See [What automatic search will and will not grab](scoring.md#what-automatic-search-will-and-will-not-grab).

When the toast says releases "came from a group the group filter leaves out", their groups aren't on your list. Check **Only grab from groups** on the series page (click **Edit** in the toolbar), or **Preferred groups** and **Only grab from preferred groups** under Settings → Quality & Releases. See [Only grabbing from certain groups](scoring.md#only-grabbing-from-certain-groups).

When it says releases "are dubs without the original audio", **Audio preference** is set to **Prefer Subs**, so Ryokan leaves dubs to you. Grab one from interactive search, or switch to **Prefer Dubs** under Settings → Quality & Releases. See [Dubs](scoring.md#dubs).

### Nyaa is limiting Ryokan

When Nyaa says Ryokan is sending too many requests, or that it's too busy, Ryokan's automatic searches, and the larger searches you start yourself, leave Nyaa alone for a while. That's as long as Nyaa asks for, or a minute when it doesn't say, and longer each time it happens again, up to 15 minutes. While they wait, **Search monitored episodes** says Nyaa is cooling down and when searches resume. The others find nothing until then.

Searches across a whole series or page wait, even when you start them: the daily upgrade search, searching when you add a series, requests from Seerr, **Search monitored episodes**, the magnifier on a season's header (**Grab the best batch**), and **Search all** and **Auto search** on the Wanted page.

Searches for one episode, or for a list you pick from, still go through: the Search page, **Interactive search**, **Auto search** on a single episode, and the search for a replacement after **Mark failed**. If Nyaa turns one of them away too, the larger searches wait a bit longer.

You don't need to do anything. Automatic searches pick up again on their own. If it keeps happening, check whether something else on your network searches Nyaa a lot, such as a second Ryokan or another app pointed at Nyaa.

### An adult title finds nothing

Nyaa keeps adult releases on sukebei, which Ryokan's built-in search doesn't cover. Add an indexer that carries them, such as sukebei through Prowlarr or Jackett.

If a search still comes up empty, run it in Prowlarr or Jackett directly. If it finds releases there, check that the indexer is enabled in Ryokan and passes its test. You can also set the indexer's **Categories** field yourself under Settings → Indexers.

## AniList

### AniList keeps returning 429 Too Many Requests

AniList limits how many requests it accepts each minute. Open the latest failure in System → Logs. Its detail line looks like this:

```
[limit=30 remaining=0 reset=1777813117 retry_after=6 ryokan_60s=27]
```

`ryokan_60s` is how many requests Ryokan itself made in the last minute.

- **`ryokan_60s` is low**: something else used up the limit, such as an anilist.co tab, a second Ryokan on the same account, or another tool.
- **`ryokan_60s` is close to 30**: Ryokan sent too many. That's a bug, so please report it.
- **`no rate-limit headers`**: the 429 didn't come from AniList's rate limit. It may be Cloudflare or a proxy in between.

### AniList per-account cooldown stuck past 60s

If syncs keep failing with 429 even though Ryokan is making very few requests, AniList has put your account in a longer cooldown. This can last hours.

1. Stop any other Ryokan using the same account.
2. Close any anilist.co tabs.
3. Don't press **Sync now**. Ryokan retries less and less often on its own.
4. Wait. The cooldown ends on its own.

Linking the account again doesn't help, because linking counts against the same limit.

## Library

### Episode or series deleted by accident

If you have a recycle bin set under Settings → General, click **Library** in the sidebar, then **Recycle Bin** under it. Each deleted episode or series folder has a **Restore** button. A season deleted from a folder it shares with other seasons is listed as separate episodes, with what was left in its season folder beside them.

Restoring a series folder brings back the files but not the library entry. Add the series again and Ryokan finds the files.

Items are deleted permanently after 14 days by default. If no recycle bin was set when you deleted, the files are gone.

### Ryokan won't delete an episode's file

"Not deleted: ... goes by another name than this series" means nothing in the file's name matches the series' titles or its folder. It may be a different show's file that ended up in this folder, so Ryokan doesn't delete it with the episode, doesn't replace it, and leaves it behind when you remove the series. Files whose series you picked yourself in Library Import aren't affected, unless the file was replaced or re-encoded since.

If the file does belong to the series, its group uses a name AniList doesn't have. Open the series page, click **Edit** in the toolbar, add that name under **Alternate titles**, and click **Save**. Then delete the episode again. If it belongs to another show, move it to that show's folder.

## Media server

### A sequel shows the first season's episodes in Jellyfin or Emby

The server matched the show before Ryokan wrote the files it writes now, and it keeps what it matched. A library scan doesn't fix it, and neither does **Replace all metadata**.

1. In Ryokan, open the library, press **Select**, then **Select all**, then **Refresh selected**. This writes the [media server files](configuration.md#media-server-files) again for every show.
2. Back up your media server. Watched marks were kept when this was tried on Jellyfin, but don't rely on it.
3. In Jellyfin or Emby, remove the library and add it again with the same folders.

### A sequel shows the first season's episodes in Plex

Plex doesn't read NFO files. Set **Type** to Plex on the **Media Server** card under Settings → Connections, keep **Write Plex match files** on, and save.

1. In Ryokan, open the library, press **Select**, then **Select all**, then **Refresh selected**.
2. Scan the library in Plex. Most shows move to the right season.
3. For a show that's still wrong, use **Unmatch** on it in Plex, or remove the library in Plex and add it again.

A sequel's file that holds two episodes shows up as its first episode only. That's a limit of Plex's match files.

## Startup

### Ryokan fails to start with a database error

An earlier crash may have damaged the database file. To check:

1. Stop Ryokan: `docker compose down ryokan`. Do not add `-v`.
2. Copy the database somewhere safe: `cp /srv/docker/ryokan/ryokan.db /srv/docker/ryokan/ryokan.db.backup`. Use your own data folder's path.
3. Run `sqlite3 /srv/docker/ryokan/ryokan.db "PRAGMA integrity_check;"`.

If it prints anything other than `ok`, the database is corrupt. Restore a backup, or delete the file and start again from first-run setup.

---

*Page last edited: 2026-12-22.*
