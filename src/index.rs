use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU64;

use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32String};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::extra::Extra;
use crate::uri::{Library, Link, Target, valid_key};

/// The `data` object in a Zotero Local API item, also used in the cache.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Record {
    pub library: Library,
    pub key: String,
    pub version: i64,
    pub item_type: String,
    pub title: String,
    pub citation_key: String,
    pub extra: Value,
    pub creators: Vec<Value>,
    pub date: String,
    pub publication_title: String,
    pub journal_abbreviation: String,
    pub proceedings_title: String,
    pub conference_name: String,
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
    pub(crate) library: Library,
    pub(crate) key: String,
    pub(crate) citekey: String,
    pub(crate) title: String,
    pub(crate) authors: String,
    pub(crate) year: String,
    pub(crate) filter_text: String,
    pub(crate) annotations: Vec<Annotation>,
    pub(crate) note_count: usize,
    pub(crate) source: String,
    pub(crate) tags: Vec<String>,
    pub(crate) properties: Vec<(String, String)>,
    pub(crate) abstract_note: String,
    pdf_key: Option<String>,
    search_text: Utf32String,
}

impl Item {
    pub(crate) fn select_uri(&self) -> String {
        Link {
            library: self.library,
            key: &self.key,
            target: Target::Select,
        }
        .to_string()
    }

    pub(crate) fn pdf_uri(&self) -> Option<String> {
        Some(
            Link {
                library: self.library,
                key: self.pdf_key.as_deref()?,
                target: Target::Pdf {
                    page: None,
                    annotation: None,
                },
            }
            .to_string(),
        )
    }
}

pub(crate) struct Annotation {
    library: Library,
    pub(crate) key: String,
    pub(crate) text: String,
    pub(crate) comment: String,
    pub(crate) page_label: String,
    pdf_key: String,
    page: Option<NonZeroU64>,
    sort_index: String,
    search_text: Utf32String,
}

impl Annotation {
    pub(crate) fn pdf_uri(&self) -> String {
        Link {
            library: self.library,
            key: &self.pdf_key,
            target: Target::Pdf {
                page: self.page,
                annotation: Some(&self.key),
            },
        }
        .to_string()
    }
}

pub(crate) struct Index {
    items: Vec<Item>,
    libraries: BTreeMap<Library, LibraryIndex>,
}

#[derive(Default)]
struct LibraryIndex {
    items: HashMap<String, usize>,
    citekeys: HashMap<String, usize>,
    attachments: HashMap<String, usize>,
}

fn is_deleted(record: &Record) -> bool {
    record.deleted == Value::Bool(true) || record.deleted.as_i64().is_some_and(|n| n != 0)
}

fn parent(record: &Record) -> Option<&str> {
    record.parent_item.as_str().filter(|key| valid_key(key))
}

fn physical_page(position: &Value) -> Option<NonZeroU64> {
    let parsed;
    let value = if let Some(json) = position.as_str() {
        parsed = serde_json::from_str::<Value>(json).ok()?;
        &parsed
    } else {
        position
    };
    NonZeroU64::new(value.get("pageIndex")?.as_u64()?.checked_add(1)?)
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
                let extra = Extra::parse(r.extra.as_str().unwrap_or_default());
                let citekey = match r.citation_key.trim() {
                    "" => extra.citation_key.unwrap_or(&r.key),
                    key => key,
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
                    &r.conference_name,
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
                    library: r.library,
                    key: r.key.clone(),
                    citekey,
                    title: r.title.clone(),
                    authors,
                    year,
                    search_text: Utf32String::from(filter_text.as_str()),
                    filter_text,
                    annotations: Vec::new(),
                    note_count: 0,
                    source,
                    tags,
                    properties: extra.properties,
                    abstract_note: r.abstract_note.clone(),
                    pdf_key: None,
                }
            })
            .collect();
        // A Zotero key identifies a record only within its library. Resolve bare
        // keys deterministically (personal first), but never use them for joins.
        items.sort_by(|a, b| (a.library, &a.key).cmp(&(b.library, &b.key)));
        let mut libraries = BTreeMap::<Library, LibraryIndex>::new();
        for (i, item) in items.iter().enumerate() {
            let library = libraries.entry(item.library).or_default();
            library.items.insert(item.key.clone(), i);
            if item.key != item.citekey {
                library.citekeys.entry(item.citekey.clone()).or_insert(i);
            }
        }
        for record in &records {
            let Some(library) = libraries.get_mut(&record.library) else {
                continue;
            };
            let Some(&i) = parent(record).and_then(|key| library.items.get(key)) else {
                continue;
            };
            match record.item_type.as_str() {
                "note" => items[i].note_count += 1,
                "attachment"
                    if record.content_type.eq_ignore_ascii_case("application/pdf")
                        && record.link_mode != "linked_url" =>
                {
                    library.attachments.insert(record.key.clone(), i);
                    if items[i]
                        .pdf_key
                        .as_ref()
                        .is_none_or(|key| record.key < *key)
                    {
                        items[i].pdf_key = Some(record.key.clone());
                    }
                }
                _ => {}
            }
        }
        for record in records.iter().filter(|r| r.item_type == "annotation") {
            let Some(pdf_key) = parent(record) else {
                continue;
            };
            let Some(&i) = libraries
                .get(&record.library)
                .and_then(|lib| lib.attachments.get(pdf_key))
            else {
                continue;
            };
            let search_text = format!(
                "{} {} {}",
                record.annotation_text, record.annotation_comment, record.annotation_page_label
            );
            items[i].annotations.push(Annotation {
                library: record.library,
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
        Self { items, libraries }
    }

    pub(crate) fn has_library(&self, library: Library) -> bool {
        library == Library::User || self.libraries.contains_key(&library)
    }

    fn bare_key(&self, token: &str) -> Option<usize> {
        self.libraries.values().find_map(|library| {
            library
                .items
                .get(token)
                .or_else(|| library.citekeys.get(token))
                .copied()
        })
    }

    pub(crate) fn find(&self, token: &str) -> Option<&Item> {
        if token.starts_with("zotero://") {
            let link = Link::parse(token)?;
            let library = self.libraries.get(&link.library)?;
            let attachment = library.attachments.get(link.key);
            let i = match link.target {
                Target::Select => library.items.get(link.key).or(attachment)?,
                Target::Pdf { annotation, .. } => {
                    let i = attachment?;
                    if let Some(key) = annotation {
                        self.items[*i]
                            .annotations
                            .iter()
                            .find(|a| a.key == key && a.pdf_key == link.key)?;
                    }
                    i
                }
            };
            return Some(&self.items[*i]);
        }
        self.bare_key(token).map(|i| &self.items[i])
    }

    pub(crate) fn annotation_for_uri<'a>(
        &self,
        item: &'a Item,
        uri: &str,
    ) -> Option<&'a Annotation> {
        let link = Link::parse(uri)?;
        let Target::Pdf {
            page,
            annotation: Some(key),
        } = link.target
        else {
            return None;
        };
        item.annotations.iter().find(|a| {
            a.library == link.library
                && a.key == key
                && a.pdf_key == link.key
                && page.is_none_or(|page| a.page == Some(page))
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
            .enumerate()
            .filter_map(|(i, item)| {
                pattern
                    .score(item.search_text.slice(..), &mut matcher)
                    // Never insert a bare citekey that would open a different item.
                    .filter(|_| self.bare_key(&item.citekey) == Some(i))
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
                .then(a.library.cmp(&b.library))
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
        let uri = annotation.pdf_uri();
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
    fn scopes_identical_item_attachment_and_annotation_keys_to_their_library() {
        let mut records = Vec::new();
        for (library, key) in [
            (json!({"type":"group","id":36}), "group"),
            (json!({"type":"user","id":55}), "personal"),
        ] {
            records.extend([
                record(json!({"library":library, "key":"PAPER001","itemType":"book","citationKey":key})),
                record(json!({"library":library, "key":"PDF00001","itemType":"attachment","parentItem":"PAPER001","contentType":"application/pdf"})),
                record(json!({"library":library, "key":"ANNO0001","itemType":"annotation","parentItem":"PDF00001","annotationText":key,"annotationPosition":{"pageIndex":0}})),
            ]);
        }
        records.extend([
            record(json!({"library":{"type":"group","id":36},"key":"NOTE0001","itemType":"note","parentItem":"PAPER001"})),
            record(json!({"key":"NOTE0002","itemType":"note","parentItem":"PAPER001","deleted":1})),
        ]);
        let index = Index::new(&records);
        assert_eq!(index.find("PAPER001").unwrap().citekey, "personal");
        assert_eq!(index.find("personal").unwrap().note_count, 0);
        let group = index
            .find("zotero://select/groups/36/items/PAPER001")
            .unwrap();
        assert_eq!(group.citekey, "group");
        assert_eq!(group.note_count, 1);
        assert_eq!(group.annotations.len(), 1);
        assert_eq!(group.annotations[0].text, "group");
        let link = group.annotations[0].pdf_uri();
        assert_eq!(
            link,
            "zotero://open-pdf/groups/36/items/PDF00001?page=1&annotation=ANNO0001"
        );
        assert_eq!(index.find(&link).unwrap().citekey, "group");
        assert!(
            index
                .find("zotero://open-pdf/groups/37/items/PDF00001?page=1")
                .is_none()
        );
    }

    #[test]
    fn missing_or_non_text_extra_does_not_break_native_keys_or_search() {
        for value in [
            Value::Null,
            json!([]),
            json!({"Stage": "Done"}),
            json!("not structured"),
        ] {
            let record = record(
                json!({"key":"PAPER001","itemType":"conferencePaper","extra":value,
                "title":"Shared Memory", "date":"2024", "creators":[{"name":"Grace Hopper"}],
                "tags":[{"tag":"Systems"}], "conferenceName":"USENIX"}),
            );
            let index = Index::new([&record]);
            let item = index.find("PAPER001").unwrap();
            assert_eq!(item.source, "USENIX");
            assert!(item.properties.is_empty());
            assert_eq!(
                index.search("systems 2024 grace memory", 1)[0].citekey,
                "PAPER001"
            );
        }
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
