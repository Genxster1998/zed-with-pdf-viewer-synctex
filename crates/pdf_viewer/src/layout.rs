//! Pure geometry for the continuous-scroll page layout and its tile grid.
//!
//! Layout coordinates are logical pixels relative to the top-left corner of the
//! scrollable content. Zoom is expressed in logical pixels per PDF point, so a
//! zoom of 1.0 shows a page at its physical size (72 points per inch).

use gpui::{Bounds, Pixels, Point, Size, point, px, size};
use kkpdf_zed::PageDimensions;
use serde::{Deserialize, Serialize};

/// Vertical space between consecutive rows of pages.
pub const PAGE_GAP: Pixels = px(12.);
/// Horizontal space between the pages of a dual-page spread.
pub const SPREAD_GAP: Pixels = px(12.);
/// Space between the pages and the edges of the scrollable content.
pub const CONTENT_PADDING: Pixels = px(16.);

pub const MIN_ZOOM: f32 = 0.1;
pub const MAX_ZOOM: f32 = 16.0;
pub const ZOOM_STEP: f32 = 1.2;
/// Automatic zoom fits the page width, but never magnifies beyond this.
pub const AUTO_ZOOM_MAX: f32 = 1.5;

/// How the zoom level is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum ZoomMode {
    /// Fit the widest page to the viewport width, capped at [`AUTO_ZOOM_MAX`].
    Auto,
    /// Fit the widest page to the viewport width.
    FitWidth,
    /// Fit a whole page inside the viewport.
    FitPage,
    /// A fixed zoom level chosen by the user.
    Fixed(f32),
}

impl ZoomMode {
    /// Resolves the mode to a concrete zoom for a viewport of the given size.
    pub fn resolve(
        self,
        pages: &[PageDimensions],
        spread: PageSpread,
        viewport: Size<Pixels>,
    ) -> f32 {
        let available = |extent: Pixels| f32::from(extent - CONTENT_PADDING * 2.).max(1.);
        let widest = pages.iter().map(|page| page.width).fold(0., f32::max);
        let tallest = pages.iter().map(|page| page.height).fold(0., f32::max);
        // Fit modes fit a whole row of the spread, not a single page.
        let widest_row = widest_row_width(pages, spread);
        let row_extra = if spread == PageSpread::Single {
            0.
        } else {
            f32::from(SPREAD_GAP)
        };
        let zoom = match self {
            ZoomMode::Fixed(zoom) => zoom,
            _ if widest <= 0. || tallest <= 0. => 1.,
            ZoomMode::FitWidth => (available(viewport.width) - row_extra).max(1.) / widest_row,
            ZoomMode::Auto => {
                ((available(viewport.width) - row_extra).max(1.) / widest_row).min(AUTO_ZOOM_MAX)
            }
            ZoomMode::FitPage => {
                (available(viewport.width) / widest).min(available(viewport.height) / tallest)
            }
        };
        zoom.clamp(MIN_ZOOM, MAX_ZOOM)
    }
}

/// How pages are grouped into rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PageSpread {
    /// One page per row.
    #[default]
    Single,
    /// Two pages per row, with the first page alone like a book's cover:
    /// [1], [2, 3], [4, 5]...
    DualOdd,
    /// Two pages per row, starting with the first two pages: [1, 2], [3, 4]...
    DualEven,
}

impl PageSpread {
    /// The rows of a document with `page_count` pages: each item is the index
    /// of the row's first page and how many pages it holds.
    fn rows(self, page_count: usize) -> impl Iterator<Item = (usize, usize)> {
        let mut first = 0;
        std::iter::from_fn(move || {
            if first >= page_count {
                return None;
            }
            let count = (self.row_len(first)).min(page_count - first);
            let row = (first, count);
            first += count;
            Some(row)
        })
    }

    /// Pages a row starting at `first` holds, ignoring the page count.
    fn row_len(self, first: usize) -> usize {
        match self {
            PageSpread::Single => 1,
            // The first page of a dual-odd layout sits alone.
            PageSpread::DualOdd if first == 0 => 1,
            _ => 2,
        }
    }
}

/// The widest a row of the spread is, in PDF points, excluding its gap.
fn widest_row_width(pages: &[PageDimensions], spread: PageSpread) -> f32 {
    let mut widest: f32 = 0.;
    for (first, count) in spread.rows(pages.len()) {
        let row = pages[first..first + count]
            .iter()
            .map(|page| page.width)
            .sum::<f32>();
        widest = widest.max(row);
    }
    widest.max(0.)
}

/// One row of the layout: which pages it holds and where it is.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PageRow {
    /// Index of the row's first page.
    first_page: usize,
    page_count: usize,
    bounds: Bounds<Pixels>,
}

/// Positions of every page for one zoom level, spread and viewport width.
#[derive(Debug, Clone, PartialEq)]
pub struct PageLayout {
    pub zoom: f32,
    pub spread: PageSpread,
    pub pages: Vec<Bounds<Pixels>>,
    rows: Vec<PageRow>,
    pub content_size: Size<Pixels>,
}

impl PageLayout {
    pub fn new(
        pages: &[PageDimensions],
        zoom: f32,
        viewport_width: Pixels,
        spread: PageSpread,
    ) -> Self {
        // The pixel sizes of every row's pages, and the rows' extents.
        struct RowLayout {
            first_page: usize,
            page_count: usize,
            sizes: Vec<Size<Pixels>>,
        }
        let mut row_layouts = Vec::new();
        let mut widest_row = Pixels::ZERO;
        for (first, count) in spread.rows(pages.len()) {
            let sizes: Vec<Size<Pixels>> = pages[first..first + count]
                .iter()
                .map(|page| size(px(page.width * zoom), px(page.height * zoom)))
                .collect();
            let row_width = sizes.iter().map(|size| size.width).sum::<Pixels>()
                + SPREAD_GAP * (count - 1) as f32;
            widest_row = widest_row.max(row_width);
            row_layouts.push(RowLayout {
                first_page: first,
                page_count: count,
                sizes,
            });
        }

        let mut rows = Vec::with_capacity(row_layouts.len());
        let mut page_bounds = Vec::with_capacity(pages.len());
        let content_width = (widest_row + CONTENT_PADDING * 2.).max(viewport_width);
        let mut y = CONTENT_PADDING;
        for row in &row_layouts {
            let row_width = row.sizes.iter().map(|size| size.width).sum::<Pixels>()
                + SPREAD_GAP * (row.page_count - 1) as f32;
            let row_height = row
                .sizes
                .iter()
                .map(|size| size.height)
                .max()
                .unwrap_or(Pixels::ZERO);
            let left = (content_width - row_width) / 2.;
            rows.push(PageRow {
                first_page: row.first_page,
                page_count: row.page_count,
                bounds: Bounds::new(point(left, y), size(row_width, row_height)),
            });
            let mut x = left;
            for size in &row.sizes {
                page_bounds.push(Bounds::new(point(x, y), *size));
                x += size.width + SPREAD_GAP;
            }
            y += row_height + PAGE_GAP;
        }
        let content_height = if rows.is_empty() {
            CONTENT_PADDING * 2.
        } else {
            y - PAGE_GAP + CONTENT_PADDING
        };

        Self {
            zoom,
            spread,
            pages: page_bounds,
            rows,
            content_size: size(content_width, content_height),
        }
    }

    /// Indices of pages that intersect the vertical range `top..bottom`.
    pub fn pages_in_range(&self, top: Pixels, bottom: Pixels) -> std::ops::Range<usize> {
        let start = self.rows.partition_point(|row| row.bounds.bottom() < top);
        let end = self.rows.partition_point(|row| row.bounds.top() <= bottom);
        if start >= end {
            // The range falls in a gap between rows, or below the last one.
            return start..start;
        }
        let first_page = self.rows[start].first_page;
        let last_row = &self.rows[end - 1];
        first_page..last_row.first_page + last_row.page_count
    }

    /// The page at a content-space point, picking the one whose horizontal
    /// half contains the point in a dual-page row.
    fn page_at(&self, position: Point<Pixels>) -> Option<usize> {
        let row_index = self
            .rows
            .partition_point(|row| row.bounds.bottom() + PAGE_GAP / 2. < position.y)
            .min(self.rows.len().saturating_sub(1));
        let row = self.rows.get(row_index)?;
        if row.page_count == 1 {
            return Some(row.first_page);
        }
        let left = self.pages.get(row.first_page)?;
        let right = self.pages.get(row.first_page + 1)?;
        let middle = (left.right() + right.left()) / 2.;
        Some(if position.x < middle {
            row.first_page
        } else {
            row.first_page + 1
        })
    }

    /// Converts a content-space point into a page-relative anchor that survives relayout.
    pub fn anchor_at(&self, position: Point<Pixels>) -> Option<PageAnchor> {
        let page_index = self.page_at(position)?;
        let page = self.pages.get(page_index)?;
        Some(PageAnchor {
            page_index,
            x: f32::from(position.x - page.left()) / self.zoom,
            y: f32::from(position.y - page.top()) / self.zoom,
        })
    }

    /// Converts a page-relative anchor back into content space.
    pub fn position_of(&self, anchor: PageAnchor) -> Option<Point<Pixels>> {
        let page = self.pages.get(anchor.page_index)?;
        Some(point(
            page.left() + px(anchor.x * self.zoom),
            page.top() + px(anchor.y * self.zoom),
        ))
    }
}

/// A position expressed in PDF points relative to a page's top-left corner.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PageAnchor {
    pub page_index: usize,
    pub x: f32,
    pub y: f32,
}

/// Edge length of a raster tile in device pixels.
pub const TILE_SIZE: u32 = 1024;

/// One tile of a page rasterized at a particular device scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileRect {
    pub column: u32,
    pub row: u32,
    /// Device-pixel rectangle of the tile within the full page raster.
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Size in device pixels of a page rasterized at `scale` device pixels per point.
pub fn raster_size(page: PageDimensions, scale: f32) -> (u32, u32) {
    (
        (page.width * scale).ceil().max(1.) as u32,
        (page.height * scale).ceil().max(1.) as u32,
    )
}

/// Tiles of a page raster that intersect `visible`, a rectangle in raster pixels.
pub fn tiles_intersecting(
    raster: (u32, u32),
    visible: Bounds<f32>,
) -> impl Iterator<Item = TileRect> {
    let (raster_width, raster_height) = raster;
    let columns = raster_width.div_ceil(TILE_SIZE);
    let rows = raster_height.div_ceil(TILE_SIZE);
    // Tile indices covering `start..end`, clamped to the raster's extent.
    let span = |start: f32, end: f32, extent: u32, count: u32| {
        let start = start.clamp(0., extent as f32);
        let end = end.clamp(0., extent as f32);
        if end <= start {
            return 0..0;
        }
        let first = (start / TILE_SIZE as f32).floor() as u32;
        let last = (end / TILE_SIZE as f32).ceil() as u32;
        first.min(count)..last.min(count)
    };
    let column_range = span(visible.left(), visible.right(), raster_width, columns);
    let row_range = span(visible.top(), visible.bottom(), raster_height, rows);
    row_range.flat_map(move |row| {
        column_range.clone().map(move |column| {
            let x = column * TILE_SIZE;
            let y = row * TILE_SIZE;
            TileRect {
                column,
                row,
                x,
                y,
                width: TILE_SIZE.min(raster_width - x),
                height: TILE_SIZE.min(raster_height - y),
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn letter() -> PageDimensions {
        PageDimensions::new(612., 792.)
    }

    #[test]
    fn layout_stacks_and_centers_pages() {
        let pages = [letter(), PageDimensions::new(306., 396.)];
        let layout = PageLayout::new(&pages, 1., px(1000.), PageSpread::Single);
        assert_eq!(layout.content_size.width, px(1000.));
        assert_eq!(layout.pages[0].origin, point(px(194.), CONTENT_PADDING));
        assert_eq!(layout.pages[1].top(), CONTENT_PADDING + px(792.) + PAGE_GAP);
        assert_eq!(layout.pages[1].left(), px(347.));
        assert_eq!(
            layout.content_size.height,
            CONTENT_PADDING * 2. + px(792. + 396.) + PAGE_GAP
        );
    }

    #[test]
    fn wide_pages_widen_the_content() {
        let layout = PageLayout::new(&[letter()], 2., px(500.), PageSpread::Single);
        assert_eq!(layout.content_size.width, px(1224.) + CONTENT_PADDING * 2.);
        assert_eq!(layout.pages[0].left(), CONTENT_PADDING);
    }

    #[test]
    fn zoom_modes_resolve_against_the_viewport() {
        let pages = [letter()];
        let viewport = size(px(612. + 32.), px(396. + 32.));
        assert_eq!(
            ZoomMode::FitWidth.resolve(&pages, PageSpread::Single, viewport),
            1.
        );
        assert_eq!(
            ZoomMode::FitPage.resolve(&pages, PageSpread::Single, viewport),
            0.5
        );
        assert_eq!(
            ZoomMode::Fixed(3.).resolve(&pages, PageSpread::Single, viewport),
            3.
        );
        let huge = size(px(10_000.), px(10_000.));
        assert_eq!(
            ZoomMode::Auto.resolve(&pages, PageSpread::Single, huge),
            AUTO_ZOOM_MAX
        );
        assert_eq!(
            ZoomMode::Fixed(1000.).resolve(&pages, PageSpread::Single, huge),
            MAX_ZOOM
        );
    }

    #[test]
    fn dual_spreads_pair_pages_into_rows() {
        let pages = vec![letter(); 5];
        for (spread, rows) in [
            (PageSpread::DualOdd, vec![vec![0], vec![1, 2], vec![3, 4]]),
            (PageSpread::DualEven, vec![vec![0, 1], vec![2, 3], vec![4]]),
        ] {
            let layout = PageLayout::new(&pages, 1., px(500.), spread);
            assert_eq!(layout.spread, spread);
            for (row_index, expected) in rows.iter().enumerate() {
                let row = &layout.rows[row_index];
                let row_pages: Vec<usize> =
                    (row.first_page..row.first_page + row.page_count).collect();
                assert_eq!(&row_pages, expected, "row {row_index}");
                // The pages of a row share their top edge and sit side by side.
                assert_eq!(
                    layout.pages[expected[0]].top(),
                    row.bounds.origin.y,
                    "row {row_index} top"
                );
                if expected.len() == 2 {
                    assert_eq!(
                        layout.pages[expected[1]].left(),
                        layout.pages[expected[0]].right() + SPREAD_GAP
                    );
                    assert_eq!(row.bounds.size.width, px(612.) * 2. + SPREAD_GAP);
                }
            }
            // Consecutive rows are separated by the page gap.
            assert_eq!(
                layout.rows[1].bounds.top() - layout.rows[0].bounds.bottom(),
                PAGE_GAP
            );
        }
    }

    #[test]
    fn dual_spreads_fit_the_pair_when_fitting_width() {
        let pages = vec![letter(); 4];
        let viewport = size(px(612. * 2. + 32.), px(100.));
        let zoom = ZoomMode::FitWidth.resolve(&pages, PageSpread::DualEven, viewport);
        // The spread's gap is subtracted from the available width, so the pair
        // fits: (1224 - 12) / 1224.
        assert_eq!(zoom, 1212. / 1224.);
        let layout = PageLayout::new(&pages, zoom, viewport.width, PageSpread::DualEven);
        assert!(layout.rows[0].bounds.right() <= viewport.width - CONTENT_PADDING);
    }

    #[test]
    fn visible_page_ranges() {
        let pages = vec![letter(); 5];
        let layout = PageLayout::new(&pages, 1., px(800.), PageSpread::Single);
        assert_eq!(layout.pages_in_range(px(0.), px(100.)), 0..1);
        let second_top = layout.pages[1].top();
        // A range that lies entirely in the gap between pages touches neither.
        assert_eq!(
            layout.pages_in_range(second_top - px(8.), second_top - px(4.)),
            1..1
        );
        assert_eq!(
            layout.pages_in_range(second_top - PAGE_GAP - px(5.), second_top + px(5.)),
            0..2
        );
        assert_eq!(layout.pages_in_range(px(1e9), px(2e9)), 5..5);
    }

    #[test]
    fn visible_page_ranges_cover_spreads() {
        let pages = vec![letter(); 5];
        let layout = PageLayout::new(&pages, 1., px(1600.), PageSpread::DualOdd);
        let second_row_top = layout.rows[1].bounds.top();
        // A range that touches the first row's band selects its pages and the
        // pair's.
        let range =
            layout.pages_in_range(second_row_top - PAGE_GAP - px(5.), second_row_top + px(5.));
        assert_eq!(range, 0..3);
        // The middle of the second row selects its pair.
        let middle = layout.rows[1].bounds.top() + px(400.);
        assert_eq!(layout.pages_in_range(middle, middle + px(1.)), 1..3);
    }

    #[test]
    fn anchors_survive_zoom_changes() {
        let pages = vec![letter(); 3];
        let before = PageLayout::new(&pages, 1., px(800.), PageSpread::Single);
        let position = before.pages[1].origin + point(px(100.), px(200.));
        let anchor = before.anchor_at(position).unwrap();
        assert_eq!((anchor.page_index, anchor.x, anchor.y), (1, 100., 200.));

        let after = PageLayout::new(&pages, 2., px(800.), PageSpread::Single);
        assert_eq!(
            after.position_of(anchor).unwrap(),
            after.pages[1].origin + point(px(200.), px(400.))
        );
    }

    #[test]
    fn anchors_pick_the_page_under_the_point_in_a_spread() {
        let pages = vec![letter(); 3];
        let layout = PageLayout::new(&pages, 1., px(1600.), PageSpread::DualOdd);
        let row = layout.rows[1].bounds;
        let left = layout.anchor_at(point(layout.pages[1].left() + px(10.), row.top() + px(10.)));
        let right = layout.anchor_at(point(layout.pages[2].left() + px(10.), row.top() + px(10.)));
        assert_eq!(left.unwrap().page_index, 1);
        assert_eq!(right.unwrap().page_index, 2);
        // A spread-stable anchor restores to the same spot in the same spread.
        let same = layout.position_of(right.unwrap()).unwrap();
        assert_eq!(
            same,
            point(layout.pages[2].left() + px(10.), row.top() + px(10.))
        );
    }

    #[test]
    fn tile_grid_covers_only_visible_area() {
        let raster = (2500, 1500);
        let all: Vec<_> =
            tiles_intersecting(raster, Bounds::new(point(0., 0.), size(2500., 1500.))).collect();
        assert_eq!(all.len(), 6);
        let last = all.last().unwrap();
        assert_eq!(
            (last.x, last.y, last.width, last.height),
            (2048, 1024, 452, 476)
        );

        let corner: Vec<_> =
            tiles_intersecting(raster, Bounds::new(point(1100., 10.), size(100., 100.))).collect();
        assert_eq!(corner.len(), 1);
        assert_eq!((corner[0].column, corner[0].row), (1, 0));

        let outside: Vec<_> =
            tiles_intersecting(raster, Bounds::new(point(3000., 0.), size(10., 10.))).collect();
        assert!(outside.is_empty());
    }
}
