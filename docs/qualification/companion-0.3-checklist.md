# Companion 0.3: tablet checklist

libreboox Companion 0.3.0 sets the tablet's time server and connectivity check and restores them on **Unenroll** ([guide](../guide.md) sections 9 and 10). Checked on the Go 10.3 (Android 15) before the release that bundles it; the key list below is provisional until the first section is done.

**How:** do the action, then note the result: `confirmed`, or `differs:` and a note. `adb shell settings get global <key>` reads a setting (`null`: not set).

## Before: the stock values

**Before:** the tablet is on stock (or unenrolled), on USB.

| To confirm | On the tablet | Result |
|---|---|---|
| The stock values are written down. | `settings get global` for `ntp_server`, `captive_portal_http_url`, `captive_portal_https_url`, `captive_portal_fallback_url`, `captive_portal_other_fallback_urls`, `captive_portal_mode`, `captive_portal_use_https`; `cmd device_config list connectivity \| grep -iE 'captive\|ntp'`. | |
| The time-server value format. | `settings put global ntp_server ptbtime1.ptb.de`, then `cmd network_time_update_service force_refresh`; `dumpsys network_time_update_service` names ptbtime1. Restore the stock value. | |
| An https address works for every probe key. | Set the four captive-portal keys to `https://<libreboox>/generate_204` (the http key too), toggle Wi-Fi: `dumpsys connectivity \| grep -i validated` shows VALIDATED; `dumpsys network_stack` probes libreboox only. No DeviceConfig value overrides them. Restore the stock values. | |

## Set up and running

| To confirm | On the tablet | Result |
|---|---|---|
| A fresh setup applies the values. | USB setup (Set up tablet). After the restart the companion shows Connected, **Time server** and **Connectivity check** as set; `settings get global` shows libreboox's value for every key above (`captive_portal_other_fallback_urls` empty). | |
| Wi-Fi has internet without BOOX. | Wi-Fi shows connected, no "no internet" mark; `dumpsys connectivity` shows VALIDATED. | |
| The clock is right. | `adb shell date` matches the computer's clock within a few seconds. | |
| A changed time server is applied. | **Integrations, Tablet**, Time server: another host, Save. Open the companion: `settings get global ntp_server` shows the new host. | |
| The block list is on the tablet. | Companion, **Check connections**: the rows appear; **Block list** shows 26 hosts. **Copy** puts them on the clipboard; **Save as file** writes `libreboox-blocklist.txt`. | |

## Unenroll

| To confirm | On the tablet | Result |
|---|---|---|
| Unenroll restores stock without libreboox. | Stop libreboox. Companion, **Unenroll**: every key above is back to its stock value (from the first section). | |
| Stock still has internet. | Wi-Fi VALIDATED on stock after Unenroll. | |
