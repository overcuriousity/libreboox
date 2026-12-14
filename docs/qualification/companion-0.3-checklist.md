# Companion 0.3: tablet checklist

libreboox Companion 0.3.0 sets the tablet's time server and connectivity check and restores them on **Unenroll** ([guide](../guide.md) sections 9 and 10). Checked on the Go 10.3 (Android 15) before the release that bundles it. The first section was done on 2026-12-14 (tablet a2655c9a, firmware 4.2 and 4.3.1); its findings set the values the companion writes.

**How:** do the action, then note the result: `confirmed`, or `differs:` and a note. `adb shell settings get global <key>` reads a setting (`null`: not set).

## Before: the stock values

**Before:** the tablet is on stock (or unenrolled), on USB.

| To confirm | On the tablet | Result |
|---|---|---|
| The stock values are written down. | `settings get global ntp_server` (stock: `ntp1.boox.com`) and `settings get global captive_portal_http_url_config` (stock: JSON with `en-ntp.boox.com` and Google's addresses). | confirmed |
| The time-server value format. | `settings put global ntp_server '<value>'`, then `dumpsys network_time_update_service` (`getNtpConfig`). | confirmed: `a\|b` and `ntp://a\|ntp://b` give a list; `host:port` without `ntp://` is invalid and falls back to `time.android.com`; `ntp://host:port` works |
| Which setting the connectivity check reads. | Set Android's `captive_portal_*_url` keys to a test address, toggle Wi-Fi, read `dumpsys network_stack` (Validation logs). Then the same with `captive_portal_http_url_config`. | confirmed: BOOX's NetworkStack ignores Android's keys (probes stayed on en-ntp.boox.com and Google) and reads only `captive_portal_http_url_config`; with it every probe (http, https, fallback) went to the test address. No DeviceConfig override. |
| An https address validates the network. | `captive_portal_http_url_config` with `https://<libreboox>/generate_204` in all three lists, toggle Wi-Fi: VALIDATED. | |

## Set up and running

| To confirm | On the tablet | Result |
|---|---|---|
| A fresh setup applies the values. | USB setup (Set up tablet). After the restart the companion shows Connected, **Time server** and **Connectivity check** as set; `settings get global ntp_server` is `ntp://ptbtime1.ptb.de\|ntp://ptbtime2.ptb.de\|ntp://ptbtime3.ptb.de`; `captive_portal_http_url_config` names only libreboox's `/generate_204` in all three lists; `dumpsys network_stack` shows probes to libreboox only. | |
| Wi-Fi has internet without BOOX. | Wi-Fi shows connected, no "no internet" mark; `dumpsys connectivity` shows VALIDATED. | |
| The clock is right. | `adb shell date` matches the computer's clock within a few seconds. | |
| A changed time server is applied. | **Integrations, Tablet**, Time server: another host, Save. Open the companion: `settings get global ntp_server` shows the new host. | |
| The block list is on the tablet. | Companion, **Check connections**: the rows appear; **Block list** shows 44 hosts (38 until the settings are in use). **Copy** puts them on the clipboard; **Save as file** writes `libreboox-blocklist.txt`. | |

## Unenroll

| To confirm | On the tablet | Result |
|---|---|---|
| Unenroll restores stock without libreboox. | Stop libreboox. Companion, **Unenroll**: every key above is back to its stock value (from the first section). | |
| Stock still has internet. | Wi-Fi VALIDATED on stock after Unenroll. | |
