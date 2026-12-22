# tylina-bridge

UI-agnostic Rust bridge for native WYSIWYG [Typst](https://typst.app/) editing, currently backed by [`tylina-tinymist --serve`](https://tylina.github.io/).

Built to be shared across native Rust editors with zero UI-framework dependencies — currently powering native Typst WYSIWYG views in forks of:

- **[Winc](https://github.com/witheredAd/Winc)** (`cpui-render`, CPU pixel blitter — straight RGBA8, WYSIWYG / Split / Source + focusless inline source lens)
- **[Stencil Tern](https://github.com/witheredAd/tern)** (`stencil-ui` / `stencil-gfx`, GPU compositor — premultiplied RGBA8, WYSIWYG / Source)

## Features

- **Zero UI dependencies**: only depends on `png` and `serde_json`, `#![forbid(unsafe_code)]`.
- **Pluggable backend trait (`TypstEngine`)**: ships with `SidecarEngine` (`tylina-tinymist --serve`), designed so an in-process Rust `typst` / `tinymist` backend or remote daemon can be swapped in without changing editor UI code.
- **Dual pixel formats**: `PixelFormat::StraightRgba8` (for CPU blitters like `cpui-render`) and `PixelFormat::PremulRgba8` (for GPU compositors like `stencil-gfx`).
- **Normalized top-left geometry**: converts `tylina-tinymist`'s bottom-aligned coordinates into standard top-left Typst-point rectangles for carets, selection boxes, IME preedit boxes, and active element bounding boxes.
- **Canonical-source editing primitives**:
  - `splice_preedit`: transient CJK/IME composition preview without mutating the canonical document or undo stack.
  - `smart_newline`: context-aware Typst paragraph, list, math, and code newlines.
  - `find_source_lens`: 0 ms pure-Rust lexical scanner locating inline math (`$...$`), block math (`$ ... $`), inline raw (`` `...` ``), fenced code blocks (```` ```...``` ````), and top-level `#let`/`#set`/`#show`/`#import` directives — even while typing unclosed delimiters.
- **Coalescing worker loop**: collapses rapid typing/IME bursts so only the latest revision compiles and rasterizes.

## Quick Start

Add `tylina-bridge` to your `Cargo.toml`:

```toml
[dependencies]
tylina-bridge = { git = "https://github.com/witheredAd/tylina-bridge", branch = "main" }
```

Spawn the background engine with your editor's event-loop wakeup closure:

```rust
use std::path::Path;
use tylina_bridge::{EngineCmd, PixelFormat, SidecarEngine, TypstEngine, WorkspaceSnapshot};

let engine = SidecarEngine::spawn(|| {
    // Wake your UI event loop to call `engine.try_recv()`.
});

let workspace = WorkspaceSnapshot::from_path(
    Some(Path::new("/path/to/doc.typ")),
    1,
    "= Hello Typst\n\n$E = m c^2$\n".into(),
);

engine.send(EngineCmd::Compile {
    generation: 1,
    workspace,
    render_pages: vec![0],
    ppi: 144.0,
    pixel_format: PixelFormat::StraightRgba8,
    caret_offset: 2,
    selection: None,
    preedit_range: None,
    lens_range: None,
});
```

## Runtime Prerequisite (`tylina-tinymist`)

`SidecarEngine` communicates with an external `tylina-tinymist --serve` binary (not bundled in this repository). `find_sidecar_binary()` searches, in order:

1. `TYLINA_BRIDGE_SIDECAR` (and legacy aliases `TYPST_WYSIWYG_SIDECAR`, `TERN_TYLINA_SIDECAR`, `WINC_TYLINA_SIDECAR`)
2. Alongside the host executable (`tylina-tinymist`, `../Resources/tylina-tinymist`, `../Resources/runtime/tylina-tinymist`)
3. macOS `/Applications/Tylina.app/Contents/Resources/runtime/tylina-tinymist`
4. `~/.local/share/{tern,winc}/tylina-tinymist` and `~/.local/bin/tylina-tinymist`
5. `PATH`

## Screenshots

### Winc (`cpui-render` — WYSIWYG + Focusless Inline Source Lens)

![Winc Typst WYSIWYG](docs/screenshots/winc-typst-wysiwyg.png)

### Stencil Tern (`stencil-gfx` — GPU WYSIWYG)

![Tern Typst WYSIWYG](docs/screenshots/tern-typst-wysiwyg.png)

## Acknowledgments & Architecture Credits

- **[Tylina](https://tylina.github.io/)**: This crate is heavily inspired by Tylina's WYSIWYG Typst architecture and currently drives Tylina's `tylina-tinymist --serve` JSON-RPC protocol for layout queries, hit-testing, visual navigation, and source commands.
- **[tinymist](https://github.com/Myriad-Dreamin/tinymist)** & **[Typst](https://github.com/typst/typst)**: Underlying compiler and incremental document infrastructure.

## License

Dual-licensed under MIT or Apache-2.0. The external `tylina-tinymist` runtime is not included and remains subject to its own license.
