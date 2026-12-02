use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::{Client, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};

use crate::index::{Index, Record};

const SCHEMA: u32 = 1;
const PAGE_SIZE: usize = 100;
const ITEMS: &str = "-note";
const ANNOTATIONS: &str = "annotation";
// Older desktop releases use sync versions, which miss edits made entirely locally.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(60);
type Result<T, E = Box<dyn Error + Send + Sync>> = std::result::Result<T, E>;
type Records = BTreeMap<String, Record>;

#[derive(Deserialize, Serialize)]
struct Snapshot {
    schema: u32,
    endpoint: String,
    stamp: Stamp,
    records: Records,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct Stamp {
    version: i64,
    server_id: Option<String>,
}

#[derive(Deserialize)]
struct Envelope {
    data: Record,
}

pub(crate) struct Source {
    items: Url,
    http: Client,
    cache: Option<PathBuf>,
    snapshot: Option<Snapshot>,
    last_full: Option<Instant>,
}

impl Source {
    pub(crate) async fn new(endpoint: Url, cache: Option<PathBuf>) -> Result<Self> {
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
                    Ok(s) if s.schema == SCHEMA && s.endpoint == items.as_str() => Some(s),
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
            .timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self {
            items,
            http,
            cache,
            snapshot,
            last_full: None,
        })
    }

    pub(crate) fn cached_index(&self) -> Option<Arc<Index>> {
        self.snapshot
            .as_ref()
            .map(|s| Arc::new(Index::new(s.records.values())))
    }

    pub(crate) async fn refresh(
        &mut self,
        requested: Option<Instant>,
    ) -> Result<Option<Arc<Index>>> {
        // A refresh requested while another full sync was in flight can use its result.
        if requested.is_some_and(|asked| self.last_full.is_some_and(|completed| completed >= asked))
        {
            return Ok(None);
        }
        let since = self
            .snapshot
            .as_ref()
            .map(|s| s.stamp.version)
            .filter(|v| *v > 0);
        let full = requested.is_some()
            || since.is_none()
            || self
                .last_full
                .is_none_or(|t| t.elapsed() >= RECONCILE_INTERVAL);
        let (stamp, records) = self.fetch_records(if full { None } else { since }).await?;
        if full {
            return Ok(self.install_full(stamp, records).await);
        }
        let old = self.snapshot.as_ref().expect("delta requires a snapshot");
        if old.stamp.server_id != stamp.server_id || old.stamp.version > stamp.version {
            let (stamp, records) = self.fetch_records(None).await?;
            return Ok(self.install_full(stamp, records).await);
        }

        if stamp == old.stamp && records.is_empty() {
            return Ok(None);
        }
        // The desktop API does not expose /deleted. Fetch keys, not full records,
        // so hard deletions and trashed items are dropped on the same version.
        let items = self.fetch_keys(ITEMS, &stamp).await?;
        let annotations = self.fetch_keys(ANNOTATIONS, &stamp).await?;
        let keys: HashSet<_> = items
            .lines()
            .chain(annotations.lines())
            .filter(|line| !line.is_empty())
            .collect();
        if records.keys().any(|key| !keys.contains(key.as_str()))
            || keys
                .iter()
                .any(|key| !records.contains_key(*key) && !old.records.contains_key(*key))
        {
            let (stamp, records) = self.fetch_records(None).await?;
            return Ok(self.install_full(stamp, records).await);
        }
        let snapshot = self.snapshot.as_mut().expect("delta requires a snapshot");
        let mut changed = snapshot.records.len() != keys.len();
        snapshot
            .records
            .retain(|key, _| keys.contains(key.as_str()));
        for (key, record) in records {
            if snapshot.records.get(&key) != Some(&record) {
                snapshot.records.insert(key, record);
                changed = true;
            }
        }
        snapshot.stamp = stamp;
        Ok(self.persist(changed).await)
    }

    async fn install_full(
        &mut self,
        stamp: Stamp,
        records: BTreeMap<String, Record>,
    ) -> Option<Arc<Index>> {
        let changed = self.snapshot.as_ref().is_none_or(|s| s.records != records);
        let save = changed || self.snapshot.as_ref().is_none_or(|s| s.stamp != stamp);
        self.last_full = Some(Instant::now());
        if save {
            self.snapshot = Some(Snapshot {
                schema: SCHEMA,
                endpoint: self.items.to_string(),
                stamp,
                records,
            });
            return self.persist(changed).await;
        }
        None
    }

    async fn persist(&self, changed: bool) -> Option<Arc<Index>> {
        if let (Some(path), Some(snapshot)) = (&self.cache, &self.snapshot) {
            match serde_json::to_vec(snapshot) {
                Ok(data) => {
                    let path = path.clone();
                    match tokio::task::spawn_blocking(move || write_snapshot(&path, &data)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => eprintln!("zotero-lsp: cannot save snapshot: {err}"),
                        Err(err) => eprintln!("zotero-lsp: snapshot writer failed: {err}"),
                    }
                }
                Err(err) => eprintln!("zotero-lsp: cannot encode snapshot: {err}"),
            }
        }
        changed.then(|| self.cached_index()).flatten()
    }

    async fn get<T: Serialize + ?Sized>(&self, query: &T, after: Option<i64>) -> Result<Response> {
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
        let response = self
            .get(&[("format", "keys"), ("itemType", item_type)], None)
            .await?;
        if response_stamp(&response)? != *stamp {
            return Err("Zotero library changed during reconciliation".into());
        }
        let count = header_number::<usize>(&response, "Total-Results")?;
        let body = response.text().await?;
        if body.lines().filter(|line| !line.is_empty()).count() != count {
            return Err("invalid Zotero item key count".into());
        }
        Ok(body)
    }

    async fn fetch_records(&self, since: Option<i64>) -> Result<(Stamp, Records)> {
        // The primary Zotero Desktop feed omits annotations, but its version and
        // conditional response still apply to the entire library.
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
        since: Option<i64>,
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
            for Envelope { data } in page {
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

fn response_stamp(response: &Response) -> Result<Stamp> {
    Ok(Stamp {
        version: header_number(response, "Last-Modified-Version")?,
        server_id: response
            .headers()
            .get("Zotero-Server-ID")
            .map(|v| v.to_str().map(str::to_owned))
            .transpose()?,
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
    // The index validates item keys and the supported personal library URI forms.
    if !uri.starts_with("zotero://")
        || !uri
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b":/?&=._-".contains(&c))
    {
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
