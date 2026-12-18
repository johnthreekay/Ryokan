# services/notifications/AGENTS.md

Outbound notifications: the webhook and Discord senders. Loads with any file under `src/services/notifications/`. Custom scripts and the dispatcher's rules are in `src/services/AGENTS.md` ("Notifications").

Keep this file under 40,000 characters (`wc -m`): past that, a Claude Code session with a 200K context window is given only its start. `tests/agents_md_audit.rs` enforces it.

## What leaves with a request

- **A webhook's address and headers go to the receiver they were given for and nowhere else** (`webhook::WEBHOOK_HTTP_CLIENT`, which Discord's sender shares). The address is a secret as much as a header is: ntfy, Gotify and Home Assistant carry their token in it and Discord in its path, and `handlers::secret_field` keeps both write-only on the page. The client follows a redirect only on the same receiver (`same_receiver`: the same scheme, host and port, or plain HTTP to HTTPS on the default ports of the same host; never back down to HTTP, never another port) and sends no `Referer`. With reqwest's defaults it followed ten redirects to any host, dropped only `Authorization` and cookies on the way, so a custom `X-Api-Key` went along, and named the first address in `Referer`. A redirect it does not follow is the receiver's answer and is reported with its status. `wiremock_tests/redirects.rs` holds both directions; a new sender uses this client or the same policy.
