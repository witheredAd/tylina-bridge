//! `tylina-bridge` — UI-agnostic Rust bridge for native WYSIWYG Typst
//! compilation, rasterization, and source↔rendered mapping.
//!
//! Designed to be shared across native Rust editors (such as Stencil Tern on
//! `stencil-ui`/`stencil-gfx` and Winc on `cpui-render`) with zero UI
//! dependencies.
//!
//! - [`TypstEngine`] abstracts the compiler backend so editors can start with
//!   [`SidecarEngine`] (`tylina-tinymist --serve`, inspired by and powered by
//!   Tylina / tinymist) and later swap in an in-process Rust backend or remote
//!   daemon without changing any view code.
//! - [`splice_preedit`], [`smart_newline`], and [`find_source_lens`] provide
//!   canonical-source editing primitives (transient IME preedit, context-aware
//!   newlines, and 0 ms math/code/directive source-lens detection).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::{
    io::{BufRead, BufReader, Cursor, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
};

use serde_json::{Value, json};

/// Typst points per CSS inch (1 Typst pt = 1/72 in; 96 CSS px = 1 in).
pub const PT_PER_INCH: f32 = 72.0;

/// Pixel format requested for decoded page bitmaps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PixelFormat {
    /// Straight (unpremultiplied) RGBA8 — ideal for CPU blitters like `cpui-render`.
    #[default]
    StraightRgba8,
    /// Premultiplied RGBA8 — ideal for GPU compositors like `stencil-gfx`.
    PremulRgba8,
}

/// Snapshot of the document buffer sent to the Typst compiler.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    /// Workspace root directory used to resolve local imports and images.
    pub root_path: String,
    /// Canonical path of the main `.typ` document inside the workspace.
    pub main_file_path: String,
    /// Whether the compiler may read sibling assets/imports from disk.
    pub allow_workspace_disk: bool,
    /// Monotonic source revision counter.
    pub source_revision: usize,
    /// Live UTF-8 Typst source contents (may include transient IME preedit).
    pub contents: String,
}

impl WorkspaceSnapshot {
    /// Builds a compiler snapshot from an optional filesystem path and UTF-8 Typst source.
    pub fn from_path(path: Option<&Path>, source_revision: usize, contents: String) -> Self {
        if let Some(p) = path
            && p.is_absolute()
        {
            let root = p
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .map_or_else(|| "/".to_owned(), |d| d.to_string_lossy().into_owned());
            return Self {
                root_path: root,
                main_file_path: p.to_string_lossy().into_owned(),
                allow_workspace_disk: true,
                source_revision,
                contents,
            };
        }
        let name = path
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or("document.typ");
        Self {
            root_path: "/workspace".to_owned(),
            main_file_path: format!("/workspace/{name}"),
            allow_workspace_disk: false,
            source_revision,
            contents,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "rootPath": self.root_path,
            "mainFilePath": self.main_file_path,
            "allowWorkspaceDisk": self.allow_workspace_disk,
            "sourceRevision": self.source_revision,
            "files": [{
                "path": self.main_file_path,
                "contents": self.contents,
            }],
            "resources": [],
        })
    }
}

/// Result of splicing transient IME preedit text into canonical Typst source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreeditSnapshot {
    /// Transient Typst source string with preedit inserted (never written to the document).
    pub contents: String,
    /// UTF-8 byte offset of the caret inside `contents`.
    pub caret_offset: usize,
    /// UTF-8 byte range of the marked preedit span inside `contents`.
    pub preedit_range: (usize, usize),
}

/// Splices transient IME preedit text into `source` replacing `sel_start..sel_end`
/// without mutating the canonical document.
pub fn splice_preedit(
    source: &str,
    sel_start: usize,
    sel_end: usize,
    preedit: &str,
    preedit_cursor: Option<(usize, usize)>,
) -> PreeditSnapshot {
    let from = floor_char_boundary(source, sel_start.min(source.len()));
    let to = floor_char_boundary(source, sel_end.min(source.len())).max(from);
    let mut contents = String::with_capacity(source.len() + preedit.len());
    contents.push_str(&source[..from]);
    contents.push_str(preedit);
    contents.push_str(&source[to..]);
    let pre_end = from + preedit.len();
    let caret_in_pre = preedit_cursor.map_or(preedit.len(), |(_, end)| {
        floor_char_boundary(preedit, end.min(preedit.len()))
    });
    PreeditSnapshot {
        contents,
        caret_offset: from + caret_in_pre,
        preedit_range: (from, pre_end),
    }
}

/// Context-aware newline insertion for WYSIWYG Typst typing:
/// - On a bullet/numbered list item (`- `, `+ `), continues the list.
/// - Inside math (`$...$`), code (`#...`), raw fences, or comments (`//`), inserts `\n`.
/// - On headings or normal prose paragraphs, inserts `\n\n` so Typst starts a new paragraph.
pub fn smart_newline(line_before_caret: &str, full_line: &str) -> String {
    let trimmed_start = line_before_caret.trim_start();
    let indent_len = line_before_caret.len() - trimmed_start.len();
    let indent = &line_before_caret[..indent_len];

    if trimmed_start.starts_with("- ") {
        return format!("\n{indent}- ");
    }
    if trimmed_start.starts_with("+ ") {
        return format!("\n{indent}+ ");
    }
    let dollar_count = line_before_caret.bytes().filter(|&b| b == b'$').count();
    if dollar_count % 2 == 1
        || trimmed_start.starts_with('#')
        || trimmed_start.starts_with("```")
        || trimmed_start.starts_with("//")
    {
        return "\n".to_owned();
    }
    if full_line.trim().is_empty() {
        return "\n".to_owned();
    }
    "\n\n".to_owned()
}

/// Semantic kind of a Typst source region displayed in an inline source lens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceLensKind {
    /// Inline math equation (`$E = mc^2$`).
    InlineMath,
    /// Display / block math equation (`$ integral ... $`).
    BlockMath,
    /// Inline raw / code span (`` `code` ``).
    InlineRaw,
    /// Fenced raw / code block (```` ```lang ... ``` ````).
    FencedRaw,
    /// Top-level Typst directive (`#let`, `#set`, `#show`, `#import`).
    Directive,
}

impl SourceLensKind {
    /// Short human-readable badge label for the source lens.
    pub const fn label(self) -> &'static str {
        match self {
            Self::InlineMath | Self::BlockMath => "Math",
            Self::InlineRaw | Self::FencedRaw => "Code",
            Self::Directive => "Typst",
        }
    }

    /// Whether this span is naturally block-level (multi-line or standalone).
    pub const fn is_block(self) -> bool {
        matches!(self, Self::BlockMath | Self::FencedRaw | Self::Directive)
    }
}

/// Active Typst source span around the caret for a focusless inline source lens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceLensSpan {
    /// Semantic kind of the span.
    pub kind: SourceLensKind,
    /// Full UTF-8 byte range of the span (including delimiters such as `$` or `` ` ``).
    pub range: (usize, usize),
    /// Whether the span has a matching closing delimiter (`false` while typing an unclosed `$`/` ``` `).
    pub closed: bool,
}

/// Locates the Typst math, raw/code, or `#`-directive span enclosing `caret_byte`.
///
/// Runs in pure Rust (0 ms, works even when the buffer has temporary syntax errors
/// such as an unclosed `$` or ```` ``` ```` while the user is actively typing).
pub fn find_source_lens(source: &str, caret_byte: usize) -> Option<SourceLensSpan> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let caret = floor_char_boundary(source, caret_byte.min(len));

    let mut i = 0;
    while i < len {
        // Line comment `// ... \n`
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment `/* ... */`
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1usize;
            while i + 1 < len && depth > 0 {
                if bytes[i] == b'/' && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Escaped character in markup (`\$`, `` \` ``, `\\`)
        if bytes[i] == b'\\' && i + 1 < len {
            i += 2;
            continue;
        }
        // Raw span or fenced raw block (`` `...` `` or ```` ```...``` ````)
        if bytes[i] == b'`' {
            let start = i;
            let mut ticks = 0usize;
            while i < len && bytes[i] == b'`' {
                ticks += 1;
                i += 1;
            }
            // Empty `` in Typst is a complete empty raw literal (`ticks == 2`), not an opener.
            if ticks == 2 {
                continue;
            }
            let is_fenced = ticks >= 3;
            let mut close_end = None;
            while i < len {
                if bytes[i] == b'`' {
                    let mut run = 0usize;
                    while i < len && bytes[i] == b'`' {
                        run += 1;
                        i += 1;
                    }
                    if (!is_fenced && run == ticks) || (is_fenced && run >= ticks) {
                        close_end = Some(i);
                        break;
                    }
                } else if !is_fenced && bytes[i] == b'\n' {
                    // Single-backtick inline raw never spans across a blank line; stop at newline if unclosed.
                    break;
                } else {
                    i += 1;
                }
            }
            let (end, closed) = match close_end {
                Some(e) => (e, true),
                None => (i, false),
            };
            let hit = if is_fenced {
                caret >= start && if closed { caret < end } else { caret <= end }
            } else {
                caret > start && if closed { caret < end } else { caret <= end }
            };
            if hit {
                return Some(SourceLensSpan {
                    kind: if is_fenced {
                        SourceLensKind::FencedRaw
                    } else {
                        SourceLensKind::InlineRaw
                    },
                    range: (start, end),
                    closed,
                });
            }
            continue;
        }
        // Math equation (`$...$` inline or `$ ... $` block)
        if bytes[i] == b'$' {
            let start = i;
            i += 1;
            let mut close_end = None;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                } else if bytes[i] == b'"' {
                    // String literal inside math (`$ "中文" $`).
                    i += 1;
                    while i < len {
                        if bytes[i] == b'\\' && i + 1 < len {
                            i += 2;
                        } else if bytes[i] == b'"' {
                            i += 1;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                } else if bytes[i] == b'$' {
                    i += 1;
                    close_end = Some(i);
                    break;
                } else {
                    i += 1;
                }
            }
            let (end, closed) = match close_end {
                Some(e) => (e, true),
                None => {
                    // Unclosed `$`: bound at the next blank line so typing a new equation
                    // doesn't swallow the entire rest of the document.
                    let rest = &source[start + 1..];
                    let limit = rest.find("\n\n").map_or(len, |rel| start + 1 + rel);
                    i = limit;
                    (limit, false)
                }
            };
            let inner = if closed && end >= start + 2 {
                &source[start + 1..end - 1]
            } else {
                &source[start + 1..end]
            };
            let is_block = inner.contains('\n')
                || (inner.starts_with(char::is_whitespace)
                    && (inner.ends_with(char::is_whitespace) || !closed));
            let hit = if is_block {
                caret >= start && if closed { caret < end } else { caret <= end }
            } else {
                caret > start && if closed { caret < end } else { caret <= end }
            };
            if hit {
                return Some(SourceLensSpan {
                    kind: if is_block {
                        SourceLensKind::BlockMath
                    } else {
                        SourceLensKind::InlineMath
                    },
                    range: (start, end),
                    closed,
                });
            }
            continue;
        }
        i += 1;
    }

    // Fallback: top-level Typst directives (`#let`, `#set`, `#show`, `#import`) on the caret's line
    // produce invisible output, so showing them in the lens keeps editing visible.
    let line_start = source[..caret].rfind('\n').map_or(0, |p| p + 1);
    let line_end = source[caret..].find('\n').map_or(len, |rel| caret + rel);
    let line = &source[line_start..line_end];
    let trimmed = line.trim_start();
    if trimmed.starts_with("#let ")
        || trimmed.starts_with("#set ")
        || trimmed.starts_with("#show ")
        || trimmed.starts_with("#import ")
    {
        return Some(SourceLensSpan {
            kind: SourceLensKind::Directive,
            range: (line_start, line_end),
            closed: true,
        });
    }

    None
}

/// Dimensions of a compiled Typst page in Typst points (72 pt = 1 in).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageMetrics {
    /// 0-based page index.
    pub page_index: usize,
    /// Page width in Typst points.
    pub width_pt: f32,
    /// Page height in Typst points.
    pub height_pt: f32,
}

/// A rendered caret anchor on a compiled Typst page (Typst points).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CaretPosition {
    /// 0-based page index.
    pub page_index: usize,
    /// Caret X coordinate from page left edge (Typst points).
    pub x_pt: f32,
    /// Caret top Y coordinate from page top edge (Typst points).
    pub y_pt: f32,
    /// Caret line height (Typst points).
    pub height_pt: f32,
}

/// A selection or preedit highlight rectangle on a compiled Typst page (Typst points).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SelectionBox {
    /// 0-based page index.
    pub page_index: usize,
    /// Box left edge (Typst points).
    pub x_pt: f32,
    /// Box top edge (Typst points).
    pub y_pt: f32,
    /// Box width (Typst points).
    pub width_pt: f32,
    /// Box height (Typst points).
    pub height_pt: f32,
}

/// Direction for visual caret navigation across rendered lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavDirection {
    /// Move left.
    Left,
    /// Move right.
    Right,
    /// Move up one visual line.
    Up,
    /// Move down one visual line.
    Down,
}

impl NavDirection {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Up => "up",
            Self::Down => "down",
        }
    }
}

/// Granularity for visual caret navigation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavGranularity {
    /// Single character step.
    Character,
    /// Rendered visual line step.
    VisualLine,
    /// Document boundary.
    Document,
}

impl NavGranularity {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Character => "character",
            Self::VisualLine => "visualLine",
            Self::Document => "document",
        }
    }
}

/// Semantic Typst formatting command executed via `prepareSourceCommand`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypstCommand {
    /// Toggle `*strong*` formatting.
    ToggleStrong,
    /// Toggle `_emphasis_` formatting.
    ToggleEmphasis,
    /// Toggle `#strike[...]` formatting.
    ToggleStrikethrough,
    /// Toggle `` `raw` `` formatting.
    ToggleRaw,
    /// Indent a list item.
    IndentList,
    /// Outdent a list item.
    OutdentList,
    /// Continue list item on Enter.
    ContinueList,
}

impl TypstCommand {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ToggleStrong => "toggleStrong",
            Self::ToggleEmphasis => "toggleEmphasis",
            Self::ToggleStrikethrough => "toggleStrikethrough",
            Self::ToggleRaw => "toggleRaw",
            Self::IndentList => "indentList",
            Self::OutdentList => "outdentList",
            Self::ContinueList => "continueList",
        }
    }
}

/// One source replacement emitted by a [`TypstCommand`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceEdit {
    /// Start UTF-8 byte offset in the source document.
    pub start: usize,
    /// End UTF-8 byte offset in the source document.
    pub end: usize,
    /// Replacement text.
    pub replacement: String,
}

/// Decoded RGBA8 bitmap for a rendered Typst page.
#[derive(Clone, Debug)]
pub struct DecodedPageBitmap {
    /// Compile generation this bitmap belongs to.
    pub generation: u64,
    /// 0-based page index.
    pub page_index: usize,
    /// PPI at which this bitmap was rasterized.
    pub ppi: f64,
    /// Pixel width.
    pub width: u32,
    /// Pixel height.
    pub height: u32,
    /// Pixel format of `bytes`.
    pub format: PixelFormat,
    /// RGBA8 pixels (`width * height * 4` bytes).
    pub bytes: Vec<u8>,
}

/// Requests sent from a UI view to the background Typst engine.
#[derive(Clone, Debug)]
pub enum EngineCmd {
    /// Compile the document, query caret/selection geometry, and render requested pages.
    Compile {
        /// Monotonic request generation.
        generation: u64,
        /// Workspace snapshot to compile.
        workspace: WorkspaceSnapshot,
        /// Page indices to rasterize immediately (visible pages first).
        render_pages: Vec<usize>,
        /// Target rasterization PPI (72 * DPR * zoom).
        ppi: f64,
        /// Requested output pixel format.
        pixel_format: PixelFormat,
        /// UTF-8 byte offset of the primary caret in `workspace.contents`.
        caret_offset: usize,
        /// Optional non-empty selection byte range in `workspace.contents`.
        selection: Option<(usize, usize)>,
        /// Optional transient IME preedit byte range in `workspace.contents`.
        preedit_range: Option<(usize, usize)>,
        /// Optional active source-lens byte range to resolve rendered bounding boxes for.
        lens_range: Option<(usize, usize)>,
    },
    /// Rasterize additional pages for the already-compiled generation (e.g. on scroll or zoom).
    RenderPages {
        /// Generation to tag results with.
        generation: u64,
        /// Workspace snapshot.
        workspace: WorkspaceSnapshot,
        /// Page indices to rasterize.
        pages: Vec<usize>,
        /// Target rasterization PPI.
        ppi: f64,
        /// Requested output pixel format.
        pixel_format: PixelFormat,
    },
    /// Query caret and selection geometry without re-rasterizing pages.
    QueryCaret {
        /// Generation counter.
        generation: u64,
        /// Workspace snapshot.
        workspace: WorkspaceSnapshot,
        /// UTF-8 byte offset of the caret.
        offset: usize,
        /// Optional non-empty selection range.
        selection: Option<(usize, usize)>,
        /// Optional preedit range.
        preedit_range: Option<(usize, usize)>,
        /// Optional active source-lens byte range to resolve rendered bounding boxes for.
        lens_range: Option<(usize, usize)>,
    },
    /// Resolve a pointer hit on a rendered page back to a UTF-8 source byte offset.
    HitTest {
        /// Sequence number to correlate replies.
        seq: u64,
        /// Workspace snapshot.
        workspace: WorkspaceSnapshot,
        /// 0-based page index hit.
        page_index: usize,
        /// X coordinate in Typst points.
        x_pt: f64,
        /// Y coordinate in Typst points.
        y_pt: f64,
        /// Whether this hit is part of a drag selection.
        drag: bool,
        /// Number of pointer clicks (1 = caret, 2 = word).
        clicks: u32,
        /// Whether Shift was held to extend the selection.
        extend: bool,
    },
    /// Navigate visually across rendered lines.
    VisualNav {
        /// Sequence number.
        seq: u64,
        /// Workspace snapshot.
        workspace: WorkspaceSnapshot,
        /// Current UTF-8 byte offset.
        offset: usize,
        /// Direction to move.
        direction: NavDirection,
        /// Step granularity.
        granularity: NavGranularity,
        /// Current rendered caret geometry, if known.
        origin: Option<CaretPosition>,
        /// Sticky X coordinate (Typst points) across vertical line moves.
        preferred_x: Option<f64>,
        /// Whether to extend the selection.
        extend: bool,
    },
    /// Plan a semantic source command (`*bold*`, `_italic_`, etc.).
    RunCommand {
        /// Sequence number.
        seq: u64,
        /// Workspace snapshot (also carries source).
        workspace: WorkspaceSnapshot,
        /// Selection start byte offset.
        start_offset: usize,
        /// Selection end byte offset.
        end_offset: usize,
        /// Semantic command to plan.
        command: TypstCommand,
    },
    /// Shut down the background worker and child process.
    Shutdown,
}

/// Asynchronous results delivered from the compiler engine back to the UI.
#[derive(Debug)]
pub enum EngineEvent {
    /// Page metrics and caret/selection geometry for a compiled generation.
    LayoutReady {
        /// Compile generation.
        generation: u64,
        /// Compiled page dimensions.
        pages: Vec<PageMetrics>,
        /// Primary caret position on a rendered page.
        caret: Option<CaretPosition>,
        /// Selection highlight boxes.
        selection_boxes: Vec<SelectionBox>,
        /// IME preedit underline boxes.
        preedit_boxes: Vec<SelectionBox>,
        /// Rendered bounding boxes of the active source-lens span (math/code).
        lens_boxes: Vec<SelectionBox>,
    },
    /// Updated caret/selection geometry without recompiling pages.
    CaretReady {
        /// Query generation.
        generation: u64,
        /// Caret position.
        caret: Option<CaretPosition>,
        /// Selection highlight boxes.
        selection_boxes: Vec<SelectionBox>,
        /// IME preedit underline boxes.
        preedit_boxes: Vec<SelectionBox>,
        /// Rendered bounding boxes of the active source-lens span (math/code).
        lens_boxes: Vec<SelectionBox>,
    },
    /// Decoded RGBA bitmap for one page.
    PageBitmap(DecodedPageBitmap),
    /// Pointer hit-test resolved to a source offset.
    HitResolved {
        /// Sequence number.
        seq: u64,
        /// Resolved UTF-8 byte offset in the main file.
        offset: Option<usize>,
        /// Whether this hit is part of a drag selection.
        drag: bool,
        /// Click count.
        clicks: u32,
        /// Whether Shift was held.
        extend: bool,
    },
    /// Visual line navigation resolved to a target offset and rendered position.
    VisualNavResolved {
        /// Sequence number.
        seq: u64,
        /// Resolved target UTF-8 byte offset.
        offset: Option<usize>,
        /// Resolved caret position.
        caret: Option<CaretPosition>,
        /// Updated preferred X for consecutive vertical moves.
        preferred_x: Option<f64>,
        /// Whether to extend the selection.
        extend: bool,
    },
    /// Semantic source command produced concrete edits.
    CommandPlanned {
        /// Sequence number.
        seq: u64,
        /// Edits to apply to the source document.
        edits: Vec<SourceEdit>,
        /// Resulting selection start offset.
        selection_start: usize,
        /// Resulting selection end offset.
        selection_end: usize,
    },
    /// Non-fatal compilation diagnostic (previous rendered pages stay visible).
    CompileError {
        /// Generation that failed.
        generation: u64,
        /// Human-readable error message.
        message: String,
    },
    /// Engine backend unavailable or failed to launch.
    EngineUnavailable(String),
}

/// Abstract Typst compiler and layout query engine.
pub trait TypstEngine: Send {
    /// Enqueues an engine command without blocking the UI thread.
    fn send(&self, cmd: EngineCmd);
    /// Non-blocking poll for the next completed engine event.
    fn try_recv(&self) -> Option<EngineEvent>;
}

/// Spawns the best available [`TypstEngine`] enabled at compile time:
/// - [`InProcessEngine`] when built with the `inproc` feature (links `tylina-tinymist` directly
///   in-process with zero external binaries);
/// - [`SidecarEngine`] otherwise (spawns `tylina-tinymist --serve`).
pub fn spawn_default(wake: impl Fn() + Send + Sync + 'static) -> Box<dyn TypstEngine> {
    #[cfg(feature = "inproc")]
    {
        Box::new(InProcessEngine::spawn(wake))
    }
    #[cfg(not(feature = "inproc"))]
    {
        Box::new(SidecarEngine::spawn(wake))
    }
}

/// In-process `tylina-tinymist` engine powered directly by
/// `tylina_tinymist::CompilerRuntime` on a dedicated background worker thread.
///
/// Requires the `inproc` Cargo feature and needs zero external runtime binaries.
#[cfg(feature = "inproc")]
pub struct InProcessEngine {
    tx: Sender<EngineCmd>,
    rx: Receiver<EngineEvent>,
}

#[cfg(feature = "inproc")]
impl InProcessEngine {
    /// Spawns the background in-process worker thread, invoking `wake` whenever an
    /// [`EngineEvent`] is pushed for the UI thread to drain.
    pub fn spawn(wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
        let _ = thread::Builder::new()
            .name("tylina-bridge-inproc".into())
            .spawn(move || inproc_worker_loop(cmd_rx, ev_tx, wake));
        Self {
            tx: cmd_tx,
            rx: ev_rx,
        }
    }
}

#[cfg(feature = "inproc")]
impl TypstEngine for InProcessEngine {
    fn send(&self, cmd: EngineCmd) {
        let _ = self.tx.send(cmd);
    }

    fn try_recv(&self) -> Option<EngineEvent> {
        self.rx.try_recv().ok()
    }
}

#[cfg(feature = "inproc")]
impl Drop for InProcessEngine {
    fn drop(&mut self) {
        let _ = self.tx.send(EngineCmd::Shutdown);
    }
}

/// Persistent `tylina-tinymist --serve` sidecar engine.
pub struct SidecarEngine {
    tx: Sender<EngineCmd>,
    rx: Receiver<EngineEvent>,
}

impl SidecarEngine {
    /// Spawns the background sidecar worker thread, invoking `wake` whenever an
    /// [`EngineEvent`] is pushed for the UI thread to drain.
    pub fn spawn(wake: impl Fn() + Send + Sync + 'static) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let bin = find_sidecar_binary();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(wake);
        let _ = thread::Builder::new()
            .name("typst-wysiwyg-sidecar".into())
            .spawn(move || worker_loop(bin, cmd_rx, ev_tx, wake));
        Self {
            tx: cmd_tx,
            rx: ev_rx,
        }
    }
}

impl TypstEngine for SidecarEngine {
    fn send(&self, cmd: EngineCmd) {
        let _ = self.tx.send(cmd);
    }

    fn try_recv(&self) -> Option<EngineEvent> {
        self.rx.try_recv().ok()
    }
}

impl Drop for SidecarEngine {
    fn drop(&mut self) {
        let _ = self.tx.send(EngineCmd::Shutdown);
    }
}

/// Resolves the `tylina-tinymist` sidecar binary path across common desktop locations.
pub fn find_sidecar_binary() -> Option<PathBuf> {
    for env_key in [
        "TYLINA_BRIDGE_SIDECAR",
        "TYPST_WYSIWYG_SIDECAR",
        "TERN_TYLINA_SIDECAR",
        "WINC_TYLINA_SIDECAR",
    ] {
        if let Ok(path) = std::env::var(env_key) {
            let p = PathBuf::from(path);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for candidate in [
            dir.join("tylina-tinymist"),
            dir.join("../Resources/tylina-tinymist"),
            dir.join("../Resources/runtime/tylina-tinymist"),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // Development workspace sibling (`../sidecar/package/runtime/tylina-tinymist`).
    let dev_candidate =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../sidecar/package/runtime/tylina-tinymist");
    if dev_candidate.is_file() {
        return Some(dev_candidate);
    }
    #[cfg(target_os = "macos")]
    {
        let app_candidate =
            PathBuf::from("/Applications/Tylina.app/Contents/Resources/runtime/tylina-tinymist");
        if app_candidate.is_file() {
            return Some(app_candidate);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let home_p = PathBuf::from(home);
        for rel in [
            ".local/share/tern/tylina-tinymist",
            ".local/share/winc/tylina-tinymist",
            ".local/bin/tylina-tinymist",
        ] {
            let candidate = home_p.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join("tylina-tinymist");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

trait RequestBackend {
    fn request(&mut self, workspace: &WorkspaceSnapshot, query: Value) -> Result<Value, RpcError>;
}

#[cfg(feature = "inproc")]
struct InProcessRuntime {
    runtime: tylina_tinymist::CompilerRuntime,
    next_id: u64,
}

#[cfg(feature = "inproc")]
impl Default for InProcessRuntime {
    fn default() -> Self {
        Self {
            runtime: tylina_tinymist::CompilerRuntime::default(),
            next_id: 1,
        }
    }
}

#[cfg(feature = "inproc")]
impl RequestBackend for InProcessRuntime {
    fn request(&mut self, workspace: &WorkspaceSnapshot, query: Value) -> Result<Value, RpcError> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let payload = json!({
            "id": id,
            "workspace": workspace.to_json(),
            "query": query,
        });
        let line = serde_json::to_string(&payload)
            .map_err(|e| RpcError::Io(format!("json encode: {e}")))?;
        let val = self.runtime.serve(&line);
        if let Some(err) = val.get("error").and_then(Value::as_str) {
            return Err(RpcError::Remote(err.to_owned()));
        }
        val.get("result")
            .cloned()
            .ok_or_else(|| RpcError::Io("inproc response missing result".into()))
    }
}

#[cfg(feature = "inproc")]
fn inproc_worker_loop(
    cmd_rx: Receiver<EngineCmd>,
    ev_tx: Sender<EngineEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let emit = |ev: EngineEvent| {
        let _ = ev_tx.send(ev);
        wake();
    };
    let mut runtime = InProcessRuntime::default();
    let mut pending: Vec<EngineCmd> = Vec::new();

    loop {
        if pending.is_empty() {
            match cmd_rx.recv() {
                Ok(EngineCmd::Shutdown) | Err(_) => return,
                Ok(cmd) => pending.push(cmd),
            }
        }
        loop {
            match cmd_rx.try_recv() {
                Ok(EngineCmd::Shutdown) => return,
                Ok(cmd) => pending.push(cmd),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        let coalesced = coalesce_batch(std::mem::take(&mut pending));
        for cmd in coalesced {
            match handle_cmd(&mut runtime, cmd, &emit, &cmd_rx, &mut pending) {
                Ok(true) => return,
                Ok(false) => {}
                Err(_err) => {
                    runtime = InProcessRuntime::default();
                }
            }
        }
    }
}

struct SidecarProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl SidecarProcess {
    fn launch(bin: &Path) -> Result<Self, String> {
        let mut child = Command::new(bin)
            .arg("--serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to launch {}: {e}", bin.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "sidecar stdin unavailable".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "sidecar stdout unavailable".to_owned())?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
        })
    }
}

impl RequestBackend for SidecarProcess {
    fn request(&mut self, workspace: &WorkspaceSnapshot, query: Value) -> Result<Value, RpcError> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let payload = json!({
            "id": id,
            "workspace": workspace.to_json(),
            "query": query,
        });
        let mut line = serde_json::to_string(&payload)
            .map_err(|e| RpcError::Io(format!("json encode: {e}")))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|()| self.stdin.flush())
            .map_err(|e| RpcError::Io(format!("sidecar write: {e}")))?;

        let mut resp_line = String::new();
        loop {
            resp_line.clear();
            let n = self
                .stdout
                .read_line(&mut resp_line)
                .map_err(|e| RpcError::Io(format!("sidecar read: {e}")))?;
            if n == 0 {
                return Err(RpcError::Io("sidecar exited unexpectedly".into()));
            }
            let trimmed = resp_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let val: Value = serde_json::from_str(trimmed)
                .map_err(|e| RpcError::Io(format!("sidecar invalid json: {e}")))?;
            if val.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(err) = val.get("error").and_then(Value::as_str) {
                return Err(RpcError::Remote(err.to_owned()));
            }
            return val
                .get("result")
                .cloned()
                .ok_or_else(|| RpcError::Io("sidecar response missing result".into()));
        }
    }
}

impl Drop for SidecarProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

enum RpcError {
    Io(String),
    Remote(String),
}

fn ensure_proc<'a>(
    slot: &'a mut Option<SidecarProcess>,
    bin: &Path,
) -> Result<&'a mut SidecarProcess, String> {
    if slot.is_none() {
        *slot = Some(SidecarProcess::launch(bin)?);
    }
    slot.as_mut()
        .ok_or_else(|| "sidecar failed to start".to_owned())
}

fn worker_loop(
    bin: Option<PathBuf>,
    cmd_rx: Receiver<EngineCmd>,
    ev_tx: Sender<EngineEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
) {
    let emit = |ev: EngineEvent| {
        let _ = ev_tx.send(ev);
        wake();
    };
    let Some(bin) = bin else {
        emit(EngineEvent::EngineUnavailable(
            "tylina-tinymist binary not found (set TYLINA_BRIDGE_SIDECAR)".into(),
        ));
        while let Ok(cmd) = cmd_rx.recv() {
            if matches!(cmd, EngineCmd::Shutdown) {
                break;
            }
        }
        return;
    };

    let mut proc: Option<SidecarProcess> = None;
    let mut pending: Vec<EngineCmd> = Vec::new();

    loop {
        if pending.is_empty() {
            match cmd_rx.recv() {
                Ok(EngineCmd::Shutdown) | Err(_) => return,
                Ok(cmd) => pending.push(cmd),
            }
        }
        loop {
            match cmd_rx.try_recv() {
                Ok(EngineCmd::Shutdown) => return,
                Ok(cmd) => pending.push(cmd),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        let coalesced = coalesce_batch(std::mem::take(&mut pending));
        for cmd in coalesced {
            let res = match ensure_proc(&mut proc, &bin) {
                Ok(p) => handle_cmd(p, cmd, &emit, &cmd_rx, &mut pending),
                Err(msg) => {
                    emit(EngineEvent::EngineUnavailable(msg));
                    Ok(false)
                }
            };
            match res {
                Ok(true) => return,
                Ok(false) => {}
                Err(_io_err) => {
                    proc = None;
                }
            }
        }
    }
}

fn coalesce_batch(batch: Vec<EngineCmd>) -> Vec<EngineCmd> {
    let mut last_compile: Option<usize> = None;
    let mut last_caret: Option<usize> = None;
    let mut last_render: Option<usize> = None;
    for (i, cmd) in batch.iter().enumerate() {
        match cmd {
            EngineCmd::Compile { .. } => last_compile = Some(i),
            EngineCmd::QueryCaret { .. } => last_caret = Some(i),
            EngineCmd::RenderPages { .. } => last_render = Some(i),
            _ => {}
        }
    }
    batch
        .into_iter()
        .enumerate()
        .filter_map(|(i, cmd)| match cmd {
            EngineCmd::Compile { .. } => (last_compile == Some(i)).then_some(cmd),
            EngineCmd::QueryCaret { .. } => {
                let superseded = last_compile.is_some_and(|ci| ci > i);
                (!superseded && last_caret == Some(i)).then_some(cmd)
            }
            EngineCmd::RenderPages { .. } => {
                let superseded = last_compile.is_some_and(|ci| ci > i);
                (!superseded && last_render == Some(i)).then_some(cmd)
            }
            other => Some(other),
        })
        .collect()
}

fn poll_newer(cmd_rx: &Receiver<EngineCmd>, pending: &mut Vec<EngineCmd>) -> Option<bool> {
    match cmd_rx.try_recv() {
        Ok(EngineCmd::Shutdown) => Some(true),
        Ok(cmd) => {
            pending.push(cmd);
            Some(false)
        }
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(true),
    }
}

fn handle_cmd<B: RequestBackend>(
    proc: &mut B,
    cmd: EngineCmd,
    emit: &impl Fn(EngineEvent),
    cmd_rx: &Receiver<EngineCmd>,
    pending: &mut Vec<EngineCmd>,
) -> Result<bool, String> {
    match cmd {
        EngineCmd::Shutdown => Ok(true),
        EngineCmd::Compile {
            generation,
            workspace,
            render_pages,
            ppi,
            pixel_format,
            caret_offset,
            selection,
            preedit_range,
            lens_range,
        } => {
            let summary = match proc.request(&workspace, json!({ "kind": "renderPageSummary" })) {
                Ok(v) => v,
                Err(RpcError::Remote(msg)) => {
                    emit(EngineEvent::CompileError {
                        generation,
                        message: msg,
                    });
                    return Ok(false);
                }
                Err(RpcError::Io(e)) => return Err(e),
            };
            let pages = parse_page_summary(&summary);
            let caret = query_caret_pos(proc, &workspace, caret_offset)?;
            let selection_boxes = match selection {
                Some((s, e)) if s < e => query_selection_boxes(proc, &workspace, s, e)?,
                _ => Vec::new(),
            };
            let preedit_boxes = match preedit_range {
                Some((s, e)) if s < e => query_selection_boxes(proc, &workspace, s, e)?,
                _ => Vec::new(),
            };
            let lens_boxes = match lens_range {
                Some((s, e)) if s < e => query_selection_boxes(proc, &workspace, s, e)?,
                _ => Vec::new(),
            };
            emit(EngineEvent::LayoutReady {
                generation,
                pages: pages.clone(),
                caret,
                selection_boxes,
                preedit_boxes,
                lens_boxes,
            });

            let page_count = pages.len();
            let mut to_render = render_pages;
            if to_render.is_empty() && page_count > 0 {
                to_render.push(0);
            }
            for page_index in to_render {
                if page_index >= page_count {
                    continue;
                }
                if let Some(shutdown) = poll_newer(cmd_rx, pending) {
                    return Ok(shutdown);
                }
                if let Some(bmp) =
                    render_png_page(proc, &workspace, generation, page_index, ppi, pixel_format)?
                {
                    emit(EngineEvent::PageBitmap(bmp));
                }
            }
            Ok(false)
        }
        EngineCmd::RenderPages {
            generation,
            workspace,
            pages,
            ppi,
            pixel_format,
        } => {
            for page_index in pages {
                if let Some(shutdown) = poll_newer(cmd_rx, pending) {
                    return Ok(shutdown);
                }
                if let Some(bmp) =
                    render_png_page(proc, &workspace, generation, page_index, ppi, pixel_format)?
                {
                    emit(EngineEvent::PageBitmap(bmp));
                }
            }
            Ok(false)
        }
        EngineCmd::QueryCaret {
            generation,
            workspace,
            offset,
            selection,
            preedit_range,
            lens_range,
        } => {
            let caret = query_caret_pos(proc, &workspace, offset)?;
            let selection_boxes = match selection {
                Some((s, e)) if s < e => query_selection_boxes(proc, &workspace, s, e)?,
                _ => Vec::new(),
            };
            let preedit_boxes = match preedit_range {
                Some((s, e)) if s < e => query_selection_boxes(proc, &workspace, s, e)?,
                _ => Vec::new(),
            };
            let lens_boxes = match lens_range {
                Some((s, e)) if s < e => query_selection_boxes(proc, &workspace, s, e)?,
                _ => Vec::new(),
            };
            emit(EngineEvent::CaretReady {
                generation,
                caret,
                selection_boxes,
                preedit_boxes,
                lens_boxes,
            });
            Ok(false)
        }
        EngineCmd::HitTest {
            seq,
            workspace,
            page_index,
            x_pt,
            y_pt,
            drag,
            clicks,
            extend,
        } => {
            let q = json!({
                "kind": "documentTargetForHit",
                "hit": {
                    "pageIndex": page_index,
                    "pagePoint": { "x": x_pt, "y": y_pt },
                },
                "mode": "nearest",
            });
            let offset = match proc.request(&workspace, q) {
                Ok(v) => parse_hit_offset(&v),
                Err(RpcError::Remote(_)) => None,
                Err(RpcError::Io(e)) => return Err(e),
            };
            emit(EngineEvent::HitResolved {
                seq,
                offset,
                drag,
                clicks,
                extend,
            });
            Ok(false)
        }
        EngineCmd::VisualNav {
            seq,
            workspace,
            offset,
            direction,
            granularity,
            origin,
            preferred_x,
            extend,
        } => {
            let mut q = json!({
                "kind": "documentTargetForVisualNavigation",
                "filePath": workspace.main_file_path,
                "offset": offset,
                "direction": direction.as_str(),
                "granularity": granularity.as_str(),
            });
            if let Some(o) = origin {
                // `tylina-tinymist` expects bottom-aligned `y` (`top + height`).
                q["origin"] = json!({
                    "pageIndex": o.page_index,
                    "x": f64::from(o.x_pt),
                    "y": f64::from(o.y_pt + o.height_pt),
                    "height": f64::from(o.height_pt),
                });
            }
            if let Some(px) = preferred_x {
                q["preferredX"] = json!(px);
            }
            match proc.request(&workspace, q) {
                Ok(v) => {
                    let (target_offset, caret, next_px) = parse_visual_nav(&v);
                    emit(EngineEvent::VisualNavResolved {
                        seq,
                        offset: target_offset,
                        caret,
                        preferred_x: next_px,
                        extend,
                    });
                }
                Err(RpcError::Remote(_)) => {
                    emit(EngineEvent::VisualNavResolved {
                        seq,
                        offset: None,
                        caret: None,
                        preferred_x,
                        extend,
                    });
                }
                Err(RpcError::Io(e)) => return Err(e),
            }
            Ok(false)
        }
        EngineCmd::RunCommand {
            seq,
            workspace,
            start_offset,
            end_offset,
            command,
        } => {
            let q = json!({
                "kind": "prepareSourceCommand",
                "source": workspace.contents,
                "startOffset": start_offset,
                "endOffset": end_offset,
                "command": command.as_str(),
            });
            match proc.request(&workspace, q) {
                Ok(v) => {
                    if let Some((edits, selection_start, selection_end)) = parse_command_plan(&v) {
                        emit(EngineEvent::CommandPlanned {
                            seq,
                            edits,
                            selection_start,
                            selection_end,
                        });
                    }
                }
                Err(RpcError::Remote(_)) => {}
                Err(RpcError::Io(e)) => return Err(e),
            }
            Ok(false)
        }
    }
}

fn query_caret_pos<B: RequestBackend>(
    proc: &mut B,
    workspace: &WorkspaceSnapshot,
    offset: usize,
) -> Result<Option<CaretPosition>, String> {
    let q = json!({
        "kind": "sourceOffsetToRenderedPositions",
        "filePath": workspace.main_file_path,
        "offset": offset,
    });
    match proc.request(workspace, q) {
        Ok(v) => Ok(parse_caret_position(&v)),
        Err(RpcError::Remote(_)) => Ok(None),
        Err(RpcError::Io(e)) => Err(e),
    }
}

fn query_selection_boxes<B: RequestBackend>(
    proc: &mut B,
    workspace: &WorkspaceSnapshot,
    start_offset: usize,
    end_offset: usize,
) -> Result<Vec<SelectionBox>, String> {
    let q = json!({
        "kind": "sourceRangeToRenderedSelectionBoxes",
        "filePath": workspace.main_file_path,
        "startOffset": start_offset,
        "endOffset": end_offset,
    });
    match proc.request(workspace, q) {
        Ok(v) => Ok(parse_selection_boxes(&v)),
        Err(RpcError::Remote(_)) => Ok(Vec::new()),
        Err(RpcError::Io(e)) => Err(e),
    }
}

fn render_png_page<B: RequestBackend>(
    proc: &mut B,
    workspace: &WorkspaceSnapshot,
    generation: u64,
    page_index: usize,
    ppi: f64,
    pixel_format: PixelFormat,
) -> Result<Option<DecodedPageBitmap>, String> {
    let q = json!({
        "kind": "renderPngPage",
        "pageIndex": page_index,
        "ppi": ppi.clamp(72.0, 288.0),
    });
    let val = match proc.request(workspace, q) {
        Ok(v) => v,
        Err(RpcError::Remote(_)) => return Ok(None),
        Err(RpcError::Io(e)) => return Err(e),
    };
    let Some(b64) = val
        .get("pngPage")
        .and_then(|p| p.get("pngBase64"))
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    let png_bytes = decode_base64(b64.as_bytes());
    let Some((width, height, mut rgba)) = decode_png_rgba8(&png_bytes) else {
        return Ok(None);
    };
    if pixel_format == PixelFormat::PremulRgba8 {
        premultiply_in_place(&mut rgba);
    }
    Ok(Some(DecodedPageBitmap {
        generation,
        page_index,
        ppi,
        width,
        height,
        format: pixel_format,
        bytes: rgba,
    }))
}

fn decode_png_rgba8(png_bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let buf_size = reader.output_buffer_size()?;
    let mut buf = vec![0u8; buf_size];
    let info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..info.buffer_size()];
    let (w, h) = (info.width, info.height);
    let rgba = match info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for &[r, g, b] in raw.as_chunks::<3>().0 {
                out.extend_from_slice(&[r, g, b, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for &[g, a] in raw.as_chunks::<2>().0 {
                out.extend_from_slice(&[g, g, g, a]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((w as usize) * (h as usize) * 4);
            for &g in raw {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::Indexed => return None,
    };
    Some((w, h, rgba))
}

fn premultiply_in_place(rgba: &mut [u8]) {
    for px in rgba.as_chunks_mut::<4>().0 {
        let a = u16::from(px[3]);
        if a == 255 {
            continue;
        }
        px[0] = ((u16::from(px[0]) * a + 127) / 255) as u8;
        px[1] = ((u16::from(px[1]) * a + 127) / 255) as u8;
        px[2] = ((u16::from(px[2]) * a + 127) / 255) as u8;
    }
}

fn decode_base64(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits: u8 = 0;
    for &b in input {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn parse_page_summary(val: &Value) -> Vec<PageMetrics> {
    let Some(pages) = val
        .get("pageSummary")
        .and_then(|s| s.get("pages"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    pages
        .iter()
        .filter_map(|p| {
            let page_index = p.get("pageIndex")?.as_u64()? as usize;
            let sz = p.get("pageSize")?;
            let width_pt = sz.get("width")?.as_f64()? as f32;
            let height_pt = sz.get("height")?.as_f64()? as f32;
            Some(PageMetrics {
                page_index,
                width_pt,
                height_pt,
            })
        })
        .collect()
}

fn parse_caret_position(val: &Value) -> Option<CaretPosition> {
    let first = val.get("positions")?.as_array()?.first()?;
    parse_page_point(first)
}

fn parse_page_point(v: &Value) -> Option<CaretPosition> {
    let height_pt = v.get("height")?.as_f64()? as f32;
    let bottom_y = v.get("y")?.as_f64()? as f32;
    // `tylina-tinymist` reports bottom-edge `y` for text/element positions;
    // normalize to top-left coordinates (`top = y - height`).
    Some(CaretPosition {
        page_index: v.get("pageIndex")?.as_u64()? as usize,
        x_pt: v.get("x")?.as_f64()? as f32,
        y_pt: (bottom_y - height_pt).max(0.0),
        height_pt,
    })
}

fn parse_selection_boxes(val: &Value) -> Vec<SelectionBox> {
    let Some(boxes) = val.get("boxes").and_then(Value::as_array) else {
        return Vec::new();
    };
    boxes
        .iter()
        .filter_map(|b| {
            let height_pt = b.get("height")?.as_f64()? as f32;
            let bottom_y = b.get("y")?.as_f64()? as f32;
            Some(SelectionBox {
                page_index: b.get("pageIndex")?.as_u64()? as usize,
                x_pt: b.get("x")?.as_f64()? as f32,
                y_pt: (bottom_y - height_pt).max(0.0),
                width_pt: b.get("width")?.as_f64()? as f32,
                height_pt,
            })
        })
        .collect()
}

fn parse_hit_offset(val: &Value) -> Option<usize> {
    let dht = val.get("documentHitTarget")?;
    if let Some(off) = dht
        .get("hitRange")
        .and_then(|r| r.get("start"))
        .and_then(|s| s.get("offset"))
        .and_then(Value::as_u64)
    {
        return Some(off as usize);
    }
    dht.get("target")
        .and_then(|t| t.get("range"))
        .and_then(|r| r.get("start"))
        .and_then(|s| s.get("offset"))
        .and_then(Value::as_u64)
        .map(|n| n as usize)
}

fn parse_visual_nav(val: &Value) -> (Option<usize>, Option<CaretPosition>, Option<f64>) {
    let Some(dvt) = val.get("documentVisualTarget") else {
        return (None, None, None);
    };
    let offset = dvt
        .get("target")
        .and_then(|t| t.get("range"))
        .and_then(|r| r.get("start"))
        .and_then(|s| s.get("offset"))
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let caret = dvt.get("position").and_then(parse_page_point);
    let preferred_x = dvt.get("preferredX").and_then(Value::as_f64);
    (offset, caret, preferred_x)
}

fn parse_command_plan(val: &Value) -> Option<(Vec<SourceEdit>, usize, usize)> {
    let plan = val.get("sourceCommandPlan")?;
    if plan.is_null() {
        return None;
    }
    let edits = plan
        .get("edits")?
        .as_array()?
        .iter()
        .filter_map(|e| {
            Some(SourceEdit {
                start: e.get("startOffset")?.as_u64()? as usize,
                end: e.get("endOffset")?.as_u64()? as usize,
                replacement: e.get("replacement")?.as_str()?.to_owned(),
            })
        })
        .collect();
    let selection_start = plan.get("selectionStartOffset")?.as_u64()? as usize;
    let selection_end = plan.get("selectionEndOffset")?.as_u64()? as usize;
    Some((edits, selection_start, selection_end))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn base64_decodes_standard_vectors() {
        assert_eq!(decode_base64(b"SGVsbG8="), b"Hello");
        assert_eq!(decode_base64(b"5L2g5aW9"), "你好".as_bytes());
    }

    #[test]
    fn splice_preedit_preserves_utf8_and_caret() {
        let src = "= 标题\n\n你好";
        let snap = splice_preedit(src, src.len(), src.len(), "shi'jie", Some((7, 7)));
        assert_eq!(snap.contents, "= 标题\n\n你好shi'jie");
        assert_eq!(snap.preedit_range, (src.len(), src.len() + 7));
        assert_eq!(snap.caret_offset, src.len() + 7);
    }

    #[test]
    fn smart_newline_handles_lists_math_and_prose() {
        assert_eq!(smart_newline("  - item", "  - item"), "\n  - ");
        assert_eq!(smart_newline("$E = m", "$E = m c^2$"), "\n");
        assert_eq!(smart_newline("普通段落", "普通段落"), "\n\n");
    }

    #[test]
    fn parse_bottom_aligned_y_normalizes_to_top() {
        let pos = parse_page_point(&json!({
            "pageIndex": 0,
            "x": 100.0,
            "y": 230.5,
            "height": 11.0,
        }))
        .expect("caret position");
        assert!((pos.y_pt - 219.5).abs() < 1e-4);
        assert!((pos.height_pt - 11.0).abs() < 1e-4);

        let boxes = parse_selection_boxes(&json!({
            "boxes": [{
                "pageIndex": 0,
                "x": 56.0,
                "y": 231.0,
                "width": 120.0,
                "height": 29.0,
            }]
        }));
        assert_eq!(boxes.len(), 1);
        assert!((boxes[0].y_pt - 202.0).abs() < 1e-4);
    }

    #[test]
    fn find_source_lens_detects_math_raw_unclosed_and_directives() {
        let src = "#let i = 1\n\n正文 $E = m c^2$ 和 `Cmd+E`。\n\n$ integral_0^1 x dif x $\n\n```rust\nfn main() {}\n```\n";
        let let_off = src.find("i = 1").unwrap();
        assert_eq!(
            find_source_lens(src, let_off).unwrap().kind,
            SourceLensKind::Directive
        );

        let math_start = src.find("$E").unwrap();
        let math_end = math_start + "$E = m c^2$".len();
        assert!(find_source_lens(src, math_start).is_none());
        let inline_math = find_source_lens(src, math_start + 1).unwrap();
        assert_eq!(inline_math.kind, SourceLensKind::InlineMath);
        assert_eq!(inline_math.range, (math_start, math_end));
        assert!(find_source_lens(src, math_end).is_none());

        let raw_start = src.find("`Cmd+E`").unwrap();
        let inline_raw = find_source_lens(src, raw_start + 2).unwrap();
        assert_eq!(inline_raw.kind, SourceLensKind::InlineRaw);
        assert_eq!(inline_raw.range, (raw_start, raw_start + "`Cmd+E`".len()));

        let bmath_start = src.find("$ integral").unwrap();
        let bmath = find_source_lens(src, bmath_start).unwrap();
        assert_eq!(bmath.kind, SourceLensKind::BlockMath);

        let fence_start = src.find("```rust").unwrap();
        let fence = find_source_lens(src, fence_start + 10).unwrap();
        assert_eq!(fence.kind, SourceLensKind::FencedRaw);

        // Unclosed math while typing a new formula
        let typing = "hello $x^2\n\nnext para";
        let unclosed = find_source_lens(typing, typing.find("x^2").unwrap() + 3).unwrap();
        assert_eq!(unclosed.kind, SourceLensKind::InlineMath);
        assert!(!unclosed.closed);
        assert_eq!(unclosed.range, (6, 10));
    }

    #[cfg(feature = "inproc")]
    #[test]
    fn inproc_round_trip_compiles_chinese_and_math() {
        let eng = InProcessEngine::spawn(|| {});
        let ws = WorkspaceSnapshot::from_path(
            Some(Path::new("/tmp/tylina-bridge-inproc-test.typ")),
            1,
            "= 内联编译测试\n\n中文与公式 $a^2 + b^2 = c^2$\n".into(),
        );
        eng.send(EngineCmd::Compile {
            generation: 1,
            workspace: ws,
            render_pages: vec![0],
            ppi: 144.0,
            pixel_format: PixelFormat::StraightRgba8,
            caret_offset: 5,
            selection: Some((2, 8)),
            preedit_range: None,
            lens_range: None,
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        let (mut layout, mut bitmap) = (false, false);
        while Instant::now() < deadline && (!layout || !bitmap) {
            if let Some(ev) = eng.try_recv() {
                match ev {
                    EngineEvent::LayoutReady {
                        pages,
                        caret,
                        selection_boxes,
                        ..
                    } => {
                        assert_eq!(pages.len(), 1);
                        assert!(caret.is_some());
                        assert!(!selection_boxes.is_empty());
                        layout = true;
                    }
                    EngineEvent::PageBitmap(bmp) => {
                        assert_eq!(bmp.format, PixelFormat::StraightRgba8);
                        assert!(bmp.width > 100 && bmp.height > 100);
                        assert_eq!(bmp.bytes.len(), (bmp.width * bmp.height * 4) as usize);
                        bitmap = true;
                    }
                    EngineEvent::CompileError { message, .. } => {
                        panic!("inproc compile error: {message}")
                    }
                    EngineEvent::EngineUnavailable(m) => panic!("unavailable: {m}"),
                    _ => {}
                }
            } else {
                thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(layout && bitmap);
    }

    #[test]
    fn sidecar_round_trip_if_available() {
        let Some(_) = find_sidecar_binary() else {
            return;
        };
        let eng = SidecarEngine::spawn(|| {});
        let ws = WorkspaceSnapshot::from_path(
            Some(Path::new("/tmp/typst-engine-test.typ")),
            1,
            "= 引擎复用测试\n\n中文与公式 $a^2 + b^2 = c^2$\n".into(),
        );
        eng.send(EngineCmd::Compile {
            generation: 1,
            workspace: ws,
            render_pages: vec![0],
            ppi: 144.0,
            pixel_format: PixelFormat::StraightRgba8,
            caret_offset: 5,
            selection: Some((2, 8)),
            preedit_range: None,
            lens_range: None,
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        let (mut layout, mut bitmap) = (false, false);
        while Instant::now() < deadline && (!layout || !bitmap) {
            if let Some(ev) = eng.try_recv() {
                match ev {
                    EngineEvent::LayoutReady {
                        pages,
                        caret,
                        selection_boxes,
                        ..
                    } => {
                        assert_eq!(pages.len(), 1);
                        assert!(caret.is_some());
                        assert!(!selection_boxes.is_empty());
                        layout = true;
                    }
                    EngineEvent::PageBitmap(bmp) => {
                        assert_eq!(bmp.format, PixelFormat::StraightRgba8);
                        assert!(bmp.width > 100 && bmp.height > 100);
                        assert_eq!(bmp.bytes.len(), (bmp.width * bmp.height * 4) as usize);
                        bitmap = true;
                    }
                    EngineEvent::CompileError { message, .. } => panic!("compile error: {message}"),
                    EngineEvent::EngineUnavailable(m) => panic!("unavailable: {m}"),
                    _ => {}
                }
            } else {
                thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(layout && bitmap);
    }
}
