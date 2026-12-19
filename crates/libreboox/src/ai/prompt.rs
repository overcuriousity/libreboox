//! Prompt templates: the owner's (Integrations → AI → Prompts) and the built-in ones per cluster
//! type, with the placeholders `{author}`, `{book}`, `{text}`, `{lang}`, `{words}` and `{notes}`
//! (excerpts from the owner's engram; empty while engram is not set up).

use crate::settings::{AiSettings, Prompt};

/// The placeholder filled with excerpts from engram.
pub const NOTES: &str = "{notes}";

/// The values a template's placeholders take.
#[derive(Debug, Clone, Copy, Default)]
pub struct Vars<'a> {
    pub author: &'a str,
    pub book: &'a str,
    pub text: &'a str,
    pub lang: &'a str,
    pub words: u32,
    pub notes: &'a str,
}

/// `template` with each placeholder replaced by its value, in one pass: text inserted for one
/// placeholder is never searched again (a page that contains `{author}` stays as it is). Other
/// braces are kept as written.
pub fn render(template: &str, vars: &Vars) -> String {
    let words = vars.words.to_string();
    let mut out = String::with_capacity(template.len() + vars.text.len());
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let value = [
            ("{author}", vars.author),
            ("{book}", vars.book),
            ("{text}", vars.text),
            ("{lang}", vars.lang),
            ("{words}", words.as_str()),
            (NOTES, vars.notes),
        ]
        .into_iter()
        .find(|(name, _)| rest.starts_with(name));
        match value {
            Some((name, v)) => {
                out.push_str(v);
                rest = &rest[name.len()..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

const READING: &str = "You are a reading assistant. The reader is reading \"{book}\" by {author}. Answer questions about the book and the passages the reader shares, clearly and accurately. When the text does not hold the answer, say so.";
const WRITING: &str =
    "You are a writing assistant. Follow the user's instructions and write clear, well-structured text.";
const ASKING: &str = "You are a helpful assistant. Answer the user's question clearly and accurately.";
const DOC_PROCESSING: &str = "You are a document assistant. Work on the document text the user shares: summarise, explain or rewrite it as asked.";

/// A built-in prompt the owner may replace (`AiSettings::builtin`, by `id`).
#[derive(Debug)]
pub struct Builtin {
    /// The tablet's `ClusterType` it answers.
    pub id: &'static str,
    pub label: &'static str,
    /// Where the tablet uses it, for the AI page.
    pub used_for: &'static str,
    pub text: &'static str,
}

/// The built-in prompts, in the order the AI page lists them.
pub const EDITABLE: [Builtin; 4] = [
    Builtin {
        id: "reading",
        label: "Reading",
        used_for: "The reading assistant, and chat questions asked from a book.",
        text: READING,
    },
    Builtin { id: "writing", label: "Writing", used_for: "Chat in the notes app (writing).", text: WRITING },
    Builtin {
        id: "asking",
        label: "Asking",
        used_for: "Chat from the AI assistant app, the dictionary, and any other chat type.",
        text: ASKING,
    },
    Builtin { id: "docProcessing", label: "Document", used_for: "Chat about a document's text.", text: DOC_PROCESSING },
];

/// The built-in entry for a cluster type (`ClusterType`, R§1); anything unknown is `asking`.
fn entry(cluster: &str) -> &'static Builtin {
    EDITABLE.iter().find(|b| b.id == cluster).unwrap_or(&EDITABLE[2])
}

/// libreboox's own template for a cluster type: `reading` (uses `{book}` and `{author}`),
/// `writing`, `asking`, `docProcessing`; anything else is `asking`.
pub fn builtin(cluster: &str) -> &'static str {
    entry(cluster).text
}

/// Which prompt answers a request, and its template.
#[derive(Debug, Clone, Copy)]
pub enum Source<'a> {
    /// The owner's prompt of that name.
    Own(&'a Prompt),
    /// A built-in prompt with the owner's text.
    Changed(&'static Builtin, &'a str),
    /// A built-in prompt as libreboox ships it.
    Builtin(&'static Builtin),
}

impl<'a> Source<'a> {
    pub fn template(&self) -> &'a str {
        match self {
            Source::Own(p) => p.template.as_str(),
            Source::Changed(_, t) => t,
            Source::Builtin(b) => b.text,
        }
    }
}

/// The built-in prompt for a cluster type, with the owner's text when there is one.
pub fn base<'a>(ai: &'a AiSettings, cluster: &str) -> Source<'a> {
    let b = entry(cluster);
    match ai.builtin.get(b.id) {
        Some(t) => Source::Changed(b, t.as_str()),
        None => Source::Builtin(b),
    }
}

/// The prompt that answers: the owner's prompt named `name` (a tablet's `PromptType`, `Scene` or
/// `HighlightType`), else the built-in prompt for `cluster`.
pub fn resolve<'a>(ai: &'a AiSettings, name: &str, cluster: &str) -> Source<'a> {
    match ai.prompts.iter().find(|p| !name.is_empty() && p.name == name) {
        Some(p) => Source::Own(p),
        None => base(ai, cluster),
    }
}

/// The owner's chat prompt whose title opens `text` (what a chip types on the tablet: the chip
/// sends only its title), and the text after the title. Case is ignored; the title must end at a
/// word's end; `:`, `,`, `-` and spaces after it are dropped. The longest title wins.
pub fn by_title<'a>(ai: &'a AiSettings, text: &str) -> Option<(&'a Prompt, String)> {
    let t = text.trim_start();
    let lower = t.to_lowercase();
    ai.prompts
        .iter()
        .filter(|p| p.scene == "conversation" && !p.title.trim().is_empty())
        .filter_map(|p| {
            let title = p.title.trim().to_lowercase();
            let rest = lower.strip_prefix(title.as_str())?;
            if rest.chars().next().is_some_and(char::is_alphanumeric) {
                return None;
            }
            // Cut `t` after as many characters as the title has (lower-casing keeps the count for
            // all but a few letters, which then match no title).
            let cut = t.char_indices().nth(title.chars().count()).map_or(t.len(), |(i, _)| i);
            let rest = t[cut..].trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | ',' | '-' | '–'));
            Some((p, title.chars().count(), rest.trim_end().to_owned()))
        })
        .max_by_key(|(_, n, _)| *n)
        .map(|(p, _, rest)| (p, rest))
}

/// "Answer in {lang}."; an empty language gives the empty string. The tablet's `WordCount` is not
/// turned into a length sentence: its meaning is unconfirmed and the tablet echoes the
/// `prompt/list` guess (100000) back, which models repeated as "about 100000 words". Owner
/// templates can still use `{words}`.
pub fn lang_hint(lang: &str) -> String {
    let lang = lang.trim();
    if lang.is_empty() { String::new() } else { format!("Answer in {lang}.") }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::settings::PromptKind;

    fn p(name: &str, title: &str, scene: &str) -> Prompt {
        let (name, title, scene) = (name.into(), title.into(), scene.into());
        Prompt { name, title, scene, template: "t".into(), kind: PromptKind::Model }
    }

    #[test]
    fn a_title_opens_the_message_at_a_word_end() {
        let ai = AiSettings {
            prompts: vec![
                p("k", "Keep", "conversation"),
                p("ke", "Keep to engram", "conversation"),
                p("x", "Ask", "example"),
            ],
            ..AiSettings::default()
        };
        let pick = |t: &str| by_title(&ai, t).map(|(p, rest)| (p.name.clone(), rest));
        assert_eq!(pick("keep to engram: the text"), Some(("ke".into(), "the text".into())), "longest, case ignored");
        assert_eq!(pick("  Keep - this "), Some(("k".into(), "this".into())));
        assert_eq!(pick("Keep"), Some(("k".into(), String::new())));
        assert_eq!(pick("Keeper of the keys"), None, "the title must end at a word's end");
        assert_eq!(pick("Ask why"), None, "only chat prompts");
        assert_eq!(pick("I keep it"), None, "only at the start");
    }
}
