# How releases are scored

Ryokan gives every release it finds a score and grabs the one with the highest. The score is a sum of parts.

To see the parts for a release, open a series page, click **Interactive search** on an episode, and expand the score next to the release. The names in the tables below are the ones shown there.

![Interactive search for one episode, with the top release's score expanded into its parts](images/score-breakdown.webp)

## Release signals

These apply to every search.

| Part | Points |
|---|---|
| Seeders | +30 over 100, +25 over 50, +20 over 10, +10 for any, -10 for none |
| Preferred group | +140 for the first group on your preferred list, 20 less for each place further down |
| Non-preferred group | -15 for a group that isn't on your list |
| No group tag | -10 for a release with no group in its name, when you have a preferred list |
| Preferred resolution | +20 when the release is the resolution you prefer |
| Batch release | +15 |
| Compact batch | +10 more for a batch under 25 GiB |
| Trusted uploader | +10 for a Nyaa release from a trusted uploader |
| Encoding / source quality | +5 for 10-bit, x265, HEVC, or BluRay in the title |
| Dub / dual audio | -15 for a dub or dual-audio release when you prefer subs, +15 when you prefer dubs. When you prefer subs, a dub also isn't grabbed automatically. See [Dubs](#dubs) |
| Downloads | +15 over 10,000, +10 over 5,000, +5 over 1,000 |

## Fit for the episode

Automatic search adds these. They measure how well the release matches the series and episode being searched for.

| Part | Points |
|---|---|
| Title alias match | up to +40, by how much of the series title, or one of its other names, the release title contains |
| Title match confidence | 0 for an exact title, -25 for a partial one, and another -10 when the match came through an alternate title or a related series |
| Season mismatch | -100 when the release is for a different season |
| Episode number match | +40 when the release covers the episode |
| Wrong episode number | -1000 for a release found through a related series that has a different episode number |
| Unparseable episode number | -500 for such a release with no episode number Ryokan can read |
| Single-episode target | +10 for a single-episode release when one episode is wanted |
| Batch penalty | -20 for a batch when one episode is wanted, -5 for a batch when the whole title is one episode (a movie or an OVA) |
| Movie / special / OVA | +8 when the title is one episode and the release says movie, special, or OVA |
| Preferred group (auto) | +180 for the first group on your preferred list and 30 less per place, -40 for a group not on the list, -15 for no group. Only when you have a list |
| Source / resolution fit | See below |
| Finished series BD bonus | +35 for a BluRay release of a finished series when **Finished series** is set to prefer BD |

**Source / resolution fit** is made up of:

| | Resolution | Source |
|---|---|---|
| At or above what you prefer | +25 | +15 |
| Exactly what you prefer | +15 more | +10 more |
| Below what you prefer | -10, and -10 more per step | -5, and -5 more per step |
| At or above the cutoff | +10 | +5 |
| Can't be read | -10 | -5 |

When you prefer BluRay, a BDMV adds 7 and a remux adds 5. A release where neither resolution nor source can be read gets -5.

The preferred resolution and source, the cutoffs, and the finished-series rule are set under **Settings → Quality** ([Configuration](configuration.md#quality)).

## Custom Formats and SeaDex

Custom Format scores are added on top. Every format that matches a release adds its score. See [Custom Formats](configuration.md#custom-formats).

**Minimum Custom Format score** under **Settings → Quality** removes releases below that score from automatic searches. Interactive search still shows them.

A release that [SeaDex](https://releases.moe) lists as best gets +10,000, which beats everything else combined. Turn it on with the SeaDex switch under Settings → Quality or with the SeaDex Best Custom Format. If both are on, the bonus is counted once.

Releases on the blocklist (**Activity → Blocklist**) are never scored.

## Replacing a file you already have

Ryokan replaces an episode you already have when a release is better in one of three ways. It checks them in this order.

**Quality.** A higher source or resolution, while the file is below your cutoff. Once the file meets the cutoff, quality alone won't replace it. WEB-DL and WEBRip releases of the same resolution count as the same quality.

An upgrade never goes above your cutoff resolution, or your preferred resolution if that's higher. With both at 1080p, a 2160p release doesn't replace your file. Ryokan can still grab a 2160p release for an episode you don't have. If your cutoff is BluRay and that release was a WEB one, a 1080p BluRay replaces it later. A release that doesn't say where it's from isn't enough for that, even if it's a pack of an older show. A 2160p release you picked yourself stays.

**Revision.** A v2, PROPER or REPACK of the same release from the same group. This replaces the file even if it already meets the cutoff. Through RSS, this only happens while the file is less than a week old. A v2 from a different group is ignored.

**Custom Format score.** A release of the same quality with a higher Custom Format score, until the file's score reaches **Upgrade until Custom Format score**. The new release has to score higher by at least the **Minimum Custom Format score increment**. The default cutoff of 0 turns this off for any file scoring 0 or more. This happens only for files Ryokan grabbed itself. A file it found in your library, or that you imported with Library Import, is never replaced for its score, because its name rarely says enough to score it.

Many BluRay files don't say what they are in their names. When Ryokan can't tell a file's source, no release of the same resolution replaces it. A file Ryokan didn't grab that only looks like WEB, because of its audio for example, is replaced only by a release that says it's a BluRay. Either one still takes a higher resolution, or a v2 from its own group. If Ryokan can't read such a file's resolution either, it never replaces the file on its own.

A file whose name gives the source but not the resolution, like `Show - 02 [BD].mkv`, is replaced only by a better source when Ryokan can't read the resolution from the file. A WEB release doesn't replace that one.

The new release has to be certain too. When the title of an older show's batch doesn't name a source, Ryokan guesses that it's a BluRay, but a guess doesn't replace a WEB or BluRay file of the same resolution. Ryokan reads the batch's Nyaa page first. A line like "Source: BDMV" there makes it a BluRay. A passing mention doesn't, because groups also advertise their BluRay releases on the pages of their WEB ones. The release your file came from is never downloaded again as an upgrade.

Some releases name a resolution they don't have, like a "1080p" that is really 900p. When an upgrade turns out that way, Ryokan keeps your file and puts the release on the blocklist. It then stops trying other releases of that episode at the same resolution, unless they come from a better source. You can still grab one yourself. To let Ryokan try again, remove the release under **Activity → Blocklist**.

A pack isn't grabbed as an upgrade while one of its episodes is downloading from another release.

The daily upgrade search only looks at files below the quality cutoff. Revision and score upgrades for files that already meet it come through RSS.

**Propers and repacks** under Settings → Quality controls how revisions are treated: **Prefer and upgrade** (the default), **Prefer, do not upgrade**, or **Do not prefer**.

To stop a series' files from being replaced, open its series page, click **Edit** in the toolbar, untick **Automatic upgrades**, and click **Save**. Ryokan then only grabs episodes you don't have. Searching a single episode yourself, or picking a release in interactive search, still replaces the file.

**Grab the best batch**, the magnifier on a season's header, looks for the episodes you're missing. A file you already have is only replaced if the batch has an upgrade for it, by the rules above. If the best batch has neither, Ryokan doesn't download it and says so. To take a batch anyway, use **Pick a batch release** next to it.

A batch often holds more than the season you're looking for, sometimes the whole show. When Ryokan chooses the batch, it only downloads the season you asked for, plus any episodes you're missing from other seasons in your library. Seasons that aren't in your library are skipped. When you pick a batch yourself, the other seasons in it are added to your library.

Some private trackers don't allow partial downloads. For those, turn on **Download whole torrents** on the indexer. Ryokan then downloads everything and only imports the episodes you need.

When Ryokan passes on a release, **Activity → RSS** gives the reason for an RSS release, and **System → Logs** the ones from an automatic search.

### Needs Review

**Library → Needs Review** lists episodes where Ryokan wasn't sure of a file's source (BluRay or WEB) or resolution. Every episode starts ticked. Untick any you don't want to change, pick the right source and resolution, and click **Apply to selected**.

Ryokan compares new releases against the quality it thinks you have, so keep these correct.

Notifications for these are off by default, since one run can produce hundreds.

## What automatic search will and will not grab

Automatic search and RSS only grab a release whose name contains one of the series' titles exactly, with nothing else added. A release called "Dr. Stone New World" isn't grabbed for Dr. STONE.

A release named in two languages, such as a Chinese title followed by the romaji one, counts when one of the two is the series' title.

A year after the name counts too. "Pocket Monsters (2023)" isn't grabbed for the Pocket Monsters series that ended in 2002, and "Doraemon (2005)" isn't grabbed for the 1979 series, though that one ran into 2005. If the later series is in your library, it gets the release. The same goes for a pack of several seasons: "Fruits Basket (2019) S1 & S2 & S3" isn't grabbed for the 2001 series.

When a search skips releases for this reason, the toast and the log list them. If one of them is right:

1. Open the series page and click **Edit** in the toolbar.
2. Under **Alternate titles**, add the name that group uses, one per line.
3. Click **Save**.

Ryokan then searches for that name and treats it as an exact match everywhere.

For a film or another one-episode entry, automatic search, RSS and autobrr leave a release with no episode number alone when it could just as well be a series of the same name, whether or not that series is in your library. The series' disc release has no episode number either, so Ryokan can't tell the two apart. The toast lists these releases too. Grab the film from interactive search, or wait for a release that names its year. They also leave a whole season or a run of episodes alone, because a film or a one-episode entry is neither. A pack of the show's OVAs or specials counts as a run too: "One Punch Man OVA 1-6" is left alone for "One Punch Man: Road to Hero", because it doesn't give that OVA's title. A film whose title is only the show's name, such as "ONE PIECE (Movie)" or "Patlabor: The Movie", counts as the show's first film, and so does one with "Movie 1" in its title. "One Piece - Movie 9" is left alone for it. Groups often number the films of a set, so "Girls und Panzer das Finale - 01" is the first film and is left alone for Part 2.

The same goes for a series that has ended and been remade under the same name. "Keroro Gunsou - S01E11" could be the 2004 series or the 2026 one, because some groups leave the year out. Once the remake has started, automatic search, the daily upgrade search, RSS and autobrr leave such a release alone for the original, so the new show doesn't replace your old episodes. The toast lists these releases as well. If one of them is a new release of the original, grab it from interactive search.

Some shows tell their seasons apart only by the marks in the name, such as "K-ON!" and "K-ON!!". "K-ON! - 05" is the first season's exact name, so it's left alone when you only have the second season. It's still grabbed when something else in the name says it's the second season: "K-ON! S2", the year 2010, or an episode number the first season doesn't reach. A name with no mark at all, such as "K-ON - 05", is still grabbed too. Some groups leave a mark out, so if a release the toast lists is the right one, grab it from interactive search.

An OVA or special with several episodes doesn't take a season of the show it belongs to, even when that pack has the OVA in it. A season pack counts as the OVA's own only when the release gives the OVA's full title.

When automatic search finds nothing under the full titles of a film or another one-episode entry, it looks for shorter names. The release then has to carry a name that says which entry it is. For "Conan vs. Kid - Shikkoku no Sniper", a release named only "Conan vs. Kid" isn't enough, because other entries share that part. RSS and autobrr ask the same of a shorter name. A release numbered as a later episode, such as "Steel Ball Run - 05" for the one-episode "1st STAGE", isn't taken by a shorter name or an alternate title either. If a group shortens the name, add the short form under **Alternate titles**.

A release far too small to hold an episode, such as a 5 MB preview, is skipped too. The toast lists it.

Interactive search shows near matches too.

### Only grabbing from certain groups

To grab a series only from the groups you choose:

- For every series, list the groups under **Preferred groups** in **Settings → Release Groups** and turn on **Only grab from preferred groups**.
- For one series, open its page, click **Edit** in the toolbar, list the groups under **Only grab from groups**, and click **Save**. This list replaces the global one, and it lets a group through even when it's on the **Blocked groups** list.

This applies to everything Ryokan grabs automatically, SeaDex picks included. While a list is set, releases with no group in their name are skipped.

Interactive search still lists every group. The ones automatic grabs would skip are at the bottom, marked "outside group filter" or "blocked group".

### Dubs

With **Audio preference** set to **Prefer Subs**, which is the default, nothing Ryokan grabs automatically is a dub. If a dub is all there is, the episode stays missing until a subbed release turns up.

Only a release whose name says it's a dub and doesn't mention the original audio counts, such as one marked "English Dub". Dual-audio and multi-audio releases are still grabbed, and so is a release that doesn't say what audio it has.

Interactive search lists dubs at the bottom, marked "dub only", and you can still grab one from there. If you'd rather have dubs, pick **Prefer Dubs** under **Settings → Quality**.

### Sequels numbered as one long series

Fansub groups often keep counting across seasons, so "Jujutsu Kaisen - 56" is season 3, episode 9. Ryokan works this out from AniList's sequels, and searches under the earlier seasons' names as well. Where AniList is missing a link, it uses [anime-relations](https://github.com/erengy/anime-relations), a community-maintained list.

---

*Page last edited: 2026-12-23.*
