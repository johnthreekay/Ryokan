# Download clients

Ryokan works with **qBittorrent**, **Deluge**, **Transmission**, **rTorrent** and **SABnzbd**. You can add more than one.

The [quick start](quick-start.md) sets up a client together with Ryokan. This page is for a client you already run.

## Setting up each client

You add clients under **Settings → Download Clients → Add download client**.

The URLs below use the service name from a compose file, such as `http://qbittorrent:8080`. That works when Ryokan and the client are in the same compose file. Otherwise use the address you open the client with in a browser.

Give Ryokan its own category or label, such as `ryokan-anime`. Ryokan only looks at downloads with that category, and at the ones it started itself. If you change the category while a download is running, Ryokan still imports that download. It then leaves the download in the client, since it no longer has Ryokan's category.

If a torrent client already has a release under another category or label, such as Sonarr's, Ryokan leaves it alone. The grab fails with a message that names that category or label.

=== "qBittorrent"

    Ryokan works with qBittorrent 4.x and 5.x.

    - **Type**: qBittorrent
    - **URL**: `http://qbittorrent:8080`
    - **Username** / **Password**: your web UI login
    - **Category**: `ryokan-anime`

    **Tools → Options → Web UI → Server domains** in qBittorrent has to be `*` or include the name in Ryokan's URL. Otherwise Test fails with "Unauthorized" even with the right password.

=== "Deluge"

    Set a web UI password first. The default is `deluge`.

    - **Type**: Deluge
    - **URL**: `http://deluge:8112`
    - **Password**: the web UI password
    - **Label**: `ryokan-anime`. Deluge stores labels in lower case, and they can only use letters, digits, dots, `-` and `_`.

    Ryokan turns on Deluge's Label plugin the first time it connects. If Test says the daemon isn't connected, Deluge's web UI is up but `deluged` isn't. Ryokan reconnects by itself once it's back. When Deluge has just started, the Downloads page can say for up to 30 seconds that Ryokan can't reach it, because Deluge is still loading its torrents.

    If Deluge's Connection Manager lists more than one daemon, Ryokan uses the one the web UI is connected to. Remove the ones you don't use. If Test says Ryokan can't tell which one to use, open Deluge's web UI and connect it to the right one.

=== "Transmission"

    Set a username and password. The linuxserver image reads them from the `USER` and `PASS` environment variables. Without them, anyone who can reach Transmission can control it.

    - **Type**: Transmission
    - **URL**: `http://transmission:9091`
    - **Username** / **Password**: your `USER` and `PASS`
    - **Label**: `ryokan-anime`

    Ryokan needs Transmission 3.00 or later. Older versions have no labels, so Ryokan can't tell its own torrents from your others.

    !!! note "Session IDs"
        Ryokan handles Transmission's session IDs itself, so you don't need to do anything when Transmission restarts.

=== "rTorrent"

    Use the `crazymax/rtorrent-rutorrent` image. Set a password first: the [Quick start](quick-start.md) shows the command when you pick rTorrent.

    - **Type**: rTorrent
    - **URL**: `http://rutorrent:8000/RPC2`
    - **Username** / **Password**: the login from `rpc.htpasswd`. Leave both blank if you didn't set one.
    - **Label**: `ryokan-anime`

    !!! note "Give each torrent its own folder"
        When Ryokan removes a torrent from rTorrent it also deletes the torrent's files, because rTorrent doesn't. Ryokan never deletes the download folder itself. If a multi-file torrent was saved straight into that folder, with no folder of its own, Ryokan removes the torrent from rTorrent and leaves its files on disk.

    Ryokan never removes files that were there before rTorrent started the download. If you add a torrent again over files you already have, removing it leaves them on disk, and a message tells you where they are.

    A magnet link without trackers can take up to a minute to start in rTorrent.

    Ryokan downloads the `.torrent` file itself and hands it to rTorrent, so Ryokan has to be able to open your indexers' download links.

=== "SABnzbd"

    1. Copy the API key from **Config → General → Security**. Use the full API key, not the NZB key.
    2. Add `sabnzbd`, or whatever name is in Ryokan's URL, to **Config → Special → host_whitelist**. Save and restart SABnzbd. Without this, Test fails with a 403.

    - **Type**: SABnzbd
    - **URL**: `http://sabnzbd:8080`. This is SABnzbd's own port, not the host port you may have mapped it to.
    - **API key**: the full API key
    - **Category**: `ryokan-anime`. Ryokan creates it in SABnzbd when you click Test.

    SABnzbd always downloads a whole release, and Ryokan imports only the files it wants.

    Ryokan needs each download in a folder of its own. In SABnzbd, leave this category out of every Sorter under **Config → Sorting**, and don't end its **Folder** in `*` under **Config → Categories**. **Test** warns you about both.

    If downloads disappear from Ryokan but are still running in SABnzbd, see [Troubleshooting](troubleshooting.md#sabnzbd-downloads-disappear-from-ryokan-but-still-download-in-sabnzbd).

## Seeding rules and removal after import

### Seeding rules

An indexer can have a **Seed ratio** and a **Seed time** (minutes). Ryokan passes them to the download client with each grab from that indexer:

| Client | Seed ratio | Seed time |
|---|---|---|
| qBittorrent | Per-torrent ratio limit | Per-torrent seeding time limit |
| Transmission | Per-torrent ratio limit | Idle limit: the torrent stops after that many minutes without uploading. Transmission can't hold more than 65,535 minutes (45 days), so a longer time sets no idle limit |
| Deluge | Per-torrent stop ratio | Ignored |
| rTorrent | Ignored | Ignored |
| SABnzbd | Not applicable | Not applicable |

When an indexer lists a release without its info-hash, as many private trackers do, Ryokan sets the rules once it finds the download in the client, usually within a minute. It does the same when the indexer's link is too slow for the client to have the torrent right away. If the client has already stopped the torrent at its own limit by then, Ryokan starts it again. It doesn't when the file operation mode is Move and the files are already in your library.

For qBittorrent, a rule you leave empty uses qBittorrent's global limit. For rTorrent, set up a ratio group in `.rtorrent.rc` instead.

When you delete or upgrade an episode in Ryokan, a torrent with seeding rules stays in the client so it can finish seeding.

### Removing downloads

These boxes are on by default:

- **Remove completed downloads**: once a download has been imported and the client reports it has finished seeding, Ryokan removes it from the client along with its files. Your library keeps its own copy. If the library uses the download's own file, because the client saves into your library or the episode is a link to the download, Ryokan removes the download and leaves the file. Ryokan removes Usenet downloads, and torrents imported in Move mode, straight after import.
- **Remove failed downloads**: when the client reports a download as failed, Ryokan removes it before searching for a replacement. Either way, Ryokan blocklists the release, unless SABnzbd never got its NZB file from the indexer. For a Usenet download that means the one post that failed: another post of the same release, or its torrent, can still be grabbed. Only SABnzbd has this box. A download that runs into a problem, such as a full disk, stays in the client. Fix the problem, then resume the torrent there, or press **Retry** in SABnzbd's history. Ryokan imports the download when it's done. If it can't be saved, delete it in the client and pick another release for the episode.
- **Remove wrong downloads**: when a finished Usenet download turns out to be another show, Ryokan removes it from SABnzbd and deletes its folder. The folder stays if another download or your library uses it. With the box off, the download stays in SABnzbd with its files. Either way, Ryokan blocklists the release. Only SABnzbd has this box. It doesn't change what **Dismiss** does under [Activity → Misgrabs](activity.md#misgrabs).

Ryokan never removes downloads that were only partly imported, or torrents you paused yourself.

To keep seeding a torrent for good, move it to another category once Ryokan has imported it. Ryokan then leaves it in the client, even when you delete the episode or a better release replaces it. In qBittorrent, a subcategory of Ryokan's category counts as another category. A torrent you move before it has finished is still imported. Ryokan leaves its files in place then, even in Move mode, and **Cancel download** doesn't remove it from the client.

!!! note "Let Ryokan do the removing"
    The client has to keep a finished download until Ryokan has imported it. Set torrent clients to pause or stop at their limit, not to delete, and set SABnzbd to keep completed jobs in its history. If the client removes a download first, Ryokan never sees it finish. For qBittorrent, **Test** warns you about this setting.

## Per-client download paths

Fill in a client's **Download path** when Ryokan and the client see the download folder at different paths. For example:

- the client saves to `/data/torrents`, but Ryokan has the same folder mounted at `/downloads`
- the client runs on a seedbox that you have mounted locally

Ryokan replaces the start of each path the client reports with this value.

Use the folder that holds unfinished downloads as well as finished ones. The rTorrent image above keeps them in `temp` and `complete`, so use the folder with both in it. With only `complete`, imports work, but removing an unfinished download leaves its files on disk.

Ryokan also leaves them when rTorrent has another name for that folder and saves straight into it, with no `temp` or other folder inside, because it can't be sure it sees the right files. A torrent you took only some of the files from counts as unfinished here.

Leave it empty when both use the same path, as in the [quick start](quick-start.md).

## Routing grabs to clients

With more than one client, Ryokan chooses in this order:

1. The client set on the indexer, if any.
2. For Nyaa, the client set on the Nyaa card.
3. The default client for the type of download: the torrent default for torznab indexers and Nyaa, the Usenet default for newznab indexers.

The download keeps the client it was sent to, so changing a default later doesn't affect downloads already running. If you grab a release again while it's downloading, Ryokan adds to that download, even when the new grab comes from an indexer with another client. To move a release to another client, cancel the download first.

If the client set on an indexer, a feed or the Nyaa card is turned off, Ryokan grabs nothing from that source until you turn the client back on or choose another one. It doesn't use the default client instead. Settings → Indexers marks such a client **(turned off)**, and System → Logs says which source is waiting.

You can't change a client's type from a torrent client to SABnzbd, or back, while an indexer, a feed or the Nyaa card that needs the old type is set to it. Add a new client instead.

## Troubleshooting

### Test fails

- **Cannot connect**: a URL with a service name only works inside the same compose file. Try the client's IP address and published port.
- **Wrong port**: inside a compose file, use the client's own port (SABnzbd's 8080), not the host port you mapped it to (8081 in the quick start).
- **qBittorrent says Unauthorized**: the name in Ryokan's URL isn't under **Tools → Options → Web UI → Server domains** in qBittorrent.
- **SABnzbd says Unauthorized**: you pasted the NZB key. Use the full API key.
- **SABnzbd returns 403**: the name in Ryokan's URL isn't in `host_whitelist`.

### A grab never appears in qBittorrent

Ryokan downloads the `.torrent` file itself and hands it to qBittorrent, so qBittorrent doesn't need to reach your indexer. When the link gives no torrent (the indexer is down, the link has expired, or it holds an NZB), the grab fails and Ryokan says why instead of reporting it as grabbed.

If the link needs a login that only qBittorrent has, Ryokan passes it the link and waits up to 35 seconds for the torrent to appear. When it doesn't, qBittorrent's log says why:

```sh
docker compose logs qbittorrent | tail -50
```

---

*Page last edited: 2026-12-23.*
