use std::fmt;
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

#[derive(
    Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd, Hash,
)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(crate) enum Library {
    #[default]
    User,
    Group {
        id: NonZeroU64,
    },
}

impl fmt::Display for Library {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::User => f.write_str("library"),
            Self::Group { id } => write!(f, "groups/{id}"),
        }
    }
}

pub(crate) fn valid_key(key: &str) -> bool {
    key.len() == 8
        && key
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

fn positive_number(value: &str) -> Option<NonZeroU64> {
    if !value.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Target<'a> {
    Select,
    Pdf {
        page: Option<NonZeroU64>,
        annotation: Option<&'a str>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Link<'a> {
    pub library: Library,
    pub key: &'a str,
    pub target: Target<'a>,
}

impl<'a> Link<'a> {
    pub fn parse(uri: &'a str) -> Option<Self> {
        let (action, rest) = uri.strip_prefix("zotero://")?.split_once('/')?;
        let (scope, rest) = rest.split_once("/items/")?;
        let library = match scope {
            "library" => Library::User,
            _ => Library::Group {
                id: positive_number(scope.strip_prefix("groups/")?)?,
            },
        };
        let (key, query) = rest
            .split_once('?')
            .map_or((rest, None), |(k, q)| (k, Some(q)));
        if !valid_key(key) {
            return None;
        }
        let target = match action {
            "select" if query.is_none() => Target::Select,
            "open-pdf" => {
                let (mut page, mut annotation) = (None, None);
                if let Some(query) = query {
                    for parameter in query.split('&') {
                        let (name, value) = parameter.split_once('=')?;
                        match name {
                            "page" if page.is_none() => page = Some(positive_number(value)?),
                            "annotation" if annotation.is_none() && valid_key(value) => {
                                annotation = Some(value)
                            }
                            _ => return None,
                        }
                    }
                }
                Target::Pdf { page, annotation }
            }
            _ => return None,
        };
        Some(Self {
            library,
            key,
            target,
        })
    }
}

impl fmt::Display for Link<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let action = match self.target {
            Target::Select => "select",
            Target::Pdf { .. } => "open-pdf",
        };
        write!(f, "zotero://{action}/{}/items/{}", self.library, self.key)?;
        if let Target::Pdf { page, annotation } = self.target {
            if let Some(page) = page {
                write!(f, "?page={page}")?;
            }
            if let Some(key) = annotation {
                let separator = if page.is_some() { '&' } else { '?' };
                write!(f, "{separator}annotation={key}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Link;

    #[test]
    fn round_trips_scoped_targets_and_rejects_ambiguous_arguments() {
        for scope in ["library", "groups/314"] {
            for suffix in [
                "",
                "?page=7",
                "?annotation=ANNO0001",
                "?page=7&annotation=ANNO0001",
            ] {
                let uri = format!("zotero://open-pdf/{scope}/items/PDF00001{suffix}");
                assert_eq!(Link::parse(&uri).unwrap().to_string(), uri);
            }
        }
        let reversed = "zotero://open-pdf/groups/42/items/PDF00001?annotation=ANNO0001&page=3";
        assert_eq!(
            Link::parse(reversed).unwrap().to_string(),
            "zotero://open-pdf/groups/42/items/PDF00001?page=3&annotation=ANNO0001"
        );
        for path in [
            "groups/0/items/PDF00001",
            "groups/+1/items/PDF00001",
            "groups/../items/PDF00001",
            "groups/18446744073709551616/items/PDF00001",
            "groups/1/items/pdf00001",
            "library/items/PDF00001?page=0",
            "library/items/PDF00001?page=1&page=2",
            "groups/42/items/PDF00001?page=2&exec=1",
            "library/items/PDF00001?page=-1",
            "library/items/PDF00001?annotation=ANNO0001&annotation=ANNO0002",
            "library/items/PDF00001?page=18446744073709551616",
        ] {
            assert!(
                Link::parse(&format!("zotero://open-pdf/{path}")).is_none(),
                "{path}"
            );
        }
        assert!(Link::parse("zotero://select/groups/1/items/PAPER001?page=1").is_none());
    }
}
