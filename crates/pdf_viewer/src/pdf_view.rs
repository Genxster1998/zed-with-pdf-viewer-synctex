use std::{
    any::Any,
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Context as _;
use editor::{
    Editor, EditorEvent, EditorSettings, RevealInFileManager,
    actions::{Copy as EditorCopy, SelectAll as EditorSelectAll},
    items::entry_git_aware_label_color,
};
use file_icons::FileIcons;
use futures::channel::oneshot;
use gpui::{
    AnyElement, App, Bounds, BoxShadow, ClipboardItem, ContentMask, Context, Corners, Element,
    ElementId, Entity, EventEmitter, FocusHandle, Focusable, Font, GlobalElementId, Hsla,
    ImageSource, InspectorElementId, InteractiveElement, IntoElement, LayoutId, ListAlignment,
    ListState, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement,
    PinchEvent, Pixels, Point, Render, RenderImage, ScrollEvent, SharedString, Style, Styled,
    Subscription, Task, WeakEntity, Window, accesskit, actions, div, fill, hsla, img, list,
    outline, point, px, size,
};
use image::{Frame, RgbaImage};
use kkpdf_zed::{
    AnnotationEntry, DocumentId, LinkTarget, OutlineEntry, PageChar, PageLink, PageMatch, PageRect,
    PdfWorker, RenderTicket, RenderedTile, TileRequest,
};
use language::File as _;
use project::{Project, git_store::GitStoreEvent};
use serde::{Deserialize, Serialize};
use settings::Settings;
use smallvec::smallvec;
use theme_settings::ThemeSettings;
use ui::{ScrollAxes, Scrollbars, Tooltip, WithScrollbar, prelude::*};
use util::{ResultExt as _, paths::PathExt};
use workspace::{
    ItemId, ItemNavHistory, ItemSettings, Pane, Toast, ToolbarItemLocation, Workspace, WorkspaceId,
    delete_unloaded_items,
    invalid_item_view::InvalidItemView,
    item::{HighlightedText, Item, ItemEvent, ProjectItem, SerializableItem, TabContentParams},
    notifications::NotificationId,
};

use crate::{
    HoverPreviewSettings,
    layout::{
        MAX_ZOOM, MIN_ZOOM, PAGE_GAP, PageAnchor, PageLayout, PageSpread, TileRect, ZOOM_STEP,
        ZoomMode, raster_size, tiles_intersecting,
    },
    pdf_item::{LocalPdfVersion, PdfItem, PdfItemEvent},
    persistence::PdfViewerDb,
    scroll::PdfScrollHandle,
    synctex::{self, PdfBox},
};

actions!(
    pdf_viewer,
    [
        /// Zoom in.
        ZoomIn,
        /// Zoom out.
        ZoomOut,
        /// Show pages at their physical size (100%).
        ActualSize,
        /// Fit the page width to the view.
        FitWidth,
        /// Fit a whole page inside the view.
        FitPage,
        /// Go to the next page.
        NextPage,
        /// Go to the previous page.
        PreviousPage,
        /// Go to the first page.
        FirstPage,
        /// Go to the last page.
        LastPage,
        /// Scroll up a little.
        ScrollUp,
        /// Scroll down a little.
        ScrollDown,
        /// Scroll up by one screen.
        ScrollPageUp,
        /// Scroll down by one screen.
        ScrollPageDown,
        /// Edit the current page number to jump to a page.
        GoToPage,
        /// Reload the PDF from disk, for builds that happen outside the project.
        Reload,
        /// Open the search bar.
        Search,
        /// Go to the next search result.
        SearchNext,
        /// Go to the previous search result.
        SearchPrevious,
        /// Close the search bar.
        SearchDismiss,
        /// Show or hide the sidebar.
        ToggleSidebar,
        /// Switch between single pages, book-style spreads with the first page
        /// alone, and spreads starting with the first two pages.
        ToggleDualPage,
        /// Copy the selected text.
        Copy,
        /// Select every character of the document.
        SelectAll,
    ]
);

/// Distance scrolled by a single line of mouse wheel or arrow key.
const LINE_HEIGHT: Pixels = px(40.);
/// How long the zoom must stay unchanged before pages are re-rasterized at the
/// new resolution. Until then the existing tiles are scaled, keeping pinch and
/// resize smooth.
const RASTER_SETTLE: Duration = Duration::from_millis(120);
/// Upper bound on GPU memory spent on cached tiles.
const TILE_CACHE_BYTES: usize = 384 * 1024 * 1024;
/// Delay before persisting the scroll position after the user stops scrolling.
const SERIALIZE_DEBOUNCE: Duration = Duration::from_millis(500);
/// How long the boxes found by a SyncTeX jump stay highlighted.
const HIGHLIGHT_DURATION: Duration = Duration::from_secs(2);
/// Space around a highlighted box, in points, so descenders are covered too.
const HIGHLIGHT_PADDING: f32 = 2.;
/// How far the mouse may move between pressing and releasing on a link for the
/// press to count as a click rather than a drag.
const LINK_CLICK_SLOP: Pixels = px(4.);
const LINK_PREVIEW_DELAY: Duration = Duration::from_millis(450);
/// How long typing in the search bar must settle before the document is searched.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);
/// Pages searched per worker job, so renders are served between search jobs.
const SEARCH_CHUNK_PAGES: usize = 16;
const DEFAULT_SIDEBAR_WIDTH: Pixels = px(280.);
const MIN_SIDEBAR_WIDTH: Pixels = px(160.);
const MAX_SIDEBAR_WIDTH: Pixels = px(440.);
const SIDEBAR_PANE_FRACTION: f32 = 0.55;
const THUMBNAIL_PADDING: Pixels = px(16.);
const THUMBNAIL_MAX_HEIGHT: Pixels = px(384.);
const THUMBNAIL_PREFETCH_PAGES: usize = 2;
/// Space between text selection rectangles, in points, that still counts as one line.
const SELECTION_LINE_GAP: f32 = 20.;
/// Search matches other than the current one.
const SEARCH_HIGHLIGHT: Hsla = hsla(50. / 360., 1., 0.5, 0.3);
/// The search result the view is currently on.
const SEARCH_HIGHLIGHT_CURRENT: Hsla = hsla(28. / 360., 1., 0.5, 0.55);
/// The selected text.
const SELECTION_HIGHLIGHT: Hsla = hsla(215. / 360., 0.65, 0.5, 0.3);

/// The character of a page's text nearest to a point, in display points.
fn char_index_at(chars: &[PageChar], x: f32, y: f32) -> Option<usize> {
    let mut best = None;
    for (index, ch) in chars.iter().enumerate() {
        if ch.width <= 0. || ch.height <= 0. {
            continue;
        }
        let (left, top) = (ch.x, ch.y);
        let (right, bottom) = (ch.x + ch.width, ch.y + ch.height);
        if x >= left && x <= right && y >= top && y <= bottom {
            return Some(index);
        }
        let vertical = if y < top {
            top - y
        } else if y > bottom {
            y - bottom
        } else {
            0.
        };
        let horizontal = if x < left {
            left - x
        } else if x > right {
            x - right
        } else {
            0.
        };
        if best.map_or(true, |(_, (best_vertical, best_horizontal))| {
            (vertical, horizontal) < (best_vertical, best_horizontal)
        }) {
            best = Some((index, (vertical, horizontal)));
        }
    }
    best.map(|(index, _)| index)
}

/// Merges the characters of a selection into one rectangle per line of text.
fn selection_rects(chars: &[PageChar]) -> Vec<PageRect> {
    let mut rects = Vec::new();
    // The run being merged: left, top, right, bottom.
    let mut current: Option<(f32, f32, f32, f32)> = None;
    for ch in chars {
        if ch.width <= 0. || ch.height <= 0. {
            continue;
        }
        let (left, top, right, bottom) = (ch.x, ch.y, ch.x + ch.width, ch.y + ch.height);
        let same_line = current.is_some_and(|(_, run_top, run_right, run_bottom)| {
            let overlap = bottom.min(run_bottom) - top.max(run_top);
            let height = (bottom - top).min(run_bottom - run_top);
            overlap > height * 0.3 && left <= run_right + SELECTION_LINE_GAP
        });
        current = if same_line {
            current.map(|(run_left, run_top, run_right, run_bottom)| {
                (
                    run_left.min(left),
                    run_top.min(top),
                    run_right.max(right),
                    run_bottom.max(bottom),
                )
            })
        } else {
            if let Some((run_left, run_top, run_right, run_bottom)) = current.take() {
                rects.push(PageRect {
                    x: run_left,
                    y: run_top,
                    width: run_right - run_left,
                    height: run_bottom - run_top,
                });
            }
            Some((left, top, right, bottom))
        };
    }
    if let Some((run_left, run_top, run_right, run_bottom)) = current {
        rects.push(PageRect {
            x: run_left,
            y: run_top,
            width: run_right - run_left,
            height: run_bottom - run_top,
        });
    }
    rects
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TileKey {
    generation: u64,
    page_index: usize,
    /// Raster scale in device pixels per point, multiplied by 1024.
    scale: u32,
    column: u32,
    row: u32,
}

struct CachedTile {
    image: Arc<RenderImage>,
    tile: TileRect,
    scale: f32,
    last_used: u64,
}

struct PendingTile {
    _ticket: RenderTicket,
    _task: Task<()>,
}

#[derive(Default)]
struct TileCache {
    tiles: HashMap<TileKey, CachedTile>,
    pending: HashMap<TileKey, PendingTile>,
    failed: HashSet<TileKey>,
    frame: u64,
}

impl TileCache {
    fn bytes(&self) -> usize {
        self.tiles
            .values()
            .map(|tile| tile.tile.width as usize * tile.tile.height as usize * 4)
            .sum()
    }

    fn clear(&mut self, window: &mut Window) {
        for (_, tile) in self.tiles.drain() {
            window.drop_image(tile.image).log_err();
        }
        self.pending.clear();
        self.failed.clear();
    }

    /// Evicts least recently used tiles that weren't drawn this frame.
    fn evict(&mut self, window: &mut Window) {
        let mut bytes = self.bytes();
        if bytes <= TILE_CACHE_BYTES {
            return;
        }
        let mut candidates: Vec<_> = self
            .tiles
            .iter()
            .filter(|(_, tile)| tile.last_used < self.frame)
            .map(|(key, tile)| (tile.last_used, *key))
            .collect();
        candidates.sort_unstable_by_key(|(last_used, _)| *last_used);
        for (_, key) in candidates {
            if bytes <= TILE_CACHE_BYTES {
                break;
            }
            if let Some(tile) = self.tiles.remove(&key) {
                bytes -= tile.tile.width as usize * tile.tile.height as usize * 4;
                window.drop_image(tile.image).log_err();
            }
        }
    }
}

enum PageLinksState {
    Loading { _task: Task<()> },
    Loaded(Vec<PageLink>),
}

/// Links of the pages that have been on screen, for one version of the document.
#[derive(Default)]
struct PageLinks {
    generation: u64,
    pages: HashMap<usize, PageLinksState>,
}

/// In-document search while the search bar is open.
struct SearchState {
    query_editor: Entity<Editor>,
    /// The query the search state belongs to, without trailing padding.
    query: String,
    matches: Vec<PageMatch>,
    /// Index of the match the view is on, in `matches`.
    current: Option<usize>,
    /// The page the search started on, so the first match is the nearest one.
    start_page: usize,
    /// Increments on every restarted search; results of older searches are dropped.
    generation: u64,
    /// Chunks still to be awaited for the current generation.
    pending_chunks: usize,
    debounce: Option<Task<()>>,
    chunk_tasks: Vec<Task<()>>,
    _subscription: Subscription,
}

/// The document's outline, fetched on first use and after every reload.
enum OutlineState {
    Fetching { _task: Task<()> },
    Loaded(Vec<OutlineEntry>),
}

struct ThumbnailsState {
    list: ListState,
    visible: Range<usize>,
    images: HashMap<usize, ThumbnailImage>,
    pending: Option<Task<()>>,
    requested_size: Option<(u32, u32)>,
    raster_size: Option<(u32, u32)>,
    resize_task: Option<Task<()>>,
}

struct ThumbnailImage {
    raster_size: (u32, u32),
    image: Option<Arc<RenderImage>>,
}

struct DraggedPdfSidebar(gpui::EntityId);

struct LinkPreview {
    target: PageAnchor,
    settings: HoverPreviewSettings,
    pointer: Point<Pixels>,
    viewport: Bounds<Pixels>,
    scroll_position: Point<Pixels>,
    raster_scale: f32,
    image: Option<Arc<RenderImage>>,
    _task: Task<()>,
}

fn thumbnail_raster_size(list_width: Pixels, scale_factor: f32) -> (u32, u32) {
    let bucket = |length: Pixels, max_pixels: u32| {
        ((f32::from(length) * scale_factor).ceil() as u32)
            .clamp(1, max_pixels)
            .next_multiple_of(32)
    };
    (
        bucket(list_width - THUMBNAIL_PADDING * 2., 768),
        bucket(THUMBNAIL_MAX_HEIGHT, 1024),
    )
}

impl ThumbnailsState {
    fn wanted_pages(&self) -> Range<usize> {
        if self.visible.is_empty() {
            return self.visible.clone();
        }
        self.visible.start.saturating_sub(THUMBNAIL_PREFETCH_PAGES)
            ..(self.visible.end + THUMBNAIL_PREFETCH_PAGES).min(self.list.item_count())
    }
}

/// The document's annotations, fetched on first use and after every reload.
enum AnnotationsState {
    Fetching { _task: Task<()> },
    Loaded(Vec<AnnotationEntry>),
}

/// Which page of the sidebar is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SidebarTab {
    #[default]
    Outline,
    Thumbnails,
    Annotations,
}

enum PageTextsState {
    Loading { _task: Task<()> },
    Loaded(Vec<PageChar>),
}

/// The text of the pages that have been on screen, for one document version.
#[derive(Default)]
struct PageTexts {
    generation: u64,
    pages: HashMap<usize, PageTextsState>,
}

/// A position in the document's text: a character index within a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct TextPosition {
    page_index: usize,
    char_index: usize,
}

/// The selected text, from `start` through `end` (inclusive) in reading order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TextSelection {
    start: TextPosition,
    end: TextPosition,
}

/// View state persisted across restarts.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SerializedViewState {
    zoom_mode: ZoomMode,
    anchor: Option<PageAnchor>,
    #[serde(default, alias = "outline_open")]
    sidebar_open: bool,
    #[serde(default)]
    sidebar_width: Option<f32>,
    #[serde(default)]
    page_spread: PageSpread,
}

pub enum PdfViewEvent {
    TitleChanged,
    StateChanged,
}

pub struct PdfView {
    pdf_item: Entity<PdfItem>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    scroll: PdfScrollHandle,
    zoom_mode: ZoomMode,
    layout: Option<PageLayout>,
    layout_generation: u64,
    /// A page position to bring to a viewport-relative point after the next layout.
    pending_anchor: Option<(PageAnchor, Point<Pixels>)>,
    /// Zoom that tiles are currently rasterized for; trails the displayed zoom.
    raster_zoom: Option<f32>,
    zoom_changed_at: Instant,
    settle_task: Option<Task<()>>,
    serialize_task: Option<Task<()>>,
    drag_position: Option<Point<Pixels>>,
    tiles: TileCache,
    page_edit_requested: bool,
    workspace: Option<WeakEntity<Workspace>>,
    /// Boxes shown by a SyncTeX jump until `highlight_task` clears them.
    highlight: Vec<PdfBox>,
    highlight_task: Option<Task<()>>,
    links: PageLinks,
    /// Whether the mouse is over a link, which shows a pointing hand.
    hovering_link: bool,
    link_preview: Option<LinkPreview>,
    /// A link pressed with the mouse, followed if the button is released close by.
    pressed_link: Option<(Point<Pixels>, LinkTarget)>,
    nav_history: Option<ItemNavHistory>,
    /// Whether the sidebar is shown.
    sidebar_open: bool,
    sidebar_width: Pixels,
    /// Which page of the sidebar is shown.
    sidebar_tab: SidebarTab,
    /// How pages are grouped into rows.
    page_spread: PageSpread,
    /// The document's outline, fetched on demand.
    outline: Option<OutlineState>,
    /// The document's thumbnails, fetched on demand.
    thumbnails: Option<ThumbnailsState>,
    /// The document's annotations, fetched on demand.
    annotations: Option<AnnotationsState>,
    /// In-document search state while the search bar is open.
    search: Option<SearchState>,
    /// The text of the pages that have been on screen.
    texts: PageTexts,
    /// The selected text, while any is selected.
    selection: Option<TextSelection>,
    /// Where a selection drag started, while the button is held.
    selection_drag: Option<TextPosition>,
}

impl PdfView {
    pub fn new(
        pdf_item: Entity<PdfItem>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.subscribe_in(&pdf_item, window, Self::on_pdf_item_event)
            .detach();
        let git_store = project.read(cx).git_store().clone();
        cx.subscribe(&git_store, |_, _, event, cx| {
            if matches!(event, GitStoreEvent::DiffBaseChanged(_)) {
                cx.emit(PdfViewEvent::TitleChanged);
            }
        })
        .detach();
        cx.on_release_in(window, |this, window, cx| {
            if this.layout.is_some()
                && let Some(view_state) = serde_json::to_string(&this.serialized_state()).log_err()
            {
                let pdf_path = this.pdf_item.read(cx).path_on_host(cx);
                let db = PdfViewerDb::global(cx);
                let updated_at = current_unix_timestamp();
                cx.background_spawn(async move {
                    db.save_path_state(pdf_path, view_state, updated_at)
                        .await
                        .log_err();
                    db.prune_path_states().await.log_err();
                })
                .detach();
            }
            this.tiles.clear(window);
            this.release_thumbnails(window);
            this.release_link_preview(window);
        })
        .detach();

        let mut this = Self {
            pdf_item,
            project,
            focus_handle: cx.focus_handle(),
            scroll: PdfScrollHandle::default(),
            zoom_mode: ZoomMode::Auto,
            layout: None,
            layout_generation: 0,
            pending_anchor: None,
            raster_zoom: None,
            zoom_changed_at: Instant::now(),
            settle_task: None,
            serialize_task: None,
            drag_position: None,
            tiles: TileCache::default(),
            page_edit_requested: false,
            workspace: None,
            highlight: Vec::new(),
            highlight_task: None,
            links: PageLinks::default(),
            hovering_link: false,
            link_preview: None,
            pressed_link: None,
            nav_history: None,
            sidebar_open: false,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            sidebar_tab: SidebarTab::default(),
            page_spread: PageSpread::default(),
            outline: None,
            thumbnails: None,
            annotations: None,
            search: None,
            texts: PageTexts::default(),
            selection: None,
            selection_drag: None,
        };
        let pdf_path = this.pdf_item.read(cx).path_on_host(cx);
        if let Some(view_state) = PdfViewerDb::global(cx)
            .get_path_state(pdf_path)
            .log_err()
            .flatten()
            && let Some(state) = serde_json::from_str::<SerializedViewState>(&view_state).log_err()
        {
            this.restore_state(state, cx);
        }
        this
    }

    /// Absolute path of the PDF on the machine that has it, which is a remote machine
    /// in remote projects.
    pub fn path_on_host(&self, cx: &App) -> PathBuf {
        self.pdf_item.read(cx).path_on_host(cx)
    }

    fn on_pdf_item_event(
        &mut self,
        _: &Entity<PdfItem>,
        event: &PdfItemEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            PdfItemEvent::FileHandleChanged => cx.emit(PdfViewEvent::TitleChanged),
            PdfItemEvent::ReloadFailed(_) => return,
            // Old tiles stay cached and keep being drawn as placeholders until the
            // re-rendered tiles arrive, so a reload doesn't flash.
            PdfItemEvent::Reloaded => {
                self.tiles.failed.clear();
                self.release_link_preview(window);
                // Everything below read the whole document, so fetch it for the
                // new version when it is next shown.
                self.outline = None;
                self.annotations = None;
                self.release_thumbnails(window);
                let page_count = self.page_count(cx);
                if let Some(state) = &self.thumbnails {
                    let mut scroll_top = state.list.logical_scroll_top();
                    state.list.reset(page_count);
                    scroll_top.item_ix = scroll_top.item_ix.min(page_count.saturating_sub(1));
                    scroll_top.offset_in_item = Pixels::ZERO;
                    state.list.scroll_to(scroll_top);
                }
                if self.sidebar_open {
                    self.request_sidebar_data(self.sidebar_tab, cx);
                }
                self.selection = None;
                if self.search.is_some() {
                    self.restart_search(cx);
                }
            }
        }
        cx.notify();
    }

    /// True while page tiles are still being rasterized for the current view.
    pub fn is_rendering(&self) -> bool {
        !self.tiles.pending.is_empty()
    }

    pub fn page_count(&self, cx: &App) -> usize {
        self.pdf_item.read(cx).document().pages.len()
    }

    /// Zero-based index of the page at the center of the viewport.
    pub fn current_page(&self) -> usize {
        let Some(layout) = &self.layout else {
            return 0;
        };
        let viewport = self.scroll.viewport_bounds();
        let center = self.scroll.scroll_position()
            + point(viewport.size.width / 2., viewport.size.height / 2.);
        layout
            .anchor_at(center)
            .map_or(0, |anchor| anchor.page_index)
    }

    pub fn zoom(&self) -> f32 {
        self.layout.as_ref().map_or(1., |layout| layout.zoom)
    }

    pub fn zoom_mode(&self) -> ZoomMode {
        self.zoom_mode
    }

    pub(crate) fn take_page_edit_request(&mut self) -> bool {
        std::mem::take(&mut self.page_edit_requested)
    }

    /// Captures what is at `viewport_point` so it stays there across a relayout.
    fn anchor_viewport_point(&mut self, viewport_point: Point<Pixels>) {
        if let Some(layout) = &self.layout
            && let Some(anchor) = layout.anchor_at(self.scroll.scroll_position() + viewport_point)
        {
            self.pending_anchor = Some((anchor, viewport_point));
        }
    }

    fn viewport_center(&self) -> Point<Pixels> {
        let viewport = self.scroll.viewport_bounds();
        point(viewport.size.width / 2., viewport.size.height / 2.)
    }

    pub fn set_zoom_mode(
        &mut self,
        zoom_mode: ZoomMode,
        window_point: Option<Point<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let zoom_mode = match zoom_mode {
            ZoomMode::Fixed(zoom) => ZoomMode::Fixed(zoom.clamp(MIN_ZOOM, MAX_ZOOM)),
            mode => mode,
        };
        if zoom_mode == self.zoom_mode {
            return;
        }
        let viewport = self.scroll.viewport_bounds();
        let viewport_point = window_point
            .map(|point| point - viewport.origin)
            .unwrap_or_else(|| self.viewport_center());
        self.anchor_viewport_point(viewport_point);
        self.zoom_mode = zoom_mode;
        self.state_changed(cx);
        cx.notify();
    }

    fn zoom_by(
        &mut self,
        factor: f32,
        window_point: Option<Point<Pixels>>,
        cx: &mut Context<Self>,
    ) {
        let zoom = self.zoom() * factor;
        self.set_zoom_mode(ZoomMode::Fixed(zoom), window_point, cx);
    }

    pub fn zoom_in(&mut self, _: &ZoomIn, _: &mut Window, cx: &mut Context<Self>) {
        self.zoom_by(ZOOM_STEP, None, cx);
    }

    pub fn zoom_out(&mut self, _: &ZoomOut, _: &mut Window, cx: &mut Context<Self>) {
        self.zoom_by(1. / ZOOM_STEP, None, cx);
    }

    pub fn actual_size(&mut self, _: &ActualSize, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom_mode(ZoomMode::Fixed(1.), None, cx);
    }

    pub fn fit_width(&mut self, _: &FitWidth, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom_mode(ZoomMode::FitWidth, None, cx);
    }

    pub fn fit_page(&mut self, _: &FitPage, _: &mut Window, cx: &mut Context<Self>) {
        let page = self.current_page();
        self.set_zoom_mode(ZoomMode::FitPage, None, cx);
        self.go_to_page(page, cx);
    }

    pub fn go_to_page(&mut self, page_index: usize, cx: &mut Context<Self>) {
        let last = self.page_count(cx).saturating_sub(1);
        // Applied after layout, so it also works right after a zoom change.
        self.pending_anchor = Some((
            PageAnchor {
                page_index: page_index.min(last),
                x: 0.,
                y: 0.,
            },
            point(Pixels::ZERO, PAGE_GAP / 2.),
        ));
        self.state_changed(cx);
        cx.notify();
    }

    /// Schedules a scroll that moves `top_left` to a tenth of the way across and
    /// a third of the way down the view after the next layout, unless the whole
    /// rectangle from `top_left` to `bottom_right` is already visible.
    fn reveal_anchor(
        &mut self,
        top_left: PageAnchor,
        bottom_right: PageAnchor,
        cx: &mut Context<Self>,
    ) {
        let viewport = self.scroll.viewport_bounds().size;
        let visible = Bounds::new(self.scroll.scroll_position(), viewport);
        let on_screen = self.layout_generation == self.pdf_item.read(cx).generation()
            && self.layout.as_ref().is_some_and(|layout| {
                [top_left, bottom_right].into_iter().all(|anchor| {
                    layout
                        .position_of(anchor)
                        .is_some_and(|position| visible.contains(&position))
                })
            });
        if !on_screen {
            // Applied after layout, so it also works for a view that was just opened.
            self.pending_anchor = Some((
                top_left,
                point(viewport.width / 10., (viewport.height / 3.).max(px(48.))),
            ));
            self.state_changed(cx);
        }
    }

    pub(crate) fn reveal_synctex_boxes(
        &mut self,
        boxes: Vec<PdfBox>,
        version: Option<LocalPdfVersion>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        let Some(version) = version else {
            self.reveal_boxes(boxes, cx);
            return Task::ready(Ok(()));
        };
        let reload = self
            .pdf_item
            .update(cx, |item, cx| item.wait_for_local_version(version, cx));
        cx.spawn(async move |view, cx| {
            reload.await?;
            view.update(cx, |view, cx| {
                anyhow::ensure!(
                    view.pdf_item.read(cx).shows_local_version(version),
                    "the PDF changed during forward search. Run forward search again."
                );
                view.reveal_boxes(boxes, cx);
                Ok(())
            })?
        })
    }

    /// Highlights `boxes` for a moment, first scrolling the first one a third of the way
    /// down the view unless it is already fully visible.
    pub fn reveal_boxes(&mut self, boxes: Vec<PdfBox>, cx: &mut Context<Self>) {
        let Some(first) = boxes.first().copied() else {
            return;
        };
        let top_left = PageAnchor {
            page_index: first.page_index,
            x: first.x,
            y: first.y,
        };
        let bottom_right = PageAnchor {
            x: first.x + first.width,
            y: first.y + first.height,
            ..top_left
        };
        self.reveal_anchor(top_left, bottom_right, cx);
        self.highlight = boxes;
        self.highlight_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HIGHLIGHT_DURATION).await;
            this.update(cx, |this, cx| {
                this.highlight.clear();
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Whether the sidebar is shown.
    pub fn sidebar_open(&self) -> bool {
        self.sidebar_open
    }

    /// How pages are grouped into rows.
    pub fn page_spread(&self) -> PageSpread {
        self.page_spread
    }

    /// Opens the search bar, or focuses its editor when it is already open.
    pub fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = &self.search {
            let editor = search.query_editor.clone();
            editor.update(cx, |editor, cx| {
                editor.select_all(&EditorSelectAll, window, cx)
            });
            editor.focus_handle(cx).focus(window, cx);
            return;
        }

        let query_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search in document", window, cx);
            editor
        });
        let subscription = cx.subscribe(&query_editor, |this, _, event, cx| {
            if matches!(event, EditorEvent::Edited { .. }) {
                this.on_search_edited(cx);
            }
        });
        let start_page = self.current_page();
        self.search = Some(SearchState {
            query_editor: query_editor.clone(),
            query: String::new(),
            matches: Vec::new(),
            current: None,
            start_page,
            generation: 0,
            pending_chunks: 0,
            debounce: None,
            chunk_tasks: Vec::new(),
            _subscription: subscription,
        });
        query_editor.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Closes the search bar and clears the match highlights.
    pub fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search = None;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn focus_search_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(search) = &self.search {
            search.query_editor.focus_handle(cx).focus(window, cx);
        }
    }

    /// Restarts the search after the query changed, debounced while typing.
    fn on_search_edited(&mut self, cx: &mut Context<Self>) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        let text = search.query_editor.read(cx).text(cx);
        if text == search.query {
            return;
        }
        search.query = text;
        search.debounce = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_DEBOUNCE).await;
            this.update(cx, |this, cx| this.restart_search(cx)).ok();
        }));
    }

    /// Searches the whole document for the current query, page chunk by page
    /// chunk, dropping results that arrive for an older query.
    fn restart_search(&mut self, cx: &mut Context<Self>) {
        let Some(search) = self.search.as_mut() else {
            return;
        };
        search.debounce = None;
        search.chunk_tasks.clear();
        search.matches.clear();
        search.current = None;
        search.pending_chunks = 0;
        search.generation += 1;

        let query = search.query.trim().to_string();
        if query.is_empty() {
            cx.notify();
            return;
        }
        let document = self.pdf_item.read(cx).document().clone();
        let page_count = document.pages.len();
        let document_id = document.id;
        let generation = search.generation;
        let chunk_count = page_count.div_ceil(SEARCH_CHUNK_PAGES);
        search.pending_chunks = chunk_count;
        // One chunk in flight at a time: the worker serves search jobs before render jobs,
        // so handing it every chunk at once stalls scrolling until the whole document has
        // been searched.
        search.chunk_tasks.push(cx.spawn(async move |this, cx| {
            for (index, chunk_start) in (0..page_count).step_by(SEARCH_CHUNK_PAGES).enumerate() {
                let Some(worker) = PdfWorker::global().log_err() else {
                    return;
                };
                let pages = chunk_start..(chunk_start + SEARCH_CHUNK_PAGES).min(page_count);
                let (tx, rx) = oneshot::channel();
                worker.search(document_id, query.clone(), pages, move |result| {
                    tx.send(result).ok();
                });
                let matches = match rx.await {
                    Ok(Ok(matches)) => Some(matches),
                    Ok(Err(error)) => {
                        log::error!("failed to search the PDF: {error:#}");
                        None
                    }
                    Err(_) => None,
                };
                let current = this
                    .update(cx, |this, cx| {
                        this.on_search_chunk(generation, matches, index + 1 == chunk_count, cx)
                    })
                    .unwrap_or(false);
                // A newer query owns the search state now.
                if !current {
                    return;
                }
            }
        }));
        cx.notify();
    }

    /// Records the results of one searched page chunk, and reports whether this is still
    /// the current search, so a superseded chunk loop stops.
    fn on_search_chunk(
        &mut self,
        generation: u64,
        matches: Option<Vec<PageMatch>>,
        done: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut to_select = None;
        let mut current = false;
        if let Some(search) = self.search.as_mut()
            && search.generation == generation
        {
            current = true;
            search.pending_chunks = search.pending_chunks.saturating_sub(1);
            if let Some(matches) = matches {
                search.matches.extend(matches);
            }
            if search.current.is_none() {
                let start_page = search.start_page;
                to_select = search
                    .matches
                    .iter()
                    .position(|search_match| search_match.page_index >= start_page)
                    .or_else(|| done.then_some(0).filter(|_| !search.matches.is_empty()));
            }
        }
        if let Some(index) = to_select {
            self.select_match(index, cx);
        }
        cx.notify();
        current
    }

    /// Makes `index` the current match, scrolling it into view if needed.
    fn select_match(&mut self, index: usize, cx: &mut Context<Self>) {
        let mut anchor_rect = None;
        if let Some(search) = self.search.as_mut()
            && let Some(search_match) = search.matches.get(index)
        {
            search.current = Some(index);
            if let Some(first_rect) = search_match.rects.first().copied() {
                anchor_rect = Some((search_match.page_index, first_rect));
            }
        }
        let Some((page_index, first_rect)) = anchor_rect else {
            cx.notify();
            return;
        };
        let top_left = PageAnchor {
            page_index,
            x: first_rect.x,
            y: first_rect.y,
        };
        let bottom_right = PageAnchor {
            x: first_rect.x + first_rect.width,
            y: first_rect.y + first_rect.height,
            ..top_left
        };
        self.reveal_anchor(top_left, bottom_right, cx);
        cx.notify();
    }

    fn select_next_match(&mut self, cx: &mut Context<Self>) {
        let Some(search) = self.search.as_ref() else {
            return;
        };
        let len = search.matches.len();
        if len == 0 {
            return;
        }
        let next = match search.current {
            Some(current) => (current + 1) % len,
            None => search
                .matches
                .iter()
                .position(|search_match| search_match.page_index >= search.start_page)
                .unwrap_or(0),
        };
        self.select_match(next, cx);
    }

    fn select_previous_match(&mut self, cx: &mut Context<Self>) {
        let Some(search) = self.search.as_ref() else {
            return;
        };
        let len = search.matches.len();
        if len == 0 {
            return;
        }
        let previous = match search.current {
            Some(current) => (current + len - 1) % len,
            None => len - 1,
        };
        self.select_match(previous, cx);
    }

    /// Fetches the data of the shown sidebar page unless it is already known.
    fn request_sidebar_data(&mut self, tab: SidebarTab, cx: &mut Context<Self>) {
        match tab {
            SidebarTab::Outline => self.request_outline(cx),
            SidebarTab::Thumbnails => {
                let page_count = self.page_count(cx);
                self.thumbnails.get_or_insert_with(|| ThumbnailsState {
                    list: ListState::new(page_count, ListAlignment::Top, px(320.)),
                    visible: 0..0,
                    images: HashMap::new(),
                    pending: None,
                    requested_size: None,
                    raster_size: None,
                    resize_task: None,
                });
            }
            SidebarTab::Annotations => self.request_annotations(cx),
        }
    }

    /// Fetches the document's outline unless it is already known or being read.
    fn request_outline(&mut self, cx: &mut Context<Self>) {
        if self.outline.is_some() {
            return;
        }
        let (document, generation) = {
            let item = self.pdf_item.read(cx);
            (item.document().clone(), item.generation())
        };
        let Some(worker) = PdfWorker::global().log_err() else {
            // Without the worker nothing can be shown, so stop trying.
            self.outline = Some(OutlineState::Loaded(Vec::new()));
            cx.notify();
            return;
        };
        let (tx, rx) = oneshot::channel();
        worker.outline(document.id, move |result| {
            tx.send(result).ok();
        });
        let task = cx.spawn(async move |this, cx| {
            let entries = match rx.await {
                Ok(Ok(entries)) => entries,
                Ok(Err(error)) => {
                    log::error!("failed to read the PDF outline: {error:#}");
                    Vec::new()
                }
                Err(_) => Vec::new(),
            };
            this.update(cx, |this, cx| {
                if this.pdf_item.read(cx).generation() == generation {
                    this.outline = Some(OutlineState::Loaded(entries));
                    cx.notify();
                }
            })
            .ok();
        });
        self.outline = Some(OutlineState::Fetching { _task: task });
        cx.notify();
    }

    fn update_thumbnail_range(
        &mut self,
        generation: u64,
        visible: Range<usize>,
        raster_size: (u32, u32),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.sidebar_open
            || self.sidebar_tab != SidebarTab::Thumbnails
            || self.pdf_item.read(cx).generation() != generation
        {
            return;
        }
        let Some(state) = &mut self.thumbnails else {
            return;
        };
        state.visible = visible;
        let wanted = state.wanted_pages();
        state.images.retain(|page_index, image| {
            if wanted.contains(page_index) {
                true
            } else {
                if let Some(image) = image.image.take() {
                    window.drop_image(image).log_err();
                }
                false
            }
        });
        if state.requested_size != Some(raster_size) {
            state.requested_size = Some(raster_size);
            state.resize_task = None;
            if state.raster_size.is_none() {
                state.raster_size = Some(raster_size);
            } else if state.raster_size != Some(raster_size) {
                state.resize_task = Some(cx.spawn_in(window, async move |view, cx| {
                    cx.background_executor().timer(RASTER_SETTLE).await;
                    view.update_in(cx, |view, window, cx| {
                        if let Some(state) = &mut view.thumbnails {
                            state.raster_size = Some(raster_size);
                            state.resize_task = None;
                            view.request_next_thumbnail(window, cx);
                        }
                    })
                    .log_err();
                }));
            }
        }
        self.request_next_thumbnail(window, cx);
    }

    fn request_next_thumbnail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = &mut self.thumbnails else {
            return;
        };
        if state.pending.is_some() {
            return;
        }
        let Some(raster_size) = state.raster_size else {
            return;
        };
        let wanted = state.wanted_pages();
        let Some(page_index) = state.visible.clone().chain(wanted).find(|index| {
            state
                .images
                .get(index)
                .is_none_or(|image| image.raster_size != raster_size)
        }) else {
            return;
        };
        let Some(worker) = PdfWorker::global().log_err() else {
            return;
        };
        let item = self.pdf_item.read(cx);
        let generation = item.generation();

        // The worker serves thumbnail jobs before page tiles. Yield after each
        // page and choose again in case the user has scrolled somewhere else.
        let (sender, receiver) = oneshot::channel();
        worker.thumbnails(
            item.document().id,
            page_index..page_index + 1,
            raster_size.0,
            raster_size.1,
            move |result| {
                drop(sender.send(result));
            },
        );
        state.pending = Some(cx.spawn_in(window, async move |this, cx| {
            let thumbnail = match receiver.await {
                Ok(Ok(thumbnails)) => thumbnails.into_iter().next(),
                Ok(Err(error)) => {
                    log::error!("failed to render PDF thumbnail: {error:#}");
                    None
                }
                Err(_) => None,
            };
            this.update_in(cx, |this, window, cx| {
                let Some(state) = &mut this.thumbnails else {
                    return;
                };
                state.pending = None;
                if this.pdf_item.read(cx).generation() == generation
                    && state.raster_size == Some(raster_size)
                    && state.wanted_pages().contains(&page_index)
                {
                    let image = thumbnail
                        .and_then(|thumbnail| {
                            render_image(RenderedTile {
                                width: thumbnail.width,
                                height: thumbnail.height,
                                bgra: thumbnail.bgra,
                            })
                        })
                        .map(Arc::new);
                    if let Some(previous) = state
                        .images
                        .insert(page_index, ThumbnailImage { raster_size, image })
                        && let Some(previous) = previous.image
                    {
                        window.drop_image(previous).log_err();
                    }
                    cx.notify();
                }
                this.request_next_thumbnail(window, cx);
            })
            .log_err();
        }));
    }

    /// Fetches the document's annotations unless already known or being read.
    fn request_annotations(&mut self, cx: &mut Context<Self>) {
        if self.annotations.is_some() {
            return;
        }
        let (document, generation) = {
            let item = self.pdf_item.read(cx);
            (item.document().clone(), item.generation())
        };
        let Some(worker) = PdfWorker::global().log_err() else {
            self.annotations = Some(AnnotationsState::Loaded(Vec::new()));
            cx.notify();
            return;
        };
        let (tx, rx) = oneshot::channel();
        worker.annotations(document.id, move |result| {
            tx.send(result).ok();
        });
        let task = cx.spawn(async move |this, cx| {
            let entries = match rx.await {
                Ok(Ok(entries)) => entries,
                Ok(Err(error)) => {
                    log::error!("failed to read the PDF annotations: {error:#}");
                    Vec::new()
                }
                Err(_) => Vec::new(),
            };
            this.update(cx, |this, cx| {
                if this.pdf_item.read(cx).generation() == generation {
                    this.annotations = Some(AnnotationsState::Loaded(entries));
                    cx.notify();
                }
            })
            .ok();
        });
        self.annotations = Some(AnnotationsState::Fetching { _task: task });
        cx.notify();
    }

    /// The page and the point on it, in PDF points, under a window position.
    fn page_point_at(&self, window_point: Point<Pixels>) -> Option<PageAnchor> {
        let viewport = self.scroll.viewport_bounds();
        self.layout
            .as_ref()?
            .anchor_at(self.scroll.scroll_position() + (window_point - viewport.origin))
    }

    /// Starts reading the text of a page unless it is known or being read.
    fn request_text(
        &mut self,
        page_index: usize,
        document: DocumentId,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if self.texts.generation != generation {
            self.texts = PageTexts {
                generation,
                pages: HashMap::new(),
            };
        }
        if self.texts.pages.contains_key(&page_index) {
            return;
        }
        let Some(worker) = PdfWorker::global().log_err() else {
            return;
        };
        let (tx, rx) = oneshot::channel();
        worker.text(document, page_index, move |result| {
            tx.send(result).ok();
        });
        let task = cx.spawn(async move |this, cx| {
            let chars = match rx.await {
                Ok(Ok(chars)) => chars,
                Ok(Err(error)) => {
                    log::error!(
                        "failed to read the text of page {}: {error:#}",
                        page_index + 1
                    );
                    Vec::new()
                }
                Err(_) => Vec::new(),
            };
            this.update(cx, |this, cx| {
                if this.texts.generation == generation {
                    this.texts
                        .pages
                        .insert(page_index, PageTextsState::Loaded(chars));
                }
                cx.notify();
            })
            .ok();
        });
        self.texts
            .pages
            .insert(page_index, PageTextsState::Loading { _task: task });
    }

    /// The character of the page's text that a window position is on.
    fn text_position_at(&self, window_point: Point<Pixels>) -> Option<TextPosition> {
        let anchor = self.page_point_at(window_point)?;
        let PageTextsState::Loaded(chars) = self.texts.pages.get(&anchor.page_index)? else {
            return None;
        };
        let char_index = char_index_at(chars, anchor.x, anchor.y)?;
        Some(TextPosition {
            page_index: anchor.page_index,
            char_index,
        })
    }

    /// Like [`Self::text_position_at`], but a pointer on a page past the end of its text
    /// selects the nearest character, so a drag can cross a page break.
    fn text_position_near(&self, window_point: Point<Pixels>) -> Option<TextPosition> {
        if let Some(position) = self.text_position_at(window_point) {
            return Some(position);
        }
        let anchor = self.page_point_at(window_point)?;
        let PageTextsState::Loaded(chars) = self.texts.pages.get(&anchor.page_index)? else {
            return None;
        };
        let last = chars.len().checked_sub(1)?;
        Some(TextPosition {
            page_index: anchor.page_index,
            char_index: if anchor.y < 0. { 0 } else { last },
        })
    }

    /// The characters of the word under `position`, for a double click.
    fn word_selection(&self, position: TextPosition) -> Option<TextSelection> {
        let PageTextsState::Loaded(chars) = self.texts.pages.get(&position.page_index)? else {
            return None;
        };
        let is_word_char = |index: usize| {
            chars
                .get(index)
                .is_some_and(|glyph| !glyph.character.is_whitespace())
        };
        if !is_word_char(position.char_index) {
            return None;
        }
        let mut start = position.char_index;
        while start > 0 && is_word_char(start - 1) {
            start -= 1;
        }
        let mut end = position.char_index;
        while is_word_char(end + 1) {
            end += 1;
        }
        Some(TextSelection {
            start: TextPosition {
                page_index: position.page_index,
                char_index: start,
            },
            end: TextPosition {
                page_index: position.page_index,
                char_index: end,
            },
        })
    }

    fn selected_characters(&self) -> impl Iterator<Item = char> + '_ {
        self.selection.into_iter().flat_map(|selection| {
            (selection.start.page_index..=selection.end.page_index)
                .enumerate()
                .filter_map(|(ordinal, page_index)| {
                    let PageTextsState::Loaded(chars) = self.texts.pages.get(&page_index)? else {
                        return None;
                    };
                    let range = self
                        .selection_on_page(page_index, chars.len())
                        .unwrap_or_default();
                    Some((ordinal, &chars[range]))
                })
                .flat_map(|(ordinal, chars)| {
                    (ordinal > 0)
                        .then_some('\n')
                        .into_iter()
                        .chain(chars.iter().map(|character| character.character))
                })
        })
    }

    fn accessible_selection(&self) -> String {
        // A screen reader can request an update on every frame. A document-wide
        // selection must not rebuild the PDF's entire text as accessibility nodes.
        const MAX_ACCESSIBLE_SELECTION_CHARS: usize = 16_384;
        const MAX_ACCESSIBLE_SELECTION_LINES: usize = 256;
        if self.selection_drag.is_some() {
            return String::new();
        }
        let mut characters = self.selected_characters();
        let text: String = characters
            .by_ref()
            .take(MAX_ACCESSIBLE_SELECTION_CHARS)
            .collect();
        if characters.next().is_some()
            || text
                .split_terminator('\n')
                .nth(MAX_ACCESSIBLE_SELECTION_LINES)
                .is_some()
        {
            String::new()
        } else {
            text
        }
    }

    /// The selected character range on a page, if any.
    fn selection_on_page(
        &self,
        page_index: usize,
        char_count: usize,
    ) -> Option<std::ops::Range<usize>> {
        let selection = self.selection?;
        if page_index < selection.start.page_index || page_index > selection.end.page_index {
            return None;
        }
        let from = if page_index == selection.start.page_index {
            selection.start.char_index
        } else {
            0
        };
        // The end position is the character under the cursor, which is part of
        // the selection.
        let to = if page_index == selection.end.page_index {
            selection.end.char_index + 1
        } else {
            char_count
        };
        let range = from.min(char_count)..to.min(char_count);
        (range.start < range.end).then_some(range)
    }

    /// Starts reading the links of a page unless they are known or being read.
    fn request_links(
        &mut self,
        page_index: usize,
        document: DocumentId,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if self.links.generation != generation {
            self.links = PageLinks {
                generation,
                pages: HashMap::new(),
            };
        }
        if self.links.pages.contains_key(&page_index) {
            return;
        }
        let Some(worker) = PdfWorker::global().log_err() else {
            return;
        };
        let (tx, rx) = oneshot::channel();
        worker.links(document, page_index, move |result| {
            tx.send(result).ok();
        });
        let task = cx.spawn(async move |this, cx| {
            let links = rx
                .await
                .context("reading links was cancelled")
                .and_then(|result| result)
                .with_context(|| format!("failed to read the links on page {}", page_index + 1))
                .log_err()
                .unwrap_or_default();
            this.update(cx, |this, _| {
                if this.links.generation == generation {
                    this.links
                        .pages
                        .insert(page_index, PageLinksState::Loaded(links));
                }
            })
            .ok();
        });
        self.links
            .pages
            .insert(page_index, PageLinksState::Loading { _task: task });
    }

    /// The link under a window position, once the links of its page are known.
    fn link_at(&self, window_point: Point<Pixels>) -> Option<&PageLink> {
        let anchor = self.page_point_at(window_point)?;
        let PageLinksState::Loaded(links) = self.links.pages.get(&anchor.page_index)? else {
            return None;
        };
        links.iter().find(|link| {
            (link.x..=link.x + link.width).contains(&anchor.x)
                && (link.y..=link.y + link.height).contains(&anchor.y)
        })
    }

    fn show_link_preview(
        &mut self,
        target: Option<PageAnchor>,
        pointer: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let settings = HoverPreviewSettings::get(cx);
        let target = target.filter(|_| settings.enabled);
        if self
            .link_preview
            .as_ref()
            .map(|preview| (preview.target, preview.settings))
            == target.map(|target| (target, settings))
        {
            return;
        }
        self.dismiss_link_preview(window, cx);
        let Some(target) = target else {
            return;
        };
        let item = self.pdf_item.read(cx);
        let document = item.document();
        let Some(page) = document.pages.get(target.page_index) else {
            return;
        };

        let scale = window.scale_factor().clamp(1., 2.);
        let (page_width, page_height) = raster_size(*page, scale);
        let viewport = window.viewport_size();
        if viewport.width < px(96.) || viewport.height < px(112.) {
            return;
        }
        let width =
            ((f32::from(viewport.width) - 24.).min(settings.width as f32) * scale).round() as u32;
        let height =
            ((f32::from(viewport.height) - 24.).min(settings.height as f32) * scale).round() as u32;
        let width = width.min(page_width);
        let height = height.min(page_height);
        let request = TileRequest {
            document: document.id,
            page_index: target.page_index,
            scale,
            x: (((target.x - 28.) * scale).round() as u32).min(page_width - width),
            y: (((target.y - 28.) * scale).round() as u32).min(page_height - height),
            width,
            height,
        };
        let task = cx.spawn_in(window, async move |view, cx| {
            cx.background_executor().timer(LINK_PREVIEW_DELAY).await;
            let result = async {
                let worker = PdfWorker::global()?;
                let (sender, receiver) = oneshot::channel();
                let _ticket = worker.render(request, move |result| drop(sender.send(result)));
                let image = receiver.await??;
                let image = cx
                    .background_executor()
                    .spawn(async move { trim_link_preview(image, scale).map(Arc::new) })
                    .await;
                view.update_in(cx, |view, _, cx| {
                    if let Some(preview) = view.link_preview.as_mut()
                        && preview.target == target
                        && preview.settings == HoverPreviewSettings::get(cx)
                    {
                        preview.image = image;
                        cx.notify();
                    }
                })
            };
            result.await.log_err();
        });
        self.link_preview = Some(LinkPreview {
            target,
            settings,
            pointer,
            viewport: self.scroll.viewport_bounds(),
            scroll_position: self.scroll.scroll_position(),
            raster_scale: scale,
            image: None,
            _task: task,
        });
    }

    fn release_link_preview(&mut self, window: &mut Window) -> bool {
        if let Some(preview) = self.link_preview.take()
            && let Some(image) = preview.image
        {
            window.drop_image(image).log_err();
            return true;
        }
        false
    }

    fn dismiss_link_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.release_link_preview(window) {
            cx.notify();
        }
    }

    fn render_link_preview(&self, cx: &App) -> Option<AnyElement> {
        let preview = self.link_preview.as_ref()?;
        if preview.settings != HoverPreviewSettings::get(cx)
            || preview.scroll_position != self.scroll.scroll_position()
        {
            return None;
        }
        let image = preview.image.clone()?;
        let size = image.size(0);
        let width = px(size.width.0 as f32 / preview.raster_scale);
        let height = px(size.height.0 as f32 / preview.raster_scale);
        let card = div()
            .relative()
            .w(width)
            .h(height)
            .rounded_md()
            .shadow_md()
            .overflow_hidden()
            .child(
                img(ImageSource::Render(image))
                    .size_full()
                    .object_fit(gpui::ObjectFit::Contain),
            )
            .child(
                div()
                    .absolute()
                    .bottom(px(4.))
                    .right(px(4.))
                    .rounded_full()
                    .bg(hsla(0., 0., 0.1, 0.76))
                    .px_2()
                    .py(px(2.))
                    .child(
                        Label::new(format!("Page {}", preview.target.page_index + 1))
                            .size(LabelSize::Small)
                            .single_line()
                            .color(Color::Custom(hsla(0., 0., 1., 1.))),
                    ),
            );
        Some(
            gpui::deferred(
                gpui::anchored()
                    .attach(
                        Bounds::new(preview.pointer, gpui::Size::default()),
                        gpui::Anchor::BottomRight,
                    )
                    .offset(point(px(12.), px(16.)))
                    .child(card),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    /// Follows a link: scrolls to its target in the document, remembering where the view
    /// was so that going back returns there, or opens a web address in the browser.
    fn follow_link(&mut self, target: LinkTarget, cx: &mut Context<Self>) {
        match target {
            LinkTarget::Page { page_index, x, y } => {
                self.push_to_nav_history(cx);
                let last = self.page_count(cx).saturating_sub(1);
                self.pending_anchor = Some((
                    PageAnchor {
                        page_index: page_index.min(last),
                        x: x.unwrap_or(0.),
                        y: y.unwrap_or(0.),
                    },
                    point(Pixels::ZERO, PAGE_GAP / 2.),
                ));
                self.state_changed(cx);
                cx.notify();
            }
            LinkTarget::Uri(uri) => cx.open_url(&uri),
        }
    }

    /// The position at the top of the view, which session restore and going back return to.
    fn top_anchor(&self) -> Option<PageAnchor> {
        self.layout.as_ref().and_then(|layout| {
            layout.anchor_at(self.scroll.scroll_position() + point(Pixels::ZERO, PAGE_GAP / 2.))
        })
    }

    fn push_to_nav_history(&mut self, cx: &mut Context<Self>) {
        if let Some(anchor) = self.top_anchor()
            && let Some(nav_history) = self.nav_history.as_mut()
        {
            nav_history.push(Some(anchor), None, cx);
        }
    }

    /// Inverse SyncTeX search: opens the source line typeset at a window position.
    fn show_source_at(
        &mut self,
        window_point: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(anchor), Some(workspace)) =
            (self.page_point_at(window_point), self.workspace.clone())
        else {
            return;
        };
        let remote_client = self.project.read(cx).remote_client();
        let command = synctex::SyncTexCommand::edit(
            remote_client
                .as_ref()
                .map(|remote_client| remote_client.read(cx)),
            &self.path_on_host(cx),
            anchor.page_index,
            anchor.x,
            anchor.y,
        );
        cx.spawn_in(window, async move |_, cx| {
            let location = match command {
                Ok(command) => {
                    cx.background_spawn(async move {
                        let output = command.run().await?;
                        Ok(synctex::parse_edit_output(&output))
                    })
                    .await
                }
                Err(error) => Err(error),
            };
            workspace.update_in(cx, |workspace, window, cx| {
                synctex::open_source(workspace, location, window, cx)
            })
        })
        .detach_and_log_err(cx);
    }

    fn next_page(&mut self, _: &NextPage, _: &mut Window, cx: &mut Context<Self>) {
        self.go_to_page(self.current_page() + 1, cx);
    }

    fn previous_page(&mut self, _: &PreviousPage, _: &mut Window, cx: &mut Context<Self>) {
        self.go_to_page(self.current_page().saturating_sub(1), cx);
    }

    fn first_page(&mut self, _: &FirstPage, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll.set_scroll_position(Point::default());
        self.state_changed(cx);
        cx.notify();
    }

    fn last_page(&mut self, _: &LastPage, _: &mut Window, cx: &mut Context<Self>) {
        let x = self.scroll.scroll_position().x;
        self.scroll.set_scroll_position(point(x, px(f32::MAX)));
        self.state_changed(cx);
        cx.notify();
    }

    fn scroll_by(&mut self, delta: Point<Pixels>, cx: &mut Context<Self>) {
        self.pending_anchor = None;
        self.scroll.scroll_by(delta);
        self.state_changed(cx);
        cx.notify();
    }

    fn scroll_up(&mut self, _: &ScrollUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(point(Pixels::ZERO, LINE_HEIGHT), cx);
    }

    fn scroll_down(&mut self, _: &ScrollDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(point(Pixels::ZERO, -LINE_HEIGHT), cx);
    }

    fn screen_height(&self) -> Pixels {
        (self.scroll.viewport_bounds().size.height - LINE_HEIGHT).max(LINE_HEIGHT)
    }

    fn scroll_page_up(&mut self, _: &ScrollPageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(point(Pixels::ZERO, self.screen_height()), cx);
    }

    fn scroll_page_down(&mut self, _: &ScrollPageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(point(Pixels::ZERO, -self.screen_height()), cx);
    }

    fn go_to_page_action(&mut self, _: &GoToPage, _: &mut Window, cx: &mut Context<Self>) {
        self.page_edit_requested = true;
        cx.notify();
    }

    fn open_search_action(&mut self, _: &Search, window: &mut Window, cx: &mut Context<Self>) {
        self.open_search(window, cx);
    }

    fn search_next_action(&mut self, _: &SearchNext, _: &mut Window, cx: &mut Context<Self>) {
        self.select_next_match(cx);
    }

    fn search_previous_action(
        &mut self,
        _: &SearchPrevious,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_previous_match(cx);
    }

    fn search_dismiss_action(
        &mut self,
        _: &SearchDismiss,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.search.is_some() {
            self.close_search(window, cx);
        } else {
            // Escape with no search bar open clears the text selection.
            self.selection = None;
            cx.notify();
        }
    }

    fn toggle_sidebar_action(
        &mut self,
        _: &ToggleSidebar,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_open = !self.sidebar_open;
        if self.sidebar_open {
            self.request_sidebar_data(self.sidebar_tab, cx);
        } else {
            self.release_thumbnails(window);
        }
        self.state_changed(cx);
        cx.notify();
    }

    fn release_thumbnails(&mut self, window: &mut Window) {
        if let Some(state) = &mut self.thumbnails {
            state.visible = 0..0;
            state.requested_size = None;
            state.raster_size = None;
            state.resize_task = None;
            for image in state.images.drain().filter_map(|(_, image)| image.image) {
                window.drop_image(image).log_err();
            }
        }
    }

    fn toggle_dual_page_action(
        &mut self,
        _: &ToggleDualPage,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.page_spread = match self.page_spread {
            PageSpread::Single => PageSpread::DualOdd,
            PageSpread::DualOdd => PageSpread::DualEven,
            PageSpread::DualEven => PageSpread::Single,
        };
        self.state_changed(cx);
        cx.notify();
    }

    fn select_all_action(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        let (document, generation, page_count) = {
            let item = self.pdf_item.read(cx);
            let document = item.document();
            (document.id, item.generation(), document.pages.len())
        };
        let Some(last_page) = page_count.checked_sub(1) else {
            return;
        };
        // Selecting everything needs the text of every page, so ask for the pages that
        // haven't been on screen yet. Copying before they arrive says so instead of
        // dropping them.
        for page_index in 0..page_count {
            self.request_text(page_index, document, generation, cx);
        }
        self.selection = Some(TextSelection {
            start: TextPosition {
                page_index: 0,
                char_index: 0,
            },
            // One past the last character, which selection ranges clamp to each page.
            end: TextPosition {
                page_index: last_page,
                char_index: usize::MAX - 1,
            },
        });
        self.selection_drag = None;
        cx.notify();
    }

    fn copy_action(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let text: String = self.selected_characters().collect();
        if text.is_empty() {
            return;
        }
        // Text is read for the pages that were on screen, so a selection reaching past them
        // has holes in it; saying so beats handing over text that is quietly incomplete.
        let whole_selection = self.selection.is_some_and(|selection| {
            (selection.start.page_index..=selection.end.page_index).all(|page_index| {
                matches!(
                    self.texts.pages.get(&page_index),
                    Some(PageTextsState::Loaded(_))
                )
            })
        });
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        if !whole_selection && let Some(workspace) = self.workspace.clone() {
            workspace
                .update(cx, |workspace, cx| {
                    workspace.show_toast(
                        Toast::new(
                            NotificationId::unique::<Copy>(),
                            "Copied the pages that had loaded. Scroll the rest of the \
                             selection into view to copy all of it.",
                        )
                        .autohide(),
                        cx,
                    );
                })
                .log_err();
        }
    }

    fn reload_action(&mut self, _: &Reload, _: &mut Window, cx: &mut Context<Self>) {
        self.pdf_item.update(cx, |item, cx| item.reload(cx));
    }

    fn reveal_in_file_manager(
        &mut self,
        _: &RevealInFileManager,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = self.pdf_item.read(cx).abs_path(cx) {
            self.project
                .update(cx, |project, cx| project.reveal_path(&path, cx));
        }
    }

    fn handle_scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_link_preview(window, cx);
        let delta = event.delta.pixel_delta(LINE_HEIGHT);
        if event.modifiers.platform || event.modifiers.control {
            let factor = (1. + f32::from(delta.y) * 0.01).clamp(0.5, 2.);
            self.zoom_by(factor, Some(event.position), cx);
        } else {
            self.scroll_by(delta, cx);
        }
    }

    fn handle_pinch(&mut self, event: &PinchEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_link_preview(window, cx);
        self.zoom_by(1. + event.delta, Some(event.position), cx);
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_link_preview(window, cx);
        window.focus(&self.focus_handle, cx);
        if event.button == MouseButton::Left && event.modifiers.secondary(cx) {
            self.show_source_at(event.position, window, cx);
            return;
        }
        if event.button == MouseButton::Left {
            self.pressed_link = self
                .link_at(event.position)
                .map(|link| (event.position, link.target.clone()));
            // Pressing on text starts a selection; anywhere else pans.
            if self.pressed_link.is_none()
                && let Some(position) = self.text_position_at(event.position)
            {
                // A double click selects the word under the pointer instead of starting a
                // drag that would select nothing.
                if event.click_count >= 2
                    && let Some(selection) = self.word_selection(position)
                {
                    self.selection = Some(selection);
                    self.selection_drag = None;
                    cx.notify();
                    return;
                }
                self.selection_drag = Some(position);
                self.selection = None;
                cx.notify();
                return;
            }
        }
        self.drag_position = Some(event.position);
        cx.notify();
    }

    fn handle_mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.selection_drag.take().is_some() {
            // Releasing without having moved to another character clears the
            // selection instead of selecting nothing.
            if self
                .selection
                .is_some_and(|selection| selection.start == selection.end)
            {
                self.selection = None;
            }
            cx.notify();
        }
        let pressed_link = self.pressed_link.take();
        self.end_drag(cx);
        if let Some((pressed_at, target)) = pressed_link {
            let moved = event.position - pressed_at;
            if moved.x.abs() <= LINK_CLICK_SLOP && moved.y.abs() <= LINK_CLICK_SLOP {
                self.follow_link(target, cx);
            }
        }
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(anchor_position) = self.selection_drag {
            // The button can be released outside the window, or while another
            // element has captured the mouse, so a missed mouse-up must not
            // leave us selecting.
            if event.pressed_button.is_none() {
                self.end_drag(cx);
                return;
            }
            if let Some(position) = self.text_position_near(event.position) {
                let (start, end) = if position < anchor_position {
                    (position, anchor_position)
                } else {
                    (anchor_position, position)
                };
                self.selection = Some(TextSelection { start, end });
                cx.notify();
            }
            return;
        }
        let Some(previous) = self.drag_position else {
            let link = self.link_at(event.position);
            let hovering_link = link.is_some();
            let target = match link.map(|link| &link.target) {
                Some(LinkTarget::Page { page_index, x, y }) if event.pressed_button.is_none() => {
                    Some(PageAnchor {
                        page_index: *page_index,
                        x: x.unwrap_or(0.),
                        y: y.unwrap_or(0.),
                    })
                }
                _ => None,
            };
            self.show_link_preview(target, event.position, window, cx);
            if hovering_link != self.hovering_link {
                self.hovering_link = hovering_link;
                cx.notify();
            }
            return;
        };
        // The button can be released outside the window, or while another element
        // has captured the mouse, so a missed mouse-up must not leave us panning.
        if event.pressed_button.is_none() {
            self.end_drag(cx);
            return;
        }
        self.drag_position = Some(event.position);
        self.scroll_by(event.position - previous, cx);
    }

    fn end_drag(&mut self, cx: &mut Context<Self>) {
        self.pressed_link = None;
        let selecting = self.selection_drag.take().is_some();
        if self.drag_position.take().is_some() || selecting {
            cx.notify();
        }
    }

    /// Persists the view state once the user has stopped interacting for a moment.
    fn state_changed(&mut self, cx: &mut Context<Self>) {
        self.serialize_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SERIALIZE_DEBOUNCE).await;
            this.update(cx, |_, cx| cx.emit(PdfViewEvent::StateChanged))
                .ok();
        }));
    }

    fn serialized_state(&self) -> SerializedViewState {
        SerializedViewState {
            zoom_mode: self.zoom_mode,
            anchor: self.top_anchor(),
            sidebar_open: self.sidebar_open,
            sidebar_width: Some(self.sidebar_width.into()),
            page_spread: self.page_spread,
        }
    }

    fn restore_state(&mut self, state: SerializedViewState, cx: &mut Context<Self>) {
        self.zoom_mode = state.zoom_mode;
        self.sidebar_open = state.sidebar_open;
        self.sidebar_width = state
            .sidebar_width
            .filter(|width| width.is_finite())
            .map_or(DEFAULT_SIDEBAR_WIDTH, |width| {
                px(width).clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH)
            });
        self.page_spread = state.page_spread;
        if self.sidebar_open {
            self.request_sidebar_data(self.sidebar_tab, cx);
        }
        if let Some(anchor) = state.anchor {
            self.pending_anchor = Some((anchor, point(Pixels::ZERO, PAGE_GAP / 2.)));
        }
    }

    /// Lays out pages for the given viewport and returns what to paint.
    fn prepaint_pages(
        &mut self,
        viewport: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> PagesPaint {
        let item = self.pdf_item.read(cx);
        let document = item.document().clone();
        let generation = item.generation();

        // Relayout, keeping the reading position stable across zoom, resize and reload.
        let zoom = self
            .zoom_mode
            .resolve(&document.pages, self.page_spread, viewport.size);
        let needs_layout = self.layout.as_ref().is_none_or(|layout| {
            layout.zoom != zoom
                || layout.spread != self.page_spread
                || layout.content_size.width < viewport.size.width
                || layout.pages.len() != document.pages.len()
                || self.layout_generation != generation
        }) || self.scroll.viewport_bounds().size.width != viewport.size.width;
        if needs_layout {
            // A view resting at the very top stays there; the padding above the first
            // page doesn't scale with zoom, so anchoring to it would drift.
            if self.pending_anchor.is_none()
                && self.layout.is_some()
                && self.scroll.scroll_position().y > Pixels::ZERO
            {
                self.anchor_viewport_point(point(viewport.size.width / 2., Pixels::ZERO));
            }
            let layout =
                PageLayout::new(&document.pages, zoom, viewport.size.width, self.page_spread);
            if self.layout.as_ref().is_none_or(|old| old.zoom != zoom) {
                self.zoom_changed_at = Instant::now();
            }
            self.layout = Some(layout);
            self.layout_generation = generation;
        }
        let layout = self.layout.as_ref().expect("layout was just computed");
        self.scroll.set_geometry(viewport, layout.content_size);
        if let Some((anchor, viewport_point)) = self.pending_anchor.take()
            && let Some(position) = layout.position_of(anchor)
        {
            let mut target = position - viewport_point;
            // Don't scroll horizontally when the pages fit the viewport anyway.
            if layout.content_size.width <= viewport.size.width {
                target.x = Pixels::ZERO;
            }
            self.scroll.set_scroll_position(target);
        }

        // Pick the raster zoom, letting it trail the displayed zoom while it changes.
        let raster_zoom = match self.raster_zoom {
            Some(raster_zoom) if raster_zoom != zoom => {
                let elapsed = self.zoom_changed_at.elapsed();
                if elapsed >= RASTER_SETTLE {
                    self.raster_zoom = Some(zoom);
                    zoom
                } else {
                    let wait = RASTER_SETTLE - elapsed;
                    self.settle_task = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(wait).await;
                        this.update(cx, |_, cx| cx.notify()).ok();
                    }));
                    raster_zoom
                }
            }
            _ => {
                self.raster_zoom = Some(zoom);
                zoom
            }
        };

        let scale_factor = window.scale_factor();
        let raster_scale = raster_zoom * scale_factor;
        let scale_key = (raster_scale * 1024.).round() as u32;
        let scroll_position = self.scroll.scroll_position();
        if self.link_preview.as_ref().is_some_and(|preview| {
            preview.viewport != viewport
                || preview.scroll_position != scroll_position
                || preview.settings != HoverPreviewSettings::get(cx)
        }) {
            let view = cx.weak_entity();
            window.defer(cx, move |window, cx| {
                view.update(cx, |view, cx| view.dismiss_link_preview(window, cx))
                    .log_err();
            });
        }
        let visible = Bounds::new(scroll_position, viewport.size);
        // Prefetch half a screen above and below.
        let margin = viewport.size.height / 2.;
        let prefetch_range =
            layout.pages_in_range(visible.top() - margin, visible.bottom() + margin);
        let visible_range = layout.pages_in_range(visible.top(), visible.bottom());

        self.tiles.frame += 1;
        let frame = self.tiles.frame;
        let mut wanted = HashSet::new();
        let mut pages = Vec::new();
        let border = cx.theme().colors().border_variant;
        let search_matches = self
            .search
            .as_ref()
            .map(|search| (search.matches.as_slice(), search.current));

        for page_index in prefetch_range {
            let page_bounds = layout.pages[page_index];
            let dimensions = document.pages[page_index];
            let raster = raster_size(dimensions, raster_scale);
            // Visible part of the page, expanded by the prefetch margin, in raster pixels.
            let region = Bounds::from_corners(
                point(visible.left(), visible.top() - margin),
                point(visible.right(), visible.bottom() + margin),
            );
            if !page_bounds.intersects(&region) {
                continue;
            }
            let region = page_bounds.intersect(&region);
            let to_raster = raster_scale / layout.zoom;
            let raster_region = Bounds::new(
                point(
                    f32::from(region.left() - page_bounds.left()) * to_raster,
                    f32::from(region.top() - page_bounds.top()) * to_raster,
                ),
                size(
                    f32::from(region.size.width) * to_raster,
                    f32::from(region.size.height) * to_raster,
                ),
            );

            let mut complete = true;
            for tile in tiles_intersecting(raster, raster_region) {
                let key = TileKey {
                    generation,
                    page_index,
                    scale: scale_key,
                    column: tile.column,
                    row: tile.row,
                };
                wanted.insert(key);
                if let Some(cached) = self.tiles.tiles.get_mut(&key) {
                    cached.last_used = frame;
                } else {
                    complete = false;
                    if !self.tiles.pending.contains_key(&key) && !self.tiles.failed.contains(&key) {
                        let request = TileRequest {
                            document: document.id,
                            page_index,
                            scale: raster_scale,
                            x: tile.x,
                            y: tile.y,
                            width: tile.width,
                            height: tile.height,
                        };
                        if let Some(pending) = self.request_tile(key, tile, request, cx) {
                            self.tiles.pending.insert(key, pending);
                        }
                    }
                }
            }

            if !visible_range.contains(&page_index) {
                continue;
            }

            // Paint placeholders from other resolutions or document versions
            // first, then the current tiles on top.
            let page_origin = snap_point(
                viewport.origin - scroll_position + page_bounds.origin,
                scale_factor,
            );
            let page_rect = Bounds::new(page_origin, page_bounds.size);
            let mut images: Vec<(u64, bool, Bounds<Pixels>, Arc<RenderImage>)> = Vec::new();
            for (key, cached) in &mut self.tiles.tiles {
                if key.page_index != page_index {
                    continue;
                }
                let is_current = wanted.contains(key);
                if !is_current && complete {
                    continue;
                }
                let to_logical = layout.zoom / cached.scale;
                let left = page_origin.x + px(cached.tile.x as f32 * to_logical);
                let top = page_origin.y + px(cached.tile.y as f32 * to_logical);
                let right =
                    page_origin.x + px((cached.tile.x + cached.tile.width) as f32 * to_logical);
                let bottom =
                    page_origin.y + px((cached.tile.y + cached.tile.height) as f32 * to_logical);
                cached.last_used = frame;
                images.push((
                    if is_current {
                        u64::MAX
                    } else {
                        cached.scale.to_bits() as u64
                    },
                    is_current,
                    Bounds::from_corners(point(left, top), point(right, bottom)),
                    cached.image.clone(),
                ));
            }
            images.sort_by_key(|(order, ..)| *order);
            let highlights = self
                .highlight
                .iter()
                .filter(|pdf_box| pdf_box.page_index == page_index)
                .map(|pdf_box| {
                    let to_pixels = |points: f32| px(points * layout.zoom);
                    Bounds::new(
                        page_origin
                            + point(
                                to_pixels(pdf_box.x - HIGHLIGHT_PADDING),
                                to_pixels(pdf_box.y - HIGHLIGHT_PADDING),
                            ),
                        size(
                            to_pixels(pdf_box.width + 2. * HIGHLIGHT_PADDING),
                            to_pixels(pdf_box.height + 2. * HIGHLIGHT_PADDING),
                        ),
                    )
                })
                .collect();
            let search_highlights = match search_matches {
                Some((matches, current)) => matches
                    .iter()
                    .enumerate()
                    .filter(|(_, search_match)| search_match.page_index == page_index)
                    .flat_map(|(match_index, search_match)| {
                        search_match
                            .rects
                            .iter()
                            .map(move |rect| (match_index, *rect))
                    })
                    .map(|(match_index, rect)| {
                        let to_pixels = |points: f32| px(points * layout.zoom);
                        (
                            Bounds::new(
                                page_origin + point(to_pixels(rect.x), to_pixels(rect.y)),
                                size(to_pixels(rect.width), to_pixels(rect.height)),
                            ),
                            current == Some(match_index),
                        )
                    })
                    .collect(),
                None => Vec::new(),
            };
            let selection_highlights = match self.texts.pages.get(&page_index) {
                Some(PageTextsState::Loaded(chars)) => self
                    .selection_on_page(page_index, chars.len())
                    .map(|range| selection_rects(&chars[range]))
                    .map_or(Vec::new(), |rects| {
                        rects
                            .into_iter()
                            .map(|rect| {
                                let to_pixels = |points: f32| px(points * layout.zoom);
                                Bounds::new(
                                    page_origin + point(to_pixels(rect.x), to_pixels(rect.y)),
                                    size(to_pixels(rect.width), to_pixels(rect.height)),
                                )
                            })
                            .collect()
                    }),
                _ => Vec::new(),
            };
            pages.push(PagePaint {
                bounds: page_rect,
                images: images
                    .into_iter()
                    .map(|(_, _, bounds, image)| (bounds, image))
                    .collect(),
                highlights,
                search_highlights,
                selection_highlights,
            });
        }

        // Stop rendering tiles that scrolled out of range.
        self.tiles.pending.retain(|key, _| wanted.contains(key));
        self.tiles.evict(window);

        for page_index in visible_range {
            self.request_links(page_index, document.id, generation, cx);
            self.request_text(page_index, document.id, generation, cx);
        }

        PagesPaint { pages, border }
    }

    fn request_tile(
        &self,
        key: TileKey,
        tile: TileRect,
        request: TileRequest,
        cx: &mut Context<Self>,
    ) -> Option<PendingTile> {
        let worker = PdfWorker::global().log_err()?;
        let (tx, rx) = oneshot::channel();
        let ticket = worker.render(request, move |result| {
            tx.send(result).ok();
        });
        let task = cx.spawn(async move |this, cx| {
            let result = rx.await.context("render was cancelled");
            let image = result.and_then(|result| result).and_then(|rendered| {
                render_image(rendered).context("tile buffer has the wrong size")
            });
            this.update(cx, |this, cx| {
                this.tiles.pending.remove(&key);
                match image {
                    Ok(image) => {
                        this.tiles.tiles.insert(
                            key,
                            CachedTile {
                                image: Arc::new(image),
                                tile,
                                scale: request.scale,
                                last_used: this.tiles.frame,
                            },
                        );
                    }
                    Err(error) => {
                        log::error!("failed to render PDF tile {key:?}: {error:#}");
                        this.tiles.failed.insert(key);
                    }
                }
                cx.notify();
            })
            .ok();
        });
        Some(PendingTile {
            _ticket: ticket,
            _task: task,
        })
    }
}

fn render_image(tile: RenderedTile) -> Option<RenderImage> {
    // GPUI treats image bytes as BGRA, which is what the worker produces.
    let buffer = RgbaImage::from_raw(tile.width, tile.height, tile.bgra)?;
    Some(RenderImage::new(smallvec![Frame::new(buffer)]))
}

fn trim_link_preview(tile: RenderedTile, scale: f32) -> Option<RenderImage> {
    let image = RgbaImage::from_raw(tile.width, tile.height, tile.bgra)?;
    // Leave room for the page label when the only marks are at the far edge.
    let max_left = tile.width.saturating_sub((84. * scale).ceil() as u32);
    let max_top = tile.height.saturating_sub((24. * scale).ceil() as u32);
    let mut left = max_left;
    let mut top = None;
    for (row, mut pixels) in image.rows().enumerate() {
        // Pdfium clears the tile to white. BGRA channel order doesn't matter here.
        if let Some(column) = pixels.position(|pixel| pixel.0[..3] != [255; 3]) {
            top.get_or_insert((row as u32).min(max_top));
            left = left.min(column as u32);
            if left == 0 {
                break;
            }
        }
    }
    let image = match top {
        Some(top) if top > 0 || left > 0 => {
            image::imageops::crop_imm(&image, left, top, tile.width - left, tile.height - top)
                .to_image()
        }
        _ => image,
    };
    Some(RenderImage::new(smallvec![Frame::new(image)]))
}

fn snap_point(position: Point<Pixels>, scale_factor: f32) -> Point<Pixels> {
    position.map(|coordinate| px((f32::from(coordinate) * scale_factor).round() / scale_factor))
}

struct PagePaint {
    bounds: Bounds<Pixels>,
    images: Vec<(Bounds<Pixels>, Arc<RenderImage>)>,
    /// Boxes highlighted by a SyncTeX jump.
    highlights: Vec<Bounds<Pixels>>,
    /// Rectangles of search matches, with the current match flagged.
    search_highlights: Vec<(Bounds<Pixels>, bool)>,
    /// Rectangles of the selected text.
    selection_highlights: Vec<Bounds<Pixels>>,
}

struct PagesPaint {
    pages: Vec<PagePaint>,
    border: Hsla,
}

/// Paints the visible pages; layout and tile scheduling happen in prepaint.
struct PagesElement {
    view: Entity<PdfView>,
}

impl Element for PagesElement {
    type RequestLayoutState = ();
    type PrepaintState = PagesPaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let style = Style {
            size: size(relative(1.).into(), relative(1.).into()),
            ..Default::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> PagesPaint {
        self.view
            .update(cx, |view, cx| view.prepaint_pages(bounds, window, cx))
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        paint: &mut PagesPaint,
        window: &mut Window,
        _: &mut App,
    ) {
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for page in &paint.pages {
                window.paint_drop_shadows(
                    page.bounds,
                    Corners::default(),
                    &[BoxShadow {
                        color: hsla(0., 0., 0., 0.18),
                        offset: point(px(0.), px(1.)),
                        blur_radius: px(4.),
                        spread_radius: px(0.),
                        inset: false,
                    }],
                );
                // PDF pages are paper: always drawn on white, as the document intends.
                window.paint_quad(fill(page.bounds, gpui::white()));
                window.with_content_mask(
                    Some(ContentMask {
                        bounds: page.bounds,
                    }),
                    |window| {
                        for (image_bounds, image) in &page.images {
                            window
                                .paint_image(
                                    page.bounds,
                                    *image_bounds,
                                    Corners::default(),
                                    image.clone(),
                                    0,
                                    false,
                                )
                                .log_err();
                        }
                        for highlight in &page.selection_highlights {
                            window.paint_quad(fill(*highlight, SELECTION_HIGHLIGHT));
                        }
                        for (highlight, is_current) in &page.search_highlights {
                            window.paint_quad(fill(
                                *highlight,
                                if *is_current {
                                    SEARCH_HIGHLIGHT_CURRENT
                                } else {
                                    SEARCH_HIGHLIGHT
                                },
                            ));
                        }
                        for highlight in &page.highlights {
                            window.paint_quad(fill(*highlight, hsla(50. / 360., 1., 0.5, 0.35)));
                        }
                    },
                );
                window.paint_quad(outline(page.bounds, paint.border, Default::default()));
            }
        });
    }
}

impl EventEmitter<PdfViewEvent> for PdfView {}

impl Focusable for PdfView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl PdfView {
    /// The search bar shown above the pages while the search is open.
    ///
    /// Its `PdfSearchBar` key context must be an ancestor of the query editor
    /// but not of the pages, so Enter, Shift-Enter and Escape reach the search
    /// while the `PdfViewer` bindings keep working when the pages are focused.
    fn render_search_bar(&self, search: &SearchState, cx: &Context<Self>) -> AnyElement {
        let colors = cx.theme().colors();
        let count = if search.pending_chunks > 0 {
            SharedString::from("Searching…")
        } else {
            let current = search.current.map(|index| index + 1).unwrap_or(0);
            SharedString::from(format!("{}/{}", current, search.matches.len()))
        };
        h_flex()
            .key_context("PdfSearchBar")
            .on_action(cx.listener(Self::open_search_action))
            .on_action(cx.listener(Self::search_next_action))
            .on_action(cx.listener(Self::search_previous_action))
            .on_action(cx.listener(Self::search_dismiss_action))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.focus_search_editor(window, cx)),
            )
            .w_full()
            .items_center()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(colors.border)
            .bg(colors.background)
            .child(
                Icon::new(IconName::MagnifyingGlass)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(div().flex_1().min_w_0().child(search.query_editor.clone()))
            .child(
                div()
                    .w(px(88.))
                    .flex()
                    .justify_end()
                    .child(Label::new(count).size(LabelSize::Small).color(Color::Muted)),
            )
            .child(
                IconButton::new("pdf-search-previous", IconName::ChevronUp)
                    .icon_size(IconSize::Small)
                    .tooltip(move |_, cx| {
                        Tooltip::for_action("Previous result", &SearchPrevious, cx)
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.select_previous_match(cx))),
            )
            .child(
                IconButton::new("pdf-search-next", IconName::ChevronDown)
                    .icon_size(IconSize::Small)
                    .tooltip(move |_, cx| Tooltip::for_action("Next result", &SearchNext, cx))
                    .on_click(cx.listener(|this, _, _, cx| this.select_next_match(cx))),
            )
            .child(
                IconButton::new("pdf-search-close", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("Close"))
                    .on_click(cx.listener(|this, _, window, cx| this.close_search(window, cx))),
            )
            .into_any_element()
    }

    /// The sidebar, shown to the left of the pages: the document's outline,
    /// page thumbnails and annotations, one page at a time.
    fn render_sidebar(&self, cx: &Context<Self>) -> AnyElement {
        let colors = cx.theme().colors();
        let tab_button = |id: &'static str, icon: IconName, tooltip: &'static str, tab| {
            IconButton::new(id, icon)
                .icon_size(IconSize::Small)
                .toggle_state(self.sidebar_tab == tab)
                .tooltip(Tooltip::text(tooltip))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.show_sidebar_tab(tab, window, cx);
                }))
        };
        let tabs = h_flex()
            .w_full()
            .items_center()
            .justify_between()
            .px_2()
            .py_1()
            .child(
                h_flex()
                    .gap_1()
                    .child(tab_button(
                        "pdf-sidebar-outline",
                        IconName::ListTree,
                        "Outline",
                        SidebarTab::Outline,
                    ))
                    .child(tab_button(
                        "pdf-sidebar-thumbnails",
                        IconName::Image,
                        "Thumbnails",
                        SidebarTab::Thumbnails,
                    ))
                    .child(tab_button(
                        "pdf-sidebar-annotations",
                        IconName::Pencil,
                        "Annotations",
                        SidebarTab::Annotations,
                    )),
            )
            .child(
                IconButton::new("pdf-sidebar-close", IconName::Close)
                    .icon_size(IconSize::Small)
                    .tooltip(move |_, cx| Tooltip::for_action("Hide Sidebar", &ToggleSidebar, cx))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_sidebar_action(&ToggleSidebar, window, cx);
                    })),
            );

        let placeholder = |text: &'static str| {
            div()
                .p_2()
                .child(Label::new(text).size(LabelSize::Small).color(Color::Muted))
        };
        let body = match self.sidebar_tab {
            SidebarTab::Outline => match &self.outline {
                Some(OutlineState::Fetching { .. }) => placeholder("Loading…").into_any_element(),
                Some(OutlineState::Loaded(entries)) if entries.is_empty() => {
                    placeholder("No outline").into_any_element()
                }
                Some(OutlineState::Loaded(entries)) => {
                    let current_page = self.current_page();
                    let active_entry = entries.iter().rposition(|entry| {
                        matches!(&entry.target, LinkTarget::Page { page_index, .. } if *page_index <= current_page)
                    });
                    div()
                        .id("pdf-sidebar-outline")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p_1()
                        .child(v_flex().gap_0p5().children(entries.iter().enumerate().map(
                            |(index, entry)| {
                                self.render_outline_entry(
                                    index,
                                    entry,
                                    active_entry == Some(index),
                                    cx,
                                )
                            },
                        )))
                        .into_any_element()
                }
                // The data will be requested on the next redraw; show an empty
                // sidebar rather than nothing, so the layout doesn't jump.
                None => div().into_any_element(),
            },
            SidebarTab::Thumbnails => self.render_thumbnail_list(cx),
            SidebarTab::Annotations => {
                match &self.annotations {
                    Some(AnnotationsState::Fetching { .. }) => {
                        placeholder("Loading…").into_any_element()
                    }
                    Some(AnnotationsState::Loaded(entries)) if entries.is_empty() => {
                        placeholder("No annotations").into_any_element()
                    }
                    Some(AnnotationsState::Loaded(entries)) => {
                        div()
                            .id("pdf-sidebar-annotations")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .p_1()
                            .child(v_flex().gap_0p5().children(entries.iter().enumerate().map(
                                |(index, entry)| self.render_annotation_entry(index, entry, cx),
                            )))
                            .into_any_element()
                    }
                    None => div().into_any_element(),
                }
            }
        };

        div()
            .id("pdf-sidebar")
            .relative()
            .w(self.sidebar_width)
            .max_w(gpui::relative(SIDEBAR_PANE_FRACTION))
            .flex_shrink_0()
            .overflow_hidden()
            .h_full()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(colors.border)
            .bg(colors.panel_background)
            .child(tabs)
            .child(body)
            .child(
                div()
                    .id("pdf-sidebar-resize")
                    .absolute()
                    .right(px(0.))
                    .top(px(0.))
                    .h_full()
                    .w(px(6.))
                    .cursor_col_resize()
                    .block_mouse_except_scroll()
                    .hover(|style| style.bg(colors.border_focused.opacity(0.35)))
                    .on_drag(DraggedPdfSidebar(cx.entity_id()), |_, _, _, cx| {
                        cx.new(|_| gpui::Empty)
                    })
                    .on_click(cx.listener(|view, event: &gpui::ClickEvent, _, cx| {
                        if event.click_count() == 2 {
                            view.set_sidebar_width(DEFAULT_SIDEBAR_WIDTH, cx);
                        }
                    })),
            )
            .into_any_element()
    }

    fn set_sidebar_width(&mut self, width: Pixels, cx: &mut Context<Self>) {
        if self.sidebar_width != width {
            self.sidebar_width = width;
            self.state_changed(cx);
            cx.notify();
        }
    }

    /// Shows a sidebar page, fetching its data on first use.
    fn show_sidebar_tab(&mut self, tab: SidebarTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_tab == SidebarTab::Thumbnails && tab != SidebarTab::Thumbnails {
            self.release_thumbnails(window);
        }
        self.sidebar_tab = tab;
        let was_open = self.sidebar_open;
        self.sidebar_open = true;
        self.request_sidebar_data(tab, cx);
        if !was_open {
            self.state_changed(cx);
        }
        cx.notify();
    }

    fn render_outline_entry(
        &self,
        index: usize,
        entry: &OutlineEntry,
        active: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors();
        let target = entry.target.clone();
        let page_label = match &entry.target {
            LinkTarget::Page { page_index, .. } => Some((page_index + 1).to_string()),
            LinkTarget::Uri(_) => None,
        };
        div()
            .id(("pdf-outline-entry", index))
            .w_full()
            .pl(px(6. + entry.level as f32 * 14.))
            .pr_1()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .hover(|style| style.bg(colors.ghost_element_hover))
            .when(active, |this| this.bg(colors.ghost_element_selected))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.follow_link(target.clone(), cx);
                this.focus_handle.focus(window, cx);
            }))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .min_w_0()
                    .child(
                        Label::new(entry.title.clone())
                            .size(LabelSize::Small)
                            .when(active, |label| label.color(Color::Accent))
                            .truncate(),
                    )
                    .children(
                        page_label.map(|label| {
                            Label::new(label).size(LabelSize::Small).color(Color::Muted)
                        }),
                    ),
            )
            .into_any_element()
    }

    fn render_thumbnail_list(&self, cx: &Context<Self>) -> AnyElement {
        let Some(state) = &self.thumbnails else {
            return div().into_any_element();
        };
        let render_row = cx.weak_entity();
        let update_range = cx.weak_entity();
        let list_state = state.list.clone();
        let previous_range = state.visible.clone();
        let previous_size = state.requested_size;
        let generation = self.pdf_item.read(cx).generation();

        div()
            .flex()
            .flex_1()
            .min_h_0()
            .child(
                list(state.list.clone(), move |page_index, _, cx| {
                    render_row
                        .update(cx, |view, cx| view.render_thumbnail_entry(page_index, cx))
                        .unwrap_or_else(|_| div().into_any_element())
                })
                .flex_1()
                .p_2()
                .px(THUMBNAIL_PADDING),
            )
            .on_children_prepainted(move |_, window, cx| {
                let viewport = list_state.viewport_bounds();
                let first = list_state.logical_scroll_top().item_ix;
                let last = (first..list_state.item_count())
                    .take_while(|index| {
                        list_state
                            .bounds_for_item(*index)
                            .is_some_and(|bounds| bounds.top() < viewport.bottom())
                    })
                    .last();
                let visible = first..last.map_or(first, |index| index + 1);
                let raster_size = thumbnail_raster_size(viewport.size.width, window.scale_factor());
                if visible != previous_range || previous_size != Some(raster_size) {
                    let update_range = update_range.clone();
                    // List prepaint has the new row bounds, but dropping atlas
                    // images and scheduling work must wait until after the draw.
                    window.defer(cx, move |window, cx| {
                        update_range
                            .update(cx, |view, cx| {
                                view.update_thumbnail_range(
                                    generation,
                                    visible,
                                    raster_size,
                                    window,
                                    cx,
                                );
                            })
                            .log_err();
                    });
                }
            })
            .id("pdf-sidebar-thumbnails")
            .into_any_element()
    }

    fn render_thumbnail_entry(&self, page_index: usize, cx: &Context<Self>) -> AnyElement {
        let Some(page) = self.pdf_item.read(cx).document().pages.get(page_index) else {
            return div().into_any_element();
        };
        let colors = cx.theme().colors();
        let page_number = page_index + 1;
        let active = self.current_page() == page_index;
        let image = self
            .thumbnails
            .as_ref()
            .and_then(|state| state.images.get(&page_index))
            .and_then(|entry| entry.image.clone());
        div()
            .id(("pdf-thumbnail", page_index))
            .w_full()
            .pb_2()
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.go_to_page(page_index, cx);
                this.focus_handle.focus(window, cx);
            }))
            .child(
                div()
                    .w_full()
                    .aspect_ratio(page.width.max(1.) / page.height.max(1.))
                    .min_h(px(32.))
                    .max_h(THUMBNAIL_MAX_HEIGHT)
                    .rounded_sm()
                    .overflow_hidden()
                    .border_1()
                    .when(active, |this| this.border_color(colors.border_focused))
                    .when(!active, |this| this.border_color(colors.border))
                    .map(|this| match image {
                        // Thumbnails stream in while the tab is open.
                        Some(image) => this.child(
                            img(ImageSource::Render(image))
                                .size_full()
                                .object_fit(gpui::ObjectFit::Contain),
                        ),
                        None => this.bg(colors.editor_background).child(
                            div()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    Label::new(page_number.to_string())
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                        ),
                    }),
            )
            .child(
                Label::new(page_number.to_string())
                    .size(LabelSize::Small)
                    .when(active, |label| label.color(Color::Accent))
                    .when(!active, |label| label.color(Color::Muted)),
            )
            .into_any_element()
    }

    fn render_annotation_entry(
        &self,
        index: usize,
        entry: &AnnotationEntry,
        cx: &Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors();
        let page_index = entry.page_index;
        let rect = entry.rect;
        let contents = entry.contents.clone();
        div()
            .id(("pdf-annotation", index))
            .w_full()
            .px_2()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .hover(|style| style.bg(colors.ghost_element_hover))
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(rect) = rect {
                    this.reveal_boxes(
                        vec![PdfBox {
                            page_index,
                            x: rect.x,
                            y: rect.y,
                            width: rect.width,
                            height: rect.height,
                        }],
                        cx,
                    );
                } else {
                    this.go_to_page(page_index, cx);
                }
                this.focus_handle.focus(window, cx);
            }))
            .child(
                v_flex()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .min_w_0()
                            .child(
                                Label::new(entry.kind.label())
                                    .size(LabelSize::Small)
                                    .color(Color::Accent),
                            )
                            .child(
                                Label::new(format!("p. {}", entry.page_index + 1))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    )
                    .children(
                        (!contents.is_empty())
                            .then(|| Label::new(contents).size(LabelSize::Small).truncate()),
                    ),
            )
            .into_any_element()
    }
}

impl Render for PdfView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dragging = self.drag_position.is_some();
        let sidebar = self.sidebar_open.then(|| self.render_sidebar(cx));
        let search_bar = self
            .search
            .as_ref()
            .map(|search| self.render_search_bar(search, cx));
        let accessible_selection = window.is_a11y_active().then(|| self.accessible_selection());
        let link_preview = self.render_link_preview(cx);

        // The pages carry the `PdfViewer` key context and the focus, so the
        // search bar's editor is not inside it and its bindings (Space,
        // arrows) don't swallow typing in the query.
        div()
            .id("pdf-view")
            .size_full()
            .bg(cx.theme().colors().background)
            .flex()
            .flex_row()
            .on_drag_move::<DraggedPdfSidebar>(cx.listener(
                |view, event: &gpui::DragMoveEvent<DraggedPdfSidebar>, _, cx| {
                    if event.drag(cx).0 == cx.entity_id() && view.sidebar_open {
                        let max_width = (event.bounds.size.width * SIDEBAR_PANE_FRACTION)
                            .clamp(MIN_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH);
                        let width = (event.event.position.x - event.bounds.left())
                            .clamp(MIN_SIDEBAR_WIDTH, max_width);
                        view.set_sidebar_width(width, cx);
                    }
                },
            ))
            .when_some(sidebar, |this, sidebar| this.child(sidebar))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .when_some(search_bar, |this, bar| this.child(bar))
                    .child(
                        div()
                            .track_focus(&self.focus_handle)
                            .key_context("PdfViewer")
                            .on_action(cx.listener(Self::zoom_in))
                            .on_action(cx.listener(Self::zoom_out))
                            .on_action(cx.listener(Self::actual_size))
                            .on_action(cx.listener(Self::fit_width))
                            .on_action(cx.listener(Self::fit_page))
                            .on_action(cx.listener(Self::next_page))
                            .on_action(cx.listener(Self::previous_page))
                            .on_action(cx.listener(Self::first_page))
                            .on_action(cx.listener(Self::last_page))
                            .on_action(cx.listener(Self::scroll_up))
                            .on_action(cx.listener(Self::scroll_down))
                            .on_action(cx.listener(Self::scroll_page_up))
                            .on_action(cx.listener(Self::scroll_page_down))
                            .on_action(cx.listener(Self::go_to_page_action))
                            .on_action(cx.listener(Self::open_search_action))
                            .on_action(cx.listener(Self::search_next_action))
                            .on_action(cx.listener(Self::search_previous_action))
                            .on_action(cx.listener(Self::search_dismiss_action))
                            .on_action(cx.listener(Self::toggle_sidebar_action))
                            .on_action(cx.listener(Self::toggle_dual_page_action))
                            .on_action(cx.listener(Self::reload_action))
                            .on_action(cx.listener(Self::copy_action))
                            .on_action(cx.listener(|view, _: &EditorCopy, window, cx| {
                                view.copy_action(&Copy, window, cx);
                            }))
                            .on_action(cx.listener(Self::select_all_action))
                            .on_action(cx.listener(|view, _: &EditorSelectAll, window, cx| {
                                view.select_all_action(&SelectAll, window, cx);
                            }))
                            .on_action(cx.listener(Self::reveal_in_file_manager))
                            .id("pdf-pages")
                            .role(gpui::Role::Document)
                            .aria_label("PDF document")
                            .a11y_synthetic_children(move |builder| {
                                let Some(text) = accessible_selection else {
                                    return;
                                };
                                let mut anchor = None;
                                let mut focus = None;
                                // Keep a text range when empty so AccessKit can report selection changes.
                                for (line_index, line) in text
                                    .split_inclusive('\n')
                                    .chain(text.is_empty().then_some(""))
                                    .enumerate()
                                {
                                    let id = builder.synthetic_node_id((line_index, line));
                                    let mut run = accesskit::Node::new(accesskit::Role::TextRun);
                                    let lengths: Vec<_> = line
                                        .chars()
                                        .map(|character| character.len_utf8() as u8)
                                        .collect();
                                    let character_index = lengths.len();
                                    run.set_value(line);
                                    run.set_character_lengths(lengths);
                                    builder.push_child(id, run);
                                    anchor.get_or_insert(accesskit::TextPosition {
                                        node: id,
                                        character_index: 0,
                                    });
                                    focus = Some(accesskit::TextPosition {
                                        node: id,
                                        character_index,
                                    });
                                }
                                if let (Some(anchor), Some(focus)) = (anchor, focus) {
                                    let document = builder.parent_node();
                                    document.set_read_only();
                                    document.set_text_selection(accesskit::TextSelection {
                                        anchor,
                                        focus,
                                    });
                                }
                            })
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .cursor(if is_dragging {
                                gpui::CursorStyle::ClosedHand
                            } else if self.hovering_link {
                                gpui::CursorStyle::PointingHand
                            } else {
                                gpui::CursorStyle::Arrow
                            })
                            .on_scroll(cx.listener(Self::handle_scroll_wheel))
                            .on_pinch(cx.listener(Self::handle_pinch))
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
                            .on_mouse_down(
                                MouseButton::Middle,
                                cx.listener(Self::handle_mouse_down),
                            )
                            .on_mouse_move(cx.listener(Self::handle_mouse_move))
                            .on_hover(cx.listener(|view, hovering: &bool, window, cx| {
                                if !hovering {
                                    view.dismiss_link_preview(window, cx);
                                    if std::mem::take(&mut view.hovering_link) {
                                        cx.notify();
                                    }
                                }
                            }))
                            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_mouse_up))
                            .on_mouse_up(
                                MouseButton::Middle,
                                cx.listener(|this, _: &MouseUpEvent, _, cx| this.end_drag(cx)),
                            )
                            .on_mouse_up_out(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseUpEvent, _, cx| this.end_drag(cx)),
                            )
                            .on_mouse_up_out(
                                MouseButton::Middle,
                                cx.listener(|this, _: &MouseUpEvent, _, cx| this.end_drag(cx)),
                            )
                            .child(PagesElement { view: cx.entity() })
                            .custom_scrollbars(
                                Scrollbars::new(ScrollAxes::Both)
                                    .tracked_scroll_handle(&self.scroll)
                                    .tracked_entity(cx.entity_id()),
                                window,
                                cx,
                            ),
                    ),
            )
            .when_some(link_preview, |this, preview| this.child(preview))
    }
}

impl Item for PdfView {
    type Event = PdfViewEvent;

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        match event {
            PdfViewEvent::TitleChanged => {
                f(ItemEvent::UpdateTab);
                f(ItemEvent::UpdateBreadcrumbs);
            }
            PdfViewEvent::StateChanged => {}
        }
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        f(self.pdf_item.entity_id(), self.pdf_item.read(cx))
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.nav_history = Some(nav_history);
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(anchor) = data.downcast_ref::<PageAnchor>().copied() else {
            return false;
        };
        // While going back this lands in the forward history, and vice versa.
        self.push_to_nav_history(cx);
        self.pending_anchor = Some((anchor, point(Pixels::ZERO, PAGE_GAP / 2.)));
        self.state_changed(cx);
        cx.notify();
        true
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
        self.workspace = Some(workspace.weak_handle());
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        let pdf_item = self.pdf_item.read(cx);
        let path = pdf_item
            .abs_path(cx)
            .map(|abs_path| abs_path.compact())
            .unwrap_or_else(|| pdf_item.file().full_path(cx));
        Some(path.to_string_lossy().into_owned().into())
    }

    fn tab_content(&self, params: TabContentParams, _: &Window, cx: &App) -> AnyElement {
        let project_path = self.pdf_item.read(cx).project_path(cx);
        let label_color = if ItemSettings::get_global(cx).git_status {
            let git_status = self
                .project
                .read(cx)
                .git_store()
                .read(cx)
                .display_status_for_project_path(&project_path, cx)
                .map(|status| status.summary())
                .unwrap_or_default();
            self.project
                .read(cx)
                .entry_for_path(&project_path, cx)
                .map(|entry| {
                    entry_git_aware_label_color(git_status, entry.is_ignored, params.selected)
                })
                .unwrap_or_else(|| params.text_color())
        } else {
            params.text_color()
        };

        Label::new(self.tab_content_text(params.detail.unwrap_or_default(), cx))
            .single_line()
            .color(label_color)
            .when(params.preview, |this| this.italic())
            .when(self.pdf_item.read(cx).is_deleted(), |this| {
                this.strikethrough()
            })
            .into_any_element()
    }

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        self.pdf_item
            .read(cx)
            .file()
            .file_name(cx)
            .to_string()
            .into()
    }

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        // The full path includes the root name, which is the file name when the PDF
        // was opened on its own and its project path is empty.
        let path = self.pdf_item.read(cx).file().full_path(cx);
        ItemSettings::get_global(cx)
            .file_icons
            .then(|| FileIcons::get_icon(&path, cx))
            .flatten()
            .map(Icon::from_path)
    }

    fn breadcrumb_location(&self, cx: &App) -> ToolbarItemLocation {
        if EditorSettings::get_global(cx).toolbar.breadcrumbs {
            ToolbarItemLocation::PrimaryLeft
        } else {
            ToolbarItemLocation::Hidden
        }
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        let project = self.project.read(cx);
        let item = self.pdf_item.read(cx);
        let mut path = item.file().path().to_rel_path_buf();
        // A file opened on its own is the worktree root, so its relative path is
        // empty; the root name is the file name then.
        if (path.is_empty() || project.visible_worktrees(cx).count() > 1)
            && let Some(worktree) = project.worktree_for_id(item.project_path(cx).worktree_id, cx)
        {
            path = worktree.read(cx).root_name().join(&path);
        }
        let mut text = path.display(project.path_style(cx)).to_string();
        if let Some(title) = &item.document().title {
            text.push_str(" - ");
            text.push_str(title);
        }
        Some((
            vec![HighlightedText {
                text: text.into(),
                highlights: vec![],
            }],
            Some(ThemeSettings::get_global(cx).buffer_font.clone()),
        ))
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        let state = self.serialized_state();
        let pdf_item = self.pdf_item.clone();
        let project = self.project.clone();
        Task::ready(Some(cx.new(|cx| {
            let mut view = PdfView::new(pdf_item, project, window, cx);
            view.restore_state(state, cx);
            view
        })))
    }

    fn has_deleted_file(&self, cx: &App) -> bool {
        self.pdf_item.read(cx).is_deleted()
    }

    fn buffer_kind(&self, _: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }
}

impl ProjectItem for PdfView {
    type Item = PdfItem;

    fn for_project_item(
        project: Entity<Project>,
        _: Option<&Pane>,
        item: Entity<Self::Item>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(item, project, window, cx)
    }

    fn for_broken_project_item(
        abs_path: &Path,
        is_local: bool,
        error: &anyhow::Error,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<InvalidItemView> {
        Some(InvalidItemView::new(abs_path, is_local, error, window, cx))
    }
}

impl SerializableItem for PdfView {
    fn serialized_item_kind() -> &'static str {
        "PdfView"
    }

    fn deserialize(
        project: Entity<Project>,
        _workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<Self>>> {
        let db = PdfViewerDb::global(cx);
        window.spawn(cx, async move |cx| {
            let (pdf_path, view_state) = db
                .get_pdf(item_id, workspace_id)?
                .context("no PDF path found")?;
            let pdf_item = PdfItem::open_abs_path(project.clone(), pdf_path, cx).await?;
            let state = serde_json::from_str::<SerializedViewState>(&view_state).log_err();
            cx.update(|window, cx| {
                cx.new(|cx| {
                    let mut view = PdfView::new(pdf_item, project, window, cx);
                    if let Some(state) = state {
                        view.restore_state(state, cx);
                    }
                    view
                })
            })
        })
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        let db = PdfViewerDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "pdf_viewers", &db, cx)
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<anyhow::Result<()>>> {
        let workspace_id = workspace.database_id()?;
        // Save the path on the host rather than on this computer, so PDFs in
        // remote projects are restored too.
        let pdf_path = self.pdf_item.read(cx).path_on_host(cx);
        let view_state = serde_json::to_string(&self.serialized_state()).log_err()?;
        let db = PdfViewerDb::global(cx);
        let updated_at = current_unix_timestamp();
        Some(cx.background_spawn(async move {
            db.save_path_state(pdf_path.clone(), view_state.clone(), updated_at)
                .await?;
            db.prune_path_states().await?;
            db.save_pdf(item_id, workspace_id, pdf_path, view_state)
                .await
        }))
    }

    fn should_serialize(&self, event: &Self::Event) -> bool {
        matches!(event, PdfViewEvent::StateChanged)
    }
}

fn current_unix_timestamp() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() as i64)
}

#[cfg(test)]
#[path = "pdf_view_tests.rs"]
mod tests;
