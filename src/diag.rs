//! Source files, spans and diagnostics.

use std::io::IsTerminal;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct Span {
    pub file: u32,
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub fn new(file: u32, start: usize, end: usize) -> Self {
        Self {
            file,
            start: start as u32,
            end: end as u32,
        }
    }
    pub fn to(self, other: Self) -> Self {
        Self {
            file: self.file,
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }
}

pub struct SourceFile {
    pub path: PathBuf,
    pub text: String,
    line_starts: Vec<usize>,
}

impl SourceFile {
    pub fn new(path: PathBuf, text: String) -> Self {
        let line_starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Self {
            path,
            text,
            line_starts,
        }
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    /// 1-based line and column of a byte offset.
    pub fn line_col(&self, offset: usize) -> (usize, usize) {
        let offset = offset.min(self.text.len());
        let line = self.line_starts.partition_point(|&s| s <= offset) - 1;
        let col = self.text[self.line_starts[line]..offset].chars().count();
        (line + 1, col + 1)
    }

    pub fn line_text(&self, line: usize) -> &str {
        let start = self.line_starts[line - 1];
        let end = self
            .line_starts
            .get(line)
            .map_or(self.text.len(), |e| e - 1);
        let s = &self.text[start..end.max(start)];
        s.strip_suffix('\r').unwrap_or(s)
    }
}

#[derive(Default)]
pub struct SourceMap {
    pub files: Vec<SourceFile>,
}

impl SourceMap {
    pub fn add(&mut self, path: PathBuf, text: String) -> u32 {
        self.files.push(SourceFile::new(path, text));
        (self.files.len() - 1) as u32
    }
    pub fn file(&self, id: u32) -> &SourceFile {
        &self.files[id as usize]
    }

    /// `path:line` of a span, the path relative to the current directory when inside it.
    pub fn location(&self, span: Span) -> String {
        if self.files.is_empty() {
            return "?".into();
        }
        let f = self.file(span.file);
        let (line, _) = f.line_col(span.start as usize);
        format!("{}:{line}", display_path(&f.path))
    }
}

/// `p` for messages and `#line`: relative to the working directory when inside it, without
/// `.` components.
pub fn display_path(p: &std::path::Path) -> String {
    let clean: PathBuf = p
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect();
    let rel = std::env::current_dir()
        .ok()
        .and_then(|d| clean.strip_prefix(d).ok().map(std::path::Path::to_path_buf));
    rel.unwrap_or(clean).display().to_string()
}

/// Whether stderr should use ANSI colors.
pub fn use_color() -> bool {
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    if std::env::var_os("CLICOLOR_FORCE").is_some_and(|v| v != "0")
        || std::env::var_os("FORCE_COLOR").is_some_and(|v| v != "0")
    {
        return true;
    }
    std::io::stderr().is_terminal()
}

/// A secondary source location attached to a diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub span: Span,
    pub msg: String,
}

#[derive(Debug, Clone, Default)]
struct DiagExtra {
    label: Option<String>,
    detail: Option<String>,
    hint: Option<String>,
    related: Vec<Label>,
}

#[derive(Debug, Clone)]
pub struct Diag {
    /// Short uppercase category title, e.g. `"TYPE MISMATCH"`.
    pub title: Option<&'static str>,
    pub span: Span,
    /// Primary human-friendly explanation.
    pub msg: String,
    /// A stable name for the kind of error, for tools that act on it (such as quick fixes).
    pub code: Option<&'static str>,
    /// Values the error is about (names, paths), in an order fixed by `code`.
    pub data: Vec<String>,
    /// Boxed optional presentation details (keeps `Result<T, Diag>` small on the stack).
    extra: Option<Box<DiagExtra>>,
}

impl Diag {
    pub fn new(span: Span, msg: impl Into<String>) -> Self {
        Self {
            title: None,
            span,
            msg: msg.into(),
            code: None,
            data: vec![],
            extra: None,
        }
    }

    fn extra_mut(&mut self) -> &mut DiagExtra {
        self.extra.get_or_insert_with(Default::default)
    }

    pub fn with_title(mut self, title: &'static str) -> Self {
        self.title = Some(title);
        self
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.extra_mut().label = Some(label.into());
        self
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.extra_mut().detail = Some(detail.into());
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.extra_mut().hint = Some(hint.into());
        self
    }

    pub fn with_related(mut self, span: Span, msg: impl Into<String>) -> Self {
        self.push_related(span, msg);
        self
    }

    pub fn push_related(&mut self, span: Span, msg: impl Into<String>) {
        let extra = self.extra_mut();
        if !extra.related.iter().any(|r| r.span == span) {
            extra.related.push(Label {
                span,
                msg: msg.into(),
            });
        }
    }

    pub fn related(&self) -> &[Label] {
        self.extra.as_deref().map_or(&[], |e| &e.related)
    }

    fn label(&self) -> Option<&str> {
        self.extra.as_deref().and_then(|e| e.label.as_deref())
    }

    fn detail(&self) -> Option<&str> {
        self.extra.as_deref().and_then(|e| e.detail.as_deref())
    }

    fn hint(&self) -> Option<&str> {
        self.extra.as_deref().and_then(|e| e.hint.as_deref())
    }

    /// Tag the error with a code and the values it is about.
    pub fn with_code(mut self, code: &'static str, data: &[&str]) -> Self {
        self.code = Some(code);
        self.data = data.iter().map(|s| s.to_string()).collect();
        self
    }

    /// Plain-text CLI rendering for an error (no ANSI colors).
    #[allow(dead_code)]
    pub fn render(&self, sm: &SourceMap) -> String {
        self.render_with("error", sm, false)
    }

    /// Plain-text CLI rendering with a custom kind (`"error"` or `"warning"`).
    #[allow(dead_code)]
    pub fn render_as(&self, kind: &str, sm: &SourceMap) -> String {
        self.render_with(kind, sm, false)
    }

    /// CLI rendering for stderr, using ANSI colors when stderr is a terminal.
    pub fn render_stderr(&self, kind: &str, sm: &SourceMap) -> String {
        self.render_with(kind, sm, use_color())
    }

    /// Clean multi-paragraph message for LSP `Diagnostic.message` (without ASCII code snippets,
    /// since the editor highlights the range and shows `relatedInformation` links).
    pub fn format_for_lsp(&self) -> String {
        let mut out = self.msg.clone();
        if let Some(detail) = self.detail()
            && !detail.is_empty()
        {
            out.push_str("\n\n");
            out.push_str(detail);
        }
        if let Some(hint) = self.hint()
            && !hint.is_empty()
        {
            out.push_str("\n\nHint: ");
            out.push_str(hint);
        }
        out
    }

    /// Elm-style diagnostic rendering with optional ANSI colors.
    pub fn render_with(&self, kind: &str, sm: &SourceMap, color: bool) -> String {
        let pal = Palette::new(color, kind == "warning");
        let title = self.effective_title(kind);
        let mut out = String::new();

        if sm.files.is_empty() || (self.span.file as usize) >= sm.files.len() {
            let header = header_bar(&title, None);
            out.push_str(&pal.header(&header));
            out.push_str("\n\n");
            out.push_str(&self.msg);
            append_detail_and_hint(&mut out, self.detail(), self.hint(), &pal);
            return out;
        }

        let f = sm.file(self.span.file);
        let path = display_path(&f.path);
        let header = header_bar(&title, Some(&path));
        out.push_str(&pal.header(&header));
        out.push_str("\n\n");
        out.push_str(&self.msg);
        out.push_str("\n\n");

        render_snippet(&mut out, f, self.span, self.label(), '^', &pal, true);

        if let Some(detail) = self.detail()
            && !detail.is_empty()
        {
            out.push_str("\n\n");
            out.push_str(detail);
        }

        for rel in self.related() {
            if (rel.span.file as usize) >= sm.files.len() {
                continue;
            }
            let rf = sm.file(rel.span.file);
            out.push_str("\n\n");
            if rel.span.file != self.span.file {
                let (rline, _) = rf.line_col(rel.span.start as usize);
                let rpath = display_path(&rf.path);
                out.push_str(&pal.note(&format!("{} ({rpath}:{rline}):", rel.msg)));
            } else {
                out.push_str(&pal.note(&format!("{}:", rel.msg)));
            }
            out.push_str("\n\n");
            render_snippet(&mut out, rf, rel.span, None, '~', &pal, false);
        }

        if let Some(hint) = self.hint()
            && !hint.is_empty()
        {
            out.push_str("\n\n");
            out.push_str(&pal.hint_prefix());
            out.push_str(hint);
        }

        out
    }

    fn effective_title(&self, kind: &str) -> String {
        let base = self.title.unwrap_or(if kind == "warning" {
            "WARNING"
        } else {
            "PROBLEM"
        });
        if kind == "warning" && !base.starts_with("WARNING") {
            format!("WARNING: {base}")
        } else {
            base.to_string()
        }
    }
}

fn append_detail_and_hint(
    out: &mut String,
    detail: Option<&str>,
    hint: Option<&str>,
    pal: &Palette,
) {
    if let Some(d) = detail
        && !d.is_empty()
    {
        out.push_str("\n\n");
        out.push_str(d);
    }
    if let Some(h) = hint
        && !h.is_empty()
    {
        out.push_str("\n\n");
        out.push_str(&pal.hint_prefix());
        out.push_str(h);
    }
}

/// Elm-style 80-column header bar: `-- TITLE -------------------------------- path`.
fn header_bar(title: &str, path: Option<&str>) -> String {
    let left = format!("-- {title} ");
    match path {
        Some(p) => {
            let right = format!(" {p}");
            let used = left.chars().count() + right.chars().count();
            let dashes = 80usize.saturating_sub(used).max(2);
            format!("{left}{}{right}", "-".repeat(dashes))
        }
        None => {
            let used = left.chars().count();
            let dashes = 80usize.saturating_sub(used).max(4);
            format!("{left}{}", "-".repeat(dashes))
        }
    }
}

/// Render a source snippet with optional context lines, dynamic gutter width, and underline.
fn render_snippet(
    out: &mut String,
    f: &SourceFile,
    span: Span,
    inline_label: Option<&str>,
    caret: char,
    pal: &Palette,
    primary: bool,
) {
    let len = f.text.len();
    let start = (span.start as usize).min(len);
    let end = (span.end as usize).min(len).max(start);
    let (start_line, start_col) = f.line_col(start);
    // For a non-empty span ending right at a newline/next line start, back up 1 byte so
    // the end line is the last line actually covered by the span.
    let end_off = if end > start { end - 1 } else { start };
    let (end_line, _) = f.line_col(end_off);

    let total_lines = f.line_count();
    let ctx_before = if start_line > 1 && !f.line_text(start_line - 1).trim().is_empty() {
        start_line - 1
    } else {
        start_line
    };
    let ctx_after = if end_line < total_lines && !f.line_text(end_line + 1).trim().is_empty() {
        end_line + 1
    } else {
        end_line
    };

    let gutter_w = ctx_after.to_string().len().max(2);
    let blank_gutter = format!("{}|", " ".repeat(gutter_w));

    if start_line == end_line {
        // Single-line span
        if ctx_before < start_line {
            let line = f.line_text(ctx_before);
            out.push_str(&pal.gutter(&format!("{ctx_before:>gutter_w$}|")));
            if !line.is_empty() {
                out.push(' ');
                out.push_str(line);
            }
            out.push('\n');
        }

        let line = f.line_text(start_line);
        out.push_str(&pal.gutter(&format!("{start_line:>gutter_w$}|")));
        if !line.is_empty() {
            out.push(' ');
            out.push_str(line);
        }
        out.push('\n');

        let line_chars = line.chars().count();
        let span_chars = f.text[start..end].chars().count().max(1);
        let width = span_chars.min(line_chars.saturating_sub(start_col - 1).max(1));
        let pad = leading_visual_pad(line, start_col - 1);
        let marks: String = std::iter::repeat_n(caret, width).collect();

        out.push_str(&pal.gutter(&blank_gutter));
        out.push(' ');
        out.push_str(&pad);
        let mark_str = if let Some(lbl) = inline_label {
            format!("{marks} {lbl}")
        } else {
            marks
        };
        if primary {
            out.push_str(&pal.accent(&mark_str));
        } else {
            out.push_str(&pal.secondary(&mark_str));
        }

        if ctx_after > end_line {
            out.push('\n');
            let after = f.line_text(ctx_after);
            out.push_str(&pal.gutter(&format!("{ctx_after:>gutter_w$}|")));
            if !after.is_empty() {
                out.push(' ');
                out.push_str(after);
            }
        }
    } else {
        // Multi-line span: mark covered lines with `>` in the gutter, eliding huge middles.
        if ctx_before < start_line {
            let line = f.line_text(ctx_before);
            out.push_str(&pal.gutter(&format!("{ctx_before:>gutter_w$}|")));
            if !line.is_empty() {
                out.push_str("  ");
                out.push_str(line);
            }
            out.push('\n');
        }

        let max_shown = 6;
        let span_lines = end_line - start_line + 1;
        let marker = if primary {
            pal.accent(">")
        } else {
            pal.secondary(">")
        };

        let emit_line = |out: &mut String, ln: usize| {
            let text = f.line_text(ln);
            out.push_str(&pal.gutter(&format!("{ln:>gutter_w$}|")));
            out.push_str(&marker);
            if !text.is_empty() {
                out.push(' ');
                out.push_str(text);
            }
        };

        if span_lines <= max_shown {
            for ln in start_line..=end_line {
                if ln > start_line {
                    out.push('\n');
                }
                emit_line(out, ln);
            }
        } else {
            for ln in start_line..start_line + 3 {
                if ln > start_line {
                    out.push('\n');
                }
                emit_line(out, ln);
            }
            out.push('\n');
            out.push_str(&pal.gutter(&format!("{}|", " ".repeat(gutter_w))));
            out.push_str(&pal.gutter(" ..."));
            for ln in end_line - 1..=end_line {
                out.push('\n');
                emit_line(out, ln);
            }
        }

        if let Some(lbl) = inline_label {
            out.push('\n');
            out.push_str(&pal.gutter(&blank_gutter));
            out.push_str("  ");
            if primary {
                out.push_str(&pal.accent(&format!("^ {lbl}")));
            } else {
                out.push_str(&pal.secondary(&format!("~ {lbl}")));
            }
        }

        if ctx_after > end_line {
            out.push('\n');
            let after = f.line_text(ctx_after);
            out.push_str(&pal.gutter(&format!("{ctx_after:>gutter_w$}|")));
            if !after.is_empty() {
                out.push_str("  ");
                out.push_str(after);
            }
        }
    }
}

/// Preserve tabs in indentation so carets align with the source line above.
fn leading_visual_pad(line: &str, col_zero_based: usize) -> String {
    let mut pad = String::with_capacity(col_zero_based);
    for ch in line.chars().take(col_zero_based) {
        if ch == '\t' {
            pad.push('\t');
        } else {
            pad.push(' ');
        }
    }
    let taken = pad.chars().count();
    for _ in taken..col_zero_based {
        pad.push(' ');
    }
    pad
}

struct Palette {
    color: bool,
    warning: bool,
}

impl Palette {
    fn new(color: bool, warning: bool) -> Self {
        Self { color, warning }
    }

    fn header(&self, s: &str) -> String {
        if !self.color {
            return s.to_string();
        }
        let code = if self.warning { "33" } else { "36" };
        format!("\x1b[{code}m{s}\x1b[0m")
    }

    fn gutter(&self, s: &str) -> String {
        if !self.color {
            return s.to_string();
        }
        format!("\x1b[2m{s}\x1b[0m")
    }

    fn accent(&self, s: &str) -> String {
        if !self.color {
            return s.to_string();
        }
        let code = if self.warning { "33" } else { "31" };
        format!("\x1b[{code}m{s}\x1b[0m")
    }

    fn secondary(&self, s: &str) -> String {
        if !self.color {
            return s.to_string();
        }
        format!("\x1b[36m{s}\x1b[0m")
    }

    fn note(&self, s: &str) -> String {
        if !self.color {
            return s.to_string();
        }
        format!("\x1b[1m{s}\x1b[0m")
    }

    fn hint_prefix(&self) -> String {
        if !self.color {
            return "Hint: ".to_string();
        }
        "\x1b[1;33mHint:\x1b[0m ".to_string()
    }
}

/// Elm-style aligned type mismatch block.
pub fn type_mismatch_detail(found: &str, expected: &str) -> String {
    format!("This expression has type:\n\n    {found}\n\nBut it needs to be:\n\n    {expected}")
}

/// Edit distance between two strings (Levenshtein).
pub fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let sub = prev[j - 1] + usize::from(a[i - 1] != b[j - 1]);
            cur[j] = sub.min(prev[j] + 1).min(cur[j - 1] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Return up to 3 candidate names that closely resemble `name`, best first.
pub fn suggest_similar<'a>(
    name: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    if name.is_empty() {
        return vec![];
    }
    let max_dist = match name.chars().count() {
        0..=2 => 1,
        3..=5 => 2,
        _ => 3,
    };
    let mut scored: Vec<(usize, &str)> = candidates
        .into_iter()
        .filter(|&c| !c.is_empty() && c != name && !c.starts_with('_'))
        .filter_map(|c| {
            let d = levenshtein(name, c);
            (d <= max_dist && d < name.chars().count().max(c.chars().count())).then_some((d, c))
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    scored.dedup_by(|a, b| a.1 == b.1);
    scored.truncate(3);
    scored.into_iter().map(|(_, s)| s.to_string()).collect()
}

/// Format "Did you mean?" suggestions in Elm style.
pub fn format_suggestions(suggestions: &[String]) -> Option<String> {
    match suggestions {
        [] => None,
        [one] => Some(format!("Maybe you meant `{one}`?")),
        many => {
            let mut s = String::from("Maybe you want one of the following?\n");
            for item in many {
                s.push_str("\n    ");
                s.push_str(item);
            }
            Some(s)
        }
    }
}

/// Codes of the errors tools act on. `data` lists what each error carries.
pub mod codes {
    /// assignment to an immutable variable
    pub const IMMUTABLE: &str = "immutable";
    /// a value computed and dropped
    pub const UNUSED_VALUE: &str = "unused-value";
    /// `[name]`: an unknown name or variable
    pub const UNKNOWN_NAME: &str = "unknown-name";
    /// `[name]`: an unknown type
    pub const UNKNOWN_TYPE: &str = "unknown-type";
    /// `try` or `throw` outside a throwing function
    pub const NEEDS_THROWING: &str = "needs-throwing";
    /// `[field]`: a struct literal leaves out a field
    pub const MISSING_FIELD: &str = "missing-field";
    /// `[field]`: a struct pattern leaves out a field
    pub const MISSING_PATTERN_FIELD: &str = "missing-pattern-field";
    /// `if` branches that do not cover every value
    pub const NOT_EXHAUSTIVE: &str = "not-exhaustive";
    /// `[import path, file looked for]`: an import whose file does not exist
    pub const MISSING_MODULE: &str = "missing-module";
    /// `[name, module alias]`: a use of a private declaration of another module
    pub const NOT_PUBLIC: &str = "not-public";
}

/// Sort diagnostics by position and drop exact repeats.
pub fn sort_dedup(v: &mut Vec<Diag>) {
    v.sort_by_key(|d| (d.span.file, d.span.start));
    v.dedup_by(|a, b| a.span == b.span && a.msg == b.msg);
}

pub type Result<T> = std::result::Result<T, Diag>;

/// Result carrying every error found.
pub type Results<T> = std::result::Result<T, Vec<Diag>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_elm_style_single_line() {
        let mut sm = SourceMap::default();
        let f = sm.add(
            PathBuf::from("main.nc"),
            "int a = 1\nint x = \"hello\"\n@println(a)\n".into(),
        );
        let d = Diag::new(Span::new(f, 18, 25), "expected `int`, found `str`")
            .with_title("TYPE MISMATCH")
            .with_label("has type `str`")
            .with_detail(type_mismatch_detail("str", "int"))
            .with_hint("Use an integer here instead of a string.");
        let out = d.render(&sm);
        assert!(out.starts_with("-- TYPE MISMATCH ---"), "{out}");
        assert!(out.contains("main.nc"), "{out}");
        assert!(out.contains(" 1| int a = 1\n"), "{out}");
        assert!(out.contains(" 2| int x = \"hello\"\n"), "{out}");
        assert!(
            out.contains("  |         ^^^^^^^ has type `str`\n"),
            "{out}"
        );
        assert!(out.contains(" 3| @println(a)"), "{out}");
        assert!(
            out.contains("This expression has type:\n\n    str"),
            "{out}"
        );
        assert!(out.contains("Hint: Use an integer here"), "{out}");
    }

    #[test]
    fn renders_multiline_and_related() {
        let mut sm = SourceMap::default();
        let f = sm.add(
            PathBuf::from("main.nc"),
            "int x = 1\nif x {\n  1 -> { break 1 }\n}\n".into(),
        );
        let d = Diag::new(Span::new(f, 10, 38), "this `if` is not exhaustive")
            .with_title("NON-EXHAUSTIVE IF")
            .with_related(Span::new(f, 4, 5), "`x` was declared here");
        let out = d.render(&sm);
        assert!(out.contains(" 2|> if x {"), "{out}");
        assert!(out.contains(" 3|>   1 -> { break 1 }"), "{out}");
        assert!(out.contains(" 4|> }"), "{out}");
        assert!(out.contains("`x` was declared here:"), "{out}");
        assert!(out.contains("  |     ~"), "{out}");
    }

    #[test]
    fn suggests_similar_names() {
        let s = suggest_similar("totla", ["total", "count", "totals", "foo"]);
        assert_eq!(s, vec!["total", "totals"]);
        assert_eq!(
            format_suggestions(&["total".into()]).as_deref(),
            Some("Maybe you meant `total`?")
        );
    }
}
