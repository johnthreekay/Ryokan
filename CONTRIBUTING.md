# Contributing

Bug reports, feature requests and pull requests are welcome. Pull requests go to the `dev` branch.

For anything bigger than a fix, open an issue first, so nobody builds something that won't be merged.

## Build and test

[Build from source](docs/from-source.md) lists what to install. Then:

```sh
cargo run      # http://localhost:8978, with its data in ./data
cargo t        # every test (needs cargo-nextest)
cargo t name   # only the tests with this in their name
```

Before you push, run what CI runs:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --features test-support -- -D warnings
```

A fix comes with a test that fails without it. No test may reach the internet.

## The one thing to know first

**One AniList entry is one series, and it only has a season 1.**

AniList has no seasons. The second season of a show is an entry of its own, so in Ryokan it is a series of its own, with its own folder, and its files are named `S01E01` onward. Release groups don't see it that way: the same episode can come out as `S02E01`, as `- 13`, or as `S2 - 01`. Much of the code is there to tell which series and episode a release really holds.

## Words you will meet

| Word | What it means here |
|---|---|
| Entry | One AniList page. A season, a film and an OVA are each one. |
| Cour | About 12 weeks of episodes. A season of two cours can be one entry or two. |
| Offset | How many episodes came before an entry's first one. With an offset of 12, a release's `- 13` is episode 1. |
| Batch, or pack | One release with several episodes, sometimes of several series. |
| Special | An episode outside the count, like an OVA on a disc. It goes to `Specials/`. |
| Grab | A release sent to a download client, and its row in `grabbed_torrents`. |
| Hash | The id of a torrent, and what a grab finds its download by. SABnzbd has job ids instead. |
| Tag | The row in `episode_tags` that says what an episode's file is, or that it is downloading. |
| Source | Where the video is from: Blu-ray, web, TV or DVD. |
| Custom Format | A rule that adds to or takes from a release's score, as in Sonarr. |
| SeaDex | releases.moe, a list of the best release of each anime. |
| Misgrab | A download that turns out to hold another series than it was grabbed for. |
| Shim | The part of the API that answers as Sonarr or Radarr would, for apps like Seerr. |

## What happens to a grab

1. A release is found, by a search (`services/auto_search`), a feed (`services/rss`), autobrr (`handlers/webhook/autobrr.rs`) or a person (`handlers/search.rs`, `handlers/grab.rs`).
2. Its title is read (`crates/release-title`), and matched to a series (`services/identify`) and its episodes (`services/numbering.rs`).
3. It is scored (`services/scoring.rs`) and compared with the file that is there (`services/source`).
4. It is sent, and the grab recorded (`services/grab_send.rs`). Every grab goes through here.
5. The files of the download are checked against the series (`services/misgrab`).
6. Once it has finished, it is found in its client (`services/post_processing/listings.rs`) and imported (`services/post_processing/import`). The file it replaces goes to the recycle bin (`services/recycle`).
7. A grab that is not imported, because it failed or was removed, ends in `services/grab_end.rs`, which frees its episodes for the next search.

[`src/services/mod.rs`](src/services/mod.rs) has a line about every other part.

## Finding your way

- `src/handlers` has the pages and the API, `src/services` does the work, `src/models` has the database. `templates` and `static` are the interface: server-rendered HTML with htmx, no bundler.
- [`src/models/migrations/schema.sql`](src/models/migrations/schema.sql) has every table. It is written by a test, and the tests start from it. After you change a migration, run `RYOKAN_WRITE_SCHEMA=1 cargo t schema_file`.
- The `AGENTS.md` files are notes for coding agents, and the most detailed notes there are. Read the one in the folder you are changing. They list what looks wrong and isn't.
- Some tests read the source, and fail when a rule is broken: a grab sent past `grab_send`, a color outside a theme, a redirect htmx can't follow. The message says what to use.

## Text in the interface

Short and plain, in US English. Say what the person sees or can do, not how it works inside.
