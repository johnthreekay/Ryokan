# Calendar

The Calendar page shows when episodes air for the shows in your library. You can also subscribe to it from Apple Calendar, Google Calendar or Thunderbird.

## Views

The **View** button at the top right has two views:

- **Week**: seven days, Sunday to Saturday, with each episode as a poster under its day.
- **Month**: the whole month as a grid.

Pick the view you are already in a second time to see it as a list: the days that have an episode, one under another. Pick it again to go back to the grid. The menu shows **Grid** or **List** beside the current view.

Today is marked in both views. On a narrow window or a phone, the days are always shown as a list.

## Moving around

- The arrows at the top left go back or forward one week or one month.
- **Today** returns to the current week or month.
- The heading beside them says which days you are looking at.

The page's address changes as you move, so you can bookmark a week or a month, and your browser's Back button returns to the one before.

Past months show what aired, up to a year back. Future months show what AniList has scheduled, which is usually about three months ahead.

## What each episode shows

- A colored bar that says what state the episode is in. See the list below.
- The series title.
- The episode number. Each season is its own series in Ryokan, so the first episode of *Re:Zero 4th Season* is E01, not S04E01.
- The time it airs, in your own time zone.
- A **Premiere** label on the first episode of a series.
- The series cover, in the week view, in the list, and in the month view on a large window.

Click an episode to open its series page.

## The colors

Each episode has a bar in one of six colors. They follow Sonarr's calendar. The **i** button under the calendar shows a key to the colors, and hovering over an episode shows its state in words.

| Color | State | What it means |
|---|---|---|
| Green | Downloaded | The episode is in your library, or its download has finished. |
| Purple | Downloading | Ryokan has grabbed it and the download is not finished. |
| Red | Missing | It has aired, it is monitored, and you do not have it. |
| Orange | On air | It is airing right now. |
| Blue | Unaired | It is monitored and has not aired yet. |
| Gray | Not monitored | You do not have it and Ryokan is not looking for it. The title is dimmed too. |

An episode you already have is green whether or not it is monitored.

## Filtering

- The **Filter by series** box matches romaji, English and native titles, so "attack on titan" finds *Shingeki no Kyojin*. What you type stays as you move between weeks or months.
- **Monitored only** hides series that are not monitored.

## Subscribing from your calendar app

1. Create an API key with the `calendar` scope under **Settings → API Keys**, if you do not have one.
2. On the Calendar page, click **iCal Link**.
3. Tick the options you want. The address under them changes as you tick.
4. Click **Subscribe** to open the feed in this device's calendar app. Or click **Copy** and add the address yourself:
    - **Apple Calendar**: File → New Calendar Subscription
    - **Google Calendar**: Other calendars → + → From URL
    - **Thunderbird**: New Calendar → On the Network → iCalendar (ICS)

The address contains the key, so treat it like a password. If you have more than one calendar key, the dialog asks which one to use.

### Options

These are the same options Sonarr's calendar feed has, except tags, which Ryokan does not have.

- **Include unmonitored series**: adds the series Ryokan is not monitoring. Without it the feed has monitored series only.
- **Premieres only**: keeps the first episode of each series and leaves out the rest.
- **Show as all-day events**: each episode takes the whole day it airs on, with no time. The day is the one in your own time zone.

### What an event shows

- Its name is the series, the episode number and the episode's title when one is known, in the form *Series - 05 - Episode title*.
- It is marked as confirmed once the episode is downloaded, and as tentative until then. Most calendar apps draw tentative events lighter.
- Its description says the episode's state: Downloaded, Missing, Unaired and so on.

### Changing how many days the feed covers

The feed covers the last 7 days and the next 30. To change that, add these to the end of the address:

- `&pastDays=N` sets how many days back, up to 365.
- `&futureDays=N` sets how many days ahead, up to 90.

A feed address from an older version of Ryokan keeps working. It has every series in it, as it did before.

## How current the times are

Air times come from AniList. Ryokan fetches them when you add a series and refreshes them every 12 hours.

To refresh now, go to **System → Scheduled Tasks** and click **Run now** on **Episode air-date refresh**.

## Series added from MyAnimeList

A series that AniList has no entry for, which Ryokan added from MyAnimeList instead, does not appear on the calendar. This mostly affects old or obscure titles.

---

*Last updated: 2026-12-10.*
