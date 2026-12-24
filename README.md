# Ryokan

[![CI](https://github.com/johnthreekay/Ryokan/actions/workflows/rust.yml/badge.svg)](https://github.com/johnthreekay/Ryokan/actions/workflows/rust.yml)
[![License: GPL v3](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)

Ryokan is a self-hosted anime PVR. It can search indexers for releases, score them by quality, and send them to your download client. 

Supports qBittorrent, Deluge, Transmission, rTorrent, and SABnzbd.

Sonarr doesn't always work well for anime. The RSS sync for currently airing shows works just fine, but downloading season batches of shows that've finished airing almost always hangs the interactive search. Sonarr's anime mode searches each episode individually by absolute number, so a finished season means dozens of separate searches per indexer instead of one batch grab. That's why I built a drop-in replacement for Sonarr for people who watch anime.

## Documentation

- [Getting Started](https://johnthreekay.github.io/Ryokan/docs/#get-started): install via Docker, configuration, FAQ.
- [Build from source](https://johnthreekay.github.io/Ryokan/docs/from-source/): for development or non-Docker deployments.

## Screenshots

<img width="1920" height="1080" alt="Library: series cards with cover art and how many aired episodes you have" src=".github/screenshots/library.webp" />
<img width="1920" height="1080" alt="Series page: hero banner, metadata, and related entries" src=".github/screenshots/series.webp" />
<img width="1920" height="1080" alt="Series page: the episode table with per-episode quality" src=".github/screenshots/episodes.webp" />
<img width="1920" height="1080" alt="Search: Nyaa results scored and ranked, with one-click Grab" src=".github/screenshots/search.webp" />

---

## Status

Ryokan is a one-person vibecoded project. You can expect some occasional bugs. See [Releases](https://github.com/johnthreekay/Ryokan/releases) for version-to-version changes.

## Contributing

Bug reports, feature requests, and PRs are welcome. PRs target the `dev` branch. [CONTRIBUTING.md](CONTRIBUTING.md) explains how to send one, and [ARCHITECTURE.md](ARCHITECTURE.md) how the code fits together.

## Security

Please report security issues privately. See [SECURITY.md](SECURITY.md).

## License

Ryokan is licensed under [GPL-3.0-or-later](LICENSE).

Third-party crate notices (MIT / Apache-2.0 / BSD / ISC) are bundled in [`licenses/THIRD_PARTY_LICENSES.html`](licenses/THIRD_PARTY_LICENSES.html).
