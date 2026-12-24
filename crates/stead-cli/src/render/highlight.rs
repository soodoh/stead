//! Code in the terminal's own 16 colours, by the syntaxes that `syntect` comes with.
//!
//! What a word is decides its colour, not a theme: Stead follows the terminal's theme, whose
//! colours these are.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::LazyLock;

use ratatui::style::{Color, Style};
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

use super::rows::Piece;

/// A longer line, such as minified code, is shown without colours, since finding them takes too
/// long.
const LONGEST_LINE: usize = 1000;

/// How many bytes of code the cache holds before it starts again.
const CACHED_BYTES: usize = 4 << 20;

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_newlines);

/// The colours by scope, the first that fits. The innermost scope with one counts.
static COLORS: LazyLock<Vec<(Scope, Option<Color>)>> = LazyLock::new(|| {
    [
        ("comment", Some(Color::DarkGray)),
        // Code inside a string.
        ("meta.interpolation", None),
        ("constant.character.escape", Some(Color::Cyan)),
        ("constant.other.placeholder", Some(Color::Cyan)),
        ("string", Some(Color::Green)),
        ("constant", Some(Color::Cyan)),
        ("keyword.operator", None),
        ("keyword", Some(Color::Magenta)),
        ("storage", Some(Color::Magenta)),
        ("entity.name.function", Some(Color::Blue)),
        ("support.function", Some(Color::Blue)),
        ("support.macro", Some(Color::Blue)),
        ("variable.function", Some(Color::Blue)),
        ("entity.name.tag", Some(Color::Red)),
        ("entity.other.attribute-name", Some(Color::Yellow)),
        ("entity.name", Some(Color::Yellow)),
        ("support.type", Some(Color::Yellow)),
        ("support.class", Some(Color::Yellow)),
        ("markup.inserted", Some(Color::Green)),
        ("markup.deleted", Some(Color::Red)),
        ("markup.heading", Some(Color::Blue)),
        ("meta.diff", Some(Color::Cyan)),
    ]
    .into_iter()
    .map(|(scope, color)| (Scope::new(scope).expect("a scope's name"), color))
    .collect()
});

/// Highlighted lines, and where the parser is after them.
#[derive(Clone)]
struct Highlighted {
    lines: Vec<Vec<Piece>>,
    state: ParseState,
    scopes: ScopeStack,
}

/// The code highlighted so far, by its syntax's name and then its text. A conversation is drawn
/// many times a second, and its code hardly ever changes but for its end.
#[derive(Default)]
struct Cache {
    code: HashMap<String, HashMap<String, Highlighted>>,
    bytes: usize,
}

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::default();
}

/// Whether code gets its colours. Without them it takes up the same rows, so they aren't needed to
/// see how high something is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Code {
    Colored,
    Plain,
}

/// The lines of `code`, coloured if `language`, such as `rust` or `ts`, is a known one.
pub(super) fn highlight(language: &str, code: &str, colors: Code) -> Vec<Vec<Piece>> {
    let syntax = (colors == Code::Colored).then(|| syntax(language));
    let Some(syntax) = syntax.flatten() else {
        return code.lines().map(uncolored).collect();
    };
    // Only whole lines are kept, since the last one may still be streaming in.
    let whole = code.rfind('\n').map_or(0, |at| at + 1);
    let (whole, last) = code.split_at(whole);
    CACHE.with_borrow_mut(|cache| {
        let highlighted = cache.get(syntax, whole);
        if last.is_empty() {
            return highlighted.lines.clone();
        }
        let mut highlighted = highlighted.clone();
        highlighted.push(last);
        highlighted.lines
    })
}

fn syntax(language: &str) -> Option<&'static SyntaxReference> {
    let language = language.to_lowercase();
    // Names that `syntect` doesn't know, and languages it has no syntax for but one that is close.
    let token = match language.as_str() {
        "ts" | "tsx" | "typescript" | "jsx" | "mjs" | "cjs" | "mts" | "cts" => "js",
        "shell" | "console" | "shell-session" | "fish" | "ksh" => "sh",
        "json5" | "jsonc" | "jsonl" => "json",
        "golang" => "go",
        "csharp" => "cs",
        "toml" | "ini" => "properties",
        "svg" | "vue" | "svelte" => "html",
        "patch" => "diff",
        token => token,
    };
    let syntax = SYNTAXES.find_syntax_by_token(token)?;
    (syntax.name != SYNTAXES.find_syntax_plain_text().name).then_some(syntax)
}

fn uncolored(line: &str) -> Vec<Piece> {
    vec![Piece::new(line, Style::new())]
}

impl Cache {
    /// `code`, whole lines in `syntax`. It goes on from the longest start of it there is.
    fn get(&mut self, syntax: &SyntaxReference, code: &str) -> &Highlighted {
        if self.bytes > CACHED_BYTES {
            *self = Self::default();
        }
        let known = self.code.entry(syntax.name.clone()).or_default();
        if !known.contains_key(code) {
            let start = known.keys().filter(|start| code.starts_with(*start));
            let start = start.max_by_key(|start| start.len()).cloned();
            let start = start.and_then(|start| known.remove_entry(&start));
            let (done, mut highlighted) = start.unwrap_or_else(|| {
                let nothing = Highlighted {
                    lines: Vec::new(),
                    state: ParseState::new(syntax),
                    scopes: ScopeStack::new(),
                };
                (String::new(), nothing)
            });
            for line in code[done.len()..].split_inclusive('\n') {
                highlighted.push(line);
            }
            self.bytes += code.len() - done.len();
            known.insert(code.to_owned(), highlighted);
        }
        &known[code]
    }
}

impl Highlighted {
    /// Goes on with the next line.
    fn push(&mut self, line: &str) {
        let shown = line.trim_end_matches(['\n', '\r']);
        let changes = if line.len() > LONGEST_LINE {
            None
        } else {
            self.state.parse_line(line, &SYNTAXES).ok()
        };
        let Some(changes) = changes else {
            self.lines.push(uncolored(shown));
            return;
        };
        let mut pieces = Vec::new();
        let mut from = 0;
        let mut push = |to: usize, scopes: &ScopeStack| {
            let to = to.min(shown.len());
            if from < to {
                pieces.push(Piece::new(&shown[from..to], style(scopes)));
                from = to;
            }
        };
        for (at, change) in changes {
            push(at, &self.scopes);
            // One that doesn't apply leaves the scopes as they are.
            let _ = self.scopes.apply(&change);
        }
        push(shown.len(), &self.scopes);
        self.lines.push(pieces);
    }
}

fn style(scopes: &ScopeStack) -> Style {
    let color_of = |scope: &Scope| {
        let mut colors = COLORS.iter();
        colors.find_map(|(prefix, color)| prefix.is_prefix_of(*scope).then_some(*color))
    };
    let color = scopes.as_slice().iter().rev().find_map(color_of).flatten();
    color.map_or(Style::new(), |color| Style::new().fg(color))
}

#[cfg(test)]
mod tests {
    use super::{Code, highlight};
    use crate::render::rows::tests::dump;
    use crate::render::rows::wrapped;

    fn shown(language: &str, code: &str) -> String {
        let lines = highlight(language, code, Code::Colored).into_iter();
        let rows: Vec<_> = lines.flat_map(|line| wrapped(&line, 200)).collect();
        dump(&rows)
    }

    #[test]
    fn code_has_the_terminals_own_colours() {
        let rust = "/// Adds.\nfn add(a: u32) -> String {\n    let n = a + 1; // one\n    \
                    format!(\"{n}\\n\")\n}\n";
        insta::assert_snapshot!(shown("rust", rust), @r#"
        {darkgray}/// Adds.
        {magenta}fn{} {blue}add{}(a: {magenta}u32{}) -> String {
            {magenta}let{} n = a + {cyan}1{}; {darkgray}// one
            {blue}format!{}({green}"{cyan}{n}\n{green}"{})
        }
        "#);
        let typescript = "const x: number = `a${1}`;\nexport class A {}\n";
        insta::assert_snapshot!(shown("ts", typescript), @r"
        {magenta}const{} x: number = {green}`a{}${{cyan}1{}}{green}`{};
        {magenta}export{} class A {}
        ");
        insta::assert_snapshot!(shown("bash", "# go\necho \"$HOME\" | wc -l\n"), @r#"
        {darkgray}# go
        {blue}echo{} {green}"$HOME"{} | {blue}wc{} -l
        "#);
        insta::assert_snapshot!(shown("json", "{\"a\": [1, true]}"), @r#"{{green}"a"{}: [{cyan}1{}, {cyan}true{}]}"#);
        insta::assert_snapshot!(shown("toml", "# deps\n[a]\nb = \"c\"\n"), @r#"
        {darkgray}# deps
        [a]
        {magenta}b {}= "c"
        "#);
        let diff = "@@ -1 +1 @@\n-old\n+new\n same\n";
        insta::assert_snapshot!(shown("diff", diff), @r"
        {cyan}@@ -1 +1 @@
        {red}-old
        {green}+new
         same
        ");
        insta::assert_snapshot!(shown("python", "def f(x):\n    return None\n"), @r"
        {magenta}def{} {blue}f{}(x):
            {magenta}return{} {cyan}None
        ");
    }

    #[test]
    fn code_in_an_unknown_language_is_plain() {
        assert_eq!(
            shown("mermaid", "graph TD\n  A --> B"),
            "graph TD\n  A --> B"
        );
        assert_eq!(shown("", "let x"), "let x");
        assert_eq!(shown("text", "let x"), "let x");
    }

    #[test]
    fn streamed_code_ends_up_like_code_that_came_whole() {
        let code = "/* a\nb */ fn c() {}\nlet s = \"d\ne\";\nlet f = 1;\n";
        let whole = shown("rust", code);
        for end in 0..=code.len() {
            shown("rust", &code[..end]);
        }
        assert_eq!(shown("rust", code), whole);
        assert_eq!(shown("rust", "let f = 1;"), whole.lines().last().unwrap());
    }

    #[test]
    fn a_very_long_line_has_no_colours() {
        let line = format!("let x = \"{}\";", "x".repeat(2000));
        assert_eq!(highlight("rust", &line, Code::Colored).concat().len(), 1);
    }
}
