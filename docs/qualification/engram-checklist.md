# engram and the tablet: checklist for every stage of the BOOX plan

Covers the plan `2026-12-boox-engram` end to end: the engram app on the tablet (stages 1 and 2), libreboox
answering with engram (stage 3, guide section 13) and engram's calendar in the BOOX calendar app (stage 4).
These rows need the owner's servers, engram and the tablet (BOOX Go 10.3).

**How:** do the action, then note the result: `confirmed`, or `differs:` and a note. "Agent" rows are run over
adb once the owner has done the rows before them; "Owner" rows need the servers or a hand on the tablet.

## Before you start

| Step | Who | Result |
|---|---|---|
| libreboox updated to the release with engram (2026.12.25 or later) on the server. | Owner | |
| engram updated to the release with CalDAV (the first after engram#171) on the server. | Owner | |
| The engram APK from the same engram release installed on the tablet (`adb install -r`). | Agent | |
| engram paired again on the tablet: it is still paired to a test server that no longer runs. | Agent, owner opens the link | |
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
| After a restart of the app it is still paired. | Agent | |

## Stage 2: Paper mode (engram app)

| To confirm | Who | Result |
|---|---|---|
| Paper mode is on by default on the tablet, and Settings can turn it off and on again. | Agent | |
| Search, Ask, Library and Settings: white surfaces, black text, muted text readable, no tinted or see-through areas. | Agent (screenshots) | |
| No ripples, no fades, no spinner; "Working…" where a bar was. | Agent | |
| Ask streams in steps of about a paragraph, without heavy ghosting. | Agent | |
| Small text and chips are readable; finger scrolling works; nothing waits for a key. | Agent | |

## Stage 3: libreboox answers with engram

| To confirm | Who | Result |
|---|---|---|
| Integrations, AI shows only the folded **engram** entry while engram is not set up; no `{notes}`, no **Answered by**. | Owner (server) | |
| Saving engram's address and a token says "engram answers."; **Test** with a revoked token says it was refused. | Owner (server) | |
| The first set-up adds **Ask my notes** and **Keep to engram** to the prompts. | Owner (server) | |
| Under a new chat (after the chips' refresh icon) the chips **Ask my notes** and **Keep to engram** show. | Agent | |
| **Ask my notes**: its chip, then a question, send. engram's answer and its sources arrive. | Agent | |
| **Keep to engram**: its chip, then a text. The text is in engram; related notes are listed. | Agent | |
| **Keep to engram** alone after an answer keeps that answer. | Agent | |
| Typing the title by hand ("Ask my notes: …") is answered the same way. | Agent | |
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
| In the BOOX calendar, add a CalDAV account: that address, any name, the calendar token as the password. The calendar **engram** appears. | Agent, owner types the token | |
| An engram reminder with a date shows under Erinnern, due at its time. | Agent | |
| An engram reminder without a date shows under Erinnern, with no date. | Agent | |
| A recurring reminder shows its next occurrence only; once ticked done, the following one appears after a sync. | Agent | |
| A snoozed reminder shows at the snooze end. | Agent | |
| An engram date (an event) shows in the calendar at its time. | Agent | |
| A reminder changed in engram (new time) follows in the calendar after a sync. | Agent | |
| Ticking a reminder done in the calendar marks it done in engram; it stays in the done list. | Agent | |
| Unticking it reopens it in engram. | Agent | |
| A to-do created in the calendar under engram is refused, and is gone after a sync; nothing is added to engram. | Agent | |
| A second client (DAVx5 or Thunderbird) sees the same calendar. | Owner, optional | |
