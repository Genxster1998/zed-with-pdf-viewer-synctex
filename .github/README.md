# Zed with PDF Viewer (SyncTeX)

[Zed](https://zed.dev), the fast collaborative code editor, with a built-in PDF viewer and SyncTeX for LaTeX: jump from a line of LaTeX to the place it appears in the PDF, and from the PDF back to the line.

This fork builds on [Zed with PDF Viewer](https://github.com/TendonT52/zed-with-pdf-viewer) by TendonT52 and adds SyncTeX, LaTeX build and preview controls, and a project-wide LaTeX outline.

> This is an unofficial community fork.
> It is not affiliated with or endorsed by Zed Industries, or by the maintainer of Zed with PDF Viewer.
> For anything not related to PDFs, use [zed-industries/zed](https://github.com/zed-industries/zed).

## SyncTeX

- **PDF to LaTeX:** Cmd-click (Ctrl-click on Linux and Windows) a line in a PDF tab, and Zed opens the LaTeX file at that line, in a pane other than the PDF's.
- **LaTeX to PDF:** press Cmd + Alt + J (Ctrl + Alt + J on Linux and Windows) in a LaTeX file, or run `pdf viewer: show in pdf` from the command palette.
  The PDF tab scrolls to the line under the cursor and highlights it for two seconds, without taking keyboard focus; if the PDF isn't open yet, it opens beside the editor.
- **Follow the cursor:** open the PDF beside a LaTeX editor and run `pdf viewer: toggle follow cursor`. With the editor active, the visible PDF follows source line changes after a short pause. The toggle is off by default and applies to the current workspace session.
- Documents split into several files with `\input` or `\include` work: the PDF is looked up among the PDFs open in Zed, the PDF named after the file, and the PDFs with SyncTeX data in the file's folder and its parent folders up to the project root.
- Remote projects over SSH, WSL and containers work too: `synctex` then runs on the remote machine, through your login shell there, so a TeX distribution installed in your home directory is found.

You need:

- the `synctex` command, which comes with TeX Live, MacTeX and MiKTeX, on the machine that has the files;
- a PDF built with SyncTeX data, such as `latexmk -pdf -synctex=1`.
  The default build command of the [LaTeX extension](https://zed.dev/extensions/latex) does this.

Cmd + Alt + J is the forward-search key of LaTeX Workshop in VS Code.
In LaTeX files it replaces Zed's own use of the key, toggling the workspace sidebar, which keeps working everywhere else.
To use another key, bind `pdf_viewer::ShowInPdf` in your keymap (`zed: open keymap file`):

```json
[
  {
    "context": "Editor && extension == tex",
    "bindings": {
      "ctrl-cmd-j": "pdf_viewer::ShowInPdf"
    }
  }
]
```

### Forward search from texlab

The fork's CLI accepts `zed --forward-search "chapter.tex:42"`. Pass `--pdf "build/book.pdf"` to select a specific output file. Pass `--right` to reuse or create a split immediately to the right of the source pane. Paths refer to files on the machine running the CLI, and line numbers start at 1.

Merge this into your Zed settings to use the built-in viewer for texlab forward search.

```json
{
  "lsp": {
    "texlab": {
      "settings": {
        "texlab": {
          "forwardSearch": {
            "executable": "/absolute/path/to/the/fork/cli",
            "args": ["--forward-search", "%f:%l", "--pdf", "%p", "--right"]
          }
        }
      }
    }
  }
}
```

Use the fork's `zed` CLI if it is on your PATH. The CI artifacts include `zed-cli` beside the Linux app binary and `Zed Dev.app/Contents/MacOS/cli` on macOS. The LaTeX extension honors explicit forward-search settings. To have texlab build on save and jump after each successful build, set both `build.onSave` and `build.forwardSearchAfter` to `true` in the same `texlab` object. [LaTeX extension preview settings](https://github.com/rzukic/zed-latex/wiki/Preview) · [texlab configuration](https://github.com/latex-lsp/texlab/wiki/Configuration)

### Build with Tectonic

From the directory containing the root `main.tex`, run:

```sh
tectonic --synctex --keep-logs main.tex
```

Tectonic writes `main.pdf`, `main.synctex.gz`, and `main.log` beside the source. Its first build may download packages. Subsequent builds reuse the cached files. Install the separate `synctex` command for source-to-PDF and PDF-to-source jumps.

To run the same command from Zed, open that directory as a project and put this task in `.zed/tasks.json`:

```json
[
  {
    "label": "Build with Tectonic",
    "command": "tectonic",
    "args": ["--synctex", "--keep-logs", "main.tex"],
    "cwd": "$ZED_WORKTREE_ROOT",
    "tags": ["latex-build"]
  }
]
```

Select **Build with Tectonic** from the task picker or **Build LaTeX** in the editor tab bar. Open **Preview PDF** once to show the result in a split. Later builds refresh the preview in place. If your root file has a different name, update the task argument.

### Editor controls

- Quick actions are next to the pane buttons, under **Quick Actions** in narrow panes. The idle editor toolbar is hidden by default. Set `"toolbar": { "breadcrumbs": true }` to show breadcrumbs.
- The Markdown preview button opens to the right. Alt-click opens the preview as a tab in the same pane.
- In a `.tex` editor, **Build LaTeX** runs a named recipe tagged `latex-build`. Install the LaTeX extension or define one in the project's tasks. **Preview PDF** opens the compiled PDF next to the editor. It looks for the PDF beside the root file. Use texlab forward search for custom output paths.
- **LaTeX Outline** in the left dock shows section headings across literal `\input`, `\include`, and `\subfile` paths. Open the root document or put a directive like `% !TeX root = ../main.tex` at the top of a chapter file. Click a heading to edit its source.
- **Hide All Docks** in the status bar hides the docks. Click it again to restore the previous layout.

## Features of the PDF viewer

- Opens `.pdf` files from the project panel, the file finder, or the command line like any other file.
- Works in remote projects over SSH, WSL and containers: PDFs on the remote machine open, live reload and come back after a restart like local ones.
- Continuous scrolling with sharp text at any zoom level, including Retina displays.
- Zoom with Cmd + scroll, trackpad pinch, or the toolbar, from 10% to 1600%, anchored at the cursor.
- Fit width, fit page, and actual size modes.
- Page navigation: previous and next page buttons, arrow keys, Page Up and Page Down, Space, and jumping to a typed page number (Ctrl+G).
- Document search with previous and next match navigation.
- Text selection across pages, double-click word selection, copy, and select all.
- The leftmost button in the PDF toolbar opens the sidebar for the document outline, page thumbnails, and annotations. Drag its right edge to resize it, or double-click the edge to reset the width. Thumbnails adapt to the sidebar width and display scale.
- Live reload: when the PDF changes on disk, for example after LaTeX or Typst recompiles it, the view updates in place and keeps your position.
  You can also run `pdf viewer: reload` from the command palette.
- Drag to pan, split panes, and session restore of the page and zoom you were at.
- Hover over an internal link, such as a LaTeX equation reference, to preview its destination. Click to jump there, and use Go Back (Ctrl + - on macOS) to return. Web links open in your browser.
- Pages always show the document's original colors.

### Customize link previews

Run **PDF Viewer: Open Settings** from the command palette to open `pdf_viewer.json` in the Zed configuration directory.

```json
{
  "hover_preview": {
    "enabled": true,
    "width": 520,
    "height": 300
  }
}
```

The default preview is 360 × 184 logical pixels. Width is limited to 160–768 and height to 96–512. The preview shrinks to fit the window and destination page. Set `enabled` to `false` to turn off hover previews. Changes take effect when you save the file.

The preview follows the destination stored in the PDF. In LaTeX, add `\usepackage[all]{hypcap}` after `hyperref` to move figure and table links to the start of the float.

## Install on macOS

1. Download the DMG for your Mac from the [latest release](https://github.com/HomoY/zed-with-pdf-viewer-synctex/releases/latest): `aarch64` for Apple Silicon, `x86_64` for Intel.
2. Open the DMG and drag **Zed Dev** into Applications.
3. The app is not notarized by Apple, so on first launch macOS says it "could not verify" the app.
   Click **Done** (not Move to Trash), then either:
   - open System Settings, Privacy & Security, scroll down and click **Open Anyway**, or
   - run this once in Terminal:

     ```bash
     xattr -dr com.apple.quarantine "/Applications/Zed Dev.app"
     ```

     If it prints "Operation not permitted", macOS is asking for permission to modify apps: allow your terminal under System Settings, Privacy & Security, App Management (or accept the prompt), then run it again.

The app installs next to the official Zed and Zed with PDF Viewer, and doesn't replace them.
Remote projects over SSH, WSL and containers work as in official Zed: the app installs the official Zed remote server of the same release on the remote machine.
All of them share your settings, keymaps, themes and extensions in `~/.config/zed`.
This app and Zed with PDF Viewer also share their open projects and session, so don't run both at once.
It does not auto-update itself; new versions appear on the releases page.

## Keyboard shortcuts

| Action | macOS | Linux and Windows |
| --- | --- | --- |
| Jump from the PDF to the LaTeX source | Cmd + click | Ctrl + click |
| Jump from a LaTeX file to the PDF | Cmd + Alt + J | Ctrl + Alt + J |
| Back and forward after following a link | Ctrl + - and Ctrl + Shift + - | Ctrl + Alt + - and Ctrl + Alt + Shift + - on Linux, Alt + Left and Alt + Right on Windows |
| Zoom in and out | Cmd + = and Cmd + - | Ctrl + = and Ctrl + - |
| Fit width | Cmd + 0 | Ctrl + 0 |
| Actual size | Cmd + 1 | Ctrl + 1 |
| Fit page | Cmd + Shift + 0 | Ctrl + Shift + 0 |
| Previous and next page | Left and Right | Left and Right |
| First and last page | Home and End, Cmd + Up and Cmd + Down | Home and End, Ctrl + Home and Ctrl + End |
| Go to page | Ctrl + G | Ctrl + G |
| Scroll | Up, Down, Page Up, Page Down, Space, Shift + Space | Same |
| Find in the PDF | Cmd + F | Ctrl + F |
| Next or previous match in the search field | Enter or Shift + Enter | Same |
| Close the search field | Escape | Escape |
| Toggle the PDF sidebar | Cmd + Shift + O | Ctrl + Shift + O |
| Copy selected text | Cmd + C | Ctrl + C |
| Select all PDF text | Cmd + A | Ctrl + A |

All actions are also in the command palette under `pdf viewer:`.

## Build from source

You need Rust (the version in `rust-toolchain.toml` is installed automatically by rustup), CMake, and on macOS the Xcode command line tools.

```bash
git clone --branch pdf-viewer https://github.com/HomoY/zed-with-pdf-viewer-synctex.git
cd zed-with-pdf-viewer-synctex
script/pdf-viewer/fetch-pdfium
cargo run --features gpui_platform/runtime_shaders
```

`fetch-pdfium` downloads a checksum-verified Pdfium library into `~/.local/share/kkpdf-zed/lib`.
`runtime_shaders` is only needed when full Xcode with its Metal compiler is not installed.

To build the macOS app and DMG yourself, run `script/pdf-viewer/bundle-mac`.
The DMG is written to `target/pdf-viewer/`.

The [PDF viewer workflow](workflows/build-pdf-viewer.yml) builds and tests Linux x86_64 and macOS Apple Silicon and uploads both bundles as GitHub Actions artifacts.

## How it relates to Zed with PDF Viewer

The `pdf-viewer` branch is [TendonT52/zed-with-pdf-viewer](https://github.com/TendonT52/zed-with-pdf-viewer) plus the SyncTeX commits on top.
Releases are tagged after the release they are based on, for example `v1.24.2-pdf.4-synctex.1` for SyncTeX on top of Zed with PDF Viewer 1.24.2-pdf.4.
Moving to newer releases is done by hand, so a build can appear some time after the release it is based on.

The SyncTeX code lives in `crates/pdf_viewer/src/synctex.rs`, with small additions to `crates/pdf_viewer/src/pdf_view.rs`; see the SyncTeX section of [crates/pdf_viewer/ARCHITECTURE.md](../crates/pdf_viewer/ARCHITECTURE.md).

## Credits and license

- [Zed](https://github.com/zed-industries/zed) by Zed Industries, licensed under GPL-3.0-or-later (see `LICENSE-GPL`), which this fork is distributed under as well.
- [Zed with PDF Viewer](https://github.com/TendonT52/zed-with-pdf-viewer) by TendonT52, the PDF viewer this fork builds on, licensed under GPL-3.0-or-later.
- The PDF engine is a modified copy of [kkpdf-zed](https://github.com/kk376/kkpdf-zed) by Kushagra Kumar, licensed under Apache-2.0 or GPL-3.0-or-later.
  See [crates/kkpdf_zed/NOTICE.md](../crates/kkpdf_zed/NOTICE.md) for what changed.
- [Pdfium](https://pdfium.googlesource.com/pdfium/) by Google, licensed under BSD-3-Clause and Apache-2.0, via [pdfium-binaries](https://github.com/bblanchon/pdfium-binaries) and [pdfium-render](https://github.com/ajrcarey/pdfium-render).
- [SyncTeX](https://github.com/jlaurens/synctex) by Jérôme Laurens, whose `synctex` command does the source and PDF lookups.
