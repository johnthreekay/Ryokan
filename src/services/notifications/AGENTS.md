# services/notifications/AGENTS.md

Outbound notifications: the webhook and Discord senders, and what a custom script means for the library. Loads with any file under `src/services/notifications/`. How a script is run and the dispatcher's rules are in `src/services/AGENTS.md` ("Notifications").

Keep this file under 40,000 characters (`wc -m`): past that, a Claude Code session with a 200K context window is given only its start. `tests/agents_md_audit.rs` enforces it.

## What leaves with a request

- **A webhook's address and headers go to the receiver they were given for and nowhere else** (`webhook::WEBHOOK_HTTP_CLIENT`, which Discord's sender shares). The address is a secret as much as a header is: ntfy, Gotify and Home Assistant carry their token in it and Discord in its path, and `handlers::secret_field` keeps both write-only on the page. The client follows a redirect only on the same receiver (`same_receiver`: the same scheme, host and port, or plain HTTP to HTTPS on the default ports of the same host; never back down to HTTP, never another port) and sends no `Referer`. With reqwest's defaults it followed ten redirects to any host, dropped only `Authorization` and cookies on the way, so a custom `X-Api-Key` went along, and named the first address in `Referer`. A redirect it does not follow is the receiver's answer and is reported with its status. `wiremock_tests/redirects.rs` holds both directions; a new sender uses this client or the same policy.

## A script and the file it works on

- **Nothing is placed for an episode while a script is queued or running for its file** (`script::Claim`, `script::at_work_on`). Sonarr waits for a custom script inside the import, so the episode's next import cannot start before it ends. Ryokan's scripts are queued, and an encode takes minutes to hours. An upgrade that landed meanwhile took the path the script had been given, and the script then moved its encode of the old release over it, or deleted it as "the original" (sickbeard_mp4_automator's default), with the upgrade's name on the record.
- **A claim is made in `emit_imported`, before it returns, and again by the queued `Job`.** The first covers the moment until the spawned dispatch has queued the run, since the import pass goes straight on to its next download. The job's lives until the run has ended, timed out or been dropped. Claims are in memory, as the queue is, and only an `Imported` event makes one.
- **It is asked by series folder and episode, not by path**: a converter leaves another extension behind, and the next release's name can differ.
- **Who asks**: `import_torrent`, for the whole download before anything of it is placed (a file left out of an import is never come back for). The grab stays `pending` (`ImportOutcome::ScriptAtWork`), and the wait never counts as an import stall, since a queue of encodes can outlast `import_stall_hours`. Library Import leaves such an episode alone and says so. A new path that places or replaces a library episode asks too.
- **Not covered**: work a script leaves running after it has exited (the docs tell the user), and what a person does by hand to the file meanwhile (the episode delete, the recycle bin's Restore).
