# Wanted

Wanted lists the episodes Ryokan still needs. It has two pages, listed under **Wanted** in the sidebar: **Missing** and **Quality Cutoff Unmet**.

## Missing

Monitored episodes that have aired and are neither in your library nor downloading, grouped by series. Episodes that have not aired yet are not listed, and neither are series you do not monitor.

## What is monitored

Each series has a monitoring mode. You pick it when you add the series. Change it later with **Episode monitoring** in the series page's toolbar. To change several series at once, press **Select** in the library, tick them and press **Set monitor mode**.

| Mode | What Ryokan looks for |
|---|---|
| **All Episodes** | Every episode. |
| **Future Episodes** | Episodes that have not aired yet. |
| **Missing Episodes** | Aired episodes that are not in your library. |
| **Existing Episodes** | Only the episodes you already have. |
| **Sync from AniList** or **Sync from MyAnimeList** | Whatever the series' status on your linked list says. See [Watch-list sync](external-accounts.md#watch-list-sync). Until an account is linked, the menu shows **Sync from AL/MAL**, greyed out. |
| **Future Seasons** | None of this series' own episodes. When a sequel is announced or starts airing, Ryokan adds it to the library with **Future Episodes**. |
| **None** | Nothing. |

The bookmark at the left of an episode's row turns monitoring on or off for that one episode.

### Future Seasons

On AniList a new season is a separate entry, linked to the one before it as its sequel. A series set to **Future Seasons** watches for those entries.

- Ryokan looks when it refreshes the series' details, which happens about twice a day, and when you press **Refresh and scan** on its page.
- A sequel is added while it is announced or airing. A season that had already finished is not added. The season after it still is.
- A film that continues the story counts as a sequel.
- The added series is set to **Future Episodes**. Change it on its own page like any other.
- If you remove an added sequel, tick the box that keeps it out when you remove it. Otherwise it is added again at the next check. You can undo that under Settings → Connections, in **Sync exclusions**.
- It needs AniList. A series that was added from MyAnimeList while AniList was unreachable is not checked.

## Quality Cutoff Unmet

Episodes you have whose quality is below your cutoff (Settings → Quality & Releases), with the quality of the current file. Only series that allow upgrades are listed. The daily upgrade search works through this same list.

## Searching

Each row ends with two icon buttons, the same pair as on a series page's episode rows:

- **Auto search** (the magnifier) grabs the best release for every episode listed in the row.
- **Interactive search** (the list with a magnifier) opens a list of releases for you to choose from.

To search every series on the page, press **Search all** in the toolbar. Tick some rows first and the button reads **Search selected** and searches only those. **Select all** beside it ticks every row. Either way the searches are automatic and run one series at a time. A toast shows the progress and how many releases were grabbed. A second run cannot start while one is going.

### Interactive search

The **Search for** menu at the top of the window sets what is listed:

- **Episodes 3-11** (the default when a series is missing more than one episode): single-episode releases for all the wanted episodes, sorted by episode. Batches are not shown here.
- **Episode N**: releases for that one episode.
- **Batch releases**: season packs and complete releases.

Press **Grab** on the release you want.

Grabbing a batch opens the file picker with only the files for your missing episodes ticked. A twelve-episode pack for two missing episodes downloads two files, unless you tick more.

Nothing is grabbed until you press **Confirm**. Closing the picker or leaving the page cancels the grab.

When a series is missing a large number of episodes, search for a batch. The **Episodes** search runs a separate query for each of the first twelve wanted episodes only.

## Older gaps

Ryokan does not search for missing episodes on a schedule. RSS picks up new episodes as they are released, and the upgrade search runs daily. For anything older, search from this page.
