use anyhow::{Context as _, Result, anyhow};
use client::ProjectId;
use collections::HashMap;
use collections::HashSet;
use gpui::TasksIncluded;
use language::File;
use lsp::LanguageServerId;

use extension::ExtensionHostProxy;
use extension_host::headless_host::HeadlessExtensionStore;
use fs::Fs;
use futures::{FutureExt as _, channel::oneshot, future::Shared, stream::StreamExt as _};
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, PromptLevel, Task, TaskExt};
use http_client::HttpClient;
use language::{Buffer, BufferEvent, LanguageRegistry, proto::serialize_operation};
use node_runtime::NodeRuntime;
use project::{
    LspStore, LspStoreEvent, ManifestTree, PathMatchCandidateSet, PrettierStore,
    ProjectEnvironment, ProjectPath, ToolchainStore, WorktreeId,
    buffer_store::{BufferStore, BufferStoreEvent},
    debugger::{breakpoint_store::BreakpointStore, dap_store::DapStore},
    git_store::{GitStore, GitStoreEvent, RepositoryEvent},
    image_store::ImageId,
    lsp_store::log_store::{
        self, GlobalLogStore, LanguageServerKind, LanguageServerLogKey, LogKind,
    },
    project_settings::SettingsObserver,
    search::SearchQuery,
    task_store::TaskStore,
    trusted_worktrees::{PathTrust, RemoteHostLocation, TrustedWorktrees},
    worktree_store::{WorktreeIdCounter, WorktreeStore, WorktreeStoreEvent},
};
use rpc::{
    AnyProtoClient, TypedEnvelope,
    proto::{self, Message as _, REMOTE_SERVER_PEER_ID, REMOTE_SERVER_PROJECT_ID},
};
use sha2::{Digest as _, Sha256};
use smol::process::Child;

use settings::{Settings as _, SettingsLocation, initial_server_settings_content};
use std::{
    mem,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use sysinfo::{ProcessRefreshKind, RefreshKind, System, UpdateKind};
use terminal::terminal_settings::TerminalSettings;
use util::{
    ResultExt,
    paths::{PathStyle, SortMode, SortOrder, compare_rel_paths_by},
    rel_path::RelPath,
};
use worktree::Worktree;

pub struct HeadlessProject {
    pub fs: Arc<dyn Fs>,
    pub session: AnyProtoClient,
    pub worktree_store: Entity<WorktreeStore>,
    pub buffer_store: Entity<BufferStore>,
    pub lsp_store: Entity<LspStore>,
    pub task_store: Entity<TaskStore>,
    pub dap_store: Entity<DapStore>,
    pub breakpoint_store: Entity<BreakpointStore>,
    pub settings_observer: Entity<SettingsObserver>,
    pub next_entry_id: Arc<AtomicUsize>,
    pub languages: Arc<LanguageRegistry>,
    pub extensions: Entity<HeadlessExtensionStore>,
    pub git_store: Entity<GitStore>,
    pub environment: Entity<ProjectEnvironment>,
    pub profiling_collector: gpui::ProfilingCollector,
    // Used mostly to keep alive the toolchain store for RPC handlers.
    // Local variant is used within LSP store, but that's a separate entity.
    pub _toolchain_store: Entity<ToolchainStore>,
    pub kernels: HashMap<String, Child>,
    search_buffer_batches: async_channel::Sender<SearchBufferBatch>,
    _search_buffer_sender: Task<()>,
    active_file_search: Option<(u64, Arc<AtomicBool>)>,
    observed_directories: HashMap<WorktreeId, HashSet<Arc<RelPath>>>,
    directory_epoch: u128,
    initial_extensions_ready: Shared<Task<()>>,
    desktop_extensions_dir: Option<PathBuf>,
}

pub(crate) struct BrowserWorkspaceConfig {
    pub host_fs: Arc<dyn Fs>,
    pub desktop_extensions_dir: PathBuf,
}

pub struct HeadlessAppState {
    pub session: AnyProtoClient,
    pub fs: Arc<dyn Fs>,
    pub http_client: Arc<dyn HttpClient>,
    pub node_runtime: NodeRuntime,
    pub languages: Arc<LanguageRegistry>,
    pub extension_host_proxy: Arc<ExtensionHostProxy>,
    pub startup_time: Instant,
}

const MAX_SEARCH_CANDIDATES_PER_BATCH: usize = 64;
const MAX_UNACKNOWLEDGED_SEARCH_BYTES: usize = 1024 * 1024;

struct SearchBufferBatch {
    buffers: Vec<Entity<Buffer>>,
    handle: u64,
    peer_id: proto::PeerId,
    project_id: u64,
    completion: oneshot::Sender<Result<()>>,
}

impl HeadlessProject {
    pub fn init(cx: &mut App) {
        settings::init(cx);
        log_store::init(true, cx);
    }

    pub fn new(state: HeadlessAppState, init_worktree_trust: bool, cx: &mut Context<Self>) -> Self {
        Self::new_with_scope(state, init_worktree_trust, None, cx)
    }

    pub(crate) fn new_with_scope(
        HeadlessAppState {
            session,
            fs,
            http_client,
            node_runtime,
            languages,
            extension_host_proxy: proxy,
            startup_time,
        }: HeadlessAppState,
        init_worktree_trust: bool,
        browser_workspace: Option<BrowserWorkspaceConfig>,
        cx: &mut Context<Self>,
    ) -> Self {
        let is_browser_workspace = browser_workspace.is_some();
        let host_fs = browser_workspace
            .as_ref()
            .map(|config| config.host_fs.clone())
            .unwrap_or_else(|| fs.clone());
        debug_adapter_extension::init(proxy.clone(), cx);
        languages::init(languages.clone(), fs.clone(), node_runtime.clone(), cx);

        let worktree_store = cx.new(|cx| {
            let mut store = WorktreeStore::local(true, fs.clone(), WorktreeIdCounter::get(cx));
            store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            store
        });

        if init_worktree_trust {
            project::trusted_worktrees::track_worktree_trust(
                worktree_store.clone(),
                None::<RemoteHostLocation>,
                Some((session.clone(), ProjectId(REMOTE_SERVER_PROJECT_ID))),
                None,
                cx,
            );
        }

        let environment = cx.new(|cx| {
            let inherited = is_browser_workspace.then(|| {
                std::env::vars()
                    .map(|(key, value)| {
                        let key = if cfg!(windows) && key.eq_ignore_ascii_case("PATH") {
                            "PATH".to_owned()
                        } else {
                            key
                        };
                        (key, value)
                    })
                    .collect()
            });
            ProjectEnvironment::new(inherited, worktree_store.downgrade(), None, true, cx)
        });
        let manifest_tree = ManifestTree::new(worktree_store.clone(), cx);
        let toolchain_store = cx.new(|cx| {
            ToolchainStore::local(
                languages.clone(),
                worktree_store.clone(),
                environment.clone(),
                manifest_tree.clone(),
                cx,
            )
        });

        let buffer_store = cx.new(|cx| {
            let mut buffer_store = BufferStore::local(worktree_store.clone(), cx);
            buffer_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            buffer_store
        });

        let breakpoint_store = cx.new(|_| {
            let mut breakpoint_store =
                BreakpointStore::local(worktree_store.clone(), buffer_store.clone());
            breakpoint_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone());

            breakpoint_store
        });

        let dap_store = cx.new(|cx| {
            let mut dap_store = DapStore::new_local(
                http_client.clone(),
                node_runtime.clone(),
                fs.clone(),
                environment.clone(),
                toolchain_store.read(cx).as_language_toolchain_store(),
                worktree_store.clone(),
                breakpoint_store.clone(),
                true,
                cx,
            );
            dap_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            dap_store
        });

        let git_store = cx.new(|cx| {
            let mut store = GitStore::local(
                &worktree_store,
                buffer_store.clone(),
                environment.clone(),
                fs.clone(),
                cx,
            );
            store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            store
        });

        let prettier_store = cx.new(|cx| {
            PrettierStore::new(
                node_runtime.clone(),
                fs.clone(),
                languages.clone(),
                worktree_store.clone(),
                cx,
            )
        });

        let task_store = cx.new(|cx| {
            let mut task_store = TaskStore::local(
                buffer_store.downgrade(),
                worktree_store.clone(),
                toolchain_store.read(cx).as_language_toolchain_store(),
                environment.clone(),
                git_store.clone(),
                cx,
            );
            task_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            task_store
        });
        let settings_observer = cx.new(|cx| {
            let mut observer = SettingsObserver::new_local_with_global_fs(
                fs.clone(),
                host_fs.clone(),
                worktree_store.clone(),
                task_store.clone(),
                true,
                cx,
            );
            observer.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            observer
        });

        let lsp_store = cx.new(|cx| {
            let mut lsp_store = LspStore::new_local(
                buffer_store.clone(),
                worktree_store.clone(),
                prettier_store.clone(),
                toolchain_store
                    .read(cx)
                    .as_local_store()
                    .expect("Toolchain store to be local")
                    .clone(),
                environment.clone(),
                manifest_tree,
                languages.clone(),
                http_client.clone(),
                fs.clone(),
                cx,
            );
            lsp_store.shared(REMOTE_SERVER_PROJECT_ID, session.clone(), cx);
            lsp_store
        });

        cx.subscribe(&lsp_store, Self::on_lsp_store_event).detach();
        language_extension::init(
            language_extension::LspAccess::ViaLspStore(lsp_store.downgrade()),
            proxy.clone(),
            languages.clone(),
        );

        cx.subscribe(&buffer_store, |_this, _buffer_store, event, cx| {
            if let BufferStoreEvent::BufferAdded(buffer) = event {
                cx.subscribe(buffer, Self::on_buffer_event).detach();
            }
        })
        .detach();

        let extensions = HeadlessExtensionStore::new(
            host_fs,
            http_client.clone(),
            paths::remote_extensions_dir().to_path_buf(),
            proxy,
            node_runtime,
            cx,
        );
        let desktop_extensions_dir = browser_workspace
            .as_ref()
            .map(|config| config.desktop_extensions_dir.clone());
        let initial_extensions_ready = if let Some(config) = browser_workspace {
            extensions
                .update(cx, |store, cx| {
                    store.load_local_extensions(config.desktop_extensions_dir, cx)
                })
                .shared()
        } else {
            Task::ready(()).shared()
        };

        // local_machine -> ssh handlers
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &worktree_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &buffer_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &cx.entity());
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &lsp_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &task_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &toolchain_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &dap_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &breakpoint_store);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &settings_observer);
        session.subscribe_to_entity(REMOTE_SERVER_PROJECT_ID, &git_store);

        session.add_request_handler(cx.weak_entity(), Self::handle_list_remote_directory);
        session.add_request_handler(cx.weak_entity(), Self::handle_get_path_metadata);
        session.add_request_handler(cx.weak_entity(), Self::handle_shutdown_remote_server);
        session.add_request_handler(cx.weak_entity(), Self::handle_ping);
        session.add_request_handler(cx.weak_entity(), Self::handle_get_processes);
        session.add_request_handler(cx.weak_entity(), Self::handle_get_remote_profiling_data);
        session.add_request_handler(cx.weak_entity(), Self::handle_get_extension_grammar);
        session.add_request_handler(cx.weak_entity(), Self::handle_find_project_files);
        session.add_request_handler(cx.weak_entity(), Self::handle_read_project_directory);
        session.add_request_handler(cx.weak_entity(), Self::handle_read_project_path_entries);
        session.add_entity_message_handler(Self::handle_pause_project_directory);
        session.add_entity_message_handler(Self::handle_set_browser_project_view);
        session.add_request_handler(cx.weak_entity(), Self::handle_find_buffer_matches);
        session.add_request_handler(
            cx.weak_entity(),
            Self::handle_get_extension_language_queries,
        );

        session.add_entity_request_handler(Self::handle_add_worktree);
        session.add_request_handler(cx.weak_entity(), Self::handle_remove_worktree);

        session.add_entity_request_handler(Self::handle_open_buffer_by_path);
        session.add_entity_request_handler(Self::handle_open_new_buffer);
        session.add_entity_request_handler(Self::handle_find_search_candidates);
        session.add_entity_stream_request_handler(Self::handle_search_project_previews);
        session.add_request_handler(cx.weak_entity(), Self::handle_read_project_search_context);
        session.add_request_handler(
            cx.weak_entity(),
            Self::handle_replace_project_search_matches,
        );
        session.add_entity_request_handler(Self::handle_open_server_settings);
        session.add_entity_request_handler(Self::handle_get_directory_environment);
        session.add_entity_request_handler(Self::handle_get_terminal_shell);
        session.add_entity_message_handler(Self::handle_toggle_lsp_logs);
        session.add_entity_request_handler(Self::handle_open_image_by_path);
        session.add_entity_request_handler(Self::handle_trust_worktrees);
        session.add_entity_request_handler(Self::handle_restrict_worktrees);
        session.add_entity_request_handler(Self::handle_download_file_by_path);

        session.add_entity_message_handler(Self::handle_find_search_candidates_cancel);
        session.add_entity_message_handler(Self::handle_cancel_project_file_search);
        session.add_entity_request_handler(BufferStore::handle_update_buffer);
        session.add_entity_message_handler(BufferStore::handle_close_buffer);
        cx.subscribe(&worktree_store, Self::on_directory_change)
            .detach();
        cx.subscribe(&git_store, |project, _, event, _| {
            if matches!(
                event,
                GitStoreEvent::RepositoryAdded
                    | GitStoreEvent::RepositoryRemoved(_)
                    | GitStoreEvent::RepositoryUpdated(_, RepositoryEvent::StatusesChanged, _)
                    | GitStoreEvent::DiffBaseChanged(_)
            ) {
                for (&id, paths) in &project.observed_directories {
                    project.invalidate_visible_directories(id, paths.iter().map(AsRef::as_ref));
                }
            }
        })
        .detach();

        session.add_request_handler(
            extensions.downgrade(),
            HeadlessExtensionStore::handle_sync_extensions,
        );
        session.add_request_handler(
            extensions.downgrade(),
            HeadlessExtensionStore::handle_install_extension,
        );

        session.add_request_handler(cx.weak_entity(), Self::handle_spawn_kernel);
        session.add_request_handler(cx.weak_entity(), Self::handle_kill_kernel);

        BufferStore::init(&session);
        WorktreeStore::init(&session);
        SettingsObserver::init(&session);
        LspStore::init(&session);
        TaskStore::init(Some(&session));
        ToolchainStore::init(&session);
        DapStore::init(&session, cx);
        // todo(debugger): Re init breakpoint store when we set it up for collab
        BreakpointStore::init(&session);
        GitStore::init(&session);

        let (search_buffer_batches, batches) = async_channel::bounded::<SearchBufferBatch>(1);
        let search_buffer_sender = cx.spawn({
            let buffer_store = buffer_store.clone();
            let client = session.clone();
            async move |_, cx| {
                while let Ok(batch) = batches.recv().await {
                    let result = async {
                        let mut buffer_ids = Vec::new();
                        let mut unacknowledged_bytes = 0;
                        for buffer in &batch.buffers {
                            if batch.completion.is_canceled() {
                                break;
                            }
                            let (buffer_id, transferred_bytes, transfer) =
                                buffer_store.update(cx, |store, cx| {
                                    let buffer_id = buffer.read(cx).remote_id();
                                    let transferred_bytes = if store.is_shared(buffer_id, cx) {
                                        0
                                    } else {
                                        buffer.read(cx).len()
                                    };
                                    let transfer = store.create_buffer_for_peer(
                                        buffer,
                                        REMOTE_SERVER_PEER_ID,
                                        cx,
                                    );
                                    (buffer_id, transferred_bytes, transfer)
                                });
                            transfer.await?;
                            buffer_ids.push(buffer_id.to_proto());
                            unacknowledged_bytes += transferred_bytes;
                            if unacknowledged_bytes >= MAX_UNACKNOWLEDGED_SEARCH_BYTES {
                                Self::send_search_candidates(
                                    &client,
                                    &batch,
                                    mem::take(&mut buffer_ids),
                                )
                                .await?;
                                unacknowledged_bytes = 0;
                            }
                        }
                        if !buffer_ids.is_empty() {
                            Self::send_search_candidates(&client, &batch, buffer_ids).await?;
                        }
                        anyhow::Ok(())
                    }
                    .await;

                    batch.completion.send(result).ok();
                }
            }
        });

        HeadlessProject {
            next_entry_id: Default::default(),
            session,
            settings_observer,
            fs,
            worktree_store,
            buffer_store,
            lsp_store,
            task_store,
            dap_store,
            breakpoint_store,
            languages,
            extensions,
            git_store,
            environment,
            profiling_collector: gpui::ProfilingCollector::new(startup_time),
            _toolchain_store: toolchain_store,
            kernels: Default::default(),
            search_buffer_batches,
            _search_buffer_sender: search_buffer_sender,
            active_file_search: None,
            observed_directories: HashMap::default(),
            directory_epoch: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            initial_extensions_ready,
            desktop_extensions_dir,
        }
    }

    fn on_buffer_event(
        &mut self,
        buffer: Entity<Buffer>,
        event: &BufferEvent,
        cx: &mut Context<Self>,
    ) {
        if let BufferEvent::Operation {
            operation,
            is_local: true,
        } = event
        {
            cx.background_spawn(self.session.request(proto::UpdateBuffer {
                project_id: REMOTE_SERVER_PROJECT_ID,
                buffer_id: buffer.read(cx).remote_id().to_proto(),
                operations: vec![serialize_operation(operation)],
            }))
            .detach()
        }
    }

    fn on_lsp_store_event(
        &mut self,
        lsp_store: Entity<LspStore>,
        event: &LspStoreEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            LspStoreEvent::LanguageServerAdded(id, name, worktree_id) => {
                let log_store = cx
                    .try_global::<GlobalLogStore>()
                    .map(|lsp_logs| lsp_logs.0.clone());
                if let Some(log_store) = log_store {
                    log_store.update(cx, |log_store, cx| {
                        log_store.add_language_server(
                            LanguageServerKind::LocalSsh {
                                lsp_store: self.lsp_store.downgrade(),
                            },
                            *id,
                            Some(name.clone()),
                            *worktree_id,
                            lsp_store.read(cx).language_server_for_id(*id),
                            cx,
                        );
                    });
                }
            }
            LspStoreEvent::DiagnosticsUpdated { paths, .. } => {
                let mut affected = HashMap::<WorktreeId, HashSet<&RelPath>>::default();
                for path in paths {
                    if let Some(observed) = self.observed_directories.get(&path.worktree_id) {
                        affected.entry(path.worktree_id).or_default().extend(
                            path.path
                                .ancestors()
                                .filter(|ancestor| observed.contains(*ancestor)),
                        );
                    }
                }
                for (id, directories) in affected {
                    self.invalidate_visible_directories(id, directories.into_iter());
                }
            }
            LspStoreEvent::SupplementaryLanguageServerAdded(id, name) => {
                let log_store = cx
                    .try_global::<GlobalLogStore>()
                    .map(|lsp_logs| lsp_logs.0.clone());
                if let Some(log_store) = log_store {
                    log_store.update(cx, |log_store, cx| {
                        log_store.add_language_server(
                            LanguageServerKind::LocalSsh {
                                lsp_store: self.lsp_store.downgrade(),
                            },
                            *id,
                            Some(name.clone()),
                            None,
                            lsp_store.read(cx).language_server_for_id(*id),
                            cx,
                        );
                    });
                }
            }
            LspStoreEvent::LanguageServerRemoved(id)
            | LspStoreEvent::SupplementaryLanguageServerRemoved(id) => {
                let log_store = cx
                    .try_global::<GlobalLogStore>()
                    .map(|lsp_logs| lsp_logs.0.clone());
                if let Some(log_store) = log_store {
                    let server_key = LanguageServerLogKey::new(
                        LanguageServerKind::LocalSsh {
                            lsp_store: self.lsp_store.downgrade(),
                        },
                        *id,
                    );
                    log_store.update(cx, |log_store, cx| {
                        log_store.remove_language_server(&server_key, cx);
                    });
                }
                self.session
                    .send(proto::UpdateLanguageServer {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        server_name: None,
                        language_server_id: id.to_proto(),
                        variant: Some(proto::update_language_server::Variant::Removed(
                            proto::ServerRemoved {},
                        )),
                    })
                    .log_err();
            }
            LspStoreEvent::LanguageServerUpdate {
                message: proto::update_language_server::Variant::MetadataUpdated(_),
                ..
            } => {}
            LspStoreEvent::LanguageServerUpdate {
                language_server_id,
                name,
                message,
            } => {
                self.session
                    .send(proto::UpdateLanguageServer {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        server_name: name.as_ref().map(|name| name.to_string()),
                        language_server_id: language_server_id.to_proto(),
                        variant: Some(message.clone()),
                    })
                    .log_err();
            }
            LspStoreEvent::Notification(message) => {
                self.session
                    .send(proto::Toast {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        notification_id: "lsp".to_string(),
                        message: message.clone(),
                    })
                    .log_err();
            }
            LspStoreEvent::LanguageServerShowDocument(show_document_request) => {
                let request = self
                    .session
                    .request(proto::LanguageServerShowDocumentRequest {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        uri: show_document_request.uri.as_str().to_owned(),
                        external: show_document_request.external,
                        take_focus: show_document_request.take_focus,
                        selection_start: show_document_request.selection.map(|selection| {
                            proto::PointUtf16 {
                                row: selection.start.line,
                                column: selection.start.character,
                            }
                        }),
                        selection_end: show_document_request.selection.map(|selection| {
                            proto::PointUtf16 {
                                row: selection.end.line,
                                column: selection.end.character,
                            }
                        }),
                    });
                let show_document_request = show_document_request.clone();
                cx.background_spawn(async move {
                    show_document_request.respond(request.await.is_ok());
                })
                .detach();
            }
            LspStoreEvent::LanguageServerPrompt(prompt) => {
                let request = self.session.request(proto::LanguageServerPromptRequest {
                    project_id: REMOTE_SERVER_PROJECT_ID,
                    actions: prompt
                        .actions
                        .iter()
                        .map(|action| action.title.to_string())
                        .collect(),
                    level: Some(prompt_to_proto(prompt)),
                    lsp_name: prompt.lsp_name.clone(),
                    message: prompt.message.clone(),
                });
                let prompt = prompt.clone();
                cx.background_spawn(async move {
                    let response = request.await?;
                    if let Some(action_response) = response.action_response {
                        prompt.respond(action_response as usize).await;
                    }
                    anyhow::Ok(())
                })
                .detach();
            }
            _ => {}
        }
    }

    pub async fn handle_add_worktree(
        this: Entity<Self>,
        message: TypedEnvelope<proto::AddWorktree>,
        mut cx: AsyncApp,
    ) -> Result<proto::AddWorktreeResponse> {
        use client::ErrorCodeExt;
        let initial_extensions_ready =
            this.read_with(&cx, |this, _| this.initial_extensions_ready.clone());
        initial_extensions_ready.await;
        let fs = this.read_with(&cx, |this, _| this.fs.clone());
        let path = PathBuf::from(shellexpand::tilde(&message.payload.path).to_string());

        let canonicalized = match fs.canonicalize(&path).await {
            Ok(path) => path,
            Err(e) => {
                let mut parent = path
                    .parent()
                    .ok_or(e)
                    .with_context(|| format!("{path:?} does not exist"))?;
                if parent == Path::new("") {
                    parent = util::paths::home_dir();
                }
                let parent = fs.canonicalize(parent).await.map_err(|_| {
                    anyhow!(
                        proto::ErrorCode::DevServerProjectPathDoesNotExist
                            .with_tag("path", path.to_string_lossy().as_ref())
                    )
                })?;
                if let Some(file_name) = path.file_name() {
                    parent.join(file_name)
                } else {
                    parent
                }
            }
        };
        if message.payload.directory_pages
            && let Some(existing) = this.read_with(&cx, |project, cx| {
                let store = project.worktree_store.read(cx);
                let (worktree, relative) = store.find_worktree(&canonicalized, cx)?;
                relative.is_empty().then_some(worktree)
            })
        {
            let response = existing.read_with(&cx, |worktree, _| proto::AddWorktreeResponse {
                worktree_id: worktree.id().to_proto(),
                canonicalized_path: canonicalized.to_string_lossy().into_owned(),
                root_repo_common_dir: worktree
                    .root_repo_common_dir()
                    .map(|path| path.to_string_lossy().into_owned()),
                root_repo_is_linked_worktree: worktree.root_repo_is_linked_worktree(),
                directory_pages: true,
            });
            let worktree_id = WorktreeId::from_proto(response.worktree_id);
            let peer = message.original_sender_id.unwrap_or(message.sender_id);
            cx.spawn(async move |cx| {
                this.update(cx, |project, cx| {
                    project.observed_directories.remove(&worktree_id);
                    project.git_store.update(cx, |store, cx| {
                        store.set_browser_status_view(false, cx);
                        store.shared(REMOTE_SERVER_PROJECT_ID, project.session.clone(), cx);
                    });
                    project.lsp_store.update(cx, |store, cx| {
                        store.set_browser_diagnostics_view(false, cx)
                    });
                    project.buffer_store.update(cx, |store, _| {
                        store.forget_shared_buffers_for(&peer);
                        store.clear_peer_project_searches(peer);
                    });
                    if let Some((_, search)) = project.active_file_search.take() {
                        search.store(true, Ordering::Release);
                    }
                    existing.update(cx, |worktree, _| worktree.stop_observing_updates());
                    project.worktree_store.update(cx, |store, cx| {
                        store.enable_directory_pages(worktree_id);
                        store.send_project_updates(cx);
                    });
                    project.settings_observer.update(cx, |observer, cx| {
                        observer.scope_browser_settings();
                        observer.reset_browser_settings_paths(worktree_id);
                        observer.shared(REMOTE_SERVER_PROJECT_ID, project.session.clone(), cx);
                    });
                });
            })
            .detach();
            return Ok(response);
        }
        let next_worktree_id = this
            .update(&mut cx, |this, cx| {
                this.worktree_store
                    .update(cx, |worktree_store, _| worktree_store.next_worktree_id())
            })
            .await?;
        let worktree = this
            .read_with(&cx.clone(), |this, _| {
                Worktree::local(
                    Arc::from(canonicalized.as_path()),
                    message.payload.visible,
                    this.fs.clone(),
                    this.next_entry_id.clone(),
                    true,
                    next_worktree_id,
                    &mut cx,
                )
            })
            .await?;

        let response = this.read_with(&cx, |_, cx| {
            let worktree = worktree.read(cx);
            proto::AddWorktreeResponse {
                worktree_id: worktree.id().to_proto(),
                canonicalized_path: canonicalized.to_string_lossy().into_owned(),
                root_repo_common_dir: worktree
                    .root_repo_common_dir()
                    .map(|p| p.to_string_lossy().into_owned()),
                root_repo_is_linked_worktree: worktree.root_repo_is_linked_worktree(),
                directory_pages: message.payload.directory_pages,
            }
        });

        // We spawn this asynchronously, so that we can send the response back
        // *before* `worktree_store.add()` can send out UpdateProject requests
        // to the client about the new worktree.
        //
        // That lets the client manage the reference/handles of the newly-added
        // worktree, before getting interrupted by an UpdateProject request.
        //
        // This fixes the problem of the client sending the AddWorktree request,
        // headless project sending out a project update, client receiving it
        // and immediately dropping the reference of the new client, causing it
        // to be dropped on the headless project, and the client only then
        // receiving a response to AddWorktree.
        cx.spawn(async move |cx| {
            this.update(cx, |this, cx| {
                if response.directory_pages {
                    this.git_store
                        .update(cx, |store, cx| store.set_browser_status_view(false, cx));
                    this.lsp_store.update(cx, |store, cx| {
                        store.set_browser_diagnostics_view(false, cx)
                    });
                    this.settings_observer.update(cx, |observer, _| {
                        observer.scope_browser_settings();
                    });
                }
                this.worktree_store.update(cx, |worktree_store, cx| {
                    if response.directory_pages {
                        worktree_store.enable_directory_pages(next_worktree_id);
                    }
                    worktree_store.add(&worktree, cx);
                });
            });
        })
        .detach();

        Ok(response)
    }

    pub async fn handle_remove_worktree(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::RemoveWorktree>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let worktree_id = WorktreeId::from_proto(envelope.payload.worktree_id);
        this.update(&mut cx, |this, cx| {
            this.worktree_store.update(cx, |worktree_store, cx| {
                worktree_store.remove_worktree(worktree_id, cx);
            });
        });
        Ok(proto::Ack {})
    }

    pub async fn handle_open_buffer_by_path(
        this: Entity<Self>,
        message: TypedEnvelope<proto::OpenBufferByPath>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenBufferResponse> {
        let initial_extensions_ready =
            this.read_with(&cx, |this, _| this.initial_extensions_ready.clone());
        initial_extensions_ready.await;
        let worktree_id = WorktreeId::from_proto(message.payload.worktree_id);
        let path: Arc<RelPath> = RelPath::from_unix_str(&message.payload.path)?.into();
        let (buffer_store, buffer) = this.update(&mut cx, |this, cx| {
            if let Some(parent) = path.parent() {
                this.settings_observer.update(cx, |observer, cx| {
                    observer.observe_browser_settings_path(worktree_id, parent, cx);
                });
            }
            let buffer_store = this.buffer_store.clone();
            let buffer = this.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store.open_buffer(ProjectPath { worktree_id, path }, cx)
            });
            (buffer_store, buffer)
        });

        let buffer = buffer.await?;
        let buffer_id = buffer.read_with(&cx, |b, _| b.remote_id());
        buffer_store.update(&mut cx, |buffer_store, cx| {
            buffer_store
                .create_buffer_for_peer(&buffer, REMOTE_SERVER_PEER_ID, cx)
                .detach_and_log_err(cx);
        });

        Ok(proto::OpenBufferResponse {
            buffer_id: buffer_id.to_proto(),
        })
    }

    pub async fn handle_open_image_by_path(
        this: Entity<Self>,
        message: TypedEnvelope<proto::OpenImageByPath>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenImageResponse> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let worktree_id = WorktreeId::from_proto(message.payload.worktree_id);
        let path = RelPath::from_unix_str(&message.payload.path)?;
        let project_id = message.payload.project_id;
        use proto::create_image_for_peer::Variant;

        let (worktree_store, session) = this.read_with(&cx, |this, _| {
            (this.worktree_store.clone(), this.session.clone())
        });

        let worktree = worktree_store
            .read_with(&cx, |store, cx| store.worktree_for_id(worktree_id, cx))
            .context("worktree not found")?;

        let load_task = worktree.update(&mut cx, |worktree, cx| {
            worktree.load_binary_file(path.as_ref(), cx)
        });

        let loaded_file = load_task.await?;
        let content = loaded_file.content;
        let file = loaded_file.file;

        let proto_file = worktree.read_with(&cx, |_worktree, cx| file.to_proto(cx));
        let image_id =
            ImageId::from(NonZeroU64::new(NEXT_ID.fetch_add(1, Ordering::Relaxed)).unwrap());

        let format = image::guess_format(&content)
            .map(|f| format!("{:?}", f).to_lowercase())
            .unwrap_or_else(|_| "unknown".to_string());

        let state = proto::ImageState {
            id: image_id.to_proto(),
            file: Some(proto_file),
            content_size: content.len() as u64,
            format,
        };

        session.send(proto::CreateImageForPeer {
            project_id,
            peer_id: Some(REMOTE_SERVER_PEER_ID),
            variant: Some(Variant::State(state)),
        })?;

        const CHUNK_SIZE: usize = 1024 * 1024; // 1MB chunks
        for chunk in content.chunks(CHUNK_SIZE) {
            session.send(proto::CreateImageForPeer {
                project_id,
                peer_id: Some(REMOTE_SERVER_PEER_ID),
                variant: Some(Variant::Chunk(proto::ImageChunk {
                    image_id: image_id.to_proto(),
                    data: chunk.to_vec(),
                })),
            })?;
        }

        Ok(proto::OpenImageResponse {
            image_id: image_id.to_proto(),
        })
    }

    pub async fn handle_trust_worktrees(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::TrustWorktrees>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let trusted_worktrees = cx
            .update(|cx| TrustedWorktrees::try_get_global(cx))
            .context("missing trusted worktrees")?;
        let worktree_store = this.read_with(&cx, |project, _| project.worktree_store.clone());
        trusted_worktrees.update(&mut cx, |trusted_worktrees, cx| {
            trusted_worktrees.trust(
                &worktree_store,
                envelope
                    .payload
                    .trusted_paths
                    .into_iter()
                    .filter_map(PathTrust::from_proto)
                    .collect(),
                cx,
            );
        });
        Ok(proto::Ack {})
    }

    pub async fn handle_restrict_worktrees(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::RestrictWorktrees>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let trusted_worktrees = cx
            .update(|cx| TrustedWorktrees::try_get_global(cx))
            .context("missing trusted worktrees")?;
        let worktree_store = this.read_with(&cx, |project, _| project.worktree_store.downgrade());
        trusted_worktrees.update(&mut cx, |trusted_worktrees, cx| {
            let restricted_paths = envelope
                .payload
                .worktree_ids
                .into_iter()
                .map(WorktreeId::from_proto)
                .map(PathTrust::Worktree)
                .collect::<HashSet<_>>();
            trusted_worktrees.restrict(worktree_store, restricted_paths, cx);
        });
        Ok(proto::Ack {})
    }

    pub async fn handle_download_file_by_path(
        this: Entity<Self>,
        message: TypedEnvelope<proto::DownloadFileByPath>,
        mut cx: AsyncApp,
    ) -> Result<proto::DownloadFileResponse> {
        log::debug!(
            "handle_download_file_by_path: received request: {:?}",
            message.payload
        );

        let worktree_id = WorktreeId::from_proto(message.payload.worktree_id);
        let path = RelPath::from_unix_str(&message.payload.path)?;
        let project_id = message.payload.project_id;
        let file_id = message.payload.file_id;
        log::debug!(
            "handle_download_file_by_path: worktree_id={:?}, path={:?}, file_id={}",
            worktree_id,
            path,
            file_id
        );
        use proto::create_file_for_peer::Variant;

        let (worktree_store, session): (Entity<WorktreeStore>, AnyProtoClient) = this
            .read_with(&cx, |this, _| {
                (this.worktree_store.clone(), this.session.clone())
            });

        let worktree = worktree_store
            .read_with(&cx, |store, cx| store.worktree_for_id(worktree_id, cx))
            .context("worktree not found")?;

        let download_task = worktree.update(&mut cx, |worktree: &mut Worktree, cx| {
            worktree.load_binary_file(path.as_ref(), cx)
        });

        let downloaded_file = download_task.await?;
        let content = downloaded_file.content;
        let file = downloaded_file.file;
        log::debug!(
            "handle_download_file_by_path: file loaded, content_size={}",
            content.len()
        );

        let proto_file = worktree.read_with(&cx, |_worktree: &Worktree, cx| file.to_proto(cx));
        log::debug!(
            "handle_download_file_by_path: using client-provided file_id={}",
            file_id
        );

        let state = proto::FileState {
            id: file_id,
            file: Some(proto_file),
            content_size: content.len() as u64,
        };

        log::debug!("handle_download_file_by_path: sending State message");
        session.send(proto::CreateFileForPeer {
            project_id,
            peer_id: Some(REMOTE_SERVER_PEER_ID),
            variant: Some(Variant::State(state)),
        })?;

        const CHUNK_SIZE: usize = 1024 * 1024; // 1MB chunks
        let num_chunks = content.len().div_ceil(CHUNK_SIZE);
        log::debug!(
            "handle_download_file_by_path: sending {} chunks",
            num_chunks
        );
        for (i, chunk) in content.chunks(CHUNK_SIZE).enumerate() {
            log::trace!(
                "handle_download_file_by_path: sending chunk {}/{}, size={}",
                i + 1,
                num_chunks,
                chunk.len()
            );
            session.send(proto::CreateFileForPeer {
                project_id,
                peer_id: Some(REMOTE_SERVER_PEER_ID),
                variant: Some(Variant::Chunk(proto::FileChunk {
                    file_id,
                    data: chunk.to_vec(),
                })),
            })?;
        }

        log::debug!(
            "handle_download_file_by_path: returning file_id={}",
            file_id
        );
        Ok(proto::DownloadFileResponse { file_id })
    }

    pub async fn handle_open_new_buffer(
        this: Entity<Self>,
        _message: TypedEnvelope<proto::OpenNewBuffer>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenBufferResponse> {
        let (buffer_store, buffer) = this.update(&mut cx, |this, cx| {
            let buffer_store = this.buffer_store.clone();
            let buffer = this.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store.create_buffer(None, true, cx)
            });
            (buffer_store, buffer)
        });

        let buffer = buffer.await?;
        let buffer_id = buffer.read_with(&cx, |b, _| b.remote_id());
        buffer_store.update(&mut cx, |buffer_store, cx| {
            buffer_store
                .create_buffer_for_peer(&buffer, REMOTE_SERVER_PEER_ID, cx)
                .detach_and_log_err(cx);
        });

        Ok(proto::OpenBufferResponse {
            buffer_id: buffer_id.to_proto(),
        })
    }

    async fn handle_toggle_lsp_logs(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ToggleLspLogs>,
        cx: AsyncApp,
    ) -> Result<()> {
        let peer_id = envelope.original_sender_id.unwrap_or(envelope.sender_id);
        let server_id = LanguageServerId::from_proto(envelope.payload.server_id);
        let lsp_store = this.read_with(&cx, |this, _| this.lsp_store.downgrade());
        cx.update(|cx| {
            let log_store = cx
                .try_global::<GlobalLogStore>()
                .map(|global_log_store| global_log_store.0.clone())
                .context("lsp logs store is missing")?;
            let toggled_log_kind =
                match proto::toggle_lsp_logs::LogType::try_from(envelope.payload.log_type)
                    .ok()
                    .context("invalid log type")?
                {
                    proto::toggle_lsp_logs::LogType::Log => LogKind::Logs,
                    proto::toggle_lsp_logs::LogType::Trace => LogKind::Trace,
                    proto::toggle_lsp_logs::LogType::Rpc => LogKind::Rpc,
                };
            let server_key =
                LanguageServerLogKey::new(LanguageServerKind::LocalSsh { lsp_store }, server_id);
            log_store.update(cx, |log_store, cx| {
                log_store.set_downstream_log_stream(
                    &server_key,
                    peer_id,
                    toggled_log_kind,
                    envelope.payload.enabled,
                    cx,
                );
            });
            anyhow::Ok(())
        })?;

        Ok(())
    }

    async fn handle_open_server_settings(
        this: Entity<Self>,
        _: TypedEnvelope<proto::OpenServerSettings>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenBufferResponse> {
        let settings_path = paths::settings_file();
        let (worktree, path) = this
            .update(&mut cx, |this, cx| {
                this.worktree_store.update(cx, |worktree_store, cx| {
                    worktree_store.find_or_create_worktree(settings_path, false, cx)
                })
            })
            .await?;

        let (buffer, buffer_store) = this.update(&mut cx, |this, cx| {
            let buffer = this.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store.open_buffer(
                    ProjectPath {
                        worktree_id: worktree.read(cx).id(),
                        path,
                    },
                    cx,
                )
            });

            (buffer, this.buffer_store.clone())
        });

        let buffer = buffer.await?;

        let buffer_id = cx.update(|cx| {
            if buffer.read(cx).is_empty() {
                buffer.update(cx, |buffer, cx| {
                    buffer.edit([(0..0, initial_server_settings_content())], None, cx)
                });
            }

            let buffer_id = buffer.read(cx).remote_id();

            buffer_store.update(cx, |buffer_store, cx| {
                buffer_store
                    .create_buffer_for_peer(&buffer, REMOTE_SERVER_PEER_ID, cx)
                    .detach_and_log_err(cx);
            });

            buffer_id
        });

        Ok(proto::OpenBufferResponse {
            buffer_id: buffer_id.to_proto(),
        })
    }

    async fn handle_spawn_kernel(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::SpawnKernel>,
        cx: AsyncApp,
    ) -> Result<proto::SpawnKernelResponse> {
        let fs = this.update(&mut cx.clone(), |this, _| this.fs.clone());

        let mut ports = Vec::new();
        for _ in 0..5 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let port = listener.local_addr()?.port();
            ports.push(port);
        }

        let connection_info = serde_json::json!({
            "shell_port": ports[0],
            "iopub_port": ports[1],
            "stdin_port": ports[2],
            "control_port": ports[3],
            "hb_port": ports[4],
            "ip": "127.0.0.1",
            "key": uuid::Uuid::new_v4().to_string(),
            "transport": "tcp",
            "signature_scheme": "hmac-sha256",
            "kernel_name": envelope.payload.kernel_name,
        });

        let connection_file_content = serde_json::to_string_pretty(&connection_info)?;
        let kernel_id = uuid::Uuid::new_v4().to_string();

        let connection_file_path = std::env::temp_dir().join(format!("kernel-{}.json", kernel_id));
        fs.save(
            &connection_file_path,
            &connection_file_content.as_str().into(),
            language::LineEnding::Unix,
        )
        .await?;

        let working_directory = if envelope.payload.working_directory.is_empty() {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        } else {
            Some(envelope.payload.working_directory)
        };

        // Spawn kernel (Assuming python for now, or we'd need to parse kernelspec logic here or pass the command)

        // Spawn kernel
        let spawn_kernel = |binary: &str, args: &[String]| {
            let mut command = smol::process::Command::new(binary);

            if !args.is_empty() {
                for arg in args {
                    if arg == "{connection_file}" {
                        command.arg(&connection_file_path);
                    } else {
                        command.arg(arg);
                    }
                }
            } else {
                command
                    .arg("-m")
                    .arg("ipykernel_launcher")
                    .arg("-f")
                    .arg(&connection_file_path);
            }

            // This ensures subprocesses spawned from the kernel use the correct Python environment
            let python_bin_dir = std::path::Path::new(binary).parent();
            if let Some(bin_dir) = python_bin_dir {
                if let Some(path_var) = std::env::var_os("PATH") {
                    let mut paths = std::env::split_paths(&path_var).collect::<Vec<_>>();
                    paths.insert(0, bin_dir.to_path_buf());
                    if let Ok(new_path) = std::env::join_paths(paths) {
                        command.env("PATH", new_path);
                    }
                }

                if let Some(venv_root) = bin_dir.parent() {
                    command.env("VIRTUAL_ENV", venv_root.to_string_lossy().to_string());
                }
            }

            if let Some(wd) = &working_directory {
                command.current_dir(wd);
            }
            command.spawn()
        };

        // We need to manage the child process lifecycle
        let child = if !envelope.payload.command.is_empty() {
            spawn_kernel(&envelope.payload.command, &envelope.payload.args).context(format!(
                "failed to spawn kernel process (command: {})",
                envelope.payload.command
            ))?
        } else if let Some(venv_python) = working_directory
            .as_ref()
            .and_then(|wd| find_venv_python(wd))
        {
            let path_str = venv_python.to_string_lossy().to_string();
            spawn_kernel(&path_str, &[]).context(format!(
                "failed to spawn kernel process (venv: {})",
                path_str
            ))?
        } else {
            spawn_kernel("python3", &[])
                .or_else(|_| spawn_kernel("python", &[]))
                .context("failed to spawn kernel process (tried python3 and python)")?
        };

        this.update(&mut cx.clone(), |this, _cx| {
            this.kernels.insert(kernel_id.clone(), child);
        });

        Ok(proto::SpawnKernelResponse {
            kernel_id,
            connection_file: connection_file_content,
        })
    }

    async fn handle_kill_kernel(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::KillKernel>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let kernel_id = envelope.payload.kernel_id;
        let child = this.update(&mut cx, |this, _| this.kernels.remove(&kernel_id));
        if let Some(mut child) = child {
            child.kill().log_err();
        }
        Ok(proto::Ack {})
    }

    async fn handle_find_buffer_matches(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::FindBufferMatches>,
        mut cx: AsyncApp,
    ) -> Result<proto::FindBufferMatchesResponse> {
        use language::proto::{deserialize_version, serialize_anchor_range};

        let request = envelope.payload;
        let remote_version = request.buffer.context("Missing buffer version")?;
        let buffer_id = text::BufferId::new(remote_version.id)?;
        let version = deserialize_version(&remote_version.version);
        let query = request.query.context("Missing search query")?;
        anyhow::ensure!(query.query.len() <= 64 * 1024, "Search query is too long");
        let query = SearchQuery::from_proto(query, PathStyle::local())?;
        let buffer = this
            .read_with(&cx, |this, cx| this.buffer_store.read(cx).get(buffer_id))
            .context("No such open buffer")?;
        let wait = buffer.update(&mut cx, |buffer, _| {
            buffer.wait_for_version(version.clone())
        });
        let timeout = cx.background_executor().timer(Duration::from_secs(5));
        futures::pin_mut!(wait, timeout);
        let stale = || proto::FindBufferMatchesResponse {
            buffer: Some(remote_version.clone()),
            stale: true,
            ..Default::default()
        };
        match futures::future::select(wait, timeout).await {
            futures::future::Either::Left((result, _)) => result?,
            futures::future::Either::Right(_) => return Ok(stale()),
        }
        let snapshot = buffer.read_with(&cx, |buffer, _| buffer.snapshot());
        if snapshot.version() != &version {
            return Ok(stale());
        }

        let start = usize::try_from(request.start)?;
        let end = usize::try_from(request.end)?;
        anyhow::ensure!(
            start <= end
                && end <= snapshot.len()
                && snapshot.clip_offset(start, text::Bias::Left) == start
                && snapshot.clip_offset(end, text::Bias::Left) == end,
            "Invalid buffer search range"
        );
        cx.background_spawn(async move {
            let matches = query.search(&snapshot, Some(start..end)).await;
            let limit = project::Search::MAX_SEARCH_RESULT_RANGES;
            Ok(proto::FindBufferMatchesResponse {
                buffer: Some(remote_version),
                truncated: matches.len() > limit,
                matches: matches
                    .into_iter()
                    .take(limit)
                    .map(|range| {
                        serialize_anchor_range(
                            snapshot.anchor_after(start + range.start)
                                ..snapshot.anchor_before(start + range.end),
                        )
                    })
                    .collect(),
                stale: false,
            })
        })
        .await
    }

    async fn handle_read_project_path_entries(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ReadProjectPathEntries>,
        mut cx: AsyncApp,
    ) -> Result<proto::ReadProjectPathEntriesResponse> {
        let request = envelope.payload;
        anyhow::ensure!(request.path.len() <= 4096, "Project path is too long");
        let path: Arc<RelPath> = RelPath::from_unix_str(&request.path)?.into();
        let worktree = this
            .read_with(&cx, |this, cx| {
                this.worktree_store
                    .read(cx)
                    .worktree_for_id(WorktreeId::from_proto(request.worktree_id), cx)
            })
            .context("Unknown worktree")?;
        let refresh = worktree.update(&mut cx, |worktree, cx| {
            if worktree.entry_for_path(&path).is_none() {
                worktree
                    .as_local()
                    .map(|local| local.refresh_entry(path.clone(), None, cx))
            } else {
                None
            }
        });
        if let Some(refresh) = refresh {
            refresh.await?;
        }
        worktree.read_with(&cx, |worktree, _| {
            let mut response = proto::ReadProjectPathEntriesResponse::default();
            let mut bytes = 0;
            for path in path.ancestors() {
                let entry = proto::Entry::from(
                    worktree
                        .entry_for_path(path)
                        .context("Path is unavailable")?,
                );
                bytes += entry.encoded_len() + 6;
                anyhow::ensure!(bytes <= 64 * 1024, "Project path exceeds the reveal limit");
                response.entries.push(entry);
            }
            Ok(response)
        })
    }

    async fn handle_read_project_directory(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ReadProjectDirectory>,
        mut cx: AsyncApp,
    ) -> Result<proto::ReadProjectDirectoryResponse> {
        let request = envelope.payload;
        let path: Arc<RelPath> = RelPath::from_unix_str(&request.path)?.into();
        let worktree_id = WorktreeId::from_proto(request.worktree_id);
        let worktree = this.read_with(&cx, |this, cx| {
            this.worktree_store
                .read(cx)
                .worktree_for_id(worktree_id, cx)
        });
        let worktree = worktree.context("Unknown worktree")?;
        let scan = worktree.update(&mut cx, |worktree, cx| {
            let entry = worktree
                .entry_for_path(&path)
                .context("Unknown directory")?;
            anyhow::ensure!(entry.is_dir(), "Not a directory");
            let entry_id = entry.id;
            Ok::<_, anyhow::Error>(
                entry
                    .kind
                    .is_unloaded()
                    .then(|| worktree.expand_entry(entry_id, cx))
                    .flatten(),
            )
        })?;
        this.update(&mut cx, |this, cx| {
            let directories = this.observed_directories.entry(worktree_id).or_default();
            if directories.len() < 1024 {
                directories.insert(path.clone());
            }
            this.settings_observer.update(cx, |observer, cx| {
                observer.observe_browser_settings_path(worktree_id, &path, cx);
            });
        });
        if let Some(scan) = scan {
            scan.await?;
        }
        let snapshot = worktree.read_with(&cx, |worktree, _| worktree.snapshot());
        let (repositories, diagnostics, epoch) = this.read_with(&cx, |this, cx| {
            let repositories = this.git_store.read(cx).display_repo_snapshots(cx);
            let mut diagnostics = HashMap::<Arc<RelPath>, (usize, usize)>::default();
            for (file, _, summary) in this.lsp_store.read(cx).diagnostic_summaries(false, cx) {
                if file.worktree_id == worktree_id && file.path.starts_with(&path) {
                    for ancestor in file
                        .path
                        .ancestors()
                        .take_while(|ancestor| ancestor.starts_with(&path))
                    {
                        if ancestor == path.as_ref() || ancestor.parent() == Some(&path) {
                            let counts = diagnostics.entry(ancestor.into()).or_default();
                            counts.0 += summary.error_count;
                            counts.1 += summary.warning_count;
                        }
                    }
                }
            }
            (repositories, diagnostics, this.directory_epoch)
        });
        cx.background_spawn(async move {
            const PAGE_ENTRIES: usize = 256;
            const PAGE_BYTES: usize = 80 * 1024;
            let directory = snapshot
                .entry_for_path(&path)
                .context("Directory was removed")?;
            anyhow::ensure!(directory.is_dir(), "Not a directory");
            let sort_mode = match proto::ProjectDirectorySortMode::try_from(request.sort_mode)? {
                proto::ProjectDirectorySortMode::DirectoriesFirst => SortMode::DirectoriesFirst,
                proto::ProjectDirectorySortMode::FilesFirst => SortMode::FilesFirst,
                proto::ProjectDirectorySortMode::Mixed => SortMode::Mixed,
            };
            let sort_order = match proto::ProjectDirectorySortOrder::try_from(request.sort_order)? {
                proto::ProjectDirectorySortOrder::Natural => SortOrder::Default,
                proto::ProjectDirectorySortOrder::Upper => SortOrder::Upper,
                proto::ProjectDirectorySortOrder::Lower => SortOrder::Lower,
                proto::ProjectDirectorySortOrder::Unicode => SortOrder::Unicode,
                proto::ProjectDirectorySortOrder::Extension => SortOrder::Extension,
            };
            let mut entries = snapshot
                .child_entries(&path)
                .filter(|entry| !request.hide_ignored || !entry.is_ignored)
                .filter(|entry| !request.hide_hidden || !entry.is_hidden)
                .collect::<Vec<_>>();
            entries.sort_unstable_by(|a, b| {
                compare_rel_paths_by(
                    (&a.path, a.is_file()),
                    (&b.path, b.is_file()),
                    sort_mode,
                    sort_order,
                )
            });

            let status = |entry: &worktree::Entry| {
                let path = snapshot.absolutize(&entry.path);
                let git = repositories
                    .values()
                    .filter_map(|repository| {
                        Some((repository, repository.abs_path_to_repo_path(&path)?))
                    })
                    .max_by_key(|(repository, _)| {
                        repository.work_directory_abs_path.as_os_str().len()
                    })
                    .map(|(repository, path)| {
                        repository.status_summary_for_path(&path, entry.is_dir())
                    })
                    .unwrap_or_default();
                let (errors, warnings) = diagnostics.get(&entry.path).copied().unwrap_or_default();
                (git.count > 0 || errors > 0 || warnings > 0).then_some(
                    proto::ProjectDirectoryEntryStatus {
                        entry_id: entry.id.to_proto(),
                        index_added: git.index.added as u32,
                        index_modified: git.index.modified as u32,
                        index_deleted: git.index.deleted as u32,
                        worktree_added: git.worktree.added as u32,
                        worktree_modified: git.worktree.modified as u32,
                        worktree_deleted: git.worktree.deleted as u32,
                        untracked: git.untracked as u32,
                        conflict: git.conflict as u32,
                        git_count: git.count as u32,
                        error_count: errors as u32,
                        warning_count: warnings as u32,
                    },
                )
            };
            let directory_status = status(directory);
            let directory = proto::Entry::from(directory);
            let entries = entries
                .into_iter()
                .map(|entry| (proto::Entry::from(entry), status(entry)))
                .collect::<Vec<_>>();
            let mut digest = Sha256::new();
            digest.update(epoch.to_le_bytes());
            digest.update(snapshot.abs_path().to_string_lossy().as_bytes());
            digest.update(request.worktree_id.to_le_bytes());
            digest.update([request.hide_ignored.into(), request.hide_hidden.into()]);
            digest.update(request.sort_mode.to_le_bytes());
            digest.update(request.sort_order.to_le_bytes());
            let mut encoded = directory.encode_length_delimited_to_vec();
            digest.update(&encoded);
            if let Some(status) = &directory_status {
                digest.update(status.encode_length_delimited_to_vec());
            }
            for (entry, status) in &entries {
                encoded.clear();
                entry.encode_length_delimited(&mut encoded)?;
                if let Some(status) = status {
                    status.encode_length_delimited(&mut encoded)?;
                }
                digest.update(&encoded);
            }
            let version = hex::encode(digest.finalize());
            let known_version = request.known_version.as_deref() == Some(version.as_str());
            let unchanged = known_version && request.after.is_none();
            let start_index = known_version
                .then(|| {
                    let after = request.after.as_deref()?;
                    entries
                        .iter()
                        .position(|(entry, _)| entry.path == after)
                        .map(|index| index + 1)
                })
                .flatten();
            let reset_cursor = request.after.is_some() && start_index.is_none();
            let mut response = proto::ReadProjectDirectoryResponse {
                directory: Some(directory),
                version,
                unchanged,
                reset_cursor,
                ..Default::default()
            };
            if unchanged {
                return Ok(response);
            }

            response.statuses.extend(directory_status);
            let mut bytes = response.encoded_len();
            for (entry, status) in entries.into_iter().skip(start_index.unwrap_or(0)) {
                bytes += entry.encoded_len() + 6;
                if let Some(status) = &status {
                    bytes += status.encoded_len() + 6;
                }
                if response.children.len() == PAGE_ENTRIES || bytes > PAGE_BYTES {
                    let last = response
                        .children
                        .last()
                        .context("Directory page limit exceeded")?;
                    response.next_after = Some(last.path.clone());
                    break;
                }
                response.children.push(entry);
                response.statuses.extend(status);
            }
            Ok(response)
        })
        .await
    }

    async fn handle_set_browser_project_view(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::SetBrowserProjectView>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |project, cx| {
            if let Some(git) = envelope.payload.git {
                project
                    .git_store
                    .update(cx, |store, cx| store.set_browser_status_view(git, cx));
            }
            if let Some(diagnostics) = envelope.payload.diagnostics {
                project.lsp_store.update(cx, |store, cx| {
                    store.set_browser_diagnostics_view(diagnostics, cx)
                });
            }
        });
        Ok(())
    }

    fn invalidate_visible_directories<'a>(
        &self,
        worktree_id: WorktreeId,
        paths: impl Iterator<Item = &'a RelPath>,
    ) {
        let mut batch = Vec::new();
        let mut bytes = 0;
        for path in paths {
            let path = path.as_unix_str();
            if bytes + path.len() + 6 > 48 * 1024 && !batch.is_empty() {
                self.session
                    .send(proto::ProjectDirectoriesChanged {
                        project_id: REMOTE_SERVER_PROJECT_ID,
                        worktree_id: worktree_id.to_proto(),
                        paths: mem::take(&mut batch),
                    })
                    .log_err();
                bytes = 0;
            }
            batch.push(path.to_owned());
            bytes += path.len() + 6;
        }
        if !batch.is_empty() {
            self.session
                .send(proto::ProjectDirectoriesChanged {
                    project_id: REMOTE_SERVER_PROJECT_ID,
                    worktree_id: worktree_id.to_proto(),
                    paths: batch,
                })
                .log_err();
        }
    }

    async fn handle_pause_project_directory(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::PauseProjectDirectory>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        let path = RelPath::from_unix_str(&envelope.payload.path)?;
        this.update(&mut cx, |this, _| {
            if let Some(directories) = this
                .observed_directories
                .get_mut(&WorktreeId::from_proto(envelope.payload.worktree_id))
            {
                directories.retain(|observed| !observed.starts_with(path));
            }
        });
        Ok(())
    }

    fn on_directory_change(
        &mut self,
        _: Entity<WorktreeStore>,
        event: &WorktreeStoreEvent,
        _: &mut Context<Self>,
    ) {
        match event {
            WorktreeStoreEvent::WorktreeUpdatedEntries(id, entries) => {
                let Some(directories) = self.observed_directories.get(id) else {
                    return;
                };
                let paths = entries
                    .iter()
                    .filter_map(|(path, _, _)| path.parent())
                    .filter(|parent| directories.contains(*parent))
                    .collect::<HashSet<_>>();
                if !paths.is_empty() {
                    self.session
                        .send(proto::ProjectDirectoriesChanged {
                            project_id: REMOTE_SERVER_PROJECT_ID,
                            worktree_id: id.to_proto(),
                            paths: paths
                                .into_iter()
                                .map(|path| path.as_unix_str().to_owned())
                                .collect(),
                        })
                        .log_err();
                }
            }
            WorktreeStoreEvent::WorktreeRemoved(_, worktree_id) => {
                self.observed_directories.remove(worktree_id);
            }
            _ => {}
        }
    }

    async fn handle_find_project_files(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::FindProjectFiles>,
        mut cx: AsyncApp,
    ) -> Result<proto::FindProjectFilesResponse> {
        const MAX_MATCHES: usize = 100;
        const MAX_MATCH_BYTES: usize = 48 * 1024;
        let request = envelope.payload;
        anyhow::ensure!(request.query.len() <= 1024, "file query is too long");
        let relative_to = request
            .relative_to
            .as_deref()
            .map(RelPath::from_unix_str)
            .transpose()?
            .map(Arc::from);
        let cancelled = Arc::new(AtomicBool::new(false));
        let (candidates, indexing) = this.update(&mut cx, |this, cx| {
            if let Some((_, previous)) = this
                .active_file_search
                .replace((request.search_id, cancelled.clone()))
            {
                previous.store(true, Ordering::Release);
            }
            let mut indexing = false;
            let candidates = this
                .worktree_store
                .read(cx)
                .visible_worktrees_and_single_files(cx)
                .map(|worktree| {
                    let worktree = worktree.read(cx);
                    indexing |= worktree.completed_scan_id() < worktree.scan_id();
                    PathMatchCandidateSet {
                        snapshot: worktree.snapshot(),
                        include_ignored: request.include_ignored.unwrap_or_else(|| {
                            worktree.root_entry().is_some_and(|entry| entry.is_ignored)
                        }),
                        include_root_name: request.include_root_name,
                        candidates: project::Candidates::Files,
                    }
                })
                .collect::<Vec<_>>();
            (candidates, indexing)
        });
        let fs = this.read_with(&cx, |this, _| this.fs.clone());
        let mut exact_matches = Vec::new();
        if request.query.contains(['/', '\\'])
            && let Ok(query_path) = RelPath::new(Path::new(&request.query), PathStyle::local())
        {
            for candidate in &candidates {
                let snapshot = &candidate.snapshot;
                let path = if request.include_root_name {
                    query_path
                        .strip_prefix(snapshot.root_name())
                        .unwrap_or(&query_path)
                } else {
                    &query_path
                };
                if path.is_empty()
                    || !fs
                        .metadata(&snapshot.absolutize(path))
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|metadata| !metadata.is_dir)
                {
                    continue;
                }
                let path_prefix = if request.include_root_name {
                    Arc::from(snapshot.root_name())
                } else {
                    RelPath::empty_arc()
                };
                let full_path = path_prefix.join(path);
                let matched_start = full_path
                    .as_unix_str()
                    .len()
                    .saturating_sub(query_path.as_unix_str().len());
                exact_matches.push(fuzzy_nucleo::PathMatch {
                    score: f64::INFINITY,
                    positions: full_path
                        .as_unix_str()
                        .char_indices()
                        .filter_map(|(offset, _)| (offset >= matched_start).then_some(offset))
                        .collect(),
                    worktree_id: snapshot.id().to_usize(),
                    path: Arc::from(path),
                    path_prefix,
                    is_dir: false,
                    distance_to_relative_ancestor: usize::MAX,
                });
            }
        }
        let matches = fuzzy_nucleo::match_path_sets(
            &candidates,
            &request.query,
            &relative_to,
            fuzzy_nucleo::PathMatchOptions {
                max_results: fuzzy_nucleo::MaxResults::limit::<{ MAX_MATCHES + 1 }>(),
                cancel_flag: Some(&cancelled),
                ..Default::default()
            },
            cx.background_executor().clone(),
        )
        .await;
        this.update(&mut cx, |this, _| {
            if this
                .active_file_search
                .as_ref()
                .is_some_and(|(_, active)| Arc::ptr_eq(active, &cancelled))
            {
                this.active_file_search.take();
            }
        });
        let mut response = proto::FindProjectFilesResponse {
            indexing,
            cancelled: cancelled.load(Ordering::Acquire),
            ..Default::default()
        };
        if response.cancelled {
            return Ok(response);
        }
        let mut bytes = 0;
        let mut seen = HashSet::default();
        for file in exact_matches.into_iter().chain(matches) {
            if !seen.insert((file.worktree_id, file.path.clone())) {
                continue;
            }
            let result = proto::ProjectFileMatch {
                project_path: Some(proto::ProjectPath {
                    worktree_id: WorktreeId::from_usize(file.worktree_id).to_proto(),
                    path: file.path.as_unix_str().to_owned(),
                }),
                path_prefix: file.path_prefix.as_unix_str().to_owned(),
                positions: file
                    .positions
                    .into_iter()
                    .map(|position| position as u32)
                    .collect(),
                score: file.score,
                ancestor_distance: file.distance_to_relative_ancestor as u64,
            };
            bytes += result.encoded_len() + 6;
            if response.matches.len() == MAX_MATCHES || bytes > MAX_MATCH_BYTES {
                response.truncated = true;
                break;
            }
            response.matches.push(result);
        }
        Ok(response)
    }

    async fn handle_cancel_project_file_search(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::CancelProjectFileSearch>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |this, _| {
            if let Some((search_id, cancelled)) = &this.active_file_search
                && *search_id == envelope.payload.search_id
            {
                cancelled.store(true, Ordering::Release);
            }
        });
        Ok(())
    }

    async fn handle_find_search_candidates(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::FindSearchCandidates>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let peer_id = envelope.original_sender_id.unwrap_or(envelope.sender_id);
        let message = envelope.payload;
        let query = SearchQuery::from_proto(
            message.query.context("missing query field")?,
            PathStyle::local(),
        )?;

        let project_id = message.project_id;
        let buffer_store = this.read_with(&cx, |this, _| this.buffer_store.clone());
        let handle = message.handle;
        let client = this.read_with(&cx, |project, _| project.session.clone());
        let search_buffer_batches =
            this.read_with(&cx, |project, _| project.search_buffer_batches.clone());
        let task = cx.spawn(async move |cx| {
            let results = this.update(cx, |this, cx| {
                project::Search::local(
                    this.fs.clone(),
                    this.buffer_store.clone(),
                    this.worktree_store.clone(),
                    message.limit as _,
                    cx,
                )
                .into_handle(query, cx)
                .matching_buffers(cx)
            });
            let mut batches = std::pin::pin!(
                results
                    .rx
                    .map(|(buffer, _)| buffer)
                    .ready_chunks(MAX_SEARCH_CANDIDATES_PER_BATCH)
            );
            while let Some(buffers) = batches.next().await {
                let (completion, completed) = oneshot::channel();
                search_buffer_batches
                    .send(SearchBufferBatch {
                        buffers,
                        handle,
                        peer_id,
                        project_id,
                        completion,
                    })
                    .await?;
                completed.await??;
            }

            client
                .request(proto::FindSearchCandidatesChunk {
                    handle,
                    peer_id: Some(peer_id),
                    project_id,
                    variant: Some(proto::find_search_candidates_chunk::Variant::Done(
                        proto::FindSearchCandidatesDone {},
                    )),
                })
                .await?;
            anyhow::Ok(())
        });
        buffer_store.update(&mut cx, |store, _| {
            store.register_ongoing_project_search((peer_id, handle), task);
        });

        Ok(proto::Ack {})
    }

    async fn send_search_candidates(
        client: &AnyProtoClient,
        batch: &SearchBufferBatch,
        buffer_ids: Vec<u64>,
    ) -> Result<()> {
        client
            .request(proto::FindSearchCandidatesChunk {
                handle: batch.handle,
                peer_id: Some(batch.peer_id),
                project_id: batch.project_id,
                variant: Some(proto::find_search_candidates_chunk::Variant::Matches(
                    proto::FindSearchCandidatesMatches { buffer_ids },
                )),
            })
            .await?;
        Ok(())
    }

    // Goes from client to host.
    async fn handle_find_search_candidates_cancel(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::FindSearchCandidatesCancelled>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        let buffer_store = this.read_with(&mut cx, |this, _| this.buffer_store.clone());
        BufferStore::handle_find_search_candidates_cancel(buffer_store, envelope, cx).await
    }

    async fn handle_list_remote_directory(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::ListRemoteDirectory>,
        cx: AsyncApp,
    ) -> Result<proto::ListRemoteDirectoryResponse> {
        let fs = cx.read_entity(&this, |this, _| this.fs.clone());
        let expanded = PathBuf::from(shellexpand::tilde(&envelope.payload.path).to_string());
        let check_info = envelope
            .payload
            .config
            .as_ref()
            .is_some_and(|config| config.is_dir);

        let mut entries = Vec::new();
        let mut entry_info = Vec::new();
        let mut response = fs.read_dir(&expanded).await?;
        while let Some(path) = response.next().await {
            let path = path?;
            if let Some(file_name) = path.file_name() {
                entries.push(file_name.to_string_lossy().into_owned());
                if check_info {
                    let is_dir = fs.is_dir(&path).await;
                    entry_info.push(proto::EntryInfo { is_dir });
                }
            }
        }
        Ok(proto::ListRemoteDirectoryResponse {
            entries,
            entry_info,
        })
    }

    async fn handle_get_path_metadata(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetPathMetadata>,
        cx: AsyncApp,
    ) -> Result<proto::GetPathMetadataResponse> {
        let fs = cx.read_entity(&this, |this, _| this.fs.clone());
        let expanded = PathBuf::from(shellexpand::tilde(&envelope.payload.path).to_string());

        let metadata = fs.metadata(&expanded).await?;
        let is_dir = metadata.map(|metadata| metadata.is_dir).unwrap_or(false);
        let path = if envelope.payload.canonicalize && metadata.is_some() {
            fs.canonicalize(&expanded)
                .await?
                .to_str()
                .context("canonical file path is not valid UTF-8")?
                .to_owned()
        } else {
            expanded.to_string_lossy().into_owned()
        };

        Ok(proto::GetPathMetadataResponse {
            exists: metadata.is_some(),
            is_dir,
            path,
        })
    }

    async fn handle_shutdown_remote_server(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::ShutdownRemoteServer>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        cx.spawn(async move |cx| {
            cx.update(|cx| {
                // TODO: This is a hack, because in a headless project, shutdown isn't executed
                // when calling quit, but it should be.
                cx.shutdown();
                cx.quit();
            })
        })
        .detach();

        Ok(proto::Ack {})
    }

    pub async fn handle_ping(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::Ping>,
        _cx: AsyncApp,
    ) -> Result<proto::Ack> {
        log::debug!("Received ping from client");
        Ok(proto::Ack {})
    }

    async fn handle_get_processes(
        _this: Entity<Self>,
        _envelope: TypedEnvelope<proto::GetProcesses>,
        _cx: AsyncApp,
    ) -> Result<proto::GetProcessesResponse> {
        let mut processes = Vec::new();
        let refresh_kind = RefreshKind::nothing().with_processes(
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cmd(UpdateKind::Always),
        );

        for process in System::new_with_specifics(refresh_kind)
            .processes()
            .values()
        {
            let name = process.name().to_string_lossy().into_owned();
            let command = process
                .cmd()
                .iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect::<Vec<_>>();

            processes.push(proto::ProcessInfo {
                pid: process.pid().as_u32(),
                name,
                command,
            });
        }

        processes.sort_by_key(|p| p.name.clone());

        Ok(proto::GetProcessesResponse { processes })
    }

    async fn handle_get_remote_profiling_data(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetRemoteProfilingData>,
        cx: AsyncApp,
    ) -> Result<proto::GetRemoteProfilingDataResponse> {
        let foreground_only = envelope.payload.foreground_only;

        let (deltas, now_nanos) = cx.update(|cx| {
            let timings = if foreground_only {
                vec![gpui::profiler::get_current_thread_timings(
                    TasksIncluded::OnlyCompleted,
                )]
            } else {
                gpui::profiler::get_all_timings(TasksIncluded::OnlyCompleted)
            };
            this.update(cx, |this, _cx| {
                let deltas = this.profiling_collector.collect_unseen(timings);
                let now_nanos = Instant::now()
                    .duration_since(this.profiling_collector.startup_time())
                    .as_nanos() as u64;
                (deltas, now_nanos)
            })
        });

        let threads = deltas
            .into_iter()
            .map(|delta| proto::RemoteProfilingThread {
                thread_name: delta.thread_name,
                thread_id: delta.thread_id,
                timings: delta
                    .new_timings
                    .into_iter()
                    .map(|t| proto::RemoteProfilingTiming {
                        location: Some(proto::RemoteProfilingLocation {
                            file: t.location.file.to_string(),
                            line: t.location.line,
                            column: t.location.column,
                        }),
                        start_nanos: t.start as u64,
                        duration_nanos: t.duration as u64,
                    })
                    .collect(),
            })
            .collect();

        Ok(proto::GetRemoteProfilingDataResponse { threads, now_nanos })
    }

    async fn handle_get_directory_environment(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetDirectoryEnvironment>,
        mut cx: AsyncApp,
    ) -> Result<proto::DirectoryEnvironment> {
        let shell = task::shell_from_proto(envelope.payload.shell.context("missing shell")?)?;
        let directory = PathBuf::from(envelope.payload.directory);
        let environment = this
            .update(&mut cx, |this, cx| {
                this.environment.update(cx, |environment, cx| {
                    environment.local_directory_environment(&shell, directory.into(), cx)
                })
            })
            .await
            .context("failed to get directory environment")?
            .into_iter()
            .collect();
        Ok(proto::DirectoryEnvironment { environment })
    }

    async fn handle_get_terminal_shell(
        _this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetTerminalShell>,
        cx: AsyncApp,
    ) -> Result<proto::GetTerminalShellResponse> {
        let worktree_id = envelope.payload.worktree_id.map(WorktreeId::from_proto);
        let shell = cx.update(|cx| {
            let settings_location = worktree_id.map(|worktree_id| SettingsLocation {
                worktree_id,
                path: RelPath::empty(),
            });
            TerminalSettings::get(settings_location, cx).shell.clone()
        });
        log::debug!("handle_get_terminal_shell: resolved remote terminal shell setting: {shell:?}");

        Ok(proto::GetTerminalShellResponse {
            shell: Some(task::shell_to_proto(shell)),
        })
    }

    async fn handle_get_extension_grammar(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetExtensionGrammar>,
        cx: AsyncApp,
    ) -> Result<proto::GetExtensionGrammarResponse> {
        let extensions_dir = this
            .read_with(&cx, |this, _| this.desktop_extensions_dir.clone())
            .context("extension grammar loading is only available in browser workspaces")?;
        let grammar_name = envelope.payload.grammar_name;
        let (raw_wasm, sha256) = cx
            .background_spawn(async move {
                crate::web_profile::load_extension_grammar(&extensions_dir, &grammar_name)
            })
            .await?;
        let gzipped_wasm = cx
            .background_spawn(async move {
                use futures::AsyncWriteExt as _;
                let mut encoder = async_compression::futures::write::GzipEncoder::new(Vec::new());
                encoder.write_all(&raw_wasm).await?;
                encoder.close().await?;
                anyhow::Ok(encoder.into_inner())
            })
            .await?;
        Ok(proto::GetExtensionGrammarResponse {
            gzipped_wasm,
            sha256,
        })
    }

    async fn handle_get_extension_language_queries(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetExtensionLanguageQueries>,
        cx: AsyncApp,
    ) -> Result<proto::GetExtensionLanguageQueriesResponse> {
        let extensions_dir = this
            .read_with(&cx, |this, _| this.desktop_extensions_dir.clone())
            .context("extension language queries are only available in browser workspaces")?;
        let language_name = envelope.payload.language_name;
        let queries = cx
            .background_spawn(async move {
                crate::web_profile::load_extension_language_queries(&extensions_dir, &language_name)
            })
            .await?;
        Ok(proto::GetExtensionLanguageQueriesResponse {
            queries: queries
                .into_iter()
                .map(|(name, contents)| proto::ExtensionLanguageQuery { name, contents })
                .collect(),
        })
    }
}

fn prompt_to_proto(
    prompt: &project::LanguageServerPromptRequest,
) -> proto::language_server_prompt_request::Level {
    match prompt.level {
        PromptLevel::Info => proto::language_server_prompt_request::Level::Info(
            proto::language_server_prompt_request::Info {},
        ),
        PromptLevel::Warning => proto::language_server_prompt_request::Level::Warning(
            proto::language_server_prompt_request::Warning {},
        ),
        PromptLevel::Critical => proto::language_server_prompt_request::Level::Critical(
            proto::language_server_prompt_request::Critical {},
        ),
    }
}

fn find_venv_python(working_directory: &str) -> Option<std::path::PathBuf> {
    let wd = std::path::Path::new(working_directory);
    for dir_name in &[".venv", "venv", ".env", "env"] {
        let venv_dir = wd.join(dir_name);
        let has_pyvenv_cfg = venv_dir.join("pyvenv.cfg").is_file();
        let has_activate = venv_dir.join("bin").join("activate").is_file();
        if has_pyvenv_cfg || has_activate {
            let python = venv_dir.join("bin").join("python");
            if python.is_file() {
                return Some(python);
            }
            let python3 = venv_dir.join("bin").join("python3");
            if python3.is_file() {
                return Some(python3);
            }
        }
    }
    None
}
