use std::{path::Path, sync::Arc, time::Duration};

use client::{Client, UserStore};
use clock::FakeSystemClock;
use extension::ExtensionHostProxy;
use fs::{FakeFs, Fs as _};
use futures::StreamExt as _;
use gpui::{Entity, TestAppContext, VisualTestContext, point, px, size};
use http_client::{BlockedHttpClient, FakeHttpClient};
use language::LanguageRegistry;
use managed_resources::ManagedResourceStore;
use project::{Project, ProjectPath};
use remote::RemoteClient;
use remote_server::{HeadlessAppState, HeadlessProject};
use settings::SettingsStore;
use util::rel_path::rel_path;

use super::*;
use crate::layout::{CONTENT_PADDING, PageSpread, ZoomMode};
use crate::pdf_item::PdfItemEvent;
use crate::test_support::{
    annotated_pdf, linked_pdf, multi_page_pdf, outlined_pdf, sample_document,
};

fn init_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let settings_store = SettingsStore::test(cx);
        cx.set_global(settings_store);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
    });
}

/// Opens a generated PDF in a `PdfView`, or returns `None` when Pdfium isn't installed.
async fn open_pdf_view(
    pages: usize,
    cx: &mut TestAppContext,
) -> Option<(Entity<PdfView>, &mut VisualTestContext)> {
    open_pdf_bytes(multi_page_pdf(pages), cx).await
}

/// Opens the given PDF in a `PdfView`, or returns `None` when Pdfium isn't installed.
async fn open_pdf_bytes(
    bytes: Vec<u8>,
    cx: &mut TestAppContext,
) -> Option<(Entity<PdfView>, &mut VisualTestContext)> {
    if let Err(error) = kkpdf_zed::PdfWorker::global() {
        eprintln!("skipping: {error}");
        return None;
    }
    init_test(cx);
    // The Pdfium worker is a real thread, so let the executor wait for it.
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.executor());
    fs.create_dir(Path::new("/root")).await.unwrap();
    fs.insert_file("/root/doc.pdf", bytes).await;
    let project = Project::test(fs, [Path::new("/root")], cx).await;
    let worktree_id = cx.update(|cx| project.read(cx).worktrees(cx).next().unwrap().read(cx).id());
    let path = ProjectPath {
        worktree_id,
        path: rel_path("doc.pdf").into(),
    };
    let pdf_item = cx
        .update(|cx| <PdfItem as project::ProjectItem>::try_open(&project, &path, cx))
        .expect("PDF files should be claimed by the PDF viewer")
        .await
        .expect("PDF should open");

    let (view, cx) =
        cx.add_window_view(|window, cx| PdfView::new(pdf_item, project.clone(), window, cx));
    draw(cx);
    Some((view, cx))
}

fn draw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
    });
}

/// Draws until every visible tile has been rendered by the worker.
fn draw_until_rendered(view: &Entity<PdfView>, cx: &mut VisualTestContext) {
    for _ in 0..200 {
        draw(cx);
        if cx.read(|cx| view.read(cx).tiles.pending.is_empty()) {
            draw(cx);
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("tiles never finished rendering");
}

struct EditorTabBarAction;

impl gpui::EventEmitter<workspace::ToolbarItemEvent> for EditorTabBarAction {}

impl gpui::Render for EditorTabBarAction {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl workspace::ToolbarItemView for EditorTabBarAction {
    fn set_active_pane_item(
        &mut self,
        item: Option<&dyn workspace::ItemHandle>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        if item.and_then(|item| item.downcast::<Editor>()).is_some() {
            ToolbarItemLocation::TabBar
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

#[gpui::test]
async fn closing_original_pdf_in_a_split_keeps_the_editor_and_preview_usable(
    cx: &mut TestAppContext,
) {
    if let Err(error) = kkpdf_zed::PdfWorker::global() {
        eprintln!("skipping: {error}");
        return;
    }
    init_test(cx);
    cx.update(|cx| {
        workspace::register_project_item::<Editor>(cx);
        crate::init(cx);
    });
    cx.executor().allow_parking();

    let fs = FakeFs::new(cx.executor());
    fs.create_dir(Path::new("/root")).await.unwrap();
    fs.insert_file("/root/doc.pdf", multi_page_pdf(2)).await;
    fs.insert_file(
        "/root/sidebar.md",
        b"# Opened from the project panel".to_vec(),
    )
    .await;
    let project = Project::test(fs, [Path::new("/root")], cx).await;
    let pdf = PathBuf::from("/root/doc.pdf");
    let (workspace, cx) = cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
    let (source_pane, editor, original) = workspace.update_in(cx, |workspace, window, cx| {
        let source_pane = workspace.active_pane().clone();
        source_pane
            .read(cx)
            .toolbar()
            .clone()
            .update(cx, |toolbar, cx| {
                let quick_action = cx.new(|_| EditorTabBarAction);
                toolbar.add_item(quick_action, window, cx);
            });
        let editor = cx.new(|cx| Editor::single_line(window, cx));
        workspace.add_item_to_active_pane(Box::new(editor.clone()), None, true, window, cx);
        let path = workspace
            .project()
            .read(cx)
            .find_project_path(&pdf, cx)
            .unwrap();
        let original = workspace.open_path(path, Some(source_pane.downgrade()), true, window, cx);
        (source_pane, editor, original)
    });
    let original = original.await.unwrap().downcast::<PdfView>().unwrap();
    let original_id = original.entity_id();
    let released_original = original.downgrade();
    drop(original);
    let right_pane = workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.split_and_clone(
                source_pane.clone(),
                workspace::SplitDirection::Right,
                window,
                cx,
            )
        })
        .await
        .expect("PDF should split into a second pane");
    let preview = right_pane.read_with(cx, |pane, _| {
        pane.items_of_type::<PdfView>().next().expect("a split PDF")
    });
    source_pane
        .update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(original_id, workspace::SaveIntent::Skip, window, cx)
        })
        .await
        .unwrap();
    draw_until_rendered(&preview, cx);
    assert!(released_original.upgrade().is_none());
    assert!(cx.read(|cx| !preview.read(cx).tiles.tiles.is_empty()));
    assert_eq!(
        source_pane.read_with(cx, |pane, _| pane.active_item().unwrap().item_id()),
        editor.entity_id(),
    );

    let shown = workspace
        .update_in(cx, |workspace, window, cx| {
            crate::open_pdf_on_right(workspace, pdf.clone(), source_pane.clone(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(shown, preview);

    right_pane
        .update_in(cx, |pane, window, cx| {
            pane.close_item_by_id(preview.entity_id(), workspace::SaveIntent::Skip, window, cx)
        })
        .await
        .unwrap();
    let reopened = workspace
        .update_in(cx, |workspace, window, cx| {
            crate::open_pdf_on_right(workspace, pdf, source_pane.clone(), window, cx)
        })
        .await
        .unwrap();
    draw_until_rendered(&reopened, cx);
    assert_ne!(reopened, preview);
    assert_eq!(
        source_pane.read_with(cx, |pane, _| pane.active_item().unwrap().item_id()),
        editor.entity_id(),
    );
    let opened_from_project = workspace
        .update_in(cx, |workspace, window, cx| {
            let path = workspace
                .project()
                .read(cx)
                .find_project_path("/root/sidebar.md", cx)
                .unwrap();
            workspace.open_path_preview(path, None, true, true, true, window, cx)
        })
        .await
        .unwrap();
    assert!(opened_from_project.downcast::<Editor>().is_some());
    draw(cx);
    assert_eq!(
        workspace.read_with(cx, |workspace, _| workspace.panes().len()),
        2
    );
}

#[gpui::test]
async fn opens_a_pdf_opened_on_its_own(cx: &mut TestAppContext) {
    if let Err(error) = kkpdf_zed::PdfWorker::global() {
        eprintln!("skipping: {error}");
        return;
    }
    init_test(cx);
    cx.executor().allow_parking();

    // Opening a single file (Finder, `zed file.pdf`) makes the file itself the
    // worktree root, so its path inside the worktree is empty.
    let fs = FakeFs::new(cx.executor());
    fs.create_dir(Path::new("/root")).await.unwrap();
    fs.insert_file("/root/Lecture Notes.PDF", multi_page_pdf(2))
        .await;
    let project = Project::test(fs, [Path::new("/root/Lecture Notes.PDF")], cx).await;
    let worktree_id = cx.update(|cx| project.read(cx).worktrees(cx).next().unwrap().read(cx).id());
    let path = ProjectPath {
        worktree_id,
        path: util::rel_path::RelPath::empty_arc(),
    };

    let pdf_item = cx
        .update(|cx| <PdfItem as project::ProjectItem>::try_open(&project, &path, cx))
        .expect("a lone PDF should be claimed by the PDF viewer")
        .await
        .expect("a lone PDF should open");
    cx.read(|cx| {
        let pdf_item = pdf_item.read(cx);
        assert_eq!(pdf_item.document().pages.len(), 2);
        assert_eq!(
            pdf_item.path_on_host(cx),
            Path::new("/root/Lecture Notes.PDF")
        );
    });
}

#[gpui::test]
async fn opens_at_the_top_of_the_first_page(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_view(12, cx).await else {
        return;
    };
    draw_until_rendered(&view, cx);
    // Windows usually settle into their final size over a few frames.
    for window_size in [size(px(300.), px(200.)), size(px(1400.), px(900.))] {
        cx.simulate_resize(window_size);
        draw_until_rendered(&view, cx);
    }
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(view.scroll.scroll_position().y, px(0.));
        assert_eq!(view.current_page(), 0);
    });
}

#[gpui::test]
async fn zooming_keeps_the_point_under_the_cursor(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_view(5, cx).await else {
        return;
    };
    cx.simulate_resize(size(px(1000.), px(800.)));
    draw_until_rendered(&view, cx);
    view.update(cx, |view, cx| view.go_to_page(2, cx));
    draw(cx);

    let (viewport, anchor_before) = cx.read(|cx| {
        let view = view.read(cx);
        let viewport = view.scroll.viewport_bounds();
        let cursor = viewport.origin + point(px(300.), px(250.));
        let content = view.scroll.scroll_position() + (cursor - viewport.origin);
        (
            viewport,
            view.layout.as_ref().unwrap().anchor_at(content).unwrap(),
        )
    });
    let cursor = viewport.origin + point(px(300.), px(250.));
    view.update(cx, |view, cx| {
        view.set_zoom_mode(ZoomMode::Fixed(2.5), Some(cursor), cx)
    });
    draw_until_rendered(&view, cx);

    cx.read(|cx| {
        let view = view.read(cx);
        let layout = view.layout.as_ref().unwrap();
        assert_eq!(layout.zoom, 2.5);
        let content = view.scroll.scroll_position() + (cursor - viewport.origin);
        let anchor_after = layout.anchor_at(content).unwrap();
        assert_eq!(anchor_after.page_index, anchor_before.page_index);
        assert!((anchor_after.x - anchor_before.x).abs() < 1.);
        assert!((anchor_after.y - anchor_before.y).abs() < 1.);
    });
}

#[gpui::test]
async fn page_navigation(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_view(8, cx).await else {
        return;
    };
    cx.simulate_resize(size(px(900.), px(700.)));
    draw_until_rendered(&view, cx);

    view.update(cx, |view, cx| view.go_to_page(5, cx));
    draw(cx);
    cx.read(|cx| {
        let view = view.read(cx);
        let page_top = view.layout.as_ref().unwrap().pages[5].top();
        assert_eq!(view.scroll.scroll_position().y, page_top - PAGE_GAP / 2.);
    });

    // Jumping past the end clamps to the last page.
    view.update(cx, |view, cx| view.go_to_page(100, cx));
    draw(cx);
    cx.read(|cx| assert_eq!(view.read(cx).current_page(), 7));

    cx.focus(&view);
    cx.dispatch_action(FirstPage);
    draw(cx);
    cx.read(|cx| assert_eq!(view.read(cx).scroll.scroll_position().y, px(0.)));
}

#[gpui::test]
async fn renders_visible_tiles_and_paints_them(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_view(3, cx).await else {
        return;
    };
    cx.simulate_resize(size(px(800.), px(600.)));
    draw_until_rendered(&view, cx);
    cx.read(|cx| {
        let view = view.read(cx);
        assert!(view.tiles.failed.is_empty(), "no tile should fail");
        assert!(
            !view.tiles.tiles.is_empty(),
            "visible tiles should be cached"
        );
        let layout = view.layout.as_ref().unwrap();
        assert_eq!(layout.pages[0].top(), CONTENT_PADDING);
    });
}

#[gpui::test]
async fn moving_the_mouse_without_a_button_does_not_pan(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_view(6, cx).await else {
        return;
    };
    cx.simulate_resize(size(px(900.), px(700.)));
    draw_until_rendered(&view, cx);
    let center = cx.read(|cx| view.read(cx).scroll.viewport_bounds().center());

    // Hovering never scrolls.
    cx.simulate_mouse_move(center, None, gpui::Modifiers::none());
    cx.simulate_mouse_move(
        center - point(px(0.), px(200.)),
        None,
        gpui::Modifiers::none(),
    );
    draw(cx);
    cx.read(|cx| {
        assert_eq!(
            view.read(cx).scroll.scroll_position(),
            point(px(0.), px(0.))
        )
    });

    // Dragging with the button held pans the document.
    cx.simulate_mouse_down(center, gpui::MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_move(
        center - point(px(0.), px(150.)),
        Some(gpui::MouseButton::Left),
        gpui::Modifiers::none(),
    );
    draw(cx);
    cx.read(|cx| assert_eq!(view.read(cx).scroll.scroll_position().y, px(150.)));

    // If the mouse-up is never delivered, the next plain move ends the drag.
    cx.simulate_mouse_move(
        center - point(px(0.), px(300.)),
        None,
        gpui::Modifiers::none(),
    );
    cx.simulate_mouse_move(center, None, gpui::Modifiers::none());
    draw(cx);
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(view.scroll.scroll_position().y, px(150.));
        assert!(view.drag_position.is_none());
    });
}

/// A project connected to a fake remote host whose files live in `server_fs`,
/// set up the way upstream's remote editing tests do it.
async fn remote_project(
    server_fs: &Arc<FakeFs>,
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) -> Entity<Project> {
    cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
    server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

    let (options, server_session, _) = RemoteClient::fake_server(cx, server_cx);
    server_cx.update(HeadlessProject::init);
    let headless = server_cx.new(|cx| {
        let managed_resources =
            HeadlessProject::create_managed_resources(server_session.clone(), cx);
        HeadlessProject::new(
            HeadlessAppState {
                session: server_session,
                fs: server_fs.clone(),
                http_client: Arc::new(BlockedHttpClient),
                managed_resources,
                languages: Arc::new(LanguageRegistry::new(cx.background_executor().clone())),
                extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });
    let remote_client = RemoteClient::connect_mock(options, cx).await;

    let client = cx.update(|cx| {
        Client::new(
            Arc::new(FakeSystemClock::new()),
            FakeHttpClient::with_404_response(),
            cx,
        )
    });
    let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));
    let managed_resources = cx.new(|_| ManagedResourceStore::default());
    let languages = Arc::new(LanguageRegistry::test(cx.executor()));
    let client_fs = FakeFs::new(cx.executor());
    cx.update(|cx| Project::init(&client, cx));
    let project = cx.update(|cx| {
        Project::remote(
            remote_client,
            client,
            managed_resources,
            user_store,
            languages,
            client_fs,
            false,
            cx,
        )
    });
    project
        .update(cx, |_, cx| cx.on_release(move |_, _| drop(headless)))
        .detach();
    project
}

#[gpui::test]
async fn opens_and_reloads_a_pdf_in_a_remote_project(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    if let Err(error) = kkpdf_zed::PdfWorker::global() {
        eprintln!("skipping: {error}");
        return;
    }
    init_test(cx);

    let server_fs = FakeFs::new(server_cx.executor());
    server_fs.create_dir(Path::new("/code")).await.unwrap();
    server_fs
        .insert_file("/code/doc.pdf", multi_page_pdf(2))
        .await;
    let project = remote_project(&server_fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code", true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();
    assert!(cx.read(|cx| worktree.read(cx).is_remote()));

    // From here on, real threads (the Pdfium worker and the download's file
    // write) are involved, so let the executor wait for them in real time.
    cx.executor().allow_parking();
    let path = ProjectPath {
        worktree_id: cx.read(|cx| worktree.read(cx).id()),
        path: rel_path("doc.pdf").into(),
    };
    let pdf_item = cx
        .update(|cx| <PdfItem as project::ProjectItem>::try_open(&project, &path, cx))
        .expect("PDF files should be claimed by the PDF viewer")
        .await
        .expect("a PDF in a remote project should open");
    cx.read(|cx| {
        let pdf_item = pdf_item.read(cx);
        assert_eq!(pdf_item.document().pages.len(), 2);
        assert!(!pdf_item.file().is_local);
        assert_eq!(pdf_item.abs_path(cx), None);
    });

    let (reloaded_tx, mut reloaded_rx) = futures::channel::mpsc::unbounded();
    cx.update(|cx| {
        cx.subscribe(&pdf_item, move |_, event, _| {
            if matches!(event, PdfItemEvent::Reloaded) {
                reloaded_tx.unbounded_send(()).ok();
            }
        })
        .detach();
    });
    server_fs
        .insert_file("/code/doc.pdf", multi_page_pdf(5))
        .await;
    reloaded_rx
        .next()
        .await
        .expect("the PDF should reload after it changed on the remote host");
    cx.read(|cx| {
        let pdf_item = pdf_item.read(cx);
        assert_eq!(pdf_item.document().pages.len(), 5);
        assert_eq!(pdf_item.generation(), 1);
        assert!(!pdf_item.file().is_local);
    });

    let (view, cx) =
        cx.add_window_view(|window, cx| PdfView::new(pdf_item, project.clone(), window, cx));
    let tooltip = cx.read(|cx| view.read(cx).tab_tooltip_text(cx));
    assert_eq!(tooltip.as_deref(), Some("code/doc.pdf"));
}

#[gpui::test]
async fn an_empty_pdf_in_a_remote_project_reports_an_error(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    init_test(cx);
    let server_fs = FakeFs::new(server_cx.executor());
    server_fs.create_dir(Path::new("/code")).await.unwrap();
    server_fs.insert_file("/code/empty.pdf", Vec::new()).await;
    let project = remote_project(&server_fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code", true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    let path = ProjectPath {
        worktree_id: cx.read(|cx| worktree.read(cx).id()),
        path: rel_path("empty.pdf").into(),
    };
    let error = cx
        .update(|cx| <PdfItem as project::ProjectItem>::try_open(&project, &path, cx))
        .expect("PDF files should be claimed by the PDF viewer")
        .await
        .err()
        .expect("an empty file should not open");
    assert_eq!(error.to_string(), "empty.pdf is empty");
}

#[gpui::test]
async fn reopens_a_pdf_in_a_remote_project_from_its_saved_path(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    if let Err(error) = kkpdf_zed::PdfWorker::global() {
        eprintln!("skipping: {error}");
        return;
    }
    init_test(cx);

    let server_fs = FakeFs::new(server_cx.executor());
    server_fs.create_dir(Path::new("/code/docs")).await.unwrap();
    server_fs
        .insert_file("/code/docs/doc.pdf", multi_page_pdf(3))
        .await;
    let project = remote_project(&server_fs, cx, server_cx).await;
    let (worktree, _) = project
        .update(cx, |project, cx| {
            project.find_or_create_worktree("/code", true, cx)
        })
        .await
        .unwrap();
    cx.executor().run_until_parked();

    cx.executor().allow_parking();
    let path = ProjectPath {
        worktree_id: cx.read(|cx| worktree.read(cx).id()),
        path: rel_path("docs/doc.pdf").into(),
    };
    let pdf_item = cx
        .update(|cx| <PdfItem as project::ProjectItem>::try_open(&project, &path, cx))
        .expect("PDF files should be claimed by the PDF viewer")
        .await
        .expect("a PDF in a remote project should open");

    // Session restore saves this path, so it must name the file on the host.
    let saved_path = cx.read(|cx| pdf_item.read(cx).path_on_host(cx));
    assert_eq!(saved_path, Path::new("/code/docs/doc.pdf"));

    let restored = cx
        .spawn({
            let project = project.clone();
            async move |mut cx| PdfItem::open_abs_path(project, saved_path, &mut cx).await
        })
        .await
        .expect("the saved path should open again");
    cx.read(|cx| {
        let restored = restored.read(cx);
        assert_eq!(restored.document().pages.len(), 3);
        assert_eq!(restored.project_path(cx), path);
        assert_eq!(project.read(cx).worktrees(cx).count(), 1);
    });
}

#[gpui::test]
async fn synctex_waits_for_the_matching_pdf_when_the_watcher_is_delayed(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_view(2, cx).await else {
        return;
    };
    let fs = cx.read(|cx| view.read(cx).project.read(cx).fs().as_fake());
    fs.pause_events();

    let path = Path::new("/root/doc.pdf");
    fs.insert_file(path, multi_page_pdf(6)).await;
    let version = LocalPdfVersion::read(fs.as_ref(), path)
        .await
        .expect("read the replacement PDF metadata")
        .expect("the replacement PDF exists");
    let pdf_box = PdfBox {
        page_index: 5,
        x: 72.,
        y: 300.,
        width: 200.,
        height: 10.,
    };

    let reveal = view.update(cx, |view, cx| {
        assert_eq!(view.page_count(cx), 2);
        view.reveal_synctex_boxes(vec![pdf_box], Some(version), cx)
    });
    cx.read(|cx| assert!(view.read(cx).highlight.is_empty()));
    reveal
        .await
        .expect("forward search should await the reload");
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(view.page_count(cx), 6);
        assert_eq!(view.highlight, vec![pdf_box]);
    });
    fs.unpause_events_and_flush();
}

#[gpui::test]
async fn revealing_a_synctex_box_scrolls_to_it_and_highlights_it(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_view(8, cx).await else {
        return;
    };
    cx.simulate_resize(size(px(900.), px(700.)));
    draw_until_rendered(&view, cx);

    let pdf_box = PdfBox {
        page_index: 5,
        x: 72.,
        y: 300.,
        width: 200.,
        height: 10.,
    };
    view.update(cx, |view, cx| view.reveal_boxes(vec![pdf_box], cx));
    draw(cx);
    let scroll_position = cx.read(|cx| {
        let view = view.read(cx);
        let layout = view.layout.as_ref().unwrap();
        let position = layout
            .position_of(PageAnchor {
                page_index: 5,
                x: 72.,
                y: 300.,
            })
            .unwrap();
        // The box sits a third of the way down the view.
        let offset = position.y - view.scroll.scroll_position().y;
        assert!((offset - view.scroll.viewport_bounds().size.height / 3.).abs() < px(1.));
        assert_eq!(view.highlight, vec![pdf_box]);
        view.scroll.scroll_position()
    });

    // A box that is already on screen is highlighted without scrolling.
    let nearby = PdfBox { y: 330., ..pdf_box };
    view.update(cx, |view, cx| view.reveal_boxes(vec![nearby], cx));
    draw(cx);
    cx.read(|cx| {
        let view = view.read(cx);
        assert_eq!(view.scroll.scroll_position(), scroll_position);
        assert_eq!(view.highlight, vec![nearby]);
    });

    cx.executor().advance_clock(HIGHLIGHT_DURATION);
    draw(cx);
    cx.read(|cx| assert!(view.read(cx).highlight.is_empty()));
}

#[gpui::test]
async fn maps_a_click_to_a_point_on_the_page(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_view(4, cx).await else {
        return;
    };
    cx.simulate_resize(size(px(900.), px(700.)));
    draw_until_rendered(&view, cx);
    view.update(cx, |view, cx| view.go_to_page(2, cx));
    draw(cx);

    cx.read(|cx| {
        let view = view.read(cx);
        let layout = view.layout.as_ref().unwrap();
        let viewport = view.scroll.viewport_bounds();
        let page = layout.pages[2];
        // 30 points right of and 40 points below the top-left corner of page 3.
        let click = viewport.origin - view.scroll.scroll_position()
            + page.origin
            + point(px(30. * layout.zoom), px(40. * layout.zoom));
        let anchor = view.page_point_at(click).unwrap();
        assert_eq!(anchor.page_index, 2);
        assert!((anchor.x - 30.).abs() < 0.01);
        assert!((anchor.y - 40.).abs() < 0.01);
    });
}

#[gpui::test]
async fn reads_links_and_their_targets(cx: &mut TestAppContext) {
    let Ok(worker) = kkpdf_zed::PdfWorker::global() else {
        eprintln!("skipping: Pdfium isn't installed");
        return;
    };
    cx.executor().allow_parking();
    let (tx, rx) = futures::channel::oneshot::channel();
    worker.open(linked_pdf(), move |result| {
        tx.send(result).ok();
    });
    let document = rx.await.unwrap().unwrap();
    let links_on = |page_index| {
        let (tx, rx) = futures::channel::oneshot::channel();
        worker.links(document.id, page_index, move |result| {
            tx.send(result).ok();
        });
        rx
    };
    let close = |a: f32, b: f32| (a - b).abs() < 0.1;

    let mut links = links_on(0).await.unwrap().unwrap();
    links.sort_by(|a, b| a.y.total_cmp(&b.y));
    assert_eq!(links.len(), 3);
    // A named destination, as `\eqref` writes it: page 2, 72 points from the left
    // and 400 points up, so 792 - 400 = 392 points from the top.
    assert!(close(links[0].x, 100.) && close(links[0].y, 172.));
    assert!(close(links[0].width, 100.) && close(links[0].height, 20.));
    let LinkTarget::Page { page_index, x, y } = links[0].target else {
        panic!(
            "expected a link into the document, got {:?}",
            links[0].target
        );
    };
    assert_eq!(page_index, 1);
    assert!(close(x.unwrap(), 72.) && close(y.unwrap(), 392.));
    // Fit width at y = 300 on the last page, whose media box starts at y = 100.
    assert!(close(links[1].y, 272.));
    let LinkTarget::Page { page_index, x, y } = links[1].target else {
        panic!(
            "expected a link into the document, got {:?}",
            links[1].target
        );
    };
    assert_eq!((page_index, x), (2, None));
    assert!(close(y.unwrap(), 892. - 300.));
    assert_eq!(
        links[2].target,
        LinkTarget::Uri("https://example.com/".into())
    );

    // Links on a page with an offset media box are placed relative to its top too.
    let links = links_on(2).await.unwrap().unwrap();
    assert_eq!(links.len(), 1);
    assert!(close(links[0].x, 100.) && close(links[0].y, 892. - 720.));
    assert_eq!(
        links[0].target,
        LinkTarget::Page {
            page_index: 0,
            x: None,
            y: None
        }
    );
    worker.close(document.id);
}

#[gpui::test]
async fn clicking_a_link_scrolls_to_its_target_and_going_back_returns(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_bytes(linked_pdf(), cx).await else {
        return;
    };
    cx.simulate_resize(size(px(900.), px(700.)));
    draw_until_rendered(&view, cx);
    for _ in 0..200 {
        draw(cx);
        let loaded = cx.read(|cx| {
            matches!(
                view.read(cx).links.pages.get(&0),
                Some(PageLinksState::Loaded(_))
            )
        });
        if loaded {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // The window position of a point given in PDF points on the first page.
    let window_point = |cx: &mut VisualTestContext, x: f32, y: f32| {
        cx.read(|cx| {
            let view = view.read(cx);
            let layout = view.layout.as_ref().unwrap();
            view.scroll.viewport_bounds().origin - view.scroll.scroll_position()
                + layout.pages[0].origin
                + point(px(x * layout.zoom), px(y * layout.zoom))
        })
    };
    let before = cx.read(|cx| view.read(cx).top_anchor().unwrap());
    assert_eq!(before.page_index, 0);

    // A web link shows the pointing hand without requesting a PDF render.
    let web_link = window_point(cx, 150., 382.);
    cx.simulate_mouse_move(web_link, None, gpui::Modifiers::none());
    cx.read(|cx| {
        assert!(view.read(cx).hovering_link);
        assert!(view.read(cx).link_preview.is_none());
    });

    let on_link = window_point(cx, 150., 182.);
    cx.simulate_mouse_move(on_link, None, gpui::Modifiers::none());
    cx.read(|cx| {
        let preview = view.read(cx).link_preview.as_ref().expect("preview queued");
        assert_eq!(preview.target.page_index, 1);
        assert!(preview.image.is_none());
    });
    cx.simulate_mouse_move(web_link, None, gpui::Modifiers::none());
    cx.read(|cx| assert!(view.read(cx).link_preview.is_none()));
    cx.update(|_, cx| {
        cx.set_global(
            HoverPreviewSettings::from_json(r#"{"hover_preview":{"enabled":false}}"#)
                .expect("valid preview settings"),
        );
    });
    cx.simulate_mouse_move(on_link, None, gpui::Modifiers::none());
    cx.read(|cx| assert!(view.read(cx).link_preview.is_none()));
    cx.update(|_, cx| {
        cx.set_global(
            HoverPreviewSettings::from_json(r#"{"hover_preview":{"width":420,"height":240}}"#)
                .expect("valid preview settings"),
        );
    });
    cx.simulate_mouse_move(on_link, None, gpui::Modifiers::none());
    cx.executor().advance_clock(LINK_PREVIEW_DELAY);
    for _ in 0..200 {
        draw(cx);
        if cx.read(|cx| view.read(cx).render_link_preview(cx).is_some()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    cx.read(|cx| {
        assert!(view.read(cx).render_link_preview(cx).is_some());
        assert_eq!(view.read(cx).top_anchor(), Some(before));
        let preview = view
            .read(cx)
            .link_preview
            .as_ref()
            .expect("rendered preview");
        let bitmap = preview.image.as_ref().expect("preview bitmap").size(0);
        // The target rectangle starts 5 points below the link destination.
        assert!((bitmap.width.0 as f32 / preview.raster_scale - (420. - 28.)).abs() <= 1.);
        assert!((bitmap.height.0 as f32 / preview.raster_scale - (240. - 33.)).abs() <= 1.);
    });

    // Clicking the equation link puts its target, page 2 at 392 points, at the top.
    cx.simulate_click(on_link, gpui::Modifiers::none());
    draw(cx);
    cx.read(|cx| {
        let view = view.read(cx);
        assert!(view.link_preview.is_none());
        let anchor = view.top_anchor().unwrap();
        assert_eq!(anchor.page_index, 1);
        assert!((anchor.y - 392.).abs() < 1., "scrolled to {anchor:?}");
    });

    // Going back returns to where the view was before the click.
    view.update_in(cx, |view, window, cx| {
        assert!(view.navigate(Arc::new(before), window, cx));
    });
    draw(cx);
    cx.read(|cx| {
        let anchor = view.read(cx).top_anchor().unwrap();
        assert_eq!(anchor.page_index, before.page_index);
        assert!((anchor.y - before.y).abs() < 1.);
    });
}

#[gpui::test]
async fn searches_text_and_reads_the_outline(cx: &mut TestAppContext) {
    let Ok(worker) = kkpdf_zed::PdfWorker::global() else {
        eprintln!("skipping: Pdfium isn't installed");
        return;
    };
    cx.executor().allow_parking();

    // The sample document says "vector" once in each heading and three times
    // in the body of each of its three pages.
    let (tx, rx) = futures::channel::oneshot::channel();
    worker.open(sample_document(), move |result| {
        tx.send(result).ok();
    });
    let document = rx.await.unwrap().unwrap();
    let (tx, rx) = futures::channel::oneshot::channel();
    worker.search(
        document.id,
        "vector".to_string(),
        0..document.pages.len(),
        move |result| {
            tx.send(result).ok();
        },
    );
    let matches = rx.await.unwrap().unwrap();
    assert_eq!(matches.len(), 12);
    for (page_index, page_matches) in matches.chunks(4).enumerate() {
        assert!(
            page_matches
                .iter()
                .all(|search_match| search_match.page_index == page_index)
        );
        // One rectangle per line the match covers, in reading order.
        assert!(
            page_matches
                .iter()
                .all(|search_match| search_match.rects.len() == 1)
        );
        assert!(page_matches.iter().all(|search_match| {
            let rect = search_match.rects[0];
            rect.width > 0. && rect.height > 0.
        }));
        for pair in page_matches.windows(2) {
            assert!(
                pair[0].rects[0].y <= pair[1].rects[0].y + 0.1,
                "matches out of order"
            );
        }
        // The heading is the first match on the page, drawn near its top.
        let heading = page_matches[0].rects[0];
        assert!(heading.y < 100., "heading at {heading:?}");
    }
    worker.close(document.id);

    // The outline of the generated document: two chapters, one nested section.
    let (tx, rx) = futures::channel::oneshot::channel();
    worker.open(outlined_pdf(), move |result| {
        tx.send(result).ok();
    });
    let document = rx.await.unwrap().unwrap();
    let (tx, rx) = futures::channel::oneshot::channel();
    worker.outline(document.id, move |result| {
        tx.send(result).ok();
    });
    let entries = rx.await.unwrap().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].title, "Chapter One");
    assert_eq!(entries[0].level, 0);
    assert_eq!(
        entries[0].target,
        kkpdf_zed::LinkTarget::Page {
            page_index: 0,
            x: Some(72.),
            y: Some(72.),
        }
    );
    assert_eq!(entries[1].title, "Chapter Two");
    assert_eq!(entries[1].level, 0);
    assert_eq!(entries[2].title, "Section 2.1");
    assert_eq!(entries[2].level, 1);
    assert_eq!(
        entries[2].target,
        kkpdf_zed::LinkTarget::Page {
            page_index: 1,
            x: None,
            y: Some(392.),
        }
    );
    worker.close(document.id);
}

#[gpui::test]
async fn search_finds_and_steps_through_matches(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_bytes(sample_document(), cx).await else {
        return;
    };
    let find_key = if cfg!(target_os = "macos") {
        "cmd-f"
    } else {
        "ctrl-f"
    };
    cx.update(|window, cx| {
        cx.clear_key_bindings();
        let bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            settings::DEFAULT_KEYMAP_PATH,
            cx,
        )
        .expect("load the default keymap");
        cx.bind_keys(bindings);
        window.focus(&view.read(cx).focus_handle(cx), cx);
    });
    cx.simulate_resize(size(px(900.), px(700.)));
    draw_until_rendered(&view, cx);

    cx.simulate_keystrokes(find_key);
    draw(cx);
    let query_editor = cx.read(|cx| {
        view.read(cx)
            .search
            .as_ref()
            .expect("Find opens the PDF search bar")
            .query_editor
            .clone()
    });
    query_editor.update_in(cx, |editor, window, cx| {
        editor.set_text("vector", window, cx)
    });
    cx.executor().advance_clock(SEARCH_DEBOUNCE);
    let mut searched = false;
    for _ in 0..200 {
        draw(cx);
        searched = cx.read(|cx| {
            view.read(cx)
                .search
                .as_ref()
                .expect("search bar is open")
                .pending_chunks
                == 0
        });
        if searched {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(searched, "the search never finished");
    cx.read(|cx| {
        let search = view.read(cx).search.as_ref().expect("search bar is open");
        assert_eq!(search.matches.len(), 12);
        // The first match on or after the page the search started on.
        assert_eq!(search.current, Some(0));
    });

    // The actions step through the matches, wrapping around at both ends.
    cx.simulate_keystrokes("enter");
    draw(cx);
    cx.read(|cx| {
        let search = view.read(cx).search.as_ref().expect("search bar is open");
        assert_eq!(search.current, Some(1));
    });
    cx.simulate_keystrokes("shift-enter shift-enter");
    draw(cx);
    cx.read(|cx| {
        let search = view.read(cx).search.as_ref().expect("search bar is open");
        // Stepped back twice: from match 1 to 0 and on to the last one.
        assert_eq!(search.current, Some(11));
    });

    // Closing the search bar clears the matches.
    cx.simulate_keystrokes("escape");
    cx.read(|cx| assert!(view.read(cx).search.is_none()));
    draw(cx);
}

#[gpui::test]
async fn outline_sidebar_lists_entries_and_follows_them(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_bytes(outlined_pdf(), cx).await else {
        return;
    };
    cx.simulate_resize(size(px(900.), px(700.)));
    draw_until_rendered(&view, cx);

    // Toggling the sidebar fetches the outline.
    view.update_in(cx, |view, window, cx| {
        view.toggle_sidebar_action(&ToggleSidebar, window, cx);
    });
    let mut loaded = false;
    for _ in 0..200 {
        draw(cx);
        loaded = cx.read(|cx| matches!(view.read(cx).outline, Some(OutlineState::Loaded(_))));
        if loaded {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(loaded, "the outline never loaded");

    let target = cx.read(|cx| {
        let view = view.read(cx);
        let Some(OutlineState::Loaded(entries)) = &view.outline else {
            panic!("the outline is not loaded");
        };
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].title, "Chapter One");
        assert_eq!(entries[1].title, "Chapter Two");
        assert_eq!(entries[2].title, "Section 2.1");
        assert_eq!((entries[0].level, entries[2].level), (0, 1));
        entries[1].target.clone()
    });

    // Following an entry scrolls to its target: page 2, 72 points down.
    view.update(cx, |view, cx| view.follow_link(target, cx));
    draw(cx);
    cx.read(|cx| {
        let anchor = view.read(cx).top_anchor().expect("a position");
        assert_eq!(anchor.page_index, 1);
        assert!((anchor.y - 72.).abs() < 1., "scrolled to {anchor:?}");
    });

    // Toggling again hides the sidebar, and the entries are kept for next time.
    view.update_in(cx, |view, window, cx| {
        view.toggle_sidebar_action(&ToggleSidebar, window, cx);
    });
    cx.read(|cx| {
        let view = view.read(cx);
        assert!(!view.sidebar_open);
        assert!(matches!(view.outline, Some(OutlineState::Loaded(_))));
    });
}

#[gpui::test]
async fn dual_page_spreads_pair_and_navigate_pages(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_view(5, cx).await else {
        return;
    };
    cx.simulate_resize(size(px(1600.), px(700.)));
    draw_until_rendered(&view, cx);

    // Single pages: every page has its own row.
    cx.read(|cx| {
        let view = view.read(cx);
        let layout = view.layout.as_ref().unwrap();
        assert_eq!(layout.spread, PageSpread::Single);
        assert!(layout.pages[1].top() > layout.pages[0].top());
    });

    // Dual odd: the first page is alone, pages 2 and 3 share a row.
    view.update_in(cx, |view, window, cx| {
        view.toggle_dual_page_action(&ToggleDualPage, window, cx);
    });
    draw(cx);
    cx.read(|cx| {
        let view = view.read(cx);
        let layout = view.layout.as_ref().unwrap();
        assert_eq!(layout.spread, PageSpread::DualOdd);
        // The first page sits alone above the pair.
        assert!(layout.pages[1].top() > layout.pages[0].bottom());
        assert_eq!(layout.pages[1].top(), layout.pages[2].top());
        assert!(layout.pages[2].left() > layout.pages[1].right());
        assert!(layout.pages[3].top() > layout.pages[1].top());
    });

    // Dual even: the first two pages share a row, the last page is alone.
    view.update_in(cx, |view, window, cx| {
        view.toggle_dual_page_action(&ToggleDualPage, window, cx);
    });
    draw(cx);
    cx.read(|cx| {
        let view = view.read(cx);
        let layout = view.layout.as_ref().unwrap();
        assert_eq!(layout.spread, PageSpread::DualEven);
        assert_eq!(layout.pages[0].top(), layout.pages[1].top());
        assert_eq!(layout.pages[2].top(), layout.pages[3].top());
        assert!(layout.pages[4].top() > layout.pages[2].top());
    });

    // Page navigation works inside a spread: the pair's row moves to the top.
    view.update(cx, |view, cx| view.go_to_page(2, cx));
    draw(cx);
    cx.read(|cx| {
        let view = view.read(cx);
        let layout = view.layout.as_ref().unwrap();
        assert_eq!(
            view.scroll.scroll_position().y,
            layout.pages[2].top() - PAGE_GAP / 2.
        );
    });
}

#[gpui::test]
async fn selecting_text_copies_the_dragged_range(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_bytes(sample_document(), cx).await else {
        return;
    };
    cx.simulate_resize(size(px(900.), px(700.)));
    draw_until_rendered(&view, cx);
    // The text of the visible pages arrives from the worker.
    let mut text_loaded = false;
    for _ in 0..200 {
        draw(cx);
        text_loaded = cx.read(|cx| {
            matches!(
                view.read(cx).texts.pages.get(&0),
                Some(PageTextsState::Loaded(_))
            )
        });
        if text_loaded {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(text_loaded, "the page text never arrived");

    // A window position over the heading "Chapter 1: Vectors", which starts
    // 72 points from the left and is drawn near the top of the page.
    let window_point = |cx: &mut VisualTestContext, x: f32, y: f32| {
        cx.read(|cx| {
            let view = view.read(cx);
            let layout = view.layout.as_ref().unwrap();
            view.scroll.viewport_bounds().origin - view.scroll.scroll_position()
                + layout.pages[0].origin
                + point(px(x * layout.zoom), px(y * layout.zoom))
        })
    };

    // The end point lands on the heading's last words, which are part of the selection.
    let start = window_point(cx, 80., 85.);
    let end = window_point(cx, 320., 85.);
    cx.simulate_mouse_down(start, MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_move(end, MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_up(end, MouseButton::Left, gpui::Modifiers::none());
    draw(cx);
    cx.read(|cx| {
        let view = view.read(cx);
        let selection = view.selection.expect("a selection");
        assert_eq!(selection.start.page_index, 0);
        assert_eq!(selection.end.page_index, 0);
        assert!(selection.start < selection.end);
    });

    cx.focus(&view);
    // macOS routes the native Edit > Copy command through the shared editor action.
    cx.dispatch_action(editor::actions::Copy);
    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    let copied = copied.unwrap_or_default();
    assert!(
        copied.starts_with("Chapter") && copied.contains("Vector"),
        "copied {copied:?}"
    );
    cx.read(|cx| assert_eq!(view.read(cx).accessible_selection(), copied));

    // Clicking the page without dragging clears the selection again.
    let click = window_point(cx, 80., 85.);
    cx.simulate_click(click, gpui::Modifiers::none());
    draw(cx);
    cx.read(|cx| assert!(view.read(cx).selection.is_none()));
}

#[gpui::test]
async fn sidebar_lists_annotations(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_bytes(annotated_pdf(), cx).await else {
        return;
    };
    cx.simulate_resize(size(px(900.), px(700.)));
    draw_until_rendered(&view, cx);

    view.update_in(cx, |view, window, cx| {
        view.toggle_sidebar_action(&ToggleSidebar, window, cx);
    });
    view.update_in(cx, |view, window, cx| {
        view.show_sidebar_tab(SidebarTab::Annotations, window, cx)
    });
    let mut loaded = false;
    for _ in 0..200 {
        draw(cx);
        loaded =
            cx.read(|cx| matches!(view.read(cx).annotations, Some(AnnotationsState::Loaded(_))));
        if loaded {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(loaded, "the annotations never arrived");

    let note_rect = cx.read(|cx| {
        let view = view.read(cx);
        let Some(AnnotationsState::Loaded(entries)) = &view.annotations else {
            panic!("the annotations are not loaded");
        };
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].kind, kkpdf_zed::AnnotationKind::Note);
        assert_eq!(entries[0].contents, "Read this first");
        assert_eq!(entries[1].kind, kkpdf_zed::AnnotationKind::Highlight);
        assert_eq!(entries[1].contents, "highlighted words");
        assert!(entries[0].page_index == 0 && entries[1].page_index == 0);
        entries[0].rect
    });

    // Following an annotation reveals and briefly highlights its rectangle.
    view.update(cx, |view, cx| {
        let Some(rect) = note_rect else {
            panic!("the note has no rectangle");
        };
        view.reveal_boxes(
            vec![PdfBox {
                page_index: 0,
                x: rect.x,
                y: rect.y,
                width: rect.width,
                height: rect.height,
            }],
            cx,
        );
    });
    draw(cx);
    cx.read(|cx| assert_eq!(view.read(cx).highlight.len(), 1));
}

#[gpui::test]
async fn thumbnails_follow_the_visible_sidebar_rows(cx: &mut TestAppContext) {
    let Some((view, cx)) = open_pdf_view(120, cx).await else {
        return;
    };
    cx.simulate_resize(size(px(900.), px(700.)));
    cx.simulate_scale_factor_change(1.);
    draw_until_rendered(&view, cx);

    view.update_in(cx, |view, window, cx| {
        view.show_sidebar_tab(SidebarTab::Thumbnails, window, cx);
    });
    wait_for_thumbnail(&view, 0, cx).await;
    let original_width = cx.read(|cx| {
        let state = view.read(cx).thumbnails.as_ref().expect("thumbnail list");
        state
            .images
            .get(&0)
            .and_then(|entry| entry.image.as_ref())
            .expect("thumbnail bitmap")
            .size(0)
            .width
    });
    cx.simulate_scale_factor_change(2.);
    draw(cx);
    cx.executor().advance_clock(RASTER_SETTLE);
    wait_for_thumbnail(&view, 0, cx).await;
    cx.read(|cx| {
        let state = view.read(cx).thumbnails.as_ref().expect("thumbnail list");
        assert!(state.visible.contains(&0));
        assert!(!state.images.contains_key(&90));
        let thumbnail = state.images.get(&0).expect("thumbnail entry");
        assert_eq!(thumbnail.raster_size.0, 512);
        let image = thumbnail.image.as_ref().expect("thumbnail bitmap");
        assert!(image.size(0).width > original_width);
    });

    let handle = cx.read(|cx| {
        let viewport = view.read(cx).scroll.viewport_bounds();
        point(viewport.left() - px(3.), viewport.top() + px(120.))
    });
    cx.simulate_mouse_down(handle, MouseButton::Left, gpui::Modifiers::none());
    for offset in [20., 100.] {
        cx.simulate_mouse_move(
            handle + point(px(offset), Pixels::ZERO),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        draw(cx);
    }
    cx.simulate_mouse_up(
        handle + point(px(100.), Pixels::ZERO),
        MouseButton::Left,
        gpui::Modifiers::none(),
    );
    cx.read(|cx| {
        let view = view.read(cx);
        assert!(view.sidebar_width > DEFAULT_SIDEBAR_WIDTH);
        assert_eq!(
            view.serialized_state().sidebar_width,
            Some(view.sidebar_width.into()),
        );
    });
    draw(cx);
    cx.executor().advance_clock(RASTER_SETTLE);

    cx.read(|cx| {
        let state = view.read(cx).thumbnails.as_ref().expect("thumbnail list");
        state.list.scroll_to(gpui::ListOffset {
            item_ix: 90,
            offset_in_item: px(0.),
        });
    });
    wait_for_thumbnail(&view, 90, cx).await;
    cx.read(|cx| {
        let state = view.read(cx).thumbnails.as_ref().expect("thumbnail list");
        assert!(state.visible.contains(&90));
        assert!(!state.images.contains_key(&0));
        assert!(
            state
                .images
                .keys()
                .all(|index| state.wanted_pages().contains(index))
        );
    });

    view.update_in(cx, |view, window, cx| {
        view.show_sidebar_tab(SidebarTab::Outline, window, cx);
    });
    cx.read(|cx| {
        let state = view.read(cx).thumbnails.as_ref().expect("thumbnail list");
        assert!(state.images.is_empty());
        assert!(state.wanted_pages().is_empty());
    });
}

async fn wait_for_thumbnail(view: &Entity<PdfView>, page: usize, cx: &mut VisualTestContext) {
    let worker = kkpdf_zed::PdfWorker::global().expect("Pdfium worker");
    let document = cx.read(|cx| view.read(cx).pdf_item.read(cx).document().id);
    for _ in 0..20 {
        draw(cx);
        if cx.read(|cx| {
            view.read(cx).thumbnails.as_ref().is_some_and(|state| {
                state.images.get(&page).is_some_and(|entry| {
                    entry.image.is_some() && Some(entry.raster_size) == state.requested_size
                })
            })
        }) {
            return;
        }

        // A control job waits behind any thumbnail request already in the worker's queue.
        let (sender, receiver) = futures::channel::oneshot::channel();
        worker.links(document, 0, move |result| drop(sender.send(result)));
        receiver
            .await
            .expect("worker reply")
            .expect("PDF page links");
    }
    panic!("thumbnail for page {page} was never rendered");
}
