# services/notifications/AGENTS.md

Outbound notifications: the webhook and Discord senders, and what a custom script means for the library. Loads with any file under `src/services/notifications/`. How a script is run and the dispatcher's rules are in `src/services/AGENTS.md` ("Notifications").

Keep this file under 40,000 characters (`wc -m`): past that, a Claude Code session with a 200K context window is given only its start. `tests/agents_md_audit.rs` enforces it.

## How events are sent

- **The events for one address are sent one at a time, in order, and a 429 is waited out** (`lane.rs`; the dispatcher's `fan_out_one`). An import pass raises an event per file some 80 ms apart. Sent all at once, a season pack ran into Discord's limit (5 requests in 2 seconds per webhook) and the channel showed the first five imports. A 429 keeps its turn, waits what the receiver asks (at most 5 minutes; with no time given, or a longer one, 1, 2, 4 and 8 seconds) and goes out again, five times at most. The shortest wait is half a second, doubled each time, since another app on the webhook can take the place the receiver named.
- **Discord's own time is the body's `retry_after`, not the header** (`discord::body_retry_after`). Real webhook 429s carried `Retry-After: 1755` beside `"retry_after": 0.3`: the header counts milliseconds until all 5 places are free, the body seconds until the next one. Read as seconds, the header was half an hour, over the cap, and every message past the limit was dropped.
- **Only a 429 is sent again** (`SendError::RateLimited`): it says the receiver took nothing. After a timeout or a 500 the event may have arrived, and a second copy is worse than none.
- **A lane is per address, not per provider** (`NotificationProvider::receiver`): two providers with one Discord webhook share its limit. It holds 1,024 events; past that they are dropped with a "send failed". Scripts have no lane, only their own queue.
- **An event that waited asks again whether it is still wanted** (`wanted_by`): deleting or disabling the provider, changing its address, or unticking the event reaches what is still waiting. Waiting events are in memory, and a stop drops them.
- **`dispatch_holding` waits for the scripts alone**: its claim on the imported file (below) holds up the episode's next import, and must not last as long as a receiver's rate limit.

## Import events

- **Every file an import places sends `Imported`, a special too** (Sonarr's On Import), with `special: true`: `episode_number` is then its number in `Specials/`, not the series' episode of that number. So `emit_imported` reads no tag row for it (`quality_tag` is empty; Discord refuses a message with an empty field, so the embed leaves Quality out) and `script::claim` makes no claim, which would hold up that episode's import.
- **Every import that fails sends `Import failed`**: per file, or once for the download when it fails as a whole (`run_once`'s `Err` arm, a client error, a stall), only after the grab's own write landed. A refused special has no `episode_number`.

## What leaves with a request

- **A webhook's address and headers go to the receiver they were given for and nowhere else** (`webhook::WEBHOOK_HTTP_CLIENT`, which Discord's sender shares). The address is a secret as much as a header is: ntfy, Gotify and Home Assistant carry their token in it and Discord in its path, and `handlers::secret_field` keeps both write-only on the page. The client follows no redirect and sends no `Referer`. With reqwest's defaults it followed ten redirects to any host, dropped only `Authorization` and cookies on the way, so a custom `X-Api-Key` went along, and named the first address in `Referer`.
- **A webhook's redirect is followed by hand, as the same POST** (`webhook::post_event`, `takes_the_event`), and only on the same receiver (`same_receiver`: the same scheme, host and port, or plain HTTP to HTTPS on the default ports of the same host; never back down to HTTP, never another port). reqwest follows a 301 or 302 as a GET with no body: the event is lost, and ntfy answers that GET with its web app, a 200 that read as sent. 307 and 308 are followed on the receiver; a 301 or 302 only to the same path and query (nginx's `return 301 https://$host$request_uri`, a trailing slash), since any other is a page such as a sign-in form, which can answer the POST with a 200. A redirect not followed is a failed send that names the host it points at and nothing more of the address. `wiremock_tests/redirects.rs` holds all of it; a new sender uses this client.

## A script and the file it works on

- **Nothing is placed for an episode while a script is queued or running for its file** (`script::Claim`, `script::at_work_on`). Sonarr waits for a custom script inside the import, so the episode's next import cannot start before it ends. Ryokan's scripts are queued, and an encode takes minutes to hours. An upgrade that landed meanwhile took the path the script had been given, and the script then moved its encode of the old release over it, or deleted it as "the original" (sickbeard_mp4_automator's default), with the upgrade's name on the record.
- **A claim is made in `emit_imported`, before it returns, and again by the queued `Job`.** The first covers the moment until the spawned dispatch has queued the run, since the import pass goes straight on to its next download. The job's lives until the run has ended, timed out or been dropped. Claims are in memory, as the queue is, and only an `Imported` event makes one.
- **It is asked by series folder and episode, not by path**: a converter leaves another extension behind, and the next release's name can differ.
- **Who asks**: `import_torrent`, for the whole download before anything of it is placed (a file left out of an import is never come back for). The grab stays `pending` (`ImportOutcome::ScriptAtWork`), and the wait never counts as an import stall, since a queue of encodes can outlast `import_stall_hours`. Library Import leaves such an episode alone and says so. A new path that places or replaces a library episode asks too.
- **Not covered**: work a script leaves running after it has exited (the docs tell the user), and what a person does by hand to the file meanwhile (the episode delete, the recycle bin's Restore).
