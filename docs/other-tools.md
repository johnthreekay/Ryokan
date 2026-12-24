# Other tools

Tools made for Sonarr and Radarr can work with Ryokan too. Ryokan answers them the way Sonarr and Radarr would, so you add it wherever the tool asks for one of those.

For Seerr, see the [Quick start](quick-start.md). For calendar apps, see [Calendar](calendar.md).

## Turn on the API

Do this once, before you connect the first tool.

1. In Ryokan, go to **Settings → Connections**.
2. Under **Sonarr API**, turn on **Enable Sonarr API** and click **Generate** beside the key.
3. Do the same under **Radarr API** if the tool handles films too.
4. Save.

These are the addresses to use:

| The tool asks for | Address | Key |
|---|---|---|
| A Sonarr server | `http://ryokan:8978` | The Sonarr key |
| A Radarr server | `http://ryokan:8978/radarr` | The Radarr key |

`ryokan` works when the tool is in the same compose file. Otherwise use the address you open Ryokan with in a browser. If the tool has a separate field for the URL base, put `/radarr` there.

## Prowlarr

Prowlarr can add its indexers to Ryokan for you, and it updates them when you change something there.

1. In Prowlarr, go to **Settings → Apps**, click the plus and pick **Sonarr**.
2. Fill in the fields:

    | Field | Value |
    |---|---|
    | Prowlarr Server | `http://prowlarr:9696` |
    | Sonarr Server | `http://ryokan:8978` |
    | API Key | The Sonarr key from Ryokan |

3. Click **Test**, then **Save**.

The indexers show up under **Settings → Indexers** in Ryokan, with their priority and seed settings. Ones you already added from the same Prowlarr are updated, not added twice.

- An indexer has a single on/off switch in Ryokan. It follows **Enable Automatic Search** in Prowlarr's sync profile.
- Prowlarr doesn't tell Ryokan which trackers are private. Turn on **Private tracker** for those in Ryokan, and **Download whole torrents** if the tracker doesn't allow partial downloads.
- Ryokan picks the categories to search. The ones you choose in Prowlarr's app settings only decide which indexers it adds.
- To delete an indexer or change its name, do it in Prowlarr. It undoes those changes when you make them in Ryokan.

## Bazarr

[Bazarr](https://www.bazarr.media) downloads subtitles for what's in your library.

Bazarr has to see your library at the same path as Ryokan. If Ryokan's media root is `/srv/media/anime`, mount the folder there in Bazarr too. If you can't, fill in **Path Mappings** in Bazarr's settings.

1. In Bazarr, go to **Settings → Sonarr** and turn it on. The address is `ryokan`, the port is `8978`, and the key is the Sonarr key from Ryokan. Test it and save.
2. Go to **Settings → Radarr** and do the same with the Radarr key, and `/radarr` as the base URL.

Set up both. Films are on Bazarr's **Movies** page and everything else is on **Series**. A film that isn't on TMDB shows up under **Series**.

Bazarr checks for new episodes once an hour. To make it look right away, run **Sync with Sonarr** under **System → Tasks**.

## Dashboards

In a dashboard such as [Homepage](https://gethomepage.dev), use the Sonarr widget. This shows how many episodes are missing and downloading, and how many series you have:

```yaml title="services.yaml"
- Media:
    - Ryokan:
        href: http://ryokan.lan:8978
        widget:
          type: sonarr
          url: http://ryokan:8978
          key: your-sonarr-key
          enableQueue: true
```

Homepage's calendar widget works with it too.

## autobrr

There are two ways to send releases from [autobrr](https://autobrr.com) to Ryokan. The [webhook](configuration.md#autobrr-webhook) has a key of its own. The other way uses autobrr's built-in Sonarr client:

1. In autobrr, go to **Settings → Clients** and add a client of the type **Sonarr**. The host is `http://ryokan:8978` and the key is the Sonarr key from Ryokan.
2. Add a **Sonarr** action to your filter and pick that client.

Ryokan checks the releases the same way for both. With the Sonarr client, autobrr also shows why Ryokan didn't take one.

## cross-seed

[cross-seed](https://www.cross-seed.org) can ask Ryokan which show a release is, which gives it better matches on trackers that search by id:

```js title="config.js"
sonarr: ["http://ryokan:8978/?apikey=your-sonarr-key"],
radarr: ["http://ryokan:8978/radarr/?apikey=your-radarr-key"],
```

## Troubleshooting

**Prowlarr says it can't connect, or that its own URL is invalid.** Ryokan has to reach Prowlarr as well. The **Prowlarr Server** field needs an address that works from Ryokan, so not `localhost` when they run in containers.

**Bazarr's log has an error about SignalR.** That's how Sonarr tells Bazarr about changes right away. Ryokan doesn't have it, and Bazarr still syncs every hour.

**A tool isn't listed here.** Tools that change Sonarr's settings, such as Recyclarr, don't work with Ryokan. It has its own way to [import Custom Formats](configuration.md#custom-formats).

*Page last edited: 2026-12-23.*
