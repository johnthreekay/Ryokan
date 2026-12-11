# Importing an existing library

If you already have anime on disk, Ryokan can take it over without downloading anything again. **Library → Library Import** scans a folder, matches each show against AniList, shows you what it would do, and then places the files in your media root.

## Before you start

- Set a media root under **Settings → General**. The wizard does not start without one.
- Choose a folder **outside** the media root. Ryokan will not scan its own media root.
- In Docker, mount the folder into the container and type the path as the container sees it, such as `/library`.

## Scanning

The start form asks for:

- **Folder to scan**, or **Another folder** once a folder is listed under **Scanned before**: a full path. Subfolders are included, up to eight levels deep. **Browse** lists the folders Ryokan can see, so you can pick one instead of typing it. You can also type or paste a path at the top of that window, and the list follows what you type. In Docker these are the folders inside the container, which is why a path from the host may not be there.
- **Follow symlinks**: off by default.
- **Include hidden files and folders**: off by default.

A folder you have scanned is listed under **Scanned before**. Click it to scan it again with the same options. Each one says whether it is on the same disk as your media root, which is what hardlinks need, and the line above the list shows how much space the media root has free. The × takes a folder off the list and touches nothing on disk.

How the files reach your media root is chosen later, on the preview.

Only video files are imported (`.mkv`, `.mp4`, `.avi`, `.wmv`, `.webm`, `.m4v`, `.ts`), along with `.strm` files (see the [FAQ](faq.md#can-a-strm-file-stand-in-for-an-episode)).

Each show needs one AniList lookup, and AniList allows about thirty a minute, so a library with hundreds of shows takes a few minutes to scan. You can leave the page. **Library → Library Import** lists them under **Scans still open**, and a finished preview is kept for two hours after you last used it.

## Reading the preview

The preview has one row per series. The checkbox at its left says whether the series is imported.

- **New series** (green): found on AniList and not in your library. Importing adds it.
- **Already in library** (blue): matches a series you already have.
- **No match** (gray): AniList found nothing for the name Ryokan read. Its search box is open in the row. Its checkbox cannot be ticked until it has a match.
- **Skipped**: you unticked the series.

Under the title, **From "..."** is the name Ryokan read from your files.

Two badges are worth checking:

- **Check this match**: the AniList title looks different from the name Ryokan read.
- **Also matched by ...**: two folders matched the same series. Both are imported into it.

### The file table

The line under each row counts its files and says what happens to them, for example "12 files (38 GB): 2 to import, 10 already have." Click it to list them. Each file shows its episode number, its quality, where it would go, and what the import would do with it:

| Action | Meaning |
|---|---|
| Import | You do not have this episode. |
| Replace | You have it at a lower quality. The import replaces your file. |
| Already have | You have it at the same or better quality. Nothing happens. |
| Downloading | A download for this episode is in progress. |
| Pinned | Your existing file has a manual quality override and is never replaced. |
| No episode number | Ryokan could not read an episode number. The file is not imported. |
| Excluded | You unticked it. |
| Already on disk | A different file with the same name is already at the destination. It is left alone. |
| Duplicate name | Another file in this import has the same destination name. Only the first is written. |
| Special | An OVA or special belonging to a TV series. It goes into the series' `Specials` folder and is not counted as an episode. |

Files keep their original names. They are placed in `<media root>/<series folder>/<season folder>/`.

### How Ryokan reads names

**Series name.** Taken from the file name: `[SubsPlease] Sousou no Frieren - 05 (1080p).mkv` is *Sousou no Frieren*. If the file name has no title, as in `01.mkv` or `S01E05.mkv`, Ryokan uses the folder above it, skipping folders like `Season 01` and `Specials`.

**Episode number.** Read the same way as everywhere else in Ryokan. A file holding several episodes, such as `Title - 05-06.mkv`, is recorded for each of them.

**Season.** Read from `S02E01`, from a marker in the title (`S2`, `Season 2`, `2nd Season`, `II`), or from a `Season 3` folder. A year in the name, as in `Hunter x Hunter (2011)`, helps pick the right remake.

AniList lists each season as a separate entry, so each season becomes its own series in Ryokan with episodes numbered from 1. This affects the preview in a few ways:

- A later season gets its own row.
- Episode numbers can change. If one AniList entry covers what your library calls seasons 1 and 2, `S02E05` becomes **E17** of that entry, with a **was E05** note.
- One season folder can split into two rows, where AniList lists the two halves of a season separately.
- A folder numbered straight through, like `Jujutsu Kaisen - 55.mkv`, is split across the seasons. That file becomes *JUJUTSU KAISEN Season 3* **E08**, with a **was E55** note.

Ryokan only does this renumbering for matches it made itself. If you pick a match by hand, the files keep the numbers in their names.

## Correcting a match

- The magnifier beside a title (**Change match**) opens the other candidates. Click one to use it, or type in the search box to look for any other title.
- **None of these**: removes the match.
- A series' checkbox excludes the whole series or brings it back.
- In the file list, the checkbox on each file includes or excludes that file. **All** and **None** set every file.

## The bar at the bottom

- **N of M selected**: how many series are ticked. Its checkbox ticks or unticks them all, and shows a dash when only some are ticked.
- **Monitor**: what the series this import adds are monitored as. Changing it sets every ticked series at once. A new series also has its own choice at the right of its row, which you can change afterwards. The modes are explained under [What is monitored](wanted.md#what-is-monitored). The starting choice is **Future Episodes**, so importing does not start downloads for episodes you are missing.
- **Files**: how the files reach your media root. It applies as soon as you change it.
    - **Hardlink**: the original stays where it is and no extra space is used. This only works when both folders are on the same disk. If they are not, the preview warns you and the files are copied.
    - **Copy**: uses twice the space.
    - **Move**: removes the files from the source folder.

Files with no series name in the file name or in any folder above them are listed at the bottom under **Files with no series hint**. Rename them, or move them into a folder named after the show, and scan again.

## Importing

The **Import** button says how many files will be written and how much space they take. Click it and confirm. The import runs in the background and the page shows its progress. You can leave and come back through **Library → Library Import**.

What the import does:

- **New series** are added the way **Add New** adds them, monitored as you chose in the bar or on their row. You can change that later with **Episode monitoring** in the series page's toolbar.
- **Series already in your library** keep their monitoring and folder.
- **Replaced files** go to the recycle bin if you have one, and are deleted otherwise.
- Each imported episode gets a quality tag, and NFO files and artwork are written for Jellyfin.

**Cancel import** stops after the current file. Files already imported stay imported.

When it finishes, a report lists each series with the number of files imported, replaced and skipped, and any errors.

### Running it again

You can scan the same folder again. Episodes that were imported show as **Already have**, and only files you excluded or added since are new.

## Limits

- Only one import runs at a time.
- Files without an episode number are never imported. Rename them so the number can be read.
- Files are not renamed to your naming templates.
- The quality in the preview is read from the file name. After the import, Ryokan inspects the file itself, so the quality on the series page can be more specific.
