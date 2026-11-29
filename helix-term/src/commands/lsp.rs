use futures_util::stream::FuturesUnordered;
use helix_lsp::{
    block_on,
    lsp::{
        self, CodeAction, CodeActionKind, CodeActionOrCommand, CodeActionTriggerKind,
        DiagnosticSeverity, NumberOrString,
    },
    util::{diagnostic_to_lsp_diagnostic, lsp_pos_to_pos, lsp_range_to_range, range_to_lsp_range},
    Client, LanguageServerId, OffsetEncoding,
};
use tokio_stream::StreamExt;
use tui::{text::Span, widgets::Row};

use super::{align_view, push_jump, Align, Context, Editor};

use helix_core::{
    diagnostic::DiagnosticProvider, syntax::config::LanguageServerFeature,
    text_annotations::InlineAnnotation, Rope, Selection, Uri,
};
use helix_stdx::path;
use helix_view::{
    action::Action as CodeActionItem,
    document::{DocumentInlayHints, DocumentInlayHintsId},
    editor::Action,
    handlers::lsp::SignatureHelpInvoked,
    theme::Style,
    Document, DocumentId, View,
};

use crate::{
    compositor::{self, Compositor},
    job::{Callback, Job},
    ui::{self, overlay::overlaid, FileLocation, Picker, Popup, PromptEvent},
};

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Display,
    future::Future,
    path::{Path, PathBuf},
};

/// Gets the first language server that is attached to a document which supports a specific feature.
/// If there is no configured language server that supports the feature, this displays a status message.
/// Using this macro in a context where the editor automatically queries the LSP
/// (instead of when the user explicitly does so via a keybind like `gd`)
/// will spam the "No configured language server supports \<feature>" status message confusingly.
#[macro_export]
macro_rules! language_server_with_feature {
    ($editor:expr, $doc:expr, $feature:expr) => {{
        let language_server = $doc.language_servers_with_feature($feature).next();
        match language_server {
            Some(language_server) => language_server,
            None => {
                $editor.set_error(format!(
                    "No configured language server supports {}",
                    $feature
                ));
                return;
            }
        }
    }};
}

/// A wrapper around `lsp::Location` that swaps out the LSP URI for `helix_core::Uri` and adds
/// the server's  offset encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Location {
    uri: Uri,
    range: lsp::Range,
    offset_encoding: OffsetEncoding,
}

fn lsp_location_to_location(
    location: lsp::Location,
    offset_encoding: OffsetEncoding,
) -> Option<Location> {
    let uri = match location.uri.try_into() {
        Ok(uri) => uri,
        Err(err) => {
            log::warn!("discarding invalid or unsupported URI: {err}");
            return None;
        }
    };
    Some(Location {
        uri,
        range: location.range,
        offset_encoding,
    })
}

struct SymbolInformationItem {
    location: Location,
    symbol: lsp::SymbolInformation,
    /// The symbol it is inside, as an index into the same list (document symbols only).
    parent: Option<usize>,
}

struct DiagnosticStyles {
    hint: Style,
    info: Style,
    warning: Style,
    error: Style,
}

struct PickerDiagnostic {
    location: Location,
    diag: lsp::Diagnostic,
}

fn location_to_file_location(location: &Location) -> Option<FileLocation<'_>> {
    let path = location.uri.as_path()?;
    let line = Some((
        location.range.start.line as usize,
        location.range.end.line as usize,
    ));
    Some((path.into(), line))
}

fn jump_to_location(editor: &mut Editor, location: &Location, action: Action) {
    let (view, doc) = current!(editor);
    push_jump(view, doc);

    let Some(path) = location.uri.as_path() else {
        let err = format!("unable to convert URI to filepath: {:?}", location.uri);
        editor.set_error(err);
        return;
    };
    jump_to_position(
        editor,
        path,
        location.range,
        location.offset_encoding,
        action,
    );
}

fn jump_to_position(
    editor: &mut Editor,
    path: &Path,
    range: lsp::Range,
    offset_encoding: OffsetEncoding,
    action: Action,
) {
    let doc = match editor.open(path, action) {
        Ok(id) => doc_mut!(editor, &id),
        Err(err) => {
            let err = format!("failed to open path: {:?}: {:?}", path, err);
            editor.set_error(err);
            return;
        }
    };
    let view = view_mut!(editor);
    // TODO: convert inside server
    let new_range = if let Some(new_range) = lsp_range_to_range(doc.text(), range, offset_encoding)
    {
        new_range
    } else {
        log::warn!("lsp position out of bounds - {:?}", range);
        return;
    };
    // we flip the range so that the cursor sits on the start of the symbol
    // (for example start of the function).
    doc.set_selection(view.id, Selection::single(new_range.head, new_range.anchor));
    if action.align_view(view, doc.id()) {
        align_view(doc, view, Align::Center);
    }
}

fn display_symbol_kind(kind: lsp::SymbolKind) -> &'static str {
    match kind {
        lsp::SymbolKind::FILE => "file",
        lsp::SymbolKind::MODULE => "module",
        lsp::SymbolKind::NAMESPACE => "namespace",
        lsp::SymbolKind::PACKAGE => "package",
        lsp::SymbolKind::CLASS => "class",
        lsp::SymbolKind::METHOD => "method",
        lsp::SymbolKind::PROPERTY => "property",
        lsp::SymbolKind::FIELD => "field",
        lsp::SymbolKind::CONSTRUCTOR => "construct",
        lsp::SymbolKind::ENUM => "enum",
        lsp::SymbolKind::INTERFACE => "interface",
        lsp::SymbolKind::FUNCTION => "function",
        lsp::SymbolKind::VARIABLE => "variable",
        lsp::SymbolKind::CONSTANT => "constant",
        lsp::SymbolKind::STRING => "string",
        lsp::SymbolKind::NUMBER => "number",
        lsp::SymbolKind::BOOLEAN => "boolean",
        lsp::SymbolKind::ARRAY => "array",
        lsp::SymbolKind::OBJECT => "object",
        lsp::SymbolKind::KEY => "key",
        lsp::SymbolKind::NULL => "null",
        lsp::SymbolKind::ENUM_MEMBER => "enummem",
        lsp::SymbolKind::STRUCT => "struct",
        lsp::SymbolKind::EVENT => "event",
        lsp::SymbolKind::OPERATOR => "operator",
        lsp::SymbolKind::TYPE_PARAMETER => "typeparam",
        _ => {
            log::warn!("Unknown symbol kind: {:?}", kind);
            ""
        }
    }
}

#[derive(Copy, Clone, PartialEq)]
enum DiagnosticsFormat {
    ShowSourcePath,
    HideSourcePath,
}

type DiagnosticsPicker = Picker<PickerDiagnostic, DiagnosticStyles>;

fn diag_picker(
    cx: &Context,
    diagnostics: impl IntoIterator<Item = (Uri, Vec<(lsp::Diagnostic, DiagnosticProvider)>)>,
    format: DiagnosticsFormat,
) -> DiagnosticsPicker {
    // TODO: drop current_path comparison and instead use workspace: bool flag?

    // flatten the map to a vec of (url, diag) pairs
    let mut flat_diag = Vec::new();
    for (uri, diags) in diagnostics {
        flat_diag.reserve(diags.len());

        for (diag, provider) in diags {
            if let Some(ls) = provider
                .language_server_id()
                .and_then(|id| cx.editor.language_server_by_id(id))
            {
                flat_diag.push(PickerDiagnostic {
                    location: Location {
                        uri: uri.clone(),
                        range: diag.range,
                        offset_encoding: ls.offset_encoding(),
                    },
                    diag,
                });
            }
        }
    }

    flat_diag.sort_by(|a, b| {
        a.diag
            .severity
            .unwrap_or(lsp::DiagnosticSeverity::HINT)
            .cmp(&b.diag.severity.unwrap_or(lsp::DiagnosticSeverity::HINT))
    });

    let styles = DiagnosticStyles {
        hint: cx.editor.theme.get("hint"),
        info: cx.editor.theme.get("info"),
        warning: cx.editor.theme.get("warning"),
        error: cx.editor.theme.get("error"),
    };

    let mut columns = vec![
        ui::PickerColumn::new(
            "severity",
            |item: &PickerDiagnostic, styles: &DiagnosticStyles| {
                match item.diag.severity {
                    Some(DiagnosticSeverity::HINT) => Span::styled("HINT", styles.hint),
                    Some(DiagnosticSeverity::INFORMATION) => Span::styled("INFO", styles.info),
                    Some(DiagnosticSeverity::WARNING) => Span::styled("WARN", styles.warning),
                    Some(DiagnosticSeverity::ERROR) => Span::styled("ERROR", styles.error),
                    _ => Span::raw(""),
                }
                .into()
            },
        ),
        ui::PickerColumn::new("source", |item: &PickerDiagnostic, _| {
            item.diag.source.as_deref().unwrap_or("").into()
        }),
        ui::PickerColumn::new("code", |item: &PickerDiagnostic, _| {
            match item.diag.code.as_ref() {
                Some(NumberOrString::Number(n)) => n.to_string().into(),
                Some(NumberOrString::String(s)) => s.as_str().into(),
                None => "".into(),
            }
        }),
        ui::PickerColumn::new("message", |item: &PickerDiagnostic, _| {
            item.diag.message.as_str().into()
        }),
    ];
    let mut primary_column = 3; // message

    if format == DiagnosticsFormat::ShowSourcePath {
        columns.insert(
            // between message code and message
            3,
            ui::PickerColumn::new("path", |item: &PickerDiagnostic, _| {
                if let Some(path) = item.location.uri.as_path() {
                    path::get_truncated_path(path)
                        .to_string_lossy()
                        .to_string()
                        .into()
                } else {
                    Default::default()
                }
            }),
        );
        primary_column += 1;
    }

    Picker::new(
        columns,
        primary_column,
        flat_diag,
        styles,
        move |cx, diag, action| {
            jump_to_location(cx.editor, &diag.location, action);
            let (view, doc) = current!(cx.editor);
            view.diagnostics_handler
                .immediately_show_diagnostic(doc, view.id);
        },
    )
    .with_preview(move |_editor, diag| location_to_file_location(&diag.location))
    .truncate_start(false)
}

pub fn symbol_picker(cx: &mut Context) {
    fn nested_to_flat(
        list: &mut Vec<SymbolInformationItem>,
        parent: Option<usize>,
        file: &lsp::TextDocumentIdentifier,
        uri: &Uri,
        symbol: lsp::DocumentSymbol,
        offset_encoding: OffsetEncoding,
    ) {
        let index = list.len();
        #[allow(deprecated)]
        list.push(SymbolInformationItem {
            parent,
            symbol: lsp::SymbolInformation {
                name: symbol.name,
                kind: symbol.kind,
                tags: symbol.tags,
                deprecated: symbol.deprecated,
                location: lsp::Location::new(file.uri.clone(), symbol.selection_range),
                container_name: None,
            },
            location: Location {
                uri: uri.clone(),
                range: symbol.selection_range,
                offset_encoding,
            },
        });
        for child in symbol.children.into_iter().flatten() {
            nested_to_flat(list, Some(index), file, uri, child, offset_encoding);
        }
    }
    let doc = doc!(cx.editor);

    let mut seen_language_servers = HashSet::new();

    let mut futures: FuturesUnordered<_> = doc
        .language_servers_with_feature(LanguageServerFeature::DocumentSymbols)
        .filter(|ls| seen_language_servers.insert(ls.id()))
        .map(|language_server| {
            let request = language_server.document_symbols(doc.identifier()).unwrap();
            let offset_encoding = language_server.offset_encoding();
            let doc_id = doc.identifier();
            let doc_uri = doc
                .uri()
                .expect("docs with active language servers must be backed by paths");

            async move {
                let symbols = match request.await? {
                    Some(symbols) => symbols,
                    None => return anyhow::Ok(vec![]),
                };
                // lsp has two ways to represent symbols (flat/nested)
                // convert the nested variant to flat, so that we have a homogeneous list
                let symbols = match symbols {
                    lsp::DocumentSymbolResponse::Flat(symbols) => {
                        // A flat list names the container of each symbol: it sits inside the nearest earlier one with that name.
                        let parents: Vec<Option<usize>> = (0..symbols.len())
                            .map(|i| {
                                let container = symbols[i].container_name.as_deref().filter(|c| !c.is_empty())?;
                                (0..i).rev().find(|&j| symbols[j].name == container)
                            })
                            .collect();
                        symbols
                            .into_iter()
                            .zip(parents)
                            .map(|(symbol, parent)| SymbolInformationItem {
                                location: Location {
                                    uri: doc_uri.clone(),
                                    range: symbol.location.range,
                                    offset_encoding,
                                },
                                symbol,
                                parent,
                            })
                            .collect()
                    }
                    lsp::DocumentSymbolResponse::Nested(symbols) => {
                        let mut flat_symbols = Vec::new();
                        for symbol in symbols {
                            nested_to_flat(
                                &mut flat_symbols,
                                None,
                                &doc_id,
                                &doc_uri,
                                symbol,
                                offset_encoding,
                            )
                        }
                        flat_symbols
                    }
                };
                Ok(symbols)
            }
        })
        .collect();

    if futures.is_empty() {
        cx.editor
            .set_error("No configured language server supports document symbols");
        return;
    }

    cx.jobs.callback(async move {
        let mut symbols = Vec::new();
        while let Some(response) = futures.next().await {
            match response {
                Ok(mut items) => {
                    // Parents are indices into the list of their own server: shift them into the merged one.
                    let base = symbols.len();
                    for item in &mut items {
                        item.parent = item.parent.map(|p| p + base);
                    }
                    symbols.append(&mut items)
                }
                Err(err) => log::error!("Error requesting document symbols: {err}"),
            }
        }
        let call = move |_editor: &mut Editor, compositor: &mut Compositor| {
            // The shared picker as a tree: symbols under the symbol they are inside, jump on accept.
            let candidates: Vec<pick::Candidate> = symbols
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let mut ancestors = Vec::new();
                    let mut up = s.parent;
                    while let Some(p) = up {
                        let a = &symbols[p];
                        ancestors.push(pick::Ancestor { id: p as u32, kind: Some(symbol_kind(a.symbol.kind)), label: a.symbol.name.clone(), order: a.location.range.start.line });
                        up = a.parent;
                    }
                    ancestors.reverse();
                    let hier = pick::Hier { id: i as u32, kind: Some(symbol_kind(s.symbol.kind)), order: s.location.range.start.line, ancestors };
                    pick::Candidate::hier(s.symbol.name.clone(), i.to_string(), hier)
                })
                .collect();
            let opts = pick::PickerOptions {
                mode: pick::Mode::Fuzzy,
                paths: false,
                root: helix_loader::find_workspace().0,
                preview: false,
                git: false,
                query: String::new(),
            };
            let picker = ui::pick::PickComponent::new(
                opts,
                move |p| pick::source::push_candidates(&p.injector(), candidates),
                move |_compositor, cx, picked| {
                    let Some(item) = picked.first().and_then(|i| i.parse::<usize>().ok()).and_then(|i| symbols.get(i)) else {
                        return;
                    };
                    jump_to_location(cx.editor, &item.location, Action::Replace);
                },
            )
            .with_title("Symbols")
            .with_tree(true);
            compositor.push(Box::new(picker))
        };

        Ok(Callback::EditorCompositor(Box::new(call)))
    });
}

pub fn workspace_symbol_picker(cx: &mut Context) {
    use std::sync::{atomic::Ordering, Arc, Mutex};

    let doc = doc!(cx.editor);
    let ids: Vec<_> = doc.language_servers_with_feature(LanguageServerFeature::WorkspaceSymbols).map(|ls| ls.id()).collect();
    let servers: Vec<_> = ids.into_iter().filter_map(|id| cx.editor.language_servers.get_by_id(id).cloned()).collect();
    if servers.is_empty() {
        cx.editor
            .set_error("No configured language server supports workspace symbols");
        return;
    }

    // The shared picker with a live source: every change of the query asks the language
    // servers again and the answers replace the list.
    let found: Arc<Mutex<Vec<SymbolInformationItem>>> = Arc::default();
    let results = found.clone();
    let source: pick::LiveSource = Box::new(move |query, injector, cancel| {
        let mut list = results.lock().unwrap();
        list.clear();
        drop(list);
        for server in &servers {
            let Some(request) = server.workspace_symbols(query.to_string()) else { continue };
            let offset_encoding = server.offset_encoding();
            let (results, injector, cancel) = (results.clone(), injector.clone(), cancel.clone());
            tokio::spawn(async move {
                let symbols = match request.await {
                    Ok(Some(lsp::WorkspaceSymbolResponse::Flat(symbols))) => symbols,
                    Ok(_) => return,
                    Err(err) => {
                        log::error!("Error requesting workspace symbols: {err}");
                        return;
                    }
                };
                for symbol in symbols {
                    let Ok(uri) = Uri::try_from(&symbol.location.uri) else { continue };
                    let path = uri.as_path().map(|p| path::get_relative_path(p).to_string_lossy().into_owned()).unwrap_or_else(|| symbol.location.uri.to_string());
                    let kind = symbol_kind(symbol.kind);
                    let line = symbol.location.range.start.line;
                    // Under its file, and under its container when the server names one. Headers shared by
                    // several symbols merge, so their ids come from what they stand for.
                    let header_id = |parts: &[&str]| -> u32 {
                        use std::hash::{Hash, Hasher};
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        parts.hash(&mut h);
                        0x8000_0000 | (h.finish() as u32 & 0x7fff_ffff)
                    };
                    let mut ancestors = vec![pick::Ancestor { id: header_id(&[&path]), kind: None, label: path.clone(), order: 0 }];
                    if let Some(container) = symbol.container_name.as_deref().filter(|c| !c.is_empty()) {
                        ancestors.push(pick::Ancestor { id: header_id(&[&path, container]), kind: Some(symbols_panel::Kind::Module), label: container.to_string(), order: 0 });
                    }
                    let name = symbol.name.clone();
                    let item = SymbolInformationItem { location: Location { uri, range: symbol.location.range, offset_encoding }, symbol, parent: None };
                    // Held across the push, so a newer query (which sets `cancel` first) never sees a stale entry.
                    let mut list = results.lock().unwrap();
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    list.push(item);
                    let index = list.len() - 1;
                    let hier = pick::Hier { id: index as u32, kind: Some(kind), order: line, ancestors };
                    injector.push(pick::Candidate::hier(name, index.to_string(), hier), |c, cols| cols[0] = c.display.as_str().into());
                }
            });
        }
    });

    let opts = pick::PickerOptions {
        mode: pick::Mode::Fuzzy,
        paths: false,
        root: helix_loader::find_workspace().0,
        preview: false,
        git: false,
        query: String::new(),
    };
    let picker = ui::pick::PickComponent::new(
        opts,
        |_| {},
        move |_compositor, cx, picked| {
            let list = found.lock().unwrap();
            let Some(item) = picked.first().and_then(|i| i.parse::<usize>().ok()).and_then(|i| list.get(i)) else {
                return;
            };
            jump_to_location(cx.editor, &item.location, Action::Replace);
        },
    )
    .with_title("Workspace symbols")
    .with_tree(true)
    .with_live(source);
    cx.push_layer(Box::new(picker));
}

pub fn diagnostics_picker(cx: &mut Context) {
    let doc = doc!(cx.editor);
    if let Some(uri) = doc.uri() {
        let diagnostics = cx.editor.diagnostics.get(&uri).cloned().unwrap_or_default();
        let picker = diag_picker(cx, [(uri, diagnostics)], DiagnosticsFormat::HideSourcePath);
        cx.push_layer(Box::new(overlaid(picker)));
    }
}

pub fn workspace_diagnostics_picker(cx: &mut Context) {
    // TODO not yet filtered by LanguageServerFeature, need to do something similar as Document::shown_diagnostics here for all open documents
    let diagnostics = cx.editor.diagnostics.clone();
    let picker = diag_picker(cx, diagnostics, DiagnosticsFormat::ShowSourcePath);
    cx.push_layer(Box::new(overlaid(picker)));
}

impl ui::menu::Item for CodeActionItem {
    type Data = ();
    fn format(&self, _data: &Self::Data) -> Row<'_> {
        self.title().into()
    }
}

pub fn code_action(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);

    let selection_range = doc.selection(view.id).primary();

    let mut futures: FuturesUnordered<_> =
        code_actions_for_range(doc, selection_range, None, CodeActionTriggerKind::INVOKED)
            .into_iter()
            .map(|(request, ls_id)| async move {
                let Some(mut actions) = request.await? else {
                    return anyhow::Ok(Vec::new());
                };

                // remove disabled code actions
                actions.retain(|action| {
                    matches!(
                        action,
                        CodeActionOrCommand::Command(_)
                            | CodeActionOrCommand::CodeAction(CodeAction { disabled: None, .. })
                    )
                });

                Ok(actions
                    .into_iter()
                    .map(|lsp_item| CodeActionItem::lsp(ls_id, lsp_item))
                    .collect())
            })
            .collect();

    if futures.is_empty() {
        cx.editor
            .set_error("No configured language server supports code actions");
        return;
    }

    cx.jobs.callback(async move {
        let mut actions = Vec::new();

        while let Some(output) = futures.next().await {
            match output {
                Ok(mut items) => actions.append(&mut items),
                Err(err) => log::error!("while gathering code actions: {err}"),
            }
        }

        // Sort the gathered actions into a useful order, highest priority first. See
        // `lsp_code_action_priority` for how LSP actions are ranked.
        actions.sort_by_key(|action| std::cmp::Reverse(action.priority));

        let call = move |editor: &mut Editor, compositor: &mut Compositor| {
            if actions.is_empty() {
                editor.set_error("No code actions available");
                return;
            }
            let mut picker = ui::Menu::new(actions, (), move |editor, action, event| {
                if event != PromptEvent::Validate {
                    return;
                }
                // Always present on validate.
                action.unwrap().execute(editor);
            });
            picker.move_down(); // pre-select the first item

            let popup = Popup::new("code-action", picker)
                .with_scrollbar(false)
                .auto_close(true);

            compositor.replace_or_push("code-action", popup);
        };

        Ok(Callback::EditorCompositor(Box::new(call)))
    });
}

// Extracting this to a type alias would require boxing this future
#[allow(clippy::type_complexity)]
pub(crate) fn code_actions_for_range(
    doc: &Document,
    range: helix_core::Range,
    only: Option<Vec<CodeActionKind>>,
    trigger_kind: CodeActionTriggerKind,
) -> Vec<(
    impl Future<Output = Result<Option<Vec<CodeActionOrCommand>>, helix_lsp::Error>>,
    LanguageServerId,
)> {
    let mut seen_language_servers = HashSet::new();

    doc.language_servers_with_feature(LanguageServerFeature::CodeAction)
        .filter(|ls| seen_language_servers.insert(ls.id()))
        // TODO this should probably already been filtered in something like "language_servers_with_feature"
        .filter_map(|language_server| {
            let offset_encoding = language_server.offset_encoding();
            let language_server_id = language_server.id();
            let lsp_range = range_to_lsp_range(doc.text(), range, offset_encoding);
            // Filter and convert overlapping diagnostics
            let code_action_context = lsp::CodeActionContext {
                diagnostics: doc
                    .diagnostics()
                    .iter()
                    .filter(|&diag| {
                        range.overlaps(&helix_core::Range::new(diag.range.start, diag.range.end))
                    })
                    .map(|diag| diagnostic_to_lsp_diagnostic(doc.text(), diag, offset_encoding))
                    .collect(),
                only: only.clone(),
                trigger_kind: Some(trigger_kind),
            };
            let code_action_request =
                language_server.code_actions(doc.identifier(), lsp_range, code_action_context)?;
            Some((code_action_request, language_server_id))
        })
        .collect::<Vec<_>>()
}

/// Build the job chain that runs a document's configured `code-actions-on-save`
/// kinds, in order, each against the latest document state, before running
/// `tail` (the auto-format / save job). Returns `tail` unchanged when nothing is
/// configured.
pub fn code_actions_on_save(
    cx: &compositor::Context,
    doc_id: DocumentId,
    tail: Option<Job>,
) -> Option<Job> {
    let kinds = doc!(cx.editor, &doc_id)
        .language_config()
        .and_then(|config| config.code_actions_on_save.clone());
    let Some(kinds) = kinds else {
        return tail;
    };
    let kinds: VecDeque<CodeActionKind> = kinds.into_iter().map(CodeActionKind::from).collect();
    code_action_on_save_step(doc_id, kinds, tail)
}

/// One link of the on-save chain: request the next kind's actions on the current
/// document, apply them, then recurse for the rest. Each link is built lazily (as
/// a `Followup`) so it reads the document after the previous link's edits, and
/// runs the configured kinds strictly in order.
fn code_action_on_save_step(
    doc_id: DocumentId,
    mut kinds: VecDeque<CodeActionKind>,
    tail: Option<Job>,
) -> Option<Job> {
    let Some(kind) = kinds.pop_front() else {
        // All kinds applied. Fall through to auto-format / save.
        return tail;
    };

    let build_request = move |editor: &mut Editor| -> Option<Job> {
        // The document could have been closed mid-chain
        if !editor.documents.contains_key(&doc_id) {
            return None;
        }
        let doc = doc!(editor, &doc_id);
        let version = doc.version();
        let full_range = helix_core::Range::new(0, doc.text().len_chars());
        let Some((request, ls_id)) = code_actions_for_range(
            doc,
            full_range,
            Some(vec![kind.clone()]),
            CodeActionTriggerKind::INVOKED,
        )
        .into_iter()
        .next() else {
            // No server offers this kind for the document: skip to the next.
            return code_action_on_save_step(doc_id, kinds, tail);
        };

        let future = async move {
            let actions = request.await?;
            let resolve = move |editor: &mut Editor| -> Option<Job> {
                resolve_and_apply_code_actions_of_kind(
                    editor, doc_id, version, ls_id, kind, kinds, tail, actions,
                )
            };
            Ok(Callback::Followup(Box::new(resolve)))
        };
        Some(Job::with_callback(future).wait_before_exiting())
    };

    Some(
        Job::with_callback(async move { Ok(Callback::Followup(Box::new(build_request))) })
            .wait_before_exiting(),
    )
}

/// An action matches a requested kind when its kind equals the request or is a
/// sub-kind (`source.fixAll.eslint` matches `source.fixAll`, per the LSP kind
/// hierarchy). Actions without a kind are skipped, so a server that ignores the
/// `only` filter can't slip an unrelated action into a save.
fn code_action_kind_matches(action: &CodeAction, requested: &CodeActionKind) -> bool {
    action.kind.as_ref().is_some_and(|kind| {
        let (kind, requested) = (kind.as_str(), requested.as_str());
        kind == requested
            || (kind.starts_with(requested) && kind[requested.len()..].starts_with('.'))
    })
}

/// One matching action, in server order: an edit ready to apply, or a  future
/// resolving the action's edit off the event loop.
///
/// Keeping one ordered list preserves apply order, which matters when a kind yields
/// several edits.
type ResolveFuture =
    std::pin::Pin<Box<dyn Future<Output = Result<lsp::CodeAction, helix_lsp::Error>> + Send>>;
enum ResolveStep {
    Ready(lsp::WorkspaceEdit),
    Resolve(ResolveFuture),
}

/// Resolve (off the event loop) and apply the actions matching `kind`, then
/// continue the on-save chain. The resolve is awaited in the returned job.
#[allow(clippy::too_many_arguments)]
fn resolve_and_apply_code_actions_of_kind(
    editor: &mut Editor,
    doc_id: DocumentId,
    version: i32,
    ls_id: LanguageServerId,
    kind: CodeActionKind,
    kinds: VecDeque<CodeActionKind>,
    tail: Option<Job>,
    actions: Option<Vec<CodeActionOrCommand>>,
) -> Option<Job> {
    // Build the matching actions, in order, while holding the language-server
    // borrow, resolving only those the server left incomplete.
    let prepared = (|| -> Option<(OffsetEncoding, Vec<ResolveStep>)> {
        let actions = actions?;
        if editor.documents.get(&doc_id)?.version() != version {
            log::debug!("code-actions-on-save: document changed, skipping {kind:?}");
            return None;
        }
        let ls = editor.language_server_by_id(ls_id)?;
        let steps = actions
            .iter()
            .filter_map(|action| match action {
                CodeActionOrCommand::CodeAction(ca) if ca.disabled.is_none() => Some(ca),
                _ => None,
            })
            .filter(|ca| code_action_kind_matches(ca, &kind))
            .filter_map(|ca| {
                // Resolve only when the server left out the edit or command.
                if ca.edit.is_none() || ca.command.is_none() {
                    if let Some(future) = ls.resolve_code_action(ca) {
                        return Some(ResolveStep::Resolve(Box::pin(future)));
                    }
                }
                ca.edit.clone().map(ResolveStep::Ready)
            })
            .collect();
        Some((ls.offset_encoding(), steps))
    })();
    let Some((offset_encoding, steps)) = prepared else {
        return code_action_on_save_step(doc_id, kinds, tail);
    };

    let future = async move {
        let mut edits = Vec::new();
        for step in steps {
            match step {
                ResolveStep::Ready(edit) => edits.push(edit),
                ResolveStep::Resolve(future) => match future.await {
                    Ok(resolved) => edits.extend(resolved.edit),
                    Err(err) => log::error!("code-actions-on-save: resolve failed: {err:?}"),
                },
            }
        }
        let apply = move |editor: &mut Editor| -> Option<Job> {
            // A plain :w runs this in the live event loop so the document can
            // change while resolving: re-check the version and skip rather than
            // applying a stale edit.
            if editor
                .documents
                .get(&doc_id)
                .is_some_and(|doc| doc.version() == version)
            {
                for edit in &edits {
                    if let Err(err) = editor.apply_workspace_edit(offset_encoding, edit) {
                        log::error!("code-actions-on-save: failed to apply edit: {err:?}");
                    }
                }
            } else {
                log::debug!("code-actions-on-save: document changed, skipping {kind:?}");
            }
            code_action_on_save_step(doc_id, kinds, tail)
        };
        Ok(Callback::Followup(Box::new(apply)))
    };
    Some(Job::with_callback(future).wait_before_exiting())
}

#[derive(Debug)]
pub struct ApplyEditError {
    pub kind: ApplyEditErrorKind,
    pub failed_change_idx: usize,
}

#[derive(Debug)]
pub enum ApplyEditErrorKind {
    DocumentChanged,
    FileNotFound,
    UnknownURISchema,
    IoError(std::io::Error),
    // TODO: check edits before applying and propagate failure
    // InvalidEdit,
}

impl Display for ApplyEditErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApplyEditErrorKind::DocumentChanged => f.write_str("document has changed"),
            ApplyEditErrorKind::FileNotFound => f.write_str("file not found"),
            ApplyEditErrorKind::UnknownURISchema => f.write_str("URI schema not supported"),
            ApplyEditErrorKind::IoError(err) => f.write_str(&format!("{err}")),
        }
    }
}

/// The candidates of the locations picker: one per location, under its file, with the line it is
/// on and the place inside the line highlighted. The text comes from the open document when the
/// file is open (unsaved edits included), else from the file; a location whose text cannot be read
/// shows an empty line. Accepting a candidate returns the index of its location.
fn location_candidates(
    editor: &Editor,
    locations: &[Location],
    cwdir: &Path,
) -> Vec<pick::Candidate> {
    let mut files: HashMap<PathBuf, Rope> = HashMap::new();
    let mut text_of = |path: &Path| -> Option<Rope> {
        if let Some(text) = files.get(path) {
            return Some(text.clone());
        }
        let text = editor
            .document_by_path(path)
            .map(|doc| doc.text().clone())
            .or_else(|| std::fs::read_to_string(path).ok().map(|s| Rope::from_str(&s)))?;
        files.insert(path.to_path_buf(), text.clone());
        Some(text)
    };
    locations
        .iter()
        .enumerate()
        .map(|(index, location)| {
            let path = location.uri.as_path();
            let shown = match path {
                Some(path) => path.strip_prefix(cwdir).unwrap_or(path).to_string_lossy().into_owned(),
                None => location.uri.to_string(),
            };
            let line = location.range.start.line as usize;
            let (text, hit, col) = path
                .and_then(&mut text_of)
                .and_then(|text| line_and_hit(&text, location))
                .unwrap_or_default();
            let mut candidate = pick::Candidate::grep(pick::Loc {
                path: shown,
                line: line as u32 + 1,
                col,
                text,
                hit,
            });
            candidate.raw = Some(index.to_string());
            candidate
        })
        .collect()
}

/// The trimmed text of the line `location` starts on, the bytes of it the location covers (up to the
/// end of the line), and the 1-based column it starts at.
fn line_and_hit(text: &Rope, location: &Location) -> Option<(String, std::ops::Range<usize>, u32)> {
    let range = &location.range;
    let line = range.start.line as usize;
    if line >= text.len_lines() {
        return None;
    }
    let line_start = text.line_to_char(line);
    let content = text.line(line).to_string();
    let indent = content.len() - content.trim_start().len();
    let shown = content.trim().to_string();
    let from = lsp_pos_to_pos(text, range.start, location.offset_encoding)?.checked_sub(line_start)?;
    let to = if range.end.line == range.start.line {
        lsp_pos_to_pos(text, range.end, location.offset_encoding)?.checked_sub(line_start)?
    } else {
        from
    };
    let byte_of = |chars: usize| content.char_indices().nth(chars).map_or(content.len(), |(b, _)| b);
    let start = byte_of(from).saturating_sub(indent).min(shown.len());
    let end = byte_of(to).saturating_sub(indent).min(shown.len());
    let hit = if shown.is_char_boundary(start) && shown.is_char_boundary(end) {
        start..end
    } else {
        0..0
    };
    Some((shown, hit, from as u32 + 1))
}

/// Jumps to the only location, or lets the user pick one of several in the shared picker: the
/// locations under their files, with the file previewed at the line. `title` names what they are
/// (references, definitions). Precondition: `locations` should be non-empty.
fn goto_impl(
    editor: &mut Editor,
    compositor: &mut Compositor,
    locations: Vec<Location>,
    title: &str,
) {
    let cwdir = helix_stdx::env::current_working_dir();

    match locations.len() {
        1 => {
            jump_to_location(editor, &locations[0], Action::Replace);
        }
        0 => unreachable!("`locations` should be non-empty for `goto_impl`"),
        _ => {
            let candidates = location_candidates(editor, &locations, &cwdir);
            let opts = pick::PickerOptions {
                mode: pick::Mode::Fuzzy,
                paths: true,
                root: cwdir,
                preview: true,
                git: false,
                query: String::new(),
            };
            let picker = ui::pick::PickComponent::new(
                opts,
                move |p| pick::source::push_candidates(&p.injector(), candidates),
                move |_compositor, cx, picked| {
                    let Some(location) = picked
                        .first()
                        .and_then(|i| i.parse::<usize>().ok())
                        .and_then(|i| locations.get(i))
                    else {
                        return;
                    };
                    jump_to_location(cx.editor, location, Action::Replace);
                },
            )
            .with_title(title)
            .with_tree(true);
            compositor.push(Box::new(picker));
        }
    }
}

fn goto_single_impl<P, F>(cx: &mut Context, feature: LanguageServerFeature, request_provider: P)
where
    P: Fn(&Client, lsp::Position, lsp::TextDocumentIdentifier) -> Option<F>,
    F: Future<Output = helix_lsp::Result<Option<lsp::GotoDefinitionResponse>>> + 'static + Send,
{
    let (view, doc) = current_ref!(cx.editor);
    let mut futures: FuturesUnordered<_> = doc
        .language_servers_with_feature(feature)
        .map(|language_server| {
            let offset_encoding = language_server.offset_encoding();
            let pos = doc.position(view.id, offset_encoding);
            let future = request_provider(language_server, pos, doc.identifier()).unwrap();
            async move { anyhow::Ok((future.await?, offset_encoding)) }
        })
        .collect();

    let title = match feature {
        LanguageServerFeature::GotoDeclaration => "Declarations",
        LanguageServerFeature::GotoDefinition => "Definitions",
        LanguageServerFeature::GotoTypeDefinition => "Type definitions",
        LanguageServerFeature::GotoImplementation => "Implementations",
        _ => "Locations",
    };
    cx.jobs.callback(async move {
        let mut locations = Vec::new();
        while let Some(response) = futures.next().await {
            match response {
                Ok((response, offset_encoding)) => match response {
                    Some(lsp::GotoDefinitionResponse::Scalar(lsp_location)) => {
                        locations.extend(lsp_location_to_location(lsp_location, offset_encoding));
                    }
                    Some(lsp::GotoDefinitionResponse::Array(lsp_locations)) => {
                        locations.extend(lsp_locations.into_iter().flat_map(|location| {
                            lsp_location_to_location(location, offset_encoding)
                        }));
                    }
                    Some(lsp::GotoDefinitionResponse::Link(lsp_locations)) => {
                        locations.extend(
                            lsp_locations
                                .into_iter()
                                .map(|location_link| {
                                    lsp::Location::new(
                                        location_link.target_uri,
                                        location_link.target_range,
                                    )
                                })
                                .flat_map(|location| {
                                    lsp_location_to_location(location, offset_encoding)
                                }),
                        );
                    }
                    None => (),
                },
                Err(err) => log::error!("Error requesting locations: {err}"),
            }
        }
        let call = move |editor: &mut Editor, compositor: &mut Compositor| {
            if locations.is_empty() {
                editor.set_error(match feature {
                    LanguageServerFeature::GotoDeclaration => "No declaration found.",
                    LanguageServerFeature::GotoDefinition => "No definition found.",
                    LanguageServerFeature::GotoTypeDefinition => "No type definition found.",
                    LanguageServerFeature::GotoImplementation => "No implementation found.",
                    _ => "No location found.",
                });
            } else {
                goto_impl(editor, compositor, locations, title);
            }
        };
        Ok(Callback::EditorCompositor(Box::new(call)))
    });
}

pub fn goto_declaration(cx: &mut Context) {
    goto_single_impl(
        cx,
        LanguageServerFeature::GotoDeclaration,
        |ls, pos, doc_id| ls.goto_declaration(doc_id, pos, None),
    );
}

pub fn goto_definition(cx: &mut Context) {
    goto_single_impl(
        cx,
        LanguageServerFeature::GotoDefinition,
        |ls, pos, doc_id| ls.goto_definition(doc_id, pos, None),
    );
}

pub fn goto_type_definition(cx: &mut Context) {
    goto_single_impl(
        cx,
        LanguageServerFeature::GotoTypeDefinition,
        |ls, pos, doc_id| ls.goto_type_definition(doc_id, pos, None),
    );
}

pub fn goto_implementation(cx: &mut Context) {
    goto_single_impl(
        cx,
        LanguageServerFeature::GotoImplementation,
        |ls, pos, doc_id| ls.goto_implementation(doc_id, pos, None),
    );
}

pub fn goto_reference(cx: &mut Context) {
    let config = cx.editor.config();
    let (view, doc) = current_ref!(cx.editor);

    let mut futures: FuturesUnordered<_> = doc
        .language_servers_with_feature(LanguageServerFeature::GotoReference)
        .map(|language_server| {
            let offset_encoding = language_server.offset_encoding();
            let pos = doc.position(view.id, offset_encoding);
            let future = language_server
                .goto_reference(
                    doc.identifier(),
                    pos,
                    config.lsp.goto_reference_include_declaration,
                    None,
                )
                .unwrap();
            async move { anyhow::Ok((future.await?, offset_encoding)) }
        })
        .collect();

    cx.jobs.callback(async move {
        let mut locations = Vec::new();
        while let Some(response) = futures.next().await {
            match response {
                Ok((lsp_locations, offset_encoding)) => locations.extend(
                    lsp_locations
                        .into_iter()
                        .flatten()
                        .flat_map(|location| lsp_location_to_location(location, offset_encoding)),
                ),
                Err(err) => log::error!("Error requesting references: {err}"),
            }
        }
        let call = move |editor: &mut Editor, compositor: &mut Compositor| {
            if locations.is_empty() {
                editor.set_error("No references found.");
            } else {
                goto_impl(editor, compositor, locations, "References");
            }
        };
        Ok(Callback::EditorCompositor(Box::new(call)))
    });
}

pub fn signature_help(cx: &mut Context) {
    cx.editor
        .handlers
        .trigger_signature_help(SignatureHelpInvoked::Manual, cx.editor)
}

pub fn hover(cx: &mut Context) {
    use ui::lsp::hover::Hover;

    let (view, doc) = current!(cx.editor);
    if doc
        .language_servers_with_feature(LanguageServerFeature::Hover)
        .count()
        == 0
    {
        cx.editor
            .set_error("No configured language server supports hover");
        return;
    }

    let mut seen_language_servers = HashSet::new();
    let mut futures: FuturesUnordered<_> = doc
        .language_servers_with_feature(LanguageServerFeature::Hover)
        .filter(|ls| seen_language_servers.insert(ls.id()))
        .map(|language_server| {
            let server_name = language_server.name().to_string();
            // TODO: factor out a doc.position_identifier() that returns lsp::TextDocumentPositionIdentifier
            let pos = doc.position(view.id, language_server.offset_encoding());
            let request = language_server
                .text_document_hover(doc.identifier(), pos, None)
                .unwrap();

            async move { anyhow::Ok((server_name, request.await?)) }
        })
        .collect();

    cx.jobs.callback(async move {
        let mut hovers: Vec<(String, lsp::Hover)> = Vec::new();

        while let Some(response) = futures.next().await {
            match response {
                Ok((server_name, Some(hover))) => hovers.push((server_name, hover)),
                Ok(_) => (),
                Err(err) => log::error!("Error requesting hover: {err}"),
            }
        }

        let call = move |editor: &mut Editor, compositor: &mut Compositor| {
            if hovers.is_empty() {
                editor.set_status("No hover results available.");
                return;
            }

            // create new popup
            let contents = Hover::new(hovers, editor.syn_loader.clone());
            let popup = Popup::new(Hover::ID, contents).auto_close(true);
            compositor.replace_or_push(Hover::ID, popup);
        };
        Ok(Callback::EditorCompositor(Box::new(call)))
    });
}

pub fn rename_symbol(cx: &mut Context) {
    fn get_prefill_from_word_boundary(editor: &Editor) -> String {
        let (view, doc) = current_ref!(editor);
        let text = doc.text().slice(..);
        let primary_selection = doc.selection(view.id).primary();
        if primary_selection.len() > 1 {
            primary_selection
        } else {
            use helix_core::textobject::{textobject_word, TextObject};
            textobject_word(text, primary_selection, TextObject::Inside, 1, false)
        }
        .fragment(text)
        .into()
    }

    fn get_prefill_from_lsp_response(
        editor: &Editor,
        offset_encoding: OffsetEncoding,
        response: Option<lsp::PrepareRenameResponse>,
    ) -> Result<String, &'static str> {
        match response {
            Some(lsp::PrepareRenameResponse::Range(range)) => {
                let text = doc!(editor).text();

                Ok(lsp_range_to_range(text, range, offset_encoding)
                    .ok_or("lsp sent invalid selection range for rename")?
                    .fragment(text.slice(..))
                    .into())
            }
            Some(lsp::PrepareRenameResponse::RangeWithPlaceholder { placeholder, .. }) => {
                Ok(placeholder)
            }
            Some(lsp::PrepareRenameResponse::DefaultBehavior { .. }) => {
                Ok(get_prefill_from_word_boundary(editor))
            }
            None => Err("lsp did not respond to prepare rename request"),
        }
    }

    fn create_rename_prompt(
        editor: &Editor,
        prefill: String,
        history_register: Option<char>,
        language_server_id: Option<LanguageServerId>,
    ) -> Box<ui::Prompt> {
        let prompt = ui::Prompt::new(
            "rename-to:".into(),
            history_register,
            ui::completers::none,
            move |cx: &mut compositor::Context, input: &str, event: PromptEvent| {
                if event != PromptEvent::Validate {
                    return;
                }
                let (view, doc) = current!(cx.editor);

                let Some(language_server) = doc
                    .language_servers_with_feature(LanguageServerFeature::RenameSymbol)
                    .find(|ls| language_server_id.is_none_or(|id| id == ls.id()))
                else {
                    cx.editor
                        .set_error("No configured language server supports symbol renaming");
                    return;
                };

                let offset_encoding = language_server.offset_encoding();
                let pos = doc.position(view.id, offset_encoding);
                let future = language_server
                    .rename_symbol(doc.identifier(), pos, input.to_string())
                    .unwrap();

                match block_on(future) {
                    Ok(edits) => {
                        let _ = cx
                            .editor
                            .apply_workspace_edit(offset_encoding, &edits.unwrap_or_default());
                    }
                    Err(err) => cx.editor.set_error(err.to_string()),
                }
            },
        )
        .with_line(prefill, editor);

        Box::new(prompt)
    }

    let (view, doc) = current_ref!(cx.editor);
    let history_register = cx.register;

    if doc
        .language_servers_with_feature(LanguageServerFeature::RenameSymbol)
        .next()
        .is_none()
    {
        cx.editor
            .set_error("No configured language server supports symbol renaming");
        return;
    }

    let language_server_with_prepare_rename_support = doc
        .language_servers_with_feature(LanguageServerFeature::RenameSymbol)
        .find(|ls| {
            matches!(
                ls.capabilities().rename_provider,
                Some(lsp::OneOf::Right(lsp::RenameOptions {
                    prepare_provider: Some(true),
                    ..
                }))
            )
        });

    if let Some(language_server) = language_server_with_prepare_rename_support {
        let ls_id = language_server.id();
        let offset_encoding = language_server.offset_encoding();
        let pos = doc.position(view.id, offset_encoding);
        let future = language_server
            .prepare_rename(doc.identifier(), pos)
            .unwrap();
        cx.callback(
            future,
            move |editor, compositor, response: Option<lsp::PrepareRenameResponse>| {
                let prefill = match get_prefill_from_lsp_response(editor, offset_encoding, response)
                {
                    Ok(p) => p,
                    Err(e) => {
                        editor.set_error(e);
                        return;
                    }
                };

                let prompt = create_rename_prompt(editor, prefill, history_register, Some(ls_id));

                compositor.push(prompt);
            },
        );
    } else {
        let prefill = get_prefill_from_word_boundary(cx.editor);
        let prompt = create_rename_prompt(cx.editor, prefill, history_register, None);
        cx.push_layer(prompt);
    }
}

pub fn select_references_to_symbol_under_cursor(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let language_server =
        language_server_with_feature!(cx.editor, doc, LanguageServerFeature::DocumentHighlight);
    let offset_encoding = language_server.offset_encoding();
    let pos = doc.position(view.id, offset_encoding);
    let future = language_server
        .text_document_document_highlight(doc.identifier(), pos, None)
        .unwrap();

    cx.callback(
        future,
        move |editor, _compositor, response: Option<Vec<lsp::DocumentHighlight>>| {
            let document_highlights = match response {
                Some(highlights) if !highlights.is_empty() => highlights,
                _ => return,
            };
            let (view, doc) = current!(editor);
            let text = doc.text();
            let pos = doc.selection(view.id).primary().cursor(text.slice(..));

            // We must find the range that contains our primary cursor to prevent our primary cursor to move
            let mut primary_index = 0;
            let ranges = document_highlights
                .iter()
                .filter_map(|highlight| lsp_range_to_range(text, highlight.range, offset_encoding))
                .enumerate()
                .map(|(i, range)| {
                    if range.contains(pos) {
                        primary_index = i;
                    }
                    range
                })
                .collect();
            let selection = Selection::new(ranges, primary_index);
            doc.set_selection(view.id, selection);
        },
    );
}

pub fn compute_inlay_hints_for_all_views(editor: &mut Editor, jobs: &mut crate::job::Jobs) {
    if !editor.config().lsp.display_inlay_hints {
        return;
    }

    for (view, _) in editor.tree.views() {
        let doc = match editor.documents.get(&view.doc) {
            Some(doc) => doc,
            None => continue,
        };
        if let Some(callback) = compute_inlay_hints_for_view(view, doc) {
            jobs.callback(callback);
        }
    }
}

fn compute_inlay_hints_for_view(
    view: &View,
    doc: &Document,
) -> Option<std::pin::Pin<Box<impl Future<Output = Result<crate::job::Callback, anyhow::Error>>>>> {
    let view_id = view.id;
    let doc_id = view.doc;

    let language_server = doc
        .language_servers_with_feature(LanguageServerFeature::InlayHints)
        .next()?;

    let doc_text = doc.text();
    let len_lines = doc_text.len_lines();

    // Compute ~3 times the current view height of inlay hints, that way some scrolling
    // will not show half the view with hints and half without while still being faster
    // than computing all the hints for the full file (which could be dozens of time
    // longer than the view is).
    let view_height = view.inner_height();
    let first_visible_line =
        doc_text.char_to_line(doc.view_offset(view_id).anchor.min(doc_text.len_chars()));
    let first_line = first_visible_line.saturating_sub(view_height);
    let last_line = first_visible_line
        .saturating_add(view_height.saturating_mul(2))
        .min(len_lines);

    let new_doc_inlay_hints_id = DocumentInlayHintsId {
        first_line,
        last_line,
    };
    // Don't recompute the annotations in case nothing has changed about the view
    if !doc.inlay_hints_oudated
        && doc
            .inlay_hints(view_id)
            .is_some_and(|dih| dih.id == new_doc_inlay_hints_id)
    {
        return None;
    }

    let doc_slice = doc_text.slice(..);
    let first_char_in_range = doc_slice.line_to_char(first_line);
    let last_char_in_range = doc_slice.line_to_char(last_line);

    let range = helix_lsp::util::range_to_lsp_range(
        doc_text,
        helix_core::Range::new(first_char_in_range, last_char_in_range),
        language_server.offset_encoding(),
    );

    let offset_encoding = language_server.offset_encoding();

    let callback = super::make_job_callback(
        language_server.text_document_range_inlay_hints(doc.identifier(), range, None)?,
        move |editor, _compositor, response: Option<Vec<lsp::InlayHint>>| {
            // The config was modified or the window was closed while the request was in flight
            if !editor.config().lsp.display_inlay_hints || editor.tree.try_get(view_id).is_none() {
                return;
            }

            // Add annotations to relevant document, not the current one (it may have changed in between)
            let doc = match editor.documents.get_mut(&doc_id) {
                Some(doc) => doc,
                None => return,
            };

            // If we have neither hints nor an LSP, empty the inlay hints since they're now oudated
            let mut hints = match response {
                Some(hints) if !hints.is_empty() => hints,
                _ => {
                    doc.set_inlay_hints(
                        view_id,
                        DocumentInlayHints::empty_with_id(new_doc_inlay_hints_id),
                    );
                    doc.inlay_hints_oudated = false;
                    return;
                }
            };

            // Most language servers will already send them sorted but ensure this is the case to
            // avoid errors on our end.
            hints.sort_by_key(|inlay_hint| inlay_hint.position);

            let mut padding_before_inlay_hints = Vec::new();
            let mut type_inlay_hints = Vec::new();
            let mut parameter_inlay_hints = Vec::new();
            let mut other_inlay_hints = Vec::new();
            let mut padding_after_inlay_hints = Vec::new();

            let doc_text = doc.text();
            let inlay_hints_length_limit = doc.config.load().lsp.inlay_hints_length_limit;

            for hint in hints {
                let char_idx =
                    match helix_lsp::util::lsp_pos_to_pos(doc_text, hint.position, offset_encoding)
                    {
                        Some(pos) => pos,
                        // Skip inlay hints that have no "real" position
                        None => continue,
                    };

                let mut label = match hint.label {
                    lsp::InlayHintLabel::String(s) => s,
                    lsp::InlayHintLabel::LabelParts(parts) => parts
                        .into_iter()
                        .map(|p| p.value)
                        .collect::<Vec<_>>()
                        .join(""),
                };
                // Truncate the hint if too long
                if let Some(limit) = inlay_hints_length_limit {
                    // Limit on displayed width
                    use helix_core::unicode::{
                        segmentation::UnicodeSegmentation, width::UnicodeWidthStr,
                    };

                    let width = label.width();
                    let limit = limit.get().into();
                    if width > limit {
                        let mut floor_boundary = 0;
                        let mut acc = 0;
                        for (i, grapheme_cluster) in label.grapheme_indices(true) {
                            acc += grapheme_cluster.width();

                            if acc > limit {
                                floor_boundary = i;
                                break;
                            }
                        }

                        label.truncate(floor_boundary);
                        label.push('…');
                    }
                }

                let inlay_hints_vec = match hint.kind {
                    Some(lsp::InlayHintKind::TYPE) => &mut type_inlay_hints,
                    Some(lsp::InlayHintKind::PARAMETER) => &mut parameter_inlay_hints,
                    // We can't warn on unknown kind here since LSPs are free to set it or not, for
                    // example Rust Analyzer does not: every kind will be `None`.
                    _ => &mut other_inlay_hints,
                };

                if let Some(true) = hint.padding_left {
                    padding_before_inlay_hints.push(InlineAnnotation::new(char_idx, " "));
                }

                inlay_hints_vec.push(InlineAnnotation::new(char_idx, label));

                if let Some(true) = hint.padding_right {
                    padding_after_inlay_hints.push(InlineAnnotation::new(char_idx, " "));
                }
            }

            doc.set_inlay_hints(
                view_id,
                DocumentInlayHints {
                    id: new_doc_inlay_hints_id,
                    type_inlay_hints,
                    parameter_inlay_hints,
                    other_inlay_hints,
                    padding_before_inlay_hints,
                    padding_after_inlay_hints,
                },
            );
            doc.inlay_hints_oudated = false;
        },
    );

    Some(callback)
}

/// The symbols of the document as a tree, from the first language server that has them (what the symbol
/// explorer shows). `None` when no server can.
/// The symbol kinds that look different, from the language server's.
fn symbol_kind(k: lsp::SymbolKind) -> symbols_panel::Kind {
    match k {
        lsp::SymbolKind::MODULE | lsp::SymbolKind::NAMESPACE | lsp::SymbolKind::PACKAGE | lsp::SymbolKind::FILE => symbols_panel::Kind::Module,
        lsp::SymbolKind::CLASS => symbols_panel::Kind::Class,
        lsp::SymbolKind::STRUCT => symbols_panel::Kind::Struct,
        lsp::SymbolKind::INTERFACE => symbols_panel::Kind::Interface,
        lsp::SymbolKind::ENUM | lsp::SymbolKind::ENUM_MEMBER => symbols_panel::Kind::Enum,
        lsp::SymbolKind::FUNCTION => symbols_panel::Kind::Function,
        lsp::SymbolKind::METHOD => symbols_panel::Kind::Method,
        lsp::SymbolKind::CONSTRUCTOR => symbols_panel::Kind::Constructor,
        lsp::SymbolKind::FIELD | lsp::SymbolKind::PROPERTY => symbols_panel::Kind::Field,
        lsp::SymbolKind::VARIABLE => symbols_panel::Kind::Variable,
        lsp::SymbolKind::CONSTANT => symbols_panel::Kind::Constant,
        lsp::SymbolKind::TYPE_PARAMETER => symbols_panel::Kind::TypeParameter,
        _ => symbols_panel::Kind::Other,
    }
}

pub fn document_symbol_tree(doc: &Document) -> Option<impl Future<Output = anyhow::Result<Vec<symbols_panel::Symbol>>>> {
    use symbols_panel::Symbol;

    fn nested(s: lsp::DocumentSymbol) -> Symbol {
        Symbol {
            name: s.name,
            detail: s.detail.unwrap_or_default(),
            kind: symbol_kind(s.kind),
            line: s.selection_range.start.line,
            col: s.selection_range.start.character,
            end_line: s.range.end.line,
            children: s.children.unwrap_or_default().into_iter().map(nested).collect(),
        }
    }

    /// Symbols with the name of their container, as a tree: a symbol goes under the nearest earlier one with that name.
    fn nest(flat: Vec<(Option<String>, Symbol)>) -> Vec<Symbol> {
        let n = flat.len();
        let mut parent: Vec<Option<usize>> = vec![None; n];
        for i in 0..n {
            if let Some(c) = &flat[i].0 {
                parent[i] = (0..i).rev().find(|&j| flat[j].1.name == *c);
            }
        }
        let mut nodes: Vec<Option<Symbol>> = flat.into_iter().map(|(_, s)| Some(s)).collect();
        let mut roots = Vec::new();
        for i in (0..n).rev() {
            let s = nodes[i].take().expect("each node once");
            match parent[i] {
                Some(p) => nodes[p].as_mut().expect("the parent comes first").children.insert(0, s),
                None => roots.insert(0, s),
            }
        }
        roots
    }

    let language_server = doc.language_servers_with_feature(LanguageServerFeature::DocumentSymbols).next()?;
    let request = language_server.document_symbols(doc.identifier())?;
    Some(async move {
        Ok(match request.await? {
            None => Vec::new(),
            Some(lsp::DocumentSymbolResponse::Nested(list)) => list.into_iter().map(nested).collect(),
            Some(lsp::DocumentSymbolResponse::Flat(list)) => {
                // A flat list names the container of each symbol: put the symbols inside the one it names.
                let flat: Vec<(Option<String>, Symbol)> = list
                    .into_iter()
                    .map(|s| {
                        let sym = Symbol { name: s.name, detail: String::new(), kind: symbol_kind(s.kind), line: s.location.range.start.line, col: s.location.range.start.character, end_line: s.location.range.end.line, children: Vec::new() };
                        (s.container_name.filter(|c| !c.is_empty()), sym)
                    })
                    .collect();
                nest(flat)
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location(start: (u32, u32), end: (u32, u32)) -> Location {
        Location {
            uri: Uri::from(std::path::PathBuf::from("/tmp/a.rs")),
            range: lsp::Range::new(
                lsp::Position::new(start.0, start.1),
                lsp::Position::new(end.0, end.1),
            ),
            offset_encoding: OffsetEncoding::Utf8,
        }
    }

    #[test]
    fn a_location_shows_its_trimmed_line_with_the_place_highlighted() {
        let text = Rope::from_str("fn main() {\n    let total = sum(1, 2);\n}\n");
        let (shown, hit, col) = line_and_hit(&text, &location((1, 8), (1, 13))).unwrap();
        assert_eq!(shown, "let total = sum(1, 2);");
        assert_eq!(&shown[hit], "total");
        assert_eq!(col, 9);
    }

    #[test]
    fn a_multiline_location_highlights_up_to_the_end_of_its_first_line() {
        let text = Rope::from_str("one\ntwo\n");
        let (shown, hit, _) = line_and_hit(&text, &location((0, 1), (1, 2))).unwrap();
        assert_eq!(shown, "one");
        assert_eq!(hit, 1..1);
    }

    #[test]
    fn a_location_past_the_end_of_the_text_has_no_line() {
        let text = Rope::from_str("one\n");
        assert_eq!(line_and_hit(&text, &location((9, 0), (9, 1))), None);
    }
}
