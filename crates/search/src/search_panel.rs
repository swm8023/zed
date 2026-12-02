use std::ops::Range;

use collections::{HashSet, IndexMap};
use editor::{Editor, EditorEvent, EditorSettings};
use futures::StreamExt as _;
use gpui::{Action, Entity, EventEmitter, FocusHandle, Focusable, Task, WeakEntity, uniform_list};
use project::{Project, ProjectPath, Search, search::SearchResult};
use settings::Settings as _;
use text::Point;
use ui::{IconButtonShape, LabelLike, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    DeploySearch, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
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

pub struct SearchPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    focus: FocusHandle,
    query: Entity<Editor>,
    include: Entity<Editor>,
    exclude: Entity<Editor>,
    options: SearchOptions,
    show_filters: bool,
    state: SearchState,
    files: IndexMap<ProjectPath, Vec<SearchMatch>>,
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
        let panel = cx.new(|cx| Self::new(handle, project, window, cx));
        workspace.add_panel(panel, window, cx);
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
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
        Self {
            workspace,
            project,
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

        self.state = SearchState::Searching;
        let generation = self.generation;
        let project = self.project.clone();
        self.pending_search = Some(cx.spawn(async move |panel, cx| {
            if debounce {
                cx.background_executor()
                    .timer(SEARCH_ON_TYPE_DEBOUNCE)
                    .await;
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
                                panel.files.entry(hit.path.clone()).or_default().push(hit);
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

    fn open_match(&self, hit: SearchMatch, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let task = workspace.update(cx, |workspace, cx| {
            workspace.open_path(hit.path.clone(), None, true, window, cx)
        });
        cx.spawn_in(window, async move |_, cx| {
            let item = task.await?;
            if let Some(editor) = item.downcast::<Editor>() {
                let range = hit.buffer.read_with(cx, |buffer, _| {
                    let start: Point = buffer.summary_for_anchor(&hit.anchor_range.start);
                    let end: Point = buffer.summary_for_anchor(&hit.anchor_range.end);
                    start..end
                });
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
            ProjectSearchView::open_sidebar_query(workspace, &config, window, cx)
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
                    let mut hit = hits.get(index_in_file)?.clone();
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
                    let preview = render_sidebar_match_line(&hit, cx);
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
                                Label::new(point.row.saturating_add(1).to_string())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .child(LabelLike::new().truncate().child(preview)),
                            )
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
            .child(
                v_flex()
                    .p_2()
                    .gap_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .child(Label::new("Search"))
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
                    .child(Label::new(status).size(LabelSize::Small).color(
                        if matches!(self.state, SearchState::Invalid(_)) {
                            Color::Error
                        } else {
                            Color::Muted
                        },
                    ))
                    .when(
                        !matches!(self.state, SearchState::Empty | SearchState::Invalid(_)),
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
            let view = workspace.active_item(cx).unwrap().downcast::<ProjectSearchView>().unwrap();
            let view = view.read(cx);
            assert_eq!(view.search_query_text(cx), "NEW");
            assert_eq!(view.get_matches(cx).len(), 1);
        });
    }
}
