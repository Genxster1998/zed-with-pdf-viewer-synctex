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

use std::{path::Path, sync::Arc};

use futures::StreamExt as _;
use gpui::{App, Global, actions};
use serde::Deserialize;
use workspace::notifications::DetachAndPromptErr;

pub use layout::ZoomMode;
pub use pdf_item::{PdfItem, PdfItemEvent};
pub use pdf_view::*;
pub use synctex::{ShowInPdf, forward_search, open_pdf_on_right};
pub use toolbar::PdfViewToolbarControls;

actions!(
    pdf_viewer,
    [
        /// Open the PDF viewer's local settings file.
        OpenSettings,
    ]
);

const DEFAULT_SETTINGS: &str = r#"{
  "hover_preview": {
    "enabled": true,
    "width": 360,
    "height": 184
  }
}
"#;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PdfViewerConfig {
    hover_preview: HoverPreviewSettings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct HoverPreviewSettings {
    enabled: bool,
    width: u32,
    height: u32,
}

impl Default for HoverPreviewSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            width: 360,
            height: 184,
        }
    }
}

impl Global for HoverPreviewSettings {}

impl HoverPreviewSettings {
    fn from_json(contents: &str) -> anyhow::Result<Self> {
        if contents.trim().is_empty() {
            return Ok(Self::default());
        }
        let PdfViewerConfig { mut hover_preview } = settings::parse_json_with_comments(contents)?;
        hover_preview.width = hover_preview.width.clamp(160, 768);
        hover_preview.height = hover_preview.height.clamp(96, 512);
        Ok(hover_preview)
    }

    fn get(cx: &App) -> Self {
        cx.try_global::<Self>().copied().unwrap_or_default()
    }
}

pub fn init(cx: &mut App) {
    workspace::register_project_item::<PdfView>(cx);
    workspace::register_serializable_item::<PdfView>(cx);
    cx.observe_new(|workspace: &mut workspace::Workspace, _, cx| {
        workspace.register_action(synctex::show_in_pdf);
        synctex::register_follow_cursor(workspace, cx);
    })
    .detach();
}

pub fn watch_settings(fs: Arc<dyn fs::Fs>, path: &'static Path, cx: &mut App) {
    let Some(directory) = path.parent() else {
        return;
    };
    cx.observe_new(move |workspace: &mut workspace::Workspace, _, _| {
        workspace.register_action(move |_, _: &OpenSettings, window, cx| {
            workspace::create_and_open_local_file(path, window, cx, || DEFAULT_SETTINGS.into())
                .detach_and_prompt_err(
                    "Could not open PDF viewer settings",
                    window,
                    cx,
                    |_, _, _| None,
                );
        });
    })
    .detach();

    let mut updates = settings::watch_config_dir(
        cx.background_executor(),
        fs,
        directory.to_path_buf(),
        std::iter::once(path.to_path_buf()).collect(),
    );
    cx.spawn(async move |cx| {
        while let Some(contents) = updates.next().await {
            match HoverPreviewSettings::from_json(&contents) {
                Ok(settings) => {
                    cx.update(|cx| {
                        if HoverPreviewSettings::get(cx) != settings {
                            cx.set_global(settings);
                            cx.refresh_windows();
                        }
                    });
                }
                Err(error) => {
                    log::error!("Could not load PDF viewer settings at {path:?}: {error:#}")
                }
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use fs::{FakeFs, Fs as _};
    use gpui::TestAppContext;

    use super::*;

    #[test]
    fn hover_preview_defaults_and_size_limits() -> anyhow::Result<()> {
        assert_eq!(
            HoverPreviewSettings::from_json(DEFAULT_SETTINGS)?,
            HoverPreviewSettings::default()
        );
        assert_eq!(
            HoverPreviewSettings::from_json(r#"{"hover_preview": {"enabled": false}}"#)?,
            HoverPreviewSettings {
                enabled: false,
                ..Default::default()
            }
        );
        assert_eq!(
            HoverPreviewSettings::from_json(r#"{"hover_preview": {"width": 9999, "height": 10}}"#)?,
            HoverPreviewSettings {
                enabled: true,
                width: 768,
                height: 96,
            }
        );
        Ok(())
    }

    #[gpui::test]
    async fn hover_preview_settings_reload_when_saved(cx: &mut TestAppContext) {
        let directory = Path::new("/config");
        let path = Path::new("/config/pdf_viewer.json");
        let fs = FakeFs::new(cx.executor());
        fs.create_dir(directory).await.expect("config directory");
        fs.insert_file(
            path,
            br#"{"hover_preview":{"width":520,"height":300}}"#.to_vec(),
        )
        .await;
        cx.update(|cx| watch_settings(fs.clone(), path, cx));
        cx.executor().run_until_parked();
        cx.read(|cx| assert_eq!(HoverPreviewSettings::get(cx).width, 520));

        fs.insert_file(path, br#"{"hover_preview":{"enabled":false}}"#.to_vec())
            .await;
        cx.executor().run_until_parked();
        cx.read(|cx| assert!(!HoverPreviewSettings::get(cx).enabled));

        fs.remove_file(path, Default::default())
            .await
            .expect("remove settings file");
        cx.executor().run_until_parked();
        cx.read(|cx| {
            assert_eq!(
                HoverPreviewSettings::get(cx),
                HoverPreviewSettings::default()
            )
        });
    }
}
