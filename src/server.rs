use std::collections::HashMap;
use std::ops::Range as Bytes;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tower_lsp_server::jsonrpc::{Error, Result};
use tower_lsp_server::ls_types::*;
use tower_lsp_server::{Client, LanguageServer};

use crate::index::Index;
use crate::parser::{self, Citation, CitationKind, Syntax};
use crate::{render, zotero};

const OPEN_ITEM: &str = "zotero.openItem";
const OPEN_PDF: &str = "zotero.openPdf";
const REFRESH: &str = "zotero.refresh";
const PDF_URI_PREFIX: &str = "zotero://open-pdf/library/items/";
const INITIAL_RETRY: Duration = Duration::from_secs(16);
const MAX_RETRY: Duration = Duration::from_secs(60);
const COMPLETION_LIMIT: usize = 100;

pub(crate) struct Backend {
    shared: Arc<Shared>,
    interval: Duration,
    polling: OnceLock<JoinHandle<()>>,
    versioned_edits: OnceLock<bool>,
}

struct Shared {
    client: Client,
    documents: RwLock<HashMap<Uri, Arc<Document>>>,
    index: RwLock<Option<Arc<Index>>>,
    source: Mutex<RefreshState>,
    wake: Notify,
    publishing: Mutex<()>,
}

struct RefreshState {
    source: zotero::Source,
    retry: Option<(Instant, Duration)>,
}

struct Document {
    syntax: Syntax,
    text: String,
    version: i32,
    lines: Vec<usize>,
}

impl Document {
    fn new(syntax: Syntax, text: String, version: i32) -> Self {
        let lines = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Self {
            syntax,
            text,
            version,
            lines,
        }
    }

    fn line_bounds(&self, line: usize) -> Option<Bytes<usize>> {
        let start = *self.lines.get(line)?;
        let end = self.lines.get(line + 1).copied().unwrap_or(self.text.len());
        let content = &self.text[start..end];
        let content = content.strip_suffix('\n').unwrap_or(content);
        let content = content.strip_suffix('\r').unwrap_or(content);
        Some(start..start + content.len())
    }

    fn offset(&self, position: Position) -> Option<usize> {
        let bounds = self.line_bounds(position.line as usize)?;
        let target = position.character as usize;
        let mut count = 0;
        for (offset, ch) in self.text[bounds.clone()].char_indices() {
            if count == target {
                return Some(bounds.start + offset);
            }
            count += ch.len_utf16();
            if count > target {
                return None;
            }
        }
        Some(bounds.end)
    }

    fn position(&self, offset: usize) -> Position {
        let line = self.lines.partition_point(|&start| start <= offset) - 1;
        let character = self.text[self.lines[line]..offset].encode_utf16().count();
        Position::new(line as u32, character as u32)
    }

    fn range(&self, span: Bytes<usize>) -> Range {
        Range::new(self.position(span.start), self.position(span.end))
    }

    fn at(&self, selection: Bytes<usize>) -> Option<Citation<'_>> {
        parser::citations(&self.text, self.syntax)
            .into_iter()
            .find(|citation| {
                citation.span.start <= selection.end && selection.start <= citation.span.end
            })
    }

    fn block_completion(&self, span: &Bytes<usize>, quote: &str) -> String {
        let bounds = self
            .line_bounds(self.position(span.start).line as usize)
            .expect("known line");
        let before = &self.text[bounds.start..span.start];
        let after = &self.text[span.end..bounds.end];
        let prefix = if before.is_empty() { "" } else { "\n\n" };
        let suffix = if after.trim().is_empty() {
            "\n"
        } else {
            "\n\n"
        };
        format!("{prefix}{quote}{suffix}")
    }
}

impl Backend {
    pub(crate) fn new(client: Client, source: zotero::Source, interval: Duration) -> Self {
        let index = RwLock::new(source.cached_index());
        let shared = Arc::new(Shared {
            client,
            documents: RwLock::default(),
            index,
            source: Mutex::new(RefreshState {
                source,
                retry: None,
            }),
            wake: Notify::new(),
            publishing: Mutex::new(()),
        });
        Self {
            shared,
            interval,
            polling: OnceLock::new(),
            versioned_edits: OnceLock::new(),
        }
    }

    fn annotation_action(
        &self,
        uri: &Uri,
        doc: &Document,
        position: Position,
        title: String,
        text: String,
    ) -> CodeActionOrCommand {
        let edit = TextEdit::new(Range::new(position, position), format!("\n\n{text}\n"));
        let edit = if self.versioned_edits.get() == Some(&true) {
            WorkspaceEdit {
                document_changes: Some(DocumentChanges::Edits(vec![TextDocumentEdit {
                    text_document: OptionalVersionedTextDocumentIdentifier {
                        uri: uri.clone(),
                        version: Some(doc.version),
                    },
                    edits: vec![OneOf::Left(edit)],
                }])),
                ..WorkspaceEdit::default()
            }
        } else {
            WorkspaceEdit::new(HashMap::from([(uri.clone(), vec![edit])]))
        };
        CodeAction {
            title,
            edit: Some(edit),
            ..CodeAction::default()
        }
        .into()
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        if let Some(task) = self.polling.get() {
            task.abort();
        }
    }
}

impl Shared {
    fn document(&self, uri: &Uri) -> Option<Arc<Document>> {
        self.documents
            .read()
            .expect("document lock")
            .get(uri)
            .cloned()
    }

    fn index(&self) -> Option<Arc<Index>> {
        self.index.read().expect("index lock").clone()
    }

    async fn refresh(&self, force: bool) -> std::result::Result<(), String> {
        let requested = force.then(Instant::now);
        let mut state = self.source.lock().await;
        if !force && state.retry.is_some_and(|(at, _)| Instant::now() < at) {
            return Ok(());
        }
        match state.source.refresh(requested).await {
            Ok(index) => {
                state.retry = None;
                if let Some(index) = index {
                    *self.index.write().expect("index lock") = Some(index);
                    // Keep the source lock until the index swap, so a concurrent
                    // refresh cannot overwrite a newer index with an older one.
                    drop(state);
                    self.publish(None).await;
                }
                Ok(())
            }
            Err(err) => {
                let message = err.to_string();
                let delay = match state.retry {
                    Some((_, previous)) => (previous * 2).min(MAX_RETRY),
                    None => {
                        eprintln!("zotero-lsp: sync failed: {message}");
                        INITIAL_RETRY
                    }
                };
                state.retry = Some((Instant::now() + delay, delay));
                Err(message)
            }
        }
    }

    async fn publish(&self, only: Option<&Uri>) {
        let _publishing = self.publishing.lock().await;
        let docs: Vec<_> = {
            let docs = self.documents.read().expect("document lock");
            match only {
                Some(uri) => vec![(uri.clone(), docs.get(uri).cloned())],
                None => docs
                    .iter()
                    .map(|(uri, doc)| (uri.clone(), Some(doc.clone())))
                    .collect(),
            }
        };
        let index = self.index();
        for (uri, doc) in docs {
            let diagnostics = match (&doc, &index) {
                (Some(doc), Some(index)) => diagnostics(doc, index),
                _ => Vec::new(),
            };
            self.client
                .publish_diagnostics(uri, diagnostics, doc.as_ref().map(|d| d.version))
                .await;
        }
    }
}

impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let versioned_edits = params
            .capabilities
            .workspace
            .and_then(|w| w.workspace_edit)
            .and_then(|e| e.document_changes)
            .unwrap_or_default();
        let _ = self.versioned_edits.set(versioned_edits);
        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                position_encoding: Some(PositionEncodingKind::UTF16),
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::FULL),
                        save: Some(TextDocumentSyncSaveOptions::Supported(true)),
                        ..TextDocumentSyncOptions::default()
                    },
                )),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(
                        ["@", "{", "<", "#", ",", ";", ":"]
                            .map(str::to_owned)
                            .to_vec(),
                    ),
                    ..CompletionOptions::default()
                }),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                document_link_provider: Some(DocumentLinkOptions {
                    resolve_provider: None,
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                }),
                code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
                execute_command_provider: Some(ExecuteCommandOptions {
                    commands: [OPEN_ITEM, OPEN_PDF, REFRESH].map(str::to_owned).to_vec(),
                    ..ExecuteCommandOptions::default()
                }),
                ..ServerCapabilities::default()
            },
            server_info: Some(ServerInfo {
                name: "zotero-lsp".into(),
                version: Some(env!("CARGO_PKG_VERSION").into()),
            }),
            ..InitializeResult::default()
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        let shared = self.shared.clone();
        let interval = self.interval;
        self.polling.get_or_init(|| {
            tokio::spawn(async move {
                loop {
                    let _ = shared.refresh(false).await;
                    if interval.is_zero() {
                        shared.wake.notified().await;
                    } else {
                        tokio::select! {
                            _ = shared.wake.notified() => {},
                            _ = tokio::time::sleep(interval) => {},
                        }
                    }
                }
            })
        });
    }

    async fn shutdown(&self) -> Result<()> {
        if let Some(task) = self.polling.get() {
            task.abort();
        }
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let TextDocumentItem {
            uri,
            language_id,
            version,
            text,
        } = params.text_document;
        let path = uri.path();
        let Some(syntax) = parser::syntax(&language_id, path.as_str()) else {
            return;
        };
        self.shared
            .documents
            .write()
            .expect("document lock")
            .insert(uri.clone(), Arc::new(Document::new(syntax, text, version)));
        self.shared.publish(Some(&uri)).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let VersionedTextDocumentIdentifier { uri, version } = params.text_document;
        let Some(change) = params
            .content_changes
            .into_iter()
            .rev()
            .find(|c| c.range.is_none())
        else {
            return;
        };
        {
            let mut docs = self.shared.documents.write().expect("document lock");
            let Some(doc) = docs.get_mut(&uri) else {
                return;
            };
            if version <= doc.version {
                return;
            }
            *doc = Arc::new(Document::new(doc.syntax, change.text, version));
        }
        self.shared.publish(Some(&uri)).await;
    }

    async fn did_save(&self, _: DidSaveTextDocumentParams) {
        self.shared.wake.notify_one();
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        self.shared
            .documents
            .write()
            .expect("document lock")
            .remove(&uri);
        self.shared.publish(Some(&uri)).await;
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let TextDocumentPositionParams {
            text_document,
            position,
        } = params.text_document_position;
        let Some(doc) = self.shared.document(&text_document.uri) else {
            return Ok(None);
        };
        let Some(index) = self.shared.index() else {
            return Ok(None);
        };
        let Some(offset) = doc.offset(position) else {
            return Ok(None);
        };
        let Some(context) = parser::completion(&doc.text, doc.syntax, offset) else {
            return Ok(None);
        };
        let range = doc.range(context.span.clone());
        if range.start.line != range.end.line || range.start.line != position.line {
            return Ok(None);
        }
        let items = if let Some(key) = context.annotation_key {
            let Some(item) = index.find(key) else {
                return Ok(None);
            };
            let typed = &doc.text[context.span.start..offset];
            index
                .search_annotations(item, context.query, COMPLETION_LIMIT)
                .into_iter()
                .enumerate()
                .map(|(rank, note)| {
                    let label = annotation_label(&note.text, &note.comment);
                    CompletionItem {
                        filter_text: Some(format!(
                            "{typed} {label} {} {}",
                            note.text, note.comment
                        )),
                        label,
                        detail: Some(format!("页 {}", note.page_label)),
                        kind: Some(CompletionItemKind::TEXT),
                        sort_text: Some(format!("{rank:04}")),
                        text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                            range,
                            doc.block_completion(&context.span, &render::annotation(note)),
                        ))),
                        ..CompletionItem::default()
                    }
                })
                .collect()
        } else {
            index
                .search(context.query, COMPLETION_LIMIT)
                .into_iter()
                .enumerate()
                .map(|(rank, item)| CompletionItem {
                    label: item.citekey.clone(),
                    detail: Some(format!("{} · {} {}", item.title, item.authors, item.year)),
                    // Some editors prefix-filter even when the server ranked the results.
                    filter_text: Some(if context.query.is_empty() {
                        item.filter_text.clone()
                    } else {
                        format!("{} {}", context.query, item.filter_text)
                    }),
                    kind: Some(CompletionItemKind::REFERENCE),
                    sort_text: Some(format!("{rank:04}")),
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(
                        range,
                        item.citekey.clone(),
                    ))),
                    ..CompletionItem::default()
                })
                .collect()
        };
        Ok(Some(CompletionResponse::List(CompletionList {
            is_incomplete: true,
            items,
        })))
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let TextDocumentPositionParams {
            text_document,
            position,
        } = params.text_document_position_params;
        let Some(doc) = self.shared.document(&text_document.uri) else {
            return Ok(None);
        };
        let Some(index) = self.shared.index() else {
            return Ok(None);
        };
        let Some(cite) = doc
            .offset(position)
            .and_then(|offset| doc.at(offset..offset))
        else {
            return Ok(None);
        };
        let Some(item) = index.find(cite.token) else {
            return Ok(None);
        };
        let note = if cite.kind == CitationKind::Uri {
            index.annotation_for_uri(item, cite.token)
        } else {
            None
        };
        Ok(Some(Hover {
            range: Some(doc.range(cite.span)),
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: render::hover(item, note),
            }),
        }))
    }

    async fn document_link(&self, params: DocumentLinkParams) -> Result<Option<Vec<DocumentLink>>> {
        let Some(doc) = self.shared.document(&params.text_document.uri) else {
            return Ok(None);
        };
        let index = self.shared.index();
        let links = parser::citations(&doc.text, doc.syntax)
            .into_iter()
            .filter_map(|cite| {
                let target = match cite.kind {
                    CitationKind::Key => index
                        .as_ref()?
                        .find(cite.token)?
                        .select_uri()
                        .parse()
                        .ok()?,
                    CitationKind::Uri => cite.token.parse().ok()?,
                };
                Some(DocumentLink {
                    range: doc.range(cite.span),
                    target: Some(target),
                    tooltip: None,
                    data: None,
                })
            })
            .collect();
        Ok(Some(links))
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        if params.context.only.is_some() {
            return Ok(None);
        }
        let uri = &params.text_document.uri;
        let Some(doc) = self.shared.document(uri) else {
            return Ok(None);
        };
        let Some(index) = self.shared.index() else {
            return Ok(None);
        };
        let Some(start) = doc.offset(params.range.start) else {
            return Ok(None);
        };
        let Some(end) = doc.offset(params.range.end) else {
            return Ok(None);
        };
        let Some(cite) = doc.at(start..end) else {
            return Ok(None);
        };
        let Some(item) = index.find(cite.token) else {
            return Ok(None);
        };
        let mut actions = Vec::with_capacity(item.annotations.len() + 3);
        if cite.kind == CitationKind::Uri && cite.token.starts_with(PDF_URI_PREFIX) {
            actions.push(open_action(
                "在 Zotero 中打开链接中的 PDF 位置",
                OPEN_PDF,
                cite.token,
            ));
        } else if item.pdf_uri().is_some() {
            actions.push(open_action("在 Zotero 中打开 PDF", OPEN_PDF, &item.key));
        }
        actions.push(open_action("在 Zotero 中定位条目", OPEN_ITEM, &item.key));
        if !item.annotations.is_empty() {
            let line = doc.position(cite.span.end).line as usize;
            let position = doc.position(doc.line_bounds(line).expect("known line").end);
            actions.push(self.annotation_action(
                uri,
                &doc,
                position,
                "插入全部批注".into(),
                render::annotation_edit(&item.annotations, doc.syntax),
            ));
            actions.extend(item.annotations.iter().map(|note| {
                self.annotation_action(
                    uri,
                    &doc,
                    position,
                    format!("插入批注 · {}", annotation_label(&note.text, &note.comment)),
                    render::annotation_edit(std::slice::from_ref(note), doc.syntax),
                )
            }));
        }
        Ok(Some(actions))
    }

    async fn execute_command(&self, params: ExecuteCommandParams) -> Result<Option<Value>> {
        match params.command.as_str() {
            REFRESH if params.arguments.is_empty() => {
                let shared = self.shared.clone();
                tokio::spawn(async move { shared.refresh(true).await })
                    .await
                    .map_err(|err| command_error(err.to_string()))?
                    .map_err(command_error)?;
            }
            OPEN_ITEM | OPEN_PDF => {
                let [Value::String(key)] = params.arguments.as_slice() else {
                    return Err(Error::invalid_params("expected Zotero item key"));
                };
                let index = self
                    .shared
                    .index()
                    .ok_or_else(|| Error::invalid_params("no Zotero index"))?;
                let item = index
                    .find(key)
                    .ok_or_else(|| Error::invalid_params("unknown Zotero item"))?;
                let uri;
                let target = match params.command.as_str() {
                    OPEN_PDF if key.starts_with(PDF_URI_PREFIX) => key.as_str(),
                    OPEN_PDF => {
                        uri = item
                            .pdf_uri()
                            .ok_or_else(|| Error::invalid_params("item has no PDF"))?;
                        &uri
                    }
                    _ => {
                        uri = item.select_uri();
                        &uri
                    }
                };
                zotero::open_uri(target)
                    .await
                    .map_err(|err| command_error(err.to_string()))?;
            }
            _ => return Err(Error::invalid_params("unknown Zotero command or arguments")),
        }
        Ok(None)
    }
}

fn command_error(message: String) -> Error {
    Error {
        message: message.into(),
        ..Error::internal_error()
    }
}

fn open_action(title: &str, command: &str, target: &str) -> CodeActionOrCommand {
    CodeActionOrCommand::Command(Command::new(
        title.to_owned(),
        command.to_owned(),
        Some(vec![Value::String(target.to_owned())]),
    ))
}

fn annotation_label(text: &str, comment: &str) -> String {
    let text = if text.trim().is_empty() {
        comment
    } else {
        text
    };
    let mut chars = text.trim().chars();
    let mut label: String = chars
        .by_ref()
        .take(80)
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    if chars.next().is_some() {
        label.push('…');
    }
    label
}

fn diagnostics(doc: &Document, index: &Index) -> Vec<Diagnostic> {
    parser::citations(&doc.text, doc.syntax)
        .into_iter()
        .filter_map(|cite| {
            if !cite.explicit
                || (cite.kind == CitationKind::Uri
                    && !cite.token.starts_with("zotero://select/library/items/")
                    && !cite.token.starts_with(PDF_URI_PREFIX))
                || index.find(cite.token).is_some()
            {
                return None;
            }
            Some(Diagnostic {
                range: doc.range(cite.span),
                severity: Some(DiagnosticSeverity::HINT),
                source: Some("zotero-lsp".into()),
                message: format!("未在 Zotero 个人文库中找到 {}", cite.token),
                ..Diagnostic::default()
            })
        })
        .collect()
}
