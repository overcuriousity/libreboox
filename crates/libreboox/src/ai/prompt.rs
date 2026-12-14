//! Prompt templates: the owner's (Integrations → AI → Prompts) and the built-in ones per cluster
//! type, with the placeholders `{author}`, `{book}`, `{text}`, `{lang}` and `{words}`.

/// The values a template's placeholders take.
#[derive(Debug, Clone, Copy, Default)]
pub struct Vars<'a> {
    pub author: &'a str,
    pub book: &'a str,
    pub text: &'a str,
    pub lang: &'a str,
    pub words: u32,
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

/// The built-in system template for a cluster type (`ClusterType`, R§1): `reading` (uses `{book}`
/// and `{author}`), `writing`, `asking`, `docProcessing`; anything else is `asking`.
pub fn builtin(cluster: &str) -> &'static str {
    match cluster {
        "reading" => READING,
        "writing" => WRITING,
        "docProcessing" => DOC_PROCESSING,
        _ => ASKING,
    }
}

/// "Answer in {lang}."; an empty language gives the empty string. The tablet's `WordCount` is not
/// turned into a length sentence: its meaning is unconfirmed and the tablet echoes the
/// `prompt/list` guess (100000) back, which models repeated as "about 100000 words". Owner
/// templates can still use `{words}`.
pub fn lang_hint(lang: &str) -> String {
    let lang = lang.trim();
    if lang.is_empty() { String::new() } else { format!("Answer in {lang}.") }
}
