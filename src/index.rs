use std::collections::HashMap;

use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32String};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The `data` object in a Zotero Local API item, also used in the cache.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Record {
    pub key: String,
    pub version: i64,
    pub item_type: String,
    pub title: String,
    pub citation_key: String,
    pub extra: String,
    pub creators: Vec<Value>,
    pub date: String,
    pub publication_title: String,
    pub journal_abbreviation: String,
    pub proceedings_title: String,
    pub book_title: String,
    pub university: String,
    pub publisher: String,
    pub abstract_note: String,
    pub tags: Vec<Value>,
    pub parent_item: Value,
    pub content_type: String,
    pub link_mode: String,
    pub deleted: Value,
    pub annotation_text: String,
    pub annotation_comment: String,
    pub annotation_page_label: String,
    pub annotation_position: Value,
    #[serde(alias = "annotationSortIndex")]
    pub sort_index: String,
}

pub(crate) struct Item {
    pub(crate) key: String,
    pub(crate) citekey: String,
    pub(crate) title: String,
    pub(crate) authors: String,
    pub(crate) year: String,
    pub(crate) filter_text: String,
    pub(crate) annotations: Vec<Annotation>,
    pub(crate) source: String,
    pub(crate) tags: Vec<String>,
    pub(crate) properties: Vec<(String, String)>,
    pub(crate) abstract_note: String,
    pdf_key: Option<String>,
    search_text: Utf32String,
}

impl Item {
    pub(crate) fn select_uri(&self) -> String {
        format!("zotero://select/library/items/{}", self.key)
    }

    pub(crate) fn pdf_uri(&self) -> Option<String> {
        self.pdf_key
            .as_ref()
            .map(|key| format!("zotero://open-pdf/library/items/{key}"))
    }
}

pub(crate) struct Annotation {
    pub(crate) key: String,
    pub(crate) text: String,
    pub(crate) comment: String,
    pub(crate) page_label: String,
    pdf_key: String,
    page: Option<u64>,
    sort_index: String,
    search_text: Utf32String,
}

impl Annotation {
    pub(crate) fn pdf_uri(&self) -> Option<String> {
        let page = self.page?;
        Some(format!(
            "zotero://open-pdf/library/items/{}?page={page}&annotation={}",
            self.pdf_key, self.key
        ))
    }
}

pub(crate) struct Index {
    items: Vec<Item>,
    keys: HashMap<String, usize>,
    attachments: HashMap<String, usize>,
}

fn valid_key(key: &str) -> bool {
    key.len() == 8
        && key
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

fn is_deleted(record: &Record) -> bool {
    record.deleted == Value::Bool(true) || record.deleted.as_i64().is_some_and(|n| n != 0)
}

fn parent(record: &Record) -> Option<&str> {
    record.parent_item.as_str().filter(|key| valid_key(key))
}

fn physical_page(position: &Value) -> Option<u64> {
    let parsed;
    let value = if let Some(json) = position.as_str() {
        parsed = serde_json::from_str::<Value>(json).ok()?;
        &parsed
    } else {
        position
    };
    value.get("pageIndex")?.as_u64()?.checked_add(1)
}

fn author_string(creators: &[Value]) -> String {
    creators
        .iter()
        .filter_map(|creator| {
            let name = creator
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !name.is_empty() {
                return Some(name.to_owned());
            }
            let first = creator
                .get("firstName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let last = creator
                .get("lastName")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let name = [first, last]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            (!name.is_empty()).then_some(name)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn year(date: &str) -> String {
    date.as_bytes()
        .windows(4)
        .position(|w| w.iter().all(u8::is_ascii_digit))
        .map(|i| date[i..i + 4].to_owned())
        .unwrap_or_default()
}

fn extra_properties(extra: &str) -> Vec<(String, String)> {
    extra
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let (key, value) = (key.trim(), value.trim());
            (!key.is_empty() && !value.is_empty()).then(|| (key.to_owned(), value.to_owned()))
        })
        .collect()
}

fn pattern(query: &str) -> Pattern {
    Pattern::new(
        query.trim(),
        CaseMatching::Ignore,
        Normalization::Smart,
        AtomKind::Fuzzy,
    )
}

impl Index {
    pub(crate) fn new<'a>(records: impl IntoIterator<Item = &'a Record>) -> Self {
        let records: Vec<_> = records
            .into_iter()
            .filter(|r| valid_key(&r.key) && !is_deleted(r))
            .collect();
        let mut items: Vec<Item> = records
            .iter()
            .filter(|r| {
                !matches!(r.item_type.as_str(), "attachment" | "annotation" | "note")
                    && !r.item_type.is_empty()
            })
            .map(|r| {
                let properties = extra_properties(&r.extra);
                let citekey = if !r.citation_key.trim().is_empty() {
                    r.citation_key.trim()
                } else {
                    properties
                        .iter()
                        .find(|(key, _)| key.eq_ignore_ascii_case("citation key"))
                        .map(|(_, value)| value.as_str())
                        .unwrap_or(&r.key)
                }
                .to_owned();
                let authors = author_string(&r.creators);
                let year = year(&r.date);
                let tags: Vec<String> = r
                    .tags
                    .iter()
                    .filter_map(|tag| tag.get("tag").and_then(Value::as_str))
                    .filter(|tag| !tag.is_empty())
                    .map(str::to_owned)
                    .collect();
                let filter_text = format!(
                    "{} {} {} {} {} {}",
                    citekey,
                    r.key,
                    r.title,
                    authors,
                    year,
                    tags.join(" ")
                );
                let source = [
                    &r.publication_title,
                    &r.proceedings_title,
                    &r.book_title,
                    &r.journal_abbreviation,
                    &r.university,
                    &r.publisher,
                ]
                .into_iter()
                .find(|s| !s.trim().is_empty())
                .cloned()
                .unwrap_or_default();
                Item {
                    key: r.key.clone(),
                    citekey,
                    title: r.title.clone(),
                    authors,
                    year,
                    search_text: Utf32String::from(filter_text.as_str()),
                    filter_text,
                    annotations: Vec::new(),
                    source,
                    tags,
                    properties: properties
                        .into_iter()
                        .filter(|(key, _)| !key.eq_ignore_ascii_case("citation key"))
                        .collect(),
                    abstract_note: r.abstract_note.clone(),
                    pdf_key: None,
                }
            })
            .collect();
        items.sort_by(|a, b| a.key.cmp(&b.key));
        let mut keys = HashMap::new();
        for (i, item) in items.iter().enumerate() {
            keys.insert(item.key.clone(), i);
        }
        // Item keys always win over conflicting citation keys; duplicates are stable.
        for (i, item) in items.iter().enumerate() {
            keys.entry(item.citekey.clone()).or_insert(i);
        }
        let mut attachments = HashMap::new();
        let mut pdfs: Vec<_> = records
            .iter()
            .filter(|r| {
                r.item_type == "attachment"
                    && r.content_type.eq_ignore_ascii_case("application/pdf")
                    && r.link_mode != "linked_url"
            })
            .filter_map(|r| {
                let parent = parent(r)?;
                let i = *keys.get(parent)?;
                (items[i].key == parent).then_some((*r, i))
            })
            .collect();
        pdfs.sort_by(|(a, _), (b, _)| a.key.cmp(&b.key));
        for (pdf, i) in pdfs {
            attachments.insert(pdf.key.clone(), i);
            if items[i].pdf_key.is_none() {
                items[i].pdf_key = Some(pdf.key.clone());
            }
        }
        for record in records.iter().filter(|r| r.item_type == "annotation") {
            let Some(pdf_key) = parent(record) else {
                continue;
            };
            let Some(&i) = attachments.get(pdf_key) else {
                continue;
            };
            if record.annotation_text.trim().is_empty()
                && record.annotation_comment.trim().is_empty()
            {
                continue;
            }
            let search_text = format!(
                "{} {} {}",
                record.annotation_text, record.annotation_comment, record.annotation_page_label
            );
            items[i].annotations.push(Annotation {
                key: record.key.clone(),
                text: record.annotation_text.clone(),
                comment: record.annotation_comment.clone(),
                page_label: record.annotation_page_label.clone(),
                pdf_key: pdf_key.to_owned(),
                page: physical_page(&record.annotation_position),
                sort_index: record.sort_index.clone(),
                search_text: Utf32String::from(search_text.as_str()),
            });
        }
        for item in &mut items {
            item.annotations.sort_by(|a, b| {
                a.pdf_key
                    .cmp(&b.pdf_key)
                    .then(a.sort_index.cmp(&b.sort_index))
                    .then(a.key.cmp(&b.key))
            });
        }
        Self {
            items,
            keys,
            attachments,
        }
    }

    pub(crate) fn find(&self, token: &str) -> Option<&Item> {
        if token.starts_with("zotero://") {
            let uri = ParsedUri::parse(token)?;
            return match uri {
                ParsedUri::Select(key) => self
                    .keys
                    .get(key)
                    .filter(|&&i| self.items[i].key == key)
                    .or_else(|| self.attachments.get(key))
                    .map(|&i| &self.items[i]),
                ParsedUri::Pdf {
                    key,
                    page: _,
                    annotation,
                } => {
                    let item = self.items.get(*self.attachments.get(key)?)?;
                    if let Some(annotation) = annotation {
                        item.annotations
                            .iter()
                            .find(|a| a.key == annotation && a.pdf_key == key)?;
                    }
                    Some(item)
                }
            };
        }
        self.keys.get(token).map(|&i| &self.items[i])
    }

    pub(crate) fn annotation_for_uri<'a>(
        &self,
        item: &'a Item,
        uri: &str,
    ) -> Option<&'a Annotation> {
        let ParsedUri::Pdf {
            key,
            page,
            annotation: Some(annotation),
        } = ParsedUri::parse(uri)?
        else {
            return None;
        };
        item.annotations.iter().find(|a| {
            a.key == annotation && a.pdf_key == key && page.is_none_or(|page| a.page == Some(page))
        })
    }

    pub(crate) fn search(&self, query: &str, limit: usize) -> Vec<&Item> {
        if limit == 0 {
            return Vec::new();
        }
        let pattern = pattern(query);
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut matches: Vec<_> = self
            .items
            .iter()
            .filter_map(|item| {
                pattern
                    .score(item.search_text.slice(..), &mut matcher)
                    .map(|score| (item, score))
            })
            .collect();
        matches.sort_unstable_by(|(a, sa), (b, sb)| {
            let exact_a = a.key == query || a.citekey == query;
            let exact_b = b.key == query || b.citekey == query;
            exact_b
                .cmp(&exact_a)
                .then(sb.cmp(sa))
                .then(a.key.cmp(&b.key))
        });
        matches
            .into_iter()
            .take(limit)
            .map(|(item, _)| item)
            .collect()
    }

    pub(crate) fn search_annotations<'a>(
        &self,
        item: &'a Item,
        query: &str,
        limit: usize,
    ) -> Vec<&'a Annotation> {
        if limit == 0 {
            return Vec::new();
        }
        let pattern = pattern(query);
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut matches: Vec<_> = item
            .annotations
            .iter()
            .enumerate()
            .filter_map(|(i, annotation)| {
                pattern
                    .score(annotation.search_text.slice(..), &mut matcher)
                    .map(|score| (i, annotation, score))
            })
            .collect();
        matches.sort_unstable_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
        matches
            .into_iter()
            .take(limit)
            .map(|(_, annotation, _)| annotation)
            .collect()
    }
}

enum ParsedUri<'a> {
    Select(&'a str),
    Pdf {
        key: &'a str,
        page: Option<u64>,
        annotation: Option<&'a str>,
    },
}

impl<'a> ParsedUri<'a> {
    fn parse(uri: &'a str) -> Option<Self> {
        if let Some(key) = uri.strip_prefix("zotero://select/library/items/") {
            return valid_key(key).then_some(Self::Select(key));
        }
        let rest = uri.strip_prefix("zotero://open-pdf/library/items/")?;
        let (key, query) = rest
            .split_once('?')
            .map_or((rest, None), |(key, query)| (key, Some(query)));
        if !valid_key(key) {
            return None;
        }
        let (mut page, mut annotation) = (None, None);
        if let Some(query) = query {
            if query.is_empty() {
                return None;
            }
            for parameter in query.split('&') {
                let (name, value) = parameter.split_once('=')?;
                match name {
                    "page"
                        if page.is_none()
                            && !value.is_empty()
                            && value.bytes().all(|b| b.is_ascii_digit()) =>
                    {
                        let parsed: u64 = value.parse().ok()?;
                        if parsed == 0 {
                            return None;
                        }
                        page = Some(parsed);
                    }
                    "annotation" if annotation.is_none() && valid_key(value) => {
                        annotation = Some(value)
                    }
                    _ => return None,
                }
            }
        }
        Some(Self::Pdf {
            key,
            page,
            annotation,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(value: Value) -> Record {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn associates_pdfs_and_annotations_and_validates_uris() {
        let records = vec![
            record(
                json!({"key":"ITEM0001","itemType":"journalArticle","title":"中文 paper", "citationKey":"native", "extra":"Citation Key: legacy\nStatus: Reading"}),
            ),
            record(
                json!({"key":"PDF00002","itemType":"attachment","parentItem":"ITEM0001","contentType":"application/pdf"}),
            ),
            record(
                json!({"key":"PDF00001","itemType":"attachment","parentItem":"ITEM0001","contentType":"application/pdf"}),
            ),
            record(
                json!({"key":"ANNO0001","itemType":"annotation","parentItem":"PDF00002","annotationText":"你好", "annotationPageLabel":"iv", "annotationPosition":"{\"pageIndex\":3}"}),
            ),
        ];
        let index = Index::new(&records);
        let item = index.find("native").unwrap();
        assert!(index.find("legacy").is_none());
        assert_eq!(
            item.pdf_uri().unwrap(),
            "zotero://open-pdf/library/items/PDF00001"
        );
        let annotation = &item.annotations[0];
        let uri = annotation.pdf_uri().unwrap();
        assert_eq!(
            uri,
            "zotero://open-pdf/library/items/PDF00002?page=4&annotation=ANNO0001"
        );
        assert_eq!(index.find(&uri).unwrap().key, item.key);
        assert_eq!(
            index.annotation_for_uri(item, &uri).unwrap().page_label,
            "iv"
        );
        assert!(
            index
                .find("zotero://open-pdf/library/items/PDF00002?page=4&cmd=evil")
                .is_none()
        );
        assert!(
            index
                .find("zotero://select/groups/1/items/ITEM0001")
                .is_none()
        );
        assert_eq!(index.search("中文", 1)[0].key, "ITEM0001");
        assert_eq!(index.search_annotations(item, "你好", 1)[0].key, "ANNO0001");
    }

    #[test]
    fn excludes_trashed_and_non_paper_records_and_uses_extra_key() {
        let records = vec![
            record(json!({"key":"ITEM0001","itemType":"book","extra":"Citation Key: legacy"})),
            record(json!({"key":"ITEM0002","itemType":"book","deleted":true})),
            record(json!({"key":"NOTE0001","itemType":"note"})),
            record(
                json!({"key":"PDF00001","itemType":"attachment","contentType":"application/pdf"}),
            ),
        ];
        let index = Index::new(&records);
        assert_eq!(index.find("legacy").unwrap().key, "ITEM0001");
        assert_eq!(index.search("", 10).len(), 1);
        assert!(index.find("PDF00001").is_none());
        assert!(index.search("", 0).is_empty());
    }
}
