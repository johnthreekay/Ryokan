# Calendar

The Calendar page shows when episodes air for the shows in your library. You can also subscribe to it from Apple Calendar, Google Calendar or Thunderbird.

## Views

The **View** button at the top right switches between two views:

- **Week**: seven days, Sunday to Saturday, with each episode as a poster under its day.
- **Month**: the whole month as a grid.

Pick the current view again to switch between a grid and a list. On a phone or a narrow window, the days are always a list.

## Moving around

- The arrows at the top left go back or forward one week or one month.
- **Today** returns to the current week or month.

The page's address changes as you move, so you can bookmark a week or a month.

Past months show what aired, up to a year back. Future months show what AniList has scheduled, which is usually about three months ahead.

## What each episode shows

- A colored bar for its state. See [the colors](#the-colors).
- The series title.
- The episode number. Each season is its own series in Ryokan, so the first episode of *Re:Zero 4th Season* is E01, not S04E01.
- The time it airs, in your own time zone.
- A **Premiere** label on the first episode of a series.
- The series cover, where there is room for it.

Click an episode to open its series page.

## The colors

The **i** button under the calendar shows a key to the colors. Hover over an episode to read its state in words.

![The Calendar in month view, with a colored bar beside each episode and the color key open at the bottom](images/calendar.webp)

| Color | State | What it means |
|---|---|---|
| Green | Downloaded | The episode is in your library, or its download has finished. |
| Purple | Downloading | Ryokan has grabbed it and the download hasn't finished. |
| Red | Missing | It has aired, it's monitored, and you don't have it. |
| Orange | On air | It is airing right now. |
| Blue | Unaired | It's monitored and hasn't aired yet. |
| Gray | Not monitored | You don't have it and Ryokan isn't looking for it. The title is dimmed too. |

An episode you already have is green whether or not it is monitored.

## Filtering

- The **Filter by series** box matches romaji, English and native titles, so "attack on titan" finds *Shingeki no Kyojin*.
- **Monitored only** hides series that aren't monitored.

## Subscribing from your calendar app

1. Create an API key with the `calendar` scope under **Settings → API Keys**, if you don't have one.
2. On the Calendar page, click **iCal Link**.
3. Tick the options you want. The address under them changes as you tick.
4. Click **Subscribe** to open the feed in this device's calendar app. Or click **Copy** and add the address yourself:
    - **Apple Calendar**: File → New Calendar Subscription
    - **Google Calendar**: Other calendars → + → From URL
    - **Thunderbird**: New Calendar → On the Network → iCalendar (ICS)

The address contains the key, so treat it like a password. If you have more than one calendar key, the dialog lets you pick which one to use.

### Options

- **Include unmonitored series**: adds the series Ryokan isn't monitoring.
- **Premieres only**: keeps the first episode of each series and leaves out the rest.
- **Show as all-day events**: each episode fills the whole day it airs on, with no time.

### What an event shows

- Its name reads *Series - 05 - Episode title*. If the title isn't known, it's left out.
- It's marked as confirmed once the episode is downloaded, and as tentative until then. Most calendar apps draw tentative events lighter.
- Its description shows the episode's state: Downloaded, Missing, Unaired and so on.

### Changing how many days the feed covers

The feed covers the last 7 days and the next 30. To change that, add these to the end of the address:

- `&pastDays=N` sets how many days back, up to 365.
- `&futureDays=N` sets how many days ahead, up to 90.

A feed address from an older version of Ryokan keeps working, and still has every series in it.

## How current the times are

Air times come from AniList. Ryokan fetches them when you add a series and refreshes them every 12 hours.

To refresh now, go to **System → Scheduled Tasks** and click **Run now** on **Episode air-date refresh**.

## Series added from MAL

A series that AniList has no entry for, which Ryokan added from MAL instead, doesn't appear on the calendar. This mostly affects old or obscure titles.

---

*Page last edited: 2026-12-11.*
