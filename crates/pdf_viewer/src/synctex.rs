//! SyncTeX: jumping between LaTeX sources and the PDF they were compiled into.
//!
//! Both directions run the `synctex` command-line tool that comes with TeX Live and
//! MiKTeX. It reads the `.synctex.gz` file that the compiler writes next to the PDF
//! when run with `-synctex=1` (latexmk and texlab builds usually do). In remote
//! projects it runs on the remote machine, over the project's connection.
//! Positions in a PDF are in points from the top-left corner of a page, the same
//! convention as [`PageAnchor`](crate::layout::PageAnchor).

use std::{
    cell::RefCell,
    cmp::Reverse,
    collections::HashSet,
    ffi::OsString,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, SystemTime},
};

use anyhow::{Context as _, Result, bail, ensure};
use editor::{Editor, EditorEvent};
use gpui::{
    App, AppContext as _, Context, Entity, EntityId, Subscription, Task, TaskExt as _, Window,
    actions,
};
use language::Point;
use project::Project;
use remote::{Interactive, RemoteClient};
use util::ResultExt as _;
use workspace::{OpenOptions, OpenVisible, Pane, Toast, Workspace, notifications::NotificationId};

use crate::{pdf_item::LocalPdfVersion, pdf_view::PdfView};

actions!(
    pdf_viewer,
    [
        /// Show the text at the cursor in the PDF compiled from this LaTeX file, using SyncTeX.
        ShowInPdf,
        /// Toggle automatic SyncTeX scrolling in a PDF beside the LaTeX editor.
        ToggleFollowCursor,
    ]
);

/// Where TeX distributions install `synctex`, for when it isn't on `PATH`.
const FALLBACK_DIRS: &[&str] = &[
    "/Library/TeX/texbin",
    "/usr/texbin",
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
];

/// Width of the box shown when SyncTeX reports a point but no enclosing box.
const POINT_BOX_SIZE: f32 = 10.;
/// Boxes taller than this are paragraphs or columns rather than lines of text.
const MAX_LINE_BOX_HEIGHT: f32 = 24.;
/// Height above the baseline of the box shown around a reference point.
const POINT_LINE_HEIGHT: f32 = 10.;

/// A box in the PDF that a source line was typeset into.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PdfBox {
    pub page_index: usize,
    /// Left edge, in points from the page's left edge.
    pub x: f32,
    /// Top edge, in points from the page's top edge.
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// A line of a source file, as reported by `synctex edit`.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceLocation {
    pub path: PathBuf,
    /// Zero-based line number.
    pub row: u32,
}

/// One record of `synctex view` output.
#[derive(Default)]
struct ViewRecord {
    page: Option<usize>,
    x: Option<f32>,
    y: Option<f32>,
    h: Option<f32>,
    v: Option<f32>,
    width: Option<f32>,
    height: Option<f32>,
}

impl ViewRecord {
    fn into_box(self) -> Option<PdfBox> {
        let page_index = self.page?.checked_sub(1)?;
        match (self.h, self.v, self.width, self.height) {
            // `v` is the baseline and the height is counted upwards from it.
            (Some(h), Some(v), Some(width), Some(height))
                if width > 0. && height > 0. && height <= MAX_LINE_BOX_HEIGHT =>
            {
                Some(PdfBox {
                    page_index,
                    x: h,
                    y: v - height,
                    width,
                    height,
                })
            }
            // Some SyncTeX versions report the enclosing column or paragraph, so the
            // line is taken from the reference point, whose `y` is its baseline.
            _ => {
                let (x, y) = (self.x?, self.y?);
                let (left, width) = match (self.h, self.width) {
                    (Some(h), Some(width)) if width > 0. => (h, width),
                    _ => (x - POINT_BOX_SIZE / 2., POINT_BOX_SIZE),
                };
                Some(PdfBox {
                    page_index,
                    x: left,
                    y: y - POINT_LINE_HEIGHT,
                    width,
                    height: POINT_LINE_HEIGHT,
                })
            }
        }
    }
}

/// Parses the records printed by `synctex view`, keeping those on the first record's page.
pub fn parse_view_output(output: &str) -> Vec<PdfBox> {
    let mut records = Vec::new();
    let mut current: Option<ViewRecord> = None;
    for line in output.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key == "Output" {
            records.extend(current.take());
            current = Some(ViewRecord::default());
            continue;
        }
        let Some(record) = current.as_mut() else {
            continue;
        };
        let value = value.trim();
        match key {
            "Page" => record.page = value.parse().ok(),
            "x" => record.x = value.parse().ok(),
            "y" => record.y = value.parse().ok(),
            "h" => record.h = value.parse().ok(),
            "v" => record.v = value.parse().ok(),
            "W" => record.width = value.parse().ok(),
            "H" => record.height = value.parse().ok(),
            _ => {}
        }
    }
    records.extend(current);

    let boxes: Vec<PdfBox> = records
        .into_iter()
        .filter_map(ViewRecord::into_box)
        .collect();
    let Some(first_page) = boxes.first().map(|pdf_box| pdf_box.page_index) else {
        return boxes;
    };
    boxes
        .into_iter()
        .filter(|pdf_box| pdf_box.page_index == first_page)
        .collect()
}

/// Parses the first record printed by `synctex edit`.
pub fn parse_edit_output(output: &str) -> Option<SourceLocation> {
    let mut path = None;
    let mut line = None;
    for output_line in output.lines() {
        if let Some(value) = output_line.strip_prefix("Input:") {
            // SyncTeX reports paths as TeX saw them, such as `/project/./content/a.tex`.
            path.get_or_insert_with(|| Path::new(value.trim()).components().collect::<PathBuf>());
        } else if let Some(value) = output_line.strip_prefix("Line:") {
            if line.is_none() {
                line = value.trim().parse::<u32>().ok();
            }
        }
        if path.is_some() && line.is_some() {
            break;
        }
    }
    Some(SourceLocation {
        path: path?,
        row: line?.saturating_sub(1),
    })
}

fn synctex_executable() -> Result<PathBuf> {
    let name = if cfg!(windows) {
        "synctex.exe"
    } else {
        "synctex"
    };
    let path_dirs = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default();
    path_dirs
        .into_iter()
        .chain(FALLBACK_DIRS.iter().map(PathBuf::from))
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .context("couldn't find the `synctex` command; it comes with TeX distributions such as MacTeX and TeX Live")
}

/// A `synctex` invocation, run on this computer or, for remote projects, on the
/// remote machine.
pub struct SyncTexCommand {
    /// The program to run; `None` runs `synctex` on this computer.
    program: Option<String>,
    args: Vec<OsString>,
    env: Vec<(String, String)>,
}

impl SyncTexCommand {
    /// Runs `synctex` with `args` here, or on the machine behind `remote_client`.
    /// There it goes through the user's login shell, which is where TeX
    /// distributions installed in a home directory usually add themselves to `PATH`.
    fn new(remote_client: Option<&RemoteClient>, args: Vec<OsString>) -> Result<Self> {
        let Some(remote_client) = remote_client else {
            return Ok(Self {
                program: None,
                args,
                env: Vec::new(),
            });
        };
        let shell = remote_client.shell().unwrap_or_else(|| "sh".to_string());
        // The arguments reach `synctex` through `"$@"` (`$argv` in fish), so the shell
        // doesn't interpret them a second time.
        let mut shell_args = vec!["-l".to_string(), "-c".to_string()];
        if shell.ends_with("fish") {
            shell_args.push("exec synctex $argv".to_string());
        } else {
            shell_args.push("exec synctex \"$@\"".to_string());
            shell_args.push("synctex".to_string());
        }
        shell_args.extend(args.iter().map(|arg| arg.to_string_lossy().into_owned()));
        let command = remote_client.build_command(
            Some(shell),
            &shell_args,
            &Default::default(),
            None,
            None,
            Interactive::No,
        )?;
        Ok(Self {
            program: Some(command.program),
            args: command.args.into_iter().map(OsString::from).collect(),
            env: command.env.into_iter().collect(),
        })
    }

    /// Finds where line `row` (zero-based) of `source` was typeset in `pdf`.
    pub fn view(
        remote_client: Option<&RemoteClient>,
        source: &Path,
        row: u32,
        pdf: &Path,
    ) -> Result<Self> {
        // SyncTeX ignores the column in practice, so it is left out (0).
        let mut input = OsString::from(format!("{}:0:", u64::from(row) + 1));
        input.push(source);
        Self::new(
            remote_client,
            vec!["view".into(), "-i".into(), input, "-o".into(), pdf.into()],
        )
    }

    /// Finds the source line typeset at a point of `pdf`.
    pub fn edit(
        remote_client: Option<&RemoteClient>,
        pdf: &Path,
        page_index: usize,
        x: f32,
        y: f32,
    ) -> Result<Self> {
        let mut target = OsString::from(format!("{}:{x}:{y}:", page_index + 1));
        target.push(pdf);
        Self::new(remote_client, vec!["edit".into(), "-o".into(), target])
    }

    /// Runs the command and returns what it printed.
    pub async fn run(self) -> Result<String> {
        let program = match self.program {
            Some(program) => PathBuf::from(program),
            None => synctex_executable()?,
        };
        let output = util::command::new_command(&program)
            .args(&self.args)
            .envs(self.env)
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("couldn't run {}", program.display()))?;
        if !output.status.success() {
            bail!(
                "synctex failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

/// The stem of a SyncTeX file name, such as `main` for `main.synctex.gz`.
fn synctex_stem(file_name: &str) -> Option<&str> {
    file_name
        .strip_suffix(".synctex.gz")
        .or_else(|| file_name.strip_suffix(".synctex"))
}

/// How [`candidate_pdfs`] sees the files around a source file.
trait FileListing {
    fn is_file(&self, path: &Path) -> bool;

    /// When `path` was last modified, or `None` when it doesn't exist or the host doesn't
    /// report it.
    fn modified(&self, path: &Path) -> Option<SystemTime>;

    /// Stems of the SyncTeX files directly in `dir` with their modification times, or
    /// `None` when `dir` is outside the project and the search should stop.
    fn synctex_files(&self, dir: &Path) -> Option<Vec<(SystemTime, String)>>;
}

/// Files on this computer, searched up to `root`.
struct LocalFiles<'a> {
    root: &'a Path,
}

impl FileListing for LocalFiles<'_> {
    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn modified(&self, path: &Path) -> Option<SystemTime> {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
    }

    fn synctex_files(&self, dir: &Path) -> Option<Vec<(SystemTime, String)>> {
        if !dir.starts_with(self.root) {
            return None;
        }
        let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
        Some(
            entries
                .filter_map(|entry| {
                    let name = entry.file_name().into_string().ok()?;
                    let stem = synctex_stem(&name)?.to_string();
                    let modified = entry.metadata().and_then(|metadata| metadata.modified());
                    Some((modified.unwrap_or(SystemTime::UNIX_EPOCH), stem))
                })
                .collect(),
        )
    }
}

/// Files in a project's worktrees, which may be on another machine.
struct ProjectFiles<'a> {
    project: &'a Project,
    cx: &'a App,
}

impl FileListing for ProjectFiles<'_> {
    fn is_file(&self, path: &Path) -> bool {
        self.project
            .find_project_path(path, self.cx)
            .and_then(|project_path| self.project.entry_for_path(&project_path, self.cx))
            .is_some_and(|entry| entry.is_file())
    }

    fn modified(&self, path: &Path) -> Option<SystemTime> {
        let project_path = self.project.find_project_path(path, self.cx)?;
        self.project
            .entry_for_path(&project_path, self.cx)?
            .mtime
            .map(|mtime| mtime.timestamp_for_user())
    }

    fn synctex_files(&self, dir: &Path) -> Option<Vec<(SystemTime, String)>> {
        let dir = self.project.find_project_path(dir, self.cx)?;
        let worktree = self
            .project
            .worktree_for_id(dir.worktree_id, self.cx)?
            .read(self.cx);
        Some(
            worktree
                .child_entries(&dir.path)
                .filter_map(|entry| {
                    let stem = synctex_stem(entry.path.file_name()?)?.to_string();
                    let modified = entry
                        .mtime
                        .map_or(SystemTime::UNIX_EPOCH, |mtime| mtime.timestamp_for_user());
                    Some((modified, stem))
                })
                .collect(),
        )
    }
}

/// PDFs with SyncTeX data that `source` may have been compiled into, most likely first:
/// the given open PDFs, the PDF named after `source`, then PDFs next to `source` or in
/// its parent directories within the project, most recently built first.
///
/// Each PDF comes with whether its SyncTeX data is older than the PDF itself, which means
/// the boxes it reports belong to an earlier build.
fn candidate_pdfs(
    source: &Path,
    open_pdfs: Vec<PathBuf>,
    files: &impl FileListing,
) -> Vec<(PathBuf, bool)> {
    let mut candidates = open_pdfs;
    candidates.push(source.with_extension("pdf"));
    for dir in source.ancestors().skip(1) {
        let Some(mut built) = files.synctex_files(dir) else {
            break;
        };
        built.sort_by_key(|(modified, _)| Reverse(*modified));
        candidates.extend(
            built
                .into_iter()
                .map(|(_, stem)| dir.join(format!("{stem}.pdf"))),
        );
    }

    let has_synctex_data = |pdf: &Path| {
        files.is_file(&pdf.with_extension("synctex.gz"))
            || files.is_file(&pdf.with_extension("synctex"))
    };
    // A PDF rebuilt without SyncTeX keeps the `.synctex.gz` of the earlier build next to
    // it, whose boxes point into that earlier build. Those PDFs still open, but last, and
    // `show_in_pdf` warns about them.
    let mut seen = HashSet::new();
    let mut candidates: Vec<(PathBuf, bool)> = candidates
        .into_iter()
        .filter(|pdf| seen.insert(pdf.clone()) && files.is_file(pdf) && has_synctex_data(pdf))
        .map(|pdf| {
            let stale = is_stale(&pdf, files);
            (pdf, stale)
        })
        .collect();
    // The sort is stable, so the order found above survives within each group.
    candidates.sort_by_key(|(_, stale)| *stale);
    candidates
}

fn is_stale(pdf: &Path, files: &impl FileListing) -> bool {
    let synctex_modified = files
        .modified(&pdf.with_extension("synctex.gz"))
        .or_else(|| files.modified(&pdf.with_extension("synctex")));
    let Some((synctex_modified, pdf_modified)) = synctex_modified.zip(files.modified(pdf)) else {
        return false;
    };
    pdf_modified > synctex_modified
}

#[derive(PartialEq, Eq)]
struct SyncTexBuild {
    pdf: LocalPdfVersion,
    compressed_sync: Option<LocalPdfVersion>,
    uncompressed_sync: Option<LocalPdfVersion>,
}

impl SyncTexBuild {
    async fn read(fs: &dyn fs::Fs, pdf: &Path) -> Result<Self> {
        Ok(Self {
            pdf: LocalPdfVersion::read(fs, pdf)
                .await?
                .context("the PDF disappeared during forward search")?,
            compressed_sync: LocalPdfVersion::read(fs, &pdf.with_extension("synctex.gz")).await?,
            uncompressed_sync: LocalPdfVersion::read(fs, &pdf.with_extension("synctex")).await?,
        })
    }
}

fn show_message(workspace: &mut Workspace, message: String, cx: &mut Context<Workspace>) {
    workspace.show_toast(
        Toast::new(NotificationId::unique::<ShowInPdf>(), message).autohide(),
        cx,
    );
}

#[derive(Default)]
struct FollowCursor {
    enabled: bool,
    editor: Option<EntityId>,
    subscription: Option<Subscription>,
    location: Option<SourceLocation>,
    pending: Option<Task<()>>,
}

pub(crate) fn register_follow_cursor(workspace: &mut Workspace, cx: &mut Context<Workspace>) {
    let follow = Rc::new(RefCell::new(FollowCursor::default()));
    workspace.register_action({
        let follow = follow.clone();
        move |workspace, _: &ToggleFollowCursor, _, cx| {
            let enabled = {
                let mut follow = follow.borrow_mut();
                follow.enabled = !follow.enabled;
                follow.enabled
            };
            follow_active_editor(&follow, workspace, cx);
            show_message(
                workspace,
                if enabled {
                    "PDF follow cursor enabled"
                } else {
                    "PDF follow cursor disabled"
                }
                .to_string(),
                cx,
            );
        }
    });
    cx.subscribe_self(move |workspace, event, cx| {
        if matches!(event, workspace::Event::ActiveItemChanged) {
            follow_active_editor(&follow, workspace, cx);
        }
    })
    .detach();
}

fn follow_active_editor(
    follow: &Rc<RefCell<FollowCursor>>,
    workspace: &Workspace,
    cx: &mut Context<Workspace>,
) {
    let mut state = follow.borrow_mut();
    let editor = if state.enabled {
        workspace.active_item_as::<Editor>(cx)
    } else {
        None
    };
    let editor_id = editor.as_ref().map(|editor| editor.entity_id());
    if state.editor == editor_id {
        return;
    }
    state.editor = editor_id;
    state.pending = None;
    state.location = None;
    state.subscription = editor.as_ref().map(|editor| {
        let follow = Rc::downgrade(follow);
        cx.subscribe(editor, move |workspace, editor, event, cx| {
            if matches!(event, EditorEvent::SelectionsChanged { local: true })
                && let Some(follow) = follow.upgrade()
            {
                follow_selection(&mut follow.borrow_mut(), workspace, &editor, cx);
            }
        })
    });
    if let Some(editor) = editor {
        follow_selection(&mut state, workspace, &editor, cx);
    }
}

fn follow_selection(
    state: &mut FollowCursor,
    workspace: &Workspace,
    editor: &gpui::Entity<Editor>,
    cx: &mut Context<Workspace>,
) {
    let location = editor
        .update(cx, |editor, cx| {
            editor.buffer().read(cx).as_singleton()?;
            editor_location(editor, cx)
        })
        .filter(|location| {
            location
                .path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("tex"))
        });
    if state.location == location {
        return;
    }
    state.pending = None;
    state.location = location.clone();
    let Some(SourceLocation { path, row }) = location else {
        return;
    };

    let remote_client = workspace.project().read(cx).remote_client();
    let remote_client = remote_client.as_ref().map(|client| client.read(cx));
    let commands: Vec<_> = workspace
        .panes()
        .iter()
        .filter_map(|pane| pane.read(cx).active_item()?.downcast::<PdfView>())
        .filter_map(|view| {
            let command =
                SyncTexCommand::view(remote_client, &path, row, &view.read(cx).path_on_host(cx))
                    .log_err()?;
            Some((view.downgrade(), command))
        })
        .collect();
    if commands.is_empty() {
        return;
    }

    let timer = cx.background_executor().timer(Duration::from_millis(250));
    state.pending = Some(cx.spawn(async move |workspace, cx| {
        timer.await;
        for (view, command) in commands {
            if let Ok(output) = cx.background_spawn(command.run()).await {
                let boxes = parse_view_output(&output);
                if !boxes.is_empty() {
                    workspace
                        .update(cx, |workspace, cx| {
                            if workspace.panes().iter().any(|pane| {
                                pane.read(cx)
                                    .active_item()
                                    .is_some_and(|item| item.item_id() == view.entity_id())
                            }) {
                                view.update(cx, |view, cx| view.reveal_boxes(boxes, cx))
                                    .log_err();
                            }
                        })
                        .log_err();
                }
            }
        }
    }));
}

fn editor_location(editor: &Editor, cx: &mut Context<Editor>) -> Option<SourceLocation> {
    Some(SourceLocation {
        path: editor.target_file_abs_path(cx)?,
        row: editor
            .selections
            .newest::<Point>(&editor.display_snapshot(cx))
            .head()
            .row,
    })
}

/// Handles [`ShowInPdf`]: finds the PDF line of the cursor in the active editor and
/// scrolls a PDF tab to it, opening the PDF beside the editor if it isn't open.
pub(crate) fn show_in_pdf(
    workspace: &mut Workspace,
    _: &ShowInPdf,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(editor) = workspace.active_item_as::<Editor>(cx) else {
        return;
    };
    let Some(SourceLocation { path: source, row }) =
        editor.update(cx, |editor, cx| editor_location(editor, cx))
    else {
        return;
    };
    let search = forward_search(workspace, source, row, None, false, window, cx);
    cx.spawn_in(window, async move |workspace, cx| {
        if let Err(error) = search.await {
            workspace.update_in(cx, |workspace, _, cx| {
                show_message(workspace, format!("{error:#}"), cx);
            })?;
        }
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

/// Finds and reveals the PDF location for a zero-based source row.
pub fn forward_search(
    workspace: &mut Workspace,
    source: PathBuf,
    row: u32,
    pdf: Option<PathBuf>,
    open_on_right: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<Result<()>> {
    let source_pane = open_on_right.then(|| {
        let active_pane = workspace.active_pane();
        let source_path = workspace.project().read(cx).find_project_path(&source, cx);
        std::iter::once(active_pane)
            .chain(workspace.panes().iter().filter(|pane| *pane != active_pane))
            .find(|pane| {
                source_path
                    .as_ref()
                    .is_some_and(|path| pane.read(cx).item_for_path(path.clone(), cx).is_some())
            })
            .unwrap_or(active_pane)
            .downgrade()
    });
    // PDFs shown in a pane come first, then the other open ones.
    let mut open_pdfs = Vec::new();
    for active in [true, false] {
        for pane in workspace.panes() {
            let pane = pane.read(cx);
            for view in pane.items_of_type::<PdfView>() {
                let is_active = pane
                    .active_item()
                    .is_some_and(|item| item.item_id() == view.entity_id());
                if is_active == active {
                    open_pdfs.push(view.read(cx).path_on_host(cx));
                }
            }
        }
    }

    // Remote projects are searched through their worktrees, and `synctex` runs on the
    // remote machine; local ones are searched on disk in the background.
    let project = workspace.project().read(cx);
    let local_output = pdf
        .as_ref()
        .filter(|_| project.is_local())
        .map(|path| (project.fs().clone(), path.clone()));
    let commands: Task<Vec<(PathBuf, bool, SyncTexCommand)>> = match (pdf, project.remote_client())
    {
        (Some(pdf), remote_client) => {
            let command = match SyncTexCommand::view(
                remote_client.as_ref().map(|client| client.read(cx)),
                &source,
                row,
                &pdf,
            ) {
                Ok(command) => command,
                Err(error) => return Task::ready(Err(error)),
            };
            if remote_client.is_some() {
                let stale = is_stale(&pdf, &ProjectFiles { project, cx });
                Task::ready(vec![(pdf, stale, command)])
            } else {
                cx.background_spawn(async move {
                    let stale = is_stale(
                        &pdf,
                        &LocalFiles {
                            root: pdf.parent().unwrap_or(Path::new("")),
                        },
                    );
                    vec![(pdf, stale, command)]
                })
            }
        }
        (None, Some(remote_client)) => {
            let remote_client = remote_client.read(cx);
            let files = ProjectFiles { project, cx };
            Task::ready(
                candidate_pdfs(&source, open_pdfs, &files)
                    .into_iter()
                    .filter_map(|(pdf, stale)| {
                        let command = SyncTexCommand::view(Some(remote_client), &source, row, &pdf)
                            .log_err()?;
                        Some((pdf, stale, command))
                    })
                    .collect(),
            )
        }
        (None, None) => {
            let root = project
                .find_project_path(&source, cx)
                .and_then(|project_path| project.worktree_for_id(project_path.worktree_id, cx))
                .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                .or_else(|| source.parent().map(Path::to_path_buf))
                .unwrap_or_default();
            cx.background_spawn(async move {
                candidate_pdfs(&source, open_pdfs, &LocalFiles { root: &root })
                    .into_iter()
                    .filter_map(|(pdf, stale)| {
                        let command = SyncTexCommand::view(None, &source, row, &pdf).log_err()?;
                        Some((pdf, stale, command))
                    })
                    .collect()
            })
        }
    };

    cx.spawn_in(window, async move |workspace, cx| {
        let build = match &local_output {
            Some((fs, pdf)) => Some(SyncTexBuild::read(fs.as_ref(), pdf).await?),
            None => None,
        };
        let commands = commands.await;
        let found = cx
            .background_spawn(async move {
                // One broken `.synctex.gz` must not hide the build next to it, so a
                // candidate that fails is remembered and the search carries on.
                let mut last_error = None;
                for (pdf, stale, command) in commands {
                    match command.run().await {
                        Ok(output) => {
                            let boxes = parse_view_output(&output);
                            if !boxes.is_empty() {
                                return Ok(Some((pdf, boxes, stale)));
                            }
                        }
                        Err(error) => {
                            last_error.get_or_insert(error);
                        }
                    }
                }
                match last_error {
                    Some(error) => Err(error),
                    None => Ok(None),
                }
            })
            .await;
        let Some((pdf, boxes, stale)) = found.context("SyncTeX failed")? else {
            bail!(
                "No PDF with SyncTeX data contains this line. Build it with SyncTeX enabled, \
                 for example `latexmk -pdf -synctex=1`."
            );
        };
        if let (Some((fs, pdf)), Some(build)) = (&local_output, &build) {
            ensure!(
                &SyncTexBuild::read(fs.as_ref(), pdf).await? == build,
                "the PDF or SyncTeX data changed during forward search. Run forward search again."
            );
        }
        let version = build.map(|build| build.pdf);
        let reveal = workspace.update_in(cx, |workspace, window, cx| {
            if let Some(source_pane) = source_pane.and_then(|pane| pane.upgrade()) {
                let open = open_pdf_on_right(workspace, pdf, source_pane, window, cx);
                cx.spawn(async move |_, cx| {
                    let view = open.await?;
                    let reveal =
                        view.update(cx, |view, cx| view.reveal_synctex_boxes(boxes, version, cx));
                    reveal.await
                })
            } else {
                reveal_in_pdf(workspace, pdf, boxes, version, window, cx)
            }
        })?;
        reveal.await?;
        if stale {
            workspace.update_in(cx, |workspace, _, cx| {
                show_message(
                    workspace,
                    "This PDF is newer than its SyncTeX data, so the jump may be off. \
                     Rebuild it with SyncTeX enabled, for example `latexmk -pdf -synctex=1`."
                        .to_string(),
                    cx,
                );
            })?;
        }
        Ok(())
    })
}

pub fn open_pdf_on_right(
    workspace: &mut Workspace,
    pdf: PathBuf,
    source_pane: Entity<Pane>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<Result<Entity<PdfView>>> {
    let path = Workspace::project_path_for_path(workspace.project().clone(), &pdf, false, cx);
    let source_pane = source_pane.downgrade();
    cx.spawn_in(window, async move |workspace, cx| {
        let (_, path) = path.await?;
        let open = workspace.update_in(cx, |workspace, window, cx| {
            let source_pane = source_pane
                .upgrade()
                .filter(|pane| workspace.panes().contains(pane))
                .context("The source pane was closed")?;
            let destination = workspace.adjacent_pane_of(&source_pane, window, cx);
            let already_open = std::iter::once(&destination)
                .chain(
                    workspace
                        .panes()
                        .iter()
                        .filter(|pane| *pane != &destination),
                )
                .find_map(|pane| {
                    let view = pane
                        .read(cx)
                        .items_of_type::<PdfView>()
                        .find(|view| view.read(cx).path_on_host(cx) == pdf)?;
                    Some((pane.clone(), view))
                });
            if let Some((pane, view)) = already_open {
                if pane != destination {
                    let index = destination.read(cx).items_len();
                    workspace::move_item(
                        &pane,
                        &destination,
                        view.entity_id(),
                        index,
                        false,
                        window,
                        cx,
                    );
                }
                destination.update(cx, |pane, cx| {
                    if let Some(index) = pane.index_for_item(&view) {
                        pane.activate_item(index, false, false, window, cx);
                    }
                });
                return Ok::<_, anyhow::Error>(Task::ready(Ok(view)));
            }
            let open = workspace.open_path(path, Some(destination.downgrade()), false, window, cx);
            Ok(cx.spawn(async move |_, _| {
                open.await?
                    .downcast::<PdfView>()
                    .context("Couldn't open the PDF viewer")
            }))
        })??;
        open.await
    })
}

/// Scrolls the tab showing `pdf` to `boxes`, opening it beside the editor if needed.
/// Keyboard focus stays where it is.
fn reveal_in_pdf(
    workspace: &mut Workspace,
    pdf: PathBuf,
    boxes: Vec<PdfBox>,
    version: Option<LocalPdfVersion>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) -> Task<Result<()>> {
    for pane in workspace.panes().to_vec() {
        let view = pane
            .read(cx)
            .items_of_type::<PdfView>()
            .find(|view| view.read(cx).path_on_host(cx) == pdf);
        if let Some(view) = view {
            pane.update(cx, |pane, cx| {
                if let Some(index) = pane.index_for_item(&view) {
                    pane.activate_item(index, false, false, window, cx);
                }
            });
            return view.update(cx, |view, cx| view.reveal_synctex_boxes(boxes, version, cx));
        }
    }

    let focused = window.focused(cx);
    let active_pane = workspace.active_pane().clone();
    let other_pane = workspace
        .panes()
        .iter()
        .find(|pane| **pane != active_pane)
        .cloned();
    let project_path =
        Workspace::project_path_for_path(workspace.project().clone(), &pdf, false, cx);
    let other_pane = other_pane.map(|pane| pane.downgrade());
    cx.spawn_in(window, async move |workspace, cx| {
        let (_worktree, project_path) = project_path.await?;
        let open = workspace.update_in(cx, |workspace, window, cx| {
            if let Some(pane) = other_pane.filter(|pane| pane.upgrade().is_some()) {
                workspace.open_path(project_path, Some(pane), false, window, cx)
            } else {
                workspace.split_path(project_path, window, cx)
            }
        })?;
        let item = open.await?;
        let reveal = cx.update(|window, cx| {
            if let Some(focused) = focused {
                window.focus(&focused, cx);
            }
            let view = item
                .downcast::<PdfView>()
                .context("couldn't open the PDF viewer")?;
            anyhow::Ok(view.update(cx, |view, cx| view.reveal_synctex_boxes(boxes, version, cx)))
        })??;
        reveal.await
    })
}

/// Opens the result of an inverse search, preferring a pane that already shows the
/// file and otherwise a pane other than the PDF's, then moves the cursor to the line.
pub(crate) fn open_source(
    workspace: &mut Workspace,
    location: Result<Option<SourceLocation>>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let location = match location {
        Ok(Some(location)) => location,
        Ok(None) => {
            show_message(
                workspace,
                "SyncTeX found no source line here. Rebuild the PDF with SyncTeX enabled, \
                 for example `latexmk -pdf -synctex=1`."
                    .to_string(),
                cx,
            );
            return;
        }
        Err(error) => {
            show_message(workspace, format!("SyncTeX failed: {error:#}"), cx);
            return;
        }
    };

    let open = match workspace
        .project()
        .read(cx)
        .find_project_path(&location.path, cx)
    {
        Some(project_path) => {
            let pdf_pane = workspace.active_pane().clone();
            let pane = workspace
                .panes()
                .iter()
                .find(|pane| {
                    pane.read(cx)
                        .item_for_path(project_path.clone(), cx)
                        .is_some()
                })
                .or_else(|| workspace.panes().iter().find(|pane| **pane != pdf_pane))
                .map(|pane| pane.downgrade());
            workspace.open_path(project_path, pane, true, window, cx)
        }
        None => workspace.open_abs_path(
            location.path,
            OpenOptions {
                visible: Some(OpenVisible::None),
                focus: Some(true),
                ..Default::default()
            },
            window,
            cx,
        ),
    };
    let row = location.row;
    cx.spawn_in(window, async move |_, cx| {
        let item = open.await?;
        if let Some(editor) = item.downcast::<Editor>() {
            editor.update_in(cx, |editor, window, cx| {
                editor.go_to_singleton_buffer_point(Point::new(row, 0), window, cx)
            })?;
        }
        anyhow::Ok(())
    })
    .detach_and_log_err(cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    // Output of `synctex view` for a line that was typeset over two lines of a page.
    const VIEW_OUTPUT: &str = "This is SyncTeX command line utility, version 1.5
SyncTeX result begin
Output:/project/main.pdf
Page:2
x:70.078621
y:511.676422
h:53.999996
v:513.613586
W:245.080933
H:8.855677
before:
offset:-1
middle:
after:
Output:/project/main.pdf
Page:2
x:82.932999
y:523.133423
h:53.999996
v:526.568970
W:245.080933
H:12.682330
before:
offset:-1
middle:
after:
Output:/project/main.pdf
Page:3
x:60.0
y:80.0
h:54.0
v:90.0
W:245.0
H:9.0
before:
offset:-1
middle:
after:
SyncTeX result end
";

    #[test]
    fn parses_view_output() {
        let boxes = parse_view_output(VIEW_OUTPUT);
        // The record on page 3 is dropped: only the first record's page is shown.
        assert_eq!(boxes.len(), 2);
        let first = boxes[0];
        assert_eq!(first.page_index, 1);
        assert!((first.x - 54.).abs() < 0.01);
        assert!((first.y - (513.613586 - 8.855677)).abs() < 0.01);
        assert!((first.width - 245.080933).abs() < 0.01);
        assert!((first.height - 8.855677).abs() < 0.01);
        assert_eq!(boxes[1].page_index, 1);
    }

    #[test]
    fn view_output_without_a_box_uses_the_point() {
        let output = "SyncTeX result begin\nOutput:a.pdf\nPage:1\nx:100\ny:200\nh:0\nv:0\nW:0\nH:0\nSyncTeX result end\n";
        assert_eq!(
            parse_view_output(output),
            vec![PdfBox {
                page_index: 0,
                x: 100. - POINT_BOX_SIZE / 2.,
                y: 200. - POINT_LINE_HEIGHT,
                width: POINT_BOX_SIZE,
                height: POINT_LINE_HEIGHT,
            }]
        );
    }

    #[test]
    fn view_output_with_a_column_box_uses_the_line_of_the_point() {
        // TeX Live 2026's `synctex` reports the whole column for each matching line.
        let output = "SyncTeX result begin\nOutput:/home/user/main.pdf\nPage:2\nx:70.078621\ny:523.133423\nh:53.999996\nv:721.564087\nW:245.080933\nH:669.489380\nSyncTeX result end\n";
        let boxes = parse_view_output(output);
        assert_eq!(boxes.len(), 1);
        let line = boxes[0];
        assert_eq!(line.page_index, 1);
        assert!((line.x - 54.).abs() < 0.01);
        assert!((line.width - 245.080933).abs() < 0.01);
        assert!((line.y - (523.133423 - POINT_LINE_HEIGHT)).abs() < 0.01);
        assert_eq!(line.height, POINT_LINE_HEIGHT);
    }

    #[test]
    fn view_output_with_no_match_is_empty() {
        let output = "This is SyncTeX command line utility, version 1.5\nSyncTeX Warning: No tag for /project/other.tex\n";
        assert!(parse_view_output(output).is_empty());
    }

    #[test]
    fn parses_edit_output() {
        let output = "This is SyncTeX command line utility, version 1.5
SyncTeX result begin
Output:/project/main.pdf
Input:/project/./content/02_husimi.tex
Line:10
Column:-1
Offset:0
Context:
Output:/project/main.pdf
Input:/project/main.tex
Line:42
Column:-1
Offset:0
Context:
SyncTeX result end
";
        assert_eq!(
            parse_edit_output(output),
            Some(SourceLocation {
                path: PathBuf::from("/project/content/02_husimi.tex"),
                row: 9,
            })
        );
        assert_eq!(
            parse_edit_output("SyncTeX result begin\nSyncTeX result end\n"),
            None
        );
    }

    /// Compiles a small document with an included section file and jumps both ways.
    #[test]
    fn round_trips_through_a_compiled_document() {
        let Some(pdflatex) = synctex_executable()
            .ok()
            .and_then(|synctex| Some(synctex.parent()?.join("pdflatex")))
            .filter(|pdflatex| pdflatex.is_file())
        else {
            eprintln!("skipping: pdflatex and synctex aren't installed");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(
            root.join("main.tex"),
            "\\documentclass{article}\n\\begin{document}\nFirst page.\n\\newpage\n\\input{section}\n\\end{document}\n",
        )
        .unwrap();
        let section = root.join("section.tex");
        std::fs::write(
            &section,
            "Intro line.\n\n\\vspace*{10cm}\n\nThe line to find.\n",
        )
        .unwrap();
        let output = futures::executor::block_on(
            util::command::new_command(pdflatex)
                .args(["-synctex=1", "-interaction=batchmode", "main.tex"])
                .current_dir(&root)
                .output(),
        )
        .unwrap();
        assert!(output.status.success());
        let pdf = root.join("main.pdf");
        let candidates = candidate_pdfs(&section, Vec::new(), &LocalFiles { root: &root });
        assert_eq!(
            candidates
                .into_iter()
                .map(|(pdf, _)| pdf)
                .collect::<Vec<_>>(),
            vec![pdf.clone()]
        );

        let run = |command: Result<SyncTexCommand>| {
            futures::executor::block_on(command.unwrap().run()).unwrap()
        };
        // Line 5 (row 4) is on the second page, well below line 1.
        let boxes = parse_view_output(&run(SyncTexCommand::view(None, &section, 4, &pdf)));
        let found = *boxes.first().expect("SyncTeX should find the line");
        assert_eq!(found.page_index, 1);
        let intro = parse_view_output(&run(SyncTexCommand::view(None, &section, 0, &pdf)))[0];
        assert!(found.y > intro.y + 200.);

        let output = run(SyncTexCommand::edit(
            None,
            &pdf,
            found.page_index,
            found.x + 5.,
            found.y + found.height / 2.,
        ));
        assert_eq!(
            parse_edit_output(&output),
            Some(SourceLocation {
                path: section,
                row: 4,
            })
        );
    }

    #[test]
    fn finds_candidate_pdfs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let content = root.join("content");
        std::fs::create_dir(&content).unwrap();
        let section = content.join("intro.tex");
        std::fs::write(&section, "").unwrap();
        for name in [
            "main.pdf",
            "main.synctex.gz",
            "notes.pdf",
            "notes.synctex.gz",
            "draft.pdf",
        ] {
            std::fs::write(root.join(name), "").unwrap();
        }
        // An open PDF without SyncTeX data is skipped.
        let candidates = candidate_pdfs(
            &section,
            vec![root.join("draft.pdf")],
            &LocalFiles { root: &root },
        );
        let mut names: Vec<_> = candidates
            .iter()
            .map(|(pdf, _)| pdf.strip_prefix(&root).unwrap().to_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [PathBuf::from("main.pdf"), PathBuf::from("notes.pdf")]
        );

        // Directories above the worktree root aren't searched.
        assert!(candidate_pdfs(&section, Vec::new(), &LocalFiles { root: &content }).is_empty());
    }
}
