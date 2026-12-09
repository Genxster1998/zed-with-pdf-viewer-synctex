use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context as _, Result, ensure};
use editor::Editor;
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, TaskExt as _, Window};
use project::{Project, ProjectPath};
use util::paths::normalize_lexically;
use workspace::{ItemHandle, Pane, Toast, Workspace, notifications::NotificationId};

use super::latex_outline::LatexOutline;

pub(super) const MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;
pub(super) const UPDATE_DELAY: Duration = Duration::from_millis(250);

pub(super) fn source_path(item: &dyn ItemHandle, cx: &App) -> Option<ProjectPath> {
    let editor = item.downcast::<Editor>()?;
    let path = item.project_path(cx)?;
    let project = editor.read(cx).project()?.read(cx);
    let absolute = project.absolute_path(&path, cx)?;
    absolute
        .extension()?
        .eq_ignore_ascii_case("tex")
        .then_some(path)
}

pub(super) fn build_or_preview(
    workspace: &mut Workspace,
    source: ProjectPath,
    pane: Entity<Pane>,
    build: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let cached_root = workspace
        .panel::<LatexOutline>(cx)
        .and_then(|outline| outline.read(cx).root_for_source(&source));
    let pane = pane.downgrade();
    cx.spawn_in(window, async move |workspace, cx| {
        let result = async {
            let root = resolve_root(&project, source, cached_root, cx).await?;
            if build {
                let buffer = project.update(cx, |project, cx| project.open_buffer(root, cx)).await?;
                workspace.update_in(cx, |workspace, window, cx| {
                    tasks_ui::choose_file_task(workspace, buffer, "latex-build", "Build LaTeX", window, cx)
                })?.await?;
            } else {
                let pdf = project.read_with(cx, |project, cx| {
                    project.absolute_path(&root, cx).map(|source| source.with_extension("pdf"))
                }).context("Could not resolve the LaTeX output path")?;
                ensure!(
                    pdf_exists(&project, &pdf, cx).await?,
                    "Couldn't find {}. Build the document first, or use texlab forward search for a custom output path.",
                    pdf.display()
                );
                workspace.update_in(cx, |workspace, window, cx| {
                    let pane = pane.upgrade().context("The source pane was closed")?;
                    Ok::<_, anyhow::Error>(pdf_viewer::open_pdf_on_right(workspace, pdf, pane, window, cx))
                })??.await?;
            }
            anyhow::Ok(())
        }.await;
        if let Err(error) = result {
            workspace.update_in(cx, |workspace, _, cx| {
                workspace.show_toast(Toast::new(
                    NotificationId::unique::<LatexOutline>(),
                    format!("{error:#}"),
                ), cx);
            })?;
        }
        anyhow::Ok(())
    }).detach_and_log_err(cx);
}

async fn pdf_exists(project: &Entity<Project>, pdf: &Path, cx: &mut AsyncApp) -> Result<bool> {
    let fs = project.read_with(cx, |project, _| {
        if project.is_local() {
            Some(project.fs().clone())
        } else {
            None
        }
    });
    if let Some(fs) = fs {
        Ok(fs
            .metadata(pdf)
            .await?
            .is_some_and(|metadata| !metadata.is_dir && !metadata.is_fifo))
    } else {
        Ok(project.read_with(cx, |project, cx| {
            project
                .find_project_path(pdf, cx)
                .and_then(|path| project.entry_for_path(&path, cx))
                .is_some_and(|entry| entry.is_file())
        }))
    }
}

pub(super) async fn resolve_root(
    project: &Entity<Project>,
    mut source: ProjectPath,
    fallback: Option<ProjectPath>,
    cx: &mut AsyncApp,
) -> Result<ProjectPath> {
    let mut visited = std::collections::HashSet::new();
    loop {
        ensure!(
            visited.len() < 16 && visited.insert(source.clone()),
            "Circular or excessively nested % !TeX root directives"
        );
        let text = read_source(project, &source, cx).await?;
        let Some(hint) = root_hint(&text) else {
            return Ok(fallback.filter(|_| visited.len() == 1).unwrap_or(source));
        };
        let parent = project
            .read_with(cx, |project, cx| {
                let absolute = project.absolute_path(&source, cx)?;
                let path = resolve_path(absolute.parent()?, hint)?;
                project.find_project_path(path, cx)
            })
            .with_context(|| format!("LaTeX root {hint} is outside the open project"))?;
        if parent == source {
            return Ok(source);
        }
        source = parent;
    }
}

pub(super) fn resolve_path(base: &Path, name: &str) -> Option<PathBuf> {
    let name = name.trim().trim_matches('"');
    if name.is_empty() || name.contains(['\\', '{', '}', '%', '#', '\n', '\r']) {
        return None;
    }
    let mut path = normalize_lexically(&base.join(name)).ok()?;
    if path.extension().is_none() {
        path.set_extension("tex");
    }
    path.extension()?
        .eq_ignore_ascii_case("tex")
        .then_some(path)
}

fn root_hint(text: &str) -> Option<&str> {
    for line in text.trim_start_matches('\u{feff}').lines().take(64) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(comment) = line.strip_prefix('%') else {
            break;
        };
        if let Some((key, value)) = comment.split_once('=')
            && key.trim().eq_ignore_ascii_case("!tex root")
            && !value.trim().is_empty()
        {
            return Some(value.trim());
        }
    }
    None
}

pub(super) async fn read_source(
    project: &Entity<Project>,
    path: &ProjectPath,
    cx: &mut AsyncApp,
) -> Result<String> {
    let (buffer, fs, absolute) = project.read_with(cx, |project, cx| {
        let buffer = project.buffer_store().read(cx).get_by_path(path);
        let fs = project.is_local().then(|| project.fs().clone());
        (buffer, fs, project.absolute_path(path, cx))
    });
    let buffer = if let Some(buffer) = buffer {
        buffer
    } else if let Some(fs) = fs {
        let absolute = absolute.context("The file is outside the open project")?;
        let metadata = fs
            .metadata(&absolute)
            .await?
            .with_context(|| format!("Couldn't find {}", absolute.display()))?;
        ensure!(
            !metadata.is_dir && !metadata.is_fifo && metadata.len <= MAX_SOURCE_BYTES as u64,
            "Cannot index {} (expected a TeX file of at most 2 MiB)",
            absolute.display()
        );
        let text = fs.load(&absolute).await?;
        ensure!(
            text.len() <= MAX_SOURCE_BYTES,
            "{} exceeds 2 MiB",
            absolute.display()
        );
        return Ok(text);
    } else {
        project.read_with(cx, |project, cx| {
            let entry = project
                .entry_for_path(path, cx)
                .context("Couldn't find the TeX file in the project")?;
            ensure!(
                entry.is_file() && !entry.is_fifo && entry.size <= MAX_SOURCE_BYTES as u64,
                "Expected a TeX file of at most 2 MiB"
            );
            anyhow::Ok(())
        })?;
        project
            .update(cx, |project, cx| project.open_buffer(path.clone(), cx))
            .await?
    };
    let snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
    ensure!(
        snapshot.len() <= MAX_SOURCE_BYTES,
        "The TeX source exceeds 2 MiB"
    );
    cx.background_spawn(async move { Ok(snapshot.text()) })
        .await
}
