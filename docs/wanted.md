# Wanted

Wanted lists the episodes Ryokan still needs. It's split into two pages in the sidebar: **Missing** and **Quality Cutoff Unmet**.

## Missing

This page lists monitored episodes that have aired but aren't in your library or downloading yet, grouped by series.

## What is monitored

Each series has a monitoring mode, which you pick when you add it. You can change it later with **Episode monitoring** in the series page's toolbar. To change several series at once, press **Select** in the library, tick them and press **Set monitor mode**.

| Mode | What Ryokan looks for |
|---|---|
| **All Episodes** | Every episode. |
| **Future Episodes** | Episodes that have not aired yet. |
| **Missing Episodes** | Aired episodes that are not in your library. |
| **Existing Episodes** | Only the episodes you already have. |
| **Sync from AniList** or **Sync from MyAnimeList** | Follows the series' status on your linked list. See [Watch-list sync](external-accounts.md#watch-list-sync). Until you link an account, the menu shows **Sync from AL/MAL**, greyed out. |
| **Future Seasons** | None of this series' own episodes. When a sequel is announced or starts airing, Ryokan adds it to your library as **Future Episodes**. |
| **None** | Nothing. |

To monitor or unmonitor a single episode, click the bookmark at the left of its row.

A mode is applied when you pick it. Episodes that get listed later follow it, and an episode you set by hand stays as you set it until you pick a mode again. With **Missing Episodes**, an episode is picked up once it has aired. With **Future Episodes**, an episode stays monitored after it airs.

A series that hasn't started has no aired episodes. Nothing of it is listed on this page or searched for, and **Future Episodes** monitors all of it.

Sometimes Ryokan can't tell how far a series has aired. This happens when you add a series while AniList is unreachable, and for a series added from MAL whose episodes have no air dates. Until it can tell:

- **Future Episodes** monitors the episodes after the newest one you have.
- **Missing Episodes** monitors every episode you don't have.

Once the air dates arrive, those episodes follow the mode as usual. Episodes you set by hand are left alone.

With **Future Episodes**, Ryokan doesn't download those episodes by itself while it can't tell, because some of them may have aired before you picked the mode. If the air dates never arrive, pick **Missing Episodes** or **All Episodes** instead, or choose single episodes yourself: click an episode's bookmark off and on again.

### Future Seasons

On AniList, each new season is a separate entry linked to the previous one as its sequel. A series set to **Future Seasons** watches for those.

- Ryokan checks about twice a day, and whenever you press **Refresh and scan** on the series page.
- A sequel is added while it's announced or airing. A season that has already finished is skipped, but the one after it isn't.
- A film that continues the story counts as a sequel.
- If you remove a sequel Ryokan added, tick the box that keeps it out. Otherwise it comes back at the next check. You can undo that under Settings → Connections, in **Sync exclusions**.
- Series added from MAL aren't checked.

## Quality Cutoff Unmet

This page lists episodes you have at a quality below your cutoff (Settings → Quality & Releases), along with the quality of the current file. A 2160p WEB file can be on it too, when your cutoff is a 1080p BluRay and Ryokan picked that file itself. Only series that allow upgrades show up here. The daily upgrade search works through the same list.

## Searching

Each row ends with two buttons:

- **Auto search** (the magnifier) grabs the best release for every episode listed in the row.
- **Interactive search** (the list with a magnifier) shows you the releases so you can pick one.

To search every series on the page, press **Search all** in the toolbar. If you tick some rows first, the button becomes **Search selected** and only searches those. A toast shows the progress and how many releases were grabbed. If the download client can't be reached, the search stops and the toast says so.

### Interactive search

Use the **Search for** menu at the top of the window to choose what's listed:

- **Episodes 3-11** (the default when a series is missing more than one episode): single-episode releases for all the wanted episodes, sorted by episode.
- **Episode N**: releases for that one episode.
- **Batch releases**: season packs and complete releases.

Press **Grab** on the release you want.

Grabbing a batch opens the file picker with only your missing episodes ticked. If you're missing two episodes of a twelve-episode pack, only those two files download unless you tick more. For a film that comes in a pack with its series, the film's own file is the one ticked.

Nothing is grabbed until you press **Confirm**. Closing the picker or leaving the page cancels the grab.

If a series is missing a lot of episodes, search for a batch instead. The **Episodes** search only covers the first twelve.

## Older gaps

Ryokan doesn't search for missing episodes on a schedule. RSS picks up new episodes as they're released, and the upgrade search runs daily. For anything older, search from this page.

---

*Page last edited: 2026-12-22.*
