# Companion 0.3: tablet checklist

libreboox Companion 0.3.0 has three things: its status, **Check connections** with the block list, and **Unenroll** ([guide](../guide.md) sections 9 and 10). Check it on the Go 10.3 (Android 15) before the release that bundles it.

**How:** do the action, then note the result: `confirmed`, or `differs:` and a note.

**Status (2026-12-15):** the released companion is 0.4.1 (bundled with libreboox 2026.12.16); its rows here still apply. Passed: the update setup over USB (first row). Open: a fresh setup, the tablet's settings, the block list and Unenroll.

## Findings that removed the time-server and connectivity-check settings

Done on 2026-12-14 (tablet a2655c9a, firmware 4.2 and 4.3.1). An earlier 0.3 draft set both settings; after these findings the owner accepted BOOX's values and the feature was taken out before release.

| Found | How | Result |
|---|---|---|
| The stock values. | `settings get global ntp_server` and `settings get global captive_portal_http_url_config`. | `ntp1.boox.com`; JSON with `en-ntp.boox.com` and Google's addresses. |
| Which setting the connectivity check reads. | Android's `captive_portal_*_url` keys, then `captive_portal_http_url_config`, set to a test address; Wi-Fi toggled; `dumpsys network_stack`. | BOOX's NetworkStack ignores Android's keys and reads only its own JSON setting. |
| The time-server value format. | `settings put global ntp_server '<value>'`, then `dumpsys network_time_update_service`. | `ntp://host:port` works; a bare `host:port` is invalid and falls back to `time.android.com`. |
| The launcher writes both back. | Set `ntp_server` to another host, reconnect Wi-Fi. | Back to `ntp1.boox.com` within 30 seconds (`UpdateNTPServerAction`). The launcher writes the connectivity-check setting from its own resource the same way (`UpdateCaptivePortalAction`). |

## Set up and running

| To confirm | On the tablet | Result |
|---|---|---|
| A fresh setup connects. | USB setup (Set up tablet). After the restart the companion shows Connected and names no time server or connectivity check. | update setup confirmed 2026-12-15 (libreboox 2026.12.16, companion 0.4.0 to 0.4.1, tablet a2655c9a): all 7 steps passed, the served script was identical to the repo's; after the restart the home screen showed Connected, sync on, 6 notebooks and the USB-debugging warning. The companion turns USB debugging off after the restart, as designed. A fresh setup (wiped tablet) is not yet done. |
| The tablet's own settings stay. | `settings get global ntp_server` is `ntp1.boox.com`; `captive_portal_http_url_config` is the stock JSON. | |
| The block list is on the tablet. | Companion, **Check connections**: the rows appear; **Block list** shows 39 hosts. **Copy** puts them on the clipboard; **Save as file** writes them. | |

## Unenroll

| To confirm | On the tablet | Result |
|---|---|---|
| Unenroll restores stock without libreboox. | Stop libreboox. Companion, **Unenroll**: the BOOX cluster entry is back; the companion asks libreboox to forget the tablet when it can. | |
| Stock still has internet. | Wi-Fi VALIDATED on stock after Unenroll. | |
