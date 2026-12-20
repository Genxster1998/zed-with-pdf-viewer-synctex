pub(super) mod parser;

use std::{
    any::TypeId,
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use db::kvp::GlobalKeyValueStore;
use editor::{
    Anchor, Editor, EditorEvent, MultiBufferOffset, ToOffset as _,
    display_map::{Crease, FoldPlaceholder},
};
use fs::MTime;
use gpui::{
    App, AppContext as _, ClickEvent, Context, Entity, FontWeight, Global, MouseButton,
    Subscription, Task, WeakEntity, Window, actions,
};
use language::Point;
use project::{Project, ProjectPath};
use serde::{Deserialize, Serialize};
use settings::Settings as _;
use theme_settings::ThemeSettings;
use ui::{Tooltip, prelude::*};
use util::{ResultExt as _, paths::normalize_lexically};
use workspace::{OpenOptions, Workspace};

use self::parser::{
    AuxLabel, BibEntry, InlineConceal, InlineContent, InlineOptions, find_label_row,
    format_citation, format_environment_label, outermost_environments, parse_aux_bibcites,
    parse_aux_labels, parse_bibliography_paths, parse_bibtex, parse_citations,
    parse_foldable_environments, parse_includes, parse_inline_conceals,
};
use super::latex::{MAX_SOURCE_BYTES, UPDATE_DELAY, read_source, resolve_path, resolve_root, source_path};

actions!(
    latex,
    [
        /// Toggle inline concealment of LaTeX citation commands.
        ToggleCitationConcealment,
        /// Toggle translucent pill backgrounds on concealed LaTeX citations.
        ToggleCitationPill,
        /// Toggle numeric citation formatting when .aux \bibcite labels exist.
        ToggleNumericCitations,
        /// Toggle folding of LaTeX tables, figures, and TikZ diagrams with caption labels.
        ToggleEnvironmentFolds,
        /// Fold the LaTeX table, figure, or TikZ environment at the cursor with a caption label.
        FoldEnvironmentAtCursor,
        /// Toggle translucent pill backgrounds on folded LaTeX environment labels.
        ToggleEnvironmentFoldPill,
        /// Toggle line counts on folded LaTeX environment labels.
        ToggleEnvironmentFoldLineCount,
        /// Toggle inline concealment of LaTeX reference commands using .aux labels.
        ToggleReferenceConcealment,
        /// Toggle inline concealment of LaTeX section headings and \item bullets.
        ToggleHeadingAndItemConcealment,
        /// Toggle inline rendering of short single-line \textbf, \textit, \emph, \texttt, and \underline spans.
        ToggleFormattingConcealment,
    ]
);

const SETTINGS_KEY: &str = "latex_citation_settings";
const MAX_SUPPORT_FILE_BYTES: u64 = 8 * 1024 * 1024;

struct LatexCitationFold;
struct LatexEnvironmentFold;
struct LatexInlineFold;

#[derive(Clone, Default)]
struct AuxData {
    bibcites: HashMap<String, String>,
    labels: HashMap<String, AuxLabel>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct CitationSettings {
    pub conceal_citations: bool,
    pub citation_pill: bool,
    pub numeric_citations: bool,
    pub fold_environments: bool,
    pub fold_env_pill: bool,
    pub fold_env_line_count: bool,
    pub conceal_references: bool,
    pub conceal_headings_and_items: bool,
    pub conceal_formatting: bool,
}

impl Default for CitationSettings {
    fn default() -> Self {
        Self {
            conceal_citations: true,
            citation_pill: true,
            numeric_citations: false,
            fold_environments: false,
            fold_env_pill: true,
            fold_env_line_count: true,
            conceal_references: true,
            conceal_headings_and_items: true,
            conceal_formatting: true,
        }
    }
}

impl Global for CitationSettings {}

impl CitationSettings {
    fn load() -> Self {
        GlobalKeyValueStore::global()
            .read_kvp(SETTINGS_KEY)
            .log_err()
            .flatten()
            .and_then(|json| serde_json::from_str::<Self>(&json).log_err())
            .unwrap_or_default()
    }

    pub(super) fn get(cx: &App) -> Self {
        cx.try_global::<Self>().copied().unwrap_or_default()
    }

    fn save(self, cx: &App) {
        let Some(json) = serde_json::to_string(&self).log_err() else {
            return;
        };
        cx.background_spawn(async move {
            GlobalKeyValueStore::global()
                .write_kvp(SETTINGS_KEY.to_owned(), json)
                .await
                .log_err();
        })
        .detach();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RenderedCitation {
    range: Range<usize>,
    label: SharedString,
    tooltip: SharedString,
    bib_target: Option<(PathBuf, u32)>,
    has_missing: bool,
    pill: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RenderedEnvironmentFold {
    range: Range<usize>,
    label: SharedString,
    pill: bool,
}

#[derive(Clone)]
struct ParsedBufferCache {
    text_len: usize,
    root_source: ProjectPath,
    citations: Vec<parser::CitationSpan>,
    inlines: Vec<InlineConceal>,
    bib_entries: HashMap<String, BibEntry>,
    bib_locations: HashMap<String, (PathBuf, u32)>,
    aux_data: AuxData,
}

pub(super) struct LatexCitations {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    active_editor: Option<Entity<Editor>>,
    active_source: Option<ProjectPath>,
    _editor_subscription: Option<Subscription>,
    _project_subscription: Subscription,
    bib_cache: HashMap<PathBuf, (MTime, HashMap<String, BibEntry>)>,
    aux_cache: HashMap<PathBuf, (MTime, AuxData)>,
    parsed_cache: Option<ParsedBufferCache>,
    last_applied: Vec<RenderedCitation>,
    last_env_applied: Vec<RenderedEnvironmentFold>,
    last_inline_applied: Vec<InlineConceal>,
    refresh_task: Option<Task<()>>,
    env_refresh_task: Option<Task<()>>,
}

impl LatexCitations {
    pub(super) fn register(
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        if cx.try_global::<CitationSettings>().is_none() {
            cx.set_global(CitationSettings::load());
        }

        let project = workspace.project().clone();
        // Read the initial active item directly from `workspace` because `register`
        // runs while `Workspace` is already leased for update.
        let initial_active = active_latex_editor(workspace, cx);
        let workspace_handle = cx.entity();
        let controller = cx.new(|cx: &mut Context<Self>| {
            let project_subscription = cx.subscribe_in(&project, window, |this, _, event, _, cx| {
                if let project::Event::WorktreeUpdatedEntries(worktree, changes) = event
                    && this
                        .active_source
                        .as_ref()
                        .is_some_and(|source| source.worktree_id == *worktree)
                    && changes.iter().any(|(path, _, _)| {
                        path.extension().is_some_and(|ext| {
                            ext.eq_ignore_ascii_case("bib") || ext.eq_ignore_ascii_case("aux")
                        })
                    })
                {
                    this.parsed_cache = None;
                    this.schedule_refresh(true, true, cx);
                }
            });
            let mut this = Self {
                workspace: workspace_handle.downgrade(),
                project,
                active_editor: None,
                active_source: None,
                _editor_subscription: None,
                _project_subscription: project_subscription,
                bib_cache: HashMap::new(),
                aux_cache: HashMap::new(),
                parsed_cache: None,
                last_applied: Vec::new(),
                last_env_applied: Vec::new(),
                last_inline_applied: Vec::new(),
                refresh_task: None,
                env_refresh_task: None,
            };
            cx.subscribe_in(
                &workspace_handle,
                window,
                |this, workspace, event, window, cx| {
                    if matches!(event, workspace::Event::ActiveItemChanged) {
                        let active = workspace.read_with(cx, active_latex_editor);
                        this.set_active_editor(active, window, cx);
                    }
                },
            )
            .detach();
            this.set_active_editor(initial_active, window, cx);
            this
        });

        let toggle_concealment = controller.clone();
        workspace.register_action(move |_, _: &ToggleCitationConcealment, _, cx| {
            let mut settings = CitationSettings::get(cx);
            settings.conceal_citations = !settings.conceal_citations;
            cx.set_global(settings);
            settings.save(cx);
            toggle_concealment.update(cx, |this, cx| this.schedule_refresh(false, true, cx));
        });

        let toggle_pill = controller.downgrade();
        workspace.register_action(move |_, _: &ToggleCitationPill, _, cx| {
            let mut settings = CitationSettings::get(cx);
            settings.citation_pill = !settings.citation_pill;
            cx.set_global(settings);
            settings.save(cx);
            toggle_pill
                .update(cx, |this, cx| this.schedule_refresh(false, true, cx))
                .log_err();
        });

        let toggle_numeric = controller.downgrade();
        workspace.register_action(move |_, _: &ToggleNumericCitations, _, cx| {
            let mut settings = CitationSettings::get(cx);
            settings.numeric_citations = !settings.numeric_citations;
            cx.set_global(settings);
            settings.save(cx);
            toggle_numeric
                .update(cx, |this, cx| this.schedule_refresh(false, true, cx))
                .log_err();
        });

        let toggle_env_folds = controller.downgrade();
        workspace.register_action(move |_, _: &ToggleEnvironmentFolds, _, cx| {
            let mut settings = CitationSettings::get(cx);
            settings.fold_environments = !settings.fold_environments;
            cx.set_global(settings);
            settings.save(cx);
            toggle_env_folds
                .update(cx, |this, cx| this.schedule_env_refresh(false, true, cx))
                .log_err();
        });

        let fold_env_at_cursor = controller.downgrade();
        workspace.register_action(move |_, _: &FoldEnvironmentAtCursor, _, cx| {
            fold_env_at_cursor
                .update(cx, |this, cx| this.fold_environment_at_cursor(cx))
                .log_err();
        });

        let toggle_env_pill = controller.downgrade();
        workspace.register_action(move |_, _: &ToggleEnvironmentFoldPill, _, cx| {
            let mut settings = CitationSettings::get(cx);
            settings.fold_env_pill = !settings.fold_env_pill;
            cx.set_global(settings);
            settings.save(cx);
            toggle_env_pill
                .update(cx, |this, cx| this.schedule_env_refresh(false, true, cx))
                .log_err();
        });

        let toggle_env_lines = controller.downgrade();
        workspace.register_action(move |_, _: &ToggleEnvironmentFoldLineCount, _, cx| {
            let mut settings = CitationSettings::get(cx);
            settings.fold_env_line_count = !settings.fold_env_line_count;
            cx.set_global(settings);
            settings.save(cx);
            toggle_env_lines
                .update(cx, |this, cx| this.schedule_env_refresh(false, true, cx))
                .log_err();
        });

        let toggle_refs = controller.downgrade();
        workspace.register_action(move |_, _: &ToggleReferenceConcealment, _, cx| {
            let mut settings = CitationSettings::get(cx);
            settings.conceal_references = !settings.conceal_references;
            cx.set_global(settings);
            settings.save(cx);
            toggle_refs
                .update(cx, |this, cx| this.schedule_refresh(false, true, cx))
                .log_err();
        });

        let toggle_headings = controller.downgrade();
        workspace.register_action(move |_, _: &ToggleHeadingAndItemConcealment, _, cx| {
            let mut settings = CitationSettings::get(cx);
            settings.conceal_headings_and_items = !settings.conceal_headings_and_items;
            cx.set_global(settings);
            settings.save(cx);
            toggle_headings
                .update(cx, |this, cx| this.schedule_refresh(false, true, cx))
                .log_err();
        });

        let toggle_formatting = controller.downgrade();
        workspace.register_action(move |_, _: &ToggleFormattingConcealment, _, cx| {
            let mut settings = CitationSettings::get(cx);
            settings.conceal_formatting = !settings.conceal_formatting;
            cx.set_global(settings);
            settings.save(cx);
            toggle_formatting
                .update(cx, |this, cx| this.schedule_refresh(false, true, cx))
                .log_err();
        });
    }

    fn set_active_editor(
        &mut self,
        active: Option<(Entity<Editor>, ProjectPath)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((editor, source)) = active else {
            self.active_editor = None;
            self.active_source = None;
            self._editor_subscription = None;
            self.parsed_cache = None;
            self.last_applied.clear();
            self.last_env_applied.clear();
            self.last_inline_applied.clear();
            self.refresh_task = None;
            self.env_refresh_task = None;
            return;
        };

        if self.active_editor.as_ref() == Some(&editor)
            && self.active_source.as_ref() == Some(&source)
        {
            return;
        }

        self.active_editor = Some(editor.clone());
        self.active_source = Some(source);
        self.parsed_cache = None;
        self.last_applied.clear();
        self.last_env_applied.clear();
        self.last_inline_applied.clear();
        self._editor_subscription = Some(cx.subscribe_in(
            &editor,
            window,
            |this, _, event, _, cx| match event {
                EditorEvent::BufferEdited | EditorEvent::Saved => {
                    this.parsed_cache = None;
                    this.schedule_refresh(true, true, cx);
                    this.schedule_env_refresh(true, false, cx);
                }
                EditorEvent::SelectionsChanged { local: true } => {
                    this.schedule_refresh(false, false, cx);
                }
                _ => {}
            },
        ));
        self.schedule_refresh(false, true, cx);
        self.schedule_env_refresh(false, false, cx);
    }

    fn schedule_env_refresh(&mut self, debounce: bool, include_cursor: bool, cx: &mut Context<Self>) {
        let Some(editor) = self.active_editor.clone() else {
            return;
        };

        let settings = CitationSettings::get(cx);
        if !settings.fold_environments {
            self.env_refresh_task = None;
            if !self.last_env_applied.is_empty() {
                clear_folds_of_type::<LatexEnvironmentFold>(&editor, cx);
                self.last_env_applied.clear();
                self.schedule_refresh(false, false, cx);
            }
            return;
        }

        self.env_refresh_task = Some(cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(UPDATE_DELAY).await;
            }

            let (text, selections) = editor.read_with(cx, |editor, cx| {
                let buffer = editor.buffer().read(cx).snapshot(cx);
                if buffer.len().0 > MAX_SOURCE_BYTES {
                    return (None, Vec::new());
                }
                let text = buffer.text();
                let selections = editor
                    .selections
                    .disjoint_anchor_ranges()
                    .map(|range| {
                        let start = range.start.to_offset(&buffer).0;
                        let end = range.end.to_offset(&buffer).0;
                        start.min(end)..start.max(end)
                    })
                    .collect::<Vec<_>>();
                (Some(text), selections)
            });

            let Some(text) = text else {
                return;
            };
            let text_len = text.len();
            let pill = settings.fold_env_pill;
            let show_line_count = settings.fold_env_line_count;

            let rendered = cx
                .background_spawn(async move {
                    let envs = parse_foldable_environments(&text);
                    outermost_environments(&envs)
                        .into_iter()
                        .filter(|env| {
                            include_cursor
                                || !selections.iter().any(|selection| {
                                    selection.start <= env.range.end
                                        && selection.end >= env.range.start
                                })
                        })
                        .map(|env| RenderedEnvironmentFold {
                            label: format_environment_label(&env, show_line_count).into(),
                            range: env.range,
                            pill,
                        })
                        .collect::<Vec<_>>()
                })
                .await;

            this.update(cx, |this, cx| {
                if this.active_editor.as_ref() != Some(&editor) {
                    return;
                }
                if this.last_env_applied == rendered {
                    return;
                }
                if apply_environment_folds(&editor, text_len, &rendered, true, cx) {
                    this.last_env_applied = rendered;
                    this.schedule_refresh(false, false, cx);
                }
            })
            .log_err();
        }));
    }

    fn fold_environment_at_cursor(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.active_editor.clone() else {
            return;
        };
        let settings = CitationSettings::get(cx);
        let (text, cursor_offset) = editor.read_with(cx, |editor, cx| {
            let buffer = editor.buffer().read(cx).snapshot(cx);
            if buffer.len().0 > MAX_SOURCE_BYTES {
                return (None, 0);
            }
            let head = editor.selections.newest_anchor().head().to_offset(&buffer).0;
            (Some(buffer.text()), head)
        });
        let Some(text) = text else {
            return;
        };
        let text_len = text.len();
        let envs = parse_foldable_environments(&text);
        let Some(target) = envs
            .into_iter()
            .filter(|env| env.range.start <= cursor_offset && cursor_offset <= env.range.end)
            .min_by_key(|env| env.range.end - env.range.start)
        else {
            return;
        };
        let rendered = vec![RenderedEnvironmentFold {
            label: format_environment_label(&target, settings.fold_env_line_count).into(),
            range: target.range,
            pill: settings.fold_env_pill,
        }];
        apply_environment_folds(&editor, text_len, &rendered, false, cx);
    }

    fn schedule_refresh(&mut self, debounce: bool, reparse: bool, cx: &mut Context<Self>) {
        let Some(editor) = self.active_editor.clone() else {
            return;
        };
        let Some(source) = self.active_source.clone() else {
            return;
        };

        let settings = CitationSettings::get(cx);
        let inline_options = InlineOptions {
            references: settings.conceal_references,
            headings_and_items: settings.conceal_headings_and_items,
            formatting: settings.conceal_formatting,
        };
        let any_inline = inline_options.references
            || inline_options.headings_and_items
            || inline_options.formatting;

        if !settings.conceal_citations && !self.last_applied.is_empty() {
            clear_folds_of_type::<LatexCitationFold>(&editor, cx);
            self.last_applied.clear();
        }
        if !any_inline && !self.last_inline_applied.is_empty() {
            clear_folds_of_type::<LatexInlineFold>(&editor, cx);
            self.last_inline_applied.clear();
        }
        if !settings.conceal_citations && !any_inline {
            self.refresh_task = None;
            return;
        }

        let env_ranges = self
            .last_env_applied
            .iter()
            .map(|env| env.range.clone())
            .collect::<Vec<_>>();

        // Fast path for cursor moves: reuse the cached parse results and only
        // re-filter against the updated selection ranges.
        if !reparse
            && let Some(cache) = self.parsed_cache.clone()
        {
            let selections = editor.read_with(cx, |editor, cx| {
                let buffer = editor.buffer().read(cx).snapshot(cx);
                editor
                    .selections
                    .disjoint_anchor_ranges()
                    .map(|range| {
                        let start = range.start.to_offset(&buffer).0;
                        let end = range.end.to_offset(&buffer).0;
                        start.min(end)..start.max(end)
                    })
                    .collect::<Vec<_>>()
            });
            let (rendered_citations, rendered_inlines) =
                build_rendered(&cache, &selections, &env_ranges, settings);
            if self.last_applied != rendered_citations
                && apply_citation_folds(
                    &editor,
                    cache.text_len,
                    &rendered_citations,
                    &self.workspace,
                    cx,
                )
            {
                self.last_applied = rendered_citations;
            }
            if self.last_inline_applied != rendered_inlines
                && apply_inline_folds(
                    &editor,
                    cache.text_len,
                    &rendered_inlines,
                    &self.workspace,
                    &self.project,
                    &cache.root_source,
                    cx,
                )
            {
                self.last_inline_applied = rendered_inlines;
            }
            return;
        }

        let project = self.project.clone();
        let workspace = self.workspace.clone();
        let mut bib_cache = self.bib_cache.clone();
        let mut aux_cache = self.aux_cache.clone();

        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(UPDATE_DELAY).await;
            }

            let result = async {
                let (text, selections) = editor.read_with(cx, |editor, cx| {
                    let buffer = editor.buffer().read(cx).snapshot(cx);
                    let len = buffer.len().0;
                    if len > MAX_SOURCE_BYTES {
                        return (None, Vec::new());
                    }
                    let text = buffer.text();
                    let selections = editor
                        .selections
                        .disjoint_anchor_ranges()
                        .map(|range| {
                            let start = range.start.to_offset(&buffer).0;
                            let end = range.end.to_offset(&buffer).0;
                            start.min(end)..start.max(end)
                        })
                        .collect::<Vec<_>>();
                    (Some(text), selections)
                });

                let Some(text) = text else {
                    return Ok::<_, anyhow::Error>((
                        None,
                        Vec::new(),
                        Vec::new(),
                        bib_cache,
                        aux_cache,
                    ));
                };
                let text_len = text.len();

                let citations = if settings.conceal_citations {
                    cx.background_spawn({
                        let text = text.clone();
                        async move { parse_citations(&text) }
                    })
                    .await
                } else {
                    Vec::new()
                };

                let needs_bib = !citations.is_empty();
                let needs_aux = (settings.numeric_citations && !citations.is_empty())
                    || inline_options.references;

                let mut merged_entries: HashMap<String, BibEntry> = HashMap::new();
                let mut bib_locations: HashMap<String, (PathBuf, u32)> = HashMap::new();
                let mut aux_data = AuxData::default();
                let mut root_source = source.clone();

                if (needs_bib || needs_aux)
                    && let Some(fs) = project.read_with(cx, |project, _| {
                        project.is_local().then(|| project.fs().clone())
                    })
                {
                    let root = resolve_root(&project, source.clone(), None, cx)
                        .await
                        .unwrap_or_else(|_| source.clone());
                    root_source = root.clone();
                    let root_text = if root == source {
                        text.clone()
                    } else {
                        read_source(&project, &root, cx).await.unwrap_or_default()
                    };

                    let (bib_paths, aux_path) = project.read_with(cx, |project, cx| {
                        let source_abs = project.absolute_path(&source, cx);
                        let root_abs = project.absolute_path(&root, cx);
                        let base = root_abs
                            .as_deref()
                            .and_then(Path::parent)
                            .or_else(|| source_abs.as_deref().and_then(Path::parent));

                        let mut bib_paths = Vec::new();
                        if needs_bib && let Some(base) = base {
                            let mut raw_paths = parse_bibliography_paths(&root_text);
                            if root != source {
                                raw_paths.extend(parse_bibliography_paths(&text));
                            }
                            for raw in raw_paths {
                                if let Some(resolved) = resolve_bib_path(base, &raw)
                                    && !bib_paths.contains(&resolved)
                                {
                                    bib_paths.push(resolved);
                                }
                            }
                        }

                        let aux_path = root_abs.map(|path| path.with_extension("aux"));
                        (bib_paths, aux_path)
                    });

                    for bib_path in bib_paths {
                        let Ok(Some(metadata)) = fs.metadata(&bib_path).await else {
                            continue;
                        };
                        if metadata.is_dir
                            || metadata.is_fifo
                            || metadata.len > MAX_SUPPORT_FILE_BYTES
                        {
                            continue;
                        }
                        let needs_load = bib_cache
                            .get(&bib_path)
                            .is_none_or(|(cached_mtime, _)| *cached_mtime != metadata.mtime);
                        if needs_load {
                            let Ok(contents) = fs.load(&bib_path).await else {
                                continue;
                            };
                            let parsed = cx
                                .background_spawn(async move { parse_bibtex(&contents) })
                                .await;
                            bib_cache.insert(bib_path.clone(), (metadata.mtime, parsed));
                        }
                        if let Some((_, cached)) = bib_cache.get(&bib_path) {
                            for (key, value) in cached {
                                bib_locations
                                    .entry(key.clone())
                                    .or_insert_with(|| (bib_path.clone(), value.row));
                                merged_entries.insert(key.clone(), value.clone());
                            }
                        }
                    }

                    if needs_aux
                        && let Some(aux_path) = aux_path
                        && let Ok(Some(metadata)) = fs.metadata(&aux_path).await
                        && !metadata.is_dir
                        && !metadata.is_fifo
                        && metadata.len <= MAX_SUPPORT_FILE_BYTES
                    {
                        let needs_load = aux_cache
                            .get(&aux_path)
                            .is_none_or(|(cached_mtime, _)| *cached_mtime != metadata.mtime);
                        if needs_load
                            && let Ok(contents) = fs.load(&aux_path).await
                        {
                            let parsed = cx
                                .background_spawn(async move {
                                    AuxData {
                                        bibcites: parse_aux_bibcites(&contents),
                                        labels: parse_aux_labels(&contents),
                                    }
                                })
                                .await;
                            aux_cache.insert(aux_path.clone(), (metadata.mtime, parsed));
                        }
                        if let Some((_, cached)) = aux_cache.get(&aux_path) {
                            aux_data = cached.clone();
                        }
                    }
                }

                let inlines = if any_inline {
                    let labels = aux_data.labels.clone();
                    cx.background_spawn(async move {
                        parse_inline_conceals(&text, inline_options, &labels)
                    })
                    .await
                } else {
                    Vec::new()
                };

                let cache = ParsedBufferCache {
                    text_len,
                    root_source,
                    citations,
                    inlines,
                    bib_entries: merged_entries,
                    bib_locations,
                    aux_data,
                };
                let (rendered_citations, rendered_inlines) =
                    build_rendered(&cache, &selections, &env_ranges, settings);

                Ok((
                    Some(cache),
                    rendered_citations,
                    rendered_inlines,
                    bib_cache,
                    aux_cache,
                ))
            }
            .await;

            let Some((cache, rendered, rendered_inlines, new_bib_cache, new_aux_cache)) =
                result.log_err()
            else {
                return;
            };
            this.update(cx, |this, cx| {
                this.bib_cache = new_bib_cache;
                this.aux_cache = new_aux_cache;
                if this.active_editor.as_ref() != Some(&editor) {
                    return;
                }
                let Some(cache) = cache else {
                    this.parsed_cache = None;
                    return;
                };
                let text_len = cache.text_len;
                let root_source = cache.root_source.clone();
                this.parsed_cache = Some(cache);
                if this.last_applied != rendered
                    && apply_citation_folds(&editor, text_len, &rendered, &workspace, cx)
                {
                    this.last_applied = rendered;
                }
                if this.last_inline_applied != rendered_inlines
                    && apply_inline_folds(
                        &editor,
                        text_len,
                        &rendered_inlines,
                        &workspace,
                        &project,
                        &root_source,
                        cx,
                    )
                {
                    this.last_inline_applied = rendered_inlines;
                }
            })
            .log_err();
        }));
    }
}

fn build_rendered(
    cache: &ParsedBufferCache,
    selections: &[Range<usize>],
    env_ranges: &[Range<usize>],
    settings: CitationSettings,
) -> (Vec<RenderedCitation>, Vec<InlineConceal>) {
    let citation_ranges = cache
        .citations
        .iter()
        .map(|span| span.range.clone())
        .collect::<Vec<_>>();

    let rendered_citations = cache
        .citations
        .iter()
        .filter(|span| {
            !selections.iter().any(|selection| {
                selection.start <= span.range.end && selection.end >= span.range.start
            }) && !env_ranges
                .iter()
                .any(|env| span.range.start < env.end && span.range.end > env.start)
        })
        .map(|span| {
            let (label, has_missing) = format_citation(
                span,
                &cache.bib_entries,
                &cache.aux_data.bibcites,
                settings.numeric_citations,
            );
            let bib_target = span
                .keys
                .first()
                .and_then(|key| cache.bib_locations.get(key).cloned());
            let keys_joined = span.keys.join(", ");
            let tooltip = if bib_target.is_some() {
                format!("{keys_joined} · Click to edit · Cmd+click to open .bib")
            } else if has_missing {
                format!("{keys_joined} · missing BibTeX entry · Click to edit")
            } else {
                format!("{keys_joined} · Click to edit")
            };
            RenderedCitation {
                range: span.range.clone(),
                label: label.into(),
                tooltip: tooltip.into(),
                bib_target,
                has_missing,
                pill: settings.citation_pill,
            }
        })
        .collect::<Vec<_>>();

    let rendered_inlines = cache
        .inlines
        .iter()
        .filter(|item| {
            !selections.iter().any(|selection| {
                selection.start <= item.range.end && selection.end >= item.range.start
            }) && !citation_ranges
                .iter()
                .any(|cite| item.range.start < cite.end && item.range.end > cite.start)
                && !env_ranges
                    .iter()
                    .any(|env| item.range.start < env.end && item.range.end > env.start)
        })
        .cloned()
        .collect::<Vec<_>>();

    (rendered_citations, rendered_inlines)
}

fn jump_to_bib_target(
    workspace: &WeakEntity<Workspace>,
    path: PathBuf,
    row: u32,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    let open = workspace.update(cx, |workspace, cx| {
        workspace.open_abs_path(path, OpenOptions::default(), window, cx)
    });
    window
        .spawn(cx, async move |cx| {
            if let Some(editor) = open.await?.downcast::<Editor>() {
                editor.update_in(cx, |editor, window, cx| {
                    editor.go_to_singleton_buffer_point(Point::new(row, 0), window, cx);
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

fn jump_to_label(
    workspace: &WeakEntity<Workspace>,
    project: &Entity<Project>,
    root: ProjectPath,
    target_key: String,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace) = workspace.upgrade() else {
        return;
    };
    let project = project.clone();
    window
        .spawn(cx, async move |cx| {
            let mut visited = HashSet::new();
            let mut stack = vec![(root, 0usize)];
            while let Some((path, depth)) = stack.pop() {
                if visited.len() >= 256 || !visited.insert(path.clone()) {
                    continue;
                }
                let Ok(text) = read_source(&project, &path, cx).await else {
                    continue;
                };
                if let Some(row) = find_label_row(&text, &target_key) {
                    let open = workspace.update_in(cx, |workspace, window, cx| {
                        workspace.open_path(path, None, true, window, cx)
                    })?;
                    if let Some(editor) = open.await?.downcast::<Editor>() {
                        editor.update_in(cx, |editor, window, cx| {
                            editor.go_to_singleton_buffer_point(Point::new(row, 0), window, cx);
                        })?;
                    }
                    return anyhow::Ok(());
                }
                if depth < 32 {
                    let includes = parse_includes(&text);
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
                                stack.push((child, depth + 1));
                            }
                        }
                    }
                }
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

fn active_latex_editor(workspace: &Workspace, cx: &App) -> Option<(Entity<Editor>, ProjectPath)> {
    let item = workspace.active_item(cx)?;
    let source = source_path(item.as_ref(), cx)?;
    let editor = item.downcast::<Editor>()?;
    Some((editor, source))
}

fn resolve_bib_path(base: &Path, raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() || trimmed.contains(['\\', '{', '}', '%', '#', '\n', '\r']) {
        return None;
    }
    let mut path = normalize_lexically(&base.join(trimmed)).ok()?;
    if path.extension().is_none() {
        path.set_extension("bib");
    }
    path.extension()?
        .eq_ignore_ascii_case("bib")
        .then_some(path)
}

fn clear_folds_of_type<T: 'static>(editor: &Entity<Editor>, cx: &mut App) {
    let type_id = TypeId::of::<T>();
    let display_map = editor.read(cx).display_map.clone();
    display_map.update(cx, |display_map, cx| {
        let snapshot = display_map.snapshot(cx);
        let existing = snapshot
            .folds_in_range(MultiBufferOffset(0)..snapshot.buffer_snapshot().len())
            .filter_map(|fold| {
                (fold.placeholder.type_tag == Some(type_id))
                    .then_some(fold.range.start..fold.range.end)
            })
            .collect::<Vec<_>>();
        if !existing.is_empty() {
            display_map.remove_folds_with_type(existing, type_id, cx);
        }
    });
    editor.update(cx, |_, cx| cx.notify());
}

fn apply_environment_folds(
    editor: &Entity<Editor>,
    expected_len: usize,
    folds: &[RenderedEnvironmentFold],
    replace_existing: bool,
    cx: &mut App,
) -> bool {
    let type_id = TypeId::of::<LatexEnvironmentFold>();
    let display_map = editor.read(cx).display_map.clone();
    let editor_weak = editor.downgrade();

    let applied = display_map.update(cx, |display_map, cx| {
        let snapshot = display_map.snapshot(cx);
        let buffer_snapshot = snapshot.buffer_snapshot();
        let buffer_len = buffer_snapshot.len().0;
        if buffer_len != expected_len && !folds.is_empty() {
            return false;
        }

        if replace_existing {
            let existing = snapshot
                .folds_in_range(MultiBufferOffset(0)..buffer_snapshot.len())
                .filter_map(|fold| {
                    (fold.placeholder.type_tag == Some(type_id))
                        .then_some(fold.range.start..fold.range.end)
                })
                .collect::<Vec<_>>();
            if !existing.is_empty() {
                display_map.remove_folds_with_type(existing, type_id, cx);
            }
        }

        let creases = folds
            .iter()
            .filter_map(|env_fold| {
                if env_fold.range.end > buffer_len || env_fold.range.start >= env_fold.range.end {
                    return None;
                }
                let range: Range<Anchor> =
                    buffer_snapshot.anchor_after(MultiBufferOffset(env_fold.range.start))
                        ..buffer_snapshot.anchor_before(MultiBufferOffset(env_fold.range.end));
                let label = env_fold.label.clone();
                let pill = env_fold.pill;
                let editor_weak = editor_weak.clone();

                let placeholder = FoldPlaceholder {
                    render: Arc::new(move |fold_id, fold_range, cx| {
                        let editor_weak = editor_weak.clone();
                        let font = ThemeSettings::get_global(cx).buffer_font.clone();
                        let base_color = cx
                            .theme()
                            .syntax()
                            .style_for_name("type")
                            .and_then(|style| style.color)
                            .or_else(|| {
                                cx.theme()
                                    .syntax()
                                    .style_for_name("keyword")
                                    .and_then(|style| style.color)
                            })
                            .unwrap_or_else(|| cx.theme().colors().text_muted);

                        div()
                            .id(fold_id)
                            .font(font)
                            .text_color(base_color)
                            .when(pill, |this| {
                                this.bg(base_color.opacity(0.12))
                                    .hover(|style| style.bg(base_color.opacity(0.20)))
                                    .px(px(4.))
                                    .rounded_xs()
                            })
                            .cursor_pointer()
                            .tooltip(Tooltip::text("Click to expand"))
                            .child(label.clone())
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, _, cx| {
                                editor_weak
                                    .update(cx, |editor, cx| {
                                        editor.unfold_ranges(
                                            &[fold_range.start..fold_range.end],
                                            true,
                                            false,
                                            cx,
                                        );
                                        cx.stop_propagation();
                                    })
                                    .log_err();
                            })
                            .into_any_element()
                    }),
                    constrain_width: false,
                    merge_adjacent: false,
                    type_tag: Some(type_id),
                    collapsed_text: None,
                };
                Some(Crease::simple(range, placeholder))
            })
            .collect::<Vec<_>>();

        if !creases.is_empty() {
            display_map.fold(creases, cx);
        }
        true
    });
    if applied {
        editor.update(cx, |_, cx| cx.notify());
    }
    applied
}

fn apply_citation_folds(
    editor: &Entity<Editor>,
    expected_len: usize,
    citations: &[RenderedCitation],
    workspace: &WeakEntity<Workspace>,
    cx: &mut App,
) -> bool {
    let type_id = TypeId::of::<LatexCitationFold>();
    let display_map = editor.read(cx).display_map.clone();
    let editor_weak = editor.downgrade();

    let applied = display_map.update(cx, |display_map, cx| {
        let snapshot = display_map.snapshot(cx);
        let buffer_snapshot = snapshot.buffer_snapshot();
        let buffer_len = buffer_snapshot.len().0;
        if buffer_len != expected_len && !citations.is_empty() {
            return false;
        }

        let existing = snapshot
            .folds_in_range(MultiBufferOffset(0)..buffer_snapshot.len())
            .filter_map(|fold| {
                (fold.placeholder.type_tag == Some(type_id))
                    .then_some(fold.range.start..fold.range.end)
            })
            .collect::<Vec<_>>();
        if !existing.is_empty() {
            display_map.remove_folds_with_type(existing, type_id, cx);
        }

        let creases = citations
            .iter()
            .filter_map(|citation| {
                if citation.range.end > buffer_len || citation.range.start >= citation.range.end {
                    return None;
                }
                let range: Range<Anchor> =
                    buffer_snapshot.anchor_after(MultiBufferOffset(citation.range.start))
                        ..buffer_snapshot.anchor_before(MultiBufferOffset(citation.range.end));
                let label = citation.label.clone();
                let tooltip = citation.tooltip.clone();
                let bib_target = citation.bib_target.clone();
                let has_missing = citation.has_missing;
                let pill = citation.pill;
                let editor_weak = editor_weak.clone();
                let workspace = workspace.clone();

                let placeholder = FoldPlaceholder {
                    render: Arc::new(move |fold_id, fold_range, cx| {
                        let editor_weak = editor_weak.clone();
                        let workspace = workspace.clone();
                        let bib_target = bib_target.clone();
                        let font = ThemeSettings::get_global(cx).buffer_font.clone();
                        let base_color = if has_missing {
                            cx.theme().status().warning
                        } else {
                            cx.theme()
                                .syntax()
                                .style_for_name("link_text")
                                .and_then(|style| style.color)
                                .or_else(|| {
                                    cx.theme()
                                        .syntax()
                                        .style_for_name("label")
                                        .and_then(|style| style.color)
                                })
                                .unwrap_or_else(|| cx.theme().colors().text_accent)
                        };

                        div()
                            .id(fold_id)
                            .font(font)
                            .text_color(base_color)
                            .when(pill, |this| {
                                this.bg(base_color.opacity(0.14))
                                    .hover(|style| style.bg(base_color.opacity(0.22)))
                                    .px(px(2.))
                                    .rounded_xs()
                            })
                            .cursor_pointer()
                            .tooltip(Tooltip::text(tooltip.clone()))
                            .child(label.clone())
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |event: &ClickEvent, window, cx| {
                                if event.modifiers().secondary(cx)
                                    && let Some((path, row)) = bib_target.clone()
                                {
                                    jump_to_bib_target(&workspace, path, row, window, cx);
                                    cx.stop_propagation();
                                    return;
                                }
                                editor_weak
                                    .update(cx, |editor, cx| {
                                        editor.unfold_ranges(
                                            &[fold_range.start..fold_range.end],
                                            true,
                                            false,
                                            cx,
                                        );
                                        cx.stop_propagation();
                                    })
                                    .log_err();
                            })
                            .into_any_element()
                    }),
                    constrain_width: false,
                    merge_adjacent: false,
                    type_tag: Some(type_id),
                    collapsed_text: None,
                };
                Some(Crease::simple(range, placeholder))
            })
            .collect::<Vec<_>>();

        if !creases.is_empty() {
            display_map.fold(creases, cx);
        }
        true
    });
    if applied {
        editor.update(cx, |_, cx| cx.notify());
    }
    applied
}

fn apply_inline_folds(
    editor: &Entity<Editor>,
    expected_len: usize,
    items: &[InlineConceal],
    workspace: &WeakEntity<Workspace>,
    project: &Entity<Project>,
    root_source: &ProjectPath,
    cx: &mut App,
) -> bool {
    let type_id = TypeId::of::<LatexInlineFold>();
    let display_map = editor.read(cx).display_map.clone();
    let editor_weak = editor.downgrade();

    let applied = display_map.update(cx, |display_map, cx| {
        let snapshot = display_map.snapshot(cx);
        let buffer_snapshot = snapshot.buffer_snapshot();
        let buffer_len = buffer_snapshot.len().0;
        if buffer_len != expected_len && !items.is_empty() {
            return false;
        }

        let existing = snapshot
            .folds_in_range(MultiBufferOffset(0)..buffer_snapshot.len())
            .filter_map(|fold| {
                (fold.placeholder.type_tag == Some(type_id))
                    .then_some(fold.range.start..fold.range.end)
            })
            .collect::<Vec<_>>();
        if !existing.is_empty() {
            display_map.remove_folds_with_type(existing, type_id, cx);
        }

        let creases = items
            .iter()
            .filter_map(|item| {
                if item.range.end > buffer_len || item.range.start >= item.range.end {
                    return None;
                }
                let range: Range<Anchor> =
                    buffer_snapshot.anchor_after(MultiBufferOffset(item.range.start))
                        ..buffer_snapshot.anchor_before(MultiBufferOffset(item.range.end));
                let content = item.content.clone();
                let editor_weak = editor_weak.clone();
                let workspace = workspace.clone();
                let project = project.clone();
                let root_source = root_source.clone();

                let placeholder = FoldPlaceholder {
                    render: Arc::new(move |fold_id, fold_range, cx| {
                        let editor_weak = editor_weak.clone();
                        let workspace = workspace.clone();
                        let project = project.clone();
                        let root_source = root_source.clone();
                        let font = ThemeSettings::get_global(cx).buffer_font.clone();
                        let mut ref_target: Option<String> = None;
                        let element = match &content {
                            InlineContent::Reference {
                                label,
                                keys,
                                page,
                                has_missing,
                            } => {
                                ref_target = keys.first().cloned();
                                let base_color = if *has_missing {
                                    cx.theme().status().warning
                                } else {
                                    cx.theme()
                                        .syntax()
                                        .style_for_name("string.special")
                                        .and_then(|style| style.color)
                                        .or_else(|| {
                                            cx.theme()
                                                .syntax()
                                                .style_for_name("enum")
                                                .and_then(|style| style.color)
                                        })
                                        .unwrap_or_else(|| cx.theme().status().success)
                                };
                                let keys_joined = keys.join(", ");
                                let tooltip = match (has_missing, page) {
                                    (true, _) => {
                                        format!("{keys_joined} · undefined label · Click to edit")
                                    }
                                    (false, Some(page)) => {
                                        format!(
                                            "{keys_joined} · p. {page} · Click to edit · Cmd+click to jump"
                                        )
                                    }
                                    (false, None) => {
                                        format!("{keys_joined} · Click to edit · Cmd+click to jump")
                                    }
                                };
                                div()
                                    .id(fold_id)
                                    .font(font)
                                    .text_color(base_color)
                                    .bg(base_color.opacity(0.14))
                                    .hover(|style| style.bg(base_color.opacity(0.22)))
                                    .px(px(2.))
                                    .rounded_xs()
                                    .tooltip(Tooltip::text(tooltip))
                                    .child(SharedString::from(label.clone()))
                            }
                            InlineContent::Heading {
                                level,
                                number,
                                title,
                            } => {
                                let base_color = cx
                                    .theme()
                                    .syntax()
                                    .style_for_name("title")
                                    .and_then(|style| style.color)
                                    .or_else(|| {
                                        cx.theme()
                                            .syntax()
                                            .style_for_name("keyword")
                                            .and_then(|style| style.color)
                                    })
                                    .unwrap_or_else(|| cx.theme().colors().text_accent);
                                let display = match number {
                                    Some(number) => format!("{number}  {title}"),
                                    None => title.clone(),
                                };
                                let tint = if *level <= 2 { 0.10 } else { 0.06 };
                                div()
                                    .id(fold_id)
                                    .font(font)
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(base_color)
                                    .bg(base_color.opacity(tint))
                                    .hover(|style| style.bg(base_color.opacity(tint + 0.08)))
                                    .px(px(3.))
                                    .rounded_xs()
                                    .child(SharedString::from(display))
                            }
                            InlineContent::Item { label } => {
                                let accent = cx.theme().colors().text_accent;
                                match label {
                                    Some(label) => div()
                                        .id(fold_id)
                                        .font(font)
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(accent)
                                        .child(SharedString::from(label.clone())),
                                    None => div()
                                        .id(fold_id)
                                        .font(font)
                                        .text_color(accent)
                                        .child("•"),
                                }
                            }
                            InlineContent::Formatted { runs } => {
                                let text_color = cx.theme().colors().text;
                                let code_bg = cx.theme().colors().element_background;
                                h_flex()
                                    .id(fold_id)
                                    .font(font)
                                    .text_color(text_color)
                                    .children(runs.iter().map(|run| {
                                        div()
                                            .when(run.bold, |this| {
                                                this.font_weight(FontWeight::BOLD)
                                            })
                                            .when(run.italic, |this| this.italic())
                                            .when(run.underline, |this| this.underline())
                                            .when(run.monospace, |this| {
                                                this.bg(code_bg).px(px(2.)).rounded_xs()
                                            })
                                            .child(SharedString::from(run.text.clone()))
                                    }))
                            }
                        };

                        element
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |event: &ClickEvent, window, cx| {
                                if event.modifiers().secondary(cx)
                                    && let Some(target_key) = ref_target.clone()
                                {
                                    jump_to_label(
                                        &workspace,
                                        &project,
                                        root_source.clone(),
                                        target_key,
                                        window,
                                        cx,
                                    );
                                    cx.stop_propagation();
                                    return;
                                }
                                editor_weak
                                    .update(cx, |editor, cx| {
                                        editor.unfold_ranges(
                                            &[fold_range.start..fold_range.end],
                                            true,
                                            false,
                                            cx,
                                        );
                                        cx.stop_propagation();
                                    })
                                    .log_err();
                            })
                            .into_any_element()
                    }),
                    constrain_width: false,
                    merge_adjacent: false,
                    type_tag: Some(type_id),
                    collapsed_text: None,
                };
                Some(Crease::simple(range, placeholder))
            })
            .collect::<Vec<_>>();

        if !creases.is_empty() {
            display_map.fold(creases, cx);
        }
        true
    });
    if applied {
        editor.update(cx, |_, cx| cx.notify());
    }
    applied
}
