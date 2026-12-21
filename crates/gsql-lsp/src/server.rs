//! The language server: message loop, document store and request dispatch.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tree_sitter::Parser;

use crate::analysis::Analysis;
use crate::document::Document;
use crate::features::{self, Config, Snapshot, autocorrect};
use crate::lsp::markup::ClientFormats;
use crate::lsp::transport::{Message, read_message, write_message};
use crate::lsp::types::*;
use crate::syntax;
use crate::text::PositionEncoding;
use crate::uri;
use crate::util::push_unique;
use crate::workspace::{self, FileIndex, Workspace};

/// What a scan of workspace folders found.
struct Scan {
    /// The folders that were scanned.
    roots: Vec<PathBuf>,
    /// The number of the last change on disk when the scan began (see
    /// `Server::changed_in_scan`).
    began: u64,
    files: Vec<FileIndex>,
    /// The files (by key) that were left out for the limit on their number.
    left_out: HashSet<String>,
    /// What was left out, if anything.
    warning: Option<String>,
}

impl Scan {
    /// Indexes the files that a scan of `roots` reports.
    fn of(
        roots: Vec<PathBuf>,
        began: u64,
        report: workspace::ScanReport,
        encoding: PositionEncoding,
    ) -> Scan {
        Scan {
            roots,
            began,
            files: workspace::index_files(&report.files, encoding)
                .into_iter()
                .flatten()
                .collect(),
            left_out: report
                .left_out
                .iter()
                .map(|path| uri::key(&uri::from_path(path)))
                .collect(),
            warning: report.warning(),
        }
    }
}

enum Event {
    Message(Message),
    Indexed(Scan),
    /// The indexer has read files that changed on disk (see
    /// `Server::merge_changes`).
    Changed,
    Eof,
}

/// A file that the client saw change on disk.
struct FileChange {
    uri: String,
    /// `None` when the file was deleted.
    path: Option<PathBuf>,
}

/// Files that changed on disk, in the order the client named them, each with
/// its index as it is now (`None`: deleted, or it cannot be read).
type Reindexed = Vec<(FileChange, Option<FileIndex>)>;

/// Reads the files again, on several threads (see `workspace::index_files`).
fn index_changes(
    mut changes: Vec<FileChange>,
    encoding: PositionEncoding,
) -> Reindexed {
    // A file larger than scans index leaves the index like a deleted one.
    for change in &mut changes {
        if change
            .path
            .as_deref()
            .is_some_and(workspace::too_large)
        {
            change.path = None;
        }
    }
    let paths: Vec<PathBuf> = changes
        .iter()
        .filter_map(|change| change.path.clone())
        .collect();
    let mut indexes = workspace::index_files(&paths, encoding).into_iter();
    changes
        .into_iter()
        .map(|change| {
            let index = change
                .path
                .as_ref()
                .and_then(|_| indexes.next().flatten());
            (change, index)
        })
        .collect()
}

/// The thread that indexes again the files that changed on disk, so that
/// the one that answers the client does not wait for the disk and the
/// parser. It takes what one notification names after the other: what was
/// read last is merged last.
struct Indexer {
    changes: Sender<Vec<FileChange>>,
    reindexed: mpsc::Receiver<Reindexed>,
    /// How many notifications were given whose files are not merged yet.
    running: usize,
}

impl Indexer {
    /// Starts the thread; `None` when the system has none to give.
    fn start(
        events: Sender<Event>,
        encoding: PositionEncoding,
    ) -> Option<Indexer> {
        let (changes, given) = mpsc::channel::<Vec<FileChange>>();
        let (read, reindexed) = mpsc::channel();
        thread::Builder::new()
            .name("gsql-lsp-indexer".into())
            .stack_size(crate::STACK_SIZE)
            .spawn(move || {
                for changes in given {
                    // The files first, then the word that they are there.
                    if read
                        .send(index_changes(changes, encoding))
                        .is_err()
                        || events.send(Event::Changed).is_err()
                    {
                        return;
                    }
                }
            })
            .ok()?;
        Some(Indexer {
            changes,
            reindexed,
            running: 0,
        })
    }

    /// The files of the next notification: once they are read with `wait`,
    /// else if they are read already.
    fn take(&mut self, wait: bool) -> Option<Reindexed> {
        let reindexed = if !wait {
            self.reindexed.try_recv().ok()
        } else if self.running > 0 {
            self.reindexed.recv().ok()
        } else {
            return None;
        };
        match &reindexed {
            Some(_) => self.running = self.running.saturating_sub(1),
            // (The thread is gone, and what it was reading with it.)
            None if wait => self.running = 0,
            None => {}
        }
        reindexed
    }
}

/// How long the client has to be silent before an edit that leaves syntax
/// errors is analyzed completely (see `Server::settle`): longer than the gap
/// between two keys of a word, shorter than a pause to think.
const SETTLE_DELAY: Duration = Duration::from_millis(120);

/// How many times in a row the complete analysis of the same text gives way to
/// input before it runs to the end whatever arrives.
const MAX_GIVE_WAYS: u8 = 4;

/// Requests answered from the text of a document and its analysis alone:
/// they need neither its diagnostics nor the positions that the workspace
/// index holds, so they do not wait for the complete analysis of an edit
/// (see `Server::settle`). An editor sends them with every key.
fn needs_only_the_text(method: &str) -> bool {
    matches!(
        method,
        "textDocument/completion"
            | "textDocument/signatureHelp"
            | "textDocument/semanticTokens/full"
            | "textDocument/semanticTokens/range"
            | "textDocument/inlayHint"
            | "textDocument/documentSymbol"
            | "textDocument/foldingRange"
            | "textDocument/selectionRange"
            | "textDocument/documentLink"
            | "textDocument/formatting"
            | "textDocument/rangeFormatting"
            | "shutdown"
    )
}

/// Notifications that change what the documents are analyzed against (the
/// other files, the settings) or that take a document away: an edit made
/// before them is analyzed completely first.
fn changes_what_is_analyzed(method: &str) -> bool {
    matches!(
        method,
        "textDocument/didOpen"
            | "textDocument/didClose"
            | "workspace/didChangeWatchedFiles"
            | "workspace/didChangeConfiguration"
            | "workspace/didChangeWorkspaceFolders"
    )
}

/// Notifications that take files out of the index, or put one in as it is
/// on disk now: what is still being read of the files that changed on disk
/// is merged first (see `Server::await_changes`), not over it afterwards.
fn changes_what_is_indexed(method: &str) -> bool {
    matches!(
        method,
        "textDocument/didClose" | "workspace/didChangeWorkspaceFolders"
    )
}

struct OpenDocument {
    document: Document,
    analysis: Analysis,
    /// Whether `analysis` is of the text as it is now.
    analyzed: bool,
    /// The diagnostics last published, with the document version they are for.
    diagnostics: Option<(i32, Vec<Diagnostic>)>,
    /// A hash of the semantic tokens the client has for the text as it is now:
    /// those last sent, unless the text changed since or the client was asked
    /// to request them again.
    tokens_sent: Option<u64>,
    /// The loose project folder last indexed for the document.
    loose_dir: Option<PathBuf>,
    /// A scan found the file of the document: it was in the index when the
    /// document was opened, or a scan of workspace folders has found it
    /// since. (By whatever path: see `Workspace::scans`.)
    scanned: bool,
}

impl OpenDocument {
    /// Brings the analysis up to date with the text.
    fn analyze(&mut self, workspace: &Workspace) {
        if !self.analyzed {
            self.analysis = Analysis::from_tree(
                &self.document.tree,
                self.document.text(),
                Some(workspace),
            );
            self.analyzed = true;
        }
    }
}

struct RequestError {
    code: i64,
    message: String,
}

impl RequestError {
    fn invalid_params(message: impl Into<String>) -> RequestError {
        RequestError {
            code: error_code::INVALID_PARAMS,
            message: message.into(),
        }
    }
}

type Response = Result<Value, RequestError>;

pub struct Server<W: Write> {
    writer: W,
    events: Sender<Event>,
    parser: Parser,
    documents: HashMap<String, OpenDocument>,
    workspace: Workspace,
    config: Config,
    encoding: PositionEncoding,
    snippet_support: bool,
    /// The client asks for the edit of a code action once it is picked.
    resolve_code_actions: bool,
    formats: ClientFormats,
    watch_registration: bool,
    /// The client can be asked to re-request semantic tokens / inlay hints.
    refresh_semantic_tokens: bool,
    refresh_inlay_hints: bool,
    initialized: bool,
    shutdown_requested: bool,
    next_request_id: u64,
    /// Open documents edited and not yet analyzed completely (see `settle`).
    changed: Vec<String>,
    /// Open documents whose diagnostics are to be published again: a search
    /// for typos gave way to input while they were worked out.
    unpublished: Vec<String>,
    /// When a document was last edited.
    edited: Instant,
    /// How many messages of the client were taken from the queue.
    taken: u64,
    /// How many times in a row `settle` gave way to input.
    gave_way: u8,
    /// Started when files first change on disk.
    indexer: Option<Indexer>,
    /// Files (by key) that were read again or dropped while workspace
    /// folders were being scanned, each with its number in the order of
    /// those changes: a scan that began before does not bring the file
    /// back as it read it.
    changed_in_scan: HashMap<String, u64>,
    /// The number of the last of those changes.
    last_change_in_scan: u64,
    /// Files (by key) that the scans of workspace folders left out for the
    /// limit on their number. They stay out of the index until their folder
    /// is scanned again: of a folder that large, a scan chooses what is
    /// indexed.
    left_out: HashSet<String>,
    /// Folders of files opened outside every workspace folder, already searched for a schema.
    loose_dirs: HashSet<PathBuf>,
}

/// Runs the server until the client exits. Returns the process exit code.
pub fn run(reader: impl BufRead + Send + 'static, writer: impl Write) -> i32 {
    let (sender, receiver) = mpsc::channel();
    let reader_sender = sender.clone();
    // How many messages were read: more than the server has taken from the
    // queue means that one waits, and what the server does ahead of the
    // input gives way to it (see `Server::settle`).
    let sent = Arc::new(AtomicU64::new(0));
    let read = sent.clone();
    thread::spawn(move || {
        let mut reader = reader;
        loop {
            match read_message(&mut reader) {
                Ok(Some(message)) => {
                    // (Counted first: no message is in the queue uncounted.)
                    read.fetch_add(1, Ordering::SeqCst);
                    if reader_sender
                        .send(Event::Message(message))
                        .is_err()
                    {
                        return;
                    }
                }
                Ok(None) => break,
                Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                    eprintln!("gsql-lsp: ignoring malformed message: {err}");
                }
                Err(err) => {
                    eprintln!(
                        "gsql-lsp: failed to read from the client: {err}"
                    );
                    break;
                }
            }
        }
        let _ = reader_sender.send(Event::Eof);
    });
    let mut server = Server::new(writer, sender);
    let mut stopping = false;
    while !stopping {
        let first = match server.settle_in() {
            None => match receiver.recv() {
                Ok(event) => event,
                Err(_) => break,
            },
            // An edit is still to be analyzed completely: once the client
            // has been silent for this long.
            Some(pause) => match receiver.recv_timeout(pause) {
                Ok(event) => event,
                Err(RecvTimeoutError::Timeout) => {
                    if server.settle(&sent) {
                        continue;
                    }
                    // It gave way to a message that was read: that one first.
                    match receiver.recv() {
                        Ok(event) => event,
                        Err(_) => break,
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            },
        };
        // Everything already waiting is handled in one go.
        let mut batch = vec![first];
        batch.extend(receiver.try_iter());
        for event in batch {
            match event {
                Event::Message(message) => {
                    server.taken += 1;
                    if let Some(code) = server.handle(message) {
                        return code;
                    }
                }
                Event::Indexed(scan) => {
                    server.flush_changes();
                    server.on_indexed(scan);
                }
                Event::Changed => server.merge_changes(),
                Event::Eof => {
                    stopping = true;
                    break;
                }
            }
        }
    }
    if server.shutdown_requested { 0 } else { 1 }
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, RequestError> {
    serde_json::from_value(params)
        .map_err(|err| RequestError::invalid_params(err.to_string()))
}

fn to_value<T: serde::Serialize>(value: T) -> Response {
    Ok(serde_json::to_value(value).expect("protocol types serialize"))
}

impl<W: Write> Server<W> {
    fn new(writer: W, events: Sender<Event>) -> Server<W> {
        Server {
            writer,
            events,
            parser: syntax::new_parser(),
            documents: HashMap::new(),
            workspace: Workspace::default(),
            config: Config::default(),
            encoding: PositionEncoding::Utf16,
            snippet_support: false,
            resolve_code_actions: false,
            formats: ClientFormats::default(),
            watch_registration: false,
            refresh_semantic_tokens: false,
            refresh_inlay_hints: false,
            initialized: false,
            shutdown_requested: false,
            next_request_id: 1,
            changed: Vec::new(),
            unpublished: Vec::new(),
            edited: Instant::now(),
            taken: 0,
            gave_way: 0,
            indexer: None,
            changed_in_scan: HashMap::new(),
            last_change_in_scan: 0,
            left_out: HashSet::new(),
            loose_dirs: HashSet::new(),
        }
    }

    fn send(&mut self, message: Message) {
        if let Err(err) = write_message(&mut self.writer, &message) {
            eprintln!("gsql-lsp: failed to write to the client: {err}");
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(Message::Notification {
            method: method.to_string(),
            params,
        });
    }

    fn request(&mut self, method: &str, params: Value) {
        let id = json!(format!("gsql-lsp-{}", self.next_request_id));
        self.next_request_id += 1;
        self.send(Message::Request {
            id,
            method: method.to_string(),
            params,
        });
    }

    /// Completes the analysis of the documents edited since the last time, and
    /// publishes the diagnostics that are still due. It stops where a search
    /// for typos gave way to input (only in `settle`): the rest stays as it is.
    fn flush_changes(&mut self) {
        let mut changed = std::mem::take(&mut self.changed).into_iter();
        while let Some(uri) = changed.next() {
            if !self.reanalyze(&uri) {
                self.changed.push(uri);
                self.changed.extend(changed);
                return;
            }
        }
        let mut unpublished =
            std::mem::take(&mut self.unpublished).into_iter();
        while let Some(uri) = unpublished.next() {
            if !self.publish(&uri) {
                push_unique(&mut self.unpublished, uri);
                for uri in unpublished {
                    push_unique(&mut self.unpublished, uri);
                }
                return;
            }
        }
    }

    /// How long to wait for more input before the edited documents are
    /// analyzed completely (see `settle`); `None` when nothing is left to do.
    fn settle_in(&self) -> Option<Duration> {
        let mut pending = self.changed.iter().chain(&self.unpublished);
        let broken = |uri: &String| {
            self.documents.get(uri).is_some_and(|open| {
                open.document.tree.root_node().has_error()
            })
        };
        let first = pending.next()?;
        Some(if broken(first) || pending.any(broken) {
            (self.edited + SETTLE_DELAY)
                .saturating_duration_since(Instant::now())
        } else {
            // A text that parses takes a few milliseconds: at once.
            Duration::ZERO
        })
    }

    /// Analyzes the edited documents completely, ahead of the input: the
    /// client is silent. Until then a request about a text was answered from
    /// its analysis alone (see `needs_only_the_text`): for a statement that is
    /// half typed, the search for typos takes many times as long as the rest,
    /// and the next key makes its result worthless. So the search also gives
    /// way to the next message (`sent` counts those read): what was begun is
    /// then dropped and done again at the next pause, and after
    /// `MAX_GIVE_WAYS` times in a row it runs to the end. False when it gave
    /// way.
    fn settle(&mut self, sent: &Arc<AtomicU64>) -> bool {
        let giving_way = (self.gave_way < MAX_GIVE_WAYS).then(|| {
            let (sent, taken) = (sent.clone(), self.taken);
            autocorrect::GiveWay::to(move || {
                sent.load(Ordering::SeqCst) != taken
            })
        });
        self.flush_changes();
        drop(giving_way);
        let done = self.changed.is_empty() && self.unpublished.is_empty();
        self.gave_way = if done { 0 } else { self.gave_way + 1 };
        done
    }

    /// Brings the analysis of the edited documents up to date with their text,
    /// and nothing else (see `settle`).
    fn refresh(&mut self) {
        for uri in &self.changed {
            if let Some(open) = self.documents.get_mut(uri) {
                open.analyze(&self.workspace);
            }
        }
    }

    /// Handles one message; returns an exit code when the server should stop.
    fn handle(&mut self, message: Message) -> Option<i32> {
        // An edit is analyzed completely once the client is silent (see
        // `settle`), or before a message that needs all of it. The files
        // that changed on disk are read meanwhile (see `await_changes`).
        match &message {
            Message::Request { method, .. } => {
                if needs_only_the_text(method) {
                    self.refresh();
                } else {
                    self.flush_changes();
                    self.await_changes();
                }
            }
            Message::Notification { method, .. }
                if changes_what_is_analyzed(method) =>
            {
                self.flush_changes();
                if changes_what_is_indexed(method) {
                    self.await_changes();
                }
            }
            _ => {}
        }
        match message {
            Message::Request { id, method, params } => {
                let result = if method == "initialize" {
                    if self.initialized {
                        Err(RequestError {
                            code: error_code::INVALID_REQUEST,
                            message: "the server is already initialized"
                                .into(),
                        })
                    } else {
                        self.initialize(params)
                    }
                } else if !self.initialized {
                    Err(RequestError {
                        code: error_code::SERVER_NOT_INITIALIZED,
                        message: "server not initialized".into(),
                    })
                } else if self.shutdown_requested {
                    Err(RequestError {
                        code: error_code::INVALID_REQUEST,
                        message: "server is shutting down".into(),
                    })
                } else {
                    match catch_unwind(AssertUnwindSafe(|| {
                        self.dispatch(&method, params)
                    })) {
                        Ok(result) => result,
                        Err(panic) => {
                            let detail = crate::panic_message(panic);
                            eprintln!(
                                "gsql-lsp: internal error handling {method}: {detail}"
                            );
                            Err(RequestError {
                                code: error_code::INTERNAL_ERROR,
                                message: format!("internal error: {detail}"),
                            })
                        }
                    }
                };
                let message = match result {
                    Ok(value) => Message::Response {
                        id,
                        result: Some(value),
                        error: None,
                    },
                    Err(err) => Message::Response {
                        id,
                        result: None,
                        error: Some(
                            json!({ "code": err.code, "message": err.message }),
                        ),
                    },
                };
                self.send(message);
                None
            }
            Message::Invalid { id, code, message } => {
                self.send(Message::Invalid { id, code, message });
                None
            }
            Message::Notification { method, params } => {
                if method == "exit" {
                    return Some(if self.shutdown_requested { 0 } else { 1 });
                }
                if self.initialized && !self.shutdown_requested {
                    let outcome = catch_unwind(AssertUnwindSafe(|| {
                        self.notification(&method, params)
                    }));
                    if outcome.is_err() {
                        eprintln!(
                            "gsql-lsp: internal error handling {method}"
                        );
                    }
                }
                None
            }
            // Responses to our registration requests need no handling.
            Message::Response { .. } => None,
        }
    }

    fn initialize(&mut self, params: Value) -> Response {
        let params: InitializeParams = parse(params)?;
        let capabilities = &params.capabilities;
        let offered: Vec<String> = capabilities
            .pointer("/general/positionEncodings")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        self.encoding = if offered.iter().any(|e| e == "utf-8") {
            PositionEncoding::Utf8
        } else {
            offered
                .iter()
                .find_map(|e| PositionEncoding::from_name(e))
                .filter(|e| *e != PositionEncoding::Utf32)
                .unwrap_or(PositionEncoding::Utf16)
        };
        self.snippet_support = capabilities
            .pointer("/textDocument/completion/completionItem/snippetSupport")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.formats = ClientFormats::from_capabilities(capabilities);
        let flag = |pointer: &str| {
            capabilities
                .pointer(pointer)
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        self.resolve_code_actions =
            flag("/textDocument/codeAction/dataSupport")
                && capabilities
                    .pointer(
                        "/textDocument/codeAction/resolveSupport/properties",
                    )
                    .and_then(Value::as_array)
                    .is_some_and(|properties| {
                        properties.iter().any(|p| p == "edit")
                    });
        self.watch_registration =
            flag("/workspace/didChangeWatchedFiles/dynamicRegistration");
        self.refresh_semantic_tokens =
            flag("/workspace/semanticTokens/refreshSupport");
        self.refresh_inlay_hints =
            flag("/workspace/inlayHint/refreshSupport");
        if let Some(options) = &params.initialization_options {
            self.config.update(options);
        }
        let mut roots: Vec<PathBuf> = params
            .workspace_folders
            .unwrap_or_default()
            .iter()
            .filter_map(|f| uri::to_path(&f.uri))
            .collect();
        if roots.is_empty() {
            if let Some(root) = params
                .root_uri
                .as_deref()
                .and_then(uri::to_path)
            {
                roots.push(root);
            } else if let Some(path) = params.root_path {
                roots.push(PathBuf::from(path));
            }
        }
        self.workspace.roots = roots;
        self.initialized = true;
        Ok(json!({
            "capabilities": {
                "positionEncoding": self.encoding.as_str(),
                "textDocumentSync": {
                    "openClose": true,
                    "change": 2,
                    "save": { "includeText": false },
                },
                "completionProvider": {
                    "triggerCharacters": [".", "@", "<", "(", ":", "-"],
                    "resolveProvider": false,
                },
                "hoverProvider": true,
                "signatureHelpProvider": {
                    "triggerCharacters": ["(", ","],
                    "retriggerCharacters": [","],
                },
                "definitionProvider": true,
                "typeDefinitionProvider": true,
                "referencesProvider": true,
                "documentHighlightProvider": true,
                "documentSymbolProvider": true,
                "workspaceSymbolProvider": true,
                "codeActionProvider": {
                    "codeActionKinds": ["quickfix", "source.fixAll"],
                    "resolveProvider": true,
                },
                "documentFormattingProvider": true,
                "documentRangeFormattingProvider": true,
                "renameProvider": { "prepareProvider": true },
                "foldingRangeProvider": true,
                "selectionRangeProvider": true,
                "inlayHintProvider": true,
                "callHierarchyProvider": true,
                "documentLinkProvider": { "resolveProvider": false },
                "semanticTokensProvider": {
                    "legend": {
                        "tokenTypes": features::semantic_tokens::TOKEN_TYPES,
                        "tokenModifiers": features::semantic_tokens::TOKEN_MODIFIERS,
                    },
                    "full": true,
                    "range": true,
                },
                "workspace": {
                    "workspaceFolders": { "supported": true, "changeNotifications": true },
                },
            },
            "serverInfo": { "name": "gsql-lsp", "version": env!("CARGO_PKG_VERSION") },
        }))
    }

    fn notification(&mut self, method: &str, params: Value) {
        match method {
            "initialized" => {
                self.start_indexing(self.workspace.roots.clone());
                if self.watch_registration {
                    let watchers: Vec<Value> = workspace::EXTENSIONS
                        .iter()
                        .map(|ext| json!({ "globPattern": format!("**/*.{ext}") }))
                        .collect();
                    self.request(
                        "client/registerCapability",
                        json!({ "registrations": [{
                            "id": "gsql-lsp-watch",
                            "method": "workspace/didChangeWatchedFiles",
                            "registerOptions": { "watchers": watchers },
                        }]}),
                    );
                }
            }
            "textDocument/didOpen" => {
                let Ok(params) = parse::<DidOpenTextDocumentParams>(params)
                else {
                    return;
                };
                let item = params.text_document;
                let document = Document::new(
                    item.uri.clone(),
                    item.version,
                    item.text,
                    &mut self.parser,
                );
                // (Asked before the text takes the place of the file in
                // the index; a document that is opened again keeps it.)
                let scanned = match self.documents.get(&item.uri) {
                    Some(open) => open.scanned,
                    None => self.workspace.file(&item.uri).is_some(),
                };
                self.documents.insert(
                    item.uri.clone(),
                    OpenDocument {
                        document,
                        analysis: Analysis::default(),
                        analyzed: false,
                        diagnostics: None,
                        tokens_sent: None,
                        loose_dir: None,
                        scanned,
                    },
                );
                self.index_neighbours(&item.uri);
                self.reanalyze(&item.uri);
            }
            "textDocument/didChange" => {
                let Ok(params) = parse::<DidChangeTextDocumentParams>(params)
                else {
                    return;
                };
                let uri = params.text_document.uri;
                let Some(open) = self.documents.get_mut(&uri) else {
                    return;
                };
                open.document.apply_changes(
                    &params.content_changes,
                    params.text_document.version,
                    self.encoding,
                    &mut self.parser,
                );
                open.analyzed = false;
                // The client asks for the tokens of the new text by itself.
                open.tokens_sent = None;
                self.edited = Instant::now();
                self.gave_way = 0;
                push_unique(&mut self.changed, uri);
            }
            "textDocument/didClose" => {
                let Ok(params) = parse::<TextDocumentParams>(params) else {
                    return;
                };
                let uri = params.text_document.uri;
                let before = self.declarations(&uri);
                let scanned = self
                    .documents
                    .remove(&uri)
                    .is_some_and(|open| open.scanned);
                // Every loose project, not just this file's: after a `.gsqlroot` came
                // or went, one may be left that no open file holds.
                let dirs: Vec<PathBuf> =
                    self.loose_dirs.iter().cloned().collect();
                let released = self.release_loose_projects(dirs);
                // Fall back to the disk where a scan finds the file: in a
                // workspace folder or a loose project, not in a folder
                // that scans skip, not left out for the limit of a scan,
                // and no larger than scans index.
                let path = uri::to_path(&uri).filter(|p| {
                    let found =
                        self.scanned_from_disk(p) && !self.is_left_out(&uri);
                    (found || (scanned && self.indexed_from_disk(p)))
                        && !workspace::too_large(p)
                });
                match path
                    .and_then(|p| workspace::index_file(&p, self.encoding))
                {
                    Some(index) => self.workspace.update(index),
                    None => self.workspace.remove(&uri),
                }
                // (Read again, as a file that changed on disk.)
                self.changed_on_disk(uri::key(&uri));
                self.notify(
                    "textDocument/publishDiagnostics",
                    json!({ "uri": uri, "diagnostics": [] }),
                );
                if released || self.declarations(&uri) != before {
                    self.publish_all();
                }
            }
            "workspace/didChangeWatchedFiles" => {
                let Ok(params) = parse::<DidChangeWatchedFilesParams>(params)
                else {
                    return;
                };
                let mut changes = Vec::new();
                let open = self.open_keys();
                for change in params.changes {
                    let key = uri::key(&change.uri);
                    if open.contains(&key) {
                        continue;
                    }
                    let Some(path) = uri::to_path(&change.uri) else {
                        continue;
                    };
                    if !workspace::is_gsql_file(&path) {
                        continue;
                    }
                    let deleted = change.kind == file_change::DELETED;
                    if deleted {
                        // (A file that comes back there is a new one.)
                        self.left_out.remove(&key);
                    }
                    // Only what a scan of the workspace or of a loose
                    // project finds is indexed: not a file in a folder
                    // that scans skip, nor one that a scan left out for
                    // its limit. (One that is in the index all the same is
                    // read again: a scan reaches it through a link.)
                    if !deleted
                        && (!self.scanned_from_disk(&path)
                            || self.left_out.contains(&key))
                        && self.workspace.file(&change.uri).is_none()
                    {
                        continue;
                    }
                    changes.push(FileChange {
                        uri: change.uri,
                        path: (!deleted).then_some(path),
                    });
                }
                // Read off this thread: a branch that is switched changes
                // hundreds of files at once.
                if !changes.is_empty() {
                    self.reindex(changes);
                }
            }
            "workspace/didChangeConfiguration" => {
                if let Some(settings) = params.get("settings") {
                    self.config.update(settings);
                }
                self.publish_all();
            }
            "workspace/didChangeWorkspaceFolders" => {
                let Ok(params) =
                    parse::<DidChangeWorkspaceFoldersParams>(params)
                else {
                    return;
                };
                let removed: Vec<PathBuf> = params
                    .event
                    .removed
                    .iter()
                    .filter_map(|f| uri::to_path(&f.uri))
                    .collect();
                self.workspace
                    .roots
                    .retain(|r| !removed.contains(r));
                self.forget_left_out(&removed);
                self.drop_unheld(&removed);
                let added: Vec<PathBuf> = params
                    .event
                    .added
                    .iter()
                    .filter_map(|f| uri::to_path(&f.uri))
                    .collect();
                self.workspace
                    .roots
                    .extend(added.iter().cloned());
                // An open document now outside every folder is a loose file.
                let uris: Vec<String> =
                    self.documents.keys().cloned().collect();
                for uri in &uris {
                    self.index_neighbours(uri);
                }
                self.start_indexing(added);
                self.publish_all();
            }
            _ => {}
        }
    }

    fn start_indexing(&mut self, roots: Vec<PathBuf>) {
        if roots.is_empty() {
            return;
        }
        self.workspace.start_indexing();
        let sender = self.events.clone();
        let encoding = self.encoding;
        let began = self.last_change_in_scan;
        let spawned = thread::Builder::new()
            .name("gsql-lsp-indexer".into())
            .stack_size(crate::STACK_SIZE)
            .spawn(move || {
                let report = workspace::scan_report(&roots);
                let scan = Scan::of(roots, began, report, encoding);
                let _ = sender.send(Event::Indexed(scan));
            });
        if let Err(err) = spawned {
            self.workspace.finish_indexing();
            eprintln!(
                "gsql-lsp: could not start the workspace indexer: {err}"
            );
        }
    }

    /// Has the indexer read the files again; `merge` takes them.
    fn reindex(&mut self, changes: Vec<FileChange>) {
        if self.indexer.is_none() {
            self.indexer = Indexer::start(self.events.clone(), self.encoding);
        }
        let changes = match &mut self.indexer {
            Some(indexer) => match indexer.changes.send(changes) {
                Ok(()) => {
                    indexer.running += 1;
                    return;
                }
                Err(mpsc::SendError(changes)) => changes,
            },
            None => changes,
        };
        // No thread to read them: this one does.
        let reindexed = index_changes(changes, self.encoding);
        self.merge(reindexed);
    }

    /// Merges the files that the indexer has read (it sent `Event::Changed`).
    fn merge_changes(&mut self) {
        let mut ready = Vec::new();
        if let Some(indexer) = &mut self.indexer {
            ready.extend(std::iter::from_fn(|| indexer.take(false)));
        }
        // (Nothing when `await_changes` took them meanwhile.)
        if ready.is_empty() {
            return;
        }
        self.flush_changes();
        for reindexed in ready {
            self.merge(reindexed);
        }
    }

    /// Waits until the files that the client saw change are read, and merges
    /// them. A request about the text is answered without them (as while the
    /// workspace folders are scanned). One that reads the index is not: an
    /// edit made from the places of a file as it was would break the file.
    fn await_changes(&mut self) {
        while let Some(reindexed) = self
            .indexer
            .as_mut()
            .and_then(|indexer| indexer.take(true))
        {
            self.merge(reindexed);
        }
    }

    /// A file outside every workspace folder (or opened with no folder at all)
    /// has no project to search for its schema: the nearest folder above it
    /// with a `.gsqlroot` file is indexed, else its own folder (a schema file
    /// next to it is found; subfolders are not searched).
    fn index_neighbours(&mut self, uri: &str) {
        let Some(path) = uri::to_path(uri) else {
            return;
        };
        if self.workspace.contains(&path) {
            return;
        }
        let Some(dir) = workspace::loose_dir(&path) else {
            return;
        };
        // A project already indexed is not scanned again.
        let (dir, files) = if self.loose_dirs.contains(&dir) {
            (dir, Vec::new())
        } else {
            let Some(project) = workspace::loose_project(&path) else {
                return;
            };
            project
        };
        let Some(document) = self.documents.get_mut(uri) else {
            return;
        };
        let previous = document.loose_dir.replace(dir.clone());
        if self.loose_dirs.insert(dir.clone()) {
            let open = self.open_keys();
            let files: Vec<PathBuf> = files
                .into_iter()
                .filter(|file| {
                    !open.contains(&uri::key(&uri::from_path(file)))
                })
                .collect();
            // On several threads, and this one waits: the document is
            // analyzed with its project, and its colors come once.
            let indexes = workspace::index_files(&files, self.encoding);
            for index in indexes.into_iter().flatten() {
                self.workspace.update(index);
            }
        }
        // A `.gsqlroot` came or went since: the document left its old project.
        if let Some(previous) = previous
            && previous != dir
        {
            self.release_loose_projects(vec![previous]);
        }
    }

    /// Whether the file is in a workspace folder or an indexed loose project.
    fn indexed_from_disk(&self, path: &Path) -> bool {
        // (Both tests read the disk: each is skipped when it cannot hold.)
        (!self.workspace.roots.is_empty() && self.workspace.contains(path))
            || (!self.loose_dirs.is_empty()
                && workspace::is_gsql_file(path)
                && self.in_loose_project(path, false))
    }

    /// Whether a scan of a workspace folder or of an indexed loose project
    /// reaches the file: `indexed_from_disk`, with no folder on the way
    /// that scans skip.
    fn scanned_from_disk(&self, path: &Path) -> bool {
        (!self.workspace.roots.is_empty() && self.workspace.scans(path))
            || (!self.loose_dirs.is_empty()
                && workspace::is_gsql_file(path)
                && self.in_loose_project(path, true))
    }

    /// Whether an indexed loose project has the file: it is in the project's
    /// folder, or anywhere below it when that folder has a `.gsqlroot`. With
    /// `scanned`: where the scan of that folder reaches.
    fn in_loose_project(&self, path: &Path, scanned: bool) -> bool {
        let path = uri::resolve_dots(path);
        path.parent().is_some_and(|d| self.loose_dirs.contains(d))
            // Each marked folder above the file, nearest first.
            || std::iter::successors(workspace::marked_root(&path), |d| {
                workspace::marked_root(d)
            })
            .any(|d| {
                self.loose_dirs.contains(&d)
                    && (!scanned || workspace::scan_reaches(&d, &path))
            })
    }

    /// Drops the closed files under `dirs` that no scan of a workspace folder
    /// or loose project finds any more. Returns whether any was dropped.
    fn drop_unheld(&mut self, dirs: &[PathBuf]) -> bool {
        if dirs.is_empty() {
            return false;
        }
        let open = self.open_keys();
        let unheld: Vec<String> = self
            .workspace
            .files()
            .filter(|f| {
                // The cheap test first: the index may hold thousands of other files.
                let Some(path) = uri::to_path(&f.uri)
                    .filter(|p| dirs.iter().any(|d| p.starts_with(d)))
                else {
                    return false;
                };
                let is_open =
                    !open.is_empty() && open.contains(&uri::key(&f.uri));
                !is_open && !self.scanned_from_disk(&path)
            })
            .map(|f| f.uri.clone())
            .collect();
        for uri in &unheld {
            self.workspace.remove(uri);
        }
        !unheld.is_empty()
    }

    /// Drops the loose projects among `dirs` that no open loose file belongs to,
    /// by the folder indexed for it or by the one it is in now. Returns whether
    /// files left the index.
    fn release_loose_projects(&mut self, mut dirs: Vec<PathBuf>) -> bool {
        dirs.retain(|d| self.loose_dirs.contains(d));
        if dirs.is_empty() {
            return false;
        }
        let mut held = HashSet::new();
        for (u, open) in &self.documents {
            let Some(path) = uri::to_path(u) else {
                continue;
            };
            if !self.workspace.contains(&path) {
                held.extend(open.loose_dir.clone());
                held.extend(workspace::loose_dir(&path));
            }
        }
        dirs.retain(|d| !held.contains(d));
        for dir in &dirs {
            self.loose_dirs.remove(dir);
        }
        self.drop_unheld(&dirs)
    }

    /// Workspace keys of the open documents (their in-memory text wins over the disk).
    fn open_keys(&self) -> HashSet<String> {
        self.documents
            .keys()
            .map(|u| uri::key(u))
            .collect()
    }

    fn on_indexed(&mut self, scan: Scan) {
        self.workspace.finish_indexing();
        if let Some(message) = scan.warning {
            self.notify(
                "window/logMessage",
                json!({ "type": 2, "message": message }),
            );
        }
        // (A log message: editors list standard error output as errors.)
        self.notify(
            "window/logMessage",
            json!({ "type": 3, "message": format!("gsql-lsp: indexed {} GSQL files", scan.files.len()) }),
        );
        let open = self.open_keys();
        // What this scan left out for its limit, in place of what an
        // earlier scan of these folders did.
        self.forget_left_out(&scan.roots);
        self.left_out.extend(scan.left_out);
        // A folder that left while it was scanned: its files are indexed as
        // far as the scan of another folder or of a loose project finds
        // them, as `drop_unheld` leaves those of a folder that was scanned
        // before.
        let left = scan
            .roots
            .iter()
            .any(|root| !self.workspace.roots.contains(root));
        let mut found_open = HashSet::new();
        for index in scan.files {
            let key = uri::key(&index.uri);
            // The text of an open document wins, and so does what the file
            // became since this scan began.
            if open.contains(&key) {
                found_open.insert(key);
                continue;
            }
            let changed = self
                .changed_in_scan
                .get(&key)
                .is_some_and(|&change| change > scan.began);
            if changed
                || (left
                    && !uri::to_path(&index.uri)
                        .is_some_and(|path| self.scanned_from_disk(&path)))
            {
                continue;
            }
            self.workspace.update(index);
        }
        // (For when they are closed: see `OpenDocument::scanned`.)
        if !found_open.is_empty() {
            for (uri, open) in &mut self.documents {
                open.scanned |= found_open.contains(&uri::key(uri));
            }
        }
        if !self.workspace.indexing() {
            self.changed_in_scan.clear();
        }
        self.publish_all();
    }

    /// Puts the files that changed on disk into the index as the indexer
    /// read them. The text of an open document wins over its file.
    fn merge(&mut self, reindexed: Reindexed) {
        let open = self.open_keys();
        let mut changed = false;
        for (change, index) in reindexed {
            let key = uri::key(&change.uri);
            // (Opened since the client named it.)
            if open.contains(&key) {
                continue;
            }
            changed = true;
            match index {
                Some(index) => self.workspace.update(index),
                None if change.path.is_none() => {
                    self.workspace.remove(&change.uri)
                }
                // It cannot be read: as it was.
                None => continue,
            }
            self.changed_on_disk(key);
        }
        if changed {
            self.publish_all();
        }
    }

    /// Whether a scan of a workspace folder left the file out for the limit
    /// on their number (see `left_out`).
    fn is_left_out(&self, uri: &str) -> bool {
        !self.left_out.is_empty() && self.left_out.contains(&uri::key(uri))
    }

    /// Forgets the files under these folders that scans left out for
    /// their limit: the folders have left, or are scanned again.
    fn forget_left_out(&mut self, folders: &[PathBuf]) {
        if self.left_out.is_empty() {
            return;
        }
        // (As the keys spell them.)
        let folders: Vec<PathBuf> = folders
            .iter()
            .map(|folder| PathBuf::from(uri::key(&uri::from_path(folder))))
            .collect();
        self.left_out.retain(|key| {
            !folders
                .iter()
                .any(|folder| Path::new(key).starts_with(folder))
        });
    }

    /// Notes that the file was read again or dropped, for the scans of
    /// workspace folders that are under way (see `changed_in_scan`).
    fn changed_on_disk(&mut self, key: String) {
        if self.workspace.indexing() {
            self.last_change_in_scan += 1;
            self.changed_in_scan
                .insert(key, self.last_change_in_scan);
        }
    }

    /// The workspace-level declarations of a file, as indexed: when they
    /// change, other documents may need new diagnostics.
    fn declarations(&self, uri: &str) -> Vec<String> {
        self.workspace
            .file(uri)
            .map(|i| {
                // (An edge's ends decide the types of pattern aliases in other files.)
                i.symbols
                    .iter()
                    .map(|s| {
                        format!(
                            "{:?}|{}|{:?}|{:?}|{:?}|{:?}|{:?}",
                            s.kind,
                            s.name,
                            s.owner,
                            s.params,
                            s.ends,
                            s.vector,
                            s.returns
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Analyzes an open document completely: updates its workspace index
    /// entry and republishes diagnostics, for every open document when the
    /// file's workspace-level declarations changed. False when the search for
    /// typos gave way to input (see `settle`): the index entry and the
    /// published diagnostics are then as they were.
    fn reanalyze(&mut self, uri: &str) -> bool {
        let before = self.declarations(uri);
        let Some(open) = self.documents.get_mut(uri) else {
            return true;
        };
        open.analyze(&self.workspace);
        let document = &open.document;
        let index = FileIndex::of_document(
            &document.uri,
            &document.tree,
            &open.analysis,
            &document.source,
            self.encoding,
            Some(&self.workspace),
        );
        if autocorrect::gave_way() {
            return false;
        }
        self.workspace.update(index);
        if self.declarations(uri) != before {
            self.publish_all();
        } else if !self.publish(uri) {
            push_unique(&mut self.unpublished, uri.to_string());
        }
        true
    }

    /// Republishes diagnostics for every open document and asks the client to
    /// refresh workspace-dependent results (the schema may have changed).
    fn publish_all(&mut self) {
        let uris: Vec<String> = self.documents.keys().cloned().collect();
        // Aliases take vertex types from the schema's edges: analyze again.
        // (Not a text that is still to be analyzed: see `publish`.)
        for open in self
            .documents
            .values_mut()
            .filter(|open| open.analyzed)
        {
            let document = &open.document;
            open.analysis.schema_changed(
                &document.tree,
                document.text(),
                &self.workspace,
            );
        }
        // Once a search for typos gave way to input (see `settle`), the rest
        // waits for the next pause as well.
        let mut gave_way = false;
        for uri in uris {
            if gave_way || !self.publish(&uri) {
                gave_way = true;
                push_unique(&mut self.unpublished, uri);
            }
        }
        if self.documents.is_empty() {
            return;
        }
        if self.refresh_semantic_tokens && self.tokens_out_of_date() {
            // The client asks for the tokens of every document again.
            for open in self.documents.values_mut() {
                open.tokens_sent = None;
            }
            self.request("workspace/semanticTokens/refresh", Value::Null);
        }
        if self.refresh_inlay_hints {
            self.request("workspace/inlayHint/refresh", Value::Null);
        }
    }

    /// Whether the client has semantic tokens of an open document that the
    /// server would no longer send. Only then is it asked to request them
    /// again: an editor that is asked drops the tokens it has and the requests
    /// under way, and may wait before it sends the next, so a document that
    /// was just opened would stay without colors meanwhile.
    fn tokens_out_of_date(&self) -> bool {
        self.documents.iter().any(|(uri, open)| {
            let Some(sent) = open.tokens_sent else {
                return false;
            };
            let Ok(snapshot) = self.snapshot(uri) else {
                return false;
            };
            // (A panic must not take the server down; the request then fails.)
            catch_unwind(AssertUnwindSafe(|| {
                features::semantic_tokens::tokens_hash(&snapshot)
            }))
            .map_or(true, |now| now != sent)
        })
    }

    /// The semantic tokens of a document, remembered as sent to the client.
    fn semantic_tokens(
        &mut self,
        uri: &str,
        range: Option<Range>,
    ) -> Result<Vec<u32>, RequestError> {
        let (data, hash) =
            features::semantic_tokens::semantic_tokens_and_hash(
                &self.snapshot(uri)?,
                range,
            );
        if let Some(open) = self.documents.get_mut(uri) {
            open.tokens_sent = Some(hash);
        }
        Ok(data)
    }

    /// Publishes the diagnostics of a document. False when a search for typos
    /// gave way to input (see `settle`): nothing was published.
    fn publish(&mut self, uri: &str) -> bool {
        // An edited text that is still to be analyzed gets its diagnostics
        // from `reanalyze`: its analysis is of the text before the edit.
        if self
            .documents
            .get(uri)
            .is_some_and(|open| !open.analyzed)
        {
            return true;
        }
        let Ok(snapshot) = self.snapshot(uri) else {
            return true;
        };
        // (A panic in one check must not take the server down, as in a request.)
        let diagnostics = match catch_unwind(AssertUnwindSafe(|| {
            features::diagnostics::diagnostics(&snapshot)
        })) {
            Ok(diagnostics) => diagnostics,
            Err(panic) => {
                let detail = crate::panic_message(panic);
                eprintln!(
                    "gsql-lsp: internal error computing the diagnostics of {uri}: {detail}"
                );
                Vec::new()
            }
        };
        if autocorrect::gave_way() {
            return false;
        }
        let Some(open) = self.documents.get_mut(uri) else {
            return true;
        };
        let version = open.document.version;
        let params = json!({
            "uri": uri,
            "version": version,
            "diagnostics": diagnostics,
        });
        open.diagnostics = Some((version, diagnostics));
        self.unpublished.retain(|other| other != uri);
        self.notify("textDocument/publishDiagnostics", params);
        true
    }

    /// The diagnostics of a document: those last published, when they are
    /// current.
    fn document_diagnostics(
        &self,
        uri: &str,
        snapshot: &Snapshot,
    ) -> Cow<'_, [Diagnostic]> {
        self.documents
            .get(uri)
            .and_then(|open| {
                open.diagnostics
                    .as_ref()
                    .filter(|(v, _)| *v == open.document.version)
            })
            .map_or_else(
                || Cow::Owned(features::diagnostics::diagnostics(snapshot)),
                |(_, d)| Cow::Borrowed(d.as_slice()),
            )
    }

    fn snapshot<'a>(
        &'a self,
        uri: &'a str,
    ) -> Result<Snapshot<'a>, RequestError> {
        let open = self
            .documents
            .get(uri)
            .ok_or_else(|| RequestError {
                code: error_code::REQUEST_FAILED,
                message: format!("unknown document {uri}"),
            })?;
        Ok(Snapshot {
            uri,
            source: &open.document.source,
            tree: &open.document.tree,
            analysis: &open.analysis,
            workspace: &self.workspace,
            encoding: self.encoding,
            config: &self.config,
        })
    }

    fn dispatch(&mut self, method: &str, params: Value) -> Response {
        use features::*;
        match method {
            "shutdown" => {
                self.shutdown_requested = true;
                Ok(Value::Null)
            }
            "textDocument/hover" => {
                let p: TextDocumentPositionParams = parse(params)?;
                let mut hover = hover::hover(
                    &self.snapshot(&p.text_document.uri)?,
                    p.position,
                );
                if let Some(hover) = hover
                    .as_mut()
                    .filter(|_| !self.formats.hover_markdown)
                {
                    hover.contents = std::mem::replace(
                        &mut hover.contents,
                        MarkupContent::markdown(""),
                    )
                    .into_plain();
                }
                to_value(hover)
            }
            "textDocument/completion" => {
                let p: TextDocumentPositionParams = parse(params)?;
                let snapshot = self.snapshot(&p.text_document.uri)?;
                let mut list = completion::completion(
                    &snapshot,
                    p.position,
                    self.snippet_support,
                );
                if !self.formats.completion_markdown {
                    for item in &mut list.items {
                        item.documentation = item
                            .documentation
                            .take()
                            .map(MarkupContent::into_plain);
                    }
                }
                to_value(list)
            }
            "textDocument/signatureHelp" => {
                let p: TextDocumentPositionParams = parse(params)?;
                let mut help = signature_help::signature_help(
                    &self.snapshot(&p.text_document.uri)?,
                    p.position,
                );
                if !self.formats.signature_markdown {
                    for signature in help
                        .iter_mut()
                        .flat_map(|h| h.signatures.iter_mut())
                    {
                        signature.documentation = signature
                            .documentation
                            .take()
                            .map(MarkupContent::into_plain);
                        for parameter in &mut signature.parameters {
                            parameter.documentation = parameter
                                .documentation
                                .take()
                                .map(MarkupContent::into_plain);
                        }
                    }
                }
                to_value(help)
            }
            "textDocument/definition" => {
                let p: TextDocumentPositionParams = parse(params)?;
                to_value(navigation::definition(
                    &self.snapshot(&p.text_document.uri)?,
                    p.position,
                ))
            }
            "textDocument/typeDefinition" => {
                let p: TextDocumentPositionParams = parse(params)?;
                to_value(navigation::type_definition(
                    &self.snapshot(&p.text_document.uri)?,
                    p.position,
                ))
            }
            "textDocument/references" => {
                let p: ReferenceParams = parse(params)?;
                let snapshot = self.snapshot(&p.text_document.uri)?;
                to_value(navigation::references(
                    &snapshot,
                    p.position,
                    p.context.include_declaration,
                ))
            }
            "textDocument/documentHighlight" => {
                let p: TextDocumentPositionParams = parse(params)?;
                to_value(navigation::document_highlight(
                    &self.snapshot(&p.text_document.uri)?,
                    p.position,
                ))
            }
            "textDocument/prepareRename" => {
                let p: TextDocumentPositionParams = parse(params)?;
                match navigation::prepare_rename(
                    &self.snapshot(&p.text_document.uri)?,
                    p.position,
                ) {
                    Ok((range, placeholder)) => Ok(
                        json!({ "range": range, "placeholder": placeholder }),
                    ),
                    Err(_) => Ok(Value::Null),
                }
            }
            "textDocument/rename" => {
                let p: RenameParams = parse(params)?;
                let snapshot = self.snapshot(&p.text_document.uri)?;
                navigation::rename(&snapshot, p.position, &p.new_name)
                    .map(|edit| {
                        serde_json::to_value(edit).expect("serializable")
                    })
                    .map_err(|message| RequestError {
                        code: error_code::REQUEST_FAILED,
                        message,
                    })
            }
            "textDocument/documentSymbol" => {
                let p: TextDocumentParams = parse(params)?;
                let outline = symbols::document_symbols(
                    &self.snapshot(&p.text_document.uri)?,
                );
                if self.formats.hierarchical_symbols {
                    to_value(outline)
                } else {
                    to_value(symbols::flatten(&p.text_document.uri, &outline))
                }
            }
            "workspace/symbol" => {
                let p: WorkspaceSymbolParams = parse(params)?;
                to_value(symbols::workspace_symbols(
                    &self.workspace,
                    &p.query,
                ))
            }
            "textDocument/foldingRange" => {
                let p: TextDocumentParams = parse(params)?;
                to_value(folding::folding_ranges(
                    &self.snapshot(&p.text_document.uri)?,
                ))
            }
            "textDocument/selectionRange" => {
                let p: SelectionRangeParams = parse(params)?;
                to_value(selection::selection_ranges(
                    &self.snapshot(&p.text_document.uri)?,
                    &p.positions,
                ))
            }
            "textDocument/formatting" => {
                let p: DocumentFormattingParams = parse(params)?;
                to_value(formatting::format(
                    &self.snapshot(&p.text_document.uri)?,
                    &p.options,
                    None,
                ))
            }
            "textDocument/rangeFormatting" => {
                let p: DocumentRangeFormattingParams = parse(params)?;
                to_value(formatting::format(
                    &self.snapshot(&p.text_document.uri)?,
                    &p.options,
                    Some(p.range),
                ))
            }
            "textDocument/semanticTokens/full" => {
                let p: TextDocumentParams = parse(params)?;
                let data =
                    self.semantic_tokens(&p.text_document.uri, None)?;
                to_value(SemanticTokens { data })
            }
            "textDocument/semanticTokens/range" => {
                let p: RangeParams = parse(params)?;
                let data = self
                    .semantic_tokens(&p.text_document.uri, Some(p.range))?;
                to_value(SemanticTokens { data })
            }
            "textDocument/codeAction" => {
                let p: CodeActionParams = parse(params)?;
                let snapshot = self.snapshot(&p.text_document.uri)?;
                let only = p.context.only.as_deref();
                let all = self
                    .document_diagnostics(&p.text_document.uri, &snapshot);
                to_value(code_actions::code_actions(
                    &snapshot,
                    p.range,
                    &p.context.diagnostics,
                    only,
                    &all,
                    self.resolve_code_actions,
                ))
            }
            "codeAction/resolve" => {
                let mut action = params;
                if !action.is_object() {
                    return Err(RequestError::invalid_params(
                        "expected a code action",
                    ));
                }
                let uri = action
                    .pointer("/data/uri")
                    .and_then(Value::as_str)
                    .map(String::from);
                if let Some(uri) = uri
                    && action["kind"] == "source.fixAll"
                {
                    // Closed since: what the action would fix is gone.
                    let snapshot =
                        self.snapshot(&uri)
                            .map_err(|_| RequestError {
                                code: error_code::CONTENT_MODIFIED,
                                message: format!("{uri} is closed"),
                            })?;
                    let all = self.document_diagnostics(&uri, &snapshot);
                    action["edit"] = serde_json::to_value(
                        code_actions::fix_all_edit(&snapshot, &all),
                    )
                    .expect("protocol types serialize");
                }
                Ok(action)
            }
            "textDocument/inlayHint" => {
                let p: RangeParams = parse(params)?;
                to_value(inlay_hints::inlay_hints(
                    &self.snapshot(&p.text_document.uri)?,
                    p.range,
                ))
            }
            "textDocument/documentLink" => {
                let p: TextDocumentParams = parse(params)?;
                to_value(links::document_links(
                    &self.snapshot(&p.text_document.uri)?,
                ))
            }
            "textDocument/prepareCallHierarchy" => {
                let p: TextDocumentPositionParams = parse(params)?;
                to_value(call_hierarchy::prepare(
                    &self.snapshot(&p.text_document.uri)?,
                    p.position,
                ))
            }
            "callHierarchy/incomingCalls" => {
                let p: CallHierarchyCallsParams = parse(params)?;
                to_value(call_hierarchy::incoming(&self.workspace, &p.item))
            }
            "callHierarchy/outgoingCalls" => {
                let p: CallHierarchyCallsParams = parse(params)?;
                to_value(call_hierarchy::outgoing(&self.workspace, &p.item))
            }
            _ => Err(RequestError {
                code: error_code::METHOD_NOT_FOUND,
                message: format!("unsupported method {method}"),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;
    use crate::analysis::SymbolKind;

    const URI: &str = "file:///nonexistent-gsql-lsp-test/q.gsql";
    const QUERY: &str =
        "CREATE QUERY q(INT x) {\n  INT total = x;\n  PRINT total;\n}\n";

    const SCHEMA: &str =
        "CREATE VERTEX Person (PRIMARY_ID id STRING, name STRING)\n";

    /// `SCHEMA` with another name for its vertex type.
    fn schema_of(vertex: &str) -> String {
        SCHEMA.replace("Person", vertex)
    }

    /// A folder of GSQL files, removed when the test ends.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str, files: &[(&str, &str)]) -> Folder {
            let dir = std::env::temp_dir()
                .join(format!("gsql-server-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let folder = Folder(dir);
            for (file, text) in files {
                folder.write(file, text);
            }
            folder
        }

        fn write(&self, file: &str, text: &str) {
            let path = self.0.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn remove(&self, file: &str) {
            std::fs::remove_file(self.0.join(file)).unwrap();
        }

        fn uri(&self, file: &str) -> String {
            uri::from_path(&self.0.join(file))
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A server and the count of the messages read for it, as in `run`.
    struct Session {
        server: Server<Vec<u8>>,
        sent: Arc<AtomicU64>,
        events: mpsc::Receiver<Event>,
    }

    impl Session {
        /// With the workspace `folders`, once they are indexed.
        fn in_folders(folders: &[&Folder]) -> Session {
            let mut session = Session::start(folders);
            session.scanned();
            session
        }

        /// With the workspace `folders`, which are still to be scanned.
        fn start(folders: &[&Folder]) -> Session {
            let paths: Vec<&Path> = folders
                .iter()
                .map(|f| f.0.as_path())
                .collect();
            Session::start_at(&paths)
        }

        /// As `start`, with the workspace folders at these paths.
        fn start_at(folders: &[&Path]) -> Session {
            let (events, receiver) = mpsc::channel();
            let mut session = Session {
                server: Server::new(Vec::new(), events),
                sent: Arc::new(AtomicU64::new(0)),
                events: receiver,
            };
            session.take(request(
                "initialize",
                json!({ "capabilities": {}, "workspaceFolders": folders_at(folders) }),
            ));
            session.take(notification("initialized", json!({})));
            session
        }

        /// Every scan of workspace folders that runs ends, and is merged.
        fn scanned(&mut self) {
            while self.server.workspace.indexing() {
                self.event();
            }
        }

        /// The client adds and removes workspace folders.
        fn change_folders(&mut self, added: &[&Path], removed: &[&Path]) {
            let event = json!({ "added": folders_at(added), "removed": folders_at(removed) });
            self.take(notification(
                "workspace/didChangeWorkspaceFolders",
                json!({ "event": event }),
            ));
        }

        /// With `QUERY` open, and its diagnostics published.
        fn new() -> Session {
            let mut session = Session::in_folders(&[]);
            session.open(URI, QUERY);
            assert_eq!(published(&session.written()), [(1, 0)]);
            session
        }

        /// How many notifications of changed files are not merged yet.
        fn running(&self) -> usize {
            self.server
                .indexer
                .as_ref()
                .map_or(0, |indexer| indexer.running)
        }

        /// The next event that is not a message, handled as in `run`.
        fn event(&mut self) {
            let event = self.next_event();
            self.handle_event(event);
        }

        /// The next event that is not a message arrives: the server has
        /// not seen it yet.
        fn next_event(&mut self) -> Event {
            self.events
                .recv_timeout(Duration::from_secs(60))
                .unwrap_or_else(|_| panic!("no event"))
        }

        /// The next scan of workspace folders ends: the server has not
        /// seen what it found yet. (What else arrives before is handled.)
        fn next_scan(&mut self) -> Event {
            loop {
                match self.next_event() {
                    scan @ Event::Indexed(_) => return scan,
                    other => self.handle_event(other),
                }
            }
        }

        /// The server handles an event that is not a message, as in `run`.
        fn handle_event(&mut self, event: Event) {
            match event {
                Event::Indexed(scan) => {
                    self.server.flush_changes();
                    self.server.on_indexed(scan);
                }
                Event::Changed => self.server.merge_changes(),
                _ => panic!("not an event of the indexers"),
            }
        }

        fn open(&mut self, uri: &str, text: &str) {
            let document = json!({ "uri": uri, "languageId": "gsql", "version": 1, "text": text });
            self.take(notification(
                "textDocument/didOpen",
                json!({ "textDocument": document }),
            ));
        }

        fn close(&mut self, uri: &str) {
            self.take(notification(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": uri } }),
            ));
        }

        /// Whether the index has a vertex type of this name.
        fn knows(&self, vertex: &str) -> bool {
            self.server
                .workspace
                .declares(&[SymbolKind::VertexType], vertex)
        }

        /// A message arrives and the server handles it.
        fn take(&mut self, message: Message) {
            self.arrives();
            self.server.taken += 1;
            assert_eq!(self.server.handle(message), None);
        }

        /// A message arrives that the server has not taken from the queue yet.
        fn arrives(&mut self) {
            self.sent.fetch_add(1, Ordering::SeqCst);
        }

        fn edit(&mut self, version: i32, text: &str) {
            let document = json!({ "uri": URI, "version": version });
            self.take(notification(
                "textDocument/didChange",
                json!({ "textDocument": document, "contentChanges": [{ "text": text }] }),
            ));
        }

        /// The client is silent for long enough. False when the analysis gave way.
        fn settle(&mut self) -> bool {
            self.server.settle(&self.sent)
        }

        /// The messages the server has written since this was last asked.
        fn written(&mut self) -> Vec<Message> {
            let mut bytes =
                Cursor::new(std::mem::take(&mut self.server.writer));
            let mut messages = Vec::new();
            while let Some(message) = read_message(&mut bytes).unwrap() {
                messages.push(message);
            }
            messages
        }
    }

    fn request(method: &str, params: Value) -> Message {
        Message::Request {
            id: json!(method),
            method: method.to_string(),
            params,
        }
    }

    fn notification(method: &str, params: Value) -> Message {
        Message::Notification {
            method: method.to_string(),
            params,
        }
    }

    /// The version and the number of diagnostics of each publication.
    fn published(messages: &[Message]) -> Vec<(i64, usize)> {
        messages
            .iter()
            .filter_map(|message| match message {
                Message::Notification { method, params }
                    if method == "textDocument/publishDiagnostics" =>
                {
                    Some((
                        params["version"].as_i64().unwrap(),
                        params["diagnostics"]
                            .as_array()
                            .unwrap()
                            .len(),
                    ))
                }
                _ => None,
            })
            .collect()
    }

    /// The result of the response among `messages`.
    fn result(messages: &[Message]) -> &Value {
        messages
            .iter()
            .find_map(|message| match message {
                Message::Response { result, .. } => result.as_ref(),
                _ => None,
            })
            .expect("a response")
    }

    /// The client saw these files change on disk (2), or saw them deleted (3).
    fn files_changed(uris: &[String], kind: u8) -> Message {
        let changes: Vec<Value> = uris
            .iter()
            .map(|uri| json!({ "uri": uri, "type": kind }))
            .collect();
        notification(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": changes }),
        )
    }

    fn workspace_symbols() -> Message {
        request("workspace/symbol", json!({ "query": "" }))
    }

    /// The workspace folders at these paths, as the client names them.
    fn folders_at(paths: &[&Path]) -> Vec<Value> {
        paths
            .iter()
            .map(|path| json!({ "uri": uri::from_path(path), "name": "f" }))
            .collect()
    }

    #[test]
    fn a_request_about_the_text_does_not_wait_for_files_changed_on_disk() {
        let folder = Folder::new(
            "text-first",
            &[("schema.gsql", SCHEMA), ("q.gsql", QUERY)],
        );
        let mut session = Session::in_folders(&[&folder]);
        assert!(session.knows("Person"));
        session.open(&folder.uri("q.gsql"), QUERY);
        folder.write("schema.gsql", &schema_of("Human"));
        session.take(files_changed(&[folder.uri("schema.gsql")], 2));
        session.written();
        session.take(request(
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": folder.uri("q.gsql") } }),
        ));
        // Answered while the file is read off this thread: the index is as
        // it was.
        assert_eq!(result(&session.written())[0]["name"], "q");
        assert!(session.knows("Person"));
        // A request that reads the index waits for the file.
        session.take(workspace_symbols());
        assert!(session.knows("Human"));
        assert!(!session.knows("Person"));
        let symbols = session.written();
        let names: Vec<&str> = result(&symbols)
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|symbol| symbol["name"].as_str())
            .collect();
        assert!(names.contains(&"Human"), "{names:?}");
    }

    #[test]
    fn a_request_that_reads_the_index_does_not_wait_for_a_scan() {
        let folder = Folder::new("scanning", &[("schema.gsql", SCHEMA)]);
        let mut session = Session::start(&[&folder]);
        session.take(workspace_symbols());
        // Answered from what is indexed so far, as ever.
        assert!(session.server.workspace.indexing());
        assert!(!session.knows("Person"));
        session.event();
        assert!(session.knows("Person"));
    }

    #[test]
    fn files_changed_on_disk_are_merged_when_the_indexer_has_read_them() {
        let folder = Folder::new("merged", &[("schema.gsql", SCHEMA)]);
        let mut session = Session::in_folders(&[&folder]);
        folder.write("schema.gsql", &schema_of("Human"));
        session.take(files_changed(&[folder.uri("schema.gsql")], 2));
        assert_eq!(session.running(), 1);
        // No request asks: the indexer says when it is done.
        session.event();
        assert_eq!(session.running(), 0);
        assert!(session.knows("Human"));
        assert!(!session.knows("Person"));
    }

    #[test]
    fn a_document_opened_while_its_file_is_read_keeps_its_text() {
        let folder = Folder::new("open-wins", &[("schema.gsql", SCHEMA)]);
        let mut session = Session::in_folders(&[&folder]);
        folder.write("schema.gsql", &schema_of("Human"));
        session.take(files_changed(&[folder.uri("schema.gsql")], 2));
        session.open(&folder.uri("schema.gsql"), &schema_of("Robot"));
        session.take(workspace_symbols());
        assert!(session.knows("Robot"));
        assert!(!session.knows("Human"));
    }

    #[test]
    fn a_document_closed_while_its_file_is_read_is_indexed_as_it_is_then() {
        let folder = Folder::new("closed", &[("schema.gsql", SCHEMA)]);
        let mut session = Session::in_folders(&[&folder]);
        let schema = folder.uri("schema.gsql");
        folder.write("schema.gsql", &schema_of("Human"));
        session.take(files_changed(std::slice::from_ref(&schema), 2));
        session.open(&schema, &schema_of("Robot"));
        // Saved from the editor (which the server is not told of while the
        // document is open), then closed.
        folder.write("schema.gsql", &schema_of("Android"));
        session.close(&schema);
        session.take(workspace_symbols());
        assert!(session.knows("Android"));
        assert!(!session.knows("Human") && !session.knows("Robot"));
    }

    #[test]
    fn files_of_a_folder_that_left_while_they_were_read_are_not_indexed() {
        let kept = Folder::new("kept", &[("schema.gsql", SCHEMA)]);
        let gone =
            Folder::new("gone", &[("other.gsql", &schema_of("Robot"))]);
        let mut session = Session::in_folders(&[&kept, &gone]);
        assert!(session.knows("Robot"));
        gone.write("other.gsql", &schema_of("Android"));
        session.take(files_changed(&[gone.uri("other.gsql")], 2));
        session.change_folders(&[], &[&gone.0]);
        session.take(workspace_symbols());
        assert!(session.knows("Person"));
        assert!(!session.knows("Robot") && !session.knows("Android"));
    }

    #[test]
    fn a_file_deleted_after_it_changed_leaves_the_index() {
        let folder = Folder::new(
            "deleted",
            &[("schema.gsql", SCHEMA), ("other.gsql", &schema_of("Robot"))],
        );
        let mut session = Session::in_folders(&[&folder]);
        assert!(session.knows("Robot"));
        let other = [folder.uri("other.gsql")];
        folder.write("other.gsql", &schema_of("Android"));
        session.take(files_changed(&other, 2));
        folder.remove("other.gsql");
        session.take(files_changed(&other, 3));
        session.take(workspace_symbols());
        assert!(session.knows("Person"));
        assert!(!session.knows("Robot") && !session.knows("Android"));
    }

    #[test]
    fn deleted_and_changed_files_of_one_notification_are_kept_apart() {
        let folder = Folder::new(
            "mixed",
            &[
                ("a.gsql", &schema_of("Robot")),
                ("b.gsql", &schema_of("Android")),
                ("c.gsql", &schema_of("Cyborg")),
            ],
        );
        let mut session = Session::in_folders(&[&folder]);
        folder.remove("a.gsql");
        folder.write("b.gsql", &schema_of("Golem"));
        folder.remove("c.gsql");
        let changes = json!([
            { "uri": folder.uri("a.gsql"), "type": 3 },
            { "uri": folder.uri("b.gsql"), "type": 2 },
            { "uri": folder.uri("c.gsql"), "type": 3 },
        ]);
        session.take(notification(
            "workspace/didChangeWatchedFiles",
            json!({ "changes": changes }),
        ));
        session.take(workspace_symbols());
        assert!(session.knows("Golem"));
        for vertex in ["Robot", "Android", "Cyborg"] {
            assert!(!session.knows(vertex), "{vertex}");
        }
    }

    #[test]
    fn files_changed_again_before_they_were_read_are_indexed_as_they_are() {
        let folder = Folder::new(
            "again",
            &[("schema.gsql", SCHEMA), ("other.gsql", &schema_of("Robot"))],
        );
        let mut session = Session::in_folders(&[&folder]);
        let other = [folder.uri("other.gsql")];
        for vertex in ["Android", "Cyborg", "Golem"] {
            folder.write("other.gsql", &schema_of(vertex));
            session.take(files_changed(&other, 2));
        }
        session.take(workspace_symbols());
        assert!(session.knows("Golem"));
        for vertex in ["Robot", "Android", "Cyborg"] {
            assert!(!session.knows(vertex), "{vertex}");
        }
    }

    #[test]
    fn a_file_changed_in_a_folder_that_scans_skip_is_not_indexed() {
        let folder = Folder::new(
            "skipped",
            &[
                ("schema.gsql", SCHEMA),
                ("src/kept.gsql", &schema_of("Kept")),
                ("build/copy.gsql", &schema_of("Built")),
                (".cache/old.gsql", &schema_of("Hidden")),
                ("src/node_modules/dep.gsql", &schema_of("Dependency")),
            ],
        );
        let mut session = Session::in_folders(&[&folder]);
        let skipped = ["Built", "Hidden", "Dependency"];
        assert!(session.knows("Kept"));
        for vertex in skipped {
            assert!(!session.knows(vertex), "{vertex} after the scan");
        }
        // A build writes its copies again, and a new one; a source changes.
        folder.write("build/new.gsql", &schema_of("New"));
        folder.write("src/kept.gsql", &schema_of("Changed"));
        let changed = [
            folder.uri("build/copy.gsql"),
            folder.uri(".cache/old.gsql"),
            folder.uri("src/node_modules/dep.gsql"),
            folder.uri("build/new.gsql"),
            folder.uri("src/kept.gsql"),
        ];
        session.take(files_changed(&changed, 2));
        session.take(workspace_symbols());
        assert!(session.knows("Changed"));
        for vertex in skipped.into_iter().chain(["New", "Kept"]) {
            assert!(!session.knows(vertex), "{vertex} after the change");
        }
    }

    /// A scan follows a link into a folder that it skips under its own
    /// name: what it indexed there stays up to date, however the client
    /// spells the file.
    #[cfg(unix)]
    #[test]
    fn a_file_that_a_scan_reached_through_a_link_is_read_again_when_it_changes()
     {
        let folder = Folder::new(
            "linked",
            &[
                ("schema.gsql", SCHEMA),
                ("build/v3/a.gsql", &schema_of("Linked")),
            ],
        );
        std::os::unix::fs::symlink(
            folder.0.join("build/v3"),
            folder.0.join("latest"),
        )
        .unwrap();
        let mut session = Session::in_folders(&[&folder]);
        assert!(session.knows("Linked"));
        // By the name of the folder itself, then through the link.
        for (file, vertex) in
            [("build/v3/a.gsql", "Again"), ("latest/a.gsql", "Thrice")]
        {
            folder.write("build/v3/a.gsql", &schema_of(vertex));
            session.take(files_changed(&[folder.uri(file)], 2));
            session.take(workspace_symbols());
            assert!(session.knows(vertex), "{vertex}");
        }
        assert!(!session.knows("Linked") && !session.knows("Again"));
        // A new file there is found through the link, as by a scan.
        folder.write("build/v3/new.gsql", &schema_of("New"));
        session.take(files_changed(&[folder.uri("latest/new.gsql")], 1));
        session.take(workspace_symbols());
        assert!(session.knows("New"));
    }

    #[test]
    fn a_file_changed_in_a_skipped_folder_of_a_marked_project_is_not_indexed()
    {
        let project = Folder::new(
            "marked",
            &[
                (".gsqlroot", ""),
                ("schema.gsql", SCHEMA),
                ("queries/q.gsql", QUERY),
                ("build/copy.gsql", &schema_of("Built")),
            ],
        );
        // No workspace folder: the marked folder above the document is
        // scanned when it is opened.
        let mut session = Session::in_folders(&[]);
        session.open(&project.uri("queries/q.gsql"), QUERY);
        assert!(session.knows("Person"));
        assert!(!session.knows("Built"));
        project.write("schema.gsql", &schema_of("Human"));
        let changed =
            [project.uri("build/copy.gsql"), project.uri("schema.gsql")];
        session.take(files_changed(&changed, 2));
        session.take(workspace_symbols());
        assert!(session.knows("Human"));
        assert!(!session.knows("Built"));
    }

    #[test]
    fn a_file_changed_in_a_workspace_folder_named_like_a_skipped_one_is_indexed()
     {
        let folder = Folder::new(
            "named-build",
            &[
                ("schema.gsql", SCHEMA),
                ("build/gen.gsql", &schema_of("Built")),
            ],
        );
        // The build folder is a workspace folder of its own: it is scanned.
        let build = folder.0.join("build");
        let mut session = Session::start_at(&[&folder.0, &build]);
        session.scanned();
        assert!(session.knows("Built"));
        folder.write("build/gen.gsql", &schema_of("Rebuilt"));
        session.take(files_changed(&[folder.uri("build/gen.gsql")], 2));
        session.take(workspace_symbols());
        assert!(session.knows("Rebuilt"));
        assert!(!session.knows("Built"));
    }

    #[test]
    fn a_file_that_grew_larger_than_scans_index_leaves_the_index() {
        let folder = Folder::new(
            "grown",
            &[("schema.gsql", SCHEMA), ("big.gsql", &schema_of("Big"))],
        );
        let mut session = Session::in_folders(&[&folder]);
        assert!(session.knows("Big"));
        // 9 MB: more than the 8 MB up to which scans index a file.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(folder.0.join("big.gsql"))
            .unwrap();
        file.set_len(9 * 1024 * 1024).unwrap();
        drop(file);
        session.take(files_changed(&[folder.uri("big.gsql")], 2));
        session.take(workspace_symbols());
        assert!(session.knows("Person"));
        assert!(!session.knows("Big"));
    }

    #[test]
    fn a_scan_does_not_bring_back_a_file_as_it_was_before_it_changed() {
        let folder = Folder::new("scan-late", &[("schema.gsql", SCHEMA)]);
        let mut session = Session::start(&[&folder]);
        // The scan has read the file as it was; the server has yet to see
        // what it found.
        let scan = session.next_scan();
        folder.write("schema.gsql", &schema_of("Human"));
        session.take(files_changed(&[folder.uri("schema.gsql")], 2));
        session.take(workspace_symbols());
        assert!(session.knows("Human"));
        session.handle_event(scan);
        assert!(session.knows("Human"));
        assert!(!session.knows("Person"));
        // With no scan under way, nothing is remembered.
        assert!(session.server.changed_in_scan.is_empty());
    }

    #[test]
    fn a_scan_that_began_after_a_file_changed_indexes_it() {
        let kept = Folder::new("scan-first", &[("schema.gsql", SCHEMA)]);
        let back = Folder::new(
            "scan-second",
            &[("other.gsql", &schema_of("Robot"))],
        );
        let mut session = Session::start(&[&kept, &back]);
        // The first scan has read both folders; the server has yet to see
        // what it found.
        let first = session.next_scan();
        back.write("other.gsql", &schema_of("Android"));
        session.take(files_changed(&[back.uri("other.gsql")], 2));
        session.take(workspace_symbols());
        // The folder leaves and comes back: it is scanned again, now that
        // the file has changed.
        session.change_folders(&[], &[&back.0]);
        assert!(!session.knows("Android"));
        session.change_folders(&[&back.0], &[]);
        let second = session.next_scan();
        session.handle_event(second);
        assert!(session.knows("Android"));
        // The first scan does not bring the file back as it was.
        session.handle_event(first);
        assert!(session.knows("Android"));
        assert!(!session.knows("Robot"));
        assert!(session.knows("Person"));
    }

    #[test]
    fn a_file_that_cannot_be_read_stays_as_a_scan_found_it() {
        let folder = Folder::new(
            "scan-unread",
            &[("schema.gsql", SCHEMA), ("other.gsql", &schema_of("Robot"))],
        );
        let mut session = Session::start(&[&folder]);
        let scan = session.next_scan();
        // The client says that it changed, but what is there now cannot be
        // read as a file (a folder of that name): nothing new is known of
        // it.
        folder.remove("other.gsql");
        std::fs::create_dir(folder.0.join("other.gsql")).unwrap();
        session.take(files_changed(&[folder.uri("other.gsql")], 2));
        assert_eq!(session.running(), 1);
        session.take(workspace_symbols());
        session.handle_event(scan);
        assert!(session.knows("Robot"));
        session.take(files_changed(&[folder.uri("other.gsql")], 3));
        session.take(workspace_symbols());
        assert!(!session.knows("Robot"));
    }

    #[test]
    fn a_scan_does_not_bring_back_a_file_that_was_deleted_since() {
        let folder = Folder::new(
            "scan-deleted",
            &[("schema.gsql", SCHEMA), ("other.gsql", &schema_of("Robot"))],
        );
        let mut session = Session::start(&[&folder]);
        let scan = session.next_scan();
        folder.remove("other.gsql");
        session.take(files_changed(&[folder.uri("other.gsql")], 3));
        session.take(workspace_symbols());
        session.handle_event(scan);
        assert!(session.knows("Person"));
        assert!(!session.knows("Robot"));
    }

    #[test]
    fn a_scan_does_not_bring_back_a_file_as_it_was_before_it_was_saved_and_closed()
     {
        let folder = Folder::new("scan-closed", &[("schema.gsql", SCHEMA)]);
        let mut session = Session::start(&[&folder]);
        let scan = session.next_scan();
        let schema = folder.uri("schema.gsql");
        session.open(&schema, &schema_of("Human"));
        folder.write("schema.gsql", &schema_of("Human"));
        session.close(&schema);
        assert!(session.knows("Human"));
        session.handle_event(scan);
        assert!(session.knows("Human"));
        assert!(!session.knows("Person"));
    }

    #[test]
    fn a_folder_scanned_again_is_indexed_whatever_changed_during_the_first_scan()
     {
        let folder = Folder::new("scan-again", &[("schema.gsql", SCHEMA)]);
        let mut session = Session::start(&[&folder]);
        let scan = session.next_scan();
        folder.write("schema.gsql", &schema_of("Human"));
        session.take(files_changed(&[folder.uri("schema.gsql")], 2));
        session.take(workspace_symbols());
        session.handle_event(scan);
        // It changes once more, with no scan under way.
        folder.write("schema.gsql", &schema_of("Golem"));
        session.take(files_changed(&[folder.uri("schema.gsql")], 2));
        session.take(workspace_symbols());
        assert!(session.server.changed_in_scan.is_empty());
        // The folder leaves and comes back: all of it is read again.
        session.change_folders(&[], &[&folder.0]);
        assert!(!session.knows("Golem"));
        session.change_folders(&[&folder.0], &[]);
        session.scanned();
        assert!(session.knows("Golem"));
    }

    #[test]
    fn the_files_of_a_folder_removed_while_it_was_scanned_are_not_indexed() {
        let kept = Folder::new("scan-kept", &[("schema.gsql", SCHEMA)]);
        let gone =
            Folder::new("scan-gone", &[("other.gsql", &schema_of("Robot"))]);
        let mut session = Session::start(&[&kept, &gone]);
        session.change_folders(&[], &[&gone.0]);
        session.scanned();
        assert!(session.knows("Person"));
        assert!(!session.knows("Robot"));
    }

    #[test]
    fn a_folder_removed_and_added_again_while_it_was_scanned_is_indexed() {
        let kept = Folder::new("scan-stays", &[("schema.gsql", SCHEMA)]);
        let back =
            Folder::new("scan-back", &[("other.gsql", &schema_of("Robot"))]);
        let mut session = Session::start(&[&kept, &back]);
        session.change_folders(&[], &[&back.0]);
        session.change_folders(&[&back.0], &[]);
        session.scanned();
        assert!(session.knows("Person"));
        assert!(session.knows("Robot"));
    }

    #[test]
    fn a_nested_folder_removed_while_it_was_scanned_keeps_the_files_of_the_outer_one()
     {
        let outer = Folder::new(
            "scan-outer",
            &[
                ("schema.gsql", SCHEMA),
                ("sub/other.gsql", &schema_of("Robot")),
            ],
        );
        let inner = outer.0.join("sub");
        let mut session = Session::start_at(&[&outer.0, &inner]);
        session.change_folders(&[], &[&inner]);
        session.scanned();
        assert!(session.knows("Person"));
        assert!(session.knows("Robot"));
    }

    #[test]
    fn a_document_closed_in_a_folder_that_scans_skip_leaves_the_index() {
        let folder = Folder::new(
            "closed-skipped",
            &[
                ("schema.gsql", SCHEMA),
                ("build/copy.gsql", &schema_of("Built")),
            ],
        );
        let mut session = Session::in_folders(&[&folder]);
        assert!(!session.knows("Built"));
        let copy = folder.uri("build/copy.gsql");
        session.open(&copy, &schema_of("Built"));
        // (The text of an open document is indexed wherever its file is.)
        assert!(session.knows("Built"));
        session.close(&copy);
        assert!(session.knows("Person"));
        assert!(!session.knows("Built"));
        // Nor does it stay when it was opened twice over.
        session.open(&copy, &schema_of("Built"));
        session.open(&copy, &schema_of("Built"));
        session.close(&copy);
        assert!(!session.knows("Built"));
    }

    #[test]
    fn a_document_closed_after_its_folder_left_leaves_the_index() {
        let kept = Folder::new("closed-kept", &[("schema.gsql", SCHEMA)]);
        let gone = Folder::new(
            "closed-gone",
            &[("other.gsql", &schema_of("Robot"))],
        );
        let mut session = Session::in_folders(&[&kept, &gone]);
        let other = gone.uri("other.gsql");
        session.open(&other, &schema_of("Robot"));
        session.change_folders(&[], &[&gone.0]);
        // Held while it is open, and no longer.
        assert!(session.knows("Robot"));
        session.close(&other);
        assert!(session.knows("Person"));
        assert!(!session.knows("Robot"));
    }

    #[test]
    fn a_document_closed_over_a_file_larger_than_scans_index_leaves_the_index()
     {
        let folder = Folder::new(
            "closed-large",
            &[("schema.gsql", SCHEMA), ("big.gsql", &schema_of("Big"))],
        );
        // 9 MB: more than the 8 MB up to which scans index a file.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(folder.0.join("big.gsql"))
            .unwrap();
        file.set_len(9 * 1024 * 1024).unwrap();
        drop(file);
        let mut session = Session::in_folders(&[&folder]);
        assert!(!session.knows("Big"));
        let big = folder.uri("big.gsql");
        session.open(&big, &schema_of("Big"));
        assert!(session.knows("Big"));
        session.close(&big);
        assert!(session.knows("Person"));
        assert!(!session.knows("Big"));
    }

    /// A scan follows a link into a folder that it skips under its own
    /// name: a document of such a file stays indexed when it is closed,
    /// whichever way it was opened.
    #[cfg(unix)]
    #[test]
    fn a_document_closed_where_a_scan_came_through_a_link_stays_indexed() {
        let folder = Folder::new(
            "closed-linked",
            &[
                ("schema.gsql", SCHEMA),
                ("build/v3/a.gsql", &schema_of("Linked")),
            ],
        );
        std::os::unix::fs::symlink(
            folder.0.join("build/v3"),
            folder.0.join("latest"),
        )
        .unwrap();
        for file in ["build/v3/a.gsql", "latest/a.gsql"] {
            // Opened once the scan is merged, then before it is.
            for early in [false, true] {
                let mut session = Session::start(&[&folder]);
                let scan = session.next_scan();
                if !early {
                    session.handle_event(scan);
                    session.open(&folder.uri(file), &schema_of("Edited"));
                } else {
                    session.open(&folder.uri(file), &schema_of("Edited"));
                    session.handle_event(scan);
                }
                assert!(session.knows("Edited"), "{file} {early}");
                session.close(&folder.uri(file));
                // As it is on disk.
                assert!(session.knows("Linked"), "{file} {early}");
                assert!(!session.knows("Edited"), "{file} {early}");
            }
        }
    }

    #[test]
    fn the_files_of_a_removed_folder_that_another_would_skip_leave_the_index()
    {
        let outer = Folder::new(
            "removed-skipped",
            &[
                ("schema.gsql", SCHEMA),
                ("build/gen.gsql", &schema_of("Built")),
                ("build/sub/more.gsql", &schema_of("More")),
            ],
        );
        let build = outer.0.join("build");
        // Removed once the scan is merged, then while it is under way.
        for early in [false, true] {
            let mut session = Session::start_at(&[&outer.0, &build]);
            let scan = session.next_scan();
            if !early {
                session.handle_event(scan);
                assert!(session.knows("Built") && session.knows("More"));
                session.change_folders(&[], &[&build]);
            } else {
                session.change_folders(&[], &[&build]);
                session.handle_event(scan);
            }
            // As a scan of the outer folder alone leaves it.
            assert!(session.knows("Person"), "{early}");
            assert!(!session.knows("Built"), "{early}");
            assert!(!session.knows("More"), "{early}");
        }
    }

    /// A folder outside the workspace, linked into it: a scan follows the
    /// link, and so does what is known of its files afterwards.
    #[cfg(unix)]
    fn linked_from_outside(name: &str) -> (Folder, Folder) {
        let root =
            Folder::new(&format!("{name}-root"), &[("schema.gsql", SCHEMA)]);
        let other = Folder::new(
            &format!("{name}-other"),
            &[
                ("x.gsql", &schema_of("Outside")),
                ("y.gsql", &schema_of("Other")),
            ],
        );
        std::os::unix::fs::symlink(&other.0, root.0.join("ext")).unwrap();
        (root, other)
    }

    #[cfg(unix)]
    #[test]
    fn a_new_file_behind_a_link_out_of_the_workspace_is_indexed() {
        let (root, other) = linked_from_outside("link-new");
        let mut session = Session::in_folders(&[&root]);
        assert!(session.knows("Outside") && session.knows("Other"));
        other.write("new.gsql", &schema_of("Created"));
        other.write("x.gsql", &schema_of("Changed"));
        let changed = [root.uri("ext/new.gsql"), root.uri("ext/x.gsql")];
        session.take(files_changed(&changed, 2));
        session.take(workspace_symbols());
        assert!(session.knows("Created"));
        assert!(session.knows("Changed"));
        assert!(!session.knows("Outside"));
    }

    #[cfg(unix)]
    #[test]
    fn a_document_closed_behind_a_link_out_of_the_workspace_stays_indexed() {
        let (root, _other) = linked_from_outside("link-closed");
        let mut session = Session::in_folders(&[&root]);
        let x = root.uri("ext/x.gsql");
        session.open(&x, &schema_of("Edited"));
        session.close(&x);
        // The file as it is on disk, and its neighbours as before.
        assert!(session.knows("Outside"));
        assert!(session.knows("Other"));
        assert!(!session.knows("Edited"));
    }

    /// A scan does not follow a link that leads above the folder it scans
    /// (the whole disk may be there): nor is a file indexed that is named
    /// through such a link.
    #[cfg(unix)]
    #[test]
    fn a_file_named_through_a_link_above_the_workspace_is_not_indexed() {
        let parent = Folder::new(
            "link-above",
            &[
                ("ws/schema.gsql", SCHEMA),
                ("sibling/s.gsql", &schema_of("Sibling")),
            ],
        );
        let root = parent.0.join("ws");
        std::os::unix::fs::symlink(&parent.0, root.join("up")).unwrap();
        let mut session = Session::start_at(&[&root]);
        session.scanned();
        assert!(session.knows("Person"));
        assert!(!session.knows("Sibling"));
        let through = uri::from_path(&root.join("up/sibling/s.gsql"));
        session.take(files_changed(std::slice::from_ref(&through), 2));
        session.take(workspace_symbols());
        assert!(!session.knows("Sibling"));
        // Nor does it stay once a document of it is closed.
        session.open(&through, &schema_of("Sibling"));
        session.close(&through);
        assert!(!session.knows("Sibling"));
    }

    /// A folder with `schema.gsql`, `in.gsql` (Robot) and `out.gsql`
    /// (Android), as a scan leaves it that is past its limit with the last
    /// of them.
    fn scanned_past_its_limit(name: &str) -> (Folder, Session) {
        let folder = Folder::new(
            name,
            &[
                ("schema.gsql", SCHEMA),
                ("in.gsql", &schema_of("Robot")),
                ("out.gsql", &schema_of("Android")),
            ],
        );
        let mut session = Session::start(&[&folder]);
        // (In place of what the scan found: three files are within its
        // limit.)
        let _ = session.next_scan();
        let report = workspace::ScanReport {
            files: vec![
                folder.0.join("in.gsql"),
                folder.0.join("schema.gsql"),
            ],
            left_out: vec![folder.0.join("out.gsql")],
            ..Default::default()
        };
        let encoding = session.server.encoding;
        let scan = Scan::of(vec![folder.0.clone()], 0, report, encoding);
        session.handle_event(Event::Indexed(scan));
        assert!(session.knows("Person") && session.knows("Robot"));
        assert!(!session.knows("Android"));
        (folder, session)
    }

    #[test]
    fn a_file_that_a_scan_left_out_for_its_limit_is_not_indexed_when_it_changes()
     {
        let (folder, mut session) = scanned_past_its_limit("limit-changed");
        folder.write("in.gsql", &schema_of("Golem"));
        folder.write("out.gsql", &schema_of("Cyborg"));
        let changed = [folder.uri("in.gsql"), folder.uri("out.gsql")];
        session.take(files_changed(&changed, 2));
        session.take(workspace_symbols());
        // What the scan indexed is read again; what it left out stays out.
        assert!(session.knows("Golem"));
        assert!(!session.knows("Cyborg"));
    }

    #[test]
    fn a_document_of_a_file_that_a_scan_left_out_leaves_the_index_when_closed()
     {
        let (folder, mut session) = scanned_past_its_limit("limit-closed");
        let out = folder.uri("out.gsql");
        session.open(&out, &schema_of("Android"));
        assert!(session.knows("Android"));
        session.close(&out);
        assert!(!session.knows("Android"));
        // One of a file that the scan indexed stays.
        let kept = folder.uri("in.gsql");
        session.open(&kept, &schema_of("Edited"));
        session.close(&kept);
        assert!(session.knows("Robot"));
    }

    #[test]
    fn a_new_file_is_none_that_a_scan_left_out() {
        let (folder, mut session) = scanned_past_its_limit("limit-new");
        folder.write("new.gsql", &schema_of("New"));
        session.take(files_changed(&[folder.uri("new.gsql")], 1));
        session.take(workspace_symbols());
        assert!(session.knows("New"));
        // Nor is one that was deleted and comes back.
        let out = [folder.uri("out.gsql")];
        folder.remove("out.gsql");
        session.take(files_changed(&out, 3));
        folder.write("out.gsql", &schema_of("Reborn"));
        session.take(files_changed(&out, 1));
        session.take(workspace_symbols());
        assert!(session.knows("Reborn"));
    }

    #[test]
    fn a_later_scan_of_a_folder_takes_the_place_of_the_first() {
        let (folder, mut session) = scanned_past_its_limit("limit-later");
        assert_eq!(session.server.left_out.len(), 1);
        // The same folder again, and all of it this time.
        let report = workspace::scan_report(std::slice::from_ref(&folder.0));
        let encoding = session.server.encoding;
        let scan = Scan::of(vec![folder.0.clone()], 0, report, encoding);
        session.server.workspace.start_indexing();
        session.handle_event(Event::Indexed(scan));
        assert!(session.knows("Android"));
        assert!(session.server.left_out.is_empty());
    }

    #[test]
    fn a_folder_scanned_again_within_its_limit_is_indexed_whole() {
        let (folder, mut session) = scanned_past_its_limit("limit-again");
        // The folder leaves and comes back: this scan leaves nothing out.
        assert_eq!(session.server.left_out.len(), 1);
        session.change_folders(&[], &[&folder.0]);
        assert!(session.server.left_out.is_empty());
        session.change_folders(&[&folder.0], &[]);
        session.scanned();
        assert!(session.knows("Android"));
        folder.write("out.gsql", &schema_of("Cyborg"));
        session.take(files_changed(&[folder.uri("out.gsql")], 2));
        session.take(workspace_symbols());
        assert!(session.knows("Cyborg"));
    }

    /// `QUERY` with a variable more, and a statement that is half typed.
    fn half_typed() -> String {
        QUERY.replace("PRINT total;", "INT other = 1;\n  PRINT")
    }

    #[test]
    fn a_request_about_the_text_does_not_wait_for_the_whole_analysis() {
        let mut session = Session::new();
        session.edit(2, &half_typed());
        let position = json!({ "line": 3, "character": 7 });
        session.take(request(
            "textDocument/completion",
            json!({ "textDocument": { "uri": URI }, "position": position }),
        ));
        let messages = session.written();
        // Answered from the text as it is now, with nothing published yet.
        let labels: Vec<&str> = result(&messages)["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["label"].as_str())
            .collect();
        assert!(labels.contains(&"other"), "{labels:?}");
        assert_eq!(published(&messages), []);
        assert_eq!(session.server.changed, [URI]);
        let pause = session.server.settle_in();
        assert!(pause.is_some_and(|pause| !pause.is_zero()), "{pause:?}");
        // The client is silent: the rest follows.
        assert!(session.settle());
        let publications = published(&session.written());
        assert_eq!(publications.len(), 1, "{publications:?}");
        assert_eq!(publications[0].0, 2);
        assert!(publications[0].1 > 0);
        assert_eq!(session.server.settle_in(), None);
    }

    #[test]
    fn a_text_that_parses_is_analyzed_as_soon_as_the_client_is_silent() {
        let mut session = Session::new();
        assert_eq!(session.server.settle_in(), None);
        session.edit(2, &QUERY.replace("total = x", "total = x + 1"));
        assert_eq!(session.server.settle_in(), Some(Duration::ZERO));
        assert!(session.settle());
        assert_eq!(published(&session.written()), [(2, 0)]);
    }

    #[test]
    fn a_request_that_reads_the_index_waits_for_the_whole_analysis() {
        let mut session = Session::new();
        let text = format!(
            "{}CREATE QUERY added() {{\n  PRINT 1\n}}\n",
            half_typed()
        );
        session.edit(2, &text);
        session
            .take(request("workspace/symbol", json!({ "query": "added" })));
        let messages = session.written();
        // The diagnostics of the edit first, then an answer that knows of it.
        assert_eq!(published(&messages).len(), 1, "{messages:?}");
        assert!(matches!(messages.last(), Some(Message::Response { .. })));
        assert_eq!(result(&messages)[0]["name"], "added");
        assert_eq!(session.server.settle_in(), None);
    }

    #[test]
    fn the_analysis_ahead_of_the_input_gives_way_to_it() {
        let mut session = Session::new();
        session.edit(2, &half_typed());
        session.arrives();
        for _ in 0..MAX_GIVE_WAYS {
            assert!(!session.settle());
            assert_eq!(published(&session.written()), []);
            assert_eq!(session.server.changed, [URI]);
        }
        // It cannot be put off for ever.
        assert!(session.settle());
        assert_eq!(published(&session.written()).len(), 1);
        assert_eq!(session.server.settle_in(), None);
        // The message that waited is taken; each edit starts the count again.
        session.server.taken += 1;
        session.edit(3, &half_typed().replace("other", "another"));
        session.arrives();
        assert!(!session.settle());
        assert_eq!(published(&session.written()), []);
        assert_eq!(session.server.changed, [URI]);
        session.server.taken += 1;
        assert!(session.settle());
        assert_eq!(published(&session.written()).len(), 1);
    }
}
