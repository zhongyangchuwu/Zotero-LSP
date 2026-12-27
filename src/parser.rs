use std::collections::HashSet;
use std::ops::Range;

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
pub(crate) enum Syntax {
    Markdown,
    Latex,
    Typst,
}

pub(crate) fn syntax(language_id: &str, path: &str) -> Option<Syntax> {
    match language_id {
        "markdown" | "md" | "quarto" | "rmd" => Some(Syntax::Markdown),
        "latex" | "tex" | "plaintex" => Some(Syntax::Latex),
        "typst" => Some(Syntax::Typst),
        _ => {
            let path = path.split(['?', '#']).next().unwrap_or(path);
            let extension = path.rsplit('.').next()?;
            if extension.eq_ignore_ascii_case("md")
                || extension.eq_ignore_ascii_case("markdown")
                || extension.eq_ignore_ascii_case("qmd")
                || extension.eq_ignore_ascii_case("rmd")
            {
                Some(Syntax::Markdown)
            } else if extension.eq_ignore_ascii_case("tex")
                || extension.eq_ignore_ascii_case("latex")
            {
                Some(Syntax::Latex)
            } else if extension.eq_ignore_ascii_case("typ") {
                Some(Syntax::Typst)
            } else {
                None
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct Citation {
    pub span: Range<usize>,
    pub explicit: bool,
    pub kind: CitationKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CitationKind {
    Key,
    Uri,
}

#[derive(Debug)]
pub(crate) struct Completion<'a> {
    pub query: &'a str,
    pub span: Range<usize>,
    pub annotation_key: Option<&'a str>,
}

// Mask only syntax that cannot contain a citation. Brackets in Markdown remain
// visible, including brackets nested in ordinary prose or links.
pub(crate) fn masked(text: &str, syntax: Syntax) -> Vec<bool> {
    let bytes = text.as_bytes();
    let mut mask = vec![false; bytes.len()];
    let mut i = 0;
    let mut line_start = true;
    let mut fence: Option<(u8, usize)> = None;
    while i < bytes.len() {
        if mask[i] {
            line_start = bytes[i] == b'\n';
            i += 1;
            continue;
        }
        if syntax == Syntax::Markdown && line_start {
            let end = text[i..].find('\n').map_or(bytes.len(), |n| i + n);
            let mut p = i;
            while p < end && bytes[p] == b' ' {
                p += 1;
            }
            let indent = p - i;
            if let Some((ch, count)) = fence {
                let mut q = p;
                while q < end && bytes[q] == ch {
                    q += 1;
                }
                if indent <= 3 && q - p >= count && text[q..end].trim().is_empty() {
                    fence = None;
                }
                mask[i..end].fill(true);
                i = end;
                line_start = false;
                continue;
            }
            if indent <= 3 && p < end && matches!(bytes[p], b'`' | b'~') {
                let ch = bytes[p];
                let mut q = p;
                while q < end && bytes[q] == ch {
                    q += 1;
                }
                if q - p >= 3 {
                    fence = Some((ch, q - p));
                    mask[i..end].fill(true);
                    i = end;
                    line_start = false;
                    continue;
                }
            }
            if indent >= 4 || (i < end && bytes[i] == b'\t') {
                mask[i..end].fill(true);
                i = end;
                line_start = false;
                continue;
            }
        }
        line_start = false;
        if bytes[i] == b'\n' {
            line_start = true;
            i += 1;
            continue;
        }
        if syntax == Syntax::Latex {
            if bytes[i] == b'%' && !escaped(bytes, i) {
                let end = text[i..].find('\n').map_or(bytes.len(), |n| i + n);
                mask[i..end].fill(true);
                i = end;
                continue;
            }
            if bytes[i] == b'\\' && !escaped(bytes, i) {
                let rest = &text[i..];
                let env = [
                    ("\\begin{verbatim}", "\\end{verbatim}"),
                    ("\\begin{verbatim*}", "\\end{verbatim*}"),
                    ("\\begin{lstlisting}", "\\end{lstlisting}"),
                    ("\\begin{minted}", "\\end{minted}"),
                ]
                .into_iter()
                .find(|(open, _)| rest.starts_with(open));
                if let Some((_, close)) = env {
                    let end = rest
                        .find(close)
                        .map_or(bytes.len(), |n| i + n + close.len());
                    mask[i..end].fill(true);
                    i = end;
                    continue;
                }
                if rest.starts_with("\\verb") {
                    let mut p = i + 5;
                    if bytes.get(p) == Some(&b'*') {
                        p += 1;
                    }
                    if let Some(&delim) = bytes.get(p)
                        && !delim.is_ascii_alphabetic()
                        && !delim.is_ascii_whitespace()
                    {
                        let end = bytes[p + 1..]
                            .iter()
                            .position(|&b| b == delim || b == b'\n')
                            .map_or(bytes.len(), |n| {
                                p + 1 + n + usize::from(bytes[p + 1 + n] == delim)
                            });
                        mask[i..end].fill(true);
                        i = end;
                        continue;
                    }
                }
            }
        }
        if syntax == Syntax::Typst {
            if text[i..].starts_with("//") && (i == 0 || bytes[i - 1] != b':') {
                let end = text[i..].find('\n').map_or(bytes.len(), |n| i + n);
                mask[i..end].fill(true);
                i = end;
                continue;
            }
            if text[i..].starts_with("/*") {
                let mut p = i + 2;
                let mut depth = 1;
                while p < bytes.len() && depth > 0 {
                    if bytes[p..].starts_with(b"/*") {
                        depth += 1;
                        p += 2;
                    } else if bytes[p..].starts_with(b"*/") {
                        depth -= 1;
                        p += 2;
                    } else {
                        p += 1;
                    }
                }
                mask[i..p].fill(true);
                i = p;
                continue;
            }
            if bytes[i] == b'#'
                && ["#let ", "#set ", "#show ", "#import ", "#include "]
                    .iter()
                    .any(|prefix| text[i..].starts_with(prefix))
            {
                let end = text[i..].find('\n').map_or(bytes.len(), |n| i + n);
                mask[i..end].fill(true);
                i = end;
                continue;
            }
            if bytes[i] == b'#'
                && !text[i..].starts_with("#cite")
                && !text[..i].chars().next_back().is_some_and(key_char)
            {
                mask_typst_expression(bytes, i, &mut mask);
                // Our Typst annotation edits use #link("zotero://…")[…].
                // Only expose that literal, never arbitrary strings in code.
                if let Some(dest) = text[i..].strip_prefix("#link(\"")
                    && dest.starts_with("zotero://")
                    && let Some(end) = dest.find('"')
                {
                    let start = i + "#link(\"".len();
                    mask[start..start + end].fill(false);
                }
            }
        }
        if matches!(syntax, Syntax::Markdown | Syntax::Typst)
            && bytes[i] == b'`'
            && !escaped(bytes, i)
        {
            let mut p = i;
            while p < bytes.len() && bytes[p] == b'`' {
                p += 1;
            }
            let count = p - i;
            let mut end = None;
            while p < bytes.len() {
                if bytes[p] == b'`' {
                    let start = p;
                    while p < bytes.len() && bytes[p] == b'`' {
                        p += 1;
                    }
                    if p - start == count {
                        end = Some(p);
                        break;
                    }
                } else {
                    p += 1;
                }
            }
            if let Some(end) = end {
                mask[i..end].fill(true);
                i = end;
                continue;
            }
        }
        i += 1;
        while i < bytes.len() && !text.is_char_boundary(i) {
            i += 1;
        }
    }
    mask
}

// Code expressions are not prose, but content blocks passed to them are.
fn mask_typst_expression(bytes: &[u8], start: usize, mask: &mut [bool]) {
    let mut p = start + 1;
    while p < bytes.len() && (bytes[p].is_ascii_alphanumeric() || matches!(bytes[p], b'_' | b'-')) {
        p += 1;
    }
    let opener = bytes.get(p).copied();
    if !matches!(opener, Some(b'(' | b'{')) {
        mask[start..p].fill(true);
        return;
    }
    mask[start..=p].fill(true);
    let mut stack = vec![if opener == Some(b'(') { b')' } else { b'}' }];
    let mut content_depth = 0usize;
    p += 1;
    while p < bytes.len() && !stack.is_empty() {
        if content_depth > 0 {
            if bytes[p] == b'[' {
                content_depth += 1;
            }
            if bytes[p] == b']' {
                content_depth -= 1;
                if content_depth == 0 {
                    mask[p] = true;
                }
            }
            p += 1;
            continue;
        }
        if bytes[p] == b'"' {
            let begin = p;
            p += 1;
            while p < bytes.len() {
                if bytes[p] == b'\\' && p + 1 < bytes.len() {
                    p += 2;
                } else if bytes[p] == b'"' {
                    p += 1;
                    break;
                } else {
                    p += 1;
                }
            }
            mask[begin..p].fill(true);
            continue;
        }
        if bytes[p..].starts_with(b"//") {
            let begin = p;
            while p < bytes.len() && bytes[p] != b'\n' {
                p += 1;
            }
            mask[begin..p].fill(true);
            continue;
        }
        if bytes[p..].starts_with(b"/*") {
            let begin = p;
            p += 2;
            let mut depth = 1;
            while p < bytes.len() && depth > 0 {
                if bytes[p..].starts_with(b"/*") {
                    depth += 1;
                    p += 2;
                } else if bytes[p..].starts_with(b"*/") {
                    depth -= 1;
                    p += 2;
                } else {
                    p += 1;
                }
            }
            mask[begin..p].fill(true);
            continue;
        }
        mask[p] = true;
        match bytes[p] {
            b'[' => content_depth = 1,
            b'(' => stack.push(b')'),
            b'{' => stack.push(b'}'),
            ch if stack.last() == Some(&ch) => {
                stack.pop();
            }
            _ => {}
        }
        p += 1;
    }
}

fn escaped(bytes: &[u8], at: usize) -> bool {
    let mut p = at;
    while p > 0 && bytes[p - 1] == b'\\' {
        p -= 1;
    }
    (at - p) % 2 == 1
}

fn key_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | ':' | '.' | '/' | '+')
}

fn key_end(text: &str, start: usize, cursor: Option<usize>) -> usize {
    let mut end = start;
    for (n, c) in text[start..].char_indices() {
        if !key_char(c) {
            break;
        }
        end = start + n + c.len_utf8();
    }
    while end > start && matches!(text.as_bytes()[end - 1], b'.' | b':' | b'/') {
        // A colon typed during completion can be part of a citekey, even when
        // it would be treated as trailing punctuation during citation lookup.
        if text.as_bytes()[end - 1] == b':' && cursor.is_some_and(|cursor| end <= cursor) {
            break;
        }
        end -= 1;
    }
    end
}

fn at_allowed(text: &str, at: usize) -> bool {
    if escaped(text.as_bytes(), at) {
        return false;
    }
    let mut previous = text[..at].chars().rev();
    match previous.next() {
        Some(c) if c.is_alphanumeric() || matches!(c, '_' | '@' | '.') => false,
        Some('-' | '+') => !previous
            .next()
            .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | '-' | '+')),
        _ => true,
    }
}

fn bracket_start(text: &str, at: usize) -> Option<usize> {
    let line = text[..at].rfind('\n').map_or(0, |n| n + 1);
    let open = text[line..at].rfind('[')? + line;
    if text[open + 1..at].contains(']') {
        None
    } else {
        Some(open)
    }
}

fn trim_range(text: &str, range: Range<usize>) -> Range<usize> {
    let value = &text[range.clone()];
    let start = range.start + value.len() - value.trim_start().len();
    let end = range.start + value.trim_end().len();
    start..end.max(start)
}

// Visit each comma-separated key in a citation command, including incomplete
// final arguments so completion works before the closing delimiter is typed.
fn command_keys(text: &str, syntax: Syntax, mask: &[bool], mut visit: impl FnMut(Range<usize>)) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if mask[i] {
            i += 1;
            continue;
        }
        if syntax == Syntax::Latex && bytes[i] == b'\\' && !escaped(bytes, i) {
            let mut p = i + 1;
            while p < bytes.len() && bytes[p].is_ascii_alphabetic() {
                p += 1;
            }
            let name = &text[i + 1..p];
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "cite"
                    | "citet"
                    | "citep"
                    | "citealt"
                    | "citealp"
                    | "citenum"
                    | "citeauthor"
                    | "citeyear"
                    | "citeyearpar"
                    | "parencite"
                    | "textcite"
                    | "autocite"
                    | "footcite"
                    | "footcitetext"
                    | "smartcite"
                    | "supercite"
                    | "fullcite"
                    | "footfullcite"
                    | "citetitle"
                    | "citeurl"
                    | "citefield"
                    | "nocite"
            ) {
                if bytes.get(p) == Some(&b'*') {
                    p += 1;
                }
                loop {
                    while bytes.get(p).is_some_and(u8::is_ascii_whitespace) {
                        p += 1;
                    }
                    if bytes.get(p) != Some(&b'[') {
                        break;
                    }
                    let mut depth = 1;
                    p += 1;
                    while p < bytes.len() && depth > 0 {
                        if !escaped(bytes, p) {
                            if bytes[p] == b'[' {
                                depth += 1;
                            }
                            if bytes[p] == b']' {
                                depth -= 1;
                            }
                        }
                        p += 1;
                    }
                    if depth != 0 {
                        break;
                    }
                }
                if bytes.get(p) == Some(&b'{') {
                    p += 1;
                    let mut start = p;
                    while p < bytes.len() && !matches!(bytes[p], b'}' | b'{' | b'\\') {
                        if mask[p] || bytes[p] == b'\n' {
                            // Continue wrapped lists only between keys, not into
                            // following prose when a closing brace is missing.
                            if !text[start..p].trim().is_empty() {
                                break;
                            }
                            if mask[p] {
                                if bytes[p] != b'%' {
                                    break;
                                }
                                while p < bytes.len() && mask[p] {
                                    p += 1;
                                }
                            } else {
                                p += 1;
                            }
                            start = p;
                            continue;
                        }
                        if bytes[p] == b',' {
                            visit(start..p);
                            start = p + 1;
                        }
                        p += 1;
                    }
                    visit(start..p);
                    i = p;
                    continue;
                }
            }
        } else if syntax == Syntax::Typst && text[i..].starts_with("#cite") && !escaped(bytes, i) {
            let mut p = i + 5;
            while bytes.get(p).is_some_and(u8::is_ascii_whitespace) {
                p += 1;
            }
            if bytes.get(p) == Some(&b'(') {
                p += 1;
                while bytes.get(p).is_some_and(u8::is_ascii_whitespace) {
                    p += 1;
                }
                // Label arguments can be wrapped in a tuple. Stop before
                // named parameters and supplements; those are not citekeys.
                if bytes.get(p) == Some(&b'(') {
                    p += 1;
                }
                loop {
                    while bytes.get(p).is_some_and(u8::is_ascii_whitespace) {
                        p += 1;
                    }
                    if bytes.get(p) != Some(&b'<') || mask[p] {
                        break;
                    }
                    p += 1;
                    let start = p;
                    while p < bytes.len()
                        && !mask[p]
                        && !matches!(bytes[p], b'>' | b')' | b',' | b'\n')
                    {
                        p += 1;
                    }
                    visit(start..p);
                    if bytes.get(p) != Some(&b'>') {
                        break;
                    }
                    p += 1;
                    while bytes.get(p).is_some_and(u8::is_ascii_whitespace) {
                        p += 1;
                    }
                    if bytes.get(p) != Some(&b',') {
                        break;
                    }
                    p += 1;
                }
                i = p;
                continue;
            }
        }
        i += 1;
        while i < bytes.len() && !text.is_char_boundary(i) {
            i += 1;
        }
    }
}

pub(crate) fn citations(text: &str, syntax: Syntax) -> Vec<Citation> {
    let mask = masked(text, syntax);
    let mut result = Vec::new();
    command_keys(text, syntax, &mask, |span| {
        let span = trim_range(text, span);
        if !span.is_empty() && &text[span.clone()] != "*" {
            result.push(Citation {
                span,
                explicit: true,
                kind: CitationKind::Key,
            });
        }
    });
    let command_count = result.len();
    let mut labels = HashSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if mask[i] {
            i += 1;
            continue;
        }
        // A Typst @reference can also point at a local label. Only definitions
        // outside #cite count, and they can come after the reference.
        if syntax == Syntax::Typst && bytes[i] == b'<' && !escaped(bytes, i) {
            let start = i + 1;
            let end = key_end(text, start, None);
            if end > start
                && bytes.get(end) == Some(&b'>')
                && result[..command_count]
                    .binary_search_by_key(&start, |c| c.span.start)
                    .is_err()
            {
                labels.insert(&text[start..end]);
            }
        }
        if text[i..].starts_with("zotero://") {
            let start = i;
            i += "zotero://".len();
            while i < bytes.len()
                && !mask[i]
                && bytes[i].is_ascii()
                && !bytes[i].is_ascii_whitespace()
                && !matches!(
                    bytes[i],
                    b'<' | b'>' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'"' | b'\''
                )
            {
                i += 1;
            }
            while i > start + "zotero://".len()
                && matches!(bytes[i - 1], b'.' | b',' | b';' | b':' | b'!' | b'?')
            {
                i -= 1;
            }
            let span = start..i;
            result.push(Citation {
                span,
                explicit: true,
                kind: CitationKind::Uri,
            });
            continue;
        }
        if syntax != Syntax::Latex && bytes[i] == b'@' && at_allowed(text, i) {
            let start = i + 1;
            let end = key_end(text, start, None);
            if end > start {
                let span = start..end;
                result.push(Citation {
                    span,
                    explicit: syntax == Syntax::Markdown && bracket_start(text, i).is_some(),
                    kind: CitationKind::Key,
                });
                i = end;
                continue;
            }
        }
        i += 1;
        while i < bytes.len() && !text.is_char_boundary(i) {
            i += 1;
        }
    }
    if !labels.is_empty() {
        result.retain(|cite| cite.explicit || !labels.contains(&text[cite.span.clone()]));
    }
    result.sort_by_key(|citation| citation.span.start);
    result
}

pub(crate) fn completion(text: &str, syntax: Syntax, offset: usize) -> Option<Completion<'_>> {
    if offset > text.len() || !text.is_char_boundary(offset) {
        return None;
    }
    let mask = masked(text, syntax);
    let mut found = None;
    command_keys(text, syntax, &mask, |raw| {
        if raw.contains(&offset) || offset == raw.end {
            let span = trim_range(text, raw);
            let span = if span.is_empty() {
                offset..offset
            } else {
                span
            };
            if offset < span.start || offset > span.end {
                return;
            }
            found = Some(Completion {
                query: &text[span.start..offset],
                span,
                annotation_key: None,
            });
        }
    });
    if found.is_some() || syntax == Syntax::Latex {
        return found;
    }
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < offset {
        if mask[i] {
            i += 1;
            continue;
        }
        if bytes[i] == b'@' && at_allowed(text, i) {
            let start = i + 1;
            let key_end = key_end(text, start, Some(offset));
            let bracket = if syntax == Syntax::Markdown {
                bracket_start(text, i)
            } else {
                None
            };
            if syntax == Syntax::Markdown && bytes.get(key_end) == Some(&b'#') && key_end > start {
                let filter_start = key_end + 1;
                let mut end = filter_start;
                while end < bytes.len() && !mask[end] && !matches!(bytes[end], b'\n' | b']' | b';')
                {
                    end += 1;
                }
                if filter_start <= offset && offset <= end {
                    let mut span = i..offset;
                    if let Some(open) = bracket
                        && text[open + 1..i].trim().is_empty()
                        && text[offset..end].trim().is_empty()
                        && bytes.get(end) == Some(&b']')
                    {
                        span = open..end + 1;
                    }
                    return Some(Completion {
                        query: &text[filter_start..offset],
                        span,
                        annotation_key: Some(&text[start..key_end]),
                    });
                }
            } else {
                let mut end = key_end;
                if bracket.is_some() {
                    end = start;
                    while end < bytes.len()
                        && !mask[end]
                        && !matches!(bytes[end], b']' | b';' | b',' | b'\n' | b'#' | b'@')
                    {
                        end += 1;
                    }
                    end = trim_range(text, start..end).end;
                }
                if start <= offset && offset <= end {
                    return Some(Completion {
                        query: &text[start..offset],
                        span: start..offset.max(key_end.min(end)),
                        annotation_key: None,
                    });
                }
            }
        }
        i += 1;
        while i < bytes.len() && !text.is_char_boundary(i) {
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(text: &str, syntax: Syntax) -> Vec<(&str, bool)> {
        citations(text, syntax)
            .into_iter()
            .filter(|c| c.kind == CitationKind::Key)
            .map(|c| (&text[c.span], c.explicit))
            .collect()
    }

    #[test]
    fn markdown_prose_and_code() {
        let text = "See [nested [@one; -@two]] and @bare. a@b.example\n`@inline`\n    @indent\n```rust\n@fenced\n```\n[@last]";
        assert_eq!(
            keys(text, Syntax::Markdown),
            vec![
                ("one", true),
                ("two", true),
                ("bare", false),
                ("last", true)
            ]
        );
    }

    #[test]
    fn latex_commands_comments_and_verbatim() {
        let text = "\\textcite[see][p. 3]{one, two} % \\cite{no}\n\\verb|\\cite{no}| \\begin{verbatim}\\cite{no}\\end{verbatim} \\citep*{three}";
        assert_eq!(
            keys(text, Syntax::Latex),
            vec![("one", true), ("two", true), ("three", true)]
        );
    }

    #[test]
    fn typst_citations_and_comments() {
        let text = "@one #cite(<two>) // @no\n`@no` /* @no */ @three";
        assert_eq!(
            keys(text, Syntax::Typst),
            vec![("one", false), ("two", true), ("three", false)]
        );
    }

    #[test]
    fn typst_code_keeps_content_but_not_strings() {
        let text = "#foo(\"@hidden // still string\", [@visible]) #{ let x = \"@hidden\"; } @after";
        assert_eq!(
            keys(text, Syntax::Typst),
            vec![("visible", false), ("after", false)]
        );
        let text = "<zotero://select/library/items/ABC>";
        let found = citations(text, Syntax::Typst);
        assert_eq!(found.len(), 1);
        assert_eq!(
            &text[found[0].span.clone()],
            "zotero://select/library/items/ABC"
        );
        assert_eq!(found[0].kind, CitationKind::Uri);
    }

    #[test]
    fn uris_exclude_wrappers_and_punctuation() {
        let text = "[PDF](zotero://open-pdf/library/items/ABC?page=4), <zotero://select/library/items/XYZ>.";
        let uris: Vec<_> = citations(text, Syntax::Markdown)
            .into_iter()
            .filter(|c| c.kind == CitationKind::Uri)
            .map(|c| &text[c.span])
            .collect();
        assert_eq!(
            uris,
            vec![
                "zotero://open-pdf/library/items/ABC?page=4",
                "zotero://select/library/items/XYZ"
            ]
        );
    }

    #[test]
    fn completion_preserves_suffixes_and_other_keys() {
        let text = "[@first; -@中文 标题]";
        let offset = text.find('题').unwrap();
        let c = completion(text, Syntax::Markdown, offset).unwrap();
        assert_eq!(c.query, "中文 标");
        assert_eq!(&text[c.span], "中文 标");
        let text = "[@paper p. 23]";
        let offset = text.find(" p.").unwrap();
        let c = completion(text, Syntax::Markdown, offset).unwrap();
        assert_eq!(&text[c.span], "paper");
        let text = "\\cite[see]{first, 中文 标题}";
        let offset = text.find('题').unwrap();
        let c = completion(text, Syntax::Latex, offset).unwrap();
        assert_eq!(c.query, "中文 标");
        assert_eq!(&text[c.span], "中文 标题");
    }

    #[test]
    fn lists_complete_only_the_active_key_and_preserve_locators() {
        let pair = "\\cite{a, b}";
        assert_eq!(keys(pair, Syntax::Latex), [("a", true), ("b", true)]);
        let second = completion(pair, Syntax::Latex, pair.find('}').unwrap()).unwrap();
        assert_eq!(&pair[second.span], "b");
        for (syntax, text) in [
            (Syntax::Latex, "\\cite{a, b, c}"),
            (Syntax::Latex, "\\citep[see]{a, % wrap\n  b, c}"),
            (Syntax::Typst, "#cite((<a>, <b>, <c>))"),
            (Syntax::Typst, "#cite(<a>, <b>, <c>, supplement: [p. 3])"),
            (Syntax::Markdown, "[@a, @b; @c, p. 3]"),
        ] {
            let all = keys(text, syntax);
            assert_eq!(all, [("a", true), ("b", true), ("c", true)], "{text}");
            let cursor = text.find('b').unwrap() + 1;
            let result = completion(text, syntax, cursor).unwrap();
            assert_eq!(result.query, "b");
            assert_eq!(&text[result.span], "b");
        }
        for text in ["\\cite{a,", "\\cite{a, ", "\\cite{a,\n  "] {
            let current = completion(text, Syntax::Latex, text.len()).unwrap();
            assert_eq!(current.span, text.len()..text.len());
        }
        assert!(keys("\\nocite{*}", Syntax::Latex).is_empty());
    }

    #[test]
    fn typst_local_labels_are_not_dead_citations_and_pdf_edits_remain_links() {
        let text = "@sec:intro @missing #cite(<paper>) = Introduction <sec:intro>\n#link(\"zotero://open-pdf/groups/12/items/PDF00001?page=2\")[p. 2]";
        assert_eq!(
            keys(text, Syntax::Typst),
            [("missing", false), ("paper", true)]
        );
        let links = citations(text, Syntax::Typst);
        assert_eq!(
            &text[links[2].span.clone()],
            "zotero://open-pdf/groups/12/items/PDF00001?page=2"
        );
    }

    #[test]
    fn annotation_replaces_whole_standalone_citation() {
        let text = "before [@key#中文] after";
        let c = completion(text, Syntax::Markdown, text.find(']').unwrap()).unwrap();
        assert_eq!(c.annotation_key, Some("key"));
        assert_eq!(c.query, "中文");
        assert_eq!(&text[c.span], "[@key#中文]");
        let text = "[@first; @key#note]";
        let c = completion(text, Syntax::Markdown, text.find(']').unwrap()).unwrap();
        assert_eq!(&text[c.span], "@key#note");
    }

    #[test]
    fn incomplete_and_masked_completion() {
        assert_eq!(completion("[@", Syntax::Markdown, 2).unwrap().query, "");
        assert_eq!(completion("\\cite{", Syntax::Latex, 6).unwrap().query, "");
        assert_eq!(completion("#cite(<", Syntax::Typst, 7).unwrap().query, "");
        assert!(completion("`@key`", Syntax::Markdown, 5).is_none());
        assert!(completion("mail@", Syntax::Markdown, 5).is_none());
    }
}
