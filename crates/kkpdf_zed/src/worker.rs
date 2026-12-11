//! Dedicated Pdfium worker thread for interactive viewers.
//!
//! Pdfium is not thread-safe, and re-parsing a document for every render is
//! wasteful, so a single long-lived thread owns the Pdfium instance together with
//! every open document and a small cache of loaded pages. Callers submit jobs and
//! receive results through callbacks. Render jobs are served newest-first, because
//! the most recent request is the one that matches what is on screen right now,
//! and jobs whose [`RenderTicket`] was dropped are skipped without rendering.
//! Search jobs cover a bounded range of pages, so the worker interleaves them
//! with renders instead of blocking the screen for a whole document.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use anyhow::{Context as _, Result, anyhow};
use pdfium_render::prelude::*;

use crate::document::PageDimensions;
use crate::pdfium::{loader, validate_pdf_bytes};

/// Identifies a document opened in the worker.
pub type DocumentId = u64;

/// Largest tile edge, in device pixels, that the worker will rasterize.
pub const MAX_TILE_EDGE: u32 = 4096;

/// Number of loaded pages kept per document, so consecutive tiles of the same
/// page don't re-parse its content stream.
const LOADED_PAGE_CACHE: usize = 8;

/// Page geometry and metadata for a document opened in the worker.
#[derive(Debug, Clone)]
pub struct DocumentInfo {
    pub id: DocumentId,
    pub pages: Vec<PageDimensions>,
    pub title: Option<String>,
}

/// Keeps an open Pdfium document alive until this handle is dropped.
pub struct DocumentHandle {
    worker: &'static PdfWorker,
    info: Arc<DocumentInfo>,
}

impl DocumentHandle {
    /// Accesses metadata that can be shared independently of the open document.
    pub fn info(&self) -> &Arc<DocumentInfo> {
        &self.info
    }
}

impl Drop for DocumentHandle {
    fn drop(&mut self) {
        self.worker.close(self.info.id);
    }
}

/// A request to rasterize one rectangular tile of a page.
///
/// The page is scaled by `scale` device pixels per PDF point, and the tile covers
/// the device-pixel rectangle starting at (`x`, `y`) with the given size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TileRequest {
    pub document: DocumentId,
    pub page_index: usize,
    pub scale: f32,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// A rasterized tile in BGRA8 order (the order GPU texture atlases expect).
#[derive(Debug, Clone)]
pub struct RenderedTile {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Where a link leads.
#[derive(Debug, Clone, PartialEq)]
pub enum LinkTarget {
    /// A position in the same document, in points from the top-left corner of the
    /// page. A missing coordinate means the link doesn't say where to scroll on that axis.
    Page {
        page_index: usize,
        x: Option<f32>,
        y: Option<f32>,
    },
    /// A web address or other URI.
    Uri(String),
}

/// A clickable link on a page.
#[derive(Debug, Clone, PartialEq)]
pub struct PageLink {
    /// Left edge, in points from the page's left edge.
    pub x: f32,
    /// Top edge, in points from the page's top edge.
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub target: LinkTarget,
}

/// A rectangle on a page, in points from the page's top-left corner as shown.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// One search result: the page it was found on and the rectangles it spans,
/// one per line of text the result covers.
#[derive(Debug, Clone, PartialEq)]
pub struct PageMatch {
    pub page_index: usize,
    pub rects: Vec<PageRect>,
}

/// One entry of the document's outline (bookmarks), flattened depth-first in
/// reading order.
#[derive(Debug, Clone, PartialEq)]
pub struct OutlineEntry {
    pub title: String,
    /// 0 for a top-level entry, 1 for its children, and so on.
    pub level: u16,
    pub target: LinkTarget,
}

/// One character of a page's text, with its rectangle in display points.
#[derive(Debug, Clone, PartialEq)]
pub struct PageChar {
    pub character: char,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// A page rendered small, for the thumbnail sidebar, in BGRA order like tiles.
#[derive(Debug, Clone)]
pub struct PageThumbnail {
    pub page_index: usize,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// The kinds of annotations the viewer lists. Annotations that are part of the
/// page's plumbing, like links and form widgets, are not listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotationKind {
    Note,
    FreeText,
    Highlight,
    Underline,
    Squiggly,
    StrikeOut,
    Square,
    Circle,
    Stamp,
    Ink,
    Other,
}

impl AnnotationKind {
    /// The name shown in the annotation list.
    pub fn label(self) -> &'static str {
        match self {
            AnnotationKind::Note => "Note",
            AnnotationKind::FreeText => "Text",
            AnnotationKind::Highlight => "Highlight",
            AnnotationKind::Underline => "Underline",
            AnnotationKind::Squiggly => "Squiggly",
            AnnotationKind::StrikeOut => "Strikeout",
            AnnotationKind::Square => "Rectangle",
            AnnotationKind::Circle => "Ellipse",
            AnnotationKind::Stamp => "Stamp",
            AnnotationKind::Ink => "Ink",
            AnnotationKind::Other => "Annotation",
        }
    }
}

/// An annotation found in the document.
#[derive(Debug, Clone, PartialEq)]
pub struct AnnotationEntry {
    pub page_index: usize,
    pub kind: AnnotationKind,
    /// The annotation's text, which is empty for purely visual markup.
    pub contents: String,
    /// The annotation's rectangle, in display points, if it has one.
    pub rect: Option<PageRect>,
}

/// Cancels the associated render job when dropped, unless it already ran.
#[derive(Debug)]
pub struct RenderTicket {
    cancelled: Arc<AtomicBool>,
}

impl Drop for RenderTicket {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

type Reply<T> = Box<dyn FnOnce(Result<T>) + Send>;

enum Job {
    Open {
        id: DocumentId,
        bytes: Vec<u8>,
        reply: Reply<DocumentInfo>,
    },
    Close(DocumentId),
    Links {
        document: DocumentId,
        page_index: usize,
        reply: Reply<Vec<PageLink>>,
    },
    Search {
        document: DocumentId,
        query: String,
        pages: std::ops::Range<usize>,
        reply: Reply<Vec<PageMatch>>,
    },
    Outline {
        document: DocumentId,
        reply: Reply<Vec<OutlineEntry>>,
    },
    Text {
        document: DocumentId,
        page_index: usize,
        reply: Reply<Vec<PageChar>>,
    },
    Thumbnails {
        document: DocumentId,
        pages: std::ops::Range<usize>,
        width: u32,
        height: u32,
        reply: Reply<Vec<PageThumbnail>>,
    },
    Annotations {
        document: DocumentId,
        reply: Reply<Vec<AnnotationEntry>>,
    },
    Render {
        request: TileRequest,
        cancelled: Arc<AtomicBool>,
        reply: Reply<RenderedTile>,
    },
}

#[derive(Default)]
struct Queue {
    /// Open, close, link, search and outline jobs, served first and in order.
    control: VecDeque<Job>,
    /// Render jobs, served newest-first.
    renders: Vec<Job>,
}

/// Handle to the process-wide Pdfium worker thread.
pub struct PdfWorker {
    queue: Arc<(Mutex<Queue>, Condvar)>,
    next_document_id: AtomicU64,
}

static WORKER: OnceLock<std::result::Result<PdfWorker, String>> = OnceLock::new();

impl PdfWorker {
    /// Returns the shared worker, starting it and binding Pdfium on first use.
    ///
    /// Fails if the Pdfium dynamic library cannot be found.
    pub fn global() -> Result<&'static PdfWorker> {
        WORKER
            .get_or_init(|| Self::spawn().map_err(|error| format!("{error:#}")))
            .as_ref()
            .map_err(|error| anyhow!("{error}"))
    }

    fn spawn() -> Result<Self> {
        let queue = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let thread_queue = queue.clone();
        std::thread::Builder::new()
            .name("pdfium-worker".into())
            .spawn(move || {
                let Some(pdfium) = loader::discover_and_bind_pdfium() else {
                    ready_tx
                        .send(Err(anyhow!(
                            "Pdfium library not found. Install libpdfium \
                             (see scripts/download_pdfium.sh) or set PDFIUM_LIB_PATH."
                        )))
                        .ok();
                    return;
                };
                ready_tx.send(Ok(())).ok();
                run(&pdfium, &thread_queue);
            })
            .context("failed to spawn the Pdfium worker thread")?;
        ready_rx
            .recv()
            .context("Pdfium worker thread exited during startup")??;
        Ok(Self {
            queue,
            next_document_id: AtomicU64::new(1),
        })
    }

    /// Parses `bytes` as a PDF and keeps it open until [`PdfWorker::close`].
    pub fn open(&self, bytes: Vec<u8>, reply: impl FnOnce(Result<DocumentInfo>) + Send + 'static) {
        let id = self.next_document_id.fetch_add(1, Ordering::Relaxed);
        self.push_control(Job::Open {
            id,
            bytes,
            reply: Box::new(reply),
        });
    }

    /// Parses a PDF whose lifetime is tied to the returned handle.
    pub fn open_owned(
        &'static self,
        bytes: Vec<u8>,
        reply: impl FnOnce(Result<DocumentHandle>) + Send + 'static,
    ) {
        self.open(bytes, move |result| {
            reply(result.map(|info| DocumentHandle {
                worker: self,
                info: Arc::new(info),
            }));
        });
    }

    /// Releases a document opened with [`PdfWorker::open`].
    pub fn close(&self, document: DocumentId) {
        self.push_control(Job::Close(document));
    }

    /// Reads the links on a page and where they lead.
    pub fn links(
        &self,
        document: DocumentId,
        page_index: usize,
        reply: impl FnOnce(Result<Vec<PageLink>>) + Send + 'static,
    ) {
        self.push_control(Job::Links {
            document,
            page_index,
            reply: Box::new(reply),
        });
    }

    /// Finds every occurrence of `query` in `pages`, case-insensitively.
    /// The viewer searches in small ranges like this, so the worker keeps
    /// serving renders between them.
    pub fn search(
        &self,
        document: DocumentId,
        query: String,
        pages: std::ops::Range<usize>,
        reply: impl FnOnce(Result<Vec<PageMatch>>) + Send + 'static,
    ) {
        self.push_control(Job::Search {
            document,
            query,
            pages,
            reply: Box::new(reply),
        });
    }

    /// Reads the document's outline (bookmarks) in reading order.
    pub fn outline(
        &self,
        document: DocumentId,
        reply: impl FnOnce(Result<Vec<OutlineEntry>>) + Send + 'static,
    ) {
        self.push_control(Job::Outline {
            document,
            reply: Box::new(reply),
        });
    }

    /// Reads the characters of a page with their rectangles, for text selection.
    pub fn text(
        &self,
        document: DocumentId,
        page_index: usize,
        reply: impl FnOnce(Result<Vec<PageChar>>) + Send + 'static,
    ) {
        self.push_control(Job::Text {
            document,
            page_index,
            reply: Box::new(reply),
        });
    }

    /// Renders `pages` as thumbnails within the given pixel dimensions.
    pub fn thumbnails(
        &self,
        document: DocumentId,
        pages: std::ops::Range<usize>,
        width: u32,
        height: u32,
        reply: impl FnOnce(Result<Vec<PageThumbnail>>) + Send + 'static,
    ) {
        self.push_control(Job::Thumbnails {
            document,
            pages,
            width,
            height,
            reply: Box::new(reply),
        });
    }

    /// Reads the annotations of every page, in reading order.
    pub fn annotations(
        &self,
        document: DocumentId,
        reply: impl FnOnce(Result<Vec<AnnotationEntry>>) + Send + 'static,
    ) {
        self.push_control(Job::Annotations {
            document,
            reply: Box::new(reply),
        });
    }

    /// Queues a tile render. Dropping the returned ticket cancels it if it hasn't run yet.
    #[must_use]
    pub fn render(
        &self,
        request: TileRequest,
        reply: impl FnOnce(Result<RenderedTile>) + Send + 'static,
    ) -> RenderTicket {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (lock, condvar) = &*self.queue;
        let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.renders.retain(|job| match job {
            Job::Render { cancelled, .. } => !cancelled.load(Ordering::Acquire),
            _ => true,
        });
        queue.renders.push(Job::Render {
            request,
            cancelled: cancelled.clone(),
            reply: Box::new(reply),
        });
        condvar.notify_one();
        RenderTicket { cancelled }
    }

    fn push_control(&self, job: Job) {
        let (lock, condvar) = &*self.queue;
        lock.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .control
            .push_back(job);
        condvar.notify_one();
    }
}

struct OpenDocument<'p> {
    // Declared before `document` so loaded pages are closed before their document.
    loaded_pages: VecDeque<(usize, PdfPage<'p>)>,
    flattened_pages: HashSet<usize>,
    has_form: bool,
    document: PdfDocument<'p>,
}

impl<'p> OpenDocument<'p> {
    fn page(&mut self, index: usize) -> Result<&mut PdfPage<'p>> {
        if let Some(position) = self.loaded_pages.iter().position(|(i, _)| *i == index) {
            let entry = self
                .loaded_pages
                .remove(position)
                .expect("position is in bounds");
            self.loaded_pages.push_front(entry);
        } else {
            let page_index = PdfPageIndex::try_from(index).context("page index out of range")?;
            let mut page = self
                .document
                .pages()
                .get(page_index)
                .with_context(|| format!("failed to load page {}", index + 1))?;
            // Tiles render through a transform matrix, which Pdfium can't combine with
            // interactive form rendering, so bake form appearances into the page contents.
            // This only touches the in-memory copy of the document.
            if self.has_form && self.flattened_pages.insert(index) {
                page.flatten().ok();
                page = self
                    .document
                    .pages()
                    .get(page_index)
                    .with_context(|| format!("failed to reload page {}", index + 1))?;
            }
            self.loaded_pages.push_front((index, page));
            self.loaded_pages.truncate(LOADED_PAGE_CACHE);
        }
        Ok(&mut self.loaded_pages[0].1)
    }
}

fn run(pdfium: &Pdfium, queue: &(Mutex<Queue>, Condvar)) {
    let mut documents: HashMap<DocumentId, OpenDocument<'_>> = HashMap::new();
    let (lock, condvar) = queue;
    loop {
        let job = {
            let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if let Some(job) = queue.control.pop_front() {
                    break job;
                }
                if let Some(job) = queue.renders.pop() {
                    break job;
                }
                queue = condvar
                    .wait(queue)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };

        match job {
            Job::Open { id, bytes, reply } => {
                reply(open_document(pdfium, id, bytes, &mut documents));
            }
            Job::Close(id) => {
                documents.remove(&id);
            }
            Job::Links {
                document,
                page_index,
                reply,
            } => {
                let result = documents
                    .get_mut(&document)
                    .context("document is not open")
                    .and_then(|document| page_links(document, page_index));
                reply(result);
            }
            Job::Search {
                document,
                query,
                pages,
                reply,
            } => {
                let result = documents
                    .get_mut(&document)
                    .context("document is not open")
                    .and_then(|document| search_pages(document, &query, pages));
                reply(result);
            }
            Job::Outline { document, reply } => {
                let result = documents
                    .get_mut(&document)
                    .context("document is not open")
                    .and_then(document_outline);
                reply(result);
            }
            Job::Text {
                document,
                page_index,
                reply,
            } => {
                let result = documents
                    .get_mut(&document)
                    .context("document is not open")
                    .and_then(|document| page_chars(document, page_index));
                reply(result);
            }
            Job::Thumbnails {
                document,
                pages,
                width,
                height,
                reply,
            } => {
                let result = documents
                    .get_mut(&document)
                    .context("document is not open")
                    .and_then(|document| page_thumbnails(document, pages, width, height));
                reply(result);
            }
            Job::Annotations { document, reply } => {
                let result = documents
                    .get_mut(&document)
                    .context("document is not open")
                    .and_then(document_annotations);
                reply(result);
            }
            Job::Render {
                request,
                cancelled,
                reply,
            } => {
                if cancelled.load(Ordering::Acquire) {
                    continue;
                }
                let result = documents
                    .get_mut(&request.document)
                    .context("document is not open")
                    .and_then(|document| render_tile(document, &request));
                reply(result);
            }
        }
    }
}

fn open_document<'p>(
    pdfium: &'p Pdfium,
    id: DocumentId,
    bytes: Vec<u8>,
    documents: &mut HashMap<DocumentId, OpenDocument<'p>>,
) -> Result<DocumentInfo> {
    validate_pdf_bytes(&bytes)?;
    let document = pdfium
        .load_pdf_from_byte_vec(bytes, None)
        .map_err(|error| anyhow!("Pdfium could not parse the document: {error}"))?;
    let pages = document
        .pages()
        .iter()
        .map(|page| PageDimensions::new(page.width().value, page.height().value))
        .collect();
    let title = document
        .metadata()
        .get(PdfDocumentMetadataTagType::Title)
        .map(|tag| tag.value().trim().to_string())
        .filter(|title| !title.is_empty());
    let has_form = document.form().is_some();
    documents.insert(
        id,
        OpenDocument {
            loaded_pages: VecDeque::new(),
            flattened_pages: HashSet::new(),
            has_form,
            document,
        },
    );
    Ok(DocumentInfo { id, pages, title })
}

fn render_tile(document: &mut OpenDocument<'_>, request: &TileRequest) -> Result<RenderedTile> {
    let TileRequest {
        page_index,
        scale,
        x,
        y,
        width,
        height,
        ..
    } = *request;
    anyhow::ensure!(
        (1..=MAX_TILE_EDGE).contains(&width) && (1..=MAX_TILE_EDGE).contains(&height),
        "tile size {width}x{height} is out of range"
    );
    anyhow::ensure!(scale.is_finite() && scale > 0.0, "invalid scale {scale}");

    let page = document.page(page_index)?;
    let config = PdfRenderConfig::new()
        .set_fixed_size(width as i32, height as i32)
        .set_format(PdfBitmapFormat::BGRA)
        .set_reverse_byte_order(false)
        .set_clear_color(PdfColor::WHITE)
        .render_annotations(true)
        .set_text_smoothing(true)
        .set_image_smoothing(true)
        .set_path_smoothing(true)
        .transform(scale, 0.0, 0.0, scale, -(x as f32), -(y as f32))
        .map_err(|error| anyhow!("invalid tile transform: {error}"))?;
    let bitmap = page
        .render_with_config(&config)
        .map_err(|error| anyhow!("Pdfium failed to render page {}: {error}", page_index + 1))?;
    let bgra = bitmap.as_raw_bytes();
    anyhow::ensure!(
        bgra.len() == width as usize * height as usize * 4,
        "unexpected bitmap stride"
    );
    drop(bitmap);

    Ok(RenderedTile {
        width,
        height,
        bgra,
    })
}

/// Converts a point in a page's own coordinate system (points from the bottom-left
/// corner of its media box) to points from the top-left corner of the page as shown,
/// the coordinates tiles are rendered in.
fn to_display_points(page: &PdfPage<'_>, x: f32, y: f32) -> Option<(f32, f32)> {
    // Pdfium converts to whole device pixels, so convert at a finer resolution.
    const SUBDIVISIONS: f32 = 16.;
    let config = PdfRenderConfig::new().set_fixed_size(
        (page.width().value * SUBDIVISIONS).round() as i32,
        (page.height().value * SUBDIVISIONS).round() as i32,
    );
    let (x, y) = page
        .points_to_pixels(PdfPoints::new(x), PdfPoints::new(y), &config)
        .ok()?;
    Some((x as f32 / SUBDIVISIONS, y as f32 / SUBDIVISIONS))
}

/// The target a link or bookmark points to, in the coordinates of the page it
/// names, before those coordinates are converted to display points.
enum PageCoordinates {
    Page {
        page_index: usize,
        x: Option<f32>,
        y: Option<f32>,
    },
    Uri(String),
}

/// Where a destination, or the URI action a link or bookmark carries instead,
/// leads.
fn target_coordinates(
    destination: Option<PdfDestination<'_>>,
    action: Option<&PdfAction<'_>>,
) -> Option<PageCoordinates> {
    if let Some(destination) = destination {
        let target_page = destination.page_index().ok()?;
        let (x, y) = match destination.view_settings() {
            Ok(PdfDestinationViewSettings::SpecificCoordinatesAndZoom(x, y, _)) => {
                (x.map(|x| x.value), y.map(|y| y.value))
            }
            Ok(
                PdfDestinationViewSettings::FitPageHorizontallyToWindow(y)
                | PdfDestinationViewSettings::FitBoundsHorizontallyToWindow(y),
            ) => (None, y.map(|y| y.value)),
            Ok(
                PdfDestinationViewSettings::FitPageVerticallyToWindow(x)
                | PdfDestinationViewSettings::FitBoundsVerticallyToWindow(x),
            ) => (x.map(|x| x.value), None),
            Ok(PdfDestinationViewSettings::FitPageToRectangle(rect)) => {
                (Some(rect.left().value), Some(rect.top().value))
            }
            _ => (None, None),
        };
        return Some(PageCoordinates::Page {
            page_index: target_page as usize,
            x,
            y,
        });
    }
    match action {
        Some(PdfAction::Uri(action)) => match action.uri() {
            Ok(uri) if !uri.trim().is_empty() => Some(PageCoordinates::Uri(uri.trim().to_string())),
            _ => None,
        },
        _ => None,
    }
}

/// Converts a target's coordinates, which are in the page it points to, into
/// display points. Skips targets outside the document.
fn resolve_target(document: &mut OpenDocument<'_>, target: PageCoordinates) -> Option<LinkTarget> {
    match target {
        PageCoordinates::Uri(uri) => Some(LinkTarget::Uri(uri)),
        PageCoordinates::Page { page_index, .. }
            if page_index >= document.document.pages().len() as usize =>
        {
            None
        }
        PageCoordinates::Page {
            page_index,
            x: None,
            y: None,
        } => Some(LinkTarget::Page {
            page_index,
            x: None,
            y: None,
        }),
        PageCoordinates::Page {
            page_index,
            x: target_x,
            y: target_y,
        } => {
            // On an unrotated page each display coordinate depends only on the
            // matching page coordinate, so a missing one can be filled in and dropped.
            let converted = document.page(page_index).ok().and_then(|page| {
                to_display_points(page, target_x.unwrap_or(0.), target_y.unwrap_or(0.))
            });
            let (display_x, display_y) = converted.unzip();
            Some(LinkTarget::Page {
                page_index,
                x: target_x.and(display_x),
                y: target_y.and(display_y),
            })
        }
    }
}

/// The destination of a link or bookmark, following a GoTo action's destination
/// when the object itself doesn't carry one.
fn action_destination<'a>(action: Option<&'a PdfAction<'a>>) -> Option<PdfDestination<'a>> {
    match action {
        Some(PdfAction::LocalDestination(action)) => action.destination().ok(),
        _ => None,
    }
}

fn page_links(document: &mut OpenDocument<'_>, page_index: usize) -> Result<Vec<PageLink>> {
    let mut found = Vec::new();
    {
        let page = document.page(page_index)?;
        for link in page.links().iter() {
            let Ok(rect) = link.rect() else {
                continue;
            };
            let (Some((left, top)), Some((right, bottom))) = (
                to_display_points(page, rect.left().value, rect.top().value),
                to_display_points(page, rect.right().value, rect.bottom().value),
            ) else {
                continue;
            };
            let action = link.action();
            let destination = link.destination().or(action_destination(action.as_ref()));
            let Some(target) = target_coordinates(destination, action.as_ref()) else {
                continue;
            };
            found.push((
                left.min(right),
                top.min(bottom),
                (right - left).abs(),
                (bottom - top).abs(),
                target,
            ));
        }
    }

    let mut links = Vec::with_capacity(found.len());
    for (x, y, width, height, target) in found {
        let Some(target) = resolve_target(document, target) else {
            continue;
        };
        links.push(PageLink {
            x,
            y,
            width,
            height,
            target,
        });
    }
    Ok(links)
}

/// Finds every occurrence of `query` in `pages`, case-insensitively, with one
/// rectangle per line of text a result covers.
fn search_pages(
    document: &mut OpenDocument<'_>,
    query: &str,
    pages: std::ops::Range<usize>,
) -> Result<Vec<PageMatch>> {
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let options = PdfSearchOptions::new();
    let mut matches = Vec::new();
    for page_index in pages {
        let page = document.page(page_index)?;
        let Ok(text_page) = page.text() else {
            continue;
        };
        let Ok(search) = text_page.search(query, &options) else {
            continue;
        };
        while let Some(segments) = search.find_next() {
            let mut rects = Vec::new();
            for segment in segments.iter() {
                let bounds = segment.bounds();
                let (Some((left, top)), Some((right, bottom))) = (
                    to_display_points(page, bounds.left().value, bounds.top().value),
                    to_display_points(page, bounds.right().value, bounds.bottom().value),
                ) else {
                    continue;
                };
                let rect = PageRect {
                    x: left.min(right),
                    y: top.min(bottom),
                    width: (right - left).abs(),
                    height: (bottom - top).abs(),
                };
                if rect.width > 0. && rect.height > 0. {
                    rects.push(rect);
                }
            }
            if !rects.is_empty() {
                matches.push(PageMatch { page_index, rects });
            }
        }
    }
    Ok(matches)
}

/// Reads the document's outline (bookmarks) depth-first in reading order.
fn document_outline(document: &mut OpenDocument<'_>) -> Result<Vec<OutlineEntry>> {
    let mut found = Vec::new();
    // Bookmarks borrow the document, so their targets are resolved afterwards.
    {
        let Some(root) = document.document.bookmarks().root() else {
            return Ok(Vec::new());
        };
        let mut visited = HashSet::new();
        let mut pending = vec![(root, 0)];
        while let Some((bookmark, level)) = pending.pop() {
            // Outline trees may be malformed and cyclic, so never visit twice.
            if !visited.insert(bookmark.clone()) {
                continue;
            }
            // Popped last, so the walk is depth-first: children before siblings.
            if let Some(sibling) = bookmark.next_sibling() {
                pending.push((sibling, level));
            }
            if let Some(child) = bookmark.first_child() {
                pending.push((child, level + 1));
            }
            let Some(title) = bookmark.title().filter(|title| !title.trim().is_empty()) else {
                continue;
            };
            let action = bookmark.action();
            let destination = bookmark
                .destination()
                .or(action_destination(action.as_ref()));
            let Some(target) = target_coordinates(destination, action.as_ref()) else {
                continue;
            };
            found.push((title, level, target));
        }
    }

    let mut entries = Vec::with_capacity(found.len());
    for (title, level, target) in found {
        if let Some(target) = resolve_target(document, target) {
            entries.push(OutlineEntry {
                title,
                level,
                target,
            });
        }
    }
    Ok(entries)
}

/// Reads a page's characters with their rectangles, in display points.
fn page_chars(document: &mut OpenDocument<'_>, page_index: usize) -> Result<Vec<PageChar>> {
    let mut chars = Vec::new();
    let page = document.page(page_index)?;
    let Ok(text_page) = page.text() else {
        return Ok(chars);
    };
    for ch in text_page.chars().iter() {
        let Some(character) = ch.unicode_char() else {
            continue;
        };
        let rect = ch
            .loose_bounds()
            .or_else(|_| ch.tight_bounds())
            .ok()
            .and_then(|bounds| {
                let (Some((left, top)), Some((right, bottom))) = (
                    to_display_points(page, bounds.left().value, bounds.top().value),
                    to_display_points(page, bounds.right().value, bounds.bottom().value),
                ) else {
                    return None;
                };
                Some(PageRect {
                    x: left.min(right),
                    y: top.min(bottom),
                    width: (right - left).abs(),
                    height: (bottom - top).abs(),
                })
            });
        chars.push(PageChar {
            character,
            x: rect.map_or(0., |rect| rect.x),
            y: rect.map_or(0., |rect| rect.y),
            width: rect.map_or(0., |rect| rect.width),
            height: rect.map_or(0., |rect| rect.height),
        });
    }
    Ok(chars)
}

fn page_thumbnails(
    document: &mut OpenDocument<'_>,
    pages: std::ops::Range<usize>,
    width: u32,
    height: u32,
) -> Result<Vec<PageThumbnail>> {
    anyhow::ensure!(
        (1..=MAX_TILE_EDGE).contains(&width) && (1..=MAX_TILE_EDGE).contains(&height),
        "invalid thumbnail dimensions: {width} x {height}"
    );
    let mut thumbnails = Vec::new();
    for page_index in pages {
        let page = document.page(page_index)?;
        let config = PdfRenderConfig::new()
            .set_target_width(width as i32)
            .set_maximum_height(height as i32)
            .set_format(PdfBitmapFormat::BGRA)
            .set_reverse_byte_order(false)
            .set_clear_color(PdfColor::WHITE)
            .render_annotations(true);
        let bitmap = page.render_with_config(&config).with_context(|| {
            format!(
                "Pdfium failed to render page {} as a thumbnail",
                page_index + 1
            )
        })?;
        let (width, height) = (bitmap.width() as u32, bitmap.height() as u32);
        let bgra = bitmap.as_raw_bytes();
        anyhow::ensure!(
            !bgra.is_empty() && width > 0 && height > 0,
            "page {} rendered to an empty thumbnail",
            page_index + 1
        );
        thumbnails.push(PageThumbnail {
            page_index,
            width,
            height,
            bgra,
        });
    }
    Ok(thumbnails)
}

/// Reads the annotations of every page, in reading order.
fn document_annotations(document: &mut OpenDocument<'_>) -> Result<Vec<AnnotationEntry>> {
    let page_count = document.document.pages().len() as usize;
    let mut found = Vec::new();
    for page_index in 0..page_count {
        let page = document.page(page_index)?;
        for annotation in page.annotations().iter() {
            let kind = match annotation.annotation_type() {
                PdfPageAnnotationType::Text => AnnotationKind::Note,
                PdfPageAnnotationType::FreeText => AnnotationKind::FreeText,
                PdfPageAnnotationType::Highlight => AnnotationKind::Highlight,
                PdfPageAnnotationType::Underline => AnnotationKind::Underline,
                PdfPageAnnotationType::Squiggly => AnnotationKind::Squiggly,
                PdfPageAnnotationType::Strikeout => AnnotationKind::StrikeOut,
                PdfPageAnnotationType::Square => AnnotationKind::Square,
                PdfPageAnnotationType::Circle => AnnotationKind::Circle,
                PdfPageAnnotationType::Stamp => AnnotationKind::Stamp,
                PdfPageAnnotationType::Ink => AnnotationKind::Ink,
                // Links are clickable on the page; widgets, popups and the rest
                // are plumbing rather than content to list.
                PdfPageAnnotationType::Link
                | PdfPageAnnotationType::Popup
                | PdfPageAnnotationType::Widget
                | PdfPageAnnotationType::XfaWidget
                | PdfPageAnnotationType::Unknown => continue,
                _ => AnnotationKind::Other,
            };
            let bounds = annotation.bounds().ok();
            found.push((
                page_index,
                kind,
                annotation.contents().unwrap_or_default(),
                bounds,
            ));
        }
    }

    // Rectangles are converted once the pages are no longer borrowed.
    let mut entries = Vec::with_capacity(found.len());
    for (page_index, kind, contents, bounds) in found {
        let rect = bounds.and_then(|bounds| {
            let page = document.page(page_index).ok()?;
            let (Some((left, top)), Some((right, bottom))) = (
                to_display_points(page, bounds.left().value, bounds.top().value),
                to_display_points(page, bounds.right().value, bounds.bottom().value),
            ) else {
                return None;
            };
            Some(PageRect {
                x: left.min(right),
                y: top.min(bottom),
                width: (right - left).abs(),
                height: (bottom - top).abs(),
            })
        });
        entries.push(AnnotationEntry {
            page_index,
            kind,
            contents,
            rect,
        });
    }
    Ok(entries)
}
