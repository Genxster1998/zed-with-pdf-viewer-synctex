//! Native PDF viewer: opens `.pdf` files in an editor tab, rendered by the
//! kkpdf-zed engine on a dedicated Pdfium worker thread.

mod layout;
mod pdf_item;
mod pdf_view;
mod persistence;
mod scroll;
mod synctex;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
mod toolbar;

use gpui::{App, KeyBinding};

pub use layout::ZoomMode;
pub use pdf_item::{PdfItem, PdfItemEvent};
pub use pdf_view::*;
pub use synctex::{ShowInPdf, forward_search, open_pdf_on_right};
pub use toolbar::PdfViewToolbarControls;

/// Key context of the pages and their toolbar, which most of the viewer's keys belong to.
const VIEW_CONTEXT: &str = "PdfViewer";
/// Key context of the search bar's query editor, which needs Space and the arrows for
/// itself, so it is deliberately not inside [`VIEW_CONTEXT`].
const SEARCH_BAR_CONTEXT: &str = "PdfSearchBar";
/// Key context of a LaTeX editor, where jumping to the compiled PDF makes sense.
const TEX_EDITOR_CONTEXT: &str = "Editor && extension == tex";

pub fn init(cx: &mut App) {
    workspace::register_project_item::<PdfView>(cx);
    workspace::register_serializable_item::<PdfView>(cx);
    cx.observe_new(|workspace: &mut workspace::Workspace, _, cx| {
        workspace.register_action(synctex::show_in_pdf);
        synctex::register_follow_cursor(workspace, cx);
    })
    .detach();
    bind_keys(cx);
}

/// Binds the viewer's default keys.
///
/// They are bound here instead of in `assets/keymaps/default-*.json` so that moving to a
/// new Zed release doesn't conflict in files upstream keeps editing. Key equivalents only
/// exist for JSON keymaps, so the macOS and the Linux/Windows chords are spelled out.
fn bind_keys(cx: &mut App) {
    let mut bindings = vec![
        KeyBinding::new("up", pdf_view::ScrollUp, Some(VIEW_CONTEXT)),
        KeyBinding::new("down", pdf_view::ScrollDown, Some(VIEW_CONTEXT)),
        KeyBinding::new("pageup", pdf_view::ScrollPageUp, Some(VIEW_CONTEXT)),
        KeyBinding::new("pagedown", pdf_view::ScrollPageDown, Some(VIEW_CONTEXT)),
        KeyBinding::new("space", pdf_view::ScrollPageDown, Some(VIEW_CONTEXT)),
        KeyBinding::new("shift-space", pdf_view::ScrollPageUp, Some(VIEW_CONTEXT)),
        KeyBinding::new("left", pdf_view::PreviousPage, Some(VIEW_CONTEXT)),
        KeyBinding::new("right", pdf_view::NextPage, Some(VIEW_CONTEXT)),
        KeyBinding::new("home", pdf_view::FirstPage, Some(VIEW_CONTEXT)),
        KeyBinding::new("end", pdf_view::LastPage, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-g", pdf_view::GoToPage, Some(VIEW_CONTEXT)),
        KeyBinding::new("enter", pdf_view::SearchNext, Some(SEARCH_BAR_CONTEXT)),
        KeyBinding::new(
            "shift-enter",
            pdf_view::SearchPrevious,
            Some(SEARCH_BAR_CONTEXT),
        ),
        KeyBinding::new("escape", pdf_view::SearchDismiss, Some(SEARCH_BAR_CONTEXT)),
    ];

    #[cfg(target_os = "macos")]
    bindings.extend([
        KeyBinding::new("cmd-=", pdf_view::ZoomIn, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd-+", pdf_view::ZoomIn, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd--", pdf_view::ZoomOut, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd-0", pdf_view::FitWidth, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd-1", pdf_view::ActualSize, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd-shift-0", pdf_view::FitPage, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd-up", pdf_view::FirstPage, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd-down", pdf_view::LastPage, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd-f", pdf_view::Search, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd-shift-o", pdf_view::ToggleSidebar, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd-shift-d", pdf_view::ToggleDualPage, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd-a", editor::actions::SelectAll, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd-c", editor::actions::Copy, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd-k r", editor::RevealInFileManager, Some(VIEW_CONTEXT)),
        KeyBinding::new("cmd-alt-j", ShowInPdf, Some(TEX_EDITOR_CONTEXT)),
    ]);

    #[cfg(not(target_os = "macos"))]
    bindings.extend([
        KeyBinding::new("ctrl-=", pdf_view::ZoomIn, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-+", pdf_view::ZoomIn, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl--", pdf_view::ZoomOut, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-0", pdf_view::FitWidth, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-1", pdf_view::ActualSize, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-shift-0", pdf_view::FitPage, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-home", pdf_view::FirstPage, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-end", pdf_view::LastPage, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-f", pdf_view::Search, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-shift-o", pdf_view::ToggleSidebar, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-shift-d", pdf_view::ToggleDualPage, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-a", pdf_view::SelectAll, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-c", pdf_view::Copy, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-k r", editor::RevealInFileManager, Some(VIEW_CONTEXT)),
        KeyBinding::new("ctrl-alt-j", ShowInPdf, Some(TEX_EDITOR_CONTEXT)),
    ]);

    cx.bind_keys(bindings);
}
