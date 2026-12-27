/// Only interpret the label. Values (including embedded colons) are opaque text.
#[derive(Default)]
pub(crate) struct Extra<'a> {
    pub citation_key: Option<&'a str>,
    pub properties: Vec<(String, String)>,
}

impl<'a> Extra<'a> {
    pub fn parse(text: &'a str) -> Self {
        let mut extra = Self::default();
        for line in text.trim_start_matches('\u{feff}').lines() {
            let Some((key, value)) = line.split_once([':', '：']) else {
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            if key.is_empty() || value.is_empty() {
                continue;
            }
            // Zotero accepts both human-readable and hyphenated CSL labels.
            let label: String = key
                .chars()
                .filter(|c| !c.is_ascii_whitespace() && !matches!(c, '-' | '_'))
                .map(|c| c.to_ascii_lowercase())
                .collect();
            if label == "citationkey" {
                extra.citation_key.get_or_insert(value);
            } else if !reserved(&label) {
                extra.properties.push((key.to_owned(), value.to_owned()));
            }
        }
        extra
    }
}

// Bibliographic identifiers, CSL variables, and Better BibTeX directives are
// not reading properties. Unknown labels retain their spelling and order.
fn reserved(label: &str) -> bool {
    // CSL 1.0.2, Appendix IV. Match whole normalized labels, never substrings.
    const CSL: &[&str] = &[
        "abstract",
        "annote",
        "archive",
        "archivecollection",
        "archivelocation",
        "archiveplace",
        "authority",
        "callnumber",
        "citationlabel",
        "collectiontitle",
        "containertitle",
        "containertitleshort",
        "dimensions",
        "division",
        "doi",
        "event",
        "eventtitle",
        "eventplace",
        "genre",
        "isbn",
        "issn",
        "jurisdiction",
        "keyword",
        "language",
        "license",
        "medium",
        "note",
        "originalpublisher",
        "originalpublisherplace",
        "originaltitle",
        "parttitle",
        "pmcid",
        "pmid",
        "publisher",
        "publisherplace",
        "references",
        "reviewedgenre",
        "reviewedtitle",
        "scale",
        "source",
        "status",
        "title",
        "titleshort",
        "url",
        "volumetitle",
        "yearsuffix",
        "chapternumber",
        "citationnumber",
        "collectionnumber",
        "edition",
        "firstreferencenotenumber",
        "issue",
        "locator",
        "number",
        "numberofpages",
        "numberofvolumes",
        "page",
        "pagefirst",
        "partnumber",
        "printingnumber",
        "section",
        "supplementnumber",
        "version",
        "volume",
        "accessed",
        "availabledate",
        "eventdate",
        "issued",
        "originaldate",
        "submitted",
        "author",
        "chair",
        "collectioneditor",
        "compiler",
        "composer",
        "containerauthor",
        "contributor",
        "curator",
        "director",
        "editor",
        "editorialdirector",
        "editortranslator",
        "executiveproducer",
        "guest",
        "host",
        "illustrator",
        "interviewer",
        "narrator",
        "organizer",
        "originalauthor",
        "performer",
        "producer",
        "recipient",
        "reviewedauthor",
        "scriptwriter",
        "seriescreator",
        "translator",
    ];
    matches!(
        label.split('.').next(),
        Some("tex" | "bibtex" | "biblatex" | "csl")
    ) || matches!(
        label,
        "http"
            | "https"
            | "arxiv"
            | "arxivid"
            | "lccn"
            | "oclc"
            | "jstor"
            | "adsbibcode"
            | "eprint"
            | "eprinttype"
            | "citationkeyalias"
            | "citationkeyaliases"
            | "citekey"
            | "type"
            | "itemtype"
            | "shorttitle"
    ) || CSL.contains(&label)
}

#[cfg(test)]
mod tests {
    use super::Extra;

    #[test]
    fn separates_citation_metadata_from_unstructured_reading_fields() {
        let extra = Extra::parse(concat!(
            "\u{feff} Citation KEY ：  A:2025 \r\nCitation Key: later\n",
            "DOI: 10.1/foo\narXiv: 1234\nPMCID: 3\noriginal-date: 1900\n",
            "Container Title: CSL\nTeX.ids: alias\nCitation Key Alias: x\n",
            "ignored\n:no label\nempty:\nhttps://example.org/\n",
            " 阅读阶段 ： 初读 \nReading Status: Revisit\n短评: a: b：c\n短评: 第二条"
        ));
        assert_eq!(extra.citation_key, Some("A:2025"));
        assert_eq!(
            extra.properties,
            [
                ("阅读阶段".into(), "初读".into()),
                ("Reading Status".into(), "Revisit".into()),
                ("短评".into(), "a: b：c".into()),
                ("短评".into(), "第二条".into())
            ]
        );
    }
}
