use std::borrow::Cow;
use std::fs::{self, File};
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};

use tower_lsp_server::ls_types::{Location, Position, Range as LspRange, Uri};

use crate::parser::{self, Syntax};

pub(crate) async fn definition(
    document: &Uri,
    text: &str,
    syntax: Syntax,
    citekey: &str,
) -> Option<Location> {
    let document = file_path(document)?;
    let parent = document.parent()?;
    let mut paths = Vec::new();
    let mut add = |name: &str, implicit| {
        if let Some(path) = bibliography_path(parent, name, implicit) {
            paths.push(path);
        }
    };
    match syntax {
        Syntax::Latex => latex_paths(text, &mut add),
        Syntax::Typst => typst_paths(text, &mut add),
        Syntax::Markdown => markdown_paths(text, &mut add),
    }
    if paths.is_empty() {
        return None;
    }
    let citekey = citekey.to_owned();
    tokio::task::spawn_blocking(move || paths.iter().find_map(|path| lookup(path, &citekey)))
        .await
        .ok()
        .flatten()
}

fn file_path(uri: &Uri) -> Option<PathBuf> {
    if !uri.scheme().as_str().eq_ignore_ascii_case("file")
        || uri.query().is_some()
        || uri.fragment().is_some()
        || uri.authority().is_some_and(|a| {
            let authority = a.as_str();
            !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost")
        })
        || !uri.path().as_str().starts_with('/')
    {
        return None;
    }
    let decoded = uri.path().decode().to_string().ok()?;
    let name = if cfg!(windows) {
        decoded.strip_prefix('/')?
    } else {
        decoded.as_ref()
    };
    let path = Path::new(name);
    (path.is_absolute() && !network_path(name) && !name.contains('\0')).then(|| path.to_owned())
}

fn network_path(name: &str) -> bool {
    matches!(name.as_bytes(), [b'/' | b'\\', b'/' | b'\\', ..])
}

fn has_scheme(name: &str) -> bool {
    name.split_once(':').is_some_and(|(scheme, _)| {
        let mut bytes = scheme.bytes();
        bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
            && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    })
}

fn is_bib(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bib"))
}

fn bibliography_path(parent: &Path, name: &str, implicit: bool) -> Option<PathBuf> {
    if name.is_empty() || network_path(name) || name.contains(['\0', '\r', '\n']) {
        return None;
    }
    let native = Path::new(name);
    let mut path = if cfg!(windows) && native.is_absolute() {
        native.to_owned()
    } else if has_scheme(name) {
        file_path(&name.parse::<Uri>().ok()?)?
    } else {
        parent.join(native)
    };
    if implicit && path.extension().is_none() && path != parent {
        path.set_extension("bib");
    }
    is_bib(&path).then_some(path)
}

fn lookup(path: &Path, citekey: &str) -> Option<Location> {
    let canonical = fs::canonicalize(path).ok()?;
    // canonicalize returns verbatim drive paths on Windows; file URIs need an
    // ordinary absolute drive path, not the device namespace prefix.
    let name = canonical.to_str()?;
    #[cfg(windows)]
    let name = name.strip_prefix(r"\\?\").unwrap_or(name);
    let target = Path::new(name);
    if !target.is_absolute()
        || network_path(name)
        || !is_bib(target)
        || !fs::metadata(&canonical).ok()?.is_file()
    {
        return None;
    }
    let mut file = File::open(&canonical).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    let key = bib_key_span(&text, citekey)?;
    let before = &text[..key.start];
    let line = before.bytes().filter(|&b| b == b'\n').count() as u32;
    let start = before.rsplit('\n').next()?.encode_utf16().count() as u32;
    let end = start + text[key].encode_utf16().count() as u32;
    Some(Location::new(
        Uri::from_file_path(target)?,
        LspRange::new(Position::new(line, start), Position::new(line, end)),
    ))
}

fn escaped(text: &str, at: usize) -> bool {
    text.as_bytes()[..at]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count()
        % 2
        == 1
}

fn line(text: &str) -> (&str, &str) {
    text.split_once('\n').unwrap_or((text, ""))
}

fn latex_paths(text: &str, add: &mut impl FnMut(&str, bool)) {
    let mask = parser::masked(text, Syntax::Latex);
    let mut consumed = 0;
    for (at, tail) in text.match_indices('\\') {
        if at < consumed || mask[at] || escaped(text, at) {
            continue;
        }
        let rest = &text[at + tail.len()..];
        if let Some(comment) = rest.strip_prefix("begin{comment}") {
            consumed = comment.find("\\end{comment}").map_or(text.len(), |end| {
                text.len() - comment.len() + end + "\\end{comment}".len()
            });
            continue;
        }
        let end = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
        let implicit = match &rest[..end] {
            "bibliography" => true,
            "addbibresource" => false,
            _ => continue,
        };
        let mut rest = latex_space(&rest[end..]);
        if !implicit && let Some(options) = rest.strip_prefix('[') {
            let Some(end) = latex_group(options, b']') else {
                continue;
            };
            rest = latex_space(&options[end + 1..]);
        }
        let Some(arg) = rest.strip_prefix('{') else {
            continue;
        };
        let Some(end) = latex_group(arg, b'}') else {
            continue;
        };
        consumed = text.len() - arg.len() + end + 1;
        let arg = &arg[..end];
        if implicit {
            let mut list = arg;
            loop {
                let comma = latex_group(list, b',');
                let item = &list[..comma.unwrap_or(list.len())];
                if let Some(name) = latex_literal(item) {
                    add(name.trim(), true);
                }
                let Some(comma) = comma else { break };
                list = &list[comma + 1..];
            }
        } else if let Some(name) = latex_literal(arg) {
            add(name.trim(), false);
        }
    }
}

fn latex_space(mut rest: &str) -> &str {
    loop {
        rest = rest.trim_start();
        if !rest.starts_with('%') {
            return rest;
        }
        rest = line(rest).1;
    }
}

fn latex_group(text: &str, close: u8) -> Option<usize> {
    let mut braces = 0;
    let mut brackets = 0;
    let mut p = 0;
    let bytes = text.as_bytes();
    while let Some(&b) = bytes.get(p) {
        match b {
            b'\\' => p += 1,
            b'%' => p += bytes[p..].iter().position(|&b| b == b'\n')?,
            b'{' => braces += 1,
            b'}' if braces > 0 => braces -= 1,
            b'[' if close == b']' && braces == 0 => brackets += 1,
            b']' if close == b']' && braces == 0 && brackets > 0 => brackets -= 1,
            b if b == close && braces == 0 => return Some(p),
            _ => {}
        }
        p += 1;
    }
    None
}

fn latex_literal(mut text: &str) -> Option<Cow<'_, str>> {
    let mut decoded = String::new();
    while let Some(at) = text.find(['%', '\\', '{', '}']) {
        decoded.push_str(&text[..at]);
        let (marker, rest) = text[at..].split_at(1);
        text = match marker {
            "%" => line(rest).1.trim_start(),
            "\\" => {
                let ch = rest.chars().next()?;
                if !matches!(ch, '%' | '#' | '&' | '_' | '$' | '{' | '}' | ' ') {
                    return None; // TeX macros are not literal filenames.
                }
                decoded.push(ch);
                &rest[1..]
            }
            _ => return None,
        };
    }
    if decoded.is_empty() {
        Some(Cow::Borrowed(text))
    } else {
        decoded.push_str(text);
        Some(Cow::Owned(decoded))
    }
}

fn typst_paths(text: &str, add: &mut impl FnMut(&str, bool)) {
    let name = "#bibliography";
    if !text.contains(name) {
        return;
    }
    // The citation mask covers an entire Typst expression, including its '#'.
    // Probe its preceding context without changing the call or unmasking its
    // contents. A probe in a comment, raw span or enclosing code stays masked.
    let mut probes = String::with_capacity(text.len());
    let mut candidates = Vec::new();
    let mut copied = 0;
    for (at, _) in text.match_indices(name) {
        let args = &text[at + name.len()..];
        if escaped(text, at) || !args.trim_start().starts_with('(') {
            continue;
        }
        probes.push_str(&text[copied..at]);
        candidates.push((probes.len(), args));
        probes.push(' ');
        copied = at;
    }
    if candidates.is_empty() {
        return;
    }
    probes.push_str(&text[copied..]);
    let mask = parser::masked(&probes, Syntax::Typst);
    for (probe, args) in candidates {
        if !mask[probe]
            && let Some(paths) = typst_argument(args.trim_start())
        {
            for path in paths {
                add(&path, false);
            }
        }
    }
}

fn typst_argument(args: &str) -> Option<Vec<Cow<'_, str>>> {
    let rest = typst_space(args.strip_prefix('(')?);
    let (paths, rest) = if let Some(input) = rest.strip_prefix('(') {
        literal_list(input, ')', Quoting::Typst)?
    } else if let Some(input) = rest.strip_prefix('[') {
        literal_list(input, ']', Quoting::Typst)?
    } else {
        let (path, rest) = quoted(rest, Quoting::Typst)?;
        (vec![path], rest)
    };
    // The first argument must be a literal, not part of a computed value.
    typst_space(rest).starts_with([',', ')']).then_some(paths)
}

fn typst_space(mut rest: &str) -> &str {
    loop {
        rest = rest.trim_start();
        if rest.starts_with("//") {
            rest = line(rest).1;
        } else if let Some(block) = rest.strip_prefix("/*") {
            let mut depth = 1;
            rest = block;
            while depth > 0 {
                let Some(at) = rest.find(['/', '*']) else {
                    return "";
                };
                rest = &rest[at..];
                if let Some(tail) = rest.strip_prefix("/*") {
                    depth += 1;
                    rest = tail;
                } else if let Some(tail) = rest.strip_prefix("*/") {
                    depth -= 1;
                    rest = tail;
                } else {
                    rest = &rest[1..];
                }
            }
        } else {
            return rest;
        }
    }
}

fn markdown_paths(text: &str, add: &mut impl FnMut(&str, bool)) {
    let (opening, body) = line(text.strip_prefix('\u{feff}').unwrap_or(text));
    if opening.trim_end() != "---" {
        return;
    }
    let Some(end) = body
        .split_inclusive('\n')
        .scan(0, |offset, line| {
            let at = *offset;
            *offset += line.len();
            Some((at, line))
        })
        .find_map(|(at, line)| matches!(line.trim_end(), "---" | "...").then_some(at))
    else {
        return;
    };
    let mut body = &body[..end];
    while !body.is_empty() {
        let field_and_rest = body;
        let (field, next) = line(body);
        body = next;
        let Some((key, value)) = field.split_once(':') else {
            continue;
        };
        if !matches!(
            key.trim_end(),
            "bibliography" | "'bibliography'" | "\"bibliography\""
        ) {
            continue;
        }
        let value = value.trim_start();
        if let Some(flow) = value.strip_prefix('[') {
            let input = &field_and_rest[field.len() - flow.len()..];
            if let Some((paths, rest)) = literal_list(input, ']', Quoting::Yaml)
                && yaml_eol(line(rest).0)
            {
                for path in paths {
                    add(&path, false);
                }
                body = line(rest).1;
            }
        } else if yaml_eol(value) {
            let mut indent = None;
            while !body.is_empty() {
                let (item, next) = line(body);
                let value = item.trim_start_matches(' ');
                if yaml_eol(value) {
                    body = next;
                    continue;
                }
                let spaces = item.len() - value.len();
                let Some(value) = value
                    .strip_prefix('-')
                    .filter(|v| v.starts_with(char::is_whitespace))
                else {
                    break;
                };
                if *indent.get_or_insert(spaces) != spaces {
                    break;
                }
                body = next;
                if let Some(path) = yaml_line_value(value.trim_start()) {
                    add(&path, false);
                }
            }
        } else if let Some(path) = yaml_line_value(value) {
            add(&path, false);
        }
    }
}

fn yaml_eol(text: &str) -> bool {
    let text = text.trim_start();
    text.is_empty() || text.starts_with('#')
}

fn yaml_line_value(text: &str) -> Option<Cow<'_, str>> {
    let (path, rest) = yaml_value(text, false)?;
    yaml_eol(rest).then_some(path)
}

fn yaml_value(text: &str, in_list: bool) -> Option<(Cow<'_, str>, &str)> {
    if text.starts_with(['\'', '"']) {
        return quoted(text, Quoting::Yaml);
    }
    if text.starts_with(['#', '[', '{', '|', '>', '*', '&', '!', '@', '`', '?']) {
        return None;
    }
    let end = text
        .char_indices()
        .find_map(|(i, ch)| {
            (ch == '\n'
                || (in_list && matches!(ch, ',' | ']'))
                || (ch == '#' && text[..i].ends_with(char::is_whitespace)))
            .then_some(i)
        })
        .unwrap_or(text.len());
    let (path, rest) = text.split_at(end);
    let path = path.trim_end();
    (!path.is_empty() && !path.contains(": ") && !path.contains(":\t"))
        .then_some((path.into(), rest))
}

#[derive(Clone, Copy)]
enum Quoting {
    Typst,
    Yaml,
}

fn literal_list(mut rest: &str, close: char, style: Quoting) -> Option<(Vec<Cow<'_, str>>, &str)> {
    let space = |text| match style {
        Quoting::Typst => typst_space(text),
        Quoting::Yaml => yaml_space(text),
    };
    let mut paths = Vec::new();
    loop {
        rest = space(rest);
        if let Some(end) = rest.strip_prefix(close) {
            return Some((paths, end));
        }
        let (path, tail) = match style {
            Quoting::Typst => quoted(rest, style),
            Quoting::Yaml => yaml_value(rest, true),
        }?;
        paths.push(path);
        let tail = space(tail);
        if let Some(end) = tail.strip_prefix(close) {
            return Some((paths, end));
        }
        rest = tail.strip_prefix(',')?;
    }
}

fn yaml_space(mut rest: &str) -> &str {
    loop {
        rest = rest.trim_start();
        if !rest.starts_with('#') {
            return rest;
        }
        rest = line(rest).1;
    }
}

fn quoted(text: &str, style: Quoting) -> Option<(Cow<'_, str>, &str)> {
    let single = matches!(style, Quoting::Yaml) && text.starts_with('\'');
    let mut rest = text.strip_prefix(if single { '\'' } else { '"' })?;
    let mut decoded = None::<String>;
    loop {
        let at = if single {
            rest.find(['\'', '\n'])?
        } else {
            rest.find(['"', '\\', '\n'])?
        };
        let (chunk, tail) = rest.split_at(at);
        let (ch, next) = match tail.as_bytes()[0] {
            b'\n' => return None,
            b'\'' if tail.starts_with("''") => ('\'', &tail[2..]),
            b'\\' => unescape(&tail[1..], style)?,
            _ => {
                let path = if let Some(mut out) = decoded {
                    out.push_str(chunk);
                    Cow::Owned(out)
                } else {
                    Cow::Borrowed(chunk)
                };
                return Some((path, &tail[1..]));
            }
        };
        let out = decoded.get_or_insert_with(String::new);
        out.push_str(chunk);
        out.push(ch);
        rest = next;
    }
}

fn unescape(text: &str, style: Quoting) -> Option<(char, &str)> {
    let (head, rest) = text.split_at_checked(1)?;
    let yaml = matches!(style, Quoting::Yaml);
    let ch = match head {
        "\\" => '\\',
        "\"" => '"',
        "/" if yaml => '/',
        "n" => '\n',
        "r" => '\r',
        "t" => '\t',
        " " if yaml => ' ',
        "u" if !yaml => {
            let (digits, rest) = rest.strip_prefix('{')?.split_once('}')?;
            return Some((char::from_u32(u32::from_str_radix(digits, 16).ok()?)?, rest));
        }
        "x" | "u" | "U" if yaml => {
            let width = match head {
                "x" => 2,
                "u" => 4,
                _ => 8,
            };
            let (digits, rest) = rest.split_at_checked(width)?;
            return Some((char::from_u32(u32::from_str_radix(digits, 16).ok()?)?, rest));
        }
        _ => return None,
    };
    Some((ch, rest))
}

fn bib_key_span(text: &str, citekey: &str) -> Option<Range<usize>> {
    let mut rest = text;
    while let Some(at) = rest.find(['@', '%']) {
        if rest.as_bytes()[at] == b'%' {
            rest = line(&rest[at..]).1;
            continue;
        }
        rest = &rest[at + 1..];
        let Some((kind, tail)) = bib_ident(bib_space(rest)) else {
            continue;
        };
        let tail = bib_space(tail);
        let comment = kind.eq_ignore_ascii_case("comment");
        let (body, close) = if let Some(body) = tail.strip_prefix('{') {
            (body, b'}')
        } else if let Some(body) = tail.strip_prefix('(') {
            (body, b')')
        } else {
            if comment {
                rest = line(rest).1;
            }
            continue;
        };
        let Some(end) = bib_group_end(body, close, !comment) else {
            // After an unterminated group, only restart at a later line's
            // leading entry marker, not at inline '@' in the broken value.
            rest = body
                .match_indices('\n')
                .map(|(at, _)| &body[at + 1..])
                .find(|next| line(next).0.trim_start().starts_with('@'))
                .unwrap_or("");
            continue;
        };
        rest = &body[end + 1..];
        if comment || kind.eq_ignore_ascii_case("preamble") || kind.eq_ignore_ascii_case("string") {
            continue;
        }
        let start = text.len() - body.len();
        let body = bib_space(&body[..end]);
        if let Some(tail) = body.strip_prefix(citekey)
            && let Some(fields) = bib_space(tail).strip_prefix(',')
            && !citekey.is_empty()
            && bib_fields(fields)
        {
            let start = start + end - body.len();
            return Some(start..start + citekey.len());
        }
    }
    None
}

fn bib_space(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        if !text.starts_with('%') {
            return text;
        }
        text = line(text).1;
    }
}

fn bib_ident(text: &str) -> Option<(&str, &str)> {
    if !text.as_bytes().first()?.is_ascii_alphabetic() {
        return None;
    }
    let end = text
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.'))
        .count();
    Some(text.split_at(end))
}

fn bib_fields(mut text: &str) -> bool {
    loop {
        text = bib_space(text);
        if text.is_empty() {
            return true;
        }
        let Some((_, tail)) = bib_ident(text) else {
            return false;
        };
        let Some(mut value) = bib_space(tail).strip_prefix('=') else {
            return false;
        };
        loop {
            value = bib_space(value);
            value = if let Some(body) = value.strip_prefix('{') {
                let Some(end) = bib_group_end(body, b'}', false) else {
                    return false;
                };
                &body[end + 1..]
            } else if let Some(body) = value.strip_prefix('"') {
                let Some(end) = bib_group_end(body, b'"', false) else {
                    return false;
                };
                &body[end + 1..]
            } else if let Some((_, tail)) = bib_ident(value) {
                tail
            } else {
                let digits = value.bytes().take_while(u8::is_ascii_digit).count();
                if digits == 0 {
                    return false;
                }
                &value[digits..]
            };
            value = bib_space(value);
            if let Some(tail) = value.strip_prefix('#') {
                value = tail;
            } else {
                break;
            }
        }
        if value.is_empty() {
            return true;
        }
        let Some(tail) = value.strip_prefix(',') else {
            return false;
        };
        text = tail;
    }
}

fn bib_group_end(text: &str, close: u8, entry: bool) -> Option<usize> {
    let mut braces = 0;
    let mut parens = 0;
    let mut quoted = false;
    let mut p = 0;
    let bytes = text.as_bytes();
    while let Some(&b) = bytes.get(p) {
        match b {
            b'\\' => p += 1,
            b'{' => braces += 1,
            b'}' if braces > 0 => braces -= 1,
            b'"' if entry && braces == 0 => quoted = !quoted,
            b'%' if entry && braces == 0 && !quoted => {
                p += bytes[p..].iter().position(|&b| b == b'\n')?;
            }
            b'(' if close == b')' && !entry && braces == 0 => parens += 1,
            b')' if parens > 0 && braces == 0 => parens -= 1,
            b if b == close && braces == 0 && !quoted => return Some(p),
            _ => {}
        }
        p += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span<'a>(text: &'a str, key: &str) -> Option<&'a str> {
        bib_key_span(text, key).map(|range| &text[range])
    }

    #[test]
    fn only_actual_entries_define_keys() {
        let text = r#"
% @misc{line-comment,}
@CoMmEnT{ A comment with @book{brace-comment, title={x}} }
@comment( nested (ignored) @misc{paren-comment,} )
@string{alias = "@article{macro,}"}
@preamble("@article{preamble,}")
@book{outer,
  title = {nested \{escape\} @misc{in-braces,}},
  note = "quoted {an "inner quote"} @misc{in-quotes,}",
}
@article{invalid-fields, text without assignment}
@misc(Actual, title = "a )" # {b} # alias, year = 2026)
"#;
        for key in [
            "line-comment",
            "brace-comment",
            "paren-comment",
            "macro",
            "preamble",
            "in-braces",
            "in-quotes",
            "invalid-fields",
            "actual",
            "Act",
        ] {
            assert_eq!(span(text, key), None, "{key}");
        }
        assert_eq!(span(text, "outer"), Some("outer"));
        assert_eq!(span(text, "Actual"), Some("Actual"));
    }

    #[test]
    fn resumes_after_an_unterminated_record() {
        let text = "@misc{broken, note = {unterminated @misc{not-an-entry,}\r\n  @misc(real, title={valid})\r\n";
        assert_eq!(span(text, "broken"), None);
        assert_eq!(span(text, "not-an-entry"), None);
        assert_eq!(span(text, "real"), Some("real"));
    }

    fn names(text: &str, syntax: Syntax) -> Vec<(String, bool)> {
        let mut names = Vec::new();
        let mut add = |name: &str, implicit| names.push((name.to_owned(), implicit));
        match syntax {
            Syntax::Latex => latex_paths(text, &mut add),
            Syntax::Typst => typst_paths(text, &mut add),
            Syntax::Markdown => markdown_paths(text, &mut add),
        }
        names
    }

    #[test]
    fn reads_literal_latex_paths_in_order() {
        let text = r#"
% \bibliography{commented}
\verb|\addbibresource{verbatim.bib}|
\begin{comment}
\bibliography{comment-env}
\end{comment}
\\bibliography{escaped}
\bibliography{first, \jobname, % ignored,also ignored
  nested/ångström collection.bib}
\addbibresource[location={a]b}, format=bibtex]{path/with\#hash\%100.bib}
\addbibresource{\jobname.bib}
"#;
        assert_eq!(
            names(text, Syntax::Latex),
            [
                ("first".to_owned(), true),
                ("nested/ångström collection.bib".to_owned(), true),
                ("path/with#hash%100.bib".to_owned(), false),
            ]
        );
    }

    #[test]
    fn typst_ignores_comments_raw_spans_and_code_context() {
        let text = r#"
// #bibliography("comment.bib")
/* nested /* #bibliography("comment.bib") */ comment */
`#bibliography("raw.bib")`
\#bibliography("escaped.bib")
#let fake = [#bibliography("code.bib")]
#example({ #bibliography("nested-code.bib") })
#bibliography("computed.bib" + "no")
#bibliography(("nested/caf\u{e9}.bib", /* ignored */ "two.bib"), title: "not.bib")
#bibliography(["three.bib", "four.bib"])
#bibliography("five.bib")
"#;
        assert_eq!(
            names(text, Syntax::Typst),
            [
                ("nested/café.bib".to_owned(), false),
                ("two.bib".to_owned(), false),
                ("three.bib".to_owned(), false),
                ("four.bib".to_owned(), false),
                ("five.bib".to_owned(), false),
            ]
        );
    }

    #[test]
    fn yaml_only_reads_top_level_frontmatter_values() {
        let flow = "\u{feff}---\r\ntitle: bibliography: ignored.bib\r\nextra:\r\n  bibliography: nested.bib\r\n# bibliography: commented.bib\r\nbibliography: [\"a, b.bib\", # ignored\r\n 'O''Brien.bib', nested/plain # literal comment\r\n ]\r\n...\r\nbibliography: outside.bib\r\n";
        assert_eq!(
            names(flow, Syntax::Markdown),
            [
                ("a, b.bib".to_owned(), false),
                ("O'Brien.bib".to_owned(), false),
                ("nested/plain".to_owned(), false),
            ]
        );
        let block = "---\n'bibliography':\n  - \"sub/caf\\u00e9 notes.bib\" # comment\n  - papers#archive.bib\ntitle:\n  - ignored.bib\n---\n";
        assert_eq!(
            names(block, Syntax::Markdown),
            [
                ("sub/café notes.bib".to_owned(), false),
                ("papers#archive.bib".to_owned(), false),
            ]
        );
        assert_eq!(
            names(
                "---\nbibliography: folder/paper notes.bib\n---",
                Syntax::Markdown
            ),
            [("folder/paper notes.bib".to_owned(), false),]
        );
        assert!(
            names(
                "```yaml\n---\nbibliography: code.bib\n---\n```",
                Syntax::Markdown
            )
            .is_empty()
        );
        assert!(names("---\nbibliography: unterminated.bib", Syntax::Markdown).is_empty());
    }

    #[tokio::test]
    async fn falls_through_to_first_valid_file_and_returns_utf16_key_range() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("café notes")).unwrap();
        fs::create_dir(root.path().join("directory.bib")).unwrap();
        fs::write(
            root.path().join("malformed.bib"),
            "@book{𐐀é:1, title={missing closer",
        )
        .unwrap();
        fs::write(root.path().join("invalid-utf8.bib"), [0xff]).unwrap();
        fs::write(root.path().join("ignored.txt"), "@book{𐐀é:1,}").unwrap();
        fs::write(root.path().join("last.bib"), "@book{𐐀é:1,}").unwrap();
        let target = root.path().join("café notes/with #[]%20.bib");
        fs::write(
            &target,
            "% fake @book{𐐀é:1,}\r\n@book{other, title={😀}} @book( 𐐀é:1, title={ok})\r\n",
        )
        .unwrap();
        let document = Uri::from_file_path(root.path().join("draft #%.md")).unwrap();
        let source = "---\nbibliography: [missing.bib, directory.bib, malformed.bib, invalid-utf8.bib, ignored.txt, 'café notes/with #[]%20.bib', last.bib]\n---";
        let hit = definition(&document, source, Syntax::Markdown, "𐐀é:1")
            .await
            .unwrap();
        assert_eq!(
            fs::canonicalize(file_path(&hit.uri).unwrap()).unwrap(),
            fs::canonicalize(target).unwrap()
        );
        for escape in ["%23", "%5B", "%5D", "%2520", "%C3%A9"] {
            assert!(hit.uri.as_str().contains(escape));
        }
        assert_eq!(
            hit.range,
            LspRange::new(Position::new(1, 32), Position::new(1, 37))
        );
    }

    #[tokio::test]
    async fn accepts_local_file_uri_but_not_remote_or_non_file_references() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("x #.bib");
        fs::write(&target, "@book{key,}").unwrap();
        let target_uri = Uri::from_file_path(&target).unwrap();
        let document_path = root.path().join("draft.typ");
        let document = Uri::from_file_path(document_path).unwrap();
        let remote = format!("file://example.test{}", target_uri.path().as_str());
        let invalid = format!("{}#fragment", target_uri.as_str());
        let source = format!(
            "#bibliography(({remote:?}, \"//example.test/x.bib\", \"https://example.test/z.bib\", {invalid:?}))"
        );
        assert!(
            definition(&document, &source, Syntax::Typst, "key")
                .await
                .is_none()
        );
        let source = format!("#bibliography({:?})", target_uri.as_str());
        assert!(
            definition(&document, &source, Syntax::Typst, "key")
                .await
                .is_some()
        );
        let remote_document = format!("file://example.test{}", document.path().as_str())
            .parse()
            .unwrap();
        assert!(
            definition(&remote_document, &source, Syntax::Typst, "key")
                .await
                .is_none()
        );
        let virtual_document = "untitled:notes.typ".parse().unwrap();
        assert!(
            definition(&virtual_document, &source, Syntax::Typst, "key")
                .await
                .is_none()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn implicit_latex_extension_resolves_to_the_canonical_file() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("refs ?#;.bib");
        fs::write(&path, "@misc{key,}").unwrap();
        symlink(&path, root.path().join("alias.bib")).unwrap();
        fs::write(root.path().join("later.bib"), "@misc{key,}").unwrap();
        let document = Uri::from_file_path(root.path().join("draft.tex")).unwrap();
        let location = definition(
            &document,
            r"\bibliography{alias,later}",
            Syntax::Latex,
            "key",
        )
        .await
        .unwrap();
        let canonical = fs::canonicalize(path).unwrap();
        assert_eq!(file_path(&location.uri), Some(canonical));
        assert!(location.uri.as_str().contains("%3F%23%3B"));
        assert_eq!(
            location.range,
            LspRange::new(Position::new(0, 6), Position::new(0, 9))
        );
    }
}
