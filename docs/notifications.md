# Notifications

Ryokan can tell you, or another program, when something happens. You set this up under **Settings → Notifications**.

- **Discord**: posts to a Discord webhook URL.
- **Generic webhook**: posts JSON to any URL, for ntfy, Apprise, n8n or your own receiver.
- **Kodi**: updates the library of a Kodi box and shows messages on its screen. See [Kodi](#kodi).
- **Custom script**: runs a program on the machine Ryokan runs on, for jobs like re-encoding a file once it's imported. See [Custom scripts](#custom-scripts).

For each one, choose which events it gets: Grabbed, Imported, Import failed, Misgrab detected, Deleted, Needs review, Indexer down, Download client unreachable, Account re-link required, Health issue, Health issue resolved, and Test. A new one starts with Grabbed, Imported, Import failed, Misgrab detected and Account re-link required ticked. **Send test** sends a test event.

If Discord or a webhook limits how fast it takes messages, Ryokan waits as long as it asks and then sends the rest, so the messages for a season pack can take a moment to arrive.

Deleted is sent when you delete an episode's file, and once for a series when you delete its files. A file that an upgrade replaces sends only Imported.

Download client unreachable is not sent in the first minute and a half after Ryokan starts. A client that starts together with Ryokan needs a moment before it answers. One that is still down after that is reported.

Health issue is sent once for each new problem on the [Health](system.md#health) list. Three kinds of problem have an event of their own and are sent only as that: Indexer down, Download client unreachable and Account re-link required. Health issue resolved is sent for all of them.

??? note "Verifying webhook signatures"
    Set a secret and Ryokan signs each request so the receiver can check where it came from.

    - `X-Ryokan-Signature` is `sha256=` followed by the HMAC-SHA256 of the body.
    - `X-Ryokan-Signature-V2` is `t=<timestamp>,sha256=<hex>`, computed over `<timestamp>.<body>`. Check this one and reject old timestamps to guard against replays.

The autobrr webhook, which sends releases *to* Ryokan, is under **Settings → Indexers**.

## Kodi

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

## Custom scripts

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

---

*Page last edited: 2026-12-23.*
