use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range as Bytes;
use std::sync::atomic::{AtomicBool, Ordering};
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
use crate::uri::{Link, Target};
use crate::{bibliography, render, zotero};

const OPEN_ITEM: &str = "zotero.openItem";
const OPEN_PDF: &str = "zotero.openPdf";
const REFRESH: &str = "zotero.refresh";
const OPEN_KIND: CodeActionKind = CodeActionKind::new("zotero.open");
const INSERT_KIND: CodeActionKind = CodeActionKind::new("zotero.insertAnnotation");
const INITIAL_RETRY: Duration = Duration::from_secs(16);
const MAX_RETRY: Duration = Duration::from_secs(60);
const COMPLETION_LIMIT: usize = 100;

pub(crate) struct Backend {
    shared: Arc<Shared>,
    interval: Duration,
    polling: OnceLock<JoinHandle<()>>,
    versioned_edits: OnceLock<bool>,
    literal_actions: OnceLock<bool>,
}

struct Shared {
    client: Client,
    documents: RwLock<HashMap<Uri, Arc<Document>>>,
    index: RwLock<Option<Arc<Index>>>,
    source: Arc<Mutex<RefreshState>>,
    wake: Notify,
    publishing: Mutex<()>,
    diagnostics_enabled: AtomicBool,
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
    citations: Vec<Citation>,
}

impl Document {
    fn new(syntax: Syntax, text: String, version: i32) -> Self {
        let lines = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Self {
            citations: parser::citations(&text, syntax),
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

    fn token(&self, cite: &Citation) -> Cow<'_, str> {
        let token = &self.text[cite.span.clone()];
        if self.syntax == Syntax::Latex && cite.kind == CitationKind::Uri && token.contains("\\&") {
            Cow::Owned(token.replace("\\&", "&"))
        } else {
            Cow::Borrowed(token)
        }
    }

    fn at(&self, selection: Bytes<usize>) -> Option<&Citation> {
        self.citations.iter().find(|citation| {
            let mut start = citation.span.start;
            if citation.kind == CitationKind::Key && self.text[..start].ends_with('@') {
                start -= 1;
            }
            if selection.is_empty() {
                start <= selection.start && selection.start <= citation.span.end
            } else {
                start < selection.end && selection.start < citation.span.end
            }
        })
    }

    fn key_at(&self, position: Position) -> Option<&str> {
        let offset = self.offset(position)?;
        let citation = self.at(offset..offset)?;
        (citation.kind == CitationKind::Key).then(|| &self.text[citation.span.clone()])
    }

    fn occurrences(&self, key: &str) -> impl Iterator<Item = Range> {
        self.citations
            .iter()
            .filter(move |cite| {
                cite.kind == CitationKind::Key && &self.text[cite.span.clone()] == key
            })
            .map(|cite| self.range(cite.span.clone()))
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
        // Select cache slices only after applying the client's initialization options.
        let shared = Arc::new(Shared {
            client,
            documents: RwLock::default(),
            index: RwLock::default(),
            source: Arc::new(Mutex::new(RefreshState {
                source,
                retry: None,
            })),
            wake: Notify::new(),
            publishing: Mutex::new(()),
            diagnostics_enabled: AtomicBool::new(true),
        });
        Self {
            shared,
            interval,
            polling: OnceLock::new(),
            versioned_edits: OnceLock::new(),
            literal_actions: OnceLock::new(),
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
            kind: Some(INSERT_KIND),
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
    fn configure(&self, settings: &Value) -> bool {
        let settings = settings.get("zotero").unwrap_or(settings);
        let Some(enabled) = settings.get("diagnostics").and_then(Value::as_bool) else {
            return false;
        };
        self.diagnostics_enabled.swap(enabled, Ordering::Relaxed) != enabled
    }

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

    async fn refresh(self: &Arc<Self>, force: bool) -> std::result::Result<(), String> {
        let requested = force.then(Instant::now);
        let mut state = self.source.clone().lock_owned().await;
        if !force && state.retry.is_some_and(|(at, _)| Instant::now() < at) {
            return Ok(());
        }
        match state.source.refresh(requested).await {
            Ok(change) => {
                state.retry = None;
                if change == zotero::Refresh::Unchanged {
                    return Ok(());
                }
                // Network reads are cancellable. Once every page is validated,
                // finish the disk and index swap together even if the request
                // is cancelled. Hold the refresh lock, not the editor's read lock.
                let shared = self.clone();
                tokio::task::spawn_blocking(move || {
                    state.source.persist();
                    if change == zotero::Refresh::Reindex {
                        let index = state.source.cached_index();
                        *shared.index.write().expect("index lock") = index;
                    }
                })
                .await
                .map_err(|err| err.to_string())?;
                if change == zotero::Refresh::Reindex {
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
                (Some(doc), Some(index)) if self.diagnostics_enabled.load(Ordering::Relaxed) => {
                    diagnostics(doc, index)
                }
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
        {
            let mut state = self.shared.source.lock().await;
            if let Some(options) = params.initialization_options {
                self.shared.configure(&options);
                state
                    .source
                    .configure_groups(options.get("zotero").unwrap_or(&options))
                    .map_err(|err| Error::invalid_params(err.to_string()))?;
            }
            *self.shared.index.write().expect("index lock") = state.source.cached_index();
        }
        let versioned_edits = params
            .capabilities
            .workspace
            .and_then(|w| w.workspace_edit)
            .and_then(|e| e.document_changes)
            .unwrap_or_default();
        let _ = self.versioned_edits.set(versioned_edits);
        let literal_actions = params
            .capabilities
            .text_document
            .and_then(|doc| doc.code_action)
            .and_then(|actions| actions.code_action_literal_support)
            .is_some();
        let _ = self.literal_actions.set(literal_actions);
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
                document_symbol_provider: Some(OneOf::Left(true)),
                definition_provider: Some(OneOf::Left(true)),
                references_provider: Some(OneOf::Left(true)),
                document_highlight_provider: Some(OneOf::Left(true)),
                document_link_provider: Some(DocumentLinkOptions {
                    resolve_provider: None,
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                }),
                code_action_provider: Some(if literal_actions {
                    CodeActionProviderCapability::Options(CodeActionOptions {
                        code_action_kinds: Some(vec![OPEN_KIND, INSERT_KIND]),
                        ..CodeActionOptions::default()
                    })
                } else {
                    CodeActionProviderCapability::Simple(true)
                }),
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

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        if self.shared.configure(&params.settings) {
            self.shared.publish(None).await;
        }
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
                    let label = annotation_label(note);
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
        let token = doc.token(cite);
        let Some(item) = index.find(&token) else {
            return Ok(None);
        };
        let default_pdf;
        let (note, pdf) = if matches!(
            Link::parse(&token).map(|link| link.target),
            Some(Target::Pdf { .. })
        ) {
            (index.annotation_for_uri(item, &token), Some(token.as_ref()))
        } else {
            default_pdf = item.pdf_uri();
            (None, default_pdf.as_deref())
        };
        Ok(Some(Hover {
            range: Some(doc.range(cite.span.clone())),
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: render::hover(item, note, pdf),
            }),
        }))
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let Some(doc) = self.shared.document(&params.text_document.uri) else {
            return Ok(None);
        };
        let index = self.shared.index();
        let symbols = doc
            .citations
            .iter()
            .filter(|cite| cite.kind == CitationKind::Key)
            .map(|cite| {
                let key = &doc.text[cite.span.clone()];
                let detail = match index.as_ref().and_then(|idx| idx.find(key)) {
                    Some(item) => format!("{} ({}) · {}", item.authors, item.year, item.title),
                    None => "[unresolved]".into(),
                };
                let range = doc.range(cite.span.clone());
                #[allow(deprecated)] // ls-types requires the legacy field even when omitted.
                DocumentSymbol {
                    name: key.into(),
                    detail: Some(detail),
                    kind: SymbolKind::KEY,
                    tags: None,
                    deprecated: None,
                    range,
                    selection_range: range,
                    children: None,
                }
            })
            .collect();
        Ok(Some(DocumentSymbolResponse::Nested(symbols)))
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let params = params.text_document_position_params;
        let uri = &params.text_document.uri;
        let Some(doc) = self.shared.document(uri) else {
            return Ok(None);
        };
        let Some(key) = doc.key_at(params.position) else {
            return Ok(None);
        };
        Ok(bibliography::definition(uri, &doc.text, doc.syntax, key)
            .await
            .map(GotoDefinitionResponse::Scalar))
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let params = params.text_document_position;
        let uri = params.text_document.uri;
        let Some(doc) = self.shared.document(&uri) else {
            return Ok(None);
        };
        let Some(key) = doc.key_at(params.position) else {
            return Ok(None);
        };
        // A bibliography entry is not a declaration in this manuscript.
        Ok(Some(
            doc.occurrences(key)
                .map(|range| Location {
                    uri: uri.clone(),
                    range,
                })
                .collect(),
        ))
    }

    async fn document_highlight(
        &self,
        params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        let params = params.text_document_position_params;
        let Some(doc) = self.shared.document(&params.text_document.uri) else {
            return Ok(None);
        };
        let Some(key) = doc.key_at(params.position) else {
            return Ok(None);
        };
        Ok(Some(
            doc.occurrences(key)
                .map(|range| DocumentHighlight {
                    range,
                    kind: Some(DocumentHighlightKind::READ),
                })
                .collect(),
        ))
    }

    async fn document_link(&self, params: DocumentLinkParams) -> Result<Option<Vec<DocumentLink>>> {
        let Some(doc) = self.shared.document(&params.text_document.uri) else {
            return Ok(None);
        };
        let index = self.shared.index();
        let links = doc
            .citations
            .iter()
            .filter_map(|cite| {
                let token = doc.token(cite);
                let target = match cite.kind {
                    CitationKind::Key => index.as_ref()?.find(&token)?.select_uri().parse().ok()?,
                    CitationKind::Uri => {
                        Link::parse(&token)?;
                        token.parse().ok()?
                    }
                };
                Some(DocumentLink {
                    range: doc.range(cite.span.clone()),
                    target: Some(target),
                    tooltip: None,
                    data: None,
                })
            })
            .collect();
        Ok(Some(links))
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        let literal = self.literal_actions.get() == Some(&true);
        let wants = |kind: CodeActionKind| {
            params.context.only.as_ref().is_none_or(|only| {
                only.is_empty()
                    || only
                        .iter()
                        .any(|filter| matches!(filter.as_str(), "" | "zotero") || *filter == kind)
            })
        };
        let open = wants(OPEN_KIND);
        let insert = literal && wants(INSERT_KIND);
        if !open && !insert {
            return Ok(None);
        }
        let uri = &params.text_document.uri;
        let Some(doc) = self.shared.document(uri) else {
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
        let token = doc.token(cite);
        let link = Link::parse(&token);
        let mut actions = Vec::new();
        if open && matches!(link.map(|l| l.target), Some(Target::Pdf { .. })) {
            actions.push(open_action(
                literal,
                "在 Zotero 中打开链接中的 PDF 位置",
                OPEN_PDF,
                &token,
            ));
        }
        let index = self.shared.index();
        let Some(item) = index.as_ref().and_then(|index| index.find(&token)) else {
            // A validated explicit URI also works without a cached library.
            if open && matches!(link.map(|l| l.target), Some(Target::Select)) {
                actions.push(open_action(
                    literal,
                    "在 Zotero 中定位条目",
                    OPEN_ITEM,
                    &token,
                ));
            }
            return Ok((!actions.is_empty()).then_some(actions));
        };
        if open {
            if actions.is_empty()
                && let Some(pdf) = item.pdf_uri()
            {
                actions.push(open_action(literal, "在 Zotero 中打开 PDF", OPEN_PDF, &pdf));
            }
            actions.push(open_action(
                literal,
                "在 Zotero 中定位条目",
                OPEN_ITEM,
                &item.select_uri(),
            ));
        }
        if insert && !item.annotations.is_empty() {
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
                    format!("插入批注 · {}", annotation_label(note)),
                    render::annotation_edit(std::slice::from_ref(note), doc.syntax),
                )
            }));
        }
        Ok((!actions.is_empty()).then_some(actions))
    }

    async fn execute_command(&self, params: ExecuteCommandParams) -> Result<Option<Value>> {
        match params.command.as_str() {
            REFRESH if params.arguments.is_empty() => {
                self.shared.refresh(true).await.map_err(command_error)?;
            }
            OPEN_ITEM | OPEN_PDF => {
                let [Value::String(key)] = params.arguments.as_slice() else {
                    return Err(Error::invalid_params("expected Zotero item key"));
                };
                let resolved;
                let target = match (params.command.as_str(), Link::parse(key).map(|l| l.target)) {
                    (OPEN_PDF, Some(Target::Pdf { .. })) | (OPEN_ITEM, Some(Target::Select)) => {
                        key.as_str()
                    }
                    (_, Some(_)) => return Err(Error::invalid_params("wrong Zotero URI action")),
                    (command, None) => {
                        let index = self
                            .shared
                            .index()
                            .ok_or_else(|| Error::invalid_params("no Zotero index"))?;
                        let item = index
                            .find(key)
                            .ok_or_else(|| Error::invalid_params("unknown Zotero item"))?;
                        resolved = if command == OPEN_PDF {
                            item.pdf_uri()
                                .ok_or_else(|| Error::invalid_params("item has no PDF"))?
                        } else {
                            item.select_uri()
                        };
                        &resolved
                    }
                };
                zotero::open_uri(target)
                    .await
                    .map_err(|err| command_error(err.to_string()))?;
                return Ok(Some(Value::String(target.to_owned())));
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

fn open_action(literal: bool, title: &str, command: &str, target: &str) -> CodeActionOrCommand {
    let command = Command::new(
        title.to_owned(),
        command.to_owned(),
        Some(vec![Value::String(target.to_owned())]),
    );
    if !literal {
        return CodeActionOrCommand::Command(command);
    }
    CodeAction {
        title: title.to_owned(),
        kind: Some(OPEN_KIND),
        command: Some(command),
        ..CodeAction::default()
    }
    .into()
}

fn annotation_label(note: &crate::index::Annotation) -> String {
    let text = if !note.text.trim().is_empty() {
        &note.text
    } else if !note.comment.trim().is_empty() {
        &note.comment
    } else {
        return format!("批注 {}", note.key);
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
    doc.citations
        .iter()
        .filter_map(|cite| {
            let token = doc.token(cite);
            if (cite.kind == CitationKind::Uri
                && Link::parse(&token).is_none_or(|link| !index.has_library(link.library)))
                || index.find(&token).is_some()
            {
                return None;
            }
            Some(Diagnostic {
                range: doc.range(cite.span.clone()),
                severity: Some(DiagnosticSeverity::WARNING),
                source: Some("zotero-lsp".into()),
                message: format!("未在 Zotero 本地索引中找到 {token}"),
                ..Diagnostic::default()
            })
        })
        .collect()
}
