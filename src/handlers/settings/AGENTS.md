# handlers/settings/AGENTS.md

Rules for the Settings handlers that the wider handler notes have no room for. Loads with any file under `src/handlers/settings/`. How Settings saves, write-only secrets and the built-in Nyaa card are in `src/handlers/AGENTS.md`.

Keep this file under 40,000 characters (`wc -m`): past that, a Claude Code session with a 200K context window is given only its start. `tests/agents_md_audit.rs` enforces it.

## The media server connection

- **The live client (`AppState.jellyfin`) is the saved connection, whether or not it answered the save's test** (`connect_media_server`, then `install_saved_media_server`), as at boot, which installs it untested. It used to be "the tested one or none": any Connections save while the server was restarting dropped the client, and every library refresh after an import was skipped until the next save or a restart, under a warning that read as a passing problem. Only a cleared address or key disconnects. The failed test is still the save's warning.
- **The client is built from the database after the test, not from the save that asked.** The test runs outside `CONFIG_WRITE_LOCK` and can take ten seconds; a save whose slow test finished last put its own, older connection over a newer save's.
- **The first-run library step is the exception** (`setup_library`): a server that does not answer there is left unconnected until it is saved again, since the address was typed a moment ago and the page says so.

## Lists

- **A save for a row that is gone says so.** The edit dialog of a download client, an indexer or a direct feed that was deleted in another tab answered as a save with nothing written; each upsert now refuses with "This ... was deleted. Nothing was saved." (`download_clients::update` also answers `RowNotFound` and changes nothing: it used to clear the protocol's default flag first.)
