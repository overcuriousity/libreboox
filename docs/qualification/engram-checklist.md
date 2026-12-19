# engram from the tablet: checklist

engram in the AI chat and reading assistant is in guide section 13 (engram). These rows need the owner's
server, engram and the tablet.

**How:** do the action, then note the result: `confirmed`, or `differs:` and a note.

## Before building (2026-12-19, BOOX Go 10.3, libreboox 2026.12.24)

| Check | Result |
|---|---|
| An own prompt with scene `conversation` shows as a chip under a new chat. | confirmed, after the chips' refresh icon (the list is cached). |
| Tapping the chip uses the prompt's template. | differs: the chip only types its title into the box; the answer ignored the template. libreboox now also picks a chat prompt by the title that opens the message. |
| On a selection, the reader's Ai tab lists own prompts. | open: shows exactly Tiefenanalyse (`deep_read`) and Zum Beispiel (`example`); the test prompts could not be added (the Add a prompt form, fixed in `fix/ai-prompt-form`). |
| A prompt named after a highlight type (`example`) answers that action. | open: as above. |

## After building

| To confirm | Who | Result |
|---|---|---|
| Integrations, AI shows only the folded **engram** entry while engram is not set up; no `{notes}`, no **Answered by**. | Server (owner) | |
| Saving engram's address and a token says "engram answers."; **Test** with a revoked token says it was refused. | Server (owner) | |
| A chat prompt **Answered by** engram: tap its chip, add a question, send. engram's answer and its sources arrive. | Tablet (agent over adb) | |
| A chat prompt **Keep the text in engram**: its chip, then a text. The text is in engram; related notes are listed. | Tablet (agent over adb) | |
| The same chip alone after an answer keeps that answer. | Tablet (agent over adb) | |
| The reading assistant with a built-in Reading prompt changed to use `{notes}`: the answer draws on the notes. | Tablet (agent over adb) | |
| **Answer a tablet action**, Zum Beispiel (`example`), Keep the text in engram: select a passage, Zum Beispiel. The passage is in engram, headed with the book and author. Only with the owner's consent, since it replaces Zum Beispiel. | Tablet (agent over adb) | |
| engram stopped: a `{notes}` prompt answers "Your notes could not be searched."; a keep prompt "engram did not answer." | Tablet (agent over adb) | |
