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

use super::{Draft, PLACEHOLDERS};
use crate::ai::prompt::{self, EDITABLE, Source, Vars};
use crate::ai::seen::{self, Kind};
use crate::app::AppState;
use crate::boox::ai::{bookparse, minutes, translate};
use crate::error::Error;
use crate::settings::AiSettings;
use crate::web::integrations::{badge, utc};

/// The sample values a preview is rendered with.
pub(super) const SAMPLE: Vars<'static> = Vars {
    author: "Jane Austen",
    book: "Pride and Prejudice",
    text: "It is a truth universally acknowledged…",
    lang: "de",
    words: 300,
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

struct BuiltinRow {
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
}

struct FixedRow {
    label: &'static str,
    used_for: &'static str,
    text: String,
}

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
}

struct SeenRow {
    what: &'static str,
    value: String,
    at: String,
    answer: String,
}

#[derive(Template)]
#[template(path = "ai_prompts.html")]
pub(super) struct PromptsView {
    builtins: Vec<BuiltinRow>,
    fixed: Vec<FixedRow>,
    own: Vec<OwnRow>,
    seen: Vec<SeenRow>,
    /// Scenes offered in the scene field's list.
    scenes: Vec<String>,
    add_name: String,
    add_title: String,
    add_scene: String,
    add_template: String,
    add_preview: String,
    placeholders: &'static str,
    sample: String,
    errors: Vec<(String, String)>,
}

impl PromptsView {
    fn err(&self, name: &str) -> Option<Html> {
        self.errors.iter().find(|(n, _)| n == name).map(|(_, m)| Html::from(oc_kit::ui::Notice::danger(m.clone())))
    }

    fn has_err(&self, name: &str) -> bool {
        self.errors.iter().any(|(n, _)| n == name)
    }

    fn own_err(&self, name: &str) -> Option<Html> {
        self.err(&format!("prompt-{name}"))
    }

    fn has_own_err(&self, name: &str) -> bool {
        self.has_err(&format!("prompt-{name}"))
    }

    fn builtin_err(&self, id: &str) -> Option<Html> {
        self.err(&format!("builtin-{id}"))
    }

    fn has_builtin_err(&self, id: &str) -> bool {
        self.has_err(&format!("builtin-{id}"))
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
        "Listed on the tablet where it asks for scene {scene}. Used when a chat names it (prompt name {name}) or a reading question's scene or highlight type is {name}."
    )
}

pub(super) async fn view(st: &AppState, ai: &AiSettings, d: &Draft) -> Result<PromptsView, Error> {
    let builtins = EDITABLE
        .iter()
        .map(|b| {
            let text = ai.builtin.get(b.id).cloned().unwrap_or_else(|| b.text.to_owned());
            let draft =
                d.builtin.as_ref().filter(|(id, _)| id == b.id).map_or_else(|| text.clone(), |(_, t)| t.clone());
            BuiltinRow {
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
            }
        })
        .collect();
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
    let own = ai
        .prompts
        .iter()
        .map(|p| {
            let draft = d.edit.as_ref().filter(|(n, _)| n == &p.name).map(|(_, f)| f);
            OwnRow {
                name: p.name.clone(),
                title: p.title.clone(),
                scene: p.scene.clone(),
                template: p.template.clone(),
                preview: preview(&p.template),
                picked_by: picked_by(&p.name, &p.scene),
                draft_title: draft.map_or_else(|| p.title.clone(), |f| f.title.clone()),
                draft_scene: draft.map_or_else(|| p.scene.clone(), |f| f.scene.clone()),
                draft_template: draft.map_or_else(|| p.template.clone(), |f| f.template.clone()),
            }
        })
        .collect();
    let mut seen_rows = Vec::new();
    let mut scenes = vec!["conversation".to_owned()];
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
                Kind::ReadingScene => ("Reading, scene", answer_text(ai, &value, "reading")),
                Kind::Highlight => ("Reading, highlight type", answer_text(ai, &value, "reading")),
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
        add_name: add.map(|f| f.name.clone()).unwrap_or_default(),
        add_title: add.map(|f| f.title.clone()).unwrap_or_default(),
        add_scene: add.map_or_else(|| "conversation".to_owned(), |f| f.scene.clone()),
        add_preview: preview(&add_template),
        add_template,
        placeholders: PLACEHOLDERS,
        sample: format!(
            "Previews use: {{author}} {}, {{book}} {}, {{text}} {}, {{lang}} {}, {{words}} {}.",
            SAMPLE.author, SAMPLE.book, SAMPLE.text, SAMPLE.lang, SAMPLE.words
        ),
        errors: d.errors.clone(),
    })
}
