#![cfg(target_family = "wasm")]

mod global_config;
mod grammar_loader;
mod windows_loopback;
mod workspace_state;

use std::{path::PathBuf, rc::Rc, sync::Arc};

use anyhow::{Context as _, Result, anyhow};
use futures::{FutureExt as _, StreamExt as _, channel::oneshot};
use gpui::{
    App, AppContext as _, Application, AsyncApp, BorrowAppContext as _, Context, Entity, Menu,
    MenuItem, Window, WindowOptions,
};
use language::{
    LanguageConfig, LanguageQueries, LanguageRegistry, LanguageServerName, LspAdapter,
    LspAdapterDelegate, LspInstaller,
};
use lsp::LanguageServerBinary;
use project::project_settings::ProjectSettings;
use remote::RemoteArch;
use settings::{Settings as _, SettingsStore};
use theme::ActiveTheme as _;
use util::ResultExt as _;
use wasm_bindgen::prelude::*;
use workspace::{AppState, Workspace, WorkspaceStore};

use global_config::GlobalConfig;
use grammar_loader::WebGrammarLoader;

struct BrowserPlatform(Rc<gpui_web::WebPlatform>);

impl gpui::Global for BrowserPlatform {}

#[wasm_bindgen]
pub async fn start_workspace(
    path: String,
    architecture: String,
    global_config: String,
    session_path: Option<String>,
    saved_workspace: Option<String>,
    saved_drafts: Option<String>,
    asset_base: Option<String>,
    resumable: Option<bool>,
) -> Result<(), JsValue> {
    console_error_panic_hook::set_once();
    gpui_web::init_logging();
    launch_workspace(
        PathBuf::from(path),
        architecture,
        &global_config,
        session_path.as_deref(),
        saved_workspace.as_deref(),
        saved_drafts.as_deref(),
        asset_base.as_deref(),
        resumable.unwrap_or(false),
    )
    .await
    .map_err(|error| JsValue::from_str(&format!("{error:#}")))
}

#[wasm_bindgen]
pub fn workspace_is_healthy() -> bool {
    windows_loopback::is_healthy()
}

#[wasm_bindgen]
pub fn workspace_state_revision() -> u32 {
    sqlez::remote_sql::write_revision()
}

#[wasm_bindgen]
pub async fn capture_workspace_state() -> Result<Option<String>, JsValue> {
    workspace_state::capture()
        .await
        .map_err(|error| JsValue::from_str(&format!("{error:#}")))
}

#[wasm_bindgen]
pub async fn prepare_workspace_switch() -> Result<bool, JsValue> {
    windows_loopback::prepare_switch()
        .await
        .map_err(|error| JsValue::from_str(&format!("{error:#}")))
}

async fn launch_workspace(
    path: PathBuf,
    architecture: String,
    global_config: &str,
    session_path: Option<&str>,
    saved_workspace: Option<&str>,
    saved_drafts: Option<&str>,
    asset_base: Option<&str>,
    resumable: bool,
) -> Result<()> {
    let global_config =
        GlobalConfig::parse(global_config).context("Loading the global Zed configuration")?;
    let arch = match architecture.as_str() {
        "aarch64" => RemoteArch::Aarch64,
        "x86_64" => RemoteArch::X86_64,
        _ => anyhow::bail!("Unsupported remote server architecture {architecture}"),
    };
    let browser = web_sys::window().context("Missing browser window")?;
    let location = browser.location();
    let host = location
        .host()
        .map_err(|_| anyhow!("Missing editor host"))?;
    let origin = location
        .origin()
        .map_err(|_| anyhow!("Missing editor origin"))?;
    let socket_scheme = if origin.starts_with("https://") {
        "wss"
    } else {
        "ws"
    };
    let socket_origin = format!("{socket_scheme}://{host}");
    let endpoint = session_path.unwrap_or("/");
    if endpoint != "/" {
        let id = endpoint
            .strip_prefix("/_zed/workspace/")
            .and_then(|path| path.strip_suffix('/'));
        anyhow::ensure!(
            id.is_some_and(|id| id.len() == 43
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))),
            "Invalid WheelMaker workspace endpoint"
        );
    }
    let managed = endpoint != "/";
    let asset_base = asset_base
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{origin}/web/"));
    let sql_client = wasm_rpc::RpcClient::connect(&format!("{socket_origin}{endpoint}sql-rpc"))?;
    sqlez::remote_sql::set_sql_endpoint(format!("{origin}{endpoint}sql"));
    sqlez::remote_sql::set_async_sql_client(sql_client);
    db::prepare_web_database().await?;
    let saved_drafts: Vec<sqlez::remote_sql::BrowserDraft> = saved_drafts
        .and_then(|drafts| serde_json::from_str(drafts).ok())
        .unwrap_or_default();
    let (restore_layout, restored_drafts) =
        if managed && let Some(saved_workspace) = saved_workspace {
            match workspace_state::restore(saved_workspace, &saved_drafts).await {
                Ok(drafts) => (true, drafts),
                Err(error) => {
                    log::warn!("Could not restore saved browser workspace: {error:#}");
                    dispatch_workspace_event("zed-web-state-incompatible");
                    Default::default()
                }
            }
        } else {
            Default::default()
        };
    let remaining_drafts = saved_drafts
        .into_iter()
        .enumerate()
        .filter_map(|(index, draft)| (!restored_drafts.contains(&index)).then_some(draft))
        .collect();
    let app_db = db::AppDatabase::open_in_memory("zed-web").await;
    let session = session::Session::new(
        uuid::Uuid::new_v4().to_string(),
        db::kvp::KeyValueStore::from_app_db(&app_db),
    )
    .await;

    let platform = Rc::new(gpui_web::WebPlatform::new_with_backend_and_font_fallback(
        false,
        gpui_web::WebBackendPreference::WebGpu,
        gpui_web::CanvasFontFallback::EmojiAndCjk,
    ));
    let http_client = Arc::new(platform.fetch_http_client());
    let proxy_options = if managed && resumable {
        "?resume=1"
    } else {
        ""
    };
    let proxy_endpoint = format!("{socket_origin}{endpoint}zed-proxy{proxy_options}");
    let (startup, ready) = oneshot::channel();
    Application::with_platform(platform.clone())
        .with_assets(global_config.assets.clone())
        .run(move |cx| {
            cx.set_http_client(http_client);
            cx.set_global(app_db);
            cx.set_global(BrowserPlatform(platform));
            if managed {
                let saved = windows_loopback::read_directory_expansion().unwrap_or_default();
                cx.set_global(project_panel::BrowserDirectoryExpansion::new(
                    &saved,
                    windows_loopback::write_directory_expansion,
                ));
            }
            let session = cx.new(|cx| session::AppSession::new(session, cx));
            let task = initialize(session, &global_config, &asset_base, managed, cx).map(
                |(state, grammar_loader)| {
                    windows_loopback::open(
                        path,
                        arch,
                        proxy_endpoint,
                        state,
                        grammar_loader,
                        restore_layout,
                        remaining_drafts,
                        cx,
                    )
                },
            );
            cx.spawn(async move |_cx| {
                let result = match task {
                    Ok(task) => task.await,
                    Err(error) => Err(error),
                };
                if startup.send(result).is_err() {
                    log::debug!("The browser workspace startup waiter was dropped");
                }
            })
            .detach();
        });
    ready
        .await
        .context("The browser workspace closed during startup")?
}

fn initialize(
    session: gpui::Entity<session::AppSession>,
    global_config: &GlobalConfig,
    asset_base: &str,
    managed: bool,
    cx: &mut App,
) -> Result<(Arc<AppState>, Arc<WebGrammarLoader>)> {
    const VERSION: &str = env!("CARGO_PKG_VERSION");
    release_channel::init(semver::Version::parse(VERSION)?, cx);
    settings::init(cx);
    cx.update_global(|settings: &mut SettingsStore, cx| {
        settings
            .set_user_settings(global_config.settings.as_deref().unwrap_or("{}"), cx)
            .result()
    })?;

    let fs: Arc<dyn fs::Fs> = Arc::new(fs::WasmFs);
    <dyn fs::Fs>::set_global(fs.clone(), cx);
    let languages = Arc::new(LanguageRegistry::new(cx.background_executor().clone()));
    let grammar_loader = Arc::new(WebGrammarLoader::new(asset_base.to_owned()));
    for &grammar_name in grammars::BUILTIN_GRAMMAR_NAMES {
        if let Some(wasm_file) = grammars::builtin_grammar_wasm_file(grammar_name) {
            languages.register_async_grammar(
                grammar_name,
                grammar_loader.builtin_grammar_loader(grammar_name.to_owned(), wasm_file),
            );
        }
    }
    for (grammar_name, sha256) in &global_config.extension_grammars {
        if grammars::builtin_grammar_wasm_file(grammar_name).is_some() {
            continue;
        }
        languages.register_async_grammar(
            grammar_name.as_str(),
            grammar_loader.extension_grammar_loader(grammar_name.clone(), sha256.clone()),
        );
    }

    if global_config.languages.is_empty() {
        languages.register_lsp_adapter(
            grammars::load_config("rust").name,
            Arc::new(RemoteLanguageServer(LanguageServerName::new_static(
                "rust-analyzer",
            ))),
        );
        languages.register_lsp_adapter(
            grammars::load_config("go").name,
            Arc::new(RemoteLanguageServer(LanguageServerName::new_static(
                "gopls",
            ))),
        );
        for asset in [
            "bash",
            "c",
            "cpp",
            "css",
            "diff",
            "env",
            "gitcommit",
            "go",
            "gomod",
            "gowork",
            "javascript",
            "jsdoc",
            "json",
            "jsonc",
            "markdown",
            "markdown-inline",
            "python",
            "regex",
            "rust",
            "tsx",
            "typescript",
            "yaml",
            "zed-keybind-context",
        ] {
            register_language(&languages, asset);
        }
    } else {
        for entry in &global_config.languages {
            let mut config = match LanguageConfig::from_toml(&entry.config_toml) {
                Ok(config) => config,
                Err(error) => {
                    log::warn!("Skipping invalid language config from web-profile: {error:#}");
                    continue;
                }
            };
            if let Some(rules) = &entry.semantic_token_rules {
                cx.update_global(|store: &mut SettingsStore, _| {
                    store.set_language_semantic_token_rules(config.name.0.clone(), rules.clone());
                });
            }
            for adapter in &entry.lsp_adapters {
                languages.register_lsp_adapter(
                    config.name.clone(),
                    Arc::new(RemoteLanguageServer(LanguageServerName::from(
                        adapter.as_str(),
                    ))),
                );
            }
            let has_available_grammar = config.grammar.as_deref().is_some_and(|grammar| {
                grammars::builtin_grammar_wasm_file(grammar).is_some()
                    || global_config.extension_grammars.contains_key(grammar)
            });
            if !has_available_grammar {
                config.grammar = None;
            }
            if let Some(asset) = entry
                .builtin_asset
                .as_deref()
                .or_else(|| builtin_web_language_asset(config.name.as_ref()))
            {
                register_web_language_with_embedded_queries(&languages, config, asset.to_owned());
            } else {
                register_extension_language(&languages, config, grammar_loader.clone());
            }
        }
        for adapter in &global_config.available_lsp_adapters {
            let name = LanguageServerName::from(adapter.as_str());
            languages
                .register_available_lsp_adapter(name.clone(), Arc::new(RemoteLanguageServer(name)));
        }
    }
    {
        let languages = languages.clone();
        let mut subscription = languages.subscribe();
        let mut prev_language_settings = languages.language_settings();
        cx.update_global(|settings: &mut SettingsStore, cx| {
            settings
                .set_extension_settings(
                    settings::ExtensionsSettingsContent {
                        all_languages: prev_language_settings.clone(),
                    },
                    cx,
                )
                .log_err();
        });
        cx.spawn(async move |cx| {
            while subscription.next().await.is_some() {
                let language_settings = languages.language_settings();
                if language_settings != prev_language_settings {
                    cx.update(|cx| {
                        cx.update_global(|settings: &mut SettingsStore, cx| {
                            settings
                                .set_extension_settings(
                                    settings::ExtensionsSettingsContent {
                                        all_languages: language_settings.clone(),
                                    },
                                    cx,
                                )
                                .log_err();
                        });
                    });
                    prev_language_settings = language_settings;
                }
            }
        })
        .detach();
    }
    let state = Arc::new(AppState {
        client: client::Client::production(cx),
        fs,
        languages,
        node_runtime: node_runtime::NodeRuntime::unavailable(),
        workspace_store: cx.new(|_| WorkspaceStore::default()),
        session,
        build_window_options: |_, _| WindowOptions::default(),
    });

    AppState::set_global(state.clone(), cx);
    if managed {
        let mut project = ProjectSettings::get_global(cx).clone();
        project.session.restore_unsaved_buffers = true;
        project.session.trust_all_worktrees = true;
        ProjectSettings::override_global(project, cx);
    } else {
        let trusted_paths = workspace::WorkspaceDb::global(cx).fetch_trusted_worktrees()?;
        project::trusted_worktrees::init(trusted_paths, cx);
    }
    theme_settings::init(
        theme::LoadThemes::All(Box::new(global_config.assets.clone())),
        cx,
    );
    global_config.load_appearance(cx)?;
    workspace::init(state.clone(), cx);
    editor::init(cx);
    diagnostics::init(cx);
    file_finder::init(cx);
    outline::init(cx);
    outline_panel::init(cx);
    search::init(cx);
    language_tools::init(cx);
    go_to_line::init(cx);
    language_selector::init(cx);
    project_panel::init(cx);
    title_bar::init(cx);
    state.languages.set_theme(cx.theme().clone());
    cx.observe_global::<theme::GlobalTheme>({
        let languages = state.languages.clone();
        move |cx| languages.set_theme(cx.theme().clone())
    })
    .detach();
    git_ui::init(cx);
    cx.observe_new(register_pane_toolbars).detach();
    cx.set_menus([Menu::new("Zed").items([
        MenuItem::action("Open Quickly…", workspace::ToggleFileFinder::default()),
        MenuItem::action("Find in Project", workspace::DeploySearch::default()),
        MenuItem::action("Diagnostics", diagnostics::Deploy),
        MenuItem::action("Language Servers", language_tools::lsp_button::ToggleMenu),
        MenuItem::action("Outline Panel", outline_panel::ToggleFocus),
        MenuItem::separator(),
        MenuItem::action("Toggle Left Dock", workspace::ToggleLeftDock),
        MenuItem::action("Toggle Right Dock", workspace::ToggleRightDock),
        MenuItem::action("Split Right", workspace::SplitRight::default()),
    ])]);
    global_config.load_keymap(cx)?;
    Ok((state, grammar_loader))
}

fn dispatch_workspace_event(name: &str) {
    if let (Some(window), Ok(event)) = (web_sys::window(), web_sys::Event::new(name)) {
        let _ = window.dispatch_event(&event);
    }
}

fn register_pane_toolbars(
    workspace: &mut Workspace,
    window: Option<&mut Window>,
    cx: &mut Context<Workspace>,
) {
    let Some(window) = window else {
        return;
    };
    initialize_pane_toolbar(workspace, workspace.active_pane(), window, cx);
    cx.subscribe_in(&cx.entity(), window, |workspace, _, event, window, cx| {
        if let workspace::Event::PaneAdded(pane) = event {
            initialize_pane_toolbar(workspace, pane, window, cx);
        }
    })
    .detach();
}

fn initialize_pane_toolbar(
    workspace: &Workspace,
    pane: &Entity<workspace::Pane>,
    window: &mut Window,
    cx: &mut App,
) {
    let languages = workspace.project().read(cx).languages().clone();
    pane.update(cx, |pane, cx| {
        pane.toolbar().update(cx, |toolbar, cx| {
            let breadcrumbs = cx.new(|_| breadcrumbs::Breadcrumbs::new());
            let buffer_search =
                cx.new(|cx| search::BufferSearchBar::new(Some(languages), window, cx));
            let quick_actions = cx.new(|cx| {
                quick_action_bar::QuickActionBar::new(buffer_search.clone(), workspace, cx)
            });
            let project_search = cx.new(|_| search::project_search::ProjectSearchBar::new());
            let diagnostic_controls = cx.new(|_| diagnostics::ToolbarControls::new());
            toolbar.add_item(breadcrumbs, window, cx);
            toolbar.add_item(buffer_search, window, cx);
            toolbar.add_item(quick_actions, window, cx);
            toolbar.add_item(project_search, window, cx);
            toolbar.add_item(diagnostic_controls, window, cx);
            let solo_diff_toolbar = cx.new(git_ui::solo_diff_view::SoloDiffGitToolbar::new);
            toolbar.add_item(solo_diff_toolbar, window, cx);
            let commit_view_toolbar = cx.new(|_| git_ui::commit_view::CommitViewToolbar::new());
            toolbar.add_item(commit_view_toolbar, window, cx);
        });
    });
}

fn builtin_web_language_asset(language_name: &str) -> Option<&'static str> {
    match language_name {
        "Shell Script" => Some("bash"),
        "C" => Some("c"),
        "C++" => Some("cpp"),
        "CSS" => Some("css"),
        "Diff" => Some("diff"),
        "Env" => Some("env"),
        "Git Commit" => Some("gitcommit"),
        "Go" => Some("go"),
        "Go Mod" => Some("gomod"),
        "Go Work" => Some("gowork"),
        "JavaScript" => Some("javascript"),
        "JSDoc" => Some("jsdoc"),
        "JSON" => Some("json"),
        "JSONC" => Some("jsonc"),
        "Markdown" => Some("markdown"),
        "Markdown-Inline" => Some("markdown-inline"),
        "Python" => Some("python"),
        "Regex" => Some("regex"),
        "Rust" => Some("rust"),
        "TSX" => Some("tsx"),
        "TypeScript" => Some("typescript"),
        "YAML" => Some("yaml"),
        "Zed Keybind Context" => Some("zed-keybind-context"),
        _ => None,
    }
}

fn register_language(registry: &LanguageRegistry, asset: &'static str) {
    let config = grammars::load_config(asset);
    register_web_language_with_embedded_queries(registry, config, asset.to_owned());
}

fn register_web_language_with_embedded_queries(
    registry: &LanguageRegistry,
    config: LanguageConfig,
    asset: String,
) {
    registry.register_language(
        config.name.clone(),
        config.grammar.clone(),
        config.matcher.clone(),
        config.hidden,
        None,
        Arc::new(move || {
            let config = config.clone();
            let asset = asset.clone();
            async move {
                Ok(language::LoadedLanguage {
                    config,
                    queries: grammars::load_queries(&asset),
                    context_provider: None,
                    toolchain_provider: None,
                    manifest_name: None,
                })
            }
            .boxed()
        }),
    );
}

fn register_extension_language(
    registry: &LanguageRegistry,
    config: LanguageConfig,
    grammar_loader: Arc<WebGrammarLoader>,
) {
    registry.register_language(
        config.name.clone(),
        config.grammar.clone(),
        config.matcher.clone(),
        config.hidden,
        None,
        Arc::new(move || {
            let config = config.clone();
            let grammar_loader = grammar_loader.clone();
            async move {
                let queries = if config.grammar.is_some() {
                    match grammar_loader
                        .fetch_extension_queries(config.name.0.to_string())
                        .await
                    {
                        Ok(queries) => queries,
                        Err(error) => {
                            log::warn!(
                                "Failed to load extension queries for {}; continuing without Tree-sitter queries: {error:#}",
                                config.name
                            );
                            LanguageQueries::default()
                        }
                    }
                } else {
                    LanguageQueries::default()
                };
                Ok(language::LoadedLanguage {
                    config,
                    queries,
                    context_provider: None,
                    toolchain_provider: None,
                    manifest_name: None,
                })
            }
            .boxed()
        }),
    );
}

// The client matches remote capabilities by language and server name.
// The remote server owns the language server binary lifecycle.
struct RemoteLanguageServer(LanguageServerName);

impl LspAdapter for RemoteLanguageServer {
    fn name(&self) -> LanguageServerName {
        self.0.clone()
    }
}

impl LspInstaller for RemoteLanguageServer {
    type BinaryVersion = ();

    async fn fetch_latest_server_version(
        &self,
        _: &Arc<dyn LspAdapterDelegate>,
        _: bool,
        _: &mut AsyncApp,
    ) -> Result<()> {
        anyhow::bail!("Language servers run on the remote server")
    }

    fn fetch_server_binary(
        &self,
        _: (),
        _: PathBuf,
        _: &Arc<dyn LspAdapterDelegate>,
    ) -> impl Send + std::future::Future<Output = Result<LanguageServerBinary>> + use<> {
        async { anyhow::bail!("Language servers run on the remote server") }
    }

    async fn cached_server_binary(
        &self,
        _: PathBuf,
        _: &dyn LspAdapterDelegate,
    ) -> Option<LanguageServerBinary> {
        None
    }
}
