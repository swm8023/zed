use std::path::PathBuf;

use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    Render, SharedString, Task, WeakEntity, Window,
};
use project::{Project, ProjectPath};
use ui::{Button, Clickable, Label, ParentElement, Styled as _, v_flex};
use util::ResultExt as _;

use crate::{Item, SerializableItemRegistry, SerializedItem, Workspace, WorkspaceId};

pub(crate) struct DeferredItem {
    pub(crate) record: SerializedItem,
    project: Entity<Project>,
    path: ProjectPath,
    absolute_path: PathBuf,
    workspace: WeakEntity<Workspace>,
    workspace_id: WorkspaceId,
    focus: FocusHandle,
    loading: Option<Task<()>>,
    error: Option<SharedString>,
}

impl DeferredItem {
    pub(crate) fn new(
        record: SerializedItem,
        project: Entity<Project>,
        path: ProjectPath,
        absolute_path: PathBuf,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            record,
            project,
            path,
            absolute_path,
            workspace,
            workspace_id,
            focus: cx.focus_handle(),
            loading: None,
            error: None,
        }
    }

    fn start_loading(&mut self, window: &Window, cx: &mut Context<Self>) {
        let project = self.project.clone();
        let workspace = self.workspace.clone();
        let workspace_id = self.workspace_id;
        let record = self.record.clone();
        let deferred_id = cx.entity_id();
        self.loading = Some(cx.spawn_in(window, async move |deferred, cx| {
            let result = async {
                let pane = workspace
                    .read_with(cx, |workspace, _| workspace.pane_for_item_id(deferred_id))?
                    .ok_or_else(|| anyhow::anyhow!("The restored tab is no longer open"))?;
                let item = pane
                    .update_in(cx, |_, window, cx| {
                        SerializableItemRegistry::deserialize(
                            &record.kind,
                            project,
                            workspace.clone(),
                            workspace_id,
                            record.item_id,
                            window,
                            cx,
                        )
                    })?
                    .await?;
                if let Some(pane) = workspace
                    .read_with(cx, |workspace, _| workspace.pane_for_item_id(deferred_id))?
                {
                    pane.update_in(cx, |pane, window, cx| {
                        pane.replace_deferred_item(deferred_id, item, window, cx);
                    })?;
                }
                anyhow::Ok(())
            }
            .await;
            if let Err(error) = result {
                deferred
                    .update(cx, |deferred, cx| {
                        deferred.loading = None;
                        deferred.error = Some(error.to_string().into());
                        cx.notify();
                    })
                    .log_err();
            }
        }));
    }
}

impl Render for DeferredItem {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.loading.is_none() && self.error.is_none() {
            self.start_loading(window, cx);
        }
        let content = v_flex()
            .size_full()
            .justify_center()
            .items_center()
            .gap_2()
            .track_focus(&self.focus);
        if let Some(error) = &self.error {
            content.child(Label::new(error.clone())).child(
                Button::new("retry-tab-load", "Retry").on_click(cx.listener(
                    |this, _, window, cx| {
                        this.error = None;
                        this.start_loading(window, cx);
                        cx.notify();
                    },
                )),
            )
        } else {
            content.child(Label::new("Loading file…"))
        }
    }
}

impl Focusable for DeferredItem {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for DeferredItem {}

impl Item for DeferredItem {
    type Event = ();

    fn tab_content_text(&self, detail: usize, cx: &App) -> SharedString {
        let project = self.project.read(cx);
        if let Some(path) = self.path.path.last_n_components(detail.saturating_add(1)) {
            return path.display(project.path_style(cx)).into_owned().into();
        }

        if let Some(worktree) = project.worktree_for_id(self.path.worktree_id, cx) {
            return worktree
                .read(cx)
                .full_path(&self.path.path)
                .to_string_lossy()
                .into_owned()
                .into();
        }

        self.absolute_path.to_string_lossy().into_owned().into()
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(self.absolute_path.to_string_lossy().into_owned().into())
    }

    fn active_project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.path.clone())
    }
}
