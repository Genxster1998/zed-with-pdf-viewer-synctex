use std::{collections::HashMap, ops::Range};

pub(crate) const MAX_CITATIONS: usize = 5_000;
pub(crate) const MAX_ENVIRONMENTS: usize = 2_000;
pub(crate) const MAX_INLINE_CONCEALS: usize = 6_000;
const MAX_FORMATTED_RAW_BYTES: usize = 80;
const MAX_HEADING_RAW_BYTES: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuxLabel {
    pub number: String,
    pub page: Option<String>,
    pub title: Option<String>,
    pub anchor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InlineOptions {
    pub references: bool,
    pub headings_and_items: bool,
    pub formatting: bool,
    pub symbols: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StyledRun {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub monospace: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InlineContent {
    Reference {
        label: String,
        keys: Vec<String>,
        page: Option<String>,
        has_missing: bool,
    },
    Heading {
        level: u8,
        number: Option<String>,
        title: String,
    },
    Item {
        label: Option<String>,
    },
    Formatted {
        runs: Vec<StyledRun>,
    },
    Symbol {
        glyph: &'static str,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InlineConceal {
    pub range: Range<usize>,
    pub content: InlineContent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnvironmentKind {
    Table,
    Figure,
    Tikz,
    Algorithm,
    Listing,
}

impl EnvironmentKind {
    pub(crate) fn display_name(self) -> &'static str {
        match self {
            Self::Table => "Table",
            Self::Figure => "Figure",
            Self::Tikz => "TikZ",
            Self::Algorithm => "Algorithm",
            Self::Listing => "Listing",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FoldableEnvironment {
    pub range: Range<usize>,
    pub kind: EnvironmentKind,
    pub caption: Option<String>,
    pub label: Option<String>,
    pub line_count: usize,
    pub depth: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CitationKind {
    Parenthetical,
    Narrative,
    AuthorOnly,
    YearOnly,
    YearParen,
    Alt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CitationSpan {
    pub range: Range<usize>,
    pub kind: CitationKind,
    pub keys: Vec<String>,
    pub prefix: Option<String>,
    pub suffix: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BibEntry {
    pub authors: Vec<String>,
    pub year: Option<String>,
    pub row: u32,
}

pub(crate) fn parse_citations(text: &str) -> Vec<CitationSpan> {
    let mut citations = Vec::new();
    let mut cursor = 0;
    let mut verbatim_end: Option<&'static str> = None;

    while cursor < text.len() && citations.len() < MAX_CITATIONS {
        if let Some(closing) = verbatim_end {
            match text[cursor..].find(closing) {
                Some(found) => {
                    cursor += found + closing.len();
                    verbatim_end = None;
                }
                None => break,
            }
            continue;
        }

        let Some(relative) = text[cursor..].find(['%', '\\']) else {
            break;
        };
        let start = cursor + relative;
        let slice = &text[start..];

        if slice.starts_with('%') {
            cursor = slice
                .find('\n')
                .map_or(text.len(), |newline| start + newline + 1);
            continue;
        }

        let after_slash = &slice[1..];
        let name_len = after_slash
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .count();
        if name_len == 0 {
            let step = after_slash.chars().next().map_or(0, char::len_utf8);
            cursor = start + 1 + step;
            continue;
        }

        let name = &after_slash[..name_len];
        let mut position = start + 1 + name_len;
        if text[position..].starts_with('*') {
            position += 1;
        }

        if name == "begin"
            && let Some((env_name, env_end)) = read_group(text, position, '{', '}')
        {
            verbatim_end = match env_name.trim() {
                "verbatim" => Some("\\end{verbatim}"),
                "verbatim*" => Some("\\end{verbatim*}"),
                "Verbatim" => Some("\\end{Verbatim}"),
                "lstlisting" => Some("\\end{lstlisting}"),
                "minted" => Some("\\end{minted}"),
                "comment" => Some("\\end{comment}"),
                _ => None,
            };
            cursor = env_end;
            continue;
        }

        let Some(kind) = citation_kind(name) else {
            cursor = position;
            continue;
        };

        let mut first_bracket = None;
        let mut second_bracket = None;
        if let Some((content, after_first)) = read_group(text, position, '[', ']') {
            first_bracket = Some(content);
            position = after_first;
            if let Some((content, after_second)) = read_group(text, position, '[', ']') {
                second_bracket = Some(content);
                position = after_second;
            }
        }

        let Some((keys_raw, end)) = read_group(text, position, '{', '}') else {
            cursor = position;
            continue;
        };

        let keys: Vec<String> = keys_raw
            .split(',')
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
            .collect();
        if keys.is_empty() {
            cursor = end;
            continue;
        }

        let (prefix, suffix) = match (first_bracket, second_bracket) {
            (Some(first), Some(second)) => (non_empty_trim(first), non_empty_trim(second)),
            (Some(only), None) => (None, non_empty_trim(only)),
            (None, _) => (None, None),
        };

        citations.push(CitationSpan {
            range: start..end,
            kind,
            keys,
            prefix,
            suffix,
        });
        cursor = end;
    }

    citations
}

fn citation_kind(name: &str) -> Option<CitationKind> {
    match name {
        "citep" | "Citep" | "parencite" | "Parencite" | "autocite" | "Autocite" | "smartcite"
        | "cite" | "Cite" | "cites" | "parencites" | "autocites" => {
            Some(CitationKind::Parenthetical)
        }
        "citet" | "Citet" | "textcite" | "Textcite" | "textcites" => Some(CitationKind::Narrative),
        "citeauthor" | "Citeauthor" => Some(CitationKind::AuthorOnly),
        "citeyear" | "Citeyear" => Some(CitationKind::YearOnly),
        "citeyearpar" => Some(CitationKind::YearParen),
        "citealt" | "citealp" | "Citealt" | "Citealp" => Some(CitationKind::Alt),
        _ => None,
    }
}

pub(crate) fn parse_foldable_environments(text: &str) -> Vec<FoldableEnvironment> {
    let mut stack: Vec<(String, usize, Option<EnvironmentKind>, usize)> = Vec::new();
    let mut environments = Vec::new();
    let mut cursor = 0;
    let mut verbatim_end: Option<&'static str> = None;

    while cursor < text.len() && environments.len() < MAX_ENVIRONMENTS {
        if let Some(closing) = verbatim_end {
            match text[cursor..].find(closing) {
                Some(found) => {
                    cursor += found + closing.len();
                    verbatim_end = None;
                }
                None => break,
            }
            continue;
        }

        let Some(relative) = text[cursor..].find(['%', '\\']) else {
            break;
        };
        let start = cursor + relative;
        let slice = &text[start..];

        if slice.starts_with('%') {
            cursor = slice
                .find('\n')
                .map_or(text.len(), |newline| start + newline + 1);
            continue;
        }

        let after_slash = &slice[1..];
        let name_len = after_slash
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .count();
        if name_len == 0 {
            let step = after_slash.chars().next().map_or(0, char::len_utf8);
            cursor = start + 1 + step;
            continue;
        }

        let name = &after_slash[..name_len];
        let position = start + 1 + name_len;

        if name == "begin"
            && let Some((env_raw, env_end)) = read_group(text, position, '{', '}')
        {
            let env_name = env_raw.trim();
            let kind = foldable_environment_kind(env_name);
            if matches!(env_name, "verbatim" | "verbatim*" | "Verbatim" | "comment") {
                verbatim_end = verbatim_closer(env_name);
            } else if matches!(env_name, "lstlisting" | "minted") {
                // Scan straight to the matching \end{...} so code inside cannot
                // confuse the nesting stack.
                let closing = if env_name == "lstlisting" {
                    "\\end{lstlisting}"
                } else {
                    "\\end{minted}"
                };
                if let Some(found) = text[env_end..].find(closing) {
                    let end = env_end + found + closing.len();
                    let body = &text[env_end..env_end + found];
                    let line_count = text[start..end].bytes().filter(|&b| b == b'\n').count() + 1;
                    let caption = extract_first_command_arg(body, "caption")
                        .or_else(|| extract_kv_caption(body));
                    let label = extract_first_command_arg(body, "label");
                    environments.push(FoldableEnvironment {
                        range: start..end,
                        kind: EnvironmentKind::Listing,
                        caption,
                        label,
                        line_count,
                        depth: stack.len(),
                    });
                    cursor = end;
                    continue;
                }
            } else {
                stack.push((env_name.to_owned(), start, kind, env_end));
            }
            cursor = env_end;
            continue;
        }

        if name == "end"
            && let Some((env_raw, env_end)) = read_group(text, position, '{', '}')
        {
            let env_name = env_raw.trim();
            if let Some(match_index) = stack
                .iter()
                .rposition(|(open_name, _, _, _)| open_name == env_name)
            {
                let (_, open_start, kind, body_start) = stack.remove(match_index);
                stack.truncate(match_index);
                if let Some(kind) = kind {
                    let body = &text[body_start..start];
                    let line_count =
                        text[open_start..env_end].bytes().filter(|&b| b == b'\n').count() + 1;
                    let (caption, label) = extract_caption_and_label(body);
                    environments.push(FoldableEnvironment {
                        range: open_start..env_end,
                        kind,
                        caption,
                        label,
                        line_count,
                        depth: stack.len(),
                    });
                }
            }
            cursor = env_end;
            continue;
        }

        cursor = position;
    }

    environments.sort_by_key(|env| (env.range.start, std::cmp::Reverse(env.range.end)));
    environments
}

pub(crate) fn outermost_environments(
    environments: &[FoldableEnvironment],
) -> Vec<FoldableEnvironment> {
    let mut selected: Vec<FoldableEnvironment> = Vec::new();
    let mut last_end = 0usize;
    for env in environments {
        if env.range.start >= last_end {
            last_end = env.range.end;
            selected.push(env.clone());
        }
    }
    selected
}

pub(crate) fn format_environment_label(
    environment: &FoldableEnvironment,
    show_line_count: bool,
) -> String {
    let mut text = format!("▸ {}", environment.kind.display_name());
    if let Some(caption) = &environment.caption {
        text.push_str(": ");
        text.push_str(&truncate_label(caption, 60));
    } else if let Some(label) = &environment.label {
        text.push_str(": ");
        text.push_str(&truncate_label(label, 48));
    }
    if show_line_count && environment.line_count > 1 {
        text.push_str(&format!(" ({} lines)", environment.line_count));
    }
    text
}

fn foldable_environment_kind(name: &str) -> Option<EnvironmentKind> {
    match name {
        "table" | "table*" | "longtable" | "sidewaystable" => Some(EnvironmentKind::Table),
        "figure" | "figure*" | "sidewaysfigure" => Some(EnvironmentKind::Figure),
        "tikzpicture" => Some(EnvironmentKind::Tikz),
        "algorithm" | "algorithm*" => Some(EnvironmentKind::Algorithm),
        "lstlisting" | "minted" => Some(EnvironmentKind::Listing),
        _ => None,
    }
}

fn extract_caption_and_label(body: &str) -> (Option<String>, Option<String>) {
    let mut caption = None;
    let mut label = None;
    let mut cursor = 0;

    while cursor < body.len() && (caption.is_none() || label.is_none()) {
        let Some(relative) = body[cursor..].find(['%', '\\']) else {
            break;
        };
        let start = cursor + relative;
        let slice = &body[start..];

        if slice.starts_with('%') {
            cursor = slice
                .find('\n')
                .map_or(body.len(), |newline| start + newline + 1);
            continue;
        }

        let after_slash = &slice[1..];
        let name_len = after_slash
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .count();
        if name_len == 0 {
            let step = after_slash.chars().next().map_or(0, char::len_utf8);
            cursor = start + 1 + step;
            continue;
        }

        let name = &after_slash[..name_len];
        let mut position = start + 1 + name_len;
        if body[position..].starts_with('*') {
            position += 1;
        }

        if name == "caption" && caption.is_none() {
            if let Some((_, after_opt)) = read_group(body, position, '[', ']') {
                position = after_opt;
            }
            if let Some((raw, end)) = read_group(body, position, '{', '}') {
                let cleaned = clean_caption_text(raw);
                if !cleaned.is_empty() {
                    caption = Some(cleaned);
                }
                cursor = end;
                continue;
            }
        } else if name == "label" && label.is_none() {
            if let Some((raw, end)) = read_group(body, position, '{', '}') {
                let cleaned = clean_bib_text(raw);
                if !cleaned.is_empty() {
                    label = Some(cleaned);
                }
                cursor = end;
                continue;
            }
        }

        cursor = position;
    }

    (caption, label)
}

fn extract_first_command_arg(body: &str, command: &str) -> Option<String> {
    let (caption, label) = extract_caption_and_label(body);
    match command {
        "caption" => caption,
        "label" => label,
        _ => None,
    }
}

fn extract_kv_caption(prefix: &str) -> Option<String> {
    let trimmed = skip_ws(prefix, 0);
    let (opts, _) = read_balanced(prefix, trimmed, '[', ']')?;
    let idx = opts.find("caption")?;
    let after = skip_ws(opts, idx + "caption".len());
    if !opts[after..].starts_with('=') {
        return None;
    }
    let val_start = skip_ws(opts, after + 1);
    let raw = if opts[val_start..].starts_with('{') {
        read_balanced(opts, val_start, '{', '}')?.0
    } else {
        let len = opts[val_start..].find(',').unwrap_or(opts.len() - val_start);
        &opts[val_start..val_start + len]
    };
    let cleaned = clean_bib_text(raw);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", collected.trim_end())
    } else {
        collected
    }
}

fn clean_caption_text(raw: &str) -> String {
    let mut stripped = String::with_capacity(raw.len());
    let mut cursor = 0;
    while cursor < raw.len() {
        let Some(relative) = raw[cursor..].find('\\') else {
            stripped.push_str(&raw[cursor..]);
            break;
        };
        let start = cursor + relative;
        stripped.push_str(&raw[cursor..start]);
        let after_slash = &raw[start + 1..];
        let name_len = after_slash
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .count();
        if name_len == 0 {
            if let Some(ch) = after_slash.chars().next() {
                stripped.push(ch);
                cursor = start + 1 + ch.len_utf8();
            } else {
                cursor = raw.len();
            }
            continue;
        }
        let name = &after_slash[..name_len];
        let mut position = start + 1 + name_len;
        if matches!(
            name,
            "textbf"
                | "textit"
                | "emph"
                | "texttt"
                | "textrm"
                | "textsf"
                | "textsc"
                | "underline"
                | "mbox"
                | "caption"
        ) {
            cursor = position;
        } else {
            if name == "label"
                && let Some((_, end)) = read_group(raw, position, '{', '}')
            {
                position = end;
            }
            cursor = position;
        }
    }
    clean_bib_text(&stripped)
}

pub(crate) fn parse_bibliography_paths(text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut cursor = 0;
    let mut verbatim_end: Option<&'static str> = None;

    while cursor < text.len() {
        if let Some(closing) = verbatim_end {
            match text[cursor..].find(closing) {
                Some(found) => {
                    cursor += found + closing.len();
                    verbatim_end = None;
                }
                None => break,
            }
            continue;
        }

        let Some(relative) = text[cursor..].find(['%', '\\']) else {
            break;
        };
        let start = cursor + relative;
        let slice = &text[start..];

        if slice.starts_with('%') {
            cursor = slice
                .find('\n')
                .map_or(text.len(), |newline| start + newline + 1);
            continue;
        }

        let after_slash = &slice[1..];
        let name_len = after_slash
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .count();
        if name_len == 0 {
            let step = after_slash.chars().next().map_or(0, char::len_utf8);
            cursor = start + 1 + step;
            continue;
        }

        let name = &after_slash[..name_len];
        let mut position = start + 1 + name_len;
        if name == "begin"
            && let Some((env_name, env_end)) = read_group(text, position, '{', '}')
        {
            verbatim_end = verbatim_closer(env_name.trim());
            cursor = env_end;
            continue;
        }

        if name == "bibliography" {
            if let Some((raw, end)) = read_group(text, position, '{', '}') {
                for item in raw.split(',') {
                    let trimmed = item.trim();
                    if !trimmed.is_empty() {
                        paths.push(trimmed.to_owned());
                    }
                }
                cursor = end;
                continue;
            }
        } else if name == "addbibresource" {
            if let Some((_, after_opt)) = read_group(text, position, '[', ']') {
                position = after_opt;
            }
            if let Some((raw, end)) = read_group(text, position, '{', '}') {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    paths.push(trimmed.to_owned());
                }
                cursor = end;
                continue;
            }
        }

        cursor = position;
    }

    paths
}

pub(crate) fn parse_includes(text: &str) -> Vec<String> {
    let mut includes = Vec::new();
    let mut cursor = 0;
    let mut verbatim_end: Option<&'static str> = None;

    while cursor < text.len() {
        if let Some(closing) = verbatim_end {
            match text[cursor..].find(closing) {
                Some(found) => {
                    cursor += found + closing.len();
                    verbatim_end = None;
                }
                None => break,
            }
            continue;
        }

        let Some(relative) = text[cursor..].find(['%', '\\']) else {
            break;
        };
        let start = cursor + relative;
        let slice = &text[start..];

        if slice.starts_with('%') {
            cursor = slice
                .find('\n')
                .map_or(text.len(), |newline| start + newline + 1);
            continue;
        }

        let after_slash = &slice[1..];
        let name_len = after_slash
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .count();
        if name_len == 0 {
            let step = after_slash.chars().next().map_or(0, char::len_utf8);
            cursor = start + 1 + step;
            continue;
        }

        let name = &after_slash[..name_len];
        let position = start + 1 + name_len;
        if name == "begin"
            && let Some((env_name, env_end)) = read_group(text, position, '{', '}')
        {
            verbatim_end = verbatim_closer(env_name.trim());
            cursor = env_end;
            continue;
        }

        if matches!(name, "input" | "include" | "subfile")
            && let Some((raw, end)) = read_group(text, position, '{', '}')
        {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && trimmed.len() <= 1024 {
                includes.push(trimmed.to_owned());
            }
            cursor = end;
            continue;
        }

        cursor = position;
    }

    includes
}

pub(crate) fn parse_bibtex(text: &str) -> HashMap<String, BibEntry> {
    let mut entries = HashMap::new();
    let mut cursor = 0;
    let mut counted_until = 0usize;
    let mut current_row = 0u32;

    while let Some(relative) = text[cursor..].find('@') {
        let at_pos = cursor + relative;
        current_row += text.as_bytes()[counted_until..at_pos]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count() as u32;
        counted_until = at_pos;
        let entry_row = current_row;
        let after_at = &text[at_pos + 1..];
        let type_len = after_at
            .bytes()
            .take_while(|byte| byte.is_ascii_alphabetic())
            .count();
        if type_len == 0 {
            cursor = at_pos + 1;
            continue;
        }

        let entry_type = &after_at[..type_len];
        let mut position = at_pos + 1 + type_len;
        position = skip_ws(text, position);

        let Some(open_char) = text[position..].chars().next() else {
            break;
        };
        if open_char != '{' && open_char != '(' {
            cursor = position;
            continue;
        }
        let close_char = if open_char == '{' { '}' } else { ')' };
        let Some((body, end)) = read_balanced(text, position, open_char, close_char) else {
            cursor = position + 1;
            continue;
        };
        cursor = end;

        if entry_type.eq_ignore_ascii_case("comment")
            || entry_type.eq_ignore_ascii_case("preamble")
            || entry_type.eq_ignore_ascii_case("string")
        {
            continue;
        }

        let Some((key_raw, fields_raw)) = body.split_once(',') else {
            continue;
        };
        let key = key_raw.trim();
        if key.is_empty() {
            continue;
        }

        let fields = parse_bib_fields(fields_raw);
        let author_raw = fields.get("author").or_else(|| fields.get("shortauthor"));
        let authors = author_raw.map_or_else(Vec::new, |raw| parse_authors(raw));
        let year = fields
            .get("year")
            .and_then(|value| extract_year(value))
            .or_else(|| fields.get("date").and_then(|value| extract_year(value)));

        entries.insert(
            key.to_owned(),
            BibEntry {
                authors,
                year,
                row: entry_row,
            },
        );
    }

    entries
}

fn parse_bib_fields(text: &str) -> HashMap<String, String> {
    let mut fields = HashMap::new();
    let mut cursor = 0;

    while cursor < text.len() {
        cursor = skip_ws_and_commas(text, cursor);
        if cursor >= text.len() {
            break;
        }
        let name_len = text[cursor..]
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-')
            .count();
        if name_len == 0 {
            let step = text[cursor..].chars().next().map_or(1, char::len_utf8);
            cursor += step;
            continue;
        }
        let field_name = text[cursor..cursor + name_len].to_ascii_lowercase();
        cursor = skip_ws(text, cursor + name_len);
        if !text[cursor..].starts_with('=') {
            continue;
        }
        cursor = skip_ws(text, cursor + 1);

        let (value, next) = read_bib_value(text, cursor);
        cursor = next;
        let cleaned = clean_bib_text(&value);
        if !cleaned.is_empty() {
            fields.insert(field_name, cleaned);
        }
    }

    fields
}

fn read_bib_value(text: &str, mut cursor: usize) -> (String, usize) {
    let mut parts = Vec::new();
    loop {
        cursor = skip_ws(text, cursor);
        let Some(ch) = text[cursor..].chars().next() else {
            break;
        };
        if ch == '{' {
            if let Some((inner, end)) = read_balanced(text, cursor, '{', '}') {
                parts.push(inner.to_owned());
                cursor = end;
            } else {
                break;
            }
        } else if ch == '"' {
            if let Some((inner, end)) = read_quoted(text, cursor) {
                parts.push(inner.to_owned());
                cursor = end;
            } else {
                break;
            }
        } else {
            let len = text[cursor..]
                .find(|character: char| character == ',' || character == '#' || character == '\n')
                .unwrap_or(text.len() - cursor);
            parts.push(text[cursor..cursor + len].trim().to_owned());
            cursor += len;
        }
        let after_ws = skip_ws(text, cursor);
        if text[after_ws..].starts_with('#') {
            cursor = after_ws + 1;
        } else {
            break;
        }
    }
    (parts.join(""), cursor)
}

fn parse_authors(raw: &str) -> Vec<String> {
    let mut authors = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    let bytes = raw.as_bytes();
    let mut index = 0;

    while index < bytes.len() {
        match bytes[index] {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            _ if depth == 0 && index + 5 <= bytes.len() => {
                if bytes[index].is_ascii_whitespace()
                    && bytes[index + 4].is_ascii_whitespace()
                    && bytes[index + 1..index + 4].eq_ignore_ascii_case(b"and")
                {
                    let piece = raw[start..index].trim();
                    if !piece.is_empty() {
                        authors.push(extract_family_name(piece));
                    }
                    start = index + 5;
                    index += 5;
                    continue;
                }
            }
            _ => {}
        }
        index += 1;
    }

    let tail = raw[start..].trim();
    if !tail.is_empty() {
        authors.push(extract_family_name(tail));
    }
    authors
}

fn extract_family_name(author: &str) -> String {
    let author = author.trim();
    if author.eq_ignore_ascii_case("others") {
        return "et al.".to_owned();
    }

    let mut depth = 0usize;
    let mut top_comma = None;
    for (index, ch) in author.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                top_comma = Some(index);
                break;
            }
            _ => {}
        }
    }

    if let Some(comma) = top_comma {
        return clean_bib_text(&author[..comma]);
    }

    let mut last_token = "";
    let mut token_start = 0;
    let mut depth = 0usize;
    for (index, ch) in author.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ if depth == 0 && ch.is_whitespace() => {
                let candidate = author[token_start..index].trim();
                if !candidate.is_empty() {
                    last_token = candidate;
                }
                token_start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    let tail = author[token_start..].trim();
    if !tail.is_empty() {
        last_token = tail;
    }
    clean_bib_text(last_token)
}

fn extract_year(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    for window in bytes.windows(4) {
        if window.iter().all(u8::is_ascii_digit) {
            return std::str::from_utf8(window).ok().map(str::to_owned);
        }
    }
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn clean_bib_text(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut last_space = true;
    for ch in input.chars() {
        match ch {
            '{' | '}' => {}
            '~' => {
                if !last_space {
                    output.push(' ');
                    last_space = true;
                }
            }
            _ if ch.is_whitespace() => {
                if !last_space {
                    output.push(' ');
                    last_space = true;
                }
            }
            _ => {
                output.push(ch);
                last_space = false;
            }
        }
    }
    output.trim().to_owned()
}

pub(crate) fn parse_aux_bibcites(text: &str) -> HashMap<String, String> {
    let mut numbers = HashMap::new();
    let mut cursor = 0;

    while let Some(relative) = text[cursor..].find("\\bibcite") {
        let start = cursor + relative + "\\bibcite".len();
        let Some((key_raw, after_key)) = read_group(text, start, '{', '}') else {
            cursor = start;
            continue;
        };
        let Some((label_raw, end)) = read_group(text, after_key, '{', '}') else {
            cursor = after_key;
            continue;
        };
        let key = key_raw.trim();
        let label = label_raw.trim();
        // Natbib writes \bibcite{key}{{1}{2024}{{Smith}}{{}}}; take the inner number.
        let resolved = if label.starts_with('{') {
            read_balanced(label, 0, '{', '}')
                .map(|(inner, _)| inner.trim())
                .unwrap_or(label)
        } else {
            label
        };
        if !key.is_empty() && !resolved.is_empty() {
            numbers.insert(key.to_owned(), resolved.to_owned());
        }
        cursor = end;
    }

    numbers
}

pub(crate) fn format_citation(
    span: &CitationSpan,
    entries: &HashMap<String, BibEntry>,
    aux_numbers: &HashMap<String, String>,
    numeric_mode: bool,
) -> (String, bool) {
    if numeric_mode
        && !aux_numbers.is_empty()
        && span.keys.iter().all(|key| aux_numbers.contains_key(key))
    {
        let joined = span
            .keys
            .iter()
            .filter_map(|key| aux_numbers.get(key).map(String::as_str))
            .collect::<Vec<_>>()
            .join(", ");
        let body = with_affixes(joined, span.prefix.as_deref(), span.suffix.as_deref());
        return (format!("[{body}]"), false);
    }

    let mut has_missing = false;
    let mut formatted = Vec::with_capacity(span.keys.len());

    for key in &span.keys {
        let Some(entry) = entries.get(key) else {
            has_missing = true;
            formatted.push(format!("?{key}"));
            continue;
        };

        let author = format_authors(&entry.authors);
        let year = entry.year.as_deref().unwrap_or("n.d.");
        let item = match span.kind {
            CitationKind::Narrative => {
                if span.keys.len() == 1
                    && (span.prefix.is_some() || span.suffix.is_some())
                {
                    let inner = with_affixes(
                        year.to_owned(),
                        span.prefix.as_deref(),
                        span.suffix.as_deref(),
                    );
                    format!("{author} ({inner})")
                } else {
                    format!("{author} ({year})")
                }
            }
            CitationKind::AuthorOnly => author,
            CitationKind::YearOnly | CitationKind::YearParen => year.to_owned(),
            CitationKind::Parenthetical | CitationKind::Alt => format!("{author}, {year}"),
        };
        formatted.push(item);
    }

    let text = match span.kind {
        CitationKind::Parenthetical => {
            let joined = formatted.join("; ");
            let body = with_affixes(joined, span.prefix.as_deref(), span.suffix.as_deref());
            format!("({body})")
        }
        CitationKind::YearParen => {
            let joined = formatted.join("; ");
            let body = with_affixes(joined, span.prefix.as_deref(), span.suffix.as_deref());
            format!("({body})")
        }
        CitationKind::Narrative => formatted.join(", "),
        CitationKind::AuthorOnly | CitationKind::YearOnly => formatted.join(", "),
        CitationKind::Alt => {
            let joined = formatted.join("; ");
            with_affixes(joined, span.prefix.as_deref(), span.suffix.as_deref())
        }
    };

    (text, has_missing)
}

fn format_authors(authors: &[String]) -> String {
    match authors {
        [] => "Unknown".to_owned(),
        [only] => only.clone(),
        [first, second] if second == "et al." => format!("{first} et al."),
        [first, second] => format!("{first} & {second}"),
        [first, ..] => format!("{first} et al."),
    }
}

fn with_affixes(body: String, prefix: Option<&str>, suffix: Option<&str>) -> String {
    let mut out = String::new();
    if let Some(prefix) = prefix {
        out.push_str(prefix);
        out.push(' ');
    }
    out.push_str(&body);
    if let Some(suffix) = suffix {
        out.push_str(", ");
        out.push_str(suffix);
    }
    out
}

pub(crate) fn count_latex_words(raw_text: &str) -> usize {
    let text = match raw_text.find("\\begin{document}") {
        Some(start) => {
            let after = &raw_text[start + "\\begin{document}".len()..];
            match after.find("\\end{document}") {
                Some(end) => &after[..end],
                None => after,
            }
        }
        None => raw_text,
    };

    let mut words = 0usize;
    let mut in_word = false;
    let mut cursor = 0;
    let mut skip_env: Option<&'static str> = None;

    while cursor < text.len() {
        if let Some(closing) = skip_env {
            match text[cursor..].find(closing) {
                Some(found) => {
                    cursor += found + closing.len();
                    skip_env = None;
                }
                None => break,
            }
            continue;
        }

        let Some(ch) = text[cursor..].chars().next() else {
            break;
        };

        if ch == '%' {
            if in_word {
                words += 1;
                in_word = false;
            }
            cursor = text[cursor..]
                .find('\n')
                .map_or(text.len(), |newline| cursor + newline + 1);
            continue;
        }

        if ch == '$' {
            if in_word {
                words += 1;
                in_word = false;
            }
            if text[cursor..].starts_with("$$") {
                cursor = match text[cursor + 2..].find("$$") {
                    Some(end) => cursor + 2 + end + 2,
                    None => text.len(),
                };
            } else {
                cursor += 1;
            }
            continue;
        }

        if ch == '\\' {
            if in_word {
                words += 1;
                in_word = false;
            }
            let after_slash = &text[cursor + 1..];
            if after_slash.starts_with('[') {
                cursor = match after_slash[1..].find("\\]") {
                    Some(end) => cursor + 2 + end + 2,
                    None => text.len(),
                };
                continue;
            }
            let name_len = after_slash
                .bytes()
                .take_while(u8::is_ascii_alphabetic)
                .count();
            if name_len == 0 {
                let step = after_slash.chars().next().map_or(0, char::len_utf8);
                cursor += 1 + step;
                continue;
            }
            let name = &after_slash[..name_len];
            let mut position = cursor + 1 + name_len;
            if text[position..].starts_with('*') {
                position += 1;
            }

            if name == "begin" {
                if let Some((env_name, env_end)) = read_group(text, position, '{', '}') {
                    skip_env = non_prose_env_closer(env_name.trim());
                    cursor = env_end;
                    continue;
                }
            } else if name == "end" {
                if let Some((_, env_end)) = read_group(text, position, '{', '}') {
                    cursor = env_end;
                    continue;
                }
            } else if name == "href" || name == "textcolor" {
                // Skip the URL or color argument, keep the display text argument.
                if let Some((_, after_first)) = read_group(text, position, '{', '}') {
                    cursor = after_first;
                    continue;
                }
            } else if skips_arguments(name) {
                while let Some((_, after_opt)) = read_group(text, position, '[', ']') {
                    position = after_opt;
                }
                while let Some((_, after_arg)) = read_group(text, position, '{', '}') {
                    position = after_arg;
                }
                cursor = position;
                continue;
            }

            cursor = position;
            continue;
        }

        if ch.is_alphanumeric() {
            in_word = true;
        } else if in_word && matches!(ch, '-' | '\'' | '’') {
            let next_pos = cursor + ch.len_utf8();
            if !text[next_pos..]
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric)
            {
                words += 1;
                in_word = false;
            }
        } else if in_word {
            words += 1;
            in_word = false;
        }

        cursor += ch.len_utf8();
    }

    if in_word {
        words += 1;
    }

    words
}

fn skips_arguments(name: &str) -> bool {
    citation_kind(name).is_some()
        || matches!(
            name,
            "nocite"
                | "label"
                | "ref"
                | "eqref"
                | "pageref"
                | "autoref"
                | "cref"
                | "Cref"
                | "input"
                | "include"
                | "subfile"
                | "bibliography"
                | "bibliographystyle"
                | "addbibresource"
                | "usepackage"
                | "documentclass"
                | "includegraphics"
                | "url"
                | "newcommand"
                | "renewcommand"
                | "newenvironment"
                | "setlength"
                | "hspace"
                | "vspace"
                | "color"
        )
}

fn verbatim_closer(name: &str) -> Option<&'static str> {
    match name {
        "verbatim" => Some("\\end{verbatim}"),
        "verbatim*" => Some("\\end{verbatim*}"),
        "Verbatim" => Some("\\end{Verbatim}"),
        "lstlisting" => Some("\\end{lstlisting}"),
        "minted" => Some("\\end{minted}"),
        "comment" => Some("\\end{comment}"),
        _ => None,
    }
}

fn non_prose_env_closer(name: &str) -> Option<&'static str> {
    verbatim_closer(name).or(match name {
        "equation" => Some("\\end{equation}"),
        "equation*" => Some("\\end{equation*}"),
        "align" => Some("\\end{align}"),
        "align*" => Some("\\end{align*}"),
        "gather" => Some("\\end{gather}"),
        "gather*" => Some("\\end{gather*}"),
        "multline" => Some("\\end{multline}"),
        "multline*" => Some("\\end{multline*}"),
        "eqnarray" => Some("\\end{eqnarray}"),
        "eqnarray*" => Some("\\end{eqnarray*}"),
        "tikzpicture" => Some("\\end{tikzpicture}"),
        _ => None,
    })
}

fn non_empty_trim(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn skip_ws(text: &str, mut cursor: usize) -> usize {
    while let Some(ch) = text[cursor..].chars().next() {
        if ch.is_whitespace() {
            cursor += ch.len_utf8();
        } else {
            break;
        }
    }
    cursor
}

fn skip_ws_and_commas(text: &str, mut cursor: usize) -> usize {
    while let Some(ch) = text[cursor..].chars().next() {
        if ch.is_whitespace() || ch == ',' {
            cursor += ch.len_utf8();
        } else {
            break;
        }
    }
    cursor
}

fn read_group(text: &str, start: usize, open: char, close: char) -> Option<(&str, usize)> {
    let positioned = skip_ws(text, start);
    read_balanced(text, positioned, open, close)
}

fn read_balanced(text: &str, start: usize, open: char, close: char) -> Option<(&str, usize)> {
    if !text[start..].starts_with(open) {
        return None;
    }
    let content_start = start + open.len_utf8();
    let mut depth = 1usize;
    let mut cursor = content_start;

    while cursor < text.len() {
        let ch = text[cursor..].chars().next()?;
        if ch == '\\' {
            cursor += ch.len_utf8();
            if let Some(next) = text[cursor..].chars().next() {
                cursor += next.len_utf8();
            }
            continue;
        }
        if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                return Some((&text[content_start..cursor], cursor + close.len_utf8()));
            }
        }
        cursor += ch.len_utf8();
    }
    None
}

fn read_quoted(text: &str, start: usize) -> Option<(&str, usize)> {
    if !text[start..].starts_with('"') {
        return None;
    }
    let content_start = start + 1;
    let mut depth = 0usize;
    let mut cursor = content_start;

    while cursor < text.len() {
        let ch = text[cursor..].chars().next()?;
        if ch == '\\' {
            cursor += ch.len_utf8();
            if let Some(next) = text[cursor..].chars().next() {
                cursor += next.len_utf8();
            }
            continue;
        }
        if ch == '{' {
            depth += 1;
        } else if ch == '}' {
            depth = depth.saturating_sub(1);
        } else if ch == '"' && depth == 0 {
            return Some((&text[content_start..cursor], cursor + 1));
        }
        cursor += ch.len_utf8();
    }
    None
}

pub(crate) fn parse_aux_labels(text: &str) -> HashMap<String, AuxLabel> {
    let mut labels = HashMap::new();
    let mut cursor = 0;

    while let Some(relative) = text[cursor..].find("\\newlabel") {
        let start = cursor + relative + "\\newlabel".len();
        let Some((key_raw, after_key)) = read_group(text, start, '{', '}') else {
            cursor = start;
            continue;
        };
        let Some((payload_raw, end)) = read_group(text, after_key, '{', '}') else {
            cursor = after_key;
            continue;
        };
        cursor = end;

        let key = key_raw.trim();
        if key.is_empty() || key.ends_with("@cref") {
            continue;
        }

        let mut parts = Vec::with_capacity(5);
        let mut inner = 0;
        while parts.len() < 5 {
            let next = skip_ws(payload_raw, inner);
            let Some((group, after)) = read_balanced(payload_raw, next, '{', '}') else {
                break;
            };
            parts.push(group.trim());
            inner = after;
        }
        let Some(number_raw) = parts.first().copied() else {
            continue;
        };
        let number = clean_caption_text(number_raw);
        if number.is_empty() {
            continue;
        }
        let page = parts.get(1).and_then(|raw| non_empty_trim(raw));
        let title = parts
            .get(2)
            .map(|raw| clean_caption_text(raw))
            .filter(|title| !title.is_empty());
        let anchor = parts.get(3).and_then(|raw| non_empty_trim(raw));

        labels.insert(
            key.to_owned(),
            AuxLabel {
                number,
                page,
                title,
                anchor,
            },
        );
    }

    labels
}

pub(crate) fn parse_inline_conceals(
    text: &str,
    options: InlineOptions,
    labels: &HashMap<String, AuxLabel>,
) -> Vec<InlineConceal> {
    if !options.references
        && !options.headings_and_items
        && !options.formatting
        && !options.symbols
    {
        return Vec::new();
    }

    let mut conceals = Vec::new();
    let mut cursor = 0;
    let mut verbatim_end: Option<&'static str> = None;
    let mut in_body = !text.contains("\\begin{document}");
    let mut counters = [0usize; 3];

    while cursor < text.len() && conceals.len() < MAX_INLINE_CONCEALS {
        if let Some(closing) = verbatim_end {
            match text[cursor..].find(closing) {
                Some(found) => {
                    cursor += found + closing.len();
                    verbatim_end = None;
                }
                None => break,
            }
            continue;
        }

        let Some(relative) = text[cursor..].find(['%', '\\']) else {
            if options.symbols && in_body {
                push_dash_symbols(text, cursor, text.len(), &mut conceals);
            }
            break;
        };
        let start = cursor + relative;
        if options.symbols && in_body {
            push_dash_symbols(text, cursor, start, &mut conceals);
        }
        let slice = &text[start..];

        if slice.starts_with('%') {
            cursor = slice
                .find('\n')
                .map_or(text.len(), |newline| start + newline + 1);
            continue;
        }

        let after_slash = &slice[1..];
        let name_len = after_slash
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .count();
        if name_len == 0 {
            let escaped = after_slash.chars().next();
            let step = escaped.map_or(0, char::len_utf8);
            if options.symbols && in_body {
                let glyph = match escaped {
                    Some('&') => Some("&"),
                    Some('%') => Some("%"),
                    _ => None,
                };
                if let Some(glyph) = glyph {
                    conceals.push(InlineConceal {
                        range: start..start + 1 + step,
                        content: InlineContent::Symbol { glyph },
                    });
                }
            }
            cursor = start + 1 + step;
            continue;
        }

        let name = &after_slash[..name_len];
        let mut position = start + 1 + name_len;
        let starred = text[position..].starts_with('*');
        if starred {
            position += 1;
        }

        if name == "begin"
            && let Some((env_raw, env_end)) = read_group(text, position, '{', '}')
        {
            let env_name = env_raw.trim();
            if env_name == "document" {
                in_body = true;
            } else {
                verbatim_end = verbatim_closer(env_name);
            }
            cursor = env_end;
            continue;
        }

        if !in_body {
            cursor = position;
            continue;
        }

        if options.references
            && matches!(
                name,
                "ref" | "eqref" | "pageref" | "autoref" | "cref" | "Cref" | "nameref"
            )
            && let Some((keys_raw, end)) = read_group(text, position, '{', '}')
        {
            let keys: Vec<&str> = keys_raw
                .split(',')
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .collect();
            if !keys.is_empty() {
                let (label, has_missing) = format_reference(name, &keys, labels);
                let page = keys
                    .first()
                    .and_then(|key| labels.get(*key))
                    .and_then(|entry| entry.page.clone());
                conceals.push(InlineConceal {
                    range: start..end,
                    content: InlineContent::Reference {
                        label,
                        keys: keys.into_iter().map(str::to_owned).collect(),
                        page,
                        has_missing,
                    },
                });
                cursor = end;
                continue;
            }
        }

        if options.headings_and_items
            && let Some(level) = heading_level(name)
        {
            let mut end_cursor = position;
            if let Some((_, after_opt)) = read_group(text, end_cursor, '[', ']') {
                end_cursor = after_opt;
            }
            if let Some((title_raw, end)) = read_group(text, end_cursor, '{', '}') {
                let number = if !starred {
                    advance_heading_counter(&mut counters, level)
                } else {
                    None
                };
                let raw = &text[start..end];
                if raw.len() <= MAX_HEADING_RAW_BYTES
                    && !raw.contains('\n')
                    && !contains_embedded_reference_or_label(title_raw)
                {
                    let title = clean_caption_text(title_raw);
                    if !title.is_empty() {
                        conceals.push(InlineConceal {
                            range: start..end,
                            content: InlineContent::Heading {
                                level,
                                number,
                                title,
                            },
                        });
                    }
                }
                cursor = end;
                continue;
            }
        }

        if options.headings_and_items && name == "item" {
            let next_char = text[position..].chars().next();
            if let Some((label_raw, end)) = read_group(text, position, '[', ']') {
                if end - start <= MAX_FORMATTED_RAW_BYTES
                    && !text[start..end].contains('\n')
                    && !contains_embedded_reference_or_label(label_raw)
                {
                    let cleaned = clean_caption_text(label_raw);
                    conceals.push(InlineConceal {
                        range: start..end,
                        content: InlineContent::Item {
                            label: (!cleaned.is_empty()).then_some(cleaned),
                        },
                    });
                    cursor = end;
                    continue;
                }
            } else if next_char.is_none_or(|ch| ch.is_whitespace()) {
                conceals.push(InlineConceal {
                    range: start..position,
                    content: InlineContent::Item { label: None },
                });
                cursor = position;
                continue;
            }
        }

        if options.formatting
            && let Some(style) = formatting_style(name)
            && let Some((body_raw, end)) = read_group(text, position, '{', '}')
        {
            let raw = &text[start..end];
            if raw.len() <= MAX_FORMATTED_RAW_BYTES && !raw.contains('\n') {
                let mut runs = Vec::new();
                if collect_styled_runs(body_raw, style, &mut runs) && !runs.is_empty() {
                    conceals.push(InlineConceal {
                        range: start..end,
                        content: InlineContent::Formatted { runs },
                    });
                    cursor = end;
                    continue;
                }
            }
            // Still scan inside longer formatting wrappers so citations/refs/nested
            // items aren't skipped.
            cursor = position;
            continue;
        }

        if options.symbols
            && !starred
            && let Some(glyph) = symbol_glyph(name)
        {
            conceals.push(InlineConceal {
                range: start..position,
                content: InlineContent::Symbol { glyph },
            });
            cursor = position;
            continue;
        }

        cursor = position;
    }

    conceals
}

fn push_dash_symbols(text: &str, range_start: usize, range_end: usize, out: &mut Vec<InlineConceal>) {
    let slice = &text[range_start..range_end];
    let bytes = slice.as_bytes();
    let mut index = 0usize;
    while index + 1 < bytes.len() && out.len() < MAX_INLINE_CONCEALS {
        if bytes[index] == b'-' && bytes[index + 1] == b'-' {
            let mut run_end = index + 2;
            while run_end < bytes.len() && bytes[run_end] == b'-' {
                run_end += 1;
            }
            let run_len = run_end - index;
            if run_len == 3 {
                out.push(InlineConceal {
                    range: range_start + index..range_start + run_end,
                    content: InlineContent::Symbol { glyph: "—" },
                });
            } else if run_len == 2 {
                out.push(InlineConceal {
                    range: range_start + index..range_start + run_end,
                    content: InlineContent::Symbol { glyph: "–" },
                });
            }
            index = run_end;
        } else {
            index += 1;
        }
    }
}

fn symbol_glyph(name: &str) -> Option<&'static str> {
    match name {
        "ldots" | "dots" => Some("…"),
        "textdegree" => Some("°"),
        "alpha" => Some("α"),
        "beta" => Some("β"),
        "gamma" => Some("γ"),
        "delta" => Some("δ"),
        "epsilon" => Some("ε"),
        "theta" => Some("θ"),
        "lambda" => Some("λ"),
        "mu" => Some("μ"),
        "pi" => Some("π"),
        "sigma" => Some("σ"),
        "tau" => Some("τ"),
        "phi" => Some("φ"),
        "omega" => Some("ω"),
        "rightarrow" | "to" => Some("→"),
        "leftarrow" => Some("←"),
        "Rightarrow" => Some("⇒"),
        "Leftrightarrow" => Some("⇔"),
        "leq" | "le" => Some("≤"),
        "geq" | "ge" => Some("≥"),
        "neq" | "ne" => Some("≠"),
        "approx" => Some("≈"),
        "times" => Some("×"),
        "pm" => Some("±"),
        "infty" => Some("∞"),
        _ => None,
    }
}

fn format_reference(
    command: &str,
    keys: &[&str],
    labels: &HashMap<String, AuxLabel>,
) -> (String, bool) {
    let mut has_missing = false;
    let mut parts = Vec::with_capacity(keys.len());

    for key in keys {
        let Some(entry) = labels.get(*key) else {
            has_missing = true;
            let missing = match command {
                "eqref" => format!("(?{key})"),
                "pageref" => format!("p. ?{key}"),
                _ => format!("?{key}"),
            };
            parts.push(missing);
            continue;
        };

        let formatted = match command {
            "eqref" => format!("({})", entry.number),
            "pageref" => format!(
                "p. {}",
                entry.page.as_deref().unwrap_or(entry.number.as_str())
            ),
            "nameref" => entry
                .title
                .clone()
                .unwrap_or_else(|| entry.number.clone()),
            "autoref" | "Cref" => {
                if let Some(prefix) = reference_prefix(key, entry.anchor.as_deref(), false) {
                    if prefix == "Equation" {
                        format!("{prefix} ({})", entry.number)
                    } else {
                        format!("{prefix} {}", entry.number)
                    }
                } else {
                    entry.number.clone()
                }
            }
            "cref" => {
                if let Some(prefix) = reference_prefix(key, entry.anchor.as_deref(), true) {
                    if prefix == "Eq." {
                        format!("{prefix} ({})", entry.number)
                    } else {
                        format!("{prefix} {}", entry.number)
                    }
                } else {
                    entry.number.clone()
                }
            }
            _ => entry.number.clone(),
        };
        parts.push(formatted);
    }

    (parts.join(", "), has_missing)
}

fn reference_prefix(key: &str, anchor: Option<&str>, short: bool) -> Option<&'static str> {
    let kind = anchor
        .and_then(|value| value.split('.').next())
        .or_else(|| key.split(':').next())?;
    match kind {
        "figure" | "fig" => Some(if short { "Fig." } else { "Figure" }),
        "table" | "tab" => Some(if short { "Tab." } else { "Table" }),
        "equation" | "eq" => Some(if short { "Eq." } else { "Equation" }),
        "section" | "subsection" | "subsubsection" | "sec" => {
            Some(if short { "Sec." } else { "Section" })
        }
        "algorithm" | "alg" => Some(if short { "Alg." } else { "Algorithm" }),
        "listing" | "lstlisting" | "lst" => Some(if short { "Lst." } else { "Listing" }),
        _ => None,
    }
}

fn heading_level(name: &str) -> Option<u8> {
    match name {
        "section" => Some(1),
        "subsection" => Some(2),
        "subsubsection" => Some(3),
        "paragraph" => Some(4),
        "subparagraph" => Some(5),
        _ => None,
    }
}

fn advance_heading_counter(counters: &mut [usize; 3], level: u8) -> Option<String> {
    match level {
        1 => {
            counters[0] += 1;
            counters[1] = 0;
            counters[2] = 0;
            Some(format!("{}", counters[0]))
        }
        2 => {
            counters[1] += 1;
            counters[2] = 0;
            Some(format!("{}.{}", counters[0], counters[1]))
        }
        3 => {
            counters[2] += 1;
            Some(format!("{}.{}.{}", counters[0], counters[1], counters[2]))
        }
        _ => None,
    }
}

fn contains_embedded_reference_or_label(raw: &str) -> bool {
    raw.contains("\\cite")
        || raw.contains("\\parencite")
        || raw.contains("\\textcite")
        || raw.contains("\\autocite")
        || raw.contains("\\ref")
        || raw.contains("\\eqref")
        || raw.contains("\\cref")
        || raw.contains("\\Cref")
        || raw.contains("\\autoref")
        || raw.contains("\\pageref")
        || raw.contains("\\label")
        || raw.contains("\\href")
        || raw.contains('$')
}

#[derive(Clone, Copy, Default)]
struct ActiveStyle {
    bold: bool,
    italic: bool,
    underline: bool,
    monospace: bool,
}

fn formatting_style(name: &str) -> Option<ActiveStyle> {
    match name {
        "textbf" => Some(ActiveStyle {
            bold: true,
            ..ActiveStyle::default()
        }),
        "textit" | "emph" => Some(ActiveStyle {
            italic: true,
            ..ActiveStyle::default()
        }),
        "underline" => Some(ActiveStyle {
            underline: true,
            ..ActiveStyle::default()
        }),
        "texttt" => Some(ActiveStyle {
            monospace: true,
            ..ActiveStyle::default()
        }),
        _ => None,
    }
}

fn merge_style(base: ActiveStyle, added: ActiveStyle) -> ActiveStyle {
    ActiveStyle {
        bold: base.bold || added.bold,
        italic: base.italic || added.italic,
        underline: base.underline || added.underline,
        monospace: base.monospace || added.monospace,
    }
}

fn collect_styled_runs(raw: &str, style: ActiveStyle, output: &mut Vec<StyledRun>) -> bool {
    let mut cursor = 0;
    let mut plain = String::new();

    let flush = |plain: &mut String, output: &mut Vec<StyledRun>| {
        if !plain.is_empty() {
            output.push(StyledRun {
                text: std::mem::take(plain),
                bold: style.bold,
                italic: style.italic,
                underline: style.underline,
                monospace: style.monospace,
            });
        }
    };

    while cursor < raw.len() {
        let Some(ch) = raw[cursor..].chars().next() else {
            break;
        };
        if matches!(ch, '$' | '%' | '\n' | '\r') {
            return false;
        }
        if ch == '\\' {
            let after_slash = &raw[cursor + 1..];
            let name_len = after_slash
                .bytes()
                .take_while(u8::is_ascii_alphabetic)
                .count();
            if name_len == 0 {
                let Some(escaped) = after_slash.chars().next() else {
                    return false;
                };
                if matches!(escaped, '\\' | '[' | '(') {
                    return false;
                }
                plain.push(escaped);
                cursor += 1 + escaped.len_utf8();
                continue;
            }
            let name = &after_slash[..name_len];
            let Some(nested_style) = formatting_style(name) else {
                return false;
            };
            let position = cursor + 1 + name_len;
            let Some((inner, end)) = read_group(raw, position, '{', '}') else {
                return false;
            };
            flush(&mut plain, output);
            if !collect_styled_runs(inner, merge_style(style, nested_style), output) {
                return false;
            }
            cursor = end;
            continue;
        }
        if ch == '~' {
            plain.push(' ');
        } else if ch != '{' && ch != '}' {
            plain.push(ch);
        }
        cursor += ch.len_utf8();
    }

    flush(&mut plain, output);
    true
}

pub(crate) fn find_label_row(text: &str, target_key: &str) -> Option<u32> {
    let mut cursor = 0;
    let counted_until = 0usize;
    let mut row = 0u32;
    let mut verbatim_end: Option<&'static str> = None;

    while cursor < text.len() {
        if let Some(closing) = verbatim_end {
            match text[cursor..].find(closing) {
                Some(found) => {
                    cursor += found + closing.len();
                    verbatim_end = None;
                }
                None => break,
            }
            continue;
        }
        let Some(relative) = text[cursor..].find(['%', '\\']) else {
            break;
        };
        let start = cursor + relative;
        let slice = &text[start..];
        if slice.starts_with('%') {
            cursor = slice
                .find('\n')
                .map_or(text.len(), |newline| start + newline + 1);
            continue;
        }
        let after_slash = &slice[1..];
        let name_len = after_slash
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .count();
        if name_len == 0 {
            let step = after_slash.chars().next().map_or(0, char::len_utf8);
            cursor = start + 1 + step;
            continue;
        }
        let name = &after_slash[..name_len];
        let position = start + 1 + name_len;
        if name == "begin"
            && let Some((env_raw, env_end)) = read_group(text, position, '{', '}')
        {
            verbatim_end = verbatim_closer(env_raw.trim());
            cursor = env_end;
            continue;
        }
        if name == "label"
            && let Some((key_raw, end)) = read_group(text, position, '{', '}')
        {
            if key_raw.trim() == target_key {
                row += text.as_bytes()[counted_until..start]
                    .iter()
                    .filter(|&&byte| byte == b'\n')
                    .count() as u32;
                return Some(row);
            }
            cursor = end;
            continue;
        }
        cursor = position;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_citations() {
        let bib = r#"
            @article{smith2024,
              author = {Smith, Alice and Jones, Bob},
              year = {2024},
            }
            @inproceedings{lee2023,
              author = {Carol Lee and Dan Kim and Eva Park},
              date = {2023-06-01},
            }
            @book{knuth1984,
              author = {Donald E. Knuth},
              year = 1984,
            }
        "#;
        let entries = parse_bibtex(bib);
        let aux = parse_aux_bibcites(
            "\\bibcite{smith2024}{1}\n\\bibcite{lee2023}{{2}{2023}{{Lee}}{{}}}\n",
        );

        let tex = "See \\citep[see][p. 5]{smith2024, lee2023} and \\citet{knuth1984} % \\cite{ignored}\n\\begin{verbatim}\\cite{also_ignored}\\end{verbatim}\n\\citep{missing2025}";
        let spans = parse_citations(tex);
        assert_eq!(spans.len(), 3);

        let (formatted, missing) = format_citation(&spans[0], &entries, &aux, false);
        assert_eq!(formatted, "(see Smith & Jones, 2024; Lee et al., 2023, p. 5)");
        assert!(!missing);

        let (numeric, missing) = format_citation(&spans[0], &entries, &aux, true);
        assert_eq!(numeric, "[see 1, 2, p. 5]");
        assert!(!missing);

        let (narrative, missing) = format_citation(&spans[1], &entries, &aux, false);
        assert_eq!(narrative, "Knuth (1984)");
        assert!(!missing);

        let (unknown, missing) = format_citation(&spans[2], &entries, &aux, false);
        assert_eq!(unknown, "(?missing2025)");
        assert!(missing);
    }

    #[test]
    fn counts_prose_words_like_texcount() {
        let tex = r#"
            \documentclass{article}
            \usepackage{amsmath}
            \begin{document}
            % Ignored comment words here
            \section{Introduction}
            Hello \textbf{world} from \citep{smith2024} and \ref{fig:one}.
            \begin{equation}
                E = m c^2
            \end{equation}
            Visit \href{https://example.com}{this link} for well-tested results.
            $$x + y = z$$
            \end{document}
        "#;
        // Introduction (1) + Hello (1) + world (1) + from (1) + and (1) +
        // Visit (1) + this (1) + link (1) + for (1) + well-tested (1) + results (1) = 11
        assert_eq!(count_latex_words(tex), 11);
    }

    #[test]
    fn parses_bibliography_and_includes() {
        let tex = r#"
            \bibliography{refs, extra/more}
            \addbibresource[datatype=bibtex]{biblatex.bib}
            \input{chapters/intro}
            \include{chapters/methods}
            % \input{ignored}
        "#;
        assert_eq!(
            parse_bibliography_paths(tex),
            vec!["refs", "extra/more", "biblatex.bib"]
        );
        assert_eq!(
            parse_includes(tex),
            vec!["chapters/intro", "chapters/methods"]
        );
    }

    #[test]
    fn parses_foldable_environments_and_labels() {
        let tex = r#"
\begin{figure}[htbp]
  \centering
  \begin{tikzpicture}
    \draw (0,0) -- (1,1);
    \node at (0.5,0.5) {Hello};
  \end{tikzpicture}
  \caption[Short]{Architecture \textbf{overview} diagram}
  \label{fig:arch}
\end{figure}
\begin{table*}
  \begin{tabular}{cc}
    A & B \\
  \end{tabular}
  \caption{Benchmark results}
\end{table*}
% \begin{figure}\end{figure}
\begin{lstlisting}[caption={Sample code}]
\begin{figure}
\end{lstlisting}
"#;
        let envs = parse_foldable_environments(tex);
        assert_eq!(envs.len(), 4);
        assert_eq!(envs[0].kind, EnvironmentKind::Figure);
        assert_eq!(
            format_environment_label(&envs[0], true),
            "▸ Figure: Architecture overview diagram (9 lines)"
        );
        assert_eq!(envs[1].kind, EnvironmentKind::Tikz);
        assert_eq!(format_environment_label(&envs[1], true), "▸ TikZ (4 lines)");
        assert_eq!(envs[2].kind, EnvironmentKind::Table);
        assert_eq!(
            format_environment_label(&envs[2], false),
            "▸ Table: Benchmark results"
        );
        assert_eq!(envs[3].kind, EnvironmentKind::Listing);
        assert_eq!(
            format_environment_label(&envs[3], true),
            "▸ Listing: Sample code (3 lines)"
        );

        let outer = outermost_environments(&envs);
        assert_eq!(outer.len(), 3);
        assert_eq!(outer[0].kind, EnvironmentKind::Figure);
        assert_eq!(outer[1].kind, EnvironmentKind::Table);
        assert_eq!(outer[2].kind, EnvironmentKind::Listing);
    }

    #[test]
    fn parses_aux_labels_and_inline_conceals() {
        let aux = r#"
\newlabel{fig:arch}{{2}{5}{Architecture}{figure.caption.2}{}}
\newlabel{fig:arch@cref}{{[figure][2][]2}{[1][5][]5}}
\newlabel{eq:loss}{{3}{6}{}{equation.0.3}{}}
\newlabel{sec:intro}{{1}{1}{Introduction}{section.1}{}}
"#;
        let labels = parse_aux_labels(aux);
        assert_eq!(labels.len(), 3);
        assert_eq!(labels.get("fig:arch").map(|l| l.number.as_str()), Some("2"));

        let tex = r#"
\begin{document}
\section{Introduction}
\subsection{Background}
See \cref{fig:arch}, \eqref{eq:loss}, \pageref{sec:intro}, and \ref{missing:key}.
\begin{itemize}
  \item First \textbf{bold \textit{and italic}} phrase with \texttt{code}.
  \item[Note:] Keep \textbf{with \citep{smith2024}} unwrapped.
\end{itemize}
\textbf{This is a deliberately very long bold span that exceeds eighty raw characters in total length.}
\end{document}
"#;
        let items = parse_inline_conceals(
            tex,
            InlineOptions {
                references: true,
                headings_and_items: true,
                formatting: true,
                symbols: false,
            },
            &labels,
        );

        assert!(items.iter().any(|item| matches!(
            &item.content,
            InlineContent::Heading { level: 1, number: Some(num), title }
            if num == "1" && title == "Introduction"
        )));
        assert!(items.iter().any(|item| matches!(
            &item.content,
            InlineContent::Heading { level: 2, number: Some(num), title }
            if num == "1.1" && title == "Background"
        )));
        assert!(items.iter().any(|item| matches!(
            &item.content,
            InlineContent::Reference { label, has_missing: false, .. } if label == "Fig. 2"
        )));
        assert!(items.iter().any(|item| matches!(
            &item.content,
            InlineContent::Reference { label, has_missing: false, .. } if label == "(3)"
        )));
        assert!(items.iter().any(|item| matches!(
            &item.content,
            InlineContent::Reference { label, has_missing: false, .. } if label == "p. 1"
        )));
        assert!(items.iter().any(|item| matches!(
            &item.content,
            InlineContent::Reference { label, has_missing: true, .. } if label == "?missing:key"
        )));
        assert!(items.iter().any(|item| matches!(
            &item.content,
            InlineContent::Item { label: None }
        )));
        assert!(items.iter().any(|item| matches!(
            &item.content,
            InlineContent::Item { label: Some(label) } if label == "Note:"
        )));
        assert!(items.iter().any(|item| matches!(
            &item.content,
            InlineContent::Formatted { runs }
            if runs.len() == 2
                && runs[0].text == "bold " && runs[0].bold && !runs[0].italic
                && runs[1].text == "and italic" && runs[1].bold && runs[1].italic
        )));
        assert!(items.iter().any(|item| matches!(
            &item.content,
            InlineContent::Formatted { runs }
            if runs.len() == 1 && runs[0].text == "code" && runs[0].monospace
        )));
        // Neither the citation-containing \textbf nor the >80-char \textbf is folded.
        assert!(!items.iter().any(|item| matches!(
            &item.content,
            InlineContent::Formatted { runs }
            if runs.iter().any(|run| run.text.contains("with") || run.text.contains("deliberately"))
        )));
    }

    #[test]
    fn handles_multibyte_utf8_in_bibtex_and_listings() {
        let bib = r#"
            @article{schroder2024,
              author = {Hans Schröder and Pál Erdős and Müller, Anna},
              year = {2024},
            }
        "#;
        let entries = parse_bibtex(bib);
        let entry = entries.get("schroder2024").expect("entry parsed");
        assert_eq!(entry.authors, vec!["Schröder", "Erdős", "Müller"]);

        let long_utf8 = "ä".repeat(200);
        let tex = format!("\\begin{{lstlisting}}[caption={{Café}}]\n{long_utf8}\n\\end{{lstlisting}}");
        let envs = parse_foldable_environments(&tex);
        assert_eq!(envs.len(), 1);
        assert_eq!(envs[0].caption.as_deref(), Some("Café"));
    }

    #[test]
    fn finds_labels_bib_rows_and_symbols() {
        let bib = "\n@article{first,\n  author = {A},\n}\n\n@book{second,\n  author = {B},\n}\n";
        let entries = parse_bibtex(bib);
        assert_eq!(entries.get("first").map(|entry| entry.row), Some(1));
        assert_eq!(entries.get("second").map(|entry| entry.row), Some(5));

        let tex = "\\begin{document}\n% \\label{fig:x}\nline 2\n\\label{fig:x}\nA---B, 1--2, R \\& D, 100\\%, $\\alpha \\rightarrow \\infty$ \\ldots\n\\end{document}\n";
        assert_eq!(find_label_row(tex, "fig:x"), Some(3));
        assert_eq!(find_label_row(tex, "missing"), None);

        let symbols = parse_inline_conceals(
            tex,
            InlineOptions {
                references: false,
                headings_and_items: false,
                formatting: false,
                symbols: true,
            },
            &HashMap::new(),
        );
        let glyphs: Vec<&str> = symbols
            .iter()
            .filter_map(|item| match item.content {
                InlineContent::Symbol { glyph } => Some(glyph),
                _ => None,
            })
            .collect();
        assert_eq!(glyphs, vec!["—", "–", "&", "%", "α", "→", "∞", "…"]);
    }
}
