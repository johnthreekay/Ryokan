# External accounts

Link your AniList or MAL account and Ryokan adds the anime on your lists to your library, then keeps up with changes you make there.

You link accounts under **Settings → Connections**.

## Linking AniList

1. In Ryokan, go to **Settings → Connections** and click **Link AniList**.
2. AniList opens in a new tab. Sign in if you need to, then click **Approve**.
3. The tab asks **Is this your Ryokan?** and shows an address. If it's yours, click **Send token**.
4. Return to Ryokan. The tab closes on its own.

If your browser blocked the new tab, allow pop-ups for Ryokan and click **Link AniList** again. If the tab opened but Ryokan still shows the linking box, click **Copy by hand instead** in the tab and paste the token and state into that box. They only work in the box that's still open. If you closed it, click **Link AniList** again to start over.

An AniList link lasts about a year. After that Ryokan asks you to link again.

## Linking MAL

The steps are the same: click **Link MyAnimeList**, approve, click **Send code**, and return to Ryokan.

A MAL link renews itself until you remove Ryokan from your MAL apps or change your MAL password.

## Watch-list sync

Ryokan checks the linked account every 30 minutes. You can change that with **Sync interval (minutes)**, down to a minimum of 15.

Tick the lists you want synced (Watching, Plan to Watch, Paused, Dropped, Completed) and press **Save**. On each check, Ryokan adds series that are new on those lists and updates monitoring for series whose status changed. It notices anime you removed about once a week. If a series couldn't be added, for example because MyAnimeList was too busy to answer, later checks try it again.

On AniList you can hide an anime from your status lists and keep it on a custom list only. If that series is already in your library, the sync keeps following its status. If it isn't, the sync doesn't add it until you stop hiding it.

**Sync now** runs a check immediately.

### What the sync monitors

A synced series is monitored by its status on your list:

| Status on your list | Monitoring |
|---|---|
| Watching, Plan to Watch | All Episodes |
| Paused, Dropped, Completed | None |

With **Skip already-watched episodes** on, a series you're Watching is set to Future Episodes instead. The episodes that have already aired aren't downloaded, and new ones are as they come out.

If you pick a mode yourself under **Episode monitoring**, Ryokan keeps it and the sync leaves that series alone. When that's the case, the menu shows **pinned** beside the episode count. To have the series follow your list again, pick **Sync from AniList** (or **MyAnimeList**) in the same menu, and Ryokan reads your list straight away.

You can pick the same option when you add a series. If the series isn't on your list, nothing is monitored until it is.

## Keeping a removed series off the sync

Removing a series from Ryokan doesn't remove it from your AniList or MAL list, so the next sync adds it back.

To prevent that, tick **Keep it off my … sync** when you remove the series. It goes on the **Sync exclusions** list under Settings → Connections, and syncs skip it until you press **Allow again** there.

The same list also keeps out a sequel that [Future Seasons](wanted.md#future-seasons) added and you removed.

## One account at a time

You can only link one account at a time. While it's linked, the series page shows your score for that series. The library cards show it too while the library is sorted by **My score** (in the **Sort** menu).

**Unlink** removes the link and the scores that came from it. The series it added stay in your library.

## Troubleshooting

- **Re-link required**: the link has expired or been revoked. Click **Unlink**, then link the account again.
- **Syncs seem stalled**: AniList limits how many requests Ryokan can make each minute. See [Troubleshooting](troubleshooting.md#anilist-keeps-returning-429-too-many-requests).
- **Linking fails right after you paste the token**: linking counts against the same AniList limit. Wait a minute and try again. See [Troubleshooting](troubleshooting.md#anilist-per-account-cooldown-stuck-past-60s).
- **One MAL entry covers several series**: AniList sometimes splits one MAL entry into parts. A status change on MAL applies to every part in your library, but the sync doesn't add parts you don't have.

---

*Page last edited: 2026-12-23.*
