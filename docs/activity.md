# Activity

**Activity** in the sidebar shows what Ryokan has grabbed and what became of it.

## Queue

What your download clients are downloading, and downloads Ryokan hasn't imported yet. You can pause, resume and remove downloads here.

## History

The last 500 grabs. Filter them by name, or by what happened to them: pending, imported, replaced by a better release, failed, or removed.

## Blocklist

Releases Ryokan won't grab again, with the reason for each. To let Ryokan grab one again, click the trash icon on its row.

## Misgrabs

A misgrab is a download whose files clearly belong to a different series than the one it was grabbed for. By default Ryokan removes it from the download client, blocklists the release, notifies you, and searches again.

This page lists what was caught and what happened to it.

- **Restore**: the release was right after all. Ryokan stops treating it as a misgrab and adds the download back if it was removed.
- **Dismiss**: it was a misgrab. The release stays blocklisted and the row goes away. If the download is still in the client, Ryokan removes it now, with its files.

Ryokan never treats files as misgrabs if they have no title in their name, like `01.mkv`, or share a word with the series title.

To keep misgrabs in the download client until you decide, turn off **Remove and blocklist detected misgrabs** under [Settings → Grabbing](configuration.md#grabs). They're then listed here and never imported. If you delete one in the download client, Ryokan blocklists the release, as **Dismiss** does.

## RSS

This page lists the releases your feeds brought in, what Ryokan decided about each (grabbed, rejected, skipped or error), and why. Above the list is when the last sync ran and how it went. While RSS sync is off, a notice says so.

Use it to see whether Ryokan saw a release you expected it to grab, or whether a feed has stopped working.

**Sync RSS Now** checks all feeds immediately. The schedule is under [Settings → Grabbing](configuration.md#rss-sync).

---

*Page last edited: 2026-12-23.*
