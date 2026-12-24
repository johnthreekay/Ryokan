# System

The **System** page shows whether Ryokan works as it should and what it has been doing: health, background tasks, backups, logs, and a few other tools.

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

- **The media root looks empty or unmounted**: the folder is missing, empty, or has lost most of its series since the last look. Check that the disk or network share is mounted. Ryokan imports and deletes nothing there until it's back. If the folder is right as it is, press **This folder is right** under **Settings → Media Library**.
- **The recycle bin isn't writable**: Ryokan refuses to delete or replace files, since they couldn't be restored. Fix the folder's permissions, or clear the path under **Settings → Media Library** to delete files for good.
- **A finished download wasn't found**: the client says it's done, but Ryokan can't see the files. In Docker, both containers need the same folder mounted. Then check the client's **Download path**.
- **Imports are waiting**: your library's disk is full, or Ryokan can't write to a folder in it. Nothing is lost. The downloads stay where they are and are imported once that's fixed. **Activity → Queue** says what each one is waiting for.
- **A client downloads into the media root**: give downloads a folder of their own outside it, or unfinished files end up in your library.
- **Jackett's "all" indexer**: it merges every tracker into one list and cuts it short. Add each tracker as its own indexer instead.
- **ffprobe isn't installed**: Ryokan goes by the file name alone for resolution, source and audio. The Docker image comes with it.

To get a message when a problem turns up or goes away, tick **Health issue** and **Health issue resolved** on a [notification](notifications.md).

## Scheduled Tasks

This section lists Ryokan's background tasks, such as the watch-list sync, post-processing, the upgrade search, and metadata refresh, each with a **Run now** button.

If a feature seems stuck, check here whether its task is running and what the last run reported.

## Backup

A backup is a `.tar.gz` containing the database, the encryption key for your linked accounts, and the cached artwork if you tick that option.

!!! warning "A backup contains your passwords"
    It holds the encryption key, your account tokens, and every download client password. Store it as you would any secret.

    To send a backup to someone for support, tick **Sanitize for support**. Ryokan blanks passwords, API keys and tokens, cuts the log to its last 1000 lines, and leaves out the encryption key.

- **Download backup** builds a backup and downloads it in your browser.
- **Save to backup folder** writes one to the backup folder and deletes old ones beyond the number you keep.

### Scheduled backups

- **Scheduled backups**: off by default. Daily or weekly, Ryokan saves its database, encryption key and, if you tick it, cached artwork to the backup folder.
- **Backup folder**: a path inside Ryokan's container. Empty means a `backups` folder next to the database (`/data/backups` in Docker). A folder on another disk is safer.
- **Backups to keep**: older scheduled backups are deleted after each new one. Default 7. Ryokan never deletes the backups it takes automatically before a restore.

### Restoring

1. Upload a backup. Ryokan checks it, saves a backup of the current state to the backup folder (`auto-pre-restore-<time>.tar.gz`), and stages the restore.
2. Restart Ryokan. In Docker: `docker compose restart ryokan`. Ryokan doesn't restart itself.

Until you restart, the Backup section shows the staged backup and a **Cancel restore** button. The restart signs everyone out.

What to expect from a restore:

- Ryokan won't restore a backup made by a newer version.
- A sanitized backup restores, but you'll have to enter passwords and link accounts again.
- Ryokan keeps the previous database next to the restored one as `ryokan.db.pre-restore-<time>`. Delete it once you're happy with the restore.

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

*Page last edited: 2026-12-23.*
