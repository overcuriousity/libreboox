//! The Prompts section of Integrations → AI: what each tablet request is answered with, and the
//! owner's changes to it.
//!
//! - Built-in prompts (`prompt::EDITABLE`): each shows where the tablet uses it, its current text
//!   (libreboox's or the owner's, marked "Changed") and a preview; **Change** saves the owner's
//!   text, **Reset to built-in** drops it (with Undo).
//! - Fixed prompts (translation, book summary, meeting minutes): shown as sent, not editable.
//! - Own prompts: each shows its scene, what picks it, its template and a preview; **Edit** changes
//!   title, scene and template (the name stays), **Remove** has Undo. **Add a prompt** refuses a
//!   name that exists.
//! - Seen from the tablet (`ai::seen`): the names the tablet sent, each with the prompt it gets.
//!
//! A preview is the system text the template gives with fixed sample values ([`SAMPLE`]) and the
//! language sentence libreboox adds; the textareas ask for one as you type
//! (`POST /integrations/ai/prompts/preview`).

use askama::Template;
use oc_kit::ui::{Html, Icon};

use super::{Draft, PLACEHOLDERS, PLACEHOLDERS_ENGRAM};
use crate::ai::prompt::{self, EDITABLE, Source, Vars};
use crate::ai::seen::{self, Kind};
use crate::app::AppState;
use crate::boox::ai::{bookparse, minutes, translate};
use crate::error::Error;
use crate::settings::{AiSettings, Prompt, PromptKind};
use crate::web::integrations::{badge, utc};

/// The sample values a preview is rendered with.
pub(super) const SAMPLE: Vars<'static> = Vars {
    author: "Jane Austen",
    book: "Pride and Prejudice",
    text: "It is a truth universally acknowledged…",
    lang: "de",
    words: 300,
    notes: "[1] On first impressions\nFirst impressions mislead; Austen's title said so first.",
};
/// The sample language, as the tablet sends it.
const SAMPLE_LANG: &str = "de";

/// The system text a template gives with [`SAMPLE`]: the template, then the language sentence.
pub(super) fn preview(template: &str) -> String {
    let mut s = prompt::render(template, &SAMPLE);
    let hint = prompt::lang_hint(SAMPLE_LANG);
    if !s.trim().is_empty() {
        s.push_str("\n\n");
    }
    s.push_str(&hint);
    s
}

#[derive(Template)]
#[template(path = "ai_preview.html")]
pub(super) struct PreviewView {
    pub text: String,
}

#[derive(Template)]
#[template(path = "ai_prompt_builtin.html")]
struct BuiltinRow {
    /// Rendered as an out-of-band swap (an Undo of Reset).
    oob: bool,
    id: &'static str,
    label: &'static str,
    used_for: &'static str,
    changed: bool,
    /// "Changed" or "Built-in", as a badge.
    state: Html,
    /// The text in use (the owner's or libreboox's).
    text: String,
    /// libreboox's own text.
    original: &'static str,
    preview: String,
    /// The Change form's text (a refused draft, else the text in use).
    draft: String,
    /// Why the Change was refused.
    error: Option<Html>,
}

struct FixedRow {
    label: &'static str,
    used_for: &'static str,
    text: String,
}

#[derive(Template)]
#[template(path = "ai_prompt_own.html")]
struct OwnRow {
    name: String,
    title: String,
    scene: String,
    template: String,
    preview: String,
    /// What makes the tablet use it.
    picked_by: String,
    /// The Edit form's values (a refused draft, else the stored ones).
    draft_title: String,
    draft_scene: String,
    draft_template: String,
    /// Why the Edit was refused.
    error: Option<Html>,
    /// What answers it, for a prompt engram answers or keeps; `None` for the chat model.
    kind: Option<&'static str>,
}

struct SeenRow {
    what: &'static str,
    value: String,
    at: String,
    answer: String,
}

/// The section; its blocks are the parts other answers swap: `own_list` (`#ai-own-list`), `add`
/// (`#ai-prompt-add`), `scenes` (`#ai-scenes`) and `seen_table` (`#ai-seen-table`).
#[derive(Template)]
#[template(path = "ai_prompts.html", blocks = ["own_list", "add", "scenes", "seen_table"])]
pub(super) struct PromptsView {
    builtins: Vec<Html>,
    fixed: Vec<FixedRow>,
    own: Vec<Html>,
    seen: Vec<SeenRow>,
    /// Scenes offered in the scene field's list.
    scenes: Vec<String>,
    add_title: String,
    /// The action of a refused Answer a tablet action form; empty for the chat suggestion form.
    add_action: String,
    /// The Answer a tablet action form's choices: (value, label).
    actions: Vec<(String, String)>,
    add_template: String,
    add_preview: String,
    placeholders: &'static str,
    sample: String,
    errors: Vec<(String, String)>,
    /// engram is set up: the kind choice is offered.
    engram_on: bool,
    /// The kind of a refused add form.
    add_kind: PromptKind,
}

impl PromptsView {
    fn err(&self, name: &str) -> Option<Html> {
        error(&self.errors, name)
    }

    fn has_err(&self, name: &str) -> bool {
        self.errors.iter().any(|(n, _)| n == name)
    }

    /// The parts that depend on the own prompts, as out-of-band swaps: the list, the scene list
    /// and the table of names seen.
    pub(super) fn own_parts(&self) -> Html {
        Html::join([oob("ai-own-list", Html::render(&self.as_own_list())), self.dependent_parts()])
    }

    /// The parts every prompt change can alter, as out-of-band swaps: the scene list and the table
    /// of names seen (what each gets).
    pub(super) fn dependent_parts(&self) -> Html {
        Html::join([
            oob("ai-scenes", Html::render(&self.as_scenes())),
            oob("ai-seen-table", Html::render(&self.as_seen_table())),
        ])
    }

    /// The Add a prompt form.
    pub(super) fn add_form(&self) -> Html {
        Html::render(&self.as_add())
    }
}

/// `inner` as an out-of-band swap of the children of `#id`.
pub(super) fn oob(id: &str, inner: Html) -> Html {
    Html::join([Html::raw(format!("<div hx-swap-oob=\"innerHTML:#{id}\">")), inner, Html::raw("</div>")])
}

fn error(errors: &[(String, String)], name: &str) -> Option<Html> {
    errors.iter().find(|(n, _)| n == name).map(|(_, m)| Html::from(oc_kit::ui::Notice::danger(m.clone())))
}

/// A built-in prompt's row (`#ai-b-<id>`), with `d`'s draft and refusal for it.
pub(super) fn builtin_row(ai: &AiSettings, b: &'static prompt::Builtin, d: &Draft, oob: bool) -> Html {
    let text = ai.builtin.get(b.id).cloned().unwrap_or_else(|| b.text.to_owned());
    let draft = d.builtin.as_ref().filter(|(id, _)| id == b.id).map_or_else(|| text.clone(), |(_, t)| t.clone());
    Html::render(&BuiltinRow {
        oob,
        id: b.id,
        label: b.label,
        used_for: b.used_for,
        changed: ai.builtin.contains_key(b.id),
        state: if ai.builtin.contains_key(b.id) {
            badge("warning", Icon::Warning, "Changed")
        } else {
            badge("none", Icon::Info, "Built-in")
        },
        preview: preview(&text),
        text,
        original: b.text,
        draft,
        error: error(&d.errors, &format!("builtin-{}", b.id)),
    })
}

/// An own prompt's row, with `d`'s draft and refusal for it.
pub(super) fn own_row(p: &Prompt, d: &Draft) -> Html {
    let draft = d.edit.as_ref().filter(|(n, _)| n == &p.name).map(|(_, f)| f);
    Html::render(&OwnRow {
        name: p.name.clone(),
        title: p.title.clone(),
        scene: p.scene.clone(),
        template: p.template.clone(),
        preview: preview(&p.template),
        picked_by: picked_by(&p.name, &p.scene),
        draft_title: draft.map_or_else(|| p.title.clone(), |f| f.title.clone()),
        draft_scene: draft.map_or_else(|| p.scene.clone(), |f| f.scene.clone()),
        draft_template: draft.map_or_else(|| p.template.clone(), |f| f.template.clone()),
        error: error(&d.errors, &format!("prompt-{}", p.name)),
        kind: kind_label(p.kind),
    })
}

/// What answers a prompt of `kind`, for its row; `None` for the chat model.
fn kind_label(kind: PromptKind) -> Option<&'static str> {
    match kind {
        PromptKind::Model => None,
        PromptKind::EngramAsk => Some("Answered by engram from your notes; the template is not used."),
        PromptKind::EngramKeep => Some(
            "Keeps the text after its title (or the last answer, or a highlight) in engram; the template is not used.",
        ),
    }
}

/// What a request naming `name` (or of chat type `cluster`) is answered with, in words.
fn answer_text(ai: &AiSettings, name: &str, cluster: &str) -> String {
    match prompt::resolve(ai, name, cluster) {
        Source::Own(p) => format!("Your prompt {}", p.name),
        Source::Changed(b, _) => format!("Built-in {} (changed)", b.label),
        Source::Builtin(b) => format!("Built-in {}", b.label),
    }
}

fn picked_by(name: &str, scene: &str) -> String {
    format!(
        "Listed on the tablet where it asks for scene {scene}. Used when a chat names it (prompt name {name}) or starts with its title, or a reading question's scene or highlight type is {name}."
    )
}

/// The tablet actions an own prompt can answer by its name: the reader's known ones, then the
/// reading scenes and highlight types seen from the tablet.
fn actions(seen: &[String]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = [
        ("example", "For example (Zum Beispiel), on a selection in the reader"),
        ("deep_read", "Deep analysis (Tiefenanalyse), on a selection in the reader"),
        ("summary", "The reading assistant beside a book"),
    ]
    .iter()
    .map(|(v, l)| ((*v).to_owned(), format!("{l} · {v}")))
    .collect();
    for v in seen {
        if !out.iter().any(|(o, _)| o == v) {
            out.push((v.clone(), v.clone()));
        }
    }
    out
}

pub(super) async fn view(st: &AppState, ai: &AiSettings, d: &Draft) -> Result<PromptsView, Error> {
    let builtins = EDITABLE.iter().map(|b| builtin_row(ai, b, d, false)).collect();
    let fixed = vec![
        FixedRow {
            label: "Translation",
            used_for: "Translation with the ONYX (Volcengine) provider. Example: automatic source, German target.",
            text: translate::system("", SAMPLE_LANG),
        },
        FixedRow {
            label: "Book summary, one part",
            used_for: "Summarising a long book: each part of about 48 000 characters first.",
            text: bookparse::PART_PROMPT.to_owned(),
        },
        FixedRow {
            label: "Book summary",
            used_for: "The book's summary, key points, chapters and follow-up questions. libreboox adds the language sentence.",
            text: bookparse::BOOK_PROMPT.to_owned(),
        },
        FixedRow {
            label: "Meeting minutes",
            used_for: "AI minutes in the notes app. Example: Summary and To-dos chosen, German.",
            text: minutes::system(&["summary".into(), "todos".into()], SAMPLE_LANG),
        },
    ];
    let own = ai.prompts.iter().map(|p| own_row(p, d)).collect();
    let mut seen_rows = Vec::new();
    let mut scenes = vec!["conversation".to_owned()];
    let mut seen_actions = Vec::new();
    for kind in Kind::ALL {
        let values = seen::list(&st.store, kind).await.map_err(oc_kit::OcError::from)?;
        for (value, at) in values {
            let (what, answer) = match kind {
                Kind::ListScene => {
                    if !scenes.contains(&value) {
                        scenes.push(value.clone());
                    }
                    let n = ai.prompts.iter().filter(|p| p.scene == value).count();
                    let answer = match n {
                        0 => "Lists one row, Ask (no prompt has this scene)".to_owned(),
                        1 => "Lists 1 prompt".to_owned(),
                        n => format!("Lists {n} prompts"),
                    };
                    ("Prompt list, scene", answer)
                }
                Kind::PromptType => {
                    let answer = match ai.prompts.iter().find(|p| p.name == value) {
                        Some(p) => format!("Your prompt {}", p.name),
                        None => "No prompt of this name: the built-in prompt of the chat's type".to_owned(),
                    };
                    ("Chat, prompt name", answer)
                }
                Kind::ChatType => ("Chat, type", answer_text(ai, "", &value)),
                Kind::ReadingScene => {
                    seen_actions.push(value.clone());
                    ("Reading, scene", answer_text(ai, &value, "reading"))
                }
                Kind::Highlight => {
                    seen_actions.push(value.clone());
                    ("Reading, highlight type", answer_text(ai, &value, "reading"))
                }
            };
            seen_rows.push(SeenRow { what, value, at: utc(at), answer });
        }
    }
    for p in &ai.prompts {
        if !scenes.contains(&p.scene) {
            scenes.push(p.scene.clone());
        }
    }
    let add = d.prompt.as_ref();
    let add_template = add.map(|f| f.template.clone()).unwrap_or_default();
    Ok(PromptsView {
        builtins,
        fixed,
        own,
        seen: seen_rows,
        scenes,
        add_title: add.map(|f| f.title.clone()).unwrap_or_default(),
        add_action: add.map(|f| f.action.clone()).unwrap_or_default(),
        actions: actions(&seen_actions),
        add_preview: preview(&add_template),
        add_template,
        placeholders: if ai.engram.is_some() { PLACEHOLDERS_ENGRAM } else { PLACEHOLDERS },
        engram_on: ai.engram.is_some(),
        add_kind: add.map(|f| f.kind).unwrap_or_default(),
        sample: format!(
            "Previews use: {{author}} {}, {{book}} {}, {{text}} {}, {{lang}} {}, {{words}} {}.",
            SAMPLE.author, SAMPLE.book, SAMPLE.text, SAMPLE.lang, SAMPLE.words
        ),
        errors: d.errors.clone(),
    })
}
