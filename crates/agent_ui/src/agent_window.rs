use std::{
    cell::{Cell, OnceCell},
    ops::{Deref, DerefMut},
    rc::Rc,
};

use anyhow::Result;
use gpui::{
    AnyView, AnyWindowHandle, App, AppContext, AsyncApp, Context, Entity, EntityId, Focusable,
    Global, GpuiBorrow, Reservation, Task, VisualContext, WeakEntity, Window, WindowBounds,
    WindowHandle, prelude::*, size,
};
use platform_title_bar::PlatformTitleBar;
use ui::{Tooltip, prelude::*};
use util::ResultExt;
use workspace::{Workspace, WorkspaceStore, dock::Panel};

use crate::{AgentPanel, OpenAgentInNewWindow, ReturnAgentToDock};

#[derive(Clone)]
pub struct AgentUiHost(Rc<AgentUiHostState>);

struct AgentUiHostState {
    workspace: WeakEntity<Workspace>,
    workspace_store: OnceCell<Entity<WorkspaceStore>>,
    editor_window: Cell<AnyWindowHandle>,
    detached: Cell<Option<WindowHandle<AgentWindow>>>,
}

impl AgentUiHost {
    pub(crate) fn new(workspace: &Workspace, window: &Window) -> Self {
        let workspace_store = OnceCell::new();
        let _ = workspace_store.set(workspace.app_state().workspace_store.clone());
        Self(Rc::new(AgentUiHostState {
            workspace: workspace.weak_handle(),
            workspace_store,
            editor_window: Cell::new(window.window_handle()),
            detached: Cell::new(None),
        }))
    }

    pub(crate) fn for_workspace(
        workspace: WeakEntity<Workspace>,
        window: &Window,
        _cx: &App,
    ) -> Self {
        Self(Rc::new(AgentUiHostState {
            workspace,
            workspace_store: OnceCell::new(),
            editor_window: Cell::new(window.window_handle()),
            detached: Cell::new(None),
        }))
    }

    pub fn workspace(&self) -> &WeakEntity<Workspace> {
        &self.0.workspace
    }

    pub fn editor_window(&self, cx: &App) -> AnyWindowHandle {
        let cached = self.0.editor_window.get();
        if cx.contains_window(cached) {
            return cached;
        }
        let workspace_store = self.0.workspace_store.get().cloned().or_else(|| {
            let store = self
                .0
                .workspace
                .upgrade()?
                .read(cx)
                .app_state()
                .workspace_store
                .clone();
            let _ = self.0.workspace_store.set(store.clone());
            Some(store)
        });
        let resolved = workspace_store
            .as_ref()
            .and_then(|store| {
                store
                    .read(cx)
                    .workspaces_with_windows()
                    .find_map(|(window, workspace)| {
                        (workspace == &self.0.workspace).then_some(window)
                    })
            })
            .unwrap_or(cached);
        self.0.editor_window.set(resolved);
        resolved
    }

    pub fn window(&self, cx: &App) -> AnyWindowHandle {
        self.detached_window()
            .map(Into::into)
            .unwrap_or_else(|| self.editor_window(cx))
    }

    pub fn detached_window(&self) -> Option<WindowHandle<AgentWindow>> {
        self.0.detached.get()
    }

    pub(crate) fn set_detached_window(&self, window: Option<WindowHandle<AgentWindow>>) {
        self.0.detached.set(window);
    }

    pub(crate) fn subscribe_in<T: 'static, E: 'static, V: gpui::EventEmitter<E> + 'static>(
        &self,
        cx: &mut Context<T>,
        emitter: &Entity<V>,
        _window: &Window,
        mut callback: impl FnMut(&mut T, &Entity<V>, &E, &mut Window, &mut Context<T>) + 'static,
    ) -> gpui::Subscription {
        let entity = cx.weak_entity();
        let host = self.clone();
        App::subscribe_while(cx, emitter, move |emitter, event, cx| {
            let Some(entity) = entity.upgrade() else {
                return false;
            };
            host.window(cx)
                .update(cx, |_, window, cx| {
                    entity.update(cx, |entity, cx| {
                        callback(entity, &emitter, event, window, cx)
                    });
                })
                .ok();
            true
        })
    }

    pub(crate) fn observe_in<T: 'static, V: 'static>(
        &self,
        cx: &mut Context<T>,
        observed: &Entity<V>,
        _window: &Window,
        mut callback: impl FnMut(&mut T, Entity<V>, &mut Window, &mut Context<T>) + 'static,
    ) -> gpui::Subscription {
        let entity = cx.weak_entity();
        let host = self.clone();
        App::observe_while(cx, observed, move |observed, cx| {
            let Some(entity) = entity.upgrade() else {
                return false;
            };
            host.window(cx)
                .update(cx, |_, window, cx| {
                    entity.update(cx, |entity, cx| callback(entity, observed, window, cx));
                })
                .ok();
            true
        })
    }

    pub(crate) fn observe_global_in<G: Global, T: 'static>(
        &self,
        cx: &mut Context<T>,
        _window: &Window,
        mut callback: impl FnMut(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> gpui::Subscription {
        let entity = cx.weak_entity();
        let host = self.clone();
        App::observe_global_while::<G>(cx, move |cx| {
            let Some(entity) = entity.upgrade() else {
                return false;
            };
            host.window(cx)
                .update(cx, |_, window, cx| {
                    entity.update(cx, |entity, cx| callback(entity, window, cx));
                })
                .ok();
            true
        })
    }

    pub(crate) fn spawn<T: 'static, R: 'static>(
        &self,
        cx: &Context<T>,
        callback: impl AsyncFnOnce(WeakEntity<T>, &mut AgentUiAsyncContext) -> R + 'static,
    ) -> Task<R> {
        let host = self.clone();
        cx.spawn(async move |entity, cx| {
            let mut cx = AgentUiAsyncContext {
                app: cx.clone(),
                host,
            };
            callback(entity, &mut cx).await
        })
    }

    pub(crate) fn defer<T: 'static>(
        &self,
        entity: WeakEntity<T>,
        cx: &mut App,
        callback: impl FnOnce(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) {
        let host = self.clone();
        cx.defer(move |cx| {
            host.window(cx)
                .update(cx, |_, window, cx| {
                    entity
                        .update(cx, |entity, cx| callback(entity, window, cx))
                        .log_err();
                })
                .log_err();
        });
    }

    pub(crate) fn defer_to_editor<T: 'static>(
        &self,
        window: &Window,
        cx: &mut Context<T>,
        callback: impl FnOnce(&mut T, &mut Window, &mut Context<T>) + 'static,
    ) -> bool {
        let target = self.editor_window(cx);
        if target == window.window_handle() {
            return false;
        }
        let entity = cx.weak_entity();
        let workspace = self.0.workspace.clone();
        cx.defer(move |cx| {
            target
                .update(cx, |_, window, cx| {
                    window.activate_window();
                    if let Some(workspace) = workspace.upgrade() {
                        Workspace::activate_in_window(&workspace, window, cx);
                    }
                    entity
                        .update(cx, |entity, cx| callback(entity, window, cx))
                        .log_err();
                })
                .log_err();
        });
        true
    }
}

// A task can outlive the window in which it started. Resolve its host on every
// UI update so returning to the dock cannot strand an in-flight response.
#[derive(Clone)]
pub(crate) struct AgentUiAsyncContext {
    app: AsyncApp,
    host: AgentUiHost,
}

impl Deref for AgentUiAsyncContext {
    type Target = AsyncApp;
    fn deref(&self) -> &Self::Target {
        &self.app
    }
}

impl DerefMut for AgentUiAsyncContext {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.app
    }
}

impl AgentUiAsyncContext {
    pub fn update<R>(&mut self, callback: impl FnOnce(&mut Window, &mut App) -> R) -> Result<R> {
        self.app
            .update_window(self.window_handle(), |_, window, cx| callback(window, cx))
    }
}

impl AppContext for AgentUiAsyncContext {
    fn new<T: 'static>(&mut self, build: impl FnOnce(&mut Context<T>) -> T) -> Entity<T> {
        self.app.new(build)
    }
    fn reserve_entity<T: 'static>(&mut self) -> Reservation<T> {
        self.app.reserve_entity()
    }
    fn insert_entity<T: 'static>(
        &mut self,
        reservation: Reservation<T>,
        build: impl FnOnce(&mut Context<T>) -> T,
    ) -> Entity<T> {
        self.app.insert_entity(reservation, build)
    }
    fn update_entity<T: 'static, R>(
        &mut self,
        entity: &Entity<T>,
        callback: impl FnOnce(&mut T, &mut Context<T>) -> R,
    ) -> R {
        self.app.update_entity(entity, callback)
    }
    fn as_mut<'a, T: 'static>(&'a mut self, entity: &Entity<T>) -> GpuiBorrow<'a, T> {
        self.app.as_mut(entity)
    }
    fn read_entity<T: 'static, R>(
        &self,
        entity: &Entity<T>,
        callback: impl FnOnce(&T, &App) -> R,
    ) -> R {
        self.app.read_entity(entity, callback)
    }
    fn update_window<R, F>(&mut self, window: AnyWindowHandle, callback: F) -> Result<R>
    where
        F: FnOnce(AnyView, &mut Window, &mut App) -> R,
    {
        self.app.update_window(window, callback)
    }
    fn with_window<R>(
        &mut self,
        entity: EntityId,
        callback: impl FnOnce(&mut Window, &mut App) -> R,
    ) -> Option<R> {
        self.app.with_window(entity, callback)
    }
    fn read_window<T: 'static, R>(
        &self,
        window: &WindowHandle<T>,
        callback: impl FnOnce(Entity<T>, &App) -> R,
    ) -> Result<R> {
        self.app.read_window(window, callback)
    }
    fn background_spawn<R: Send + 'static>(
        &self,
        future: impl Future<Output = R> + Send + 'static,
    ) -> Task<R> {
        self.app.background_spawn(future)
    }
    fn read_global<G: Global, R>(&self, callback: impl FnOnce(&G, &App) -> R) -> R {
        self.app.read_global(callback)
    }
}

impl VisualContext for AgentUiAsyncContext {
    type Result<T> = Result<T>;
    fn window_handle(&self) -> AnyWindowHandle {
        self.app.update(|cx| self.host.window(cx))
    }
    fn update_window_entity<T: 'static, R>(
        &mut self,
        entity: &Entity<T>,
        callback: impl FnOnce(&mut T, &mut Window, &mut Context<T>) -> R,
    ) -> Result<R> {
        self.app
            .with_window(entity.entity_id(), |window, cx| {
                entity.update(cx, |entity, cx| callback(entity, window, cx))
            })
            .ok_or_else(|| anyhow::anyhow!("Entity window is closed"))
    }
    fn new_window_entity<T: 'static>(
        &mut self,
        build: impl FnOnce(&mut Window, &mut Context<T>) -> T,
    ) -> Result<Entity<T>> {
        self.update(|window, cx| cx.new(|cx| build(window, cx)))
    }
    fn replace_root_view<T: Render + 'static>(
        &mut self,
        build: impl FnOnce(&mut Window, &mut Context<T>) -> T,
    ) -> Result<Entity<T>> {
        self.update(|window, cx| window.replace_root(cx, build))
    }
    fn focus<T: Focusable + 'static>(&mut self, entity: &Entity<T>) -> Result<()> {
        self.update(|window, cx| entity.focus_handle(cx).focus(window, cx))
    }
}

pub trait AgentWindowDelegate: 'static {
    fn cycle_thread(
        &self,
        host: Entity<AgentWindow>,
        forward: bool,
        window: &mut Window,
        cx: &mut App,
    );
    fn toggle_thread_switcher(
        &self,
        host: Entity<AgentWindow>,
        select_last: bool,
        window: &mut Window,
        cx: &mut App,
    );
}

struct AgentWindowActionFallback {
    host: AgentUiHost,
}

impl gpui::WindowActionFallback for AgentWindowActionFallback {
    fn is_action_available(&self, action: &dyn gpui::Action, cx: &App) -> bool {
        self.host.workspace().upgrade().is_some_and(|workspace| {
            workspace
                .read(cx)
                .has_registered_action(action.as_any().type_id())
        })
    }

    fn dispatch_action(
        &self,
        action: &dyn gpui::Action,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        self.host.workspace().upgrade().is_some_and(|workspace| {
            workspace.update(cx, |workspace, cx| {
                workspace.dispatch_registered_action(action, window, cx)
            })
        })
    }
}

fn compute_agent_window_title(workspace: &Entity<Workspace>, cx: &App) -> SharedString {
    let worktree_name = workspace
        .read(cx)
        .project()
        .read(cx)
        .visible_worktrees(cx)
        .next()
        .map(|worktree| worktree.read(cx).root_name_str().to_string())
        .unwrap_or_else(|| "Zed".into());
    format!("Agent — {worktree_name}").into()
}

pub struct AgentWindow {
    panel: Entity<AgentPanel>,
    host: AgentUiHost,
    titlebar: Entity<PlatformTitleBar>,
    title: SharedString,
    overlay: Option<AnyView>,
    overlay_subscriptions: Vec<gpui::Subscription>,
    _owner_subscriptions: Vec<gpui::Subscription>,
    #[cfg(test)]
    render_count: Cell<usize>,
}

impl AgentWindow {
    pub fn workspace(&self) -> &WeakEntity<Workspace> {
        self.host.workspace()
    }

    pub fn overlay(&self) -> Option<AnyView> {
        self.overlay.clone()
    }

    pub fn set_overlay(
        &mut self,
        overlay: Option<AnyView>,
        subscriptions: Vec<gpui::Subscription>,
        cx: &mut Context<Self>,
    ) {
        self.overlay = overlay;
        self.overlay_subscriptions = subscriptions;
        cx.notify();
    }

    pub(crate) fn open(panel: Entity<AgentPanel>, window: &mut Window, cx: &mut App) -> Result<()> {
        let host = panel.read(cx).ui_host().clone();
        if let Some(detached) = host.detached_window() {
            if gpui::AnyWindowHandle::from(detached) == window.window_handle() {
                window.activate_window();
            } else {
                detached.update(cx, |_, window, _| window.activate_window())?;
            }
            return Ok(());
        }
        let workspace = host
            .workspace()
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("Agent workspace is closed"))?;
        let source_panel_focused = panel.focus_handle(cx).contains_focused(window, cx);
        let build_window_options = workspace.read(cx).app_state().build_window_options;
        let mut options = build_window_options(None, cx);
        options.tabbing_identifier = None;
        options.display_id = window.display(cx).map(|display| display.id());
        options.window_bounds = Some(WindowBounds::Windowed(gpui::Bounds::centered(
            options.display_id,
            size(px(720.), px(800.)),
            cx,
        )));
        options.show = true;
        let initial_title = compute_agent_window_title(&workspace, cx);
        let project = workspace.read(cx).project().clone();
        let weak_workspace = workspace.downgrade();
        let detached = cx.open_window(options, |window, cx| {
            window.set_action_fallback(Some(Rc::new(AgentWindowActionFallback {
                host: host.clone(),
            })));
            cx.new(|cx| {
                let titlebar = cx.new(|cx| PlatformTitleBar::new("agent-window-titlebar", cx));
                cx.observe_global_in::<settings::SettingsStore>(window, |_, window, cx| {
                    window.set_background_appearance(cx.theme().window_background_appearance());
                    cx.notify();
                })
                .detach();
                let title_subscription = cx.subscribe_in(
                    &project,
                    window,
                    move |this: &mut Self, _, event: &project::Event, window, cx| {
                        if matches!(
                            event,
                            project::Event::WorktreeAdded(_)
                                | project::Event::WorktreeRemoved(_)
                                | project::Event::WorktreeOrderChanged
                                | project::Event::WorktreePathsChanged { .. }
                        ) && let Some(workspace) = weak_workspace.upgrade()
                        {
                            let new_title = compute_agent_window_title(&workspace, cx);
                            if this.title != new_title {
                                this.title = new_title;
                                window.set_window_title(&this.title);
                                cx.notify();
                            }
                        }
                    },
                );
                let handle = window.window_handle();
                cx.on_release(move |this: &mut Self, _| {
                    if this.host.detached_window().map(Into::into) == Some(handle) {
                        this.host.set_detached_window(None);
                    }
                })
                .detach();
                let weak = cx.weak_entity();
                window.on_window_should_close(cx, move |window, cx| {
                    weak.update(cx, |this: &mut Self, cx| this.return_to_dock(window, cx))
                        .log_err();
                    false
                });
                Self {
                    panel: panel.clone(),
                    host: host.clone(),
                    titlebar,
                    title: initial_title,
                    overlay: None,
                    overlay_subscriptions: Vec::new(),
                    _owner_subscriptions: vec![title_subscription],
                    #[cfg(test)]
                    render_count: Cell::new(0),
                }
            })
        })?;
        let docks = workspace.read(cx).all_docks().map(Clone::clone);
        for dock in docks {
            if dock
                .read(cx)
                .visible_panel()
                .is_some_and(|visible| visible.panel_id() == panel.entity_id())
            {
                dock.update(cx, |dock, cx| dock.set_open(false, window, cx));
            }
        }
        panel.update(cx, |panel, cx| {
            panel.prepare_for_window_transfer(window, cx)
        });
        if source_panel_focused {
            workspace.update(cx, |workspace, cx| workspace.focus_center_pane(window, cx));
        }
        host.set_detached_window(Some(detached));
        cx.notify(panel.entity_id());
        let close_handle = detached;
        let owner_host = host.clone();
        let workspace_release = cx.observe_release(&workspace, move |_, cx| {
            if host.detached_window() != Some(close_handle) {
                return;
            }
            host.set_detached_window(None);
            close_handle
                .update(cx, |_, window, _| window.remove_window())
                .log_err();
        });
        let mut owner_subscriptions = vec![workspace_release];
        let editor_window_id = owner_host.editor_window(cx).window_id();
        let host = owner_host.clone();
        owner_subscriptions.push(cx.on_window_closed(move |cx, window_id| {
            if window_id == editor_window_id && host.detached_window() == Some(close_handle) {
                host.set_detached_window(None);
                cx.defer(move |cx| {
                    close_handle
                        .update(cx, |_, window, _| window.remove_window())
                        .log_err();
                });
            }
        }));
        if let Some(owner) = workspace
            .read(cx)
            .multi_workspace()
            .and_then(|owner| owner.upgrade())
        {
            let workspace_id = workspace.entity_id();
            let host = owner_host.clone();
            owner_subscriptions.push(cx.subscribe(&owner, move |_, event: &workspace::MultiWorkspaceEvent, cx| {
                if matches!(event, workspace::MultiWorkspaceEvent::WorkspaceRemoved(id) if *id == workspace_id)
                    && host.detached_window() == Some(close_handle)
                {
                    host.set_detached_window(None);
                    close_handle.update(cx, |_, window, _| window.remove_window()).log_err();
                }
            }));
            owner_subscriptions.push(cx.observe_release(&owner, move |_, cx| {
                if owner_host.detached_window() == Some(close_handle) {
                    owner_host.set_detached_window(None);
                    close_handle
                        .update(cx, |_, window, _| window.remove_window())
                        .log_err();
                }
            }));
        }
        cx.defer(move |cx| {
            detached
                .update(cx, |this, window, cx| {
                    this._owner_subscriptions.extend(owner_subscriptions);
                    window.set_window_title(&this.title);
                    this.panel.update(cx, |panel, cx| {
                        panel.did_transfer_window(window, cx);
                        panel.activation_focus_handle(cx).focus(window, cx);
                    });
                    window.activate_window();
                    cx.notify();
                })
                .log_err();
        });
        Ok(())
    }

    pub(crate) fn return_to_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.overlay = None;
        self.overlay_subscriptions.clear();
        self.panel.update(cx, |panel, cx| {
            panel.prepare_for_window_transfer(window, cx)
        });
        self.host.set_detached_window(None);
        let workspace = self.host.workspace().clone();
        let panel = self.panel.clone();
        let editor = self.host.editor_window(cx);
        cx.defer(move |cx| {
            editor
                .update(cx, |_, window, cx| {
                    if let Some(workspace) = workspace.upgrade() {
                        Workspace::activate_in_window(&workspace, window, cx);
                    }
                    workspace
                        .update(cx, |workspace, cx| {
                            panel.update(cx, |panel, cx| panel.did_transfer_window(window, cx));
                            workspace.focus_panel::<AgentPanel>(window, cx);
                            window.activate_window();
                        })
                        .log_err();
                })
                .log_err();
        });
        App::notify(cx, self.panel.entity_id());
        window.remove_window();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{open_draft_with_connection, type_draft_prompt};
    use acp_thread::StubAgentConnection;
    use gpui::{TestAppContext, VisualTestContext};
    use project::Project;
    use std::path::Path;
    use workspace::MultiWorkspace;

    async fn setup(
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, Entity<AgentPanel>, VisualTestContext) {
        setup_with_connection(cx, StubAgentConnection::new()).await
    }

    async fn setup_with_connection(
        cx: &mut TestAppContext,
        connection: StubAgentConnection,
    ) -> (Entity<Workspace>, Entity<AgentPanel>, VisualTestContext) {
        crate::conversation_view::tests::init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            crate::terminal_thread_metadata_store::TerminalThreadMetadataStore::init_global(cx);
        });
        let fs = fs::FakeFs::new(cx.executor());
        fs.insert_tree("/project", serde_json::json!({"file.txt": "source"}))
            .await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs, [Path::new("/project")], cx).await;
        let editor = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = editor
            .read_with(cx, |editor, _| editor.workspace().clone())
            .expect("editor workspace");
        let mut cx = VisualTestContext::from_window(editor.into(), cx);
        let panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        open_draft_with_connection(&panel, connection, &mut cx);
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
        cx.run_until_parked();
        (workspace, panel, cx)
    }

    fn add_other_workspace(
        workspace: &Entity<Workspace>,
        owner: &Entity<MultiWorkspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<Workspace> {
        let (project, app_state) = workspace.read_with(cx, |workspace, _| {
            (workspace.project().clone(), workspace.app_state().clone())
        });
        owner.update_in(cx, |owner, window, cx| {
            let other = cx.new(|cx| Workspace::new(None, project, app_state, window, cx));
            owner.activate(other.clone(), None, window, cx);
            other
        })
    }

    fn detach(panel: &Entity<AgentPanel>, cx: &mut VisualTestContext) -> WindowHandle<AgentWindow> {
        cx.update(|window, cx| AgentWindow::open(panel.clone(), window, cx))
            .expect("detach agent");
        cx.run_until_parked();
        panel
            .read_with(cx, |panel, _| panel.ui_host().detached_window())
            .expect("companion window")
    }

    #[gpui::test]
    async fn detaching_preserves_panel_and_draft(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup(cx).await;
        type_draft_prompt(&panel, "Keep this draft", &mut cx);
        let (conversation, connection, thread_id) = panel.read_with(&cx, |panel, cx| {
            (
                panel.active_conversation_view().expect("draft").entity_id(),
                panel.connection_store().entity_id(),
                panel.active_thread_id(cx).expect("thread"),
            )
        });
        let companion = detach(&panel, &mut cx);
        panel.read_with(&cx, |panel, cx| {
            assert_eq!(
                panel.active_conversation_view().expect("draft").entity_id(),
                conversation
            );
            assert_eq!(panel.connection_store().entity_id(), connection);
            assert_eq!(
                panel.editor_text(thread_id, cx).as_deref(),
                Some("Keep this draft")
            );
        });
        workspace.read_with(&cx, |workspace, cx| {
            assert_eq!(workspace.panel::<AgentPanel>(cx), Some(panel.clone()));
            assert!(workspace.all_docks().iter().all(|dock| {
                dock.read(cx)
                    .visible_panel()
                    .is_none_or(|visible| visible.panel_id() != panel.entity_id())
            }));
        });
        companion
            .update(&mut cx, |window, platform, cx| {
                window.return_to_dock(platform, cx)
            })
            .expect("return agent");
        cx.run_until_parked();
        panel.read_with(&cx, |panel, cx| {
            assert!(panel.ui_host().detached_window().is_none());
            assert_eq!(
                panel.active_conversation_view().expect("draft").entity_id(),
                conversation
            );
            assert_eq!(
                panel.editor_text(thread_id, cx).as_deref(),
                Some("Keep this draft")
            );
        });
        assert!(companion.read_with(&cx, |_, _| ()).is_err());
    }

    #[gpui::test]
    async fn detaching_clears_the_source_zoomed_panel(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup(cx).await;
        panel.update(&mut cx, |_, cx| {
            cx.emit(workspace::dock::PanelEvent::ZoomIn)
        });
        cx.run_until_parked();
        assert!(workspace.read_with(&cx, |workspace, _| workspace.zoomed_item().is_some()));
        let _companion = detach(&panel, &mut cx);
        assert!(workspace.read_with(&cx, |workspace, _| workspace.zoomed_item().is_none()));
    }

    #[gpui::test]
    async fn editor_callbacks_keep_their_window(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup(cx).await;
        let source = cx.window_handle();
        let mut editor_context = cx.update(|window, cx| window.to_async(cx));
        let companion = detach(&panel, &mut cx);
        companion
            .update(&mut cx, |_, _, cx| {
                cx.notify();
            })
            .expect("redraw companion");
        cx.run_until_parked();
        let actual = workspace
            .update_in(&mut editor_context, |_, window, _| window.window_handle())
            .expect("editor context");
        assert_eq!(actual, source);
    }

    struct WindowObserver {
        _subscription: gpui::Subscription,
    }

    struct WindowObserverGlobal;
    impl Global for WindowObserverGlobal {}

    #[gpui::test]
    async fn settings_observers_follow_window_transfer(cx: &mut TestAppContext) {
        let (_, panel, mut cx) = setup(cx).await;
        let seen_window = Rc::new(Cell::new(None));
        cx.update(|_, cx| cx.set_global(WindowObserverGlobal));
        let observer = cx.update(|window, cx| {
            cx.new(|cx| {
                let seen_window = seen_window.clone();
                WindowObserver {
                    _subscription: cx
                        .observe_global_in::<WindowObserverGlobal>(window, move |_, window, _| {
                            seen_window.set(Some(window.window_handle()))
                        }),
                }
            })
        });
        let companion = detach(&panel, &mut cx);
        cx.update(|_, cx| {
            cx.set_entity_window(observer.entity_id(), Some(companion.into()));
            cx.update_global::<WindowObserverGlobal, _>(|_, _| {});
        });
        assert_eq!(seen_window.get(), Some(companion.into()));
        companion
            .update(&mut cx, |host, window, cx| host.return_to_dock(window, cx))
            .expect("return agent");
        cx.run_until_parked();
        let source = cx.window_handle();
        cx.update(|_, cx| {
            cx.set_entity_window(observer.entity_id(), Some(source));
            cx.update_global::<WindowObserverGlobal, _>(|_, _| {});
        });
        assert_eq!(seen_window.get(), Some(source));
    }

    #[gpui::test]
    async fn repeated_detach_reuses_the_window(cx: &mut TestAppContext) {
        let (_, panel, mut cx) = setup(cx).await;
        let first = detach(&panel, &mut cx);
        let second = detach(&panel, &mut cx);
        assert_eq!(first, second);
    }

    #[gpui::test]
    async fn pending_updates_follow_detach_and_return(cx: &mut TestAppContext) {
        let (_, panel, mut cx) = setup(cx).await;
        let source = cx.window_handle();
        let (send, receive) = futures::channel::oneshot::channel::<()>();
        let pending = panel.update(&mut cx, |panel, cx| {
            panel.ui_host().spawn(cx, async move |panel, cx| {
                receive.await.expect("release pending update");
                panel.update(cx, |_, _| ()).expect("panel remains alive");
                cx.update(|window, _| window.window_handle())
                    .expect("current host")
            })
        });
        let companion = detach(&panel, &mut cx);
        send.send(()).expect("pending receiver");
        assert_eq!(pending.await, companion.into());

        let (send, receive) = futures::channel::oneshot::channel::<()>();
        let pending = panel.update(&mut cx, |panel, cx| {
            panel.ui_host().spawn(cx, async move |panel, cx| {
                receive.await.expect("release pending update");
                panel.update(cx, |_, _| ()).expect("panel remains alive");
                cx.update(|window, _| window.window_handle())
                    .expect("current host")
            })
        });
        companion
            .update(&mut cx, |host, window, cx| host.return_to_dock(window, cx))
            .expect("return agent");
        cx.run_until_parked();
        send.send(()).expect("pending receiver");
        assert_eq!(pending.await, source);
    }

    #[gpui::test]
    async fn streaming_response_and_tools_survive_window_transfer(cx: &mut TestAppContext) {
        use agent_client_protocol::v1::schema as acp;

        let connection = StubAgentConnection::new();
        let complete = connection.defer_next_prompt_response();
        let (_, panel, mut cx) = setup_with_connection(cx, connection.clone()).await;
        crate::test_support::send_message(&panel, &mut cx);
        let thread = panel
            .read_with(&cx, |panel, cx| panel.active_agent_thread(cx))
            .expect("running thread");
        let session = thread.read_with(&cx, |thread, _| thread.session_id().clone());
        assert_eq!(
            thread.read_with(&cx, |thread, _| thread.status()),
            acp_thread::ThreadStatus::Generating
        );
        let companion = detach(&panel, &mut cx);
        cx.update(|_, cx| {
            connection.send_update(
                session.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                    "Detached response".into(),
                )),
                cx,
            );
        });
        cx.run_until_parked();
        cx.update(|_, cx| {
            connection.send_update(
                session.clone(),
                acp::SessionUpdate::ToolCall(
                    acp::ToolCall::new("edit-file", "Edit source file")
                        .kind(acp::ToolKind::Edit)
                        .status(acp::ToolCallStatus::Completed)
                        .content(vec![acp::ToolCallContent::Diff(
                            acp::Diff::new("/project/file.txt", "updated source")
                                .old_text("source"),
                        )]),
                ),
                cx,
            );
        });
        cx.run_until_parked();
        companion
            .update(&mut cx, |host, window, cx| host.return_to_dock(window, cx))
            .expect("return running agent");
        cx.run_until_parked();
        cx.update(|_, cx| {
            connection.send_update(
                session,
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                    "Docked response".into(),
                )),
                cx,
            );
        });
        complete
            .send(Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)))
            .expect("complete running response");
        cx.run_until_parked();
        assert_eq!(
            panel.read_with(&cx, |panel, cx| panel.active_agent_thread(cx)),
            Some(thread.clone())
        );
        thread.read_with(&cx, |thread, cx| {
            assert_ne!(thread.status(), acp_thread::ThreadStatus::Generating);
            let transcript: String = thread
                .entries()
                .iter()
                .map(|entry| entry.to_markdown(cx))
                .collect();
            assert!(transcript.contains("Detached response"));
            assert!(transcript.contains("Docked response"));
            assert_eq!(
                thread
                    .entries()
                    .iter()
                    .flat_map(|entry| entry.diffs())
                    .count(),
                1
            );
        });
        assert_eq!(connection.shutdown_calls(), 0);
        assert!(connection.take_close_session_calls().is_empty());
    }

    gpui::actions!(agent_window_test, [EditorProbe]);

    #[gpui::test]
    async fn typing_works_after_detach_and_return(cx: &mut TestAppContext) {
        let (_, panel, mut cx) = setup(cx).await;
        let companion = detach(&panel, &mut cx);
        let mut companion_context = VisualTestContext::from_window(companion.into(), &cx);
        companion_context.simulate_input("detached");
        companion_context.run_until_parked();
        let thread_id = panel
            .read_with(&cx, |panel, cx| panel.active_thread_id(cx))
            .expect("draft");
        assert_eq!(
            panel
                .read_with(&cx, |panel, cx| panel.editor_text(thread_id, cx))
                .as_deref(),
            Some("detached")
        );
        companion
            .update(&mut cx, |host, window, cx| host.return_to_dock(window, cx))
            .expect("return agent");
        cx.run_until_parked();
        cx.simulate_input(" docked");
        cx.run_until_parked();
        assert_eq!(
            panel
                .read_with(&cx, |panel, cx| panel.editor_text(thread_id, cx))
                .as_deref(),
            Some("detached docked")
        );
    }

    #[gpui::test]
    async fn nested_editors_receive_focus_after_transfer(cx: &mut TestAppContext) {
        let (_, panel, mut cx) = setup(cx).await;
        let editor = cx.update(|window, cx| cx.new(|cx| editor::Editor::single_line(window, cx)));
        let focused = Rc::new(Cell::new(false));
        let _subscription = cx.cx.update(|cx| {
            let focused = focused.clone();
            cx.subscribe(&editor, move |_, event: &editor::EditorEvent, _| {
                if matches!(event, editor::EditorEvent::Focused) {
                    focused.set(true);
                }
            })
        });
        let companion = detach(&panel, &mut cx);
        companion
            .update(&mut cx, |host, window, cx| {
                host.set_overlay(Some(editor.clone().into()), Vec::new(), cx);
                editor.focus_handle(cx).focus(window, cx);
            })
            .expect("show nested editor");
        cx.run_until_parked();
        assert!(focused.get());
        let mut companion_context = VisualTestContext::from_window(companion.into(), &cx);
        companion_context.simulate_input("nested input");
        assert_eq!(
            editor.read_with(&cx, |editor, cx| editor.text(cx)),
            "nested input"
        );
    }

    #[gpui::test]
    async fn mcp_configuration_routes_to_the_originating_workspace(cx: &mut TestAppContext) {
        use project::project_settings::{ContextServerSettings, ProjectSettings};
        use settings::Settings as _;

        let (workspace, panel, mut cx) = setup(cx).await;
        let language_registry =
            std::sync::Arc::new(language::LanguageRegistry::test(cx.executor()));
        let fs = fs::FakeFs::new(cx.executor());
        cx.cx.update(|cx| {
            extension::init(cx);
            let mut settings = ProjectSettings::get_global(cx).clone();
            settings.context_servers.insert(
                "companion-test".into(),
                ContextServerSettings::Stdio {
                    enabled: false,
                    remote: false,
                    command: context_server::ContextServerCommand {
                        path: "companion-test-mcp".into(),
                        args: Vec::new(),
                        env: None,
                        timeout: None,
                    },
                },
            );
            ProjectSettings::override_global(settings, cx);
            crate::context_server_configuration::init(language_registry, fs, cx);
        });
        let owner = workspace
            .read_with(&cx, |workspace, _| {
                workspace
                    .multi_workspace()
                    .and_then(|owner| owner.upgrade())
            })
            .expect("workspace owner");
        let companion = detach(&panel, &mut cx);
        let other = add_other_workspace(&workspace, &owner, &mut cx);
        companion
            .update(&mut cx, |_, window, _| window.activate_window())
            .expect("activate companion");
        cx.run_until_parked();
        let manifest = std::sync::Arc::new(serde_json::from_value::<extension::ExtensionManifest>(serde_json::json!({
            "id": "companion-test", "name": "Companion Test", "version": "1.0.0", "schema_version": 1,
            "context_servers": { "companion-test": {} }
        })).expect("extension manifest"));
        cx.cx.update(|cx| {
            extension::ExtensionEvents::try_global(cx)
                .expect("extension events")
                .update(cx, |events, cx| {
                    events.emit(extension::Event::ConfigureExtensionRequested(manifest), cx)
                });
        });
        cx.run_until_parked();
        assert!(workspace.read_with(&cx, |workspace, cx| {
            workspace
                .active_modal::<crate::agent_configuration::ConfigureContextServerModal>(cx)
                .is_some()
        }));
        assert!(other.read_with(&cx, |workspace, cx| {
            workspace
                .active_modal::<crate::agent_configuration::ConfigureContextServerModal>(cx)
                .is_none()
        }));
        assert_eq!(
            owner.read_with(&cx, |owner, _| owner.workspace().clone()),
            workspace
        );
        assert!(companion.read_with(&cx, |_, _| ()).is_ok());
    }

    #[gpui::test]
    async fn companion_stays_bound_to_its_originating_workspace(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup(cx).await;
        let owner = workspace
            .read_with(&cx, |workspace, _| {
                workspace
                    .multi_workspace()
                    .and_then(|owner| owner.upgrade())
            })
            .expect("workspace owner");
        let companion = detach(&panel, &mut cx);
        let other = add_other_workspace(&workspace, &owner, &mut cx);
        let routed_workspace = Rc::new(Cell::new(None));
        workspace.update(&mut cx, |workspace, cx| {
            let routed_workspace = routed_workspace.clone();
            workspace.register_action(move |_, _: &EditorProbe, _, cx| {
                routed_workspace.set(Some(cx.entity_id()))
            });
            cx.notify();
        });
        companion
            .update(&mut cx, |_, _, cx| cx.notify())
            .expect("refresh actions");
        cx.run_until_parked();
        assert_eq!(
            owner.read_with(&cx, |owner, _| owner.workspace().clone()),
            other
        );
        assert_eq!(
            companion
                .read_with(&cx, |host, _| host.workspace().entity_id())
                .expect("companion workspace"),
            workspace.entity_id()
        );
        companion
            .update(&mut cx, |_, window, cx| {
                window.dispatch_action(Box::new(EditorProbe), cx)
            })
            .expect("editor action");
        cx.run_until_parked();
        assert_eq!(routed_workspace.get(), Some(workspace.entity_id()));
        assert_eq!(
            owner.read_with(&cx, |owner, _| owner.workspace().clone()),
            workspace
        );
    }

    #[gpui::test]
    async fn workspace_removal_event_closes_companion(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup(cx).await;
        let owner = workspace
            .read_with(&cx, |workspace, _| {
                workspace
                    .multi_workspace()
                    .and_then(|owner| owner.upgrade())
            })
            .expect("workspace owner");
        let companion = detach(&panel, &mut cx);
        owner.update(&mut cx, |_, cx| {
            cx.emit(workspace::MultiWorkspaceEvent::WorkspaceRemoved(
                workspace.entity_id(),
            ))
        });
        cx.run_until_parked();
        assert!(companion.read_with(&cx, |_, _| ()).is_err());
        assert!(panel.read_with(&cx, |panel, _| panel.ui_host().detached_window().is_none()));
    }

    #[gpui::test]
    async fn closing_editor_window_closes_companion_with_retained_owner(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup(cx).await;
        let owner = workspace
            .read_with(&cx, |workspace, _| {
                workspace
                    .multi_workspace()
                    .and_then(|owner| owner.upgrade())
            })
            .expect("retained workspace owner");
        let companion = detach(&panel, &mut cx);
        cx.update(|window, _| window.remove_window());
        cx.run_until_parked();
        assert_eq!(
            owner.read_with(&cx, |owner, _| owner.workspace().clone()),
            workspace
        );
        assert!(companion.read_with(&cx, |_, _| ()).is_err());
        assert!(panel.read_with(&cx, |panel, _| panel.ui_host().detached_window().is_none()));
    }

    #[gpui::test]
    async fn workspace_actions_route_to_the_correct_window(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup(cx).await;
        type_draft_prompt(&panel, "Retain this chat", &mut cx);
        let source = cx.window_handle();
        let agent_target = Rc::new(Cell::new(None));
        let editor_target = Rc::new(Cell::new(None));
        let _observation = cx.cx.update(|cx| {
            let target = agent_target.clone();
            cx.observe_new::<crate::ConversationView>(move |_, window, _| {
                target.set(window.map(|window| window.window_handle()))
            })
        });
        workspace.update(&mut cx, |workspace, cx| {
            let target = editor_target.clone();
            workspace.register_action(move |_, _: &EditorProbe, window, _| {
                target.set(Some(window.window_handle()))
            });
            cx.notify();
        });
        let companion = detach(&panel, &mut cx);
        cx.update(|window, cx| window.dispatch_action(Box::new(crate::NewThread), cx));
        cx.run_until_parked();
        assert_eq!(agent_target.get(), Some(companion.into()));
        companion
            .update(&mut cx, |_, window, cx| {
                window.dispatch_action(Box::new(EditorProbe), cx)
            })
            .expect("editor action");
        cx.run_until_parked();
        assert_eq!(editor_target.get(), Some(source));
    }

    #[gpui::test]
    async fn removing_panel_closes_its_companion(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup(cx).await;
        let companion = detach(&panel, &mut cx);
        workspace.update_in(&mut cx, |workspace, window, cx| {
            workspace.remove_panel(&panel, window, cx)
        });
        cx.run_until_parked();
        assert!(companion.read_with(&cx, |_, _| ()).is_err());
        assert!(panel.read_with(&cx, |panel, _| panel.ui_host().detached_window().is_none()));
        assert!(workspace.read_with(&cx, |workspace, cx| {
            workspace.panel::<AgentPanel>(cx).is_none()
        }));
    }

    #[gpui::test]
    async fn main_window_activity_does_not_redraw_companion(cx: &mut TestAppContext) {
        let (workspace, panel, mut cx) = setup(cx).await;
        let companion = detach(&panel, &mut cx);
        cx.run_until_parked();
        let initial_renders = companion
            .read_with(&cx, |host, _| host.render_count.get())
            .expect("companion");

        let docks =
            workspace.read_with(&cx, |workspace, _| workspace.all_docks().map(Clone::clone));
        for dock in docks {
            dock.update(&mut cx, |_, cx| cx.notify());
        }
        let editor = workspace.update_in(&mut cx, |workspace, window, cx| {
            let editor = cx.new(|cx| editor::Editor::multi_line(window, cx));
            workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
            editor
        });
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.set_text("main window edit", window, cx);
        });
        workspace.update(&mut cx, |_, cx| cx.notify());
        cx.run_until_parked();

        assert_eq!(
            companion
                .read_with(&cx, |host, _| host.render_count.get())
                .expect("companion"),
            initial_renders
        );

        panel.update(&mut cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert!(
            companion
                .read_with(&cx, |host, _| host.render_count.get())
                .expect("companion")
                > initial_renders
        );
    }

    #[gpui::test]
    async fn retained_threads_rebind_lazily_on_activation(cx: &mut TestAppContext) {
        use agent_client_protocol::v1::schema as acp;

        let (_, panel, mut cx) = setup(cx).await;
        let source = cx.window_handle();
        type_draft_prompt(&panel, "Thread A", &mut cx);
        let thread_a_id = panel
            .read_with(&cx, |panel, cx| panel.active_thread_id(cx))
            .expect("thread A id");
        let thread_a_conv = panel
            .read_with(&cx, |panel, _| panel.active_conversation_view().cloned())
            .expect("thread A view");

        open_draft_with_connection(&panel, StubAgentConnection::new(), &mut cx);
        let thread_b_conv = panel
            .read_with(&cx, |panel, _| panel.active_conversation_view().cloned())
            .expect("thread B view");
        assert!(panel.read_with(&cx, |panel, _| {
            panel.retained_threads().contains_key(&thread_a_id)
        }));

        let companion = detach(&panel, &mut cx);
        assert_eq!(
            thread_a_conv.read_with(&cx, |view, _| view.window_handle()),
            source
        );
        assert_eq!(
            thread_b_conv.read_with(&cx, |view, _| view.window_handle()),
            companion.into()
        );

        let mut companion_cx = VisualTestContext::from_window(companion.into(), &cx);
        let agent = thread_a_conv.read_with(&companion_cx, |view, _| view.agent_key().clone());
        panel.update_in(&mut companion_cx, |panel, window, cx| {
            panel.load_agent_thread(
                agent,
                thread_a_id,
                None,
                None,
                true,
                crate::AgentThreadSource::AgentPanel,
                window,
                cx,
            );
        });
        companion_cx.run_until_parked();

        assert_eq!(
            thread_a_conv.read_with(&companion_cx, |view, _| view.window_handle()),
            companion.into()
        );
        companion_cx.simulate_input(" updated");
        companion_cx.run_until_parked();
        assert_eq!(
            panel
                .read_with(&companion_cx, |panel, cx| panel
                    .editor_text(thread_a_id, cx))
                .as_deref(),
            Some("Thread A updated")
        );

        let streaming_conn = StubAgentConnection::new().with_agent_id("streaming-agent".into());
        let complete = streaming_conn.defer_next_prompt_response();
        crate::test_support::open_thread_with_custom_connection(
            &panel,
            streaming_conn.clone(),
            &mut companion_cx,
        );
        crate::test_support::send_message(&panel, &mut companion_cx);
        let streaming_thread = panel
            .read_with(&companion_cx, |panel, cx| panel.active_agent_thread(cx))
            .expect("streaming thread");
        let streaming_session =
            streaming_thread.read_with(&companion_cx, |thread, _| thread.session_id().clone());
        let streaming_id = panel
            .read_with(&companion_cx, |panel, cx| panel.active_thread_id(cx))
            .expect("streaming thread id");

        open_draft_with_connection(&panel, StubAgentConnection::new(), &mut companion_cx);
        assert!(panel.read_with(&companion_cx, |panel, _| {
            panel.retained_threads().contains_key(&streaming_id)
        }));

        companion
            .update(&mut cx, |host, window, cx| host.return_to_dock(window, cx))
            .expect("return to dock");
        cx.run_until_parked();

        cx.update(|_, cx| {
            streaming_conn.send_update(
                streaming_session,
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                    "Docked streaming update".into(),
                )),
                cx,
            );
        });
        complete
            .send(Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)))
            .expect("complete streaming response");
        cx.run_until_parked();

        streaming_thread.read_with(&cx, |thread, cx| {
            assert_ne!(thread.status(), acp_thread::ThreadStatus::Generating);
            let transcript: String = thread
                .entries()
                .iter()
                .map(|entry| entry.to_markdown(cx))
                .collect();
            assert!(transcript.contains("Docked streaming update"));
        });
    }

    #[gpui::test]
    async fn detached_ui_host_observers_prune_after_entity_drop(cx: &mut TestAppContext) {
        struct ProbeSource;
        impl gpui::EventEmitter<()> for ProbeSource {}

        struct ProbeGlobal;
        impl Global for ProbeGlobal {}

        struct TempObserver;

        let (_, panel, mut cx) = setup(cx).await;
        let _companion = detach(&panel, &mut cx);
        let host = panel.read_with(&cx, |panel, _| panel.ui_host().clone());

        let observe_count = Rc::new(Cell::new(0usize));
        let subscribe_count = Rc::new(Cell::new(0usize));
        let global_count = Rc::new(Cell::new(0usize));

        cx.update(|_, cx| cx.set_global(ProbeGlobal));
        let source = cx.update(|_, cx| cx.new(|_| ProbeSource));
        let temp = cx.update(|window, cx| {
            let observe_count = observe_count.clone();
            let subscribe_count = subscribe_count.clone();
            let global_count = global_count.clone();
            cx.new(|cx| {
                host.observe_in(cx, &source, window, move |_, _, _, _| {
                    observe_count.set(observe_count.get() + 1);
                })
                .detach();
                host.subscribe_in(cx, &source, window, move |_, _, _, _, _| {
                    subscribe_count.set(subscribe_count.get() + 1);
                })
                .detach();
                host.observe_global_in::<ProbeGlobal, _>(cx, window, move |_, _, _| {
                    global_count.set(global_count.get() + 1);
                })
                .detach();
                TempObserver
            })
        });
        cx.run_until_parked();

        cx.update(|_, cx| {
            source.update(cx, |_, cx| {
                cx.notify();
                cx.emit(());
            });
            cx.update_global::<ProbeGlobal, _>(|_, _| {});
        });
        cx.run_until_parked();

        assert_eq!(observe_count.get(), 1);
        assert_eq!(subscribe_count.get(), 1);
        assert_eq!(global_count.get(), 1);

        drop(temp);
        cx.run_until_parked();

        for _ in 0..2 {
            cx.update(|_, cx| {
                source.update(cx, |_, cx| {
                    cx.notify();
                    cx.emit(());
                });
                cx.update_global::<ProbeGlobal, _>(|_, _| {});
            });
            cx.run_until_parked();
        }

        assert_eq!(observe_count.get(), 1);
        assert_eq!(subscribe_count.get(), 1);
        assert_eq!(global_count.get(), 1);
    }
}

impl Render for AgentWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        self.render_count.set(self.render_count.get() + 1);
        let title = self.title.clone();
        self.titlebar.update(cx, |titlebar, _| {
            titlebar.set_children([h_flex()
                .w_full()
                .justify_between()
                .child(Label::new(title))
                .child(
                    IconButton::new("agent-window-chat-switcher", IconName::ChevronDown)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Switch Chat"))
                        .on_click(|_, window, cx| {
                            window.dispatch_action(
                                Box::new(zed_actions::agents_sidebar::ToggleThreadSwitcher {
                                    select_last: false,
                                }),
                                cx,
                            )
                        }),
                )
                .into_any_element()])
        });
        let font = theme_settings::setup_ui_font(window, cx);
        let root = v_flex()
            .size_full()
            .font(font)
            .text_color(cx.theme().colors().text)
            .bg(cx.theme().colors().panel_background)
            .relative()
            .child(self.titlebar.clone())
            .when(
                self.host.detached_window().map(Into::into) == Some(window.window_handle()),
                |root| {
                    root.child(
                        div().flex_1().min_h_0().child(
                            self.panel
                                .clone()
                                .cached(gpui::StyleRefinement::default().v_flex().size_full()),
                        ),
                    )
                },
            )
            .on_action(cx.listener(|this, _: &ReturnAgentToDock, window, cx| {
                this.return_to_dock(window, cx)
            }))
            .on_action(cx.listener(|this, _: &workspace::CloseWindow, window, cx| {
                this.return_to_dock(window, cx)
            }))
            .on_action(
                cx.listener(|_, _: &OpenAgentInNewWindow, window, _| window.activate_window()),
            )
            .on_action(cx.listener(
                |this, action: &zed_actions::agents_sidebar::ToggleThreadSwitcher, window, cx| {
                    if let Some(delegate) = this.panel.read(cx).window_delegate() {
                        delegate.toggle_thread_switcher(
                            cx.entity(),
                            action.select_last,
                            window,
                            cx,
                        );
                    }
                },
            ))
            .on_action(
                cx.listener(|this, _: &workspace::ToggleWorkspaceSidebar, window, cx| {
                    if let Some(delegate) = this.panel.read(cx).window_delegate() {
                        delegate.toggle_thread_switcher(cx.entity(), false, window, cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &workspace::NextThread, window, cx| {
                if let Some(delegate) = this.panel.read(cx).window_delegate() {
                    delegate.cycle_thread(cx.entity(), true, window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &workspace::PreviousThread, window, cx| {
                    if let Some(delegate) = this.panel.read(cx).window_delegate() {
                        delegate.cycle_thread(cx.entity(), false, window, cx);
                    }
                }),
            )
            .children(self.overlay.as_ref().map(|view| {
                gpui::deferred(
                    div().absolute().size_full().inset_0().occlude().child(
                        v_flex().h(px(0.)).top_20().items_center().child(
                            h_flex()
                                .occlude()
                                .child(view.clone())
                                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation()
                                }),
                        ),
                    ),
                )
                .with_priority(2)
            }));
        let mut key_context = gpui::KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("Workspace");
        key_context.add("AgentWindow");
        key_context.set("keyboard_layout", cx.keyboard_layout().name().to_string());
        let root = root.key_context(key_context);
        workspace::client_side_decorations(root, window, cx)
    }
}
