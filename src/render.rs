use std::fmt::Write;

use crate::index::{Annotation, Item};
use crate::parser::Syntax;

// Zotero metadata is untrusted. Escape Markdown syntax and HTML delimiters rather
// than passing through links, HTML, images, or editor command URIs.
fn escape(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => result.push_str("&amp;"),
            '<' => result.push_str("&lt;"),
            '>' => result.push_str("&gt;"),
            '\\' | '`' | '*' | '_' | '{' | '}' | '[' | ']' | '(' | ')' | '#' | '+' | '-' | '.'
            | '!' | '|' | '~' => {
                result.push('\\');
                result.push(ch);
            }
            '\r' => {}
            c if c.is_control() && c != '\n' && c != '\t' => {}
            c => result.push(c),
        }
    }
    result
}

fn inline(text: &str) -> String {
    escape(&text.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn field(output: &mut String, label: &str, value: &str) {
    if !value.trim().is_empty() {
        output.push_str(&format!("**{label}:** {}\n\n", inline(value)));
    }
}

fn excerpt(text: &str, limit: usize) -> String {
    if let Some((end, _)) = text.char_indices().nth(limit) {
        format!("{}…", inline(&text[..end]))
    } else {
        inline(text)
    }
}

pub(crate) fn hover(item: &Item, annotation: Option<&Annotation>, pdf: Option<&str>) -> String {
    let mut output = String::new();
    if !item.title.trim().is_empty() {
        output.push_str(&format!("**{}**\n\n", inline(&item.title)));
    }
    field(&mut output, "Authors", &item.authors);
    field(&mut output, "Year", &item.year);
    field(&mut output, "Source", &item.source);
    if !item.tags.is_empty() {
        field(&mut output, "Tags", &item.tags.join(", "));
    }
    const MAX_PROPERTIES: usize = 6;
    for (i, (key, value)) in item.properties.iter().take(MAX_PROPERTIES).enumerate() {
        if i > 0 {
            output.push_str(" · ");
        }
        write!(output, "**{}:** {}", excerpt(key, 48), excerpt(value, 120)).unwrap();
    }
    if item.properties.len() > MAX_PROPERTIES {
        write!(output, " · +{}", item.properties.len() - MAX_PROPERTIES).unwrap();
    }
    if !item.properties.is_empty() {
        output.push_str("\n\n");
    }
    if !item.abstract_note.trim().is_empty() {
        output.push_str(&excerpt(&item.abstract_note, 200));
        output.push_str("\n\n");
    }
    write!(
        output,
        "**Notes:** {} · **Annotations:** {}\n\n",
        item.note_count,
        item.annotations.len()
    )
    .unwrap();
    output.push_str(&format!("[View in Zotero]({})", item.select_uri()));
    if let Some(uri) = pdf {
        output.push_str(&format!(" · [Open PDF]({uri})"));
    }
    if let Some(annotation) = annotation {
        output.push_str("\n\n---\n\n");
        output.push_str(&self::annotation(annotation));
    }
    output
}

pub(crate) fn annotation(annotation: &Annotation) -> String {
    let mut output = String::new();
    if !annotation.text.trim().is_empty() {
        for line in annotation.text.lines() {
            output.push_str("> ");
            output.push_str(&escape(line));
            output.push('\n');
        }
    }
    if !annotation.comment.trim().is_empty() {
        if !output.is_empty() {
            output.push_str(">\n");
        }
        for line in annotation.comment.lines() {
            output.push_str("> ");
            output.push_str(&escape(line));
            output.push('\n');
        }
    }
    let label = if annotation.page_label.trim().is_empty() {
        "Open PDF".to_owned()
    } else {
        format!("Page {}", inline(&annotation.page_label))
    };
    if !output.is_empty() {
        output.push_str(">\n");
    }
    write!(output, "> [{label}]({})", annotation.pdf_uri()).unwrap();
    output
}

pub(crate) fn annotations(annotations: &[Annotation]) -> String {
    annotations
        .iter()
        .map(annotation)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn latex_text(text: &str) -> String {
    let mut output = String::new();
    for ch in text.chars() {
        match ch {
            '\\' => output.push_str("\\textbackslash{}"),
            '{' => output.push_str("\\{"),
            '}' => output.push_str("\\}"),
            '$' => output.push_str("\\$"),
            '&' => output.push_str("\\&"),
            '#' => output.push_str("\\#"),
            '%' => output.push_str("\\%"),
            '_' => output.push_str("\\_"),
            '^' => output.push_str("\\textasciicircum{}"),
            '~' => output.push_str("\\textasciitilde{}"),
            '<' => output.push_str("\\textless{}"),
            '>' => output.push_str("\\textgreater{}"),
            '\n' => output.push_str("\\\\\n"),
            '\r' => {}
            c if c.is_control() && c != '\t' => {}
            c => output.push(c),
        }
    }
    output
}

fn typst_text(text: &str) -> String {
    let mut output = String::new();
    for ch in text.chars() {
        match ch {
            '\\' | '#' | '@' | '$' | '[' | ']' | '<' | '>' | '`' | '*' | '_' | '~' | '=' | '-'
            | '+' | '/' => {
                output.push('\\');
                output.push(ch);
            }
            '\r' => {}
            c if c.is_control() && c != '\n' && c != '\t' => {}
            c => output.push(c),
        }
    }
    output
}

pub(crate) fn annotation_edit(annotations: &[Annotation], syntax: Syntax) -> String {
    if syntax == Syntax::Markdown {
        return self::annotations(annotations);
    }
    let mut blocks = Vec::new();
    for annotation in annotations {
        let mut parts = Vec::new();
        let escape: fn(&str) -> String = match syntax {
            Syntax::Latex => latex_text,
            Syntax::Typst => typst_text,
            Syntax::Markdown => unreachable!(),
        };
        if !annotation.text.trim().is_empty() {
            parts.push(escape(&annotation.text));
        }
        if !annotation.comment.trim().is_empty() {
            parts.push(escape(&annotation.comment));
        }
        let label = if annotation.page_label.trim().is_empty() {
            "Open PDF".to_owned()
        } else {
            format!("Page {}", escape(&annotation.page_label))
        };
        let uri = annotation.pdf_uri();
        parts.push(match syntax {
            Syntax::Latex => format!("{label}: \\texttt{{{}}}", latex_text(&uri)),
            Syntax::Typst => format!("#link(\"{uri}\")[{label}]"),
            Syntax::Markdown => unreachable!(),
        });
        blocks.push(match syntax {
            Syntax::Latex => format!("\\begin{{quote}}\n{}\n\\end{{quote}}", parts.join("\n\n")),
            Syntax::Typst => format!("#quote(block: true)[\n{}\n]", parts.join("\n\n")),
            Syntax::Markdown => unreachable!(),
        });
    }
    blocks.join("\n\n")
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Index, Record};
    use serde_json::json;

    #[test]
    fn escapes_untrusted_content_and_links_to_physical_page() {
        let records: Vec<Record> = vec![
            json!({"key":"ITEM0001", "itemType":"book", "title":"<img src=x> [click](command:evil)", "extra":"State: **bad**"}),
            json!({"key":"PDF00001", "itemType":"attachment", "parentItem":"ITEM0001", "contentType":"application/pdf"}),
            json!({"key":"ANNO0001", "itemType":"annotation", "parentItem":"PDF00001", "annotationText":"![x](command:evil)\n<script>x</script>", "annotationComment":"[unsafe](command:evil)", "annotationPageLabel":"iv", "annotationPosition":{"pageIndex":3}}),
        ].into_iter().map(|v| serde_json::from_value(v).unwrap()).collect();
        let index = Index::new(&records);
        let item = index.find("ITEM0001").unwrap();
        let card = hover(item, Some(&item.annotations[0]), item.pdf_uri().as_deref());
        assert!(card.contains("**State:** \\*\\*bad\\*\\*"));
        assert!(!card.contains("<img"));
        assert!(!card.contains("<script>"));
        assert!(!card.contains("[unsafe](command:evil)"));
        assert!(card.contains("&lt;script&gt;"));
        assert!(card.contains(
            "[Page iv](zotero://open-pdf/library/items/PDF00001?page=4&annotation=ANNO0001)"
        ));
        assert_eq!(
            annotations(&item.annotations),
            annotation(&item.annotations[0])
        );
        let latex = annotation_edit(&item.annotations, Syntax::Latex);
        assert!(latex.contains("\\begin{quote}"));
        assert!(latex.contains(
            "\\texttt{zotero://open-pdf/library/items/PDF00001?page=4\\&annotation=ANNO0001}"
        ));
        assert!(!latex.contains("\\begin{script}"));
        let typst = annotation_edit(&item.annotations, Syntax::Typst);
        assert!(typst.contains("#quote(block: true)["));
        assert!(typst.contains("#link(\"zotero://open-pdf/library/items/PDF00001?page=4&annotation=ANNO0001\")[Page iv]"));
        assert_eq!(
            annotation_edit(&item.annotations, Syntax::Markdown),
            annotation(&item.annotations[0])
        );
    }

    #[test]
    fn bounds_property_previews_and_links_without_guessing_printed_pages() {
        let extra = format!(
            "简评: {}\nA: 1\nB: 2\nC: 3\nD: 4\nE: 5\nF: omitted",
            "好".repeat(150)
        );
        let records: Vec<Record> = [
            json!({"key":"PAPER001","itemType":"book","extra":extra}),
            json!({"key":"PDF00001","itemType":"attachment","parentItem":"PAPER001","contentType":"application/pdf"}),
            json!({"key":"ANNO0001","itemType":"annotation","parentItem":"PDF00001","annotationPageLabel":"55","annotationPosition":"broken"}),
        ].into_iter().map(|v| serde_json::from_value(v).unwrap()).collect();
        let index = Index::new(&records);
        let item = index.find("PAPER001").unwrap();
        let card = hover(item, Some(&item.annotations[0]), item.pdf_uri().as_deref());
        assert!(card.contains('…') && card.contains(" · +1"));
        assert!(!card.contains("omitted"));
        assert!(
            card.contains(
                "[Page 55](zotero://open-pdf/library/items/PDF00001?annotation=ANNO0001)"
            )
        );
    }
}
