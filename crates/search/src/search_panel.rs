use std::ops::Range;

use anyhow::Context as _;

use collections::{HashSet, IndexMap};
use editor::{Editor, EditorEvent, EditorSettings};
use futures::StreamExt as _;
use gpui::{
    Action, AsyncApp, Entity, EventEmitter, FocusHandle, Focusable, Task, WeakEntity, uniform_list,
};
use project::{
    Project, ProjectPath, Search, SearchResults, WorktreeId,
    search::{SearchQuery, SearchResult, project_search_revision},
};
use proto::ProjectSearchPreviewProgress as PreviewProgress;
use settings::Settings as _;
use text::Point;
use ui::{HighlightedLabel, IconButtonShape, LabelLike, Tooltip, prelude::*};
use util::{ResultExt as _, rel_path::RelPath};
use workspace::{
    DeploySearch, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
    item::Item,
};

use crate::{
    EXCLUDE_PLACEHOLDER, INCLUDE_PLACEHOLDER, SearchOption, SearchOptions,
    project_search::{ProjectSearchView, SEARCH_ON_TYPE_DEBOUNCE, parse_search_paths},
    search_bar::render_text_input,
    text_finder::{
        SearchMatch,
        delegate::{Delegate, render_sidebar_match_line},
    },
};

enum SearchState {
    Empty,
    Searching,
    WaitingForScan,
    Complete,
    LimitReached,
    Invalid(SharedString),
}

#[derive(Clone, Copy)]
enum ResultRow {
    File(usize),
    Match(usize, usize),
}

#[derive(Clone)]
enum SidebarMatch {
    Buffer(SearchMatch),
    Preview {
        path: ProjectPath,
        preview: proto::ProjectSearchPreview,
    },
}

pub struct SearchPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    in_editor: bool,
    replacement: Option<Entity<Editor>>,
    show_replace: bool,
    replacing: bool,
    active_query: Option<SearchQuery>,
    preview_context: Option<proto::ReadProjectSearchContextResponse>,
    pending_context: Option<Task<()>>,
    focus: FocusHandle,
    query: Entity<Editor>,
    include: Entity<Editor>,
    exclude: Entity<Editor>,
    options: SearchOptions,
    show_filters: bool,
    state: SearchState,
    files: IndexMap<ProjectPath, Vec<SidebarMatch>>,
    collapsed: HashSet<ProjectPath>,
    rows: Vec<ResultRow>,
    match_count: usize,
    generation: u64,
    pending_search: Option<Task<()>>,
}

impl SearchPanel {
    pub fn add_to_workspace(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let handle = cx.entity().downgrade();
        let project = workspace.project().clone();
        let panel = cx.new(|cx| Self::new(handle, project, false, window, cx));
        workspace.add_panel(panel, window, cx);
    }

    pub(crate) fn open_query_in_editor(
        workspace: &mut Workspace,
        config: &DeploySearch,
        reuse: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if reuse {
            let existing = workspace
                .active_pane()
                .read(cx)
                .items()
                .find_map(|item| item.downcast::<Self>());
            if let Some(existing) = existing {
                workspace.activate_item(&existing, true, true, window, cx);
                existing.update(cx, |search, cx| search.apply_config(config, window, cx));
                return;
            }
        }
        let handle = cx.weak_entity();
        let project = workspace.project().clone();
        let search = cx.new(|cx| Self::new(handle, project, true, window, cx));
        workspace.add_item_to_active_pane(Box::new(search.clone()), None, true, window, cx);
        search.update(cx, |search, cx| search.apply_config(config, window, cx));
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        in_editor: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut input = |placeholder| {
            let editor = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(placeholder, window, cx);
                editor.set_use_autoclose(false);
                editor
            });
            cx.subscribe(&editor, |this, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::Edited { .. }) {
                    this.search(true, cx);
                }
            })
            .detach();
            editor
        };
        let query = input("Search all files…");
        let include = input(INCLUDE_PLACEHOLDER);
        let exclude = input(EXCLUDE_PLACEHOLDER);
        let replacement = in_editor.then(|| {
            cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text(crate::REPLACE_PLACEHOLDER, window, cx);
                editor
            })
        });
        Self {
            workspace,
            project,
            in_editor,
            replacement,
            show_replace: false,
            replacing: false,
            active_query: None,
            preview_context: None,
            pending_context: None,
            focus: cx.focus_handle(),
            query,
            include,
            exclude,
            options: SearchOptions::from_settings(&EditorSettings::get_global(cx).search),
            show_filters: false,
            state: SearchState::Empty,
            files: IndexMap::default(),
            collapsed: HashSet::default(),
            rows: Vec::new(),
            match_count: 0,
            generation: 0,
            pending_search: None,
        }
    }

    pub(crate) fn apply_config(
        &mut self,
        config: &DeploySearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for (editor, text) in [
            (&self.query, &config.query),
            (&self.include, &config.included_files),
            (&self.exclude, &config.excluded_files),
        ] {
            if let Some(text) = text {
                editor.update(cx, |editor, cx| editor.set_text(text.as_str(), window, cx));
            }
        }
        self.show_replace |= config.replace_enabled;
        self.show_filters |= config.included_files.is_some() || config.excluded_files.is_some();
        let mut options_changed = false;
        for (option, enabled) in [
            (SearchOptions::CASE_SENSITIVE, config.case_sensitive),
            (SearchOptions::WHOLE_WORD, config.whole_word),
            (SearchOptions::REGEX, config.regex),
            (SearchOptions::INCLUDE_IGNORED, config.include_ignored),
        ] {
            if let Some(enabled) = enabled {
                options_changed |= self.options.contains(option) != enabled;
                self.options.set(option, enabled);
            }
        }
        if options_changed
            || config.query.is_some()
            || config.included_files.is_some()
            || config.excluded_files.is_some()
        {
            self.search(true, cx);
        }
        self.query.focus_handle(cx).focus(window, cx);
    }

    fn search(&mut self, debounce: bool, cx: &mut Context<Self>) {
        self.pending_search = None;
        self.pending_context = None;
        self.preview_context = None;
        self.active_query = None;
        self.generation += 1;
        self.files.clear();
        self.rows.clear();
        self.match_count = 0;
        cx.notify();

        let trigger = self.query.read(cx).text(cx);
        if trigger.is_empty() {
            self.state = SearchState::Empty;
            return;
        }

        let project = self.project.read(cx);
        let path_style = project.path_style(cx);
        let match_full_paths = project.visible_worktrees(cx).count() > 1;
        let path_matcher =
            |editor: &Entity<Editor>| parse_search_paths(&editor.read(cx).text(cx), path_style);
        let query = (|| {
            self.options.build_query(
                trigger,
                path_matcher(&self.include)?,
                path_matcher(&self.exclude)?,
                match_full_paths,
                None,
            )
        })();
        let query = match query {
            Ok(query) => query,
            Err(error) => {
                self.state = SearchState::Invalid(error.to_string().into());
                return;
            }
        };

        self.active_query = Some(query.clone());
        self.state = SearchState::Searching;
        let generation = self.generation;
        let project = self.project.clone();
        self.pending_search = Some(cx.spawn(async move |panel, cx| {
            if debounce {
                cx.background_executor()
                    .timer(SEARCH_ON_TYPE_DEBOUNCE)
                    .await;
            }
            if cfg!(target_family = "wasm")
                && let Some(search) = project.read_with(cx, |project, cx| {
                    project.search_previews_on_host(&query, cx)
                })
            {
                Self::consume_previews(panel, search, generation, cx).await;
                return;
            }
            let search = project.update(cx, |project, cx| project.search(query, cx));
            let mut results = std::pin::pin!(search.rx.clone().ready_chunks(64));
            let mut count = 0;
            let mut limited = false;
            while let Some(batch) = results.next().await {
                let mut activity = SearchState::Searching;
                let mut matches = Vec::new();
                for result in batch {
                    match result {
                        SearchResult::Buffer { buffer, ranges } => {
                            let allowed = ranges
                                .len()
                                .min(Search::MAX_SEARCH_RESULT_RANGES.saturating_sub(count));
                            let hits =
                                Delegate::process_search_result(&buffer, &ranges[..allowed], cx);
                            count += hits.len();
                            matches.extend(hits);
                            limited |= allowed < ranges.len();
                        }
                        SearchResult::LimitReached => limited = true,
                        SearchResult::WaitingForScan => activity = SearchState::WaitingForScan,
                        SearchResult::Searching => activity = SearchState::Searching,
                    }
                }
                let applied = panel
                    .update(cx, |panel, cx| {
                        if panel.generation != generation {
                            return false;
                        }
                        panel.match_count = count;
                        panel.state = activity;
                        if !matches.is_empty() {
                            for hit in matches {
                                panel
                                    .files
                                    .entry(hit.path.clone())
                                    .or_default()
                                    .push(SidebarMatch::Buffer(hit));
                            }
                            panel.rebuild_rows();
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !applied || limited {
                    break;
                }
                smol::future::yield_now().await;
            }
            panel
                .update(cx, |panel, cx| {
                    if panel.generation == generation {
                        panel.state = if limited {
                            SearchState::LimitReached
                        } else {
                            SearchState::Complete
                        };
                        cx.notify();
                    }
                })
                .log_err();
        }));
    }

    async fn consume_previews(
        panel: WeakEntity<Self>,
        search: SearchResults<anyhow::Result<proto::ProjectSearchPreviewBatch>>,
        generation: u64,
        cx: &mut AsyncApp,
    ) {
        let mut final_state = SearchState::Complete;
        while let Ok(batch) = search.rx.recv().await {
            let batch = match batch {
                Ok(batch) => batch,
                Err(error) => {
                    final_state = SearchState::Invalid(error.to_string().into());
                    break;
                }
            };
            let progress = PreviewProgress::try_from(batch.progress).unwrap_or_default();
            let applied = panel
                .update(cx, |panel, cx| {
                    if panel.generation != generation {
                        return false;
                    }
                    panel.state = match progress {
                        PreviewProgress::Searching => SearchState::Searching,
                        PreviewProgress::WaitingForScan => SearchState::WaitingForScan,
                        PreviewProgress::LimitReached => SearchState::LimitReached,
                    };
                    for mut preview in batch.hits {
                        if let Some(path) = preview.path.take()
                            && let Ok(relative_path) = RelPath::from_unix_str(&path.path)
                        {
                            let path = ProjectPath {
                                worktree_id: WorktreeId::from_proto(path.worktree_id),
                                path: relative_path.into(),
                            };
                            panel
                                .files
                                .entry(path.clone())
                                .or_default()
                                .push(SidebarMatch::Preview { path, preview });
                            panel.match_count += 1;
                        }
                    }
                    panel.rebuild_rows();
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !applied {
                return;
            }
            if progress == PreviewProgress::LimitReached {
                final_state = SearchState::LimitReached;
                break;
            }
        }
        panel
            .update(cx, |panel, cx| {
                if panel.generation == generation {
                    panel.state = final_state;
                    cx.notify();
                }
            })
            .log_err();
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        for (file_index, (path, hits)) in self.files.iter().enumerate() {
            self.rows.push(ResultRow::File(file_index));
            if !self.collapsed.contains(path) {
                self.rows
                    .extend((0..hits.len()).map(|index| ResultRow::Match(file_index, index)));
            }
        }
    }

    fn open_match(&self, hit: SidebarMatch, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let path = match &hit {
            SidebarMatch::Buffer(hit) => hit.path.clone(),
            SidebarMatch::Preview { path, .. } => path.clone(),
        };
        let task = workspace.update(cx, |workspace, cx| {
            workspace.open_path(path, None, true, window, cx)
        });
        cx.spawn_in(window, async move |panel, cx| {
            let item = task.await?;
            if let Some(editor) = item.downcast::<Editor>() {
                let range = match hit {
                    SidebarMatch::Buffer(hit) => hit.buffer.read_with(cx, |buffer, _| {
                        let start: Point = buffer.summary_for_anchor(&hit.anchor_range.start);
                        let end: Point = buffer.summary_for_anchor(&hit.anchor_range.end);
                        start..end
                    }),
                    SidebarMatch::Preview { preview, .. } => {
                        let snapshot = editor
                            .read_with(cx, |editor, cx| {
                                let buffer = editor.buffer().read(cx).as_singleton()?;
                                Some(buffer.read(cx).snapshot())
                            })
                            .context("Missing search result buffer")?;
                        let revision = cx
                            .background_spawn(async move { project_search_revision(&snapshot) })
                            .await;
                        if revision.as_slice() != preview.revision {
                            panel.update(cx, |panel, cx| panel.search(false, cx)).ok();
                            workspace.update(cx, |workspace, cx| {
                                workspace.show_error(
                                    "The file changed. Search results are refreshing.",
                                    cx,
                                );
                            });
                            return Ok(());
                        }
                        Point::new(preview.row, preview.column)
                            ..Point::new(preview.end_row, preview.end_column)
                    }
                };
                editor.update_in(cx, |editor, window, cx| {
                    editor.go_to_singleton_buffer_point(range.start, window, cx);
                    editor.change_selections(Default::default(), window, cx, |selection| {
                        selection.select_ranges([range]);
                    });
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn show_preview_context(&mut self, hit: SidebarMatch, cx: &mut Context<Self>) {
        let SidebarMatch::Preview { path, preview } = hit else {
            return;
        };
        let result = self.project.read(cx).read_project_search_context_on_host(
            proto::ReadProjectSearchContext {
                path: Some(path.to_proto()),
                revision: preview.revision,
                row: preview.row,
                column: preview.column,
                ..Default::default()
            },
            cx,
        );
        self.preview_context = None;
        self.pending_context = Some(cx.spawn(async move |panel, cx| {
            let context = result.await;
            panel
                .update(cx, |panel, cx| {
                    match context {
                        Ok(context) => panel.preview_context = Some(context),
                        Err(error) => {
                            if let Some(workspace) = panel.workspace.upgrade() {
                                workspace.update(cx, |workspace, cx| {
                                    workspace.show_error(error.to_string(), cx)
                                });
                            }
                        }
                    }
                    cx.notify();
                })
                .ok();
        }));
        cx.notify();
    }

    fn replace_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.replacing || !matches!(self.state, SearchState::Complete) || self.match_count == 0 {
            return;
        }
        let Some((query, replacement)) = self.active_query.as_ref().zip(self.replacement.as_ref())
        else {
            return;
        };
        let mut files = Vec::new();
        for (path, hits) in &self.files {
            let mut selected = hits
                .iter()
                .filter_map(|hit| match hit {
                    SidebarMatch::Preview { preview, .. } => Some(preview),
                    SidebarMatch::Buffer(_) => None,
                })
                .peekable();
            let Some(revision) = selected.peek().map(|hit| hit.revision.clone()) else {
                continue;
            };
            files.push(proto::ProjectSearchReplacement {
                path: Some(path.to_proto()),
                revision,
                ranges: selected
                    .map(|preview| proto::ProjectSearchRange {
                        row: preview.row,
                        column: preview.column,
                        end_row: preview.end_row,
                        end_column: preview.end_column,
                    })
                    .collect(),
            });
        }
        if files.is_empty() {
            return;
        }
        let replacement = replacement.read(cx).text(cx);
        let source = self.query.downgrade();
        let workspace = self.workspace.clone();
        let task = self.project.update(cx, |project, cx| {
            project.replace_project_search_matches_on_host(query, replacement, files, cx)
        });
        self.replacing = true;
        cx.notify();
        cx.spawn_in(window, async move |panel, cx| {
            let result = task.await;
            panel
                .update(cx, |panel, cx| {
                    panel.replacing = false;
                    panel.search(false, cx);
                })
                .ok();
            match result {
                Ok(transaction) => {
                    Editor::open_project_transaction(
                        &source,
                        workspace,
                        transaction,
                        "Search Replacements".to_string(),
                        cx,
                    )
                    .await?;
                }
                Err(error) => {
                    workspace
                        .update(cx, |workspace, cx| {
                            workspace.show_error(error.to_string(), cx);
                        })
                        .ok();
                }
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }

    fn open_in_editor(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let config = DeploySearch {
            query: Some(self.query.read(cx).text(cx)),
            included_files: Some(self.include.read(cx).text(cx))
                .filter(|text| self.show_filters || !text.is_empty()),
            excluded_files: Some(self.exclude.read(cx).text(cx))
                .filter(|text| self.show_filters || !text.is_empty()),
            case_sensitive: Some(self.options.contains(SearchOptions::CASE_SENSITIVE)),
            whole_word: Some(self.options.contains(SearchOptions::WHOLE_WORD)),
            regex: Some(self.options.contains(SearchOptions::REGEX)),
            include_ignored: Some(self.options.contains(SearchOptions::INCLUDE_IGNORED)),
            ..Default::default()
        };
        workspace.update(cx, |workspace, cx| {
            if cfg!(target_family = "wasm") && self.project.read(cx).remote_client().is_some() {
                Self::open_query_in_editor(workspace, &config, false, window, cx);
            } else {
                ProjectSearchView::open_sidebar_query(workspace, &config, window, cx);
            }
        });
    }

    fn render_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        range
            .filter_map(|index| match *self.rows.get(index)? {
                ResultRow::File(file) => {
                    let (path, hits) = self.files.get_index(file)?;
                    let expanded = !self.collapsed.contains(path);
                    let name = path
                        .path
                        .as_unix_str()
                        .rsplit('/')
                        .next()
                        .unwrap_or_default();
                    let full_path = self
                        .project
                        .read(cx)
                        .short_full_path_for_project_path(path, cx)
                        .unwrap_or_else(|| path.path.as_unix_str().to_owned());
                    let parent = full_path
                        .rsplit_once(['/', '\\'])
                        .map_or("", |(parent, _)| parent)
                        .to_owned();
                    let path = path.clone();
                    Some(
                        h_flex()
                            .id(("search-file", index))
                            .px_2()
                            .h_6()
                            .gap_1()
                            .hover(|row| row.bg(cx.theme().colors().element_hover))
                            .tab_index(0isize)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.collapsed.remove(&path) {
                                    this.collapsed.insert(path.clone());
                                }
                                this.rebuild_rows();
                                cx.notify();
                            }))
                            .child(
                                Icon::new(if expanded {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(IconSize::Small),
                            )
                            .child(Label::new(name.to_owned()).single_line())
                            .child(
                                div().flex_1().min_w_0().overflow_hidden().child(
                                    Label::new(parent)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate(),
                                ),
                            )
                            .child(
                                Label::new(hits.len().to_string())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .into_any_element(),
                    )
                }
                ResultRow::Match(file, index_in_file) => {
                    let (_, hits) = self.files.get_index(file)?;
                    let hit = hits.get(index_in_file)?.clone();
                    let (row, preview) = match &hit {
                        SidebarMatch::Buffer(hit) => {
                            let mut hit = hit.clone();
                            let buffer = hit.buffer.read(cx);
                            if !buffer.can_resolve(&hit.anchor_range.start)
                                || !buffer.can_resolve(&hit.anchor_range.end)
                            {
                                return Some(div().h_6().into_any_element());
                            }
                            hit.range = buffer.summary_for_anchor::<usize>(&hit.anchor_range.start)
                                ..buffer.summary_for_anchor::<usize>(&hit.anchor_range.end);
                            let point = buffer.offset_to_point(hit.range.start);
                            hit.match_start_byte_column = point.column;
                            hit.line_number = point.row + 1;
                            (
                                point.row,
                                render_sidebar_match_line(&hit, cx).into_any_element(),
                            )
                        }
                        SidebarMatch::Preview { preview, .. } => {
                            let highlighted_positions = preview
                                .line
                                .char_indices()
                                .filter(|(byte, _)| {
                                    (preview.highlight_start as usize
                                        ..preview.highlight_end as usize)
                                        .contains(byte)
                                })
                                .map(|(byte, _)| byte)
                                .collect();
                            (
                                preview.row,
                                HighlightedLabel::new(preview.line.clone(), highlighted_positions)
                                    .into_any_element(),
                            )
                        }
                    };
                    let context_hit = hit.clone();
                    Some(
                        h_flex()
                            .id(("search-hit", index))
                            .pl_7()
                            .pr_2()
                            .h_6()
                            .gap_2()
                            .hover(|row| row.bg(cx.theme().colors().element_hover))
                            .tab_index(0isize)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_match(hit.clone(), window, cx)
                            }))
                            .child(
                                Label::new(row.saturating_add(1).to_string())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .child(LabelLike::new().truncate().child(preview)),
                            )
                            .when(self.in_editor, |row| {
                                row.child(
                                    IconButton::new(
                                        ("search-hit-context", index),
                                        IconName::Ellipsis,
                                    )
                                    .aria_label("Show Match Context")
                                    .tooltip(Tooltip::text("Show Match Context"))
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.show_preview_context(context_hit.clone(), cx);
                                        },
                                    )),
                                )
                            })
                            .into_any_element(),
                    )
                }
            })
            .collect()
    }
}

impl Render for SearchPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let status = match &self.state {
            SearchState::Empty => SharedString::from("Search across files in the workspace"),
            SearchState::Invalid(message) => message.clone(),
            SearchState::WaitingForScan => SharedString::from("Waiting for workspace scan…"),
            SearchState::Searching if self.match_count == 0 => SharedString::from("Searching…"),
            SearchState::Complete if self.match_count == 0 => {
                SharedString::from("No results found")
            }
            state => {
                let suffix = match state {
                    SearchState::Searching => " · Searching…",
                    SearchState::LimitReached => " · Result limit reached",
                    _ => "",
                };
                let matches = self.match_count;
                let files = self.files.len();
                let match_label = if matches == 1 { "result" } else { "results" };
                let file_label = if files == 1 { "file" } else { "files" };
                format!("{matches} {match_label} in {files} {file_label}{suffix}").into()
            }
        };
        let border = cx.theme().colors().border;
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .key_context("SearchPanel")
            .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| this.search(false, cx)))
            .on_action(
                cx.listener(|this, _: &crate::ReplaceAll, window, cx| this.replace_all(window, cx)),
            )
            .child(
                v_flex()
                    .p_2()
                    .gap_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .child(Label::new("Search"))
                            .when(self.in_editor, |header| {
                                header.child(
                                    IconButton::new("toggle-replace", IconName::Replace)
                                        .aria_label("Replace")
                                        .toggle_state(self.show_replace)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_replace = !this.show_replace;
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                IconButton::new("search-details", IconName::Ellipsis)
                                    .aria_label("Search Details")
                                    .toggle_state(self.show_filters)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_filters = !this.show_filters;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .min_h_8()
                            .rounded_md()
                            .border_1()
                            .border_color(border)
                            .px_1()
                            .child(div().flex_1().min_w_0().child(render_text_input(
                                &self.query,
                                None,
                                cx,
                            )))
                            .children(
                                [
                                    SearchOption::CaseSensitive,
                                    SearchOption::WholeWord,
                                    SearchOption::Regex,
                                ]
                                .map(|option| {
                                    let flag = option.as_options();
                                    IconButton::new(option.label(), option.icon())
                                        .shape(IconButtonShape::Square)
                                        .icon_size(IconSize::Small)
                                        .toggle_state(self.options.contains(flag))
                                        .aria_label(option.label())
                                        .tooltip(Tooltip::text(option.label()))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.options.toggle(flag);
                                            this.search(true, cx);
                                            this.query.focus_handle(cx).focus(window, cx);
                                        }))
                                }),
                            ),
                    )
                    .when(self.show_filters, |panel| {
                        panel.children([&self.include, &self.exclude].map(|editor| {
                            div()
                                .min_h_8()
                                .rounded_md()
                                .border_1()
                                .border_color(border)
                                .px_1()
                                .child(render_text_input(editor, None, cx))
                        }))
                    })
                    .when_some(
                        self.replacement.as_ref().filter(|_| self.show_replace),
                        |panel, input| {
                            panel.child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .border_1()
                                            .border_color(border)
                                            .rounded_md()
                                            .px_1()
                                            .child(render_text_input(input, None, cx)),
                                    )
                                    .child(
                                        Button::new("replace-project-matches", "Replace All")
                                            .disabled(
                                                self.replacing
                                                    || !matches!(self.state, SearchState::Complete)
                                                    || self.match_count == 0,
                                            )
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.replace_all(window, cx)
                                            })),
                                    ),
                            )
                        },
                    )
                    .child(Label::new(status).size(LabelSize::Small).color(
                        if matches!(self.state, SearchState::Invalid(_)) {
                            Color::Error
                        } else {
                            Color::Muted
                        },
                    ))
                    .when(
                        !self.in_editor
                            && !matches!(self.state, SearchState::Empty | SearchState::Invalid(_)),
                        |panel| {
                            panel.child(
                                Button::new("open-search-in-editor", "Open in Editor").on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.open_in_editor(window, cx)
                                    }),
                                ),
                            )
                        },
                    ),
            )
            .when_some(self.preview_context.as_ref(), |panel, context| {
                panel.child(
                    v_flex()
                        .border_t_1()
                        .border_color(border)
                        .p_2()
                        .child(
                            h_flex()
                                .justify_between()
                                .child(Label::new("Match Context"))
                                .child(
                                    IconButton::new("close-match-context", IconName::Close)
                                        .aria_label("Close Match Context")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.preview_context = None;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .children(context.lines.iter().enumerate().map(|(index, line)| {
                            Label::new(format!("{}  {line}", context.start_row + index as u32 + 1))
                                .single_line()
                                .truncate()
                        })),
                )
            })
            .when(!self.rows.is_empty(), |panel| {
                panel.child(
                    uniform_list(
                        "search-results",
                        self.rows.len(),
                        cx.processor(|this, range, _, cx| this.render_rows(range, cx)),
                    )
                    .flex_1(),
                )
            })
    }
}

impl Focusable for SearchPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<PanelEvent> for SearchPanel {}

impl Item for SearchPanel {
    type Event = PanelEvent;

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        let query = self.query.read(cx).text(cx);
        if query.is_empty() {
            "Project Search".into()
        } else {
            format!("Search: {}", query.chars().take(80).collect::<String>()).into()
        }
    }

    fn include_in_nav_history() -> bool {
        false
    }
}

impl Panel for SearchPanel {
    fn persistent_name() -> &'static str {
        "Search Panel"
    }
    fn panel_key() -> &'static str {
        "SearchPanel"
    }
    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        self.query.focus_handle(cx)
    }
    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Left
    }
    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Left
    }
    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(240.)
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::MagnifyingGlass)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Search")
    }
    fn activity_bar_entry(&self, _: &App) -> Option<(IconName, &'static str)> {
        Some((IconName::MagnifyingGlass, "Search"))
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(DeploySearch::default())
    }
    fn activation_priority(&self) -> u32 {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use project::FakeFs;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;
    use workspace::MultiWorkspace;

    #[gpui::test]
    async fn sidebar_keeps_scoped_results_and_discards_the_previous_query(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            json!({
                "first": { "same.txt": "OLD\nNEW new NEWER\n" },
                "second": { "same.txt": "OLD\nNEW\n" }
            }),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            SearchPanel::add_to_workspace(workspace, window, cx);
            workspace.focus_panel::<SearchPanel>(window, cx).unwrap()
        });
        panel.update_in(cx, |panel, window, cx| {
            panel.apply_config(
                &DeploySearch {
                    query: Some("OLD".into()),
                    ..Default::default()
                },
                window,
                cx,
            );
            panel.apply_config(
                &DeploySearch {
                    query: Some("NEW".into()),
                    case_sensitive: Some(true),
                    whole_word: Some(true),
                    ..Default::default()
                },
                window,
                cx,
            );
        });
        cx.executor().advance_clock(SEARCH_ON_TYPE_DEBOUNCE);
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.files.len(), 2);
            assert_eq!(panel.match_count, 2);
            assert!(
                panel
                    .files
                    .values()
                    .flatten()
                    .all(|hit| hit.line_number == 2)
            );
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.apply_config(
                &DeploySearch {
                    included_files: Some("first/**".into()),
                    ..Default::default()
                },
                window,
                cx,
            );
        });
        cx.executor().advance_clock(SEARCH_ON_TYPE_DEBOUNCE);
        cx.run_until_parked();
        panel.update(cx, |panel, cx| {
            assert_eq!(panel.match_count, 1);
            let (path, _) = panel.files.first().unwrap();
            assert_eq!(path.path.as_unix_str(), "first/same.txt");
            panel.collapsed.insert(path.clone());
            panel.rebuild_rows();
            cx.notify();
        });

        workspace.update_in(cx, |workspace, window, cx| {
            workspace.close_panel::<SearchPanel>(window, cx);
            assert_eq!(
                workspace.focus_panel::<SearchPanel>(window, cx),
                Some(panel.clone())
            );
        });
        panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.query.read(cx).text(cx), "NEW");
            assert_eq!(panel.match_count, 1);
            assert!(matches!(panel.rows.as_slice(), [ResultRow::File(_)]));
        });
        panel.update_in(cx, |panel, window, cx| {
            let hit = panel.files.first().unwrap().1[0].clone();
            panel.open_match(hit, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let item = workspace.active_item(cx).unwrap();
            assert_eq!(
                item.project_path(cx).unwrap().path.as_unix_str(),
                "first/same.txt"
            );
        });

        panel.update_in(cx, |panel, window, cx| panel.open_in_editor(window, cx));
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let view = workspace
                .active_item(cx)
                .unwrap()
                .downcast::<ProjectSearchView>()
                .unwrap();
            let view = view.read(cx);
            assert_eq!(view.search_query_text(cx), "NEW");
            assert_eq!(view.get_matches(cx).len(), 1);
        });
    }
}
