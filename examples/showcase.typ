#set page(margin: 2cm)
#set text(font: ("Noto Serif CJK SC", "IBM Plex Serif", "New Computer Modern"), size: 11pt)

= tylina-bridge: Native Typst WYSIWYG

A UI-agnostic Rust bridge bringing native WYSIWYG *Typst* editing to desktop editors like *Winc* (`cpui-render`) and *Stencil Tern* (`stencil-gfx`), powered by `tylina-tinymist`.

== Math & Inline Source Lens

Click any inline formula $E = m c^2$ or block equation to reveal a focusless inline source lens directly beneath it:

$ integral_(-infinity)^(+infinity) e^(-x^2) dif x = sqrt(pi) $

== Native Editing Highlights

- *Zero UI dependencies*: pure Rust crate with `#![forbid(unsafe_code)]`
- *Dual pixel formats*: `StraightRgba8` for CPU blitters and `PremulRgba8` for GPU compositors
- *CJK IME ready*: transient inline preedit without mutating undo history（支持中文输入法实时内联组字）

```rust
let engine = SidecarEngine::spawn(|| wake_ui());
```

#table(
  columns: (auto, 1fr, auto),
  inset: 8pt,
  [*Editor*], [*Renderer*], [*Modes*],
  [Winc], [`cpui-render` (CPU)], [WYSIWYG · Split · Source],
  [Stencil Tern], [`stencil-gfx` (GPU)], [WYSIWYG · Source],
)
