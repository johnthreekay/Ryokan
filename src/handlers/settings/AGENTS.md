# handlers/settings/AGENTS.md

Rules for the Settings handlers that the wider handler notes have no room for. Loads with any file under `src/handlers/settings/`. How Settings saves, write-only secrets and the built-in Nyaa card are in `src/handlers/AGENTS.md`.

Keep this file under 40,000 characters (`wc -m`): past that, a Claude Code session with a 200K context window is given only its start. `tests/agents_md_audit.rs` enforces it.

## Where a setting goes

The arrangement is the owner's (2026-12-23): a setting sits with what it acts on, and System holds no settings except those of its own tools.

- **General**: how Ryokan looks (theme, title language) and About. Not a place for whatever fits nowhere else, which is what it used to be.
- **Media Library**: the files. The folder, post-processing, naming, the recycle bin.
- **Grabbing**: when Ryokan searches and what happens around a grab. RSS sync, automatic searches, the Search page's order, the picker, misgrabs.
- **Quality**: which release wins, and upgrades. **Release Groups** has the group lists over its source map, with a form of their own.
- **Connections**: the media server, linked accounts, the Sonarr and Radarr APIs. **Notifications** is a list, as Download Clients and Indexers are.
- **System → Backup** has its schedule beside its buttons. What Ryokan did with downloads and releases (misgrabs, RSS decisions) is under Activity, and Needs Review is under Library. The old `/system?tab=` addresses redirect (`system::moved_section`).

A hint is one short line, the owner's rule: a value, a limit or a consequence. The reasons go in the docs.

## The media server connection

- **The live client (`AppState.jellyfin`) is the saved connection, whether or not it answered the save's test** (`connect_media_server`, then `install_saved_media_server`), as at boot, which installs it untested. It used to be "the tested one or none": any Connections save while the server was restarting dropped the client, and every library refresh after an import was skipped until the next save or a restart, under a warning that read as a passing problem. Only a cleared address or key disconnects. The failed test is still the save's warning.
- **The client is built from the database after the test, not from the save that asked.** The test runs outside `CONFIG_WRITE_LOCK` and can take ten seconds; a save whose slow test finished last put its own, older connection over a newer save's.
- **The first-run library step is the exception** (`setup_library`): a server that does not answer there is left unconnected until it is saved again, since the address was typed a moment ago and the page says so.
- **The card's files switch is one setting with two names** (`config.write_nfo_files`; what it governs is `services::jellyfin::MetadataFiles`): "Write NFO files", or "Write Plex match files" when the Type is Plex. The names are `MediaServerKind::files_switch_label`: the row is drawn with the saved Type's, each Type option carries its own as `data-follower-name`, and `settings_form.js` renames the row of the control marked `data-name-follows="media_server_kind"` when another Type is picked. The save reads the box only when the hidden `write_nfo_files_shown` came with it, since an unticked box posts nothing and the switch is on by default: a form from a page drawn before the switch would have turned it off. The first-run library step does not show it.

## The media root notice

- **`media_root_notice.html` is swapped alone** (`library::accept_media_root`, "This folder is right"): an answer with the whole Media Library form would drop what is typed in it. Its hidden fields are the folder that was shown, and `library_root::accept` refuses any other. The rule behind the question is in `src/handlers/library/AGENTS.md`.

## Lists

- **A save for a row that is gone says so.** The edit dialog of a download client, an indexer or a direct feed that was deleted in another tab answered as a save with nothing written; each upsert now refuses with "This ... was deleted. Nothing was saved." (`download_clients::update` also answers `RowNotFound` and changes nothing: it used to clear the protocol's default flag first.)
