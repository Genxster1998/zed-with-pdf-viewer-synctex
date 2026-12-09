mod parser;

use std::{collections::HashMap, sync::Arc};

use anyhow::{Context as _, Result};
use editor::Editor;
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EventEmitter, FocusHandle, Focusable, Render,
    Task, TaskExt as _, WeakEntity, Window, actions, uniform_list,
};
use language::Point;
use parser::{Command, MAX_COMMANDS, parse_commands};
use project::{Project, ProjectPath};
use ui::{IconName, Label, ListItem, prelude::*};
use workspace::{
    Panel, Workspace,
    dock::{DockPosition, PanelEvent},
};

use super::latex::{UPDATE_DELAY, read_source, resolve_path, resolve_root, source_path};

actions!(
    latex,
    [
        /// Toggle the LaTeX table of contents.
        ToggleOutline,
    ]
);

const MAX_FILES: usize = 512;
const MAX_DEPTH: usize = 32;

pub(super) struct LatexOutline {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    focus: FocusHandle,
    source: Option<ProjectPath>,
    document: Option<OutlineDocument>,
    message: Option<SharedString>,
    active: bool,
    loading: bool,
    refresh: Task<Result<()>>,
}

impl LatexOutline {
    pub(super) fn register(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let project = workspace.project().clone();
        let source = workspace
            .active_item(cx)
            .as_deref()
            .and_then(|item| source_path(item, cx));
        let workspace_handle = cx.entity();
        let panel = cx.new(|cx: &mut Context<Self>| {
            cx.subscribe_in(
                &workspace_handle,
                window,
                |panel, workspace, event, window, cx| {
                    if let workspace::Event::ActiveItemChanged = event
                        && let Some(source) = workspace
                            .read(cx)
                            .active_item(cx)
                            .as_deref()
                            .and_then(|item| source_path(item, cx))
                        && panel.source.as_ref() != Some(&source)
                        && panel.root_for_source(&source).is_none()
                    {
                        panel.source = Some(source);
                        panel.document = None;
                        panel.refresh(false, window, cx);
                    }
                },
            )
            .detach();
            cx.subscribe_in(&project, window, |panel, _, event, window, cx| {
                let relevant = match event {
                    project::Event::BufferEdited { .. } => panel
                        .workspace
                        .upgrade()
                        .and_then(|workspace| workspace.read(cx).active_item(cx))
                        .as_deref()
                        .and_then(|item| source_path(item, cx))
                        .is_some_and(|path| {
                            panel.source.as_ref() == Some(&path)
                                || panel.root_for_source(&path).is_some()
                        }),
                    project::Event::WorktreeUpdatedEntries(worktree, changes) => {
                        panel
                            .source
                            .as_ref()
                            .is_some_and(|source| source.worktree_id == *worktree)
                            && changes.iter().any(|(path, _, _)| {
                                path.extension()
                                    .is_some_and(|ext| ext.eq_ignore_ascii_case("tex"))
                            })
                    }
                    _ => false,
                };
                if relevant {
                    panel.refresh(true, window, cx);
                }
            })
            .detach();
            Self {
                workspace: workspace_handle.downgrade(),
                project,
                focus: cx.focus_handle(),
                source,
                document: None,
                message: None,
                active: false,
                loading: false,
                refresh: Task::ready(Ok(())),
            }
        });
        workspace.register_action(|workspace, _: &ToggleOutline, window, cx| {
            workspace.toggle_panel_focus::<Self>(window, cx);
        });
        workspace.add_panel(panel, window, cx);
    }

    pub(super) fn root_for_source(&self, source: &ProjectPath) -> Option<ProjectPath> {
        let document = self.document.as_ref()?;
        document
            .files
            .contains_key(source)
            .then(|| document.root.clone())
    }

    fn refresh(&mut self, debounce: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.source.clone().filter(|_| self.active) else {
            return;
        };
        self.loading = true;
        self.message = None;
        let project = self.project.clone();
        let cache = self
            .document
            .as_ref()
            .map(|document| document.files.clone())
            .unwrap_or_default();
        self.refresh = cx.spawn_in(window, async move |panel, cx| {
            if debounce {
                cx.background_executor().timer(UPDATE_DELAY).await;
            }
            let result = build_outline(&project, source, cache, cx).await;
            panel.update(cx, |panel, cx| {
                panel.loading = false;
                match result {
                    Ok(document) => {
                        panel.message = document.warning.clone();
                        panel.document = Some(document);
                    }
                    Err(error) => panel.message = Some(format!("{error:#}").into()),
                }
                cx.notify();
            })
        });
        cx.notify();
    }

    fn open_section(&self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let open = workspace.update(cx, |workspace, cx| {
            workspace.open_path(section.path, None, true, window, cx)
        });
        cx.spawn_in(window, async move |_, cx| {
            if let Some(editor) = open.await?.downcast::<Editor>() {
                editor.update_in(cx, |editor, window, cx| {
                    editor.go_to_singleton_buffer_point(Point::new(section.row, 0), window, cx);
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }
}

impl Focusable for LatexOutline {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<PanelEvent> for LatexOutline {}

impl Panel for LatexOutline {
    fn persistent_name() -> &'static str {
        "LaTeX Outline"
    }

    fn panel_key() -> &'static str {
        "latex-outline"
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Left
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        position == DockPosition::Left
    }

    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(260.)
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::Book)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("LaTeX Outline")
    }

    fn toggle_action(&self) -> Box<dyn gpui::Action> {
        Box::new(ToggleOutline)
    }

    fn activation_priority(&self) -> u32 {
        u32::MAX
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if active == self.active {
            return;
        }
        self.active = active;
        if active {
            self.refresh(false, window, cx);
        } else {
            self.refresh = Task::ready(Ok(()));
            self.loading = false;
        }
        cx.notify();
    }
}

impl Render for LatexOutline {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let document = self.document.as_ref();
        let rows = document.map_or(0, |document| document.sections.len());
        let root = document
            .and_then(|document| document.root.path.file_name())
            .map(SharedString::from);
        let message = self.message.clone().or_else(|| {
            (rows == 0).then(|| {
                if self.loading {
                    "Reading LaTeX files…"
                } else if self.source.is_none() {
                    "Open a .tex file to show its contents"
                } else {
                    "No section headings found"
                }
                .into()
            })
        });

        v_flex()
            .track_focus(&self.focus)
            .size_full()
            .min_h_0()
            .p_2()
            .gap_1()
            .child(Label::new("LaTeX Outline"))
            .when_some(root, |panel, root| {
                panel.child(Label::new(root).size(LabelSize::Small).color(Color::Muted))
            })
            .when_some(message, |panel, message| {
                panel.child(
                    Label::new(message)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .when(rows > 0, |panel| {
                panel.child(
                    uniform_list(
                        "latex-sections",
                        rows,
                        cx.processor(|panel, range: std::ops::Range<usize>, _, cx| {
                            let Some(document) = panel.document.as_ref() else {
                                return Vec::new();
                            };
                            range
                                .filter_map(|row| {
                                    let section = document.sections.get(row)?.clone();
                                    Some(
                                        ListItem::new(("latex-section", row))
                                            .indent_level(section.depth)
                                            .selectable(true)
                                            .child(
                                                Label::new(section.title.clone())
                                                    .size(LabelSize::Small)
                                                    .truncate(),
                                            )
                                            .on_click(cx.listener(move |panel, _, window, cx| {
                                                panel.open_section(section.clone(), window, cx);
                                            })),
                                    )
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .flex_1(),
                )
            })
    }
}

#[derive(Clone)]
struct Section {
    path: ProjectPath,
    row: u32,
    depth: usize,
    title: SharedString,
}

#[derive(Clone)]
struct SourceOutline {
    stamp: Option<(fs::MTime, u64)>,
    commands: Arc<[Command]>,
}

struct OutlineDocument {
    root: ProjectPath,
    sections: Vec<Section>,
    files: HashMap<ProjectPath, SourceOutline>,
    warning: Option<SharedString>,
}

async fn build_outline(
    project: &Entity<Project>,
    source: ProjectPath,
    mut cache: HashMap<ProjectPath, SourceOutline>,
    cx: &mut AsyncApp,
) -> Result<OutlineDocument> {
    let root = resolve_root(project, source, None, cx).await?;
    let root_path = project
        .read_with(cx, |project, cx| project.absolute_path(&root, cx))
        .context("The LaTeX root is outside the project")?;
    let root_directory = root_path
        .parent()
        .context("The LaTeX root has no directory")?;
    let mut document = OutlineDocument {
        root: root.clone(),
        sections: Vec::new(),
        files: HashMap::new(),
        warning: None,
    };
    let commands = load_commands(project, &root, &mut cache, &mut document.files, cx).await?;
    let mut frames = vec![(root, commands, 0)];
    let mut levels = Vec::new();
    let mut remaining = MAX_COMMANDS;
    while let Some((path, commands, next)) = frames.last_mut() {
        let Some(command) = commands.get(*next) else {
            frames.pop();
            continue;
        };
        if remaining == 0 {
            document.warning = Some("The LaTeX outline reached its size limit".into());
            break;
        }
        remaining -= 1;
        *next += 1;
        match command {
            Command::Heading { row, level, title } => {
                while levels.last().is_some_and(|previous| previous >= level) {
                    levels.pop();
                }
                document.sections.push(Section {
                    path: path.clone(),
                    row: *row,
                    depth: levels.len(),
                    title: title.clone().into(),
                });
                levels.push(*level);
            }
            Command::Include(name) => {
                let name = name.clone();
                let included = project.read_with(cx, |project, cx| {
                    let current = project.absolute_path(path, cx)?;
                    [Some(root_directory), current.parent()]
                        .into_iter()
                        .flatten()
                        .filter_map(|base| resolve_path(base, &name))
                        .filter_map(|path| project.find_project_path(path, cx))
                        .find(|path| {
                            project
                                .entry_for_path(path, cx)
                                .is_some_and(|entry| entry.is_file())
                        })
                });
                let Some(included) = included else {
                    document.warning.get_or_insert_with(|| {
                        format!("Could not find included file {name}").into()
                    });
                    continue;
                };
                if frames.iter().any(|(path, _, _)| *path == included) {
                    document
                        .warning
                        .get_or_insert_with(|| format!("Circular include of {name}").into());
                    continue;
                }
                if frames.len() == MAX_DEPTH
                    || (document.files.len() == MAX_FILES
                        && !document.files.contains_key(&included))
                {
                    document.warning =
                        Some("The LaTeX outline reached its file or nesting limit".into());
                    continue;
                }
                match load_commands(project, &included, &mut cache, &mut document.files, cx).await {
                    Ok(commands) => frames.push((included, commands, 0)),
                    Err(error) => {
                        document
                            .warning
                            .get_or_insert_with(|| format!("{name}: {error:#}").into());
                    }
                }
            }
        }
    }
    Ok(document)
}

async fn load_commands(
    project: &Entity<Project>,
    path: &ProjectPath,
    cache: &mut HashMap<ProjectPath, SourceOutline>,
    files: &mut HashMap<ProjectPath, SourceOutline>,
    cx: &mut AsyncApp,
) -> Result<Arc<[Command]>> {
    if let Some(file) = files.get(path) {
        return Ok(file.commands.clone());
    }
    let stamp = project.read_with(cx, |project, cx| {
        if project
            .buffer_store()
            .read(cx)
            .get_by_path(path)
            .is_some_and(|buffer| buffer.read(cx).is_dirty())
        {
            return None;
        }
        let entry = project.entry_for_path(path, cx)?;
        Some((entry.mtime?, entry.size))
    });
    let file = if let Some(file) = cache
        .remove(path)
        .filter(|file| stamp.is_some() && stamp == file.stamp)
    {
        file
    } else {
        let text = read_source(project, path, cx).await?;
        let commands = cx
            .background_spawn(async move { parse_commands(&text).into() })
            .await;
        SourceOutline { stamp, commands }
    };
    let commands = file.commands.clone();
    files.insert(path.clone(), file);
    Ok(commands)
}
