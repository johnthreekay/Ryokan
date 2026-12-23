# services/anilist/AGENTS.md

Primary metadata provider. `mod.rs` owns the GraphQL client, `DETAIL_CACHE`, and batch fetch helpers; `rate_limit.rs` owns the process-wide throttling state machine.

`RYOKAN_ANILIST_API_BASE` is re-read on every request rather than cached, so the `tests/external_sync_e2e.rs` wiremock fixture can flip it per-fixture without process restart.

## Request headers (the Referer gate)

Every GraphQL POST is built by `anilist_post(&client)`, which sets `User-Agent: Ryokan/0.1` and `Referer: https://github.com/johnthreekay/Ryokan` (`ANILIST_REFERER`). The Referer is load-bearing since 2026-09-07: AniList's "The AniList API has been temporarily disabled due to severe stability issues" 403 is a Referer gate, not an outage. A request with no Referer (the default for every scripted client) gets that body; a request with any Referer, project URL included, gets a normal answer with `X-RateLimit-*` headers. User-Agent and Origin play no part. The project URL is an honest identifier, not an anilist.co impersonation; if AniList ever narrows the gate to its own origin the 403 path and the MAL fallback behave exactly as they did during the outage. Build new AL requests through the helper (`handlers::oauth::fetch_anilist_viewer` does too) so the header is never forgotten; the bare-`client.post` shape has no test that fails, only a library that silently reads MAL.

Each query is sent as `compact_gql` makes it (every run of whitespace one space, built once into a `LazyLock`), and the detail fields leave out `streamingEpisodes`, which nothing reads and which was a third to a half of a response (`detail_queries_are_compact_and_lean`). Keep quoted strings and `#` comments out of the queries (pass strings as variables), since compacting would change a string and let a comment swallow the rest of the query.

## Rate-limit state machine

Behind `LazyLock<Mutex<_>>` in `rate_limit.rs`. Reads `X-RateLimit-Limit` / `X-RateLimit-Remaining` / `X-RateLimit-Reset` from every AL response and adapts between two modes:

1. **Full headroom**: minimum inter-request spacing.
2. **Throttled**: wait until window-reset once `Remaining` drops below `REMAINING_HEADROOM_THRESHOLD` (3).

On 429 or 5xx, writes a cooldown-until timestamp using AL's `Retry-After` (capped at 5 minutes) or a 60s default, plus a mandatory **2-second safety margin past the window boundary**. Without the margin, waiting exactly the Retry-After value lands the next request at the boundary and trips a fresh 429.

Touch the safety margin, threshold, or taxonomy carefully — they're load-bearing for how the metadata chain behaves under throttle.

## Failure taxonomy

`classify_anilist_failure` returns three-way:

| Variant | Error-string prefix | Downstream policy |
|---|---|---|
| `RateLimited` | `"AniList rate-limited"` | Defer + retry. Falling back to Jikan would just move load and rapidly exhaust Jikan's 3 req/s budget too. |
| `Unavailable` | `"AniList unavailable"` | **Only this falls back to Jikan.** |
| `NotFound` | `"AniList not found"` | Stays not-found. |

Callers match on the **prefix string**, not HTTP codes. Adding new wordings requires updating the tag, not the policy.

## Three tries for a scan

A Library Import scan runs inside `patience::patiently` (a task-local, so no signature carries it): each search and each lookup by id in it takes up to three requests, 2 and 5 seconds apart. Everywhere else one failure is final, and a search then asks MAL.

- **Once one search or lookup has failed all three, the rest of the scan gets one try each**, and those waiting beside it stop. Each card would pay for a dead AniList otherwise.
- **A cooldown of up to 65 s is waited out, at most twice.** AniList's window is a minute. A Cloudflare block's five minutes send the card to MAL.
- **A 5xx without `Retry-After` starts its cooldown only when the search gives up** (`SearchFailure::Down`), or it would stop that search's own next try. A lookup's 5xx starts none.
- "AniList not found" is an answer and is not asked again.

## Jikan cooldown (the fallback side)

`services::jikan::JIKAN_COOLDOWN_UNTIL` is the Jikan equivalent of the AL rate-limit machine, simpler. When Jikan 429s, sets "unavailable until Instant" so subsequent calls return a clean cooldown error rather than hammering the API and piling up more 429s. **60s default, 300s max**, honors response `Retry-After` when present. Read `services/jikan.rs` if you're touching how the fallback chain handles rate limits — the AL→Jikan handoff assumes both sides have working cooldowns.

## Episode 0

AniList counts the episode 0 of some entries: Mushoku Tensei II is 13 episodes, released as `S2 - 00` to `S2 - 12`, and `S2 - 13` is Part 2's first. MAL, TVDB, TMDB and every release leave it out, so Ryokan does too, in two places that have to agree:

- `anibridge::CacheBuilder::leave_out_episode_zero` renumbers the entry's TVDB and TMDB ranges from its episode 1 when the mappings load, and keeps the count that includes the 0 (`counted_with_zero`).
- `own_counts` takes the 0 out of that count, and only that one, in every detail and relation AniList sends (the search results likewise). A count AniList corrects later matches nothing and stays.

Tables not loaded yet correct nothing, so a metadata sweep due at startup waits for them (`anibridge::wait_if_expected`). A page or an add does not wait: it can store the higher count until the next refresh.

Only an entry another one follows right behind in the same TVDB season (four in the mappings of December 2026). There the last number is the next entry's first release, which filled an episode that does not exist. Elsewhere nothing takes the number, and nothing says it is not the entry's. An existing row gets its count at its next metadata refresh.

## `DETAIL_CACHE`

Per-AL-id memoization. Partial-recovery paths read from it after a failed batch fetch — `get_anime_details_batch` aborts on first Err but writes from completed chunks survive in the cache. Auto-expand's transitive neighbor-fetch fallback relies on this.

## Negative-ID sentinel

Series added via the Jikan fallback with no AL mapping store as `series.anilist_id = -mal_id`. **Every AL call site filters `id > 0`** (see `get_anime_details_batch` around `mod.rs:1326`) so synthetic ids don't leak into AL requests and instead route back through Jikan on refresh.

**User-visible consequence**: SeaDex is keyed by positive AL id, so series added this way are silently invisible to SeaDex-driven scoring (the SeaDex Custom Format and toggle never fire for them). New code that joins against AL ids must preserve the `> 0` filter or explicitly document the negated case.

## Airing schedule batch query

`Page.airingSchedules` is the batch-query shape for calendar use cases. **Rate limit degrades to 30/min** on this endpoint. Negative-AL-id series are blind to this query for the same reason as SeaDex.
