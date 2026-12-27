use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::error::Error;
use std::io;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{Client, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};

use crate::index::{Index, Record};
use crate::uri::{Library, Link, valid_key};

const SCHEMA: u32 = 1;
const PAGE_SIZE: usize = 100;
const ITEMS: &str = "-annotation";
const ANNOTATIONS: &str = "annotation";
// Older desktop releases use sync versions, which miss edits made entirely locally.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(60);
type Result<T, E = Box<dyn Error + Send + Sync>> = std::result::Result<T, E>;
type Records = BTreeMap<String, Record>;

#[derive(Deserialize, Serialize)]
struct Snapshot {
    schema: u32,
    endpoint: String,
    // Keep the original top-level stamp/records readable by personal-only clients.
    #[serde(flatten)]
    user: Slice,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    groups: BTreeMap<NonZeroU64, Slice>,
}

#[derive(Default, Deserialize, Serialize)]
struct Slice {
    stamp: Stamp,
    records: Records,
    #[serde(skip)]
    last_full: Option<Instant>,
}

#[derive(Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
struct Stamp {
    version: u64,
    server_id: Option<String>,
}

#[derive(Deserialize)]
struct Envelope {
    library: Option<Library>,
    data: Record,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Refresh {
    Unchanged,
    VersionOnly,
    Reindex,
}

// Stage only new/changed records and removals. Cancellation during any network
// read must not advance a version without also publishing the matching index.
struct Update {
    stamp: Stamp,
    records: Records,
    // None denotes a full replacement, including a genuinely empty library.
    removed: Option<Vec<String>>,
}

impl Slice {
    fn apply(&mut self, update: Update) -> Refresh {
        let mut change = if self.stamp == update.stamp {
            Refresh::Unchanged
        } else {
            Refresh::VersionOnly
        };
        self.stamp = update.stamp;
        if let Some(removed) = update.removed {
            for key in removed {
                self.records.remove(&key);
                change = Refresh::Reindex;
            }
            for (key, record) in update.records {
                if self.records.get(&key) != Some(&record) {
                    self.records.insert(key, record);
                    change = Refresh::Reindex;
                }
            }
        } else {
            self.last_full = Some(Instant::now());
            if self.records != update.records {
                self.records = update.records;
                change = Refresh::Reindex;
            }
        }
        change
    }
}

struct Feed<'a> {
    items: &'a Url,
    http: &'a Client,
    library: Library,
}

pub(crate) struct Source {
    items: Url,
    http: Client,
    cache: Option<PathBuf>,
    snapshot: Option<Snapshot>,
    // None: personal only. An empty set opts into discovery.
    groups: Option<BTreeSet<NonZeroU64>>,
}

impl Source {
    pub(crate) async fn new(
        endpoint: Url,
        cache: Option<PathBuf>,
        groups: Option<Vec<NonZeroU64>>,
    ) -> Result<Self> {
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.path() != "/"
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(
                "--endpoint must be an HTTP(S) origin without credentials or a path".into(),
            );
        }
        let items = endpoint.join("api/users/0/items")?;
        let snapshot = match &cache {
            Some(path) => match tokio::fs::read(path).await {
                Ok(bytes) => match serde_json::from_slice::<Snapshot>(&bytes) {
                    Ok(mut s) if s.schema == SCHEMA && s.endpoint == items.as_str() => {
                        // Older snapshots could contain group envelopes in the user feed.
                        s.user
                            .records
                            .retain(|key, r| r.library == Library::User && *key == r.key);
                        s.groups.retain(|id, slice| {
                            slice.stamp.server_id == s.user.stamp.server_id
                                && slice.records.iter().all(|(key, r)| {
                                    r.library == Library::Group { id: *id } && *key == r.key
                                })
                        });
                        Some(s)
                    }
                    Ok(_) => None,
                    Err(err) => {
                        eprintln!("zotero-lsp: cannot read snapshot: {err}");
                        None
                    }
                },
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) => {
                    eprintln!("zotero-lsp: cannot open snapshot: {err}");
                    None
                }
            },
            None => None,
        };
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self {
            items,
            http,
            cache,
            snapshot,
            groups: groups.map(|ids| ids.into_iter().collect()),
        })
    }

    pub(crate) fn configure_groups(&mut self, options: &serde_json::Value) -> Result<()> {
        #[derive(Deserialize)]
        struct Options {
            #[serde(alias = "includeGroups")]
            include_groups: Option<bool>,
            #[serde(alias = "groupIds")]
            group_ids: Option<BTreeSet<NonZeroU64>>,
        }
        let Options {
            include_groups,
            group_ids,
        } = Options::deserialize(options)?;
        let enabled = include_groups.unwrap_or_else(|| {
            self.groups.is_some() || group_ids.as_ref().is_some_and(|ids| !ids.is_empty())
        });
        self.groups = enabled.then(|| group_ids.or_else(|| self.groups.take()).unwrap_or_default());
        Ok(())
    }

    pub(crate) fn cached_index(&self) -> Option<Arc<Index>> {
        let snapshot = self.snapshot.as_ref()?;
        let groups = snapshot.groups.iter().filter(|(id, _)| {
            self.groups
                .as_ref()
                .is_some_and(|ids| ids.is_empty() || ids.contains(id))
        });
        Some(Arc::new(Index::new(
            snapshot
                .user
                .records
                .values()
                .chain(groups.flat_map(|(_, s)| s.records.values())),
        )))
    }

    async fn discover(&self, stamp: &Stamp) -> Result<BTreeSet<NonZeroU64>> {
        #[derive(Deserialize)]
        struct Group {
            id: NonZeroU64,
        }
        let url = self.items.join("groups")?;
        let mut ids = BTreeSet::new();
        let mut expected = None;
        loop {
            let response = self
                .http
                .get(url.clone())
                .query(&[("limit", PAGE_SIZE), ("start", ids.len())])
                .send()
                .await?;
            if !response.status().is_success() || server_id(&response)? != stamp.server_id {
                return Err(format!("invalid group list response ({})", response.status()).into());
            }
            // The group list has no Last-Modified-Version in Zotero 11.
            let total = header_number::<usize>(&response, "Total-Results")?;
            let page: Vec<Group> = response.json().await?;
            if expected.is_some_and(|n| n != total)
                || ids.len() + page.len() > total
                || (page.is_empty() && ids.len() < total)
                || page.into_iter().any(|group| !ids.insert(group.id))
            {
                return Err("inconsistent Zotero group pagination".into());
            }
            if ids.len() == total {
                return Ok(ids);
            }
            expected = Some(total);
        }
    }

    pub(crate) async fn refresh(&mut self, requested: Option<Instant>) -> Result<Refresh> {
        let old = self.snapshot.as_ref();
        let user = Feed {
            items: &self.items,
            http: &self.http,
            library: Library::User,
        }
        .fetch(old.map(|s| &s.user), requested)
        .await?;
        let same_server = old.filter(|s| s.user.stamp.server_id == user.stamp.server_id);
        let discovered = if self.groups.as_ref().is_some_and(BTreeSet::is_empty) {
            match self.discover(&user.stamp).await {
                Ok(ids) => Some(ids),
                Err(err) => {
                    eprintln!("zotero-lsp: group discovery failed: {err}");
                    None
                }
            }
        } else {
            None
        };
        let mut updates = Vec::new();
        if let Some(ids) = discovered.as_ref().or(self.groups.as_ref()) {
            for &id in ids {
                let items = self.items.join(&format!("/api/groups/{id}/items"))?;
                let feed = Feed {
                    items: &items,
                    http: &self.http,
                    library: Library::Group { id },
                };
                let previous = same_server.and_then(|s| s.groups.get(&id));
                match feed.fetch(previous, requested).await {
                    Ok(update) if update.stamp.server_id == user.stamp.server_id => {
                        updates.push((id, update));
                    }
                    Ok(_) => eprintln!("zotero-lsp: server changed while syncing group {id}"),
                    Err(err) => eprintln!("zotero-lsp: group {id} sync failed: {err}"),
                }
            }
        }

        let mut change = if same_server.is_some() {
            Refresh::Unchanged
        } else {
            self.snapshot = Some(Snapshot {
                schema: SCHEMA,
                endpoint: self.items.to_string(),
                user: Slice::default(),
                groups: BTreeMap::new(),
            });
            Refresh::Reindex
        };
        let snapshot = self.snapshot.as_mut().expect("installed personal snapshot");
        change = change.max(snapshot.user.apply(user));
        if let Some(ids) = discovered {
            let before = snapshot.groups.len();
            snapshot.groups.retain(|id, _| ids.contains(id));
            if snapshot.groups.len() != before {
                change = Refresh::Reindex;
            }
        }
        for (id, update) in updates {
            let slice = snapshot.groups.entry(id).or_insert_with(|| {
                change = Refresh::Reindex;
                Slice::default()
            });
            change = change.max(slice.apply(update));
        }
        Ok(change)
    }

    pub(crate) fn persist(&self) {
        if let (Some(path), Some(snapshot)) = (&self.cache, &self.snapshot) {
            match serde_json::to_vec(snapshot) {
                Ok(data) => {
                    if let Err(err) = write_snapshot(path, &data) {
                        eprintln!("zotero-lsp: cannot save snapshot: {err}");
                    }
                }
                Err(err) => eprintln!("zotero-lsp: cannot encode snapshot: {err}"),
            }
        }
    }
}

impl Feed<'_> {
    async fn full(&self) -> Result<Update> {
        let (stamp, records) = self.fetch_records(None).await?;
        Ok(Update {
            stamp,
            records,
            removed: None,
        })
    }

    async fn fetch(&self, old: Option<&Slice>, requested: Option<Instant>) -> Result<Update> {
        let Some(old) = old else {
            return self.full().await;
        };
        if requested.is_some_and(|asked| old.last_full.is_some_and(|done| done >= asked)) {
            return Ok(Update {
                stamp: old.stamp.clone(),
                records: Records::new(),
                removed: Some(Vec::new()),
            });
        }
        if requested.is_some()
            || old.stamp.version == 0
            || old
                .last_full
                .is_none_or(|t| t.elapsed() >= RECONCILE_INTERVAL)
        {
            return self.full().await;
        }
        let (stamp, records) = self.fetch_records(Some(old.stamp.version)).await?;
        if old.stamp.server_id != stamp.server_id || old.stamp.version > stamp.version {
            return self.full().await;
        }
        let mut removed = Vec::new();
        if stamp != old.stamp || !records.is_empty() {
            let items = self.fetch_keys(ITEMS, &stamp).await?;
            let annotations = self.fetch_keys(ANNOTATIONS, &stamp).await?;
            let mut keys = HashSet::new();
            for key in items
                .lines()
                .chain(annotations.lines())
                .filter(|s| !s.is_empty())
            {
                if !valid_key(key) || !keys.insert(key) {
                    return Err("invalid or duplicate Zotero key during reconciliation".into());
                }
            }
            if records.keys().any(|key| !keys.contains(key.as_str()))
                || keys
                    .iter()
                    .any(|key| !records.contains_key(*key) && !old.records.contains_key(*key))
            {
                return self.full().await;
            }
            removed.extend(
                old.records
                    .keys()
                    .filter(|key| !keys.contains(key.as_str()))
                    .cloned(),
            );
        }
        Ok(Update {
            stamp,
            records,
            removed: Some(removed),
        })
    }

    async fn get<T: Serialize + ?Sized>(&self, query: &T, after: Option<u64>) -> Result<Response> {
        let mut request = self.http.get(self.items.clone()).query(query);
        if let Some(version) = after {
            request = request.header("If-Modified-Since-Version", version);
        }
        let response = request.send().await?;
        if !(response.status().is_success()
            || after.is_some() && response.status() == StatusCode::NOT_MODIFIED)
        {
            return Err(format!("Zotero Local API returned {}", response.status()).into());
        }
        Ok(response)
    }

    async fn fetch_keys(&self, item_type: &str, stamp: &Stamp) -> Result<String> {
        // Zotero normally returns *all* keys without a limit. Also handle a
        // server-imposed page cap, without treating a short page as deletions.
        let mut start = 0;
        let mut expected = None;
        let mut keys = String::new();
        loop {
            let response = self
                .get(
                    &[
                        ("format", "keys"),
                        ("itemType", item_type),
                        ("start", &start.to_string()),
                    ],
                    None,
                )
                .await?;
            let total = header_number::<usize>(&response, "Total-Results")?;
            if response_stamp(&response)? != *stamp || expected.is_some_and(|n| n != total) {
                return Err("Zotero library changed during reconciliation".into());
            }
            let page = response.text().await?;
            let count = page.lines().filter(|s| !s.is_empty()).count();
            if count > total - start || (count == 0 && start < total) {
                return Err("invalid Zotero item key count".into());
            }
            if start == 0 {
                keys = page;
            } else {
                keys.push('\n');
                keys.push_str(&page);
            }
            start += count;
            if start == total {
                return Ok(keys);
            }
            expected = Some(total);
        }
    }

    async fn fetch_records(&self, since: Option<u64>) -> Result<(Stamp, Records)> {
        // Request notes with the primary feed. Only their parent/key metadata
        // is modeled, not note bodies. Annotations need an explicit query.
        let (stamp, items) = self.fetch_feed(ITEMS, since, true).await?;
        let Some(mut items) = items else {
            return Ok((stamp, Records::new()));
        };
        let (annotation_stamp, annotations) = self.fetch_feed(ANNOTATIONS, since, false).await?;
        if annotation_stamp != stamp {
            return Err("Zotero library changed between item and annotation feeds".into());
        }
        items.append(&mut annotations.expect("unconditional response contains records"));
        Ok((stamp, items))
    }

    async fn fetch_feed(
        &self,
        item_type: &str,
        since: Option<u64>,
        conditional: bool,
    ) -> Result<(Stamp, Option<Records>)> {
        let mut records = BTreeMap::new();
        let mut batch = None;
        let limit = PAGE_SIZE.to_string();
        let since_value = since.map(|v| v.to_string());
        loop {
            let start = records.len().to_string();
            let mut query = vec![
                ("limit", limit.as_str()),
                ("start", &start),
                ("sort", "dateAdded"),
                ("direction", "asc"),
                ("include", "data"),
                ("itemType", item_type),
            ];
            if let Some(since) = &since_value {
                query.push(("since", since));
            }
            let after = if conditional && batch.is_none() {
                since
            } else {
                None
            };
            let response = self.get(&query, after).await?;
            let stamp = response_stamp(&response)?;
            if response.status() == StatusCode::NOT_MODIFIED {
                if since.is_none_or(|version| stamp.version > version) {
                    return Err("inconsistent Zotero conditional response".into());
                }
                // The caller still checks the server ID and version for a reset.
                return Ok((stamp, None));
            }
            let total = header_number::<usize>(&response, "Total-Results")?;
            if batch
                .as_ref()
                .is_some_and(|(expected, count)| expected != &stamp || *count != total)
            {
                return Err("Zotero library changed during pagination".into());
            }
            let page: Vec<Envelope> = response.json().await?;
            if records.len() + page.len() > total || (page.is_empty() && records.len() < total) {
                return Err("invalid Zotero item pagination".into());
            }
            for Envelope { library, mut data } in page {
                if !valid_key(&data.key) || data.item_type.is_empty() {
                    return Err("invalid Zotero item data".into());
                }
                if library.is_some_and(|scope| scope != self.library) {
                    return Err("Zotero item belongs to another library".into());
                }
                data.library = self.library;
                if records.insert(data.key.clone(), data).is_some() {
                    return Err("duplicate Zotero item in paginated response".into());
                }
            }
            if records.len() == total {
                return Ok((stamp, Some(records)));
            }
            batch = Some((stamp, total));
        }
    }
}

fn header_number<T: std::str::FromStr>(response: &Response, name: &str) -> Result<T> {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("Zotero Local API returned no valid {name} header").into())
}

fn server_id(response: &Response) -> Result<Option<String>> {
    Ok(response
        .headers()
        .get("Zotero-Server-ID")
        .map(|v| v.to_str().map(str::to_owned))
        .transpose()?)
}

fn response_stamp(response: &Response) -> Result<Stamp> {
    Ok(Stamp {
        version: header_number(response, "Last-Modified-Version")?,
        server_id: server_id(response)?,
    })
}

fn write_snapshot(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(bytes)?;
    file.persist(path)?;
    Ok(())
}

async fn launch(command: Command) -> Result<()> {
    let mut command = tokio::process::Command::from(command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let status = tokio::time::timeout(Duration::from_secs(5), command.status()).await??;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Zotero URI opener exited with {status}").into())
    }
}

pub(crate) async fn open_uri(uri: &str) -> Result<()> {
    if Link::parse(uri).is_none() {
        return Err("refusing to open an invalid Zotero URI".into());
    }
    if cfg!(windows)
        || (cfg!(target_os = "linux")
            && (std::env::var_os("WSL_INTEROP").is_some()
                || std::fs::read_to_string("/proc/sys/kernel/osrelease")
                    .is_ok_and(|s| s.to_ascii_lowercase().contains("microsoft"))))
    {
        // Pass the entire URI as one argument without a shell interpreting `&`.
        let mut cmd = Command::new("rundll32.exe");
        cmd.args(["url.dll,FileProtocolHandler", uri]);
        return launch(cmd).await;
    }
    let mut cmd = Command::new(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    });
    cmd.arg(uri);
    launch(cmd).await
}

#[cfg(test)]
mod tests {
    use super::write_snapshot;
    use std::sync::Barrier;

    #[test]
    fn concurrent_snapshot_readers_never_see_partial_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        let initial = vec![b'a'; 4096];
        let first = vec![b'b'; 64 * 1024];
        let second = vec![b'c'; 128 * 1024];
        write_snapshot(&path, &initial).unwrap();
        let start = Barrier::new(3);
        std::thread::scope(|scope| {
            let writers: Vec<_> = [&first, &second]
                .into_iter()
                .map(|data| {
                    let path = &path;
                    let start = &start;
                    scope.spawn(move || {
                        start.wait();
                        for _ in 0..12 {
                            write_snapshot(path, data).unwrap();
                        }
                    })
                })
                .collect();
            start.wait();
            while writers.iter().any(|writer| !writer.is_finished()) {
                let data = std::fs::read(&path).unwrap();
                assert!(data == initial || data == first || data == second);
                std::thread::yield_now();
            }
        });
        let data = std::fs::read(&path).unwrap();
        assert!(data == first || data == second);
    }
}
