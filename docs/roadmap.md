# Roadmap

Ideas the owner put here for later evaluation; none of them is planned work yet. Findings behind them are in [qualification/phase3-ai-checklist.md](qualification/phase3-ai-checklist.md) (status 2026-12-15).

## Meeting minutes on the tablet

libreboox serves the minutes routes (`service/ai/meetings/…`), but the notes app shows AI minutes only when the global setting `key_enabled_beta_features` holds `MEETING_NOTE` (`NoteConfig.getEnableMeetingNote`). The launcher's Beta features page writes that setting from `GET service/noteLab/features` (`ContentService.getLabFeatures`; answer `{data:{list:[{key:"MEETING_NOTE",config:…}]}}`), which libreboox answers 404 today.

To evaluate: serve that list, then turn the feature on in the launcher's Beta features. Unknown: whether the page appears for this cluster or needs a join step first (`hasCheckedBetaFeature`), and what the WeChat confirm (`MeetingMinutesPopup`, shown when no WeChat is bound) does when dismissed.

## Cluster language `zh` (further evaluation)

Every BOOX app carries a feature table per cluster language (`res/raw/dataconfig_<model>.json`, `ClusterFeatures`). Full-book analysis (Book summary, `READING_ASSISTANT`) and transcription in the notes app (`SPEECH_TO_TEXT`) are on only for `zh`; libreboox's cluster `lang` is `libreboox_…`, so the tablet hides both, as a stock EU tablet does. Nothing on the server can change that table.

A switch to `zh` (with `region` kept `self-hosted`) would also:
- move the tablet's connectivity check to `ntp.send2boox.com` (on the block list; Wi-Fi may then show no internet, against "internet must never break"), with `www.googleapis.cn` as fallback;
- turn on WeChat (Add books, account binding), the Chinese book shops, lunar dates and Chinese holidays;
- give app market, manual and OTA queries a Chinese locale;
- need a companion release (it requires `lang` = `clusterId` = `libreboox_…` and never rewrites `lang` in place) and likely a re-enrollment; the `aliyunAI` document follows the new `lang` (the tablet looks it up by `clusterLang`).

Unknown: whether Android marks Wi-Fi "no internet" with that host blocked, and `zh` checks in apps not yet disassembled (keyboard, gallery, clock, floating button).
