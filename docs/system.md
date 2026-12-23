# System

The **System** page shows whether Ryokan works as it should and what it has been doing: health, logs, RSS activity, background tasks, backups, and a few other tools.

## Health

This section lists what's wrong with your setup right now. The icon beside each one takes you to the setting it's about. While there's a problem, **System** in the sidebar has a warning icon, and once you open it, **Health** shows how many there are.

- **Red**: something doesn't work. Downloads, imports or deletes fail until it's fixed.
- **Yellow**: part of it doesn't work, or it's likely to cause trouble.
- **Gray**: a feature that's turned off, such as post-processing or RSS sync. These aren't counted.

Ryokan checks:

- **Download clients**: whether one is set up for everything you download from, whether each one answers, and whether it has a setting that gets in the way, such as removing torrents before they're imported.
- **Folders**: whether the media root and the recycle bin are there and can be written to, whether Ryokan can see your clients' downloads, and whether imports are waiting for room in your library.
- **Nyaa, indexers and feeds**: whether any are on, and whether one has kept failing for ten minutes or more.
- **Connections**: your media server, your AniList or MyAnimeList account, and the ids it needs for requests from Seerr.
- **Ryokan itself**: background tasks, the last scheduled backup, notifications that couldn't be sent, and `ffprobe`.

It looks at start, every 15 minutes, and after you save a setting. It checks folders every 6 hours, so a sleeping disk isn't woken for it. **Check Now** checks everything at once.

Some of them need a bit more explaining:

- **The media root looks empty or unmounted**: the folder is missing, empty, or has lost most of its series since the last look. Check that the disk or network share is mounted. Ryokan imports and deletes nothing there until it's back. If the folder is right as it is, press **This folder is right** under **Settings → General**.
- **The recycle bin isn't writable**: Ryokan refuses to delete or replace files, since they couldn't be restored. Fix the folder's permissions, or clear the path under **Settings → General** to delete files for good.
- **A finished download wasn't found**: the client says it's done, but Ryokan can't see the files. In Docker, both containers need the same folder mounted. Then check the client's **Download path**.
- **Imports are waiting**: your library's disk is full, or Ryokan can't write to a folder in it. Nothing is lost. The downloads stay where they are and are imported once that's fixed. **Activity → Queue** says what each one is waiting for.
- **A client downloads into the media root**: give downloads a folder of their own outside it, or unfinished files end up in your library.
- **Jackett's "all" indexer**: it merges every tracker into one list and cuts it short. Add each tracker as its own indexer instead.
- **ffprobe isn't installed**: Ryokan goes by the file name alone for resolution, source and audio. The Docker image comes with it.

To get a message when a problem turns up or goes away, tick **Health issue** and **Health issue resolved** on a [notification](#notifications).

## Logs

When something didn't work and [Health](#health) shows nothing, look here.

- **Category**: one per part of Ryokan (Search, Grab, AniList, Download Client, Post-Process, and so on).
- **Level**: trace, debug, info, warn or error. This is the lowest level shown, so Warn shows warnings and errors. Ryokan only stores `info` and above unless you lower `RYOKAN_DB_LOG_LEVEL`. See [Environment variables](docker.md#environment-variables).
- **Search**: matches the message and detail, such as a release title or file name.
- **Live**: shows new entries as they arrive.
- **Download**: saves the logs from today, the last 7 days, the last 30 days, or all of them.
- **Clear**: deletes the logs.

Entries are listed newest first, 200 to a page. Ryokan deletes logs older than about 30 days.

[Troubleshooting](troubleshooting.md) covers what to look for in specific cases.

## RSS

A **Status** card shows whether automatic RSS sync is on and how the last sync went. **Recent RSS decisions** lists the releases the feeds brought in, what Ryokan decided (grabbed, rejected, skipped or error), and why.

Use it to see whether Ryokan saw a release you expected it to grab, or whether a feed has stopped working.

**Sync RSS Now** checks all feeds immediately. The schedule is under **Settings → General → RSS sync interval**.

## Scheduled Tasks

This section lists Ryokan's background tasks, such as the watch-list sync, post-processing, the upgrade search, and metadata refresh, each with a **Run now** button.

If a feature seems stuck, check here whether its task is running and what the last run reported.

## Backup

A backup is a `.tar.gz` containing the database, the encryption key for your linked accounts, and the cached artwork if you tick that option.

!!! warning "A backup contains your passwords"
    It holds the encryption key, your account tokens, and every download client password. Store it as you would any secret.

    To send a backup to someone for support, tick **Sanitize for support**. Ryokan blanks passwords, API keys and tokens, cuts the log to its last 1000 lines, and leaves out the encryption key.

- **Download backup** builds a backup and downloads it in your browser.
- **Save to backup folder** writes one to the folder set under Settings → General and deletes old ones beyond the number you keep.
- **Scheduled backups** are off by default. Turn them on under Settings → General.

The default backup folder, `/data/backups`, is on the same volume as the database. Point it at another disk if the backup should survive losing that volume.

### Restoring

1. Upload a backup. Ryokan checks it, saves a backup of the current state to the backup folder (`auto-pre-restore-<time>.tar.gz`), and stages the restore.
2. Restart Ryokan. In Docker: `docker compose restart ryokan`. Ryokan doesn't restart itself.

Until you restart, the Backup section shows the staged backup and a **Cancel restore** button. The restart signs everyone out.

What to expect from a restore:

- Ryokan won't restore a backup made by a newer version.
- A sanitized backup restores, but you'll have to enter passwords and link accounts again.
- Ryokan keeps the previous database next to the restored one as `ryokan.db.pre-restore-<time>`. Delete it once you're happy with the restore.

## Needs Review

This section lists episodes where Ryokan wasn't sure of a file's source (BluRay or WEB) or resolution. Every episode starts ticked. Untick any you don't want to change, pick the right source and resolution, and click **Apply to selected**.

Ryokan compares new releases against the quality it thinks you have, so keep these correct.

Notifications for these are off by default, since one run can produce hundreds.

## Misgrabs

A misgrab is a download whose files clearly belong to a different series than the one it was grabbed for. By default Ryokan removes it from the download client, blocklists the release, notifies you, and searches again.

This section lists what was caught and what happened to it.

- **Restore**: the release was right after all. Ryokan stops treating it as a misgrab and adds the download back if it was removed.
- **Dismiss**: it was a misgrab. The release stays blocklisted and the row goes away. If the download is still in the client, Ryokan removes it now, with its files.

Ryokan never treats files as misgrabs if they have no title in their name, like `01.mkv`, or share a word with the series title.

To keep misgrabs in the download client until you decide, turn off **Remove and blocklist detected misgrabs** under Settings → General. They're then listed here and never imported. If you delete one in the download client, Ryokan blocklists the release, as **Dismiss** does.

## Notifications

This section sets where Ryokan sends notifications.

- **Discord**: posts to a Discord webhook URL.
- **Generic webhook**: posts JSON to any URL, for ntfy, Apprise, n8n or your own receiver.
- **Kodi**: updates the library of a Kodi box and shows messages on its screen. See [Kodi](#kodi).
- **Custom script**: runs a program on the machine Ryokan runs on, for jobs like re-encoding a file once it's imported. See [Custom scripts](#custom-scripts).

For each one, choose which events it gets: Grabbed, Imported, Import failed, Misgrab detected, Deleted, Needs review, Indexer down, Download client unreachable, Account re-link required, Health issue, Health issue resolved, and Test. A new one starts with Grabbed, Imported, Import failed, Misgrab detected and Account re-link required ticked. **Send test** sends a test event.

If Discord or a webhook limits how fast it takes messages, Ryokan waits as long as it asks and then sends the rest, so the messages for a season pack can take a moment to arrive.

Deleted is sent when you delete an episode's file, and once for a series when you delete its files. A file that an upgrade replaces sends only Imported.

Download client unreachable is not sent in the first minute and a half after Ryokan starts. A client that starts together with Ryokan needs a moment before it answers. One that is still down after that is reported.

Health issue is sent once for each new problem on the [Health](#health) list. Three kinds of problem have an event of their own and are sent only as that: Indexer down, Download client unreachable and Account re-link required. Health issue resolved is sent for all of them.

??? note "Verifying webhook signatures"
    Set a secret and Ryokan signs each request so the receiver can check where it came from.

    - `X-Ryokan-Signature` is `sha256=` followed by the HMAC-SHA256 of the body.
    - `X-Ryokan-Signature-V2` is `t=<timestamp>,sha256=<hex>`, computed over `<timestamp>.<body>`. Check this one and reject old timestamps to guard against replays.

The autobrr webhook, which sends releases *to* Ryokan, is under **Settings → Indexers**.

### Kodi

Add one entry for each Kodi box you have. This is for a Kodi that keeps its own library. If yours plays from Jellyfin or Emby through an add-on, set up **Media Server** under [Settings → Connections](configuration.md#connections) instead.

In Kodi, turn on **Allow remote control via HTTP** under Settings → Services → Control, and set a username and password there. Enter the same ones in Ryokan, with the box's name or IP address as the host. Save, open the entry again and press **Send test**: it asks Kodi for its version and changes nothing.

The form offers the three events Kodi can use: Grabbed, Imported and Deleted. For an event you untick, Ryokan tells Kodi nothing.

- **GUI notification**: shows a short message on the TV when an episode is grabbed or imported.
- **Update library**: after an import, an upgrade or a delete, Kodi looks through the show's folder again. If Kodi doesn't have the show yet, it looks through its whole library.
- **Clean library**: after an upgrade or a delete, Kodi removes the episodes whose files are gone. If a drive is offline at the time, Kodi keeps what is on it.
- **Always update**: by default Ryokan leaves Kodi alone while a video is playing. That update is skipped, not done later. The episode shows up after the show's next import, or when you update the library in Kodi yourself.

A season pack is one update, a few seconds after the whole pack is imported.

When you delete a whole series, Kodi removes its episodes but still lists the show. To hide such shows, turn off **Show empty TV shows** in Kodi under Settings → Media → Videos.

To have Kodi show Ryokan's titles and descriptions, set the information provider of your anime folder in Kodi to **Local information only**. Kodi then reads the NFO files Ryokan writes and nothing else, so it needs [Write NFO files](configuration.md#media-server-files) on. Without them, Kodi doesn't add the show. Ryokan writes none while the Media Server type is Plex.

### Custom scripts

A custom script is a program Ryokan runs when an event happens. Enter the full path to it and a time limit. A new script runs on **Imported** only.

Ryokan runs the script with no arguments, from the script's folder, and passes the event in environment variables. After an import these are:

| Variable | Value |
|---|---|
| `ryokan_eventtype` | `Imported` |
| `ryokan_dest_path` | The file in your library |
| `ryokan_source_path` | The file it was imported from, in the download folder |
| `ryokan_series_title` | The series title |
| `ryokan_series_id` | Ryokan's id for the series |
| `ryokan_episode_number` | The episode number |
| `ryokan_special` | `true` for an OVA or special that went to the `Specials` folder, otherwise `false`. `ryokan_episode_number` is then the special's own number: 1 for `S00E01` |
| `ryokan_quality_tag` | The quality Ryokan recorded for the episode. Empty for a special |

Other events set `ryokan_eventtype` to their own name (`Grabbed`, `ImportFailed` and so on) and one variable per field of the webhook's JSON, with `ryokan_` in front. **Send test** runs the script once with `ryokan_eventtype` set to `Test` and nothing else, and shows its exit code.

This example appends each imported file's path to a log:

```sh
#!/bin/sh
# A test run has no file to work on.
[ "$ryokan_eventtype" = "Imported" ] || exit 0
echo "Imported: $ryokan_dest_path" >> /config/imports.log
```

The script file has to meet these requirements:

- The file has to be marked executable (`chmod +x`) and, for a script, start with a line such as `#!/bin/sh`. If you write it on Windows, save it with Unix line endings (LF).
- In Docker, the path is the one inside the container, and the script has to be on a volume the container can see.
- It can't be in a system folder such as `/usr/bin`, and it can't be a downloaded file: Ryokan won't run anything in your media library, the recycle bin, a download client's download path, or a release it grabbed.

Ryokan runs scripts like this:

- Scripts run in the background, one at a time. If a script is still running at its time limit, Ryokan stops it along with anything it started.
- Ryokan doesn't replace an episode's file while a script is running or waiting to run on it. If a better release finishes downloading in the meantime, Ryokan imports it once the script has ended. This only works if your script keeps running until its work is done, so don't let it leave an encoder in the background.
- Disabling or deleting a script drops its waiting runs. If you change a script's path, its waiting runs use the new one.
- Stopping Ryokan stops a running script and drops the waiting runs permanently.
- Ryokan records each run in **System → Logs** under Notifications, with its exit code and the end of anything it wrote to stderr.

A script made for Sonarr won't work as it is. To hand the file to a tool such as sickbeard_mp4_automator, call the tool's manual script from your own with `$ryokan_dest_path`.

!!! note "Docker"
    The Ryokan image has no Python, ffmpeg or other tools. If your script needs them, build your own image on top of Ryokan's:

    ```dockerfile title="Dockerfile"
    FROM ghcr.io/johnthreekay/ryokan:latest
    RUN apt-get update \
        && apt-get install -y --no-install-recommends python3 ffmpeg \
        && rm -rf /var/lib/apt/lists/*
    ```

A custom script runs with the same access to your files as Ryokan itself, and anyone who can log in to Ryokan can add one. To turn the feature off, set the environment variable `RYOKAN_CUSTOM_SCRIPTS=0`. Ryokan keeps saved scripts, but won't run any or let you add new ones.

## Debug

- **Force MAL/Tenrai fallback**: skip AniList and fetch metadata from MAL while AniList is rate-limiting you or down. Turn it off afterwards.
- **Force Kitsu fallback**: the same, using Kitsu.

These two don't take effect until you press **Save** at the top of the page.

The buttons on the **Maintenance** card each run right away.

- **Rebuild**: fetches fresh metadata for every series.
- **Reconcile**: moves series added under a MAL or Kitsu id to their AniList entry when one exists.
- **Classify**: tags files that have no source and resolution tag yet.
- **Clear**: lets RSS grab episodes it has already grabbed.

---

*Page last edited: 2026-12-22.*
