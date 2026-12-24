# Importing an existing library

If you already have anime on disk, Ryokan can take it over without downloading anything again. **Library → Library Import** scans a folder, matches each show against AniList, shows you what it would do, and places the files in your media root.

## Before you start

- Set a media root under **Settings → Media Library**.
- Choose a folder **outside** the media root.
- In Docker, mount the folder into the container and type the path as the container sees it, such as `/library`.

## Scanning

The start form asks for:

- **Folder to scan**, or **Another folder** once a folder is listed under **Scanned before**: a full path. Subfolders are included, up to eight levels deep. **Browse** lists the folders Ryokan can see, so you can pick one instead of typing it. In Docker these are the folders inside the container.
- **Follow symlinks**: off by default. A link that leads into your media root or recycle bin is never followed.
- **Include hidden files and folders**: off by default.

Folders you've scanned are listed under **Scanned before**. Click one to scan it again with the same options. Each one shows whether files can be hardlinked from there to your media root. The × takes a folder off the list without touching anything on disk.

You choose how the files reach your media root later, on the preview.

Only video files are imported (`.mkv`, `.mp4`, `.avi`, `.wmv`, `.webm`, `.m4v`, `.ts`), along with `.strm` files (see the [FAQ](faq.md#can-a-strm-file-stand-in-for-an-episode)). Sample clips, the short previews some releases carry, are left out, and so are the `._` files macOS leaves on shared folders. A video whose name is not valid UTF-8, as in archives from old Japanese Windows systems, is left out too: rename it and scan again. The top of the preview counts the sample clips and the names to fix, and **System → Logs** lists the names.

A library with hundreds of shows takes a few minutes to scan. You can leave the page meanwhile. **Library → Library Import** lists your scans under **Scans still open**, and Ryokan keeps a finished preview for two hours after you last use it.

## Reading the preview

The preview has one row per series. The checkbox at its left controls whether the series is imported.

![The import preview: three matched series, the first one's file table open, and the bar at the bottom](images/import-preview.webp)

- **New series** (green): found on AniList and not in your library. Importing adds it.
- **Already in library** (blue): matches a series you already have.
- **No match** (gray): AniList found nothing for the name Ryokan read. You can't tick its checkbox until it has a match.
- **Skipped**: the series isn't ticked.

Under the title, **From "..."** is the name Ryokan read from your files.

Three badges are worth checking:

- **Check this match**: the AniList title looks different from the name Ryokan read, that name has a part none of the show's titles have, some episode numbers are higher than the show has episodes, or the files could belong to another show or season. It also shows when Ryokan used the name of a folder although a name in brackets could be the show's. Files that would take the place of an episode you already have start unticked here, and so can files numbered past the show's last episode. A film's file with no number in its name starts unticked too. When AniList doesn't answer, Ryokan tries twice more. After that the match comes from MyAnimeList, and if the name doesn't fit it, all of the files start unticked. If Ryokan can't tell which show or season it is, the whole row starts unticked, so nothing is imported until you've checked it. Tick them if the match is right. If it's wrong, pick the right series and Ryokan ticks them again.
- **Several series match**: AniList didn't answer, and MyAnimeList lists as one show what is several series in your library. Pick the one the files belong to, or scan again later.
- **Also matched by ...**: two folders matched the same series. Both are imported into it. If they hold the same episode, only the better copy is.

### The file table

Click the line under each row, for example "12 files (38 GiB): 2 to import, 10 already have.", to list its files and what the import would do with each:

| Action | Meaning |
|---|---|
| Import | You don't have this episode. If it says **keeps** and a quality, a file with this episode's number is in the series folder, but Ryokan can't tell that it is this episode. That file stays, and the new one is added. |
| Replace | You have it at a lower quality. The import replaces your file. Under the destination is the name of the file that goes, and whether it goes to the recycle bin or is deleted for good. A file that holds several episodes has to be better than what you have of each. |
| Already have | You have it at the same or better quality, or in a file that holds more episodes than this one. Nothing happens. It also shows while Ryokan hasn't read the quality of a file you have yet. |
| Downloading | A download for this episode is in progress. |
| Pinned | Your existing file has a manual quality override and is never replaced. |
| No episode number | Ryokan couldn't read an episode number, so the file isn't imported. It also shows on a film's files when there are several, because Ryokan can't tell which one is the film. Disc extras like `Interview 04` or `Picture Drama 01` end up here too, because their number isn't an episode's. |
| Excluded | You unticked it, or Ryokan did and says why: the number is past the show's last episode, a file Ryokan is surer of has the episode, the file could be another season's, or the match needs a check. Tick it to import it anyway. |
| Already on disk | A different file with the same name is already at the destination. It is left alone. |
| Duplicate episode | Another file in this import is the same episode, maybe under the show's other name. The better copy is imported, or the larger one if they are the same quality. Untick that one to import this one instead. |
| Duplicate name | Another file in this import has the same destination name. Only the first is written. |
| Special | An OVA or special belonging to a TV series, or a file kept in a show's `Season 00` or `Specials` folder or named like `S00E01`. It goes into the series' `Specials` folder and isn't counted as an episode. An OVA or web short with an AniList entry of its own can stay in the show's folder: if its files carry its full name, they are imported as its episodes. |

Files keep their original names. They are placed in `<media root>/<series folder>/<season folder>/`.

### How Ryokan reads names

**Series name.** Ryokan takes it from the file name: `[SubsPlease] Sousou no Frieren - 05 (1080p).mkv` is *Sousou no Frieren*. Brackets at the start are the release group, unless they are the only name there is: `[Oshi No Ko] Season 2 - S01E01.mkv` is *Oshi No Ko Season 2*. If the folder is named after another show, the brackets are a group after all. If the file name has no title, as in `01.mkv` or `S01E05.mkv`, or only the episode's, as in `01 - Rebirth.mkv`, Ryokan uses the folder above it, skipping folders like `Season 01` and `Specials`. A folder that only says where shows are kept, like `Anime` or `Downloads`, is not used as a name. Punctuation counts, because some seasons differ by nothing else: `New Game!` and `New Game!!` are two series, and so are `Saenai Heroine no Sodatekata` and `Saenai Heroine no Sodatekata ♭`.

Files with no series name in the file name or in any folder above them are listed at the bottom of the preview under **Files with no series hint**. Rename them, or move them into a folder named after the show, and scan again.

**Episode number.** A file holding several episodes, such as `Title - 05-06.mkv`, is recorded for each of them. A film needs no number: if a row matches a film, or anything else with a single episode, its only video is imported as it.

**Season.** Ryokan reads it from `S02E01`, from a marker in the title (`S2`, `Season 2`, `2nd Season`, `II`), or from a `Season 3` folder. A marker in the title counts even when the file says `S01`: `The Apothecary Diaries Season 3 - S01E05.mkv`, the way Ryokan itself names files, is episode 5 of season 3. A year after the title, as in `Hunter x Hunter (2011)`, tells a remake from the original, in the file name or on the series folder. `(TV)` does the same for a series that shares its name with an OVA or a film, as in `Area 88 (TV)`.

TMDB (used by Jellyfin and Plex) and TVDB (used by Sonarr) don't always cut a show into the same seasons. Season 2 of *Bleach* is *Thousand-Year Blood War* on TMDB and episodes 21 to 41 of the 2004 series on TVDB. Ryokan reads a folder the way that fits all of its seasons. If both ways fit, if two shows share the name, or if neither site knows the season, the row is unticked and marked **Check this match**, so nothing is imported to the wrong series. Check the match and the episode numbers before you tick it. When two shows share a name, putting the year on the folder, as in `Hunter x Hunter (2011)`, and scanning again usually settles it.

Each AniList season is its own series in Ryokan, with episodes numbered from 1. So in the preview:

- A later season gets its own row.
- Episode numbers can change. If one AniList entry covers what your library calls seasons 1 and 2, `S02E05` becomes **E17** of that entry, with a **was E05** note.
- One season folder can split into two rows, where AniList lists the two halves of a season separately.
- A folder numbered straight through, like `Jujutsu Kaisen - 55.mkv`, is split across the seasons. That file becomes *JUJUTSU KAISEN Season 3* **E08**, with a **was E55** note. The same file in a `Season 03` folder becomes **E08** too.
- A number just past the last episode stays with its season. Blu-ray releases often number a bonus episode that way, like `Durarara!! - 25` after 24 episodes. If the name doesn't say Blu-ray or DVD, the file could also be the next season's first episode, so it starts unticked.

If you pick a match by hand, the files keep the numbers in their names, with one exception. When TMDB or TVDB lists that season under the series you picked, the files get that series' own numbers: pick *Bleach* for `S02E01` and it becomes **E21**. If some of the files don't belong to the series you picked, or the two sites number them differently, the row stays unticked for you to check.

## Correcting a match

- The magnifier beside a title (**Change match**) opens the other candidates. Click one to use it, or type in the search box to look for any other title. The files then belong to the series you picked, whatever their names say: Ryokan replaces and deletes them like its other episodes.
- **None of these**: removes the match.
- AniList lists some disc extras, picture dramas for example, as a series of their own. Pick that one and the files get their episode numbers back.
- A series' checkbox excludes the whole series or brings it back.
- In the file list, the checkbox on each file includes or excludes that file. **All** and **None** set every file.

## The bar at the bottom of the preview

- **N of M selected**: how many series are ticked. One with none of its files ticked doesn't count. The checkbox ticks or unticks them all.
- **Monitor**: how the series this import adds are monitored. Changing it sets every ticked series together. A new series also has its own choice at the right of its row. The modes are explained under [What is monitored](wanted.md#what-is-monitored). The default is **Future Episodes**, so importing doesn't start downloads for episodes you are missing.
- **Files**: how the files reach your media root.
    - **Hardlink**: the original stays where it is and no extra space is used. This only works when both folders are on the same disk and, in Docker, under the same volume line. If they aren't, the preview warns you and the files are copied.
    - **Copy**: uses twice the space.
    - **Move**: removes the files from the source folder.

## Importing

The **Import** button shows how many files will be written and how much space they take. Click it and confirm. You can leave the page and come back through **Library → Library Import**.

What the import does:

- **New series** are added the way **Add New** adds them, monitored as you chose in the bar or on their row. If the media root already has a folder of that name, or another series uses it, the new one gets a number: `Dororo (2)`.
- **Series already in your library** keep their monitoring and folder.
- **Replaced files** go to the recycle bin if you have one, and are deleted otherwise. Only a file whose name says it is that episode is replaced, and not if the files beside it show that it can be another one: next to `S01E23`, the `S01E12` of a second part can be its first episode. With a naming format that leaves out the show's name (`S01E02.mkv`), a file that already has the new file's name counts as that episode too, unless it may be another episode or another season's. A high number with none of the first episodes beside it may be: a lone `S01E13` can be the first episode of a second part. So can a lone `SPY x FAMILY - S01E13` in the second part's folder, because its name doesn't say which part it is. Such a file stays. The new file lands beside it, or reads **Already on disk** if the old one has its name. Specials, extras, other seasons' files and files named after a different show stay where they are, and so does a file whose season Ryokan can't tell.
- Each imported episode gets a quality tag, and Ryokan writes artwork and the [files your media server reads](configuration.md#media-server-files).

**Cancel import** stops after the current file. Files already imported stay imported.

When it finishes, a report lists what was imported, replaced and skipped for each series, and any errors.

### Running it again

You can scan the same folder again. Episodes that were imported show as **Already have**.

## Limits

- Only one import runs at a time.
- Apart from a film's only video, files without an episode number are never imported. Rename them first.
- Files aren't renamed to match your naming templates.
- The quality in the preview is read from the file name. The series page can show a more specific quality after the import.

---

*Page last edited: 2026-12-23.*
