use std::collections::HashSet;

use gpui::{
    Action as _, App, AppContext as _, AsyncApp, Context, Entity, IntoElement, ParentElement,
    Render, Subscription, Task, WeakEntity, Window, div,
};
use pdf_viewer::PdfView;
use project::{Project, ProjectPath};
use ui::{
    Button, ContextMenu, ContextMenuEntry, IconPosition, LabelSize, PopoverMenu, Tooltip,
    prelude::*,
};
use util::ResultExt as _;
use workspace::{HideStatusItem, ItemHandle, StatusItemView, Workspace};

use super::{
    latex::{UPDATE_DELAY, build_or_preview, read_source, resolve_path, resolve_root, source_path},
    latex_citations::{
        CitationSettings, FoldEnvironmentAtCursor, LatexDiagnostics, ToggleCitationConcealment,
        ToggleCitationPill, ToggleEnvironmentFoldLineCount, ToggleEnvironmentFoldPill,
        ToggleEnvironmentFolds, ToggleFormattingConcealment, ToggleHeadingAndItemConcealment,
        ToggleNumericCitations, ToggleReferenceConcealment, ToggleSymbolConcealment,
        UnfoldAllEnvironments,
        parser::{count_latex_words, parse_includes},
    },
};

const MAX_FILES: usize = 256;
const MAX_DEPTH: usize = 32;

pub(super) struct LatexStatus {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    active_source: Option<ProjectPath>,
    root_source: Option<ProjectPath>,
    word_count: Option<usize>,
    _project_subscription: Subscription,
    refresh_task: Option<Task<()>>,
}

impl LatexStatus {
    pub(super) fn new(
        workspace: &Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let project = workspace.project().clone();
        let project_subscription = cx.subscribe_in(&project, window, |this, _, event, _, cx| {
            if this.active_source.is_none() {
                return;
            }
            if matches!(
                event,
                project::Event::BufferEdited { .. } | project::Event::WorktreeUpdatedEntries(_, _)
            ) {
                this.schedule_refresh(true, cx);
            }
        });

        Self {
            workspace: workspace.weak_handle(),
            project,
            active_source: None,
            root_source: None,
            word_count: None,
            _project_subscription: project_subscription,
            refresh_task: None,
        }
    }

    fn schedule_refresh(&mut self, debounce: bool, cx: &mut Context<Self>) {
        let Some(source) = self.active_source.clone() else {
            self.root_source = None;
            self.word_count = None;
            self.refresh_task = None;
            cx.notify();
            return;
        };

        let project = self.project.clone();
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(UPDATE_DELAY).await;
            }

            let root = resolve_root(&project, source.clone(), None, cx)
                .await
                .unwrap_or_else(|_| source.clone());
            let total_words = count_project_words(&project, &root, cx).await;

            this.update(cx, |this, cx| {
                if this.active_source.as_ref() != Some(&source) {
                    return;
                }
                this.root_source = Some(root);
                this.word_count = total_words;
                cx.notify();
            })
            .log_err();
        }));
    }

    fn open_pdf_page_count(&self, cx: &App) -> Option<usize> {
        let root = self.root_source.as_ref().or(self.active_source.as_ref())?;
        let pdf_path = self.project.read(cx).absolute_path(root, cx)?.with_extension("pdf");
        let workspace = self.workspace.upgrade()?;
        workspace
            .read(cx)
            .items_of_type::<PdfView>(cx)
            .find(|view| view.read(cx).path_on_host(cx) == pdf_path)
            .map(|view| view.read(cx).page_count(cx))
    }
}

async fn count_project_words(
    project: &Entity<Project>,
    root: &ProjectPath,
    cx: &mut AsyncApp,
) -> Option<usize> {
    let mut visited = HashSet::new();
    let mut queue = vec![(root.clone(), 0usize)];
    let mut total = 0usize;

    while let Some((path, depth)) = queue.pop() {
        if visited.len() >= MAX_FILES || !visited.insert(path.clone()) {
            continue;
        }
        let Ok(text) = read_source(project, &path, cx).await else {
            continue;
        };
        let (words, includes) = cx
            .background_spawn(async move {
                let words = count_latex_words(&text);
                let includes = parse_includes(&text);
                (words, includes)
            })
            .await;
        total += words;

        if depth < MAX_DEPTH {
            let children = project.read_with(cx, |project, cx| {
                let base = project.absolute_path(&path, cx)?;
                let parent = base.parent()?;
                let mut resolved = Vec::new();
                for include in includes {
                    if let Some(child_abs) = resolve_path(parent, &include)
                        && let Some(child_path) = project.find_project_path(child_abs, cx)
                    {
                        resolved.push(child_path);
                    }
                }
                Some(resolved)
            });
            if let Some(children) = children {
                for child in children {
                    if !visited.contains(&child) {
                        queue.push((child, depth + 1));
                    }
                }
            }
        }
    }

    Some(total)
}

fn format_with_commas(value: usize) -> String {
    let digits = value.to_string();
    let mut output = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            output.push(',');
        }
        output.push(ch);
    }
    output
}

impl Render for LatexStatus {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.active_source.is_none() {
            return div().hidden().into_any_element();
        }
        let Some(words) = self.word_count else {
            return div().hidden().into_any_element();
        };

        let mut text = format!("{} words", format_with_commas(words));
        if let Some(pages) = self.open_pdf_page_count(cx) {
            let unit = if pages == 1 { "p." } else { "pp." };
            text.push_str(&format!(" · {} {unit}", format_with_commas(pages)));
        }
        let unresolved = LatexDiagnostics::get(cx).unresolved_count;
        if unresolved > 0 {
            text.push_str(&format!(" · {unresolved} ?"));
        }

        let workspace = self.workspace.clone();
        let active_source = self.active_source.clone();

        PopoverMenu::new("latex-status-menu")
            .trigger(
                Button::new("latex-status-trigger", text)
                    .label_size(LabelSize::Small)
                    .tooltip(Tooltip::text("LaTeX options & PDF preview")),
            )
            .anchor(gpui::Anchor::BottomRight)
            .menu(move |window, cx| {
                let workspace = workspace.clone();
                let active_source = active_source.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, cx| {
                    let settings = CitationSettings::get(cx);
                    menu = menu
                        .item(ContextMenuEntry::new("Open PDF Preview").handler({
                            let workspace = workspace.clone();
                            let active_source = active_source.clone();
                            move |window, cx| {
                                if let (Some(workspace), Some(source)) =
                                    (workspace.upgrade(), active_source.clone())
                                {
                                    workspace.update(cx, |workspace, cx| {
                                        let pane = workspace.active_pane().clone();
                                        build_or_preview(workspace, source, pane, false, window, cx);
                                    });
                                }
                            }
                        }))
                        .separator()
                        .item(toggle_entry(
                            "Conceal Citations",
                            settings.conceal_citations,
                            ToggleCitationConcealment,
                        ))
                        .item(toggle_entry(
                            "Citation Pill",
                            settings.citation_pill,
                            ToggleCitationPill,
                        ))
                        .item(toggle_entry(
                            "Numeric Citations",
                            settings.numeric_citations,
                            ToggleNumericCitations,
                        ))
                        .separator()
                        .item(toggle_entry(
                            "Conceal References",
                            settings.conceal_references,
                            ToggleReferenceConcealment,
                        ))
                        .item(toggle_entry(
                            "Conceal Headings & Items",
                            settings.conceal_headings_and_items,
                            ToggleHeadingAndItemConcealment,
                        ))
                        .item(toggle_entry(
                            "Conceal Formatting",
                            settings.conceal_formatting,
                            ToggleFormattingConcealment,
                        ))
                        .item(toggle_entry(
                            "Conceal Symbols",
                            settings.conceal_symbols,
                            ToggleSymbolConcealment,
                        ))
                        .separator()
                        .item(toggle_entry(
                            "Fold Tables / Figures / TikZ",
                            settings.fold_environments,
                            ToggleEnvironmentFolds,
                        ))
                        .item(toggle_entry(
                            "Fold Label Pill",
                            settings.fold_env_pill,
                            ToggleEnvironmentFoldPill,
                        ))
                        .item(toggle_entry(
                            "Fold Line Count",
                            settings.fold_env_line_count,
                            ToggleEnvironmentFoldLineCount,
                        ))
                        .item(
                            ContextMenuEntry::new("Fold Environment at Cursor")
                                .action(FoldEnvironmentAtCursor.boxed_clone())
                                .handler(|window, cx| {
                                    window.dispatch_action(
                                        FoldEnvironmentAtCursor.boxed_clone(),
                                        cx,
                                    );
                                }),
                        )
                        .item(
                            ContextMenuEntry::new("Unfold All Environments")
                                .action(UnfoldAllEnvironments.boxed_clone())
                                .handler(|window, cx| {
                                    window.dispatch_action(
                                        UnfoldAllEnvironments.boxed_clone(),
                                        cx,
                                    );
                                }),
                        );
                    menu
                }))
            })
            .into_any_element()
    }
}

fn toggle_entry<A: gpui::Action + Clone>(
    label: impl Into<SharedString>,
    enabled: bool,
    action: A,
) -> ContextMenuEntry {
    let boxed = action.boxed_clone();
    ContextMenuEntry::new(label)
        .toggleable(IconPosition::Start, enabled)
        .action(boxed)
        .handler(move |window, cx| {
            window.dispatch_action(action.boxed_clone(), cx);
        })
}

impl StatusItemView for LatexStatus {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next_source = active_pane_item.and_then(|item| source_path(item, cx));
        if next_source != self.active_source {
            self.active_source = next_source;
            self.root_source = None;
            self.word_count = None;
            self.schedule_refresh(false, cx);
        } else {
            cx.notify();
        }
    }

    fn hide_setting(&self, _: &App) -> Option<HideStatusItem> {
        None
    }
}
