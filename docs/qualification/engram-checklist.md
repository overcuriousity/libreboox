# engram and the tablet: checklist for every stage of the BOOX plan

Covers the plan `2026-12-boox-engram` end to end: the engram app on the tablet (stages 1 and 2), libreboox
answering with engram (stage 3, guide section 13) and engram's calendar in the BOOX calendar app (stage 4).
These rows need the owner's servers, engram and the tablet (BOOX Go 10.3).

**How:** do the action, then note the result: `confirmed`, or `differs:` and a note. "Agent" rows are run over
adb once the owner has done the rows before them; "Owner" rows need the servers or a hand on the tablet.

## Before you start

| Step | Who | Result |
|---|---|---|
| libreboox 2026.12.25 or later on the server. | Owner | confirmed 2026-12-20 |
| engram 2026.1219.3 or later on the server; it has every engram stage (pairing without a camera, Paper mode, CalDAV). | Owner | confirmed 2026-12-20; the calendar needs 2026.1219.4 (sync-collection, see stage 4) |
| The engram APK of the same release installed on the tablet (`adb install -r`). | Agent | confirmed 2026-12-20, installed by the owner (2026.1219.3) |
| engram paired again on the tablet: it is still paired to a test server that no longer runs. | Agent, owner opens the link | confirmed 2026-12-20, paired by the owner |
| An engram API token for libreboox, one for the calendar (Settings, API tokens; one each, so either can be revoked alone). | Owner | |

## Stage 0: before building (2026-12-19, libreboox 2026.12.24)

| Check | Result |
|---|---|
| An own prompt with scene `conversation` shows as a chip under a new chat. | confirmed, after the chips' refresh icon (the list is cached). |
| Tapping the chip uses the prompt's template. | differs: the chip only types its title into the box; the answer ignored the template. libreboox now also picks a chat prompt by the title that opens the message. |
| On a selection, the reader's Ai tab lists own prompts. | open: shows exactly Tiefenanalyse (`deep_read`) and Zum Beispiel (`example`); test prompts could not be added then. Redo below. |
| A prompt named after a highlight type (`example`) answers that action. | open: as above. Redo below. |
| The BOOX calendar holds a CalDAV account and lists its to-dos under Erinnern. | confirmed (owner's Nextcloud account). |

## Stage 1: pairing without a camera (engram app)

| To confirm | Who | Result |
|---|---|---|
| The app starts and opens the pairing screen without a crash; the tablet has no camera. | Agent | confirmed 2026-12-19 on a debug build (0 camera devices, no crash); redo on the release APK. |
| The pairing screen leads with the browser route (Settings, Pair the app, in this tablet's browser), not an empty viewfinder. | Agent | |
| engram's Settings, Pair the app, opened in the tablet's browser: tapping the link opens the app with one confirm press, and it pairs. | Agent, owner signs in on the tablet | |
| After a restart of the app it is still paired. | Agent | confirmed 2026-12-20 (force-stop, relaunch) |

## Stage 2: Paper mode (engram app)

| To confirm | Who | Result |
|---|---|---|
| Paper mode is on by default on the tablet, and Settings can turn it off and on again. | Agent | confirmed 2026-12-20. Note: toggling it returns from Settings to Search |
| Search, Ask, Library and Settings: white surfaces, black text, muted text readable, no tinted or see-through areas. | Agent (screenshots) | |
| No ripples, no fades, no spinner; "Working…" where a bar was. | Agent | confirmed 2026-12-20. Nit: "Working…" sits flush with the left edge |
| Ask streams in steps of about a paragraph, without heavy ghosting. | Agent | confirmed 2026-12-20: steps seen; ghosting needs the owner's eye |
| Small text and chips are readable; finger scrolling works; nothing waits for a key. | Agent | |

## Stage 3: libreboox answers with engram

| To confirm | Who | Result |
|---|---|---|
| Integrations, AI shows only the folded **engram** entry while engram is not set up; no `{notes}`, no **Answered by**. | Owner (server) | confirmed 2026-12-20 |
| Saving engram's address and a token says "engram answers."; **Test** with a revoked token says it was refused. | Owner (server) | first half confirmed 2026-12-20; the revoked token not tried |
| The first set-up adds **Ask engram** and **Keep to engram** to the prompts. | Owner (server) | confirmed 2026-12-20, then still named Ask my notes (renamed in 2026.12.26) |
| Under a new chat (after the chips' refresh icon) the chips **Ask engram** and **Keep to engram** show. | Agent | confirmed 2026-12-20 (as Ask my notes) |
| **Ask engram**: its chip, then a question, send. engram's answer and its sources arrive. | Agent | confirmed 2026-12-20, after raising the owner's HAProxy `timeout server` for engram from 10 s (an answer takes 9–17 s; it was a 504 before) |
| **Keep to engram**: its chip, then a text. The text is in engram; related notes are listed. | Agent | confirmed 2026-12-20 (typed): "Kept in engram.", the text arrived. Nit: the three related notes were excerpts of one document, shown by text, not title |
| **Keep to engram** alone after an answer keeps that answer. | Agent | |
| Typing the title by hand ("Ask engram: …") is answered the same way. | Agent | confirmed 2026-12-20 with Keep to engram typed by hand |
| The reading assistant with a built-in Reading prompt changed to use `{notes}`: the answer draws on the notes. | Owner edits the prompt, agent asks | |
| **Answer a tablet action**, Zum Beispiel (`example`), Keep the text in engram: select a passage, Zum Beispiel. The passage is in engram, headed with the book and author. Only with the owner's consent, since it replaces Zum Beispiel; removed again afterwards. | Owner consents, agent runs | |
| The same with an action prompt that uses the chat model: Zum Beispiel answers by that prompt's template (closes 0.2). | Agent | |
| engram stopped or unreachable: a `{notes}` prompt answers "Your notes could not be searched."; a keep prompt "engram did not answer." | Owner stops engram, agent asks | |
| **Remove** engram: the token and both prompts are gone, Undo brings them back. | Owner (server) | |
| The AI page at 390 px, a desktop width and an ultrawide width: the engram entry and the two prompt forms fit, nothing overflows. | Agent (browser) | |

## Stage 4: engram's calendar in the BOOX calendar app

| To confirm | Who | Result |
|---|---|---|
| engram's Settings, Devices shows **Calendar (CalDAV)** with the address `<engram address>/dav/`. | Owner (server) | |
| In the BOOX calendar, add a CalDAV account: that address, any name, the calendar token as the password. The calendar **engram** appears. | Agent, owner types the token | confirmed 2026-12-20, but for events only: reminders need the same account added a second time under menu, Erinnerungen importieren |
| An engram reminder with a date shows under Erinnern, due at its time. | Agent | confirmed 2026-12-20; with engram before 2026.1219.4 nothing showed (the app syncs only by sync-collection) |
| An engram reminder without a date shows under Erinnern, with no date. | Agent | not run: the undated test capture was not read as a reminder |
| A recurring reminder shows its next occurrence only; once ticked done, the following one appears after a sync. | Agent | confirmed 2026-12-20 |
| A snoozed reminder shows at the snooze end. | Agent | confirmed 2026-12-20 |
| An engram date (an event) shows in the calendar at its time. | Agent | confirmed 2026-12-20 |
| A reminder changed in engram (new time) follows in the calendar after a sync. | Agent | confirmed 2026-12-20 |
| Ticking a reminder done in the calendar marks it done in engram; it stays in the done list. | Agent | confirmed 2026-12-20 |
| Unticking it reopens it in engram. | Agent | confirmed 2026-12-20 |
| A to-do created in the calendar under engram is refused, and is gone after a sync; nothing is added to engram. | Agent | differs 2026-12-20: refused (403) and nothing added to engram, but the app keeps its copy; delete it by hand. After the test items were removed in engram, one untitled to-do also stayed behind on the tablet |
| A second client (DAVx5 or Thunderbird) sees the same calendar. | Owner, optional | |
