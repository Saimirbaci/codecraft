# codecraft-docview

A small headless program that CodeCraft starts to show PDF and Word (`.docx`) files read-only.
It opens one document, renders pages to raw RGBA files and returns positioned text for search
and copy. It runs as a **separate process** so that a crash, a hang or a runaway allocation in
a document backend can never take the IDE down; inside the process each request is also
guarded (`catch_unwind`), so one bad page becomes an error reply, not a dead helper.

It is its **own cargo workspace** (like `vm/`), not a member of the IDE workspace: the Craft
libraries it reuses need `[patch.crates-io]` entries (their forks of hayro, vello_cpu, kurbo,
skrifa) that must not touch CodeCraft's `Cargo.lock` (which pins `unicode-ident`). Never run
`cargo update` in the root workspace for this crate's sake.

## Backends

| Format | Open | Pages | Text |
|---|---|---|---|
| PDF | `craft_pdf::open_with_options` (hayro-syntax, bounded) | `craft_pdf::raster::render_into` (hayro + vello_cpu), white background | a `hayro_interpret::Device` collecting `Glyph::as_unicode()` at each glyph's transform (`craft_pdf::interpret_page`) |
| DOCX | `wordcraft_docx::read` → `wordcraft_layout::layout` (Print view) | `wordcraft_render::render_region` (vello_cpu) | `wordcraft_layout::display::page_layers` → `Draw::Glyphs` runs |

Fonts: PDF uses the fonts embedded in the file, else hayro's built-in standard-14
substitutes. DOCX uses WordCraft's bundled OFL families (Source Serif 4, Source Sans 3, Inter,
JetBrains Mono, …) plus the system's installed fonts (scanned on first use). No network.

## Protocol (version 1)

`codecraft-docview --version` prints `codecraft-docview <version> protocol 1`.
`codecraft-docview --stdio` reads JSON requests, one per line, from stdin and writes one JSON
reply line per request to stdout. Requests are handled in order (replies carry the request's
`id`; clients should match on it). stderr carries free-form log lines only.

```text
{"id":1,"op":"open","path":"/abs/file.pdf"}
→ {"id":1,"ok":true,"kind":"pdf"|"docx","pages":[{"width":612.0,"height":792.0}],"title":"…"|null,"warnings":["…"]}

{"id":2,"op":"render","page":0,"scale":2.0,"out":"/abs/path/p0.rgba"}
→ {"id":2,"ok":true,"width":1224,"height":1584}

{"id":3,"op":"text","page":0}
→ {"id":3,"ok":true,"spans":[{"text":"Hello","x":72.0,"y":700.0,"width":30.5,"height":12.0}]}

{"id":4,"op":"shutdown"}
→ {"id":4,"ok":true}            (then exit 0; EOF on stdin also exits 0)

errors: {"id":N,"ok":false,"error":"human sentence"}
malformed line: {"id":null,"ok":false,"error":"…"}
```

- **open**: one document per process; a second `open` replaces (and first frees) the first,
  and a failed `open` leaves no document open. Page sizes are in points (1/72 inch), after
  page rotation. Paths must be absolute.
- **render**: writes `width × height × 4` bytes of straight-alpha RGBA8, row-major, opaque
  (alpha 255, white page background), to `out + ".tmp"`, then renames it to `out`.
  `width = round(page width × scale)`, likewise height. `scale` is clamped to 0.05–8; a render
  over 40 million pixels is refused with an error.
- **text**: spans in points, origin at the page's **top-left**, `y` = top of the span box.
  PDF: **word** granularity, in content-stream order (usually reading order; a PDF that draws
  its text out of order yields it out of order). The box runs from 0.2 em below the baseline
  to 0.8 em above it. Invisible text (OCR layers) is included. DOCX: one span per **run on a
  line** (consecutive same-format text, usually several words), headers/footers first, then
  the body; the box is the font's ascent to descent. Empty list when the page has no text.
- **close** (extension): drops the open document. Unknown ops get an error; the helper keeps
  running.

Limits: request lines up to 1 MiB (longer → error reply with `id: null`, the line is
skipped without buffering it); files up to 512 MiB; at most 10 000 pages are reported (later
pages are dropped with a warning); at most 100 000 spans / 8 MiB of text per page.

## Known gaps

- PDF: no password prompt (encrypted files that need a user password are refused); text
  extraction relies on the file's ToUnicode/encoding data, so some subset fonts yield no text
  or wrong characters; vertical writing gets boxes but no special ordering.
- DOCX: what WordCraft's layout supports (it is a full Word-compatible layout engine; the
  gaps are those of WordCraft at the pinned rev). Text in turned (vertical) and rotated text
  boxes is rendered but not returned by `text`. Fonts not installed on the machine fall back
  to the bundled families, so line breaks can differ from Word. Legacy binary `.doc` and
  password-protected `.docx` are refused. Spelling data (craft-i18n) is not embedded; it only
  matters for editing.
- One request at a time: a slow page delays the next reply (the IDE should time out and
  restart the helper if needed).

## Measurements (Apple Silicon Mac, release build, 2026-12-25)

- Binary: 36.1 MB (29.9 MB fully stripped, 14.4 MB gzipped); about 5.4 MB of it is the
  bundled OFL fonts. Clean release build 3 min 30 s (wall), clean debug+tests build 6 min 24 s
  (git deps and crates already in cargo's cache).
- PDF (6 real files, 36 KB–7.3 MB, 1–32 pages): open 3–4 ms; render 7–61 ms per page at scale 1,
  18–106 ms at scale 2 (first page slowest); text 1–4 ms per page. Peak RSS 132 MB for three
  scale-2 renders of a 7 MB slide deck.
- DOCX (15 real files, 10 KB–6 MB, 1–15 pages, some with images): open (read + full layout)
  14–115 ms, plus ~150 ms once per process for the system font scan; render 2–19 ms per page at
  scale 1 or 2; text < 1 ms. Peak RSS 59 MB.

## Pinned revisions

| Repo | Rev | Date |
|---|---|---|
| storytold/craft-libs | `c09cc994ba803972cbf7ae7f0c911035a6f43ce4` | 2026-12-15 (the rev wordcraft pins) |
| storytold/wordcraft | `03aa92e062aef3b340476a6aca43a7f24d775e37` | 2026-12-26 |

Both are recorded in `Cargo.toml` (dependencies and `[patch.crates-io]`).

### Bumping

1. Pick a wordcraft commit; read its root `Cargo.toml` for the craft-libs rev it pins.
2. Use that craft-libs rev for `craft-pdf` **and** every `[patch.crates-io]` entry (one rev for
   everything, so cargo sees a single copy of each vendored crate). Compare the patch list with
   craft-libs' own root `[patch.crates-io]` at that rev (skip its egui/winit forks); drop
   entries cargo reports as unused.
3. `cargo update --manifest-path docview/Cargo.toml` (this workspace only), then build, test,
   clippy (below) and check the measurements still hold.

## Build and test

```sh
CARGO_TARGET_DIR=$PWD/target-drop cargo test --manifest-path docview/Cargo.toml
CARGO_TARGET_DIR=$PWD/target-drop cargo clippy --manifest-path docview/Cargo.toml --all-targets -- -D warnings
CARGO_TARGET_DIR=$PWD/target-drop cargo build --release --manifest-path docview/Cargo.toml
```

Test fixtures in `tests/fixtures/` are synthetic and regenerated by
`python3 -I docview/tests/fixtures/make_fixtures.py`.

## In the app

`cargo xtask bundle` builds this workspace (`--release --locked`, target dir
`<target>/docview`) and copies the binary to `CodeCraft.app/Contents/Resources/bin/`, where
the IDE looks for it, with `licenses/OFL-*.txt` in `Contents/Resources/docview-licenses/` (the
OFL licence must ship with the fonts the binary embeds; copied from the pinned wordcraft
checkout's `assets/fonts/`). It is signed with the app as nested code. `CODECRAFT_SKIP_DOCVIEW=1`
bundles without it; PDF/DOCX tabs then explain that and offer PdfCraft/WordCraft. In development,
point the IDE at a build with `CODECRAFT_DOCVIEW=<path>`.
