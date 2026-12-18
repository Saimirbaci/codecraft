# Gaps

Known shortfalls against RustRover, ranked. Update this list when you close one (with the date).

## High

1. ~~No debugger~~ (landed in M2: lldb-dap for Rust/C/C++/Zig, debugpy for Python). Remaining:
   no memory/disassembly views; js-debug for Node/TS only when the user installs it.
   (2026-10-13: Rust values read like RustRover's: `&str`/`String` show their text and `Vec`
   `size=N`, with the toolchain's LLDB formatters (or a sibling toolchain's when missing) and the
   pointer dropped from pointer+summary values; Run › Attach to Process… (Alt+Shift+F5) lists
   processes from `ps` (filter, all users) and attaches with lldb-dap (native/Rust) or debugpy
   (Python); Stop detaches.) ~~Python attach depends on debugpy's process injection (not tested
   end to end)~~ (M14 DBG, 2026-10-15: tested end to end; here macOS refuses to inject into
   python.org's hardened Python, so the test skips, and CodeCraft now reports the OS's refusal at
   once instead of after debugpy's connection timeout; item 53); closing the window kills the
   adapter rather than detaching first.
2. ~~No VCS~~ (landed in M3). ~~3-way merge view, per-hunk staging, worktrees, GitHub~~ (X,
   2026-10-13: Stage/Unstage/Rollback in the gutter change popup (index-only, the work tree is
   untouched); a three-way merge window for conflicted files (yours/base/theirs from the index
   stages, non-conflicting changes applied up front, Accept Left/Right/Both/Ignore per change or
   for all, Apply writes the result and marks it resolved); Git › New Worktree… and Worktrees…
   (list, open as project, remove/force remove); GitHub through the `gh` CLI when installed: your
   repositories in the Clone dialog (also File › New › Project from Version Control, `owner/repo`
   shorthand), Create Pull Request… (pushes the branch first), install hint when `gh` is
   missing). ~~The merge view is per-chunk cards, not an editable 3-pane editor; the change
   popup doesn't show whether a hunk is staged; no View Pull Requests, Sync Fork or Share on
   GitHub~~ (VC, 2026-10-15: see item 47). Remaining: no GitLab API features (GitLab clone is
   plain git); see item 47 for what the new Git/GitHub features still lack. ~~The diff viewer is
   read-only: no change navigation, no per-change actions~~ (2026-12-15: diffs in the Commit
   preview, the compare window, commit details, Local History, Compare With… and agent reviews
   have a toolbar: previous/next change (▲▼, F7/⇧F7 over the diff), "change k of n", Side by
   side, Ignore whitespace, All lines; each change has buttons: Stage/Unstage/Rollback against
   HEAD (`vcs.diff.stageChange`/`unstageChange`/`rollbackChange`), Rollback to another revision,
   Revert one change of an agent review file or of Claude Code's proposed diff before accepting
   the rest (`agent.review.revertChange`, `agent.approval.revertChange`; ACP agents write files
   themselves, so their cards stay all-or-nothing)). Remaining: the diff's right side is not
   editable, no syntax colouring, no go-to-source from a line, no expanding collapsed lines.
3. ~~No terminal tool window~~ (landed in M3, with `claude` launched already connected).
   Terminal Mode (2026-12-17): View › Appearance › Terminal Mode (⌃⌘T) shows only a grid of panes
   (n-way split tree in `workspace::panes`; every terminal tab is a pane), with ⌘D/⇧⌘D splits,
   ⌘⌥-arrow focus, ⌘1…9, maximize, resize, swap, broadcast input and 2×2/2×3/3×3 presets; the
   layout is saved with the session. Unfocused panes repaint from cached shapes and resize their
   PTY once the size settles. Web panes (`codecraft-web`: own forgiving HTML parser, reader view,
   built-in ad/tracker rules plus `web-filters.txt`, no JavaScript or cookies) sit in the same
   grid with link hints and history. Remaining: several pages of layouts (tabs of grids); a
   `--terminal` launch without rust-analyzer and indexing; a shared scrollback memory budget;
   images and forms in web panes; find in page.
4. ~~Highlighting is lexical only~~ (M3: semantic tokens with mutable underline and unresolved
   references, inlay hints for types and parameters). ~~Parameter-name hints are not clickable;
   hints are not shown in non-active split views~~ (M10, 2026-10-13: semantic tokens and inlay
   hints are requested for the selected tab of every visible split group, with settling and
   in-flight tracking per document; hidden tabs never ask. Inlay label parts keep their tooltips
   and locations: hovering shows the tooltip, Cmd+click goes to the part's location (or, for a
   type hint without one, to the type's declaration); `editor.inlayHints` lists them for
   agents). Remaining: no `inlayHint/resolve` (rust-analyzer sends locations eagerly); hints are
   requested for the whole file, not the visible range.
5. ~~Full-file re-lex on every edit (and full-text LSP sync)~~ (M4, 2026-10-13: Rust highlighting
   is incremental (re-lex and re-classify a window around the edit, exactly equal to a full lex;
   ~17x faster per keystroke on a 10k-line file) and folds reuse its tokens; documents sync to
   servers that ask for it with ranged `didChange` from the document's change log). Remaining:
   other languages still re-lex the whole file per edit (their lexers use file-wide context, e.g.
   C `#define`s, Markdown setext headings); the editor still copies the text once per revision.
6. ~~macOS keymap only~~ (M8, 2026-10-13: Settings › Keymap selects `macOS` or `Windows/Linux`
   (RustRover's Ctrl-based defaults from JetBrains' public reference, `Cmd` → `Ctrl` otherwise;
   the platform's keymap by default); the keymap editor adds shortcuts by recording a key press,
   removes them, warns about conflicts (Remove Other Assignments / Leave) and resets; dispatch,
   menus, tooltips and Find Action follow the active keymap and the user's overrides).
   ~~No keymap copies/inheritance; no two-stroke (chord) shortcuts; RustRover's other keymaps
   are not provided~~ (M13 track ST, 2026-10-14: user keymaps duplicated from any keymap inherit
   its shortcuts; `Cmd+K Cmd+C` chords with a pending-chord indicator; VS Code (macOS), VS Code
   and Emacs keymaps; see 50 and `docs/keymaps.md`). Remaining: no mouse shortcuts; Eclipse,
   NetBeans, Sublime Text, Xcode and Visual Studio keymaps are not provided.

## Medium

7. ~~In-window menu bar; RustRover on macOS uses the global NSMenu bar~~ (M9, 2026-10-13: the menus
   live in the macOS global menu bar through `muda`, built from the same catalog as the in-window
   bar, with live enabled states, checkmarks for the View toggles, native key equivalents and the
   system's Services/Hide/Minimize/Zoom; Settings › Appearance switches back to the in-window bar.
   Project windows: File › Open asks This Window / New Window, Next/Previous Project Window,
   Help › Help; `cargo xtask bundle|dmg|package-linux|package-windows`). (2026-10-13: project
   windows open at exit are reopened on start with the main window's last project, each with
   its editors; Settings › Appearance & Behavior › System Settings › Reopen projects on startup,
   `codecraft --no-restore`.) ~~Window positions and sizes of the extra project windows are not
   restored~~ (M13 track SR, 2026-10-15: the main window's position and size, and each project
   window's position and size per project root, are saved in the app state and restored; a
   window no longer follows the main window's size). Remaining: Merge All
   Project Windows (macOS window tabs) is not implemented; saved positions are not checked
   against the connected displays (a window saved on a detached monitor relies on macOS moving
   it back); plain-key and Alt+character shortcuts (Backspace, Tab, Alt+/) are not native key
   equivalents, so the native menu shows no shortcut for them; enabled states refresh every 250 ms
   instead of when a menu opens; ~~no Developer ID signing or notarization in CI~~ (M16 track SN,
   2026-10-16: `bundle|dmg --sign`, `notarize --profile`, CI and release workflows; item 65); the
   Windows zip task is untested on Windows (it now runs in the release workflow, which has not
   run yet).
8. ~~No split editors, editor tab groups~~ (M4, 2026-10-13: Split Right/Down, Split and Move,
   Unsplit/Unsplit All, Next/Previous Splitter, Change Orientation, Maximize/Normalize, Stretch
   Editor, draggable splitters, a tab bar per group, tabs dragged between groups, several views
   of one file whose carets follow each other's edits). Remaining: no detachable tool windows or
   editor windows. ~~Keep Tab Open (no preview tab) and Show Hidden Tabs are not implemented~~
   (M10 track F, 2026-10-13: a single click in the Project view opens an italic preview tab
   that the next one replaces until it is edited, double-clicked or kept; Show Hidden Tabs lists
   the group's tabs; Settings › Editor › Editor Tabs: show tabs, preview tab, tab limit).
   (2026-10-13: the split layout, each group's tabs with carets, scroll, folds and pinned state,
   the focused group and the tool-window layout are saved per project in
   `.codecraft/workspace.json` (the config directory when the project is read-only) on close,
   project switch and every 30 s while they change, and restored when the project opens;
   `session.save`/`session.restore`/`session.state` for agents.) ~~Unsaved buffers' text is not
   restored (Quit still prompts); untitled buffers and scratch files without a path are not
   restored; per-tab soft-wrap/column-mode state is not saved~~ (M13 track SR, 2026-10-15: hot
   exit, item 49; View › Active Editor › Soft-Wrap is per tab and, with column selection mode,
   saved and restored with the tab). Remaining: no detachable editor windows.
9. ~~Completion: no snippet placeholders (snippets are flattened), no completion item resolve,
   no auto-popup tuning (RustRover's delays and fuzzy ranking)~~ (M10, 2026-10-13: LSP snippets
   (`$1`, `${2:x}`, nesting, mirrors, `${3|a,b|}` choices in a chooser, `$0`, `TM_*`/`CLIPBOARD`
   variables with regex transforms, escapes) start a live template session: Tab/Shift+Tab walk the
   placeholders and mirrors are edited together; multi-line items take the line's indentation;
   the selected item is resolved after 80 ms (documentation beside the list, auto-import
   `additionalTextEdits` applied in the accept's undo step, also when the answer comes after the
   accept); ranking is case-insensitive prefix, then camel humps (`hm` → `HashMap`, `gm` →
   `get_mut`), then humps from a later word, each tier by the server's `sortText`, matched chars
   highlighted, `preselect` honoured; the auto-popup uses the server's trigger characters
   (`.`/`::` for Rust) after a delay (Settings › Editor › Code Completion: on/off, delay, argument
   placeholders), re-requests incomplete lists and drops stale answers; Type-Matching
   (Ctrl+Shift+Space) keeps items of the expected type from `let x: T =` or the parameter being
   passed (signature help), else ranks by relevance and says so). Remaining: no commit characters,
   no "smart" type inference beyond those two sources (return position, struct fields), no
   second-press (Ctrl+Space twice) widening, no per-language auto-popup settings, no transforms on
   tab stops (`${1/…/…/}` mirrors stay plain), nested snippet sessions replace the outer one.
10. ~~Rename has no preview or conflict dialog~~ (M7, 2026-10-13: multi-file renames, code actions and
    file moves open the refactoring preview with per-file checkboxes and diffs; `prepareRename` and
    rename errors show "Cannot Rename"). ~~Rename is a popup, not RustRover's in-place inline
    rename~~ (M10, 2026-10-13: Shift+F6 edits the name in the editor with the file's occurrences
    (`documentHighlight`) framed and mirrored; Enter (or Tab, or clicking elsewhere) renames
    through the server from the original text as one undo step, multi-file results open the
    preview; Escape restores; the popup remains when `prepareRename` gives no range or with
    Settings › Editor › General › Rename in the editor off; `refactor.rename {newName}` stays
    headless). Remaining: name conflicts are only those rust-analyzer reports; occurrences in other
    open files are not mirrored live; no "rename comments and strings" options.
11. ~~Run configurations are derived only~~ (M8, 2026-10-13: Run › Edit Configurations… lists the
    project's derived configurations and user ones (Cargo command or any command line, env vars,
    working directory), creates/copies/deletes/edits them with Apply/OK/Cancel and saves them in
    `.codecraft/run-configurations.json`; `runConfig.*` commands do the same headlessly).
    2026-10-13: + Add offers Cargo, Command, Python, C/C++ (compiled with cc/c++ then run), Zig
    and Npm configurations; every configuration can load a `.env` file (re-read on each run;
    explicit variables win); `codecraft-cli configs <project> list|add|update|copy|delete|run`
    lets agents manage them without JSON.
    ~~Remaining: no before-launch tasks, no templates, no "store as project file" choice, no
    per-configuration debugger options~~ (RC, 2026-10-15: see item 51). Remaining: before-launch
    tasks run one after another (a "Run Another Configuration" that never ends, like a server,
    holds the launch until it is stopped); no "Show this page", "Activate tool window" or "Allow
    multiple instances" options; RustRover's own `.run/*.run.xml` files are not imported.
12. ~~Test results show as a summary + console~~ (M6, 2026-10-13: test tree beside the Run
    console for cargo/libtest, pytest (live `-v` lines + JUnit report), CTest and `zig test`, with
    per-test output, failure points and navigation, Rerun Failed Tests, Show Passed/Ignored, sort by
    duration, previous/next failed, test history in `.codecraft/test-history.json`, export/import
    (JSON, JUnit XML), Run with Coverage via `cargo llvm-cov` / pytest-cov, Coverage tool window,
    gutter coverage marks, Manage Coverage Reports). ~~Rust test locations come from a
    module-path walk, not rust-analyzer runnables; no jest/vitest parser; the coverage table has
    no sorting~~ (RC, 2026-10-15: see item 51). Remaining: libtest prints no per-test durations on
    stable (only with `--report-time`, nightly), so cargo tests show suite durations only; `zig
    build test` cannot rerun only the failed tests; no branch coverage view; jest/vitest trees
    fill when the run ends (no live progress) and `describe` blocks show as `a › b` names rather
    than nested nodes.
13. ~~Settings dialog covers a handful of options~~ (M8, 2026-10-13: searchable tree with
    Appearance (theme Dark/Light/High Contrast, UI font size), Keymap (editor), Editor
    (General, Font, Color Scheme with a token editor for user schemes, Code Style, Live
    Templates list), Languages & Frameworks › Rust, Version Control › Commit Message Generation
    and Tools › AI Agents; Apply/OK/Cancel over an engine-side draft; `settings.get/set/list/
    reset` validate keys and values; View › Quick Switch Scheme (Ctrl+`) switches scheme, keymap
    and theme). ~~Code Style has only the tab size; no font family choice; Live Templates are
    read-only in Settings~~ (M13 track ST, 2026-10-14: Code Style per language with
    `rustfmt.toml` and `.clang-format` options and a formatter preview, editor font family from
    the system's fonts, editable live templates; see 50); ~~show-whitespace is a setting the
    editor does not paint yet~~ (M10, 2026-10-13: spaces as dots and tabs as arrows in the
    `whitespace` colour token; `whitespace_mode` all / leading_trailing / trailing; View › Active
    Editor › Show Whitespaces); ~~colour schemes cannot be imported/exported as files~~ (ST:
    CodeCraft JSON export/import and `.icls` import). Remaining: see 50.
14. ~~No file watching~~ (M3: FSEvents/inotify watcher reloads unmodified files and refreshes the tree and Git).
15. ~~Reformat with rustfmt replaces the whole document~~ (M4, 2026-10-13: only changed lines are
    replaced and carets keep their token through whitespace changes).
16. ~~Lazily filled RustRover submenus (Tools › Rust, Edit › Find Usages, Code › Folding…) were not
    captured by the menu observation~~ (2026-10-13: captured, and every core item is live; see 27).
    Still empty: View › Active Editor, Git › Current File and Run › Test History (they need an
    open editor or test runs in RustRover), so their items stay in the shell's EXTRA table.

## Low

17. ~~No IME pre-edit (composition) rendering; committed text works~~ (M10, 2026-10-13: the
    pre-edit is drawn underlined at the caret without touching the document, the caret follows
    the IME's active range, the commit is typed as one edit, and the IME cursor area is the
    caret so the candidate window opens there). Remaining: `DeleteSurrounding` is ignored.
18. ~~Project view lacks drag and drop, delete and rename operations~~ (M7, 2026-10-13: Rename/Move/
    Copy/Safe Delete in the context menu and on F6/F5/Cmd+Backspace, drag and drop onto directories,
    `.rs` renames update `mod` declarations through rust-analyzer). Remaining: External Libraries;
    moving a `.rs` file to another directory does not move its `mod` declaration.
19. No macros. ~~Live templates~~ (M3b, 2026-10-13: Tab expansion, Cmd+J, Surround With, Save as
    Live Template, user templates in `~/.codecraft/templates.json`). ~~No bookmarks, TODO tool
    window or local history~~ (X, 2026-10-13: bookmarks with F3, mnemonics with Alt+F3 (0–9, A–Z,
    Ctrl+digit to jump), Cmd+F3 popup, next/previous in the file, descriptions, gutter marks, the
    Bookmarks tool window, following edits through the document's change log, saved in
    `.codecraft/bookmarks.json`; the TODO tool window (TODO/FIXME in comments by the language's
    lexer, ignore rules respected, scanned on a worker thread, open files live while it is shown,
    files changed on disk rescanned); File › Local History (Show History, for Selection, Project
    History, Recent Changes, Put Label…) with snapshots on save and on external change in
    `.codecraft/local-history` (5 days, 64 MB, 2 MB per file), a diff view and Revert (undoable
    when the file is open); scratch files (Shift+Cmd+N, language chooser, File › Scratches) in
    `$CODECRAFT_HOME/scratches`). ~~The TODO patterns and filters are not configurable~~ (M13
    track ST, 2026-10-14: Settings › Editor › TODO patterns (regex, case sensitivity) and
    filters, a Filter dropdown in the TODO tool window; live templates editable with variable
    expressions). Remaining: bookmarks are lines only (no file/folder bookmarks, groups or drag-and-drop ordering);
    bookmarks of files renamed outside CodeCraft are lost; local history does not track
    renames/deletions or directory-level history, and times show as relative or UTC; scratch
    files are not shown in the Project view (Scratches and Consoles).

## M2 follow-ups (2026-10-12)

20. Ask mode for Claude Code and Codex needs the `claude-code-acp` / `codex-acp` adapters (not
    installed here); Gemini and Grok speak ACP natively. Grok's `streaming-messages-json` stream
    format is parsed leniently (no recorded sample yet).
21. ~~Gutter ▶ run/debug icons exist only for Rust~~ (2026-10-13: C/C++ `main`, Python
    `if __name__ == "__main__":` and pytest tests in test files, Zig `pub fn main` and `test`
    blocks, jest/vitest `test`/`it`/`describe` in `*.test.*`/`*.spec.*`/`__tests__` files,
    running vitest/jest (`-t name`) or `node --test`). Remaining: the icon runs on click (no
    Run/Debug menu); JS/TS tests cannot be debugged from the gutter; C `main` detection is a line
    scan.
22. Python and TypeScript language servers are not installed on this machine
    (`pip install basedpyright`, `npm i -g typescript-language-server typescript`); CodeCraft
    shows install hints and keeps highlighting/run working. (M14 track CA, item 54: Install
    basedpyright — `analysis.installTool {tool: "basedpyright", confirm: true}`, a button in the
    Inspection Results and on Settings › Editor › Inspections — runs `uv tool install` into
    `$CODECRAFT_HOME/tools`, never globally, and Inspect Code uses that copy after the project's
    and `PATH`'s.) (M15 track EA, item 57: the managed `basedpyright-langserver` is the Python
    language server when the project's virtualenv has none, before `PATH`; Settings ›
    Languages & Frameworks › Python chooses the server (`auto`, basedpyright, pyright, pylsp, ty,
    none) and the type checking mode; the status bar offers Install basedpyright when Python files
    have no server, and the server restarts on the managed copy once installed.) Remaining:
    TypeScript is unchanged; the managed basedpyright was exercised with a stand-in binary only
    (no real basedpyright or uv run here).
23. ~~Database: no in-grid editing yet; TLS for PostgreSQL is not supported~~ (2026-10-13: tables
    with a primary key are editable in the grid: edit a cell in place (double-click/Enter/F2, Set
    NULL), add and delete rows, pending changes highlighted, Revert, Preview SQL, Submit as one
    transaction (a stale row rolls everything back) and reload, all through `db.editCell`/
    `db.addRow`/`db.deleteRows`/`db.revertChanges`/`db.previewChanges`/`db.submitChanges`/
    `db.getChanges`; PostgreSQL TLS via the platform TLS stack with `sslmode`
    disable/prefer/require/verify-ca/verify-full, `sslrootcert` and client certificates
    (`sslcert`/`sslkey`, PKCS#8 PEM)). 2026-10-16 (track DQ, item 64): console query results of
    one table with a primary or unique key are editable too, and values are bind parameters.
    Remaining: no PostgreSQL TLS on Linux (needs OpenSSL), no MySQL TLS.

## M3b editor depth (2026-10-13)

24. Soft wrap, column selection (Shift+Cmd+8, Alt+drag), breadcrumbs, the navigation bar
    (Cmd+Up), live templates, Unwrap/Remove, Complete Current Statement, Auto-Indent Lines,
    Move Element Left/Right, Next Edit Location and Cyclic Expand Word landed. ~~Wrapped rows do
    not keep the line's indentation; box selection has no virtual space~~ (M10, 2026-10-13:
    continuation rows are indented by the line's leading whitespace, at most half the row width,
    with caret motion, clicks and painting agreeing; box carets past short line ends are drawn
    at their virtual column and typing pads those lines with spaces in one undo step. Custom
    folding regions (`// region`/`// endregion`, `#region`, `<editor-fold>`, `#pragma region`)
    fold like other ranges, and Navigate › Custom Folding… (Alt+Cmd+.) lists them). Remaining:
    Backspace/Delete in virtual space and Shift+arrows past line ends without column mode; no
    "use original line's indent" setting (always on); live template variables have no expressions (`completeSmart()`,
    `suggestVariableName()`); breadcrumbs and Unwrap/Remove are lexical (no LSP document
    symbols); Auto-Indent Lines covers brace languages only; Optimize Imports for Rust
    (2026-10-13) sorts single-line `use` groups and applies rust-analyzer's "Remove all unused
    imports" over the file, but does not merge imports; no live template settings page (edit
    `templates.json`).

## M10 menu sweep (2026-10-13)

25. The cheap remaining menu items are live (track F): View › Tool Windows › Database Changes
    (pending grid edits of every open table with Submit/Revert per table and for all);
    Recently Changed Files (modified buffers, then files by their latest Local History
    snapshot) and Recent Changes (Alt+Shift+C); Compare With… (file chooser or Browse…, side-by-
    side diff) and Compare with Clipboard (selection or file); Quick Type Definition (LSP
    `typeDefinition` in a popup); Context Info (Ctrl+Shift+Q: header lines of the enclosing
    items); Run › Stop Background Processes… (Shift+Cmd+F2: runs, debug session, language
    servers, agents, database queries, Git operation), Show Running List, Window › Processes ›
    Show/Auto Show; File Properties › File Encoding (UTF-8, UTF-16 LE/BE, ISO-8859-1 detected
    on open, kept on save, Reload or Convert; the status bar shows it), Add/Remove BOM (the BOM
    survives saves), Make file read-only (toggles the file's write bits and the editor),
    Associate with File Type… (glob → language, in settings); Power Save Mode (no completion
    auto-popup, semantic tokens/inlay hints, check on save or live TODO scan; status bar badge);
    Export › Files or Selection to HTML… and Print… (highlighted HTML in the theme's colours,
    opened in the browser to print); New › Python Package; New Projects Setup (opens Settings /
    Edit Configurations); Edit › Fill Paragraph (comments and plain text, Settings › Code Style ›
    Hard wrap at, default 100); Git › GitHub/GitLab › Manage Accounts… (`gh`/`glab auth status`
    with a login hint; login is never run). Remaining: other save paths (agent and refactoring
    writes, the IDE server) still write UTF-8 without a BOM; UTF-16 without a BOM is detected
    only for mostly-ASCII text; no other encodings (Shift-JIS, Windows-1252…); a language
    association does not move an already-open file to a different language server until it is
    reopened; Print has no page setup (the browser prints); the tab limit closes the leftmost
    tab, not the least recently used; menus show no checkmarks for Power Save Mode / Auto Show;
    Compare with Clipboard reads the system clipboard on macOS only (elsewhere CodeCraft's own
    last copy); Settings for New Projects edits the global settings (there are no per-project
    defaults).

## M10 inspections (2026-10-13)

26. Code › Inspect Code…, Code Cleanup…, Analyze Stack Trace or Thread Dump… and Rearrange Code
    are live (track D). Inspect Code asks for a scope (whole project, uncommitted files from the
    Git status, the current file or its directory; `{scope, path, tools}` for agents) and runs
    on a worker thread (Stop kills the process group): Rust through `cargo clippy
    --message-format=json --all-targets` (cargo check when Settings › Rust turns Clippy off, or
    when Clippy is not installed, with a hint), plus ruff, ESLint (project `node_modules/.bin`
    first), clang-tidy (`-p` with a `compile_commands.json`) and `zig fmt --check` when installed
    and the scope has files for them. View › Tool Windows › Inspection Results: a tree by
    inspection (most severe first) → file → problem with severity filters, Rerun/Stop, a
    description panel (rustc's rendered diagnostic, the lint's docs link), double-click to jump.
    Quick-fixes come from rustc/Clippy suggestions (multi-span; maybe-incorrect ones marked),
    ruff fixes (safe/unsafe), ESLint fixes and suggestions, and `zig fmt` (whole-file reformat);
    they become an LSP `WorkspaceEdit` applied through the refactoring preview (single-file fixes
    at once, "Fix all 'lint' problems" and Fix All previewed; overlapping fixes are left for a
    rerun; files edited since the inspection refuse fixes; the other problems of a fixed file
    move with the edit). Suppress: `#[allow(lint)]` on the enclosing Rust item, `# noqa: CODE`,
    `// eslint-disable-next-line rule`, `// NOLINT(check)`. Code Cleanup applies every
    machine-applicable fix of the scope, then rustfmt / ruff format / zig fmt, as one preview.
    Analyze Stack Trace (paste box prefilled from the clipboard) recognizes Rust panics and
    backtraces, Python tracebacks, Zig and sanitizer traces and JavaScript stacks; file locations
    are links resolved against the project, library frames dimmed. Rearrange Code sorts a Rust
    file's top-level items (use, mod declarations, macro_rules!, consts, statics, types, traits,
    impls, fns, inline mods) in the preview. ~~RustRover's own inspections (its inspection
    profiles, severities editor, "Inspect Code" for a custom scope, offline/exported results) are
    not reproduced; clang-tidy fixes (`--export-fixes`) are not read~~ (M14 track CA, item 54:
    inspection profiles with per-analyzer and per-rule switches and severities on Settings ›
    Editor › Inspections, custom glob scopes, JSON/SARIF/HTML export and JSON/SARIF import,
    clang-tidy's exported fixes as quick-fixes, rust-analyzer's own diagnostics as an analyzer).
    Remaining: no RustRover-native inspections beyond rust-analyzer's and the external tools';
    clippy always checks the whole workspace (results are filtered to the scope); the Rust
    suppression is a line-based heuristic (innermost item by indentation); findings are not shown
    as editor highlights; Code Cleanup has no profile of what to apply; Rearrange
    Code does not reorder items inside `impl`/`mod` bodies and refuses files with item-level
    macro invocations; Analyze Stack Trace has no thread-dump view (Java-style dumps are plain
    text) and opens in its own window instead of a Run tool window tab.

## M10 newly observed menus (2026-10-13)

27. The items of RustRover's lazily filled submenus are live (track G); core menu parity is
    192/192. Commands that existed under our own ids now use the catalog id and keep the old one
    as an alias (`commands::ALIASES`; `Registry::get`, `execute`, `enabled`, shortcuts and saved
    keymap overrides resolve it): `edit.paste` → `edit.paste.paste`, `edit.bookmarks.next/
    previous/show/gotoMnemonic` → `…nextLineBookmark/previousLineBookmark/showLineBookmarks/
    goToMnemonic`, `run.debuggingActions.resume/pause` → `resumeProgram/pauseAllPrograms`,
    `code.folding.toggle` → `toggleFolding`, `code.reformat{File,CargoProject}WithRustfmt` →
    `tools.rust.…` (the Code menu's items resolve to them), `view.hideAllToolWindows` →
    `window.activeToolWindow.hideAllWindows`; the menus' EXTRA entries they duplicated are gone.
    New: Edit › Paste › Paste from History… (a 100-entry ring of copies, cuts and outside pastes
    in a chooser at the caret) and Paste as Plain Text (never whole-line); Edit › Find Usages ›
    Show Usages (popup), Find Usages in File and Highlight Usages in File (`documentHighlight`,
    else the identifier's whole-word occurrences; highlights stay until Escape or an edit),
    Next/Previous Highlighted Usage, Recent Find Usages (the last 10 searches) and Find Usages
    Settings… (project or current file, include test code; applied to Find Usages);
    View › Appearance: Presentation Mode (editor font `presentation_font_size`, bars and tool
    windows hidden, full screen), Distraction Free Mode, Full Screen, Zen Mode, Compact Mode,
    Zoom IDE… (whole-UI zoom 50–300% with a −/+/Reset popup), Toolbar, Navigation Bar (Top, In
    Status Bar, Don't Show, Show Members), Tool Window Bars, Status Bar and the 17 Status Bar
    Widgets (persistent toggles; painted: status text, Rust external linter, line:column, language
    services, line separator, encoding, Power Save, column selection mode, indentation, Git branch,
    read-only, memory indicator); menus show checkmarks and "Exit …"/"Current: N%" labels in both
    menu bars; Code › Folding: Expand/Collapse Recursively, Expand (All) to Level 1–5, Expand/
    Collapse Doc Comments, Fold Selection / Remove Region, Fold Code Block; Run › Debugging
    Actions: Resume/Pause/Stop All Programs, Force Step Over, Smart Step Into, Force Run to
    Cursor, Show Execution Point; Window › Active Tool Window › Hide Active Tool Window, Hide Side
    Tool Windows, Jump to Last Tool Window; Window › Notifications › Close First/Close All.
    Window › Merge All Project Windows is out of scope (macOS window tabs; project windows are
    egui viewports). Remaining: no inline (single-line) folds for Fold Selection, and folds stay on
    their start lines when lines are inserted above; Force Step Over / Force Run to Cursor do the
    plain step (DAP cannot ignore breakpoints); ~~Smart Step Into does the plain step~~ (M14 DBG:
    a chooser of the line's calls, DAP `stepInTargets` or LLDB `thread step-in --step-in-target`,
    item 53);
    File System Sync, Aggregator, Grid Position, JSON Schema and Rust Resolve Context widgets are
    toggles without a widget; Find Usages' test filter goes by path (not `#[cfg(test)]` modules);
    the "All Programs" actions act on the one debug session CodeCraft runs; Active Tool Window's
    tab, maximize and resize actions, Layouts, Tasks & Contexts, Reset Frame and Compile and
    Reload Modified Files are not implemented.

## M11 suite features, Docker, SSH and remote (2026-10-13)

28. Debugger depth (track A): Memory, Disassembly and Registers tabs in the Debug tool window,
    watchpoints from the Variables view, an LLDB console with history, core-dump and remote
    (`gdb-remote`) debugging from Run › Debug…, Code › Show Assembly. Xcode's lldb-dap (lldb-1600)
    lacks `readMemory`/`writeMemory`/`dataBreakpointInfo`/stepping granularity and misaligns
    `disassemble`, so CodeCraft checks the adapter's capabilities and falls back to LLDB console
    commands. Remaining: ~~core-dump and remote debugging are not run configuration kinds~~ (M14
    DBG: Remote Debug and Core Dump configuration kinds, tested end to end with debugserver and an
    LLDB-saved core, item 53); the console disassembly fallback shows only the current function; watchpoints last for the
    session (no conditions or hit counts); older consoles need `p`/`expr` for expressions; no
    search in the Memory view and bytes are edited through a hex field; Show Assembly has no
    source-to-asm mapping, LLVM IR/MIR views or target choice; on this machine only the console
    fallbacks run against a real adapter (native DAP paths are tested with a scripted adapter).
29. Database depth (track B): query history and saved queries, parameter prompts, Explain Plan /
    Explain Analyze trees, filter row, transposed view, value viewer, selection aggregates, Copy
    As / Export (CSV, TSV, JSON, SQL INSERT, Markdown), CSV/TSV/JSON import, data source colour,
    read-only, production confirmation, manual commit, SSH tunnels. Remaining: no DuckDB (needs a
    new dependency); the value viewer decodes PNG only; in Execute All, a positional `?1` shares
    one value across statements; plans are a tree only (no diagram, comparison or collapsing);
    MySQL/MariaDB explain parsing is tested on fixtures only; the transposed view shows the first
    1000 records read-only; import has no type conversion or "new table"; manual commit is per
    data source, not per console; the production guard classifies statements by keyword; in
    SQLite manual mode an open console transaction can make grid submits wait for the 5 s busy
    timeout.
30. HTTP Client (track H): `.http`/`.rest` files with environments, file and dynamic variables,
    gutter ▶ per request, responses and history in Services › HTTP Requests, cURL conversion both
    ways, Postman import, highlighting and completion. Remaining: response-handler and
    pre-request scripts (`> {% %}`, `< {% %}`) are shown but never run; no Auth Configuration or
    OAuth2 `$auth.token`; HTTP/1.1 only (no WebSocket, gRPC, GraphQL request types), no cookie
    jar, proxy or client certificates, and a running request can't be cancelled; the
    environment choice is global and lives in Services (no `.http` editor toolbar); `<>`
    previous-response references are skipped; Postman scripts, OAuth/digest and environment
    files aren't imported; no `.http` icon in the Project view.
31. Docker (track D): Services › Docker (contexts, containers, Compose projects, images, volumes,
    networks; start/stop/restart/pause/remove, streamed logs, inspect, exec in a Terminal tab,
    prune), Dockerfile and Docker Compose run configurations with gutter ▶, Docker as a run
    target, Dev Containers, Docker Registry login status, Dockerfile highlighting. Remaining: no
    dialogs for adding a TCP/SSH Docker connection or container options; pull/build/compose
    output appears when they finish; no per-service Compose actions or logs, no volume or
    container file browser; no registry browsing or push; Dev Containers ignore features, mounts,
    customizations and hooks other than `postCreateCommand`, and Compose-based ones need the
    `devcontainer` CLI; Dockerfile run configurations take one command field; no Dockerfile
    completion or inspections. M16 track RT (item 62) closed the run-target part: Docker images,
    running containers and Compose services (`docker compose run`) now debug (debugpy,
    gdbserver/lldb-server), test and profile, not only run, with the mount mapped back.
    Engine socket (2026-12-17): with a local connection the panel uses the Docker Engine API
    (`codecraft-containers`: endpoint discovery, a small HTTP client over the socket, multiplexed
    streams) for lists, actions, inspect, logs and pulls, reloads on engine events instead of
    polling, and shows live CPU/memory (`docker.stats`, `docker.engines`); the `docker` program
    stays for Compose, exec terminals and remote contexts, and is also looked up in
    `~/.codecraft/engine/bin`. Sandboxes (`sandbox.*`): the light one (Seatbelt / bubblewrap:
    writes only to the tree, secrets hidden, network off by default) for commands and for agent
    jobs (`agent.start {sandbox}`, the agents setting), and container sandboxes (tree mounted at
    the same path, no network, capped resources, no privilege escalation). Remaining: the
    CodeCraft engine itself is merged (`vm/`) and started/stopped from the panel (`docker.engine.*`); a network allow-list (crates.io, npm,
    GitHub) instead of on/off; snapshots and rollback of a sandbox; Ask-mode (ACP) agents are not
    sandboxed; container exec terminals still need the `docker` CLI; Windows named pipes.
32. SSH and remote (track S): SSH servers from `~/.ssh/config` plus `$CODECRAFT_HOME/ssh.json`
    (keys/agent only), Start SSH Session, all of Tools › Deployment (upload, download, sync with
    preview, compare with deployed, automatic upload), File Transfer and Remote Host tool
    windows, SSH as a run target, SSH tunnels for data sources, File › Remote Development… (a
    mirrored local copy with automatic upload). Remaining: Automatic Upload shows no menu
    checkmark; the scp fallback ignores exclusions and has no sync preview; rsync/scp remote
    paths are limited to a safe character set; stopping an SSH run doesn't stop the remote
    process; tunnels connect through 127.0.0.1, so PostgreSQL `verify-full` fails its hostname
    check; the SSH run target's server is a text field; Remote Host has no drag and drop or
    multi-select; `Match` blocks in `~/.ssh/config` aren't evaluated; BatchMode means no password
    or passphrase prompts (accept host keys once via Start SSH Session); Remote Development has no
    remote language server or automatic remote file watching; no WSL. M17 (partial, item 69)
    opens the mirror in a new window and adds explicit conflict-preserving refresh.
    M16 track RT (item 62): SSH targets now debug (debugpy / gdb-remote over `ssh -L`), test
    (reports copied back) and profile (snapshots copied back) with the deployment mapping, and
    the target's Python interpreter is chosen per configuration (the server field is still text
    in Edit Configurations; Manage Targets saves named targets).
33. Python (track Y): interpreter detection (venv, uv, poetry, conda, pyenv, system), a status-bar
    interpreter switcher and Create Virtualenv driving runs, debugpy, pytest and the language
    server; the Python Packages tool window; an "Install package" quick-fix; the Python Console
    with a Variables view; mypy/pyright in Inspect Code; Django/FastAPI/Flask run configurations;
    doctest runs; Create setup.py / Run setup.py Task. Remaining: doctest output isn't parsed into
    the test tree; console interrupt is Unix-only and children of console code survive Stop; no
    console completion or debug-console switching; the Variables view doesn't expand objects;
    package search filters installed packages only (no PyPI search); no pipenv, hatch, Windows
    registry or WSL interpreters (~~remote or Docker~~: M16 RT, item 62); the install quick-fix needs a running Python
    language server; mypy/pyright findings offer suppression only; Create setup.py has no dialog.
34. Profiler (track P): Run › Profile (samply, `perf` on Linux, py-spy for Python), Attach
    Profiler to Process…, Open Profiler Snapshot (samply/Firefox, Gecko, speedscope, collapsed
    stacks, `perf script`, DTrace; gzip), and a Profiler tool window with flame graph, call tree,
    method list and thread filter. M14 track PF (item 55) closed: Cargo and CMake configurations
    are built first and only the program is recorded; the Run window's Stop stops a recording
    like Ctrl+C; xctrace (macOS) and `sample`/`atos` reports are symbolicated to file:line;
    timeline, memory profiling and snapshot diff exist; macOS attach works through xctrace.
    Remaining: samply's `--save-only` snapshots are symbolicated by CodeCraft since M15 (item
    59: `atos`/`addr2line`, samply's presymbolication file) but not from separate symbol
    servers or `.dSYM`/`debuglink` files the tools don't find; snapshots are parsed whole into
    memory; ~~no profiling on Docker/SSH targets~~ (M16 RT, item 62); no Chrome trace
    format; py-spy needs root on macOS; speedscope files with mixed units keep only the first
    unit's profiles (memray's: the bytes, not the allocation counts).
35. SQL in Rust strings (track Q): SQL detected in sqlx/diesel/rusqlite/postgres calls and after
    `// language=SQL`, highlighted, completed from the chosen data source (alias-aware) and
    checked for unknown tables/columns; an SQL formatter for `.sql` files, consoles and injected
    strings. Remaining: no Settings page for SQL (`sql.settings`, `sql.chooseDataSource`,
    `.codecraft/sql.json`); detection is by call name, so SQL built with `format!` or
    concatenation isn't found; column checks skip subqueries, table functions and CTEs, and
    there are no quick-fixes; each edit re-scans the whole Rust file; the formatter doesn't wrap
    by width and keeps CASE and select lists inline; completion has no SQL functions or join
    conditions.
36. Tests and per-user files: `Session::isolate_home(dir)` keeps scratches, templates, profiler
    snapshots, query history and SSH state under `dir`; the panic-hunting test uses it (an early
    M11 run had written HTTP scratch files and a profiler list into `~/.codecraft`). New
    per-user files must be added there.

## Generated run configurations (2026-10-14)

37. Run › Edit Configurations › Generate proposes editable configurations for the project's
    entry points, per ecosystem and per sub-project (`backend/`, `web/`, …): Cargo binaries and
    tests; Django, FastAPI, Flask and Streamlit apps, `__main__` packages, `[project.scripts]`,
    `if __name__ == "__main__"` scripts with an entry-point name (`main.py`, `app.py`, `run.py`,
    `cli.py`, `server.py`) and pytest, never one per Python file; CMake/Meson executables, CTest,
    `make`/`make run`/`make test`, or the sources that define `main()`; `build.zig` steps or `zig
    run src/main.zig`; npm `dev`/`start`/`test`/`build`; Go `package main`; compose/Dockerfile.
    Proposals are ticked in a list (already configured ones are marked) and added to the draft.
    "Ask an agent" sends the detected list to Claude Code/Codex/Grok/Gemini (Ask mode when
    available, so anything beyond reading needs approval) and shows its JSON reply as proposals,
    after validation. The desktop app generates once when a project without
    `.codecraft/run-configurations.json` opens (Settings › Build, Execution, Deployment › Run
    Configurations). Remaining: detection is heuristic (three directory levels, file heads, no
    Python import graph); CMake binaries are assumed under `cmake-build-debug/<subdir>/` (no
    `RUNTIME_OUTPUT_DIRECTORY`); an agent in Auto mode (backends without Ask) is only told not
    to change files. Python and npm configurations that run in a sub-project use its own
    virtualenv and lockfile unless the project has a selected interpreter.

## M12 (2026-10-14)

38. Agent sessions (track AG): every agent job is saved per project under
    `$CODECRAFT_HOME/agent-sessions/<project key>/` (prompt, feed, status, cost, the backend's
    session id, review state), listed in the Agents tool window after a restart (running ones as
    Interrupted) and resumable (`claude --resume`, `codex exec resume`, ACP `session/load`, else a
    transcript seed). ~~Two windows on one project don't see each other's live jobs; a failed
    `claude --resume` isn't retried with the transcript; pruning leaves worktrees behind; no
    search, filter or export in History~~ (M13 track SR, 2026-10-15: item 49). Remaining:
    Gemini's `--resume` argument wasn't checked against a real CLI; sessions are per project root
    (feedback jobs on CodeCraft's own source appear only when that folder is open);
    opening/renaming reads the file synchronously (≤ 2 MB); a job running in another window is
    listed but can't be followed live from this one (its feed shows after it ends).
39. SQL editor and explorer (track DC): Go to Declaration, Quick Documentation, Find Usages,
    Rename and quick-fixes in SQL (files, consoles, Rust strings); inspections (UPDATE/DELETE
    without WHERE, INSERT count mismatch, SELECT * in views, unused alias/CTE, ambiguous column,
    unresolved names) with `-- noinspection`; `.sql` files attached to a data source and schema,
    run whole with stop/continue/ask and an execution log; Go to Database Object (⌥⇧⌘O);
    explorer filter, schemas to introspect, counts, routines, node refresh; pinned result tabs;
    SQL live templates. Remaining: analysis is lexical (subqueries flattened; the ambiguity check
    is single-level; unqualified usages may over-match; no SQL in Python/TypeScript strings);
    PostgreSQL/MySQL DDL is generated (no checks, sequences, triggers, partitions, grants);
    routines come from information_schema without parameter lists; scripts take parameters only
    via `params` and keep logs in memory (last 20); Go to Database Object has no menu item
    (RustRover has none).
40. Database transactions and data tools (track DB): the grid submits inside an open transaction
    with a savepoint (it used to commit the user's transaction), COMMIT of a failed PostgreSQL
    transaction reports the rollback, the transaction state comes from the server, grid submit
    errors name the failing row; Auto/Manual mode and isolation per console or data source, a
    transaction indicator, and a Commit/Rollback/Cancel guard on disconnect, closing a console or
    the project, and quit; query timeout and real cancel; keep-alive and safe reconnect (reads
    retried once, writes and transactions never); Compare Data with a sync script; pg_dump /
    mysqldump / SQLite dump and restore; streamed export; full-text search. Remaining: editing
    only a data source's name still asks; MySQL transaction state is tracked from statements and
    MySQL is untested here (no server); the client-side timeout covers the time to the first
    rows; Compare Data keeps 5,000 differences per kind and needs keys that sort alike on both
    sides; no live progress for psql/pg_restore input; tool paths only per data source;
    full-text search is LIKE/ILIKE without full-text indexes or paging; exported INSERTs can't
    target another dialect. 2026-10-16 (track DQ, item 64): running a Compare Data sync script,
    imports and full-text search bind their values (the script written to a file or copied
    keeps literals).
41. Database schema tools (track DA): Create/Modify Table with a live SQL preview (PostgreSQL and
    SQLite in one transaction, SQLite via a rebuild that keeps views, triggers and foreign keys;
    MySQL statement by statement with exact reporting), Drop/Rename/Truncate with preview, SQL
    Generator and Copy DDL, an ER diagram (layout, zoom, pan, drag, PNG/SVG), Compare Schemas
    with a migration script, and column renames that update the project's `.sql` files.
    Remaining: MySQL/MariaDB DDL is checked by unit tests only (no server here) and functional
    indexes there are left out of the editable definition; SQLite can't rename views/indexes or
    drop a foreign key in place, and generated columns aren't kept by a rebuild; trigger/view
    rewrites after a column rename are token-level, and nested PostgreSQL views still block type
    changes; Compare skips routines, sequences, triggers, grants and partitions (cross-dialect
    views copied with a warning); the `.sql` rename is a heuristic and skips SQL in Rust
    strings; the ER diagram has no saved layouts, view nodes, cross-schema edges or notations,
    and PNG export needs the window (SVG works headless); the table dialog doesn't load the
    columns of a foreign key's target until that table is expanded.
42. Rust depth (track RS): Show Recursive Macro Expansion (rust-analyzer `expandMacro`, rustfmt),
    Cargo.toml crate/version completion and "newer version" inspection from crates.io (cached,
    quiet offline, only on in the desktop app), update fixes and Update All Dependencies, a Rust
    REPL on evcxr, cargo audit / cargo deny in Inspect Code; rust-analyzer's postfix completion
    verified. Remaining: no single-step expansion (rust-analyzer only expands recursively); the
    installed rust-analyzer returns nothing for built-in derives; offline crate-name completion
    only knows crates seen before (no `~/.cargo/registry` scan); ~~no Settings page for lookups
    (`rust.cargo.setCratesIoLookups`)~~ (M13 track ST: Languages & Frameworks › Rust ›
    Crates.io lookups, persisted; the command updates it); multi-line inline tables aren't recognised; the REPL has no
    interrupt and no variables view, and `rust.repl.sendSelection` has no shortcut; advisories
    can't be suppressed from the IDE (use audit.toml / deny.toml).
43. PyCharm (track PY): `.ipynb` notebooks in a notebook editor on a built-in kernel driver for
    the project's interpreter (streams, rich reprs, matplotlib PNGs, `input()`, `!cmd`, interrupt,
    restart; byte-exact round trip), View as DataFrame/Array from the console and notebook
    Variables (paged, sorted, filtered in the process), Ruff/Black/isort for Reformat Code and
    Optimize Imports (also on save), Django/Jinja template highlighting, navigation and tag/filter
    completion, and Python Process Output. Remaining: no Jupyter/ipykernel or remote kernels,
    no cell magics, other kernel languages still run Python; no notebook-level undo, cell drag,
    split/merge or collapsed outputs; HTML output shown as text, no widgets; every cell is laid
    out each frame (slow for very long notebooks); no language-server features inside cells; no
    DataFrame view from the debugger; DataFrame filter is substring-only, no export; formatting
    after save writes the file twice; ~~the formatter setting is free text~~ (M13 track ST: a
    Ruff / Black / auto / none chooser, also on Code Style › Python); templates have no
    automatic completion popup, `{% url %}`/`{% static %}` or variable resolution. ~~Django
    Template is missing from Associate with File Type~~ (ST, 2026-10-14).
44. Editor and IDE (track ED): Search/Replace Structurally (token templates with `$var$`,
    constraints, saved templates), Edit › Macros, Run Inspection by Name, Silent Code Cleanup,
    Configure Current File Analysis, Locate Duplicates, Data Flow to/from Here, offline
    inspection results, Save File as Template / New from Template, Update Copyright, Window ›
    Layouts and Active Tool Window actions, local Tasks & Contexts with time tracking, Markdown
    export to HTML, Presentation Assistant, inline completion from the configured AI provider.
    Remaining: structural search works on tokens (no operator precedence, type or reference
    constraints, no variables inside strings); data flow is lexical (misses shadowing, closures,
    trait dispatch, most pattern bindings); Locate Duplicates compares within one language and
    caps each hash bucket at 64; ~~file analysis levels aren't persisted~~ (M13 track ST:
    `<project>/.codecraft/analysis.json`); tasks have no
    issue-tracker servers or changelists (a branch per task instead); macro shortcuts bypass the
    keymap editor; inline completion only on request, multi-line proposals shown as one line;
    Markdown export is HTML only; ~~no Zig / TypeScript tool windows~~ (RC, 2026-10-15: item 51);
    the "Edit 'Default task'" menu label isn't dynamic yet (`tasks_contexts::edit_label`).
45. CLion (track CL): GoogleTest, Catch2, doctest and Boost.Test in the test runner (gutter runs,
    report files, rerun failed with each framework's filter); CMake presets and profiles driving
    the build directory and a CMake tool window on the File API (reload log, targets, cache,
    CTest, dependencies); Valgrind Memcheck (Linux) with a results tree and XML import;
    ASan/LSan/TSan/UBSan/MSan/HWASan reports structured in the Run tab and a sanitizer option for
    C/C++ configurations; Conan/vcpkg install with the toolchain passed to CMake; Attach to an
    Unstarted Process, Reset Frame, Manage Targets (run targets: local, SSH, Docker). Remaining:
    Catch2/doctest/Boost trees fill when the run ends (no live progress), no Catch2 JSON
    reporter, ~~no gutter Debug for tests or "all tests in file"~~ (RC, 2026-10-15: item 51);
    framework detection relies on includes in a target's sources; CTest names only list and back
    up unconfigured projects; ~~no CMake run configuration kind~~ (RC: CMake Application, item
    51), cache edits need a reload, multi-config generators use the
    first configuration, build presets only for Build, no profile editor, sanitizer flags only
    in Debug/Release; Valgrind is Linux-only Memcheck without suppressions; no Conan/vcpkg
    dependency tree or updates, no vcpkg classic mode; Reset Frame via `thread return` doesn't
    undo side effects; Attach to an Unstarted Process has no run configuration or recent names;
    ~~Manage Targets can't add or edit targets~~ (M16 RT: named targets, item 62) and has no WSL.
46. More data sources (track DD): Microsoft SQL Server (tiberius; SQL auth, TLS, GO batches,
    `sys.*` introspection, `@@TRANCOUNT` transaction state, attention-signal cancel, estimated
    plans), ClickHouse (HTTP; streamed rows, sessions, KILL QUERY cancel, `readonly=2`, no
    transactions), Redis (own RESP client; key browser with SCAN MATCH/TYPE, namespaces, values
    per type with paging, TTL, rename, delete, new keys, production confirmation; command
    consoles) and DuckDB (the CLI). Only Redis was tested against a real server (one the tests
    start); SQL Server, ClickHouse and DuckDB against fakes. Remaining: no MongoDB (the driver is
    too heavy); SQL Server has no Windows/Kerberos/Azure AD auth, named instances need their
    port, no actual plans; ClickHouse has no transactions or grid edits, `ssl=true` needs port
    8443 set by hand, cancel needs the KILL QUERY privilege, sessions expire after 600 s idle;
    Redis TLS only on macOS/Windows, no Cluster/Sentinel/SUBSCRIBE/MONITOR, binary strings
    read-only, no consumer groups, at most 100,000 keys in the browser; DuckDB needs its CLI,
    runs each statement in its own process (no transactions or session state), may lose
    HUGEINT/DECIMAL precision; no Dump for the four new kinds.

## M13 (2026-10-15)

47. Git and GitHub (track VC): changelists in the Commit tool window (a group per list with its
    own Include checkbox, the active list where new changes go, New/Edit/Delete/Set Active,
    Move to Another Changelist, Include Only This Changelist, Commit Changelist, kept in
    `.codecraft/changelists.json` once more than the default list exists), Tools › Tasks &
    Contexts › Add Change List for '<task>' and the dynamic "Edit '<task>'" label; Shelve
    Changes (binary-safe patches per file under `.codecraft/shelf/`, written before the files
    are reverted, invisible to git) with a Shelf tab: preview, Unshelve whole or per file (a file
    changed since merges three ways, conflicts go to the merge view), Unshelve and Keep, Rename,
    Delete; a three-pane merge editor (yours / editable result / theirs scrolling together, »/«
    accept arrows and × ignore per change, a conflict counter, previous/next, Accept Left/Right,
    hand edits in the result count as resolving the changes they touch, Apply, Save with
    Markers); the gutter change popup says Staged / Not staged / Partly staged (index vs `HEAD`
    vs the buffer) and enables Stage/Unstage accordingly; GitHub through `gh`: View Pull
    Requests (Git tool window tab: state/author/label/search filters, details, reviews and
    comments, changed files with their diff, inline review comments read-only, Checkout, Merge
    with merge/squash/rebase and delete branch, Open in Browser), Share Project on GitHub (`gh
    repo create --push`; a plain folder is initialised with a first commit), Sync Fork (`gh repo
    sync`, then fetch) and Create Gist. Remaining: changelists hold whole files (no partial
    changelists of hunks) and unversioned files stay outside them; a hand edit inside a change
    marks it resolved even if conflict markers are left in it; the side panes scroll together
    with the result but are not aligned line by line (no connecting bands), and there's no
    word-level highlighting or syntax colouring in the merge editor; the shelf has no "shelve
    silently", no import of IntelliJ `.idea/shelf` patches and no unshelve into another
    changelist; pull requests: review comments are read-only (no replying, approving or
    requesting changes), the first 100 inline comments and pull requests only, no CI checks or
    timeline, the diff is the raw unified patch (not the side-by-side viewer); Sync Fork updates
    the fork's default branch on GitHub (not the current branch locally); Share asks no questions
    about which files to put in the first commit (it adds everything not ignored); still no
    GitLab API features. GitHub was only exercised against a fake `gh` here.

48. DataGrip follow-ups (track DX): savepoints (Set / Rollback to / Release on the open
    transaction, `SAVE TRANSACTION` on SQL Server, typed ones tracked too) listed in the
    console's transaction indicator and its Savepoint menu, Rollback to Savepoint recovering a
    failed PostgreSQL transaction; the query timeout also sets the server's own limit
    (PostgreSQL `statement_timeout`, re-applied after a rollback undoes it; MySQL
    `max_execution_time`; MariaDB `max_statement_time`; SQL Server `LOCK_TIMEOUT`) and clearing it
    restores the default (`RESET` / `= DEFAULT`; option `server_timeout=off` keeps it client-side);
    the Commit/Rollback/Cancel guard also on closing a project window and on opening another
    project in the window; the introspected tree cached per data source in
    `.codecraft/db-cache/` (git-ignored, keyed by server), shown greyed and offline after a
    disconnect or restart, used by completion and Database Object without connecting, reloaded
    level by level on connect; Run from Caret and Run Selection as a script with the execution
    log (file line numbers, production confirmation runs the same part); schema and table pickers
    in the Data Tools forms (Dump picks tables with checkboxes); every result set of a SQL Server
    batch in its own tab and Create/Modify Table for SQL Server (`sp_rename`, `ALTER COLUMN`,
    named default constraints, `MS_Description` comments, transactional); DuckDB Explain Plan and
    Explain Analyze from the CLI's box drawing; Settings › Languages & Frameworks › SQL (dialect
    per file or folder, default data source per folder or project, SQL in Rust strings) with SQL
    Dialect… and Data Source for File… in the file toolbar; SQLite attached databases
    (`attach.<alias>` options, `db.sqlite.attach`) as schemas in the tree and the schema
    selector; DDL tabs deleted when closed, at shutdown and (other processes' leftovers) at start;
    Redis consoles complete command names and get no SQL inspections or navigation; rename of
    column aliases (ORDER BY / GROUP BY / HAVING uses and `cte.alias` outside a CTE). Remaining:
    SQL Server's later result sets wait while an earlier one over 500 rows still has rows to
    fetch, Create/Modify Table there can't add or drop IDENTITY in place or read existing
    comments, and both are tested against generated SQL and unit fakes only (no server here);
    MySQL/MariaDB savepoints and server timeouts are untested (no server); `max_execution_time`
    covers only SELECTs; the metadata cache keeps up to 50,000 tables per schema and 32 MB per
    data source, and its file is written a few seconds after metadata arrives (a crash in that
    window loses the newest level); DuckDB plans are read from the box drawing (an unusual
    layout shows as raw text) and need the CLI; the file dialect only changes splitting and
    parameters (highlighting and inspections stay generic SQL); attaching a SQLite database has
    no tree menu item (the options field or `db.sqlite.attach`); column alias rename is lexical
    (WHERE uses are left alone, unqualified uses of a CTE column outside it are not renamed).

49. Nothing lost on restart (track SR): hot exit (Settings › Appearance & Behavior › System
    Settings, on by default): every few seconds the text of each modified file and each untitled
    buffer is written to `<project>/.codecraft/unsaved/` (git-ignored; the config directory's
    `unsaved/` when the project is read-only or none is open) as atomic writes on a worker
    thread, only when it changed; quitting, closing a project window or switching projects keeps
    them without asking instead of saving, and the next open brings them back modified (one undo
    step back to the disk text) with a banner: Compare with Disk (the diff view), Dismiss/Keep My
    Changes, Discard. A file changed or deleted on disk meanwhile is flagged and is not saved
    over (Save reports it, closing its tab keeps the changes for next time) until the user keeps
    or discards; kept files go once saved, reverted, closed or discarded; 16 MB per buffer, 200
    buffers and 128 MB per project; a buffer still live in another window is never restored
    twice; `hotExit.state`/`keepNow`/`restore`/`compareWithDisk`/`keepChanges`/`discard`. With
    hot exit off, quit saves as before. View › Active Editor › Soft-Wrap is per tab; it and
    column selection mode are saved with the tab. The main window's position and each project
    window's position and size (per project) are restored. Agent sessions: a running job keeps
    a heartbeat lock next to its session file, so another window (or process) on the project
    lists it as running, refreshes until it ends, and never opens, deletes or cleans it up; a
    resumed turn that fails before any output (`claude --resume` whose store was cleared, also
    `codex exec resume`) runs again in a new session seeded with the transcript; History has
    search (title, first prompt, agent, branch, date), status and agent filters and Export
    (Markdown or JSON, one session or the filtered list, `agent.sessions.export`); Clean Up
    (`agent.sessions.cleanup`) lists interrupted sessions and sessions older than 30 days with
    the review worktrees CodeCraft created for them, asks, then removes them (or only the
    worktrees); worktrees it did not create are never touched, and the automatic count/size
    pruning now skips sessions whose worktree still exists. Remaining: no editor-group restore
    for untitled buffers' original tab position (they reopen in the focused group); no "save
    before closing?" prompt for untitled buffers when hot exit is off (they are lost, as before);
    the conflict check uses the file's modification time (a tool that rewrites a file and
    restores its mtime goes unnoticed); kept buffers of files outside the project come back with
    the project that kept them; Clean Up's age is fixed at 30 days in the UI (`days` param for
    agents); a session running in another window can't be followed live; window positions are
    not checked against the connected displays.

50. Settings and keymaps (track ST): Code Style per language: Rust edits the project's
    `rustfmt.toml` / `.rustfmt.toml` (max_width, hard_tabs, tab_spaces, edition, newline_style,
    use_small_heuristics, reorder_imports/modules, shorthand options, merge_derives and the
    nightly imports_granularity, group_imports, wrap_comments, …) line by line (comments and
    other keys kept), C/C++ the `.clang-format` basics (BasedOnStyle, IndentWidth, TabWidth,
    ColumnLimit, UseTab, BreakBeforeBraces), both written on Apply/OK with a preview formatted
    by rustfmt / clang-format on a worker; tab, indent and "use tab" per language used by the
    editor (Tab, Reformat over LSP, box selection, the status bar); Python's formatter as a
    Ruff / Black / auto / none chooser. Editor › Font lists the system's font families (font
    directories scanned on a worker reading only the `name`/`post`/`OS/2` tables; monospaced
    only unless asked), loads the chosen family's file on a worker, checks it with the
    renderer's own parser (`skrifa`, already in the tree through epaint, now a direct
    dependency of ui-egui) and puts it first in the monospace family with the defaults as
    fallbacks; broken or missing fonts fall back with a note. Live Templates are editable:
    add/edit/delete, enable/disable, contexts per language, variables with expressions
    (`fileNameWithoutExtension()`, `snakeCase(NAME)`, `date()`, …), defaults and "skip if
    defined", built-ins changed through user copies with Restore Defaults, saved to
    `$CODECRAFT_HOME/templates.json`. Colour schemes export/import as CodeCraft JSON and import
    an `.icls` file the user has (known attribute keys mapped to our tokens, the base from the
    parent scheme or the background). Keymaps: user copies with a parent (overrides inherit),
    two-stroke chords (`Cmd+K Cmd+C`) recorded with "Second stroke" and dispatched with a
    pending-chord indicator in the status bar, VS Code (macOS), VS Code and Emacs keymaps from
    their public references (`docs/keymaps.md`). Settings › Editor › TODO patterns (regex, case
    sensitivity) and filters, with a Filter dropdown in the TODO tool window and a rescan when
    patterns change. Languages & Frameworks › Rust › Crates.io lookups; Configure Current File
    Analysis levels kept in `<project>/.codecraft/analysis.json`; Django Template in Associate
    with File Type. A click on a window over the editor (Settings, dialogs) no longer reaches
    the editor and closed the window. Remaining: the font list shows one regular face per family
    (no weight/italic choice, no ligatures, no separate console font), a font not on disk any
    more stays listed until Rescan, and each project window loads the editor font for itself;
    Code Style options are the common ones (no full rustfmt/clang-format option list, no
    `.editorconfig`, no "Set from…", no per-language wrapping or blank-line options, no Python
    formatter options such as line length); only the first `.clang-format` document is edited
    and `rustfmt.toml` files above the project root are not looked at; the preview needs
    rustfmt/clang-format on PATH and nightly options only take effect with a nightly rustfmt;
    live template contexts are per language (no statement/expression contexts), expressions
    are evaluated once at expansion (they do not follow later edits of other variables), dates
    are UTC, `clipboard()` and `completeSmart()`-style functions are missing, and template
    edits apply at once rather than on Apply; `.icls` import maps about 50 attribute keys
    (font styles, effects other than colours, and per-language keys we have no token for are
    dropped), and schemes cannot be exported as `.icls`; chords are keyboard-only (no mouse
    shortcuts), a pending chord waits until the next key (no timeout) and the terminal does not
    take chords; VS Code/Emacs keymaps cover the actions we have (no Emacs mark/region,
    kill-ring or prefix arguments) and Eclipse, NetBeans, Sublime Text, Xcode and Visual Studio
    keymaps are not provided; TODO filters are global, not per project, and TODO colours/icons
    per pattern are not configurable.

51. Run configurations, tests and the last menus (track RC): per-configuration Before launch
    tasks (Build — the configuration's own `cargo build` of its package/target, the CMake
    target, else Build Project —, Run Another Configuration with its own tasks first, Run
    External Tool with a working directory), run in order in Run/Build tabs before Run or Debug;
    a failed or stopped task stops the launch with a notification naming it, loops and unknown
    configurations are refused up front (`runConfig.beforeLaunch.state/cancel/preview`, `run.run
    {beforeLaunch: false}`); configuration templates per kind (Edit configuration templates… in
    the dialog, `runConfig.template.update`, saved in `run-configurations.json`, new
    configurations start from them); "Store as project file" saves a configuration as
    `.codecraft/runConfigurations/<name>.json` (loaded with the main file, renamed/removed with
    the configuration, unreadable files reported); debugger options (LLDB init commands, stop at
    entry, debuggee environment) passed to lldb-dap/debugpy; a CMake Application kind (target,
    optional executable, configured once, `cmake --build --target` then the program; Debug
    builds then debugs it); jest and vitest result trees from their JSON reporters (suites per
    file, `describe › test` names, durations, failure messages and stack locations, locations
    from `--testLocationInResults` or the `test("…"` line, Rerun Failed Tests through `-t`),
    also behind `npm test`/`npm run <script>`; Rust test locations from rust-analyzer's
    `experimental/runnables` for the run's files and open files (the module walk stays as the
    fallback); right-click on a gutter ▶: Run, Debug, Run/Debug All Tests in File (Rust tests by
    exact name, a C/C++ file's GoogleTest/Catch2/doctest/Boost tests in one filter, pytest, jest,
    vitest and Zig files) and Debug for C/C++ tests (target built, then the executable with the
    test's filter under lldb-dap); sortable Coverage columns (`coverage.sort`). The last five
    menu items: View › Tool Windows › Zig (`zig build -l` steps on a worker, run a step, debug
    `run`/`install`), View › Tool Windows › TypeScript (`tsc --noEmit -p <tsconfig> --pretty
    false` on a worker with the project's or PATH's tsc, errors by file with navigation, tsconfig
    files and options with comments and trailing commas, Restart TypeScript Service), Code ›
    Modify Selected Code… (Cmd+\: a prompt over the selection or the caret's line, sent with the
    surrounding code to the configured AI provider, the rewrite shown as a line diff to Accept —
    one undo step, refused if the code changed meanwhile — or Reject), Code Completion › Enable
    Command Completion (a checkmark toggle; `..` lists the enabled Code/Refactor/Navigate/Edit
    actions, filtered as you type, Enter removes `..` and runs one) and Run › Debugging Actions ›
    Compile and Reload Modified Files (rebuild and restart the debug session with the same
    breakpoints and debugger options; the status says Rust and C/C++ have no hot swap; refused for
    attached processes, core dumps and remote targets). In-scope parity is 407/407. Remaining:
    Modify Selected Code uses the AI provider only (not an agent CLI backend), has no streaming,
    no follow-up refinement of a proposal and no per-hunk accept; command completion offers menu
    actions, not context-aware postfix-style ones, and runs them without parameters; the Zig
    window debugs only the newest `zig-out/bin` executable after a plain `zig build` (not the
    chosen step's artifact) and has no step dependencies; the TypeScript window checks one
    tsconfig at a time, doesn't follow project references or watch mode, and its errors don't go
    to the Problems view; Compile and Reload restarts the session (no hot swap exists for these
    languages) and loses the program's state; jest/vitest trees have no live progress and vitest
    locations come from the source scan; rust-analyzer runnables are asked for at most 24 files
    per run and only when it is ready; the CMake Application kind uses the active profile's build
    directory (no per-configuration profile); the gutter run menu has no "Run with Coverage";
    `zig`, `tsc`, jest and the AI provider were exercised only through fakes (fake
    scripts, a 127.0.0.1 server).

## M14 (2026-10-15)

52. Agent control plane (track AX): 35 MCP engine tools (`crates/mcp/src/engine_tools.rs`) built
    on registered commands: `codecraft_commands` (search the registry with each command's
    capability) and `codecraft_execute` (any command by id); `project_info`; files with the
    editor's unsaved text (`file_read` numbered and paged, `file_write`, `file_edit`,
    `editor_open`); analysis (`problems` for a file/directory/project, `inspect` waiting for the
    findings, `definition`, `references`, `hover`, `document_symbols`, `workspace_symbols`,
    `call_hierarchy` through a new `lsp.query` path whose answers are kept as data instead of
    popups, positions by column or by symbol name); debugging (`run_configurations`,
    `debug_start` of a configuration, a file/test/main, an executable or a pid,
    `debug_breakpoint_set/remove` with condition, hit count, log message, temporary,
    `debug_breakpoints`, `debug_control` continue/step/pause/stop/run-to-line that waits for the
    next stop, `debug_wait_for_stop` returning a stop summary — reason, thread, top frames with
    file:line and a 3-line excerpt, the top frame's locals with readable values, watches —,
    `debug_stack`, `debug_variables` by frame or reference, `debug_evaluate` in any frame);
    profiling (`profile_start`, `profile_stop`, `profile_hotspots` with self/total % and
    file:line); tests (`test_run` of everything, a file, the test at a line or a name filter,
    waiting for the results; `test_results` with failure messages, locations and output); runs
    (`run_start`, `run_output` with tail/offset/wait, `run_stop`); databases (`db_sources`,
    `db_query`: read-only SQL needs Read, modifying SQL needs db-write, production confirmation
    respected). New commands under them: `debug.agentSummary`, `debug.variablesOf`,
    `files.read/write/edit`, `analysis.problems`, `lsp.query`, `lsp.queryResult`, `run.output`,
    `run.stopTab`, `run.configurations`, `test.summary`, `test.runFiltered`,
    `profiler.hotspots`, `commands.search`, `project.info`. Access policy (Settings › Tools ›
    Agent Access, `agentAccess.*`, `$CODECRAFT_HOME/agent-access.json`): read / run / debug /
    profile / write / db-write, each Off / Ask / Allow (read Allow, others Ask); Ask is an
    approval card (Allow once / Always for this session per caller and capability / Deny) the
    call waits on for up to 2 minutes; agents can't change the policy, approve, start agents or
    touch the IDE integration through `codecraft_execute`. Transports: the IDE's MCP server lists
    the engine tools after Claude Code's (unchanged); `codecraft-cli mcp <project> [--allow …]
    [--no-lsp]` is a stdio MCP server with a long-lived, continuously pumped session (Ask is
    denied with the flag to pass; `--help` prints `claude mcp add`/Codex/JSON snippets);
    `codecraft-cli mcp --connect <port>` and `codecraft --mcp-bridge` bridge stdio to the running
    IDE (token from the lock file). Built-in agent jobs get the bridge automatically (Claude
    `--mcp-config`, Codex `-c mcp_servers.…`, ACP `mcpServers`), tagged with the job: Auto jobs
    aren't asked, Ask jobs see cards, Review jobs never write. One-shot `codecraft-cli debug
    <project> <config|file> --break file:line [--eval …] [--json]`, `analyze [--scope]
    [--format json|sarif|text]`, `profile [--seconds N]`, `test [filter]`. `docs/agents.md`
    documents every tool with an example call and result. Tested with the real debugpy,
    lldb-dap, rust-analyzer, cargo and ruff here, a fake samply, SQLite, the built CLI binary
    over stdio, and a fake agent CLI that receives the bridge. Agents can't push, share, open or merge pull requests, upload to deployment servers or prune Docker (refused, not askable), and an agent's SQL needs `db-write` unless it is a plain read without known side-effect functions (lead, 2026-10-15). Remaining: Claude Code connected
    over `/ide` filters which IDE-server tools its model sees, so the engine tools may only reach
    it through the bridge or `claude mcp add` (not verified against a real `claude`, which tests
    never run); ~~headless Gemini and Grok jobs (Auto/Review) get no MCP server (their CLIs only
    read MCP servers from settings files); the bridge's job tag is trusted from any client that
    has the lock file's token; a Review job's tool calls act on the open project, not its
    worktree; approval cards of a client that disconnects stay until they time
    out; MCP `notifications/cancelled` does not cancel a waiting engine tool~~ (M15 track AI,
    item 60; Grok needs a one-time `grok mcp add`); one evaluation at a
    time (`debug_evaluate` shares the Evaluate Expression slot with the user); no MCP resources or
    progress notifications for long waits; `inspect` returns the open findings of the last run
    (no baseline/diff), and `analyze --format sarif` is CodeCraft's own minimal SARIF (no rule
    metadata or fixes); `test_run` without arguments covers Cargo and Python projects only (C++
    and JS through `path`); `profile_*` were tested with a fake profiler only (no samply/py-spy
    here; PF adds xctrace); headless `db_query` never writes to a confirm-writes data source.

53. Debugging depth (track DBG), verified end to end with the real lldb-dap (Xcode) and debugpy
    1.8 here: breakpoints with conditions, hit counts, logpoints (`{expr}`), temporary (gone once
    hit) and enabled flags, all saved in `.codecraft/breakpoints.json`, edited in a properties
    popup from the gutter's right-click (enabled, condition, hit count, log message, remove once
    hit); exception breakpoints per language in View Breakpoints, saved with the project and sent
    to a running session at once: Rust panics (a `rust_panic` function breakpoint,
    `rust_begin_unwind` when that symbol is missing, an adapter's own `rust_panic` filter when it
    has one; a panic stop says `panic`, shows the user's frame and carries the panic message), C++
    throw/catch (`cpp_throw`/`cpp_catch`), Python raised / uncaught / user-uncaught; Python: Debug
    from the gutter on a pytest test runs `pytest file::test` under debugpy, `debug.test` debugs a
    test-tree row (Rust, pytest, C/C++), Django `runserver` gets `--noreload`, uvicorn loses
    `--reload*`, `flask run` gets `--no-reload --no-debugger` (plus debugpy's `django`/`jinja`
    template flags), subprocesses are debugged (debugpy `startDebugging` child sessions over the
    adapter's socket; the process that stopped is shown, the parent comes back when the child
    ends), justMyCode and subprocess debugging per configuration (Debugger section), attach to a
    Python process by pid (fails fast with the OS's reason), remote attach to `python -m debugpy
    --listen host:port` with path mappings (Run › Attach to Python Debug Server…, a Python Debug
    Server configuration kind); native: a Remote Debug configuration kind (`gdb-remote host:port`
    to gdbserver / `lldb-server gdbserver` / debugserver, or `connect://host:port --platform
    remote-linux` to an `lldb-server platform` that launches the program) and a Core Dump kind
    (Run debugs both), Run to Cursor, Jump to Line / set next statement (DAP `gotoTargets`/`goto`,
    LLDB `thread jump`), Set Value (`setVariable`, `setExpression`), Smart Step Into (a chooser;
    DAP `stepInTargets`, LLDB's calls of the line stepped with `--step-in-target`), the value a
    function returned after Step Out (LLDB `thread info`, debugpy's `(return)` local) and an
    exception's type and message (`exceptionInfo`); values: Rust `Option`/`Result`/enums read
    `Some(5)`, `Err("bad")`, `Rect { w: 3, h: 4 }` (decoded from the DWARF variant part this LLDB
    shows as `$variants$`; expanding shows the variant's fields), arrays `[1, 2, 3, 4]`, `Box<i32>`
    its value, alongside the toolchain formatters' `String`/`&str`/`Vec`/`HashMap`/`Rc`/`Arc`/slices;
    C++ libc++ `std::string`/`vector`/`map`/`unique_ptr` read through LLDB's formatters; Python
    `DataFrame 3 rows × 2 columns: a, b`, `Series 3 values, int64, name a`, numpy shapes and
    plain objects as `Point(x=1, y=2)`; hover evaluation of `a.b.c` paths in the editor, debug
    console completion on Tab (DAP `completions`, LLDB expressions through `p …`); for agents:
    `debug.stopSummary` (reason, thread, top frames with path/1-based line/code, a source excerpt,
    locals, return value, exception, hit breakpoints, the last output, the last error),
    `debug.waitForStop {timeoutMs}` and `debug.poll {token}` (non-blocking tokens answered
    through the pump), `debug.start`, `debug.step {action}` and `debug.runToLine` handing back a
    wait token, `debug.evaluate` with one level of children, `debug.variables`, `debug.setValue`,
    `debug.breakpoint.set/remove/list` with 1-based lines and compact JSON,
    `debug.exceptionBreakpoints`. Remaining: Xcode's lldb-dap has no `stepInTargets`/`goto`, so
    LLDB's step targets come from a lexical scan of the line (a call inside a macro or a
    multi-line call is missed) and Jump to Line is `thread jump` (a breakpoint on the line jumped
    to doesn't trigger, side effects of skipped code don't happen); LLDB's hit count `N` means
    "stop from the N-th hit on" while debugpy's means "exactly the N-th" (`>= N`, `% N` work
    there); Rust enum decoding reads the variant from LLDB's text (~~nested enums inside a variant
    show `{…}` until expanded, `Box<u8>` still reads as a character~~, M15 DM: item 58) and
    `Rc`/`Arc` show `strong=…, weak=…` without the value; DataFrame/object summaries evaluate
    small expressions in the program (a property with side effects would run); subprocess
    debugging is debugpy only (no lldb-dap `follow-fork`), ~~the Debug tool window shows one
    process at a time (no process picker; agents see the list), and a stopped parent stays paused
    in the background while a child is shown~~ (M15 DM: every subprocess is a debug session with
    its own tab, item 58); the `lldb-server platform` mode is unit-tested only (no lldb-server on
    macOS), and Python attach by pid could not run here (macOS refused the injection); Django and
    Flask arguments are unit-tested (not installed here; FastAPI/uvicorn ran end to end);
    completion in the console is a list of buttons (no keyboard navigation of the list); there
    is no editor context menu with Jump to Line (Run › Debugging Actions › Jump to Line acts on
    the caret line).
    M16 track RT (item 62): Python, Rust and C/C++ configurations debug on SSH hosts and in
    Docker containers (the debug server started there, its port forwarded, paths mapped), not
    only by attaching to a server started by hand.

54. Code analysis (track CA): Inspect Code runs the analyzers the active **inspection profile**
    turns on, per language — Rust: Clippy (when asked for, when Settings › Rust turns it on or
    when the profile turns on lint groups; else cargo check) with lint groups (pedantic, nursery,
    cargo, restriction as `-W clippy::<group>`) and rule switches passed to Clippy (`-A`/`-W`),
    `rust-analyzer diagnostics` for the whole workspace (its native diagnostics, filtered to the
    scope; a problem Clippy also reports is shown once); Python: ruff with the profile's
    `--extend-select`/`--ignore`, mypy and basedpyright/pyright when present, and Install
    basedpyright (`uv tool install` into `$CODECRAFT_HOME/tools`, only on an explicit request);
    C/C++: a background clangd that opens each file (compiler warnings and its built-in
    clang-tidy, quick-fixes from its code actions), the Clang Static Analyzer (`clang --analyze`
    per translation unit with the flags from `compile_commands.json`, the path to the bug in the
    description, extra or disabled checkers from the profile), clang-tidy (its `--export-fixes`
    YAML read back as quick-fixes) and cppcheck when installed; CMake projects without a
    compilation database get one from a configure of the active profile with
    `-DCMAKE_EXPORT_COMPILE_COMMANDS=ON`; SQL: CodeCraft's SQL inspections over `.sql` files.
    Scopes: file, directory, uncommitted (Git), project and a custom glob (`src/**/*.rs,
    !**/gen/**`), on a worker with progress and Stop. Profiles (`Default`, `Strict` built in;
    copies in the project's `.codecraft/inspection-profiles.json` or the IDE's
    `$CODECRAFT_HOME/inspection-profiles.json`; changing a built-in makes a project copy, Reset
    drops it): per analyzer and per rule on/off and Error / Warning / Weak Warning / Info, with a
    searchable analyzer → rule tree on Settings › Editor › Inspections. The Inspection Results
    tool window groups by inspection, severity, analyzer or file, previews the source around the
    selected problem, fixes one or all of a rule, suppresses (`#[allow(lint)]`, `# noqa: X`,
    `# type: ignore[x]`, `# pyright: ignore[x]`, `// NOLINT(check)` — honoured by every C/C++
    analyzer —, `// cppcheck-suppress id`, `-- noinspection Id`), saves and loads baselines
    (`.codecraft/inspection-baseline.json`; fingerprints by rule, file and line text, so moved
    code stays known) with "Only new", and exports JSON, SARIF 2.1.0 (rules, regions, fixes,
    `baselineState`) and HTML; View Offline Inspection Results imports JSON or SARIF. The
    Problems tool window has File and Project tabs (live language-server and build problems plus
    the last analysis). The Commit tool window's "Analyze code" check inspects the files being
    committed and holds the commit on errors or warnings that are not in the baseline (Review /
    Commit Anyway / Cancel). For agents: `analysis.run {scope, path?, pattern?, profile?,
    analyzers?, format?}` → a job id; `analysis.results {job, filter?: {severity, analyzer, rule,
    path, onlyNew, fixable, query}, page?, pageSize?, format?}` with compact problems (relative
    path, 1-based line/column, analyzer, rule, severity, message, fix title and safety,
    suppressible, new, source line); `analysis.fix`, `analysis.suppress`, `analysis.export`,
    `analysis.baseline.save/load/clear`, `analysis.tools`, `analysis.projectProblems`,
    `analysis.cancel`, `analysis.profile*`, `analysis.installTool`, `analysis.commitCheck.*`.
    Remaining: rust-analyzer's diagnostics come from its `diagnostics` subcommand (an unstable
    debug format, parsed leniently; it loads the whole workspace each run and has no fixes);
    clangd is started per run (no index is kept between runs), opens at most 300 files four at a
    time and asks for code actions for at most 200 diagnostics; the Clang Static Analyzer runs
    translation units one after another (at most 400) and has no cross-file analysis (no CTU);
    clangd and clang share the profile's rules but clangd's clang-tidy checks come only from the
    project's `.clang-tidy`; Fix All uses the analyzers' own suggestions (the same edits as
    `clippy --fix` / `ruff --fix`), not the tools' `--fix` modes; SQL inspections run without a
    data source (no unresolved-name checks); profile changes on the settings page apply at once
    (not on OK/Cancel) and the page lists well-known rules plus those of the profile and the last
    results (no complete catalogue of Clippy/Ruff rules); the commit check runs the whole active
    profile on the committed files (no separate commit profile) and its warning does not list
    the problems (Review opens them); baselines match problems by line text, so an edit on the
    problem's own line makes it new again; cppcheck, clang-tidy, basedpyright, mypy and uv were
    exercised only through fakes here (clang, clangd, rust-analyzer, Clippy, ruff and git for
    real). (M15 track EA, item 57: findings show in the editor and are analyzed on save;
    cargo audit / cargo deny's advisory fetch is opt-in per profile.)

55. Profiling for people and agents (track PF): Run › Profile plans the configuration first
    (`engine/src/profiler_plan.rs`): Cargo run/test/bench configurations are built with
    `--no-run` JSON messages in a Build tab and only the executable is recorded (a debug build
    is flagged in reports), the build part of a shell chain (CMake Application: `cmake --build …
    && cd dir && ./app`) runs first, Python commands become `python [opts] (script | -m mod)`,
    `pytest` uses the project interpreter. CPU: Instruments' Time Profiler through `xctrace
    record --launch`/`--attach` on macOS (no install; exported with `xctrace export` and parsed
    by a small tolerant XML reader, `crates/profile/src/{xml,xctrace}.rs`, with function, binary,
    file and line per frame and sample times), samply, perf on Linux, py-spy (default off macOS,
    where it needs root), cProfile always (`python -m cProfile -o`, converted by a helper script
    run by the program's own interpreter, call tree rebuilt from the call graph with call
    counts). Memory: tracemalloc through the same helper (live allocations by traceback when the
    program ends, with `qualname`s from the AST, peak in the notes), memray when installed
    (`memray run` then `memray transform speedscope`), `leaks --atExit` + `malloc_history
    -callTree` on macOS with the program's frames symbolicated by `atos -fullPath`, heaptrack on
    Linux (`heaptrack_print` collapsed stacks); macOS `sample` reports open too. Frames that carry
    the line a sample was at are folded into functions plus per-line statistics. Views: flame
    graph (roots at the bottom) and icicle, call tree with Focus on Subtree, method list with
    callers/callees and the method's hot lines (click to open), threads timeline (activity per
    time slice; click a thread to filter), Compare with… a recent snapshot (diff flame graph: red
    = larger share, green = smaller; Δ self column), Focus on Method, per-line numbers in the
    editor gutter (heat bar + share at the line end) for the open file; the Run window's Stop
    stops a recording like Ctrl+C. Every run is a job: `profiler.record {config|command|pid,
    kind: cpu|memory, tool?, seconds?}` → job id, `profiler.job`/`profiler.jobs`, and compact
    agent reports (`engine/src/profiler_agent_cmds.rs`, `profiler_report.rs`):
    `profiler.report {snapshot, top?, lines?, focus?}` (top functions by self and total %,
    file:line, calls, hottest lines with the code on them, focus callers/callees/inside,
    notes about missing symbols, debug builds, units), `profiler.compare {a, b}`
    (slower/faster/added/removed), `profiler.lineHits {path}`, `profiler.timeline`,
    `profiler.load`; reports on unloaded snapshots answer `{pending, job}`. Install puts py-spy
    and samply in `$CODECRAFT_HOME/tools` (uv tool / cargo --root) and memray in the project's
    interpreter, only on request. Verified for real here: cProfile and tracemalloc on a Python
    script, xctrace on a C program and on a `cargo test` (Rust functions with lib.rs:line), leaks
    on a C program, and memray through an opt-in test (`CODECRAFT_TEST_PYTHON_WITH_MEMRAY`, run
    here with a throwaway venv) (`crates/engine/tests/profiler_real.rs`, skipping without the
    tools).
    Remaining: xctrace's Allocations template hangs when launched non-interactively here, so
    native memory on macOS is "live at exit" from `leaks` (no allocation history, no peak); the
    Time Profiler needs about half a second to start sampling, so very short programs get no
    samples; cProfile's call tree is reconstructed (times are split by edge, recursion is cut)
    and the deterministic overhead inflates small functions; diff colours compare shares of
    each total (not absolute time) and match paths by function name; Cargo test targets with
    several executables (`cargo test` without `--lib`/`--test`) must be narrowed first; py-spy,
    heaptrack and perf were exercised only through fakes (py-spy needs root on macOS; heaptrack
    and perf are Linux-only); the memray test doesn't run by default; ~~no Docker/SSH targets~~
    (M16 RT, item 62: cProfile/tracemalloc/py-spy and samply/perf on the target, the snapshot
    copied back with local paths).
    M15 track PP (item 59) closed: tracemalloc's periodic snapshots with the peak, per-thread
    line statistics and gutter marks, Gecko/samply sample times, the time-range selection, and
    profiling the test at the caret.

56. QA hands-on pass (track QA, `docs/qa-m14.md`): every tool window, the main dialogs and the
    M14 settings pages painted at 1280×800 and 900×700 in both themes with realistic content
    (`ui-egui/tests/qa_gallery_ui.rs`, PNGs with `CODECRAFT_QA_RENDER_DIR`), and the daily flows
    walked on Rust, CMake C++, Python and SQLite sample projects with the real tools, as a person
    and as an agent over `codecraft-cli mcp` (`apps/codecraft-cli/tests/agent_workflows.rs`).
    Fixed: cProfile profiles of programs that import anything showed only the profiler's own
    `disable` (the top-level `exec` sits in an import cycle); the test at a line in `src/lib.rs`
    ran and debugged as `--bin` when the package has `src/main.rs`; Rust v0-mangled names in
    native profiles (a demangler in `crates/profile`); agent tools racing the project load;
    `profile_hotspots` failing while a Cargo/CMake target built, answering from older snapshots
    and saying nothing about failed profiles; CMake configurations listed twice with "CMake:
    Build" selected (Debug refused, Profile profiled the build); bottom tool windows shrinking to
    80 px for good after being shown empty; SQLite files unusable by agents without a data source
    (`db_sources` lists them, `db_query` takes a path, adding a data source needs `write` not
    `db-write`); SQL errors returned as empty successes; `problems` ignoring the last analysis;
    `profile_start` limited to configurations (now `command`, `kind`, `tool`, `seconds`);
    project hotspots hidden under library frames (`inProject`, `projectHotspots`); CMake build
    directories and other build output inside Inspect Code scopes; rust-analyzer's inactive
    `cfg(test)` code reported as a problem; overlapping left-stripe buttons in a 700 px window;
    the Debug and Profiler toolbars overflowing at 900 px; the Agent Access page's squeezed
    labels; 500-character C++ frame names in stop summaries; the engine's panic hunt running
    `pip install y` against the machine's Python and asking PyPI for outdated packages (it now
    skips `python.packages.*`). Remaining (Low): the Python Console's Stop waits for the process
    on the UI thread (seconds in the panic hunt); cargo-deny's
    network fetch in the default Rust profile, ~~LLDB's "no plugin for rust" line in Rust debug
    output, C++ reference locals showing addresses~~ (M15 DM, item 58), ~~the JUnit temp path in
    `test_run`'s command line and `command_line` in `inspect`'s tool list~~ (M15 AI, item 60), no interpreter picker on
    Settings › Python (the hotspot order following the IDE's method sort was fixed by M15 PP, item
    59), absolute test locations in the Run window; the gallery leaves out the Terminal, Python
    Console, Rust REPL, a Git repository and remote windows. (M15 track EA, item 57, closed QA #21
    — advisories opt-in —, #26 — the interpreter picker on Settings › Python — and #27 — relative
    test locations in the Run window.)

## M15 (2026-10-15)

57. Analysis in the editor (track EA). Findings of the analyzers show in the editor like
    language-server diagnostics (`engine/src/analysis/editor.rs`): a per-file store keeps each
    finding with a snapshot of the text its positions refer to, maps them through the document's
    change log on every pump (an edit above moves the underline; an edit inside the flagged text
    drops the finding until the next analysis) and publishes them as `ProblemSource::Analysis`
    workspace problems, so the severity underlines (theme tokens), the error stripe, the
    inspection widget, the Problems tool window and Next/Previous Highlighted Error (F2/Shift+F2)
    include them; a new gutter mark (a severity dot left of the line number) shows errors and
    warnings of every source; the hover names the analyzer, rule and message and lists the fixes
    and the suppression; Alt+Enter offers the analyzer's fixes and its suppression first
    (`analysis.editorFix {key, fix}`, `analysis.editorSuppress {key}`), with or without a language
    server. A finding that repeats a language-server diagnostic on the same line (rust-analyzer's
    flycheck reports Clippy too) is kept for agents but not drawn twice; advisories stay on their
    Cargo.toml highlighting. Inspect Code's findings arrive when the run ends (mapped from the
    open documents' texts at its start), leave when fixed or suppressed in Inspection Results,
    are replaced by the next run of their scope and go when the results are closed. Analysis on
    save (`analysis/on_save.rs`): saved files are analyzed in the background with the active
    profile — Ruff for Python; Clippy for Rust when Settings › Rust › External linter is Clippy
    and rust-analyzer is not running (its own check on save runs Clippy then, now with the
    profile's lint groups and rules as `check.extraArgs`); clang-tidy for C/C++ when installed
    plus clangd's diagnostics when the clangd language server is not running — debounced
    (400 ms; a burst of saves is one run), the run in flight cancelled by a newer save of its files
    (processes killed), never on the UI thread; the new findings replace the file's findings of
    the analyzers that ran (a failing analyzer keeps the old ones). Settings › Editor ›
    Inspections › Analyze files on save (`analysis_on_save`, on by default) turns it off, as does
    Power Save mode. For agents: `analysis.fileFindings {path?}` (absolute path, 1-based lines,
    analyzer, rule, severity, fixes, suppressible, source `inspection` with the Inspect Code id or
    `onSave`, the file's other problems, and whether an analysis is pending or running),
    `analysis.analyzeFile {path?}` (analyze now), `python.languageServer`; the `problems` MCP
    tool and `analysis.problems` include on-save findings (with `key`) and skip Inspect Code
    findings re-analyzed since. Python: the managed basedpyright is the language server after the
    project's virtualenv and before `PATH` (`codecraft_lsp::find_python_server`), Settings ›
    Languages & Frameworks › Python has the interpreter picker (detected interpreters, the
    project default, Detect, Create Virtualenv…, any path with Add Interpreter — the same
    `python.interpreter.*` commands as the status bar), the language server choice with its
    status and Install basedpyright, the type checking mode (sent as pyright's
    `typeCheckingMode`), Ruff (analyze on save, the profile's extra rules) and the formatter
    settings; changing the server or mode restarts the Python server. cargo audit / cargo deny:
    the advisory database is fetched only when the inspection profile turns Security advisories
    on (`analysis.profile.setOption {option: "advisories", value: true}`, a checkbox under the
    cargo audit / cargo deny analyzers explaining the network use; off in the built-in profiles)
    or the tool is asked for by name; otherwise cargo deny runs `--offline` on licenses, bans
    and sources when the project has a `deny.toml`, and the run lists the skipped tool with the
    reason. The Run window shows a failed test's location relative to the project (full path on
    hover); `test.summary` keeps absolute paths. Tested: unit tests (mapping through edits,
    fixes moving or dropping, hostile positions, hover text, duplicate detection, Python server
    lookup and configuration, cargo deny arguments, test locations), engine tests with the real
    ruff (on save, moving with edits, F2, Alt+Enter fix), the real cargo clippy (on save without
    rust-analyzer), the real clangd (C++ on save), fakes for debouncing, cancellation, the
    setting, Inspect Code findings, suppression and cargo deny/audit
    (`crates/engine/tests/analysis_editor.rs`, 9), and egui_kittest UI tests: Cmd+S runs ruff,
    the underline appears, Alt+Enter on it applies ruff's fix; the Python and Inspections pages
    (`crates/ui-egui/tests/analysis_editor_ui.rs`, 2; `testing_ui.rs` checks the relative
    location). Remaining: ~~findings move with edits but are not recomputed while typing (only on
    save; PyCharm's on-the-fly inspections re-run as you type)~~ (M16 LT, item 63: Ruff and
    clang-tidy re-run on the unsaved buffer, SQL inspections as you type); Python on save runs Ruff only
    (mypy/pyright findings come from the language server or Inspect Code); Rust on save without
    rust-analyzer builds the whole workspace with Clippy; clangd on save starts a clangd per run
    (no index kept); ~~clang-tidy on save reported nothing for a compile error here (clangd did)~~
    (M16 LT: clang-tidy 22 defaults to `clang-diagnostic-*` and then refuses to run, "no checks
    enabled"; without profile checks or a `.clang-tidy` it now gets `clang-diagnostic-*,clang-analyzer-*`);
    a closed file's findings keep the positions of the text last seen, so a file changed on disk
    while closed shows them where they were until it is analyzed again; the duplicate check
    against language-server diagnostics compares the line and the code or first message line
    only; the gutter mark is not clickable; the managed basedpyright language server was tested
    with a stand-in (no real basedpyright here); the type checking mode is not verified against
    a real pyright.

58. Debugger, several sessions at once (track DM). `Session.debug` holds any number of debug
    sessions (two configurations, a client and a server, a Python program and its subprocesses,
    an attached process next to a launched one; at most 48), one of them selected: the Debug
    tool window, the editor's execution point and inline values, Evaluate, the console and every
    command without a `session` act on it, and the others are parked with their own threads,
    frames, variables, watch values, console, Memory/Disassembly/Registers views and last target
    (`engine/src/debug.rs`: `Parked`, `with_session`, `sessions()`). Every session is pumped each
    frame; one that stops comes forward, as RustRover selects the session that hit a breakpoint;
    when a selected subprocess session ends, its parent is selected again. Debugging a
    configuration that is being debugged restarts it; other sessions keep running. Session tabs
    at the top of the Debug tool window (state colour, `↳` for subprocesses, close ×, Stop All
    while two or more run), a status bar widget (`Debugging app` / `2 debug sessions (1 paused)`,
    click: the Debug tool window), Stop (the selected session and its subprocesses), Run ›
    Debugging Actions › Stop/Pause/Resume All Programs (every session; with `session` only that
    one), Stop Background Processes lists each session. Commands: `debug.sessions`,
    `debug.selectSession`, `debug.closeSession`, `debug.stopAll`, `debug.pause`; every `debug.*`
    and `run.debuggingActions.*` command takes `session` (id, or name) and runs with that session
    selected, then restores the selection (`Session::execute` → `debug::session_scope`).
    Breakpoints are shared and sent to every session of the matching language (Python/Django
    templates to debugpy, Rust/C/C++/Zig to LLDB, JS/TS to js-debug, other files to all; a
    breakpoint is verified when any session set it); exception settings go to every session.
    Python subprocesses (debugpy `startDebugging`) are sessions of their own with `parent` set
    (`debug/children.rs` now only makes the connection; the session machinery does `initialize` →
    `attach` → configuration), never killed when their connection closes. Agents: `debug.start`
    returns `session` (its id); stop summaries (`debug.stopSummary`, `debug.waitForStop`,
    `debug_wait_for_stop`, `debug_control`, `debug_start`) carry `sessionId`, `parentSession`
    and `process` for a subprocess, and with several sessions `sessions: [{id, name, state,
    reason?, exitCode?, selected?, parent?}]`; `debug.waitForStop {session}` waits for that
    session or one of its subprocess sessions, without `session` (several sessions) for the first
    one that stops or the end of all; tokens remember their session. MCP: `debug_control`,
    `debug_wait_for_stop`, `debug_stack`, `debug_variables`, `debug_evaluate` take `session`
    (schemas in `crates/mcp/src/engine_tools.rs`; waits of a tool call with `session` stay on that
    session, `Wait::InSession`); one session's results are unchanged apart from `sessionId`.
    Values: C/C++ references read as what they refer to (`n = 3`, `it = {id=7, name="apple"}`,
    expanding still shows the members; QA #23, `debug/cpp_values.rs`); LLDB's "This version of
    LLDB has no plugin for the language rust" line is dropped from Rust sessions' output (QA #22);
    Rust values nested in enum variants are decoded and the outer summary rebuilt from them, up to
    three levels (`Some(Some(5))`, `Wrap(B { x: 9 })`, `Pair(Some(1), A(200))`, `Ok(Some(3))`);
    `u8`/`i8` read as numbers (`65`, `-3`), `Box<u8>` as `7` and `[u8; 3]` as `[1, 2, 255]` (LLDB
    shows them as C characters and strings), a `char` as `'z'` (LLDB: `U+0x0000007a U'z'`).
    Watches: saved with the project's breakpoints (`.codecraft/breakpoints.json`, loaded before a
    watch is added or removed) and restored; expressions are shared, values per session (a
    session selected after a watch was added evaluates it). Debug at the caret: Rust and pytest
    (as before), GoogleTest/Catch2/doctest/Boost.Test tests (the CMake target built, the test's
    filter passed; verified with CMake + Homebrew's GoogleTest: only `MathTest.Subs` runs), jest
    (`node_modules/jest/bin/jest.js --runInBand -t name file`) and vitest (`vitest.mjs run file
    --no-file-parallelism -t name`) under js-debug, `node:test` files with `node`; without
    js-debug the session fails at once with where to get it. Tested with the real lldb-dap
    (two native programs at once, C++ references, Rust values, GoogleTest at the caret), debugpy
    (two Python programs driven through the MCP tools with `session`, subprocess sessions),
    scripted adapters (selection, per-session state, breakpoint routing, waits, Stop All, close)
    and egui_kittest (session tabs, the status bar count, Stop All) —
    `crates/engine/tests/debugger_dm.rs`, `crates/engine/src/debug/sessions_tests.rs`,
    `crates/ui-egui/tests/debug_sessions_ui.rs`. Remaining: js-debug's child sessions
    (`startDebugging` from js-debug, used by vitest's workers and Node child processes) are still
    refused, so breakpoints in vitest workers don't bind (jest runs in band and is fine); js-debug
    is not installed here, so jest/vitest debugging ran only up to the missing-adapter hint and in
    unit tests of the launch arguments; debugpy sends a subprocess's output on its parent's
    connection (they share stdout), so a subprocess session's console has only CodeCraft's own
    lines; a session that stops always comes forward, even while another one is being inspected
    (no "focus on breakpoint" option), and a configuration is always single-instance (no "allow
    multiple instances"); ended sessions keep their tabs until a new session starts or they are
    closed; Run › Stop (Cmd+F2) stops the selected session (no chooser listing every process);
    the gutter shows one verification mark per breakpoint (not per session); an enum inside a
    plain struct's field still reads `{…}` in the struct's summary until expanded, and a raw
    `*const u8` reads its pointee's number like a `Box<u8>`; the `debug_breakpoint_*` tools
    ignore `session` (breakpoints are shared).

59. Profiling polish (track PP): **Profile the test at the caret** — the gutter ▶ menu has
    Profile and Profile Memory (`profiler.atCaret {path?, line? (0-based), kind?, tool?,
    seconds?, interval?}`, the caret by default) and agents pass `profiler.record {test: {path,
    line (1-based)}}` / `profile_start {test}`: what the ▶ runs there is planned like Run ›
    Profile — the Rust test as `cargo test --lib name -- --exact` (built with `--no-run`, then
    only that test is recorded), pytest `file::test` (`python -m cProfile … -m pytest …`), a
    GoogleTest/Catch2/doctest/Boost.Test test or suite through its CMake target and the
    framework's filter, a module's tests or `main`. **samply snapshots symbolicated**: frames
    that samply's `--save-only` leaves as library-relative addresses are looked up in samply's
    presymbolication file (`<profile>.syms.json`, `--unstable-presymbolicate`) when present, then
    with `atos -o lib -l base` on macOS or `addr2line -f -C` elsewhere, per library and in
    batches (`gecko::unresolved_libs` / `parse_with_symbols`, `profiler_convert::Convert::Samply`);
    symbolicated frames fold into functions with per-line statistics and a note says how many
    addresses were resolved and with what. Gecko/processed profiles' sample times (`time` or
    `timeDeltas`) are read, so samply snapshots get the threads timeline too. **Timed samples
    and selections** (`codecraft_profile::Selection {thread, range}`): profiles with sample
    times keep each sample (thread, stack, the lines its frames were at, time), so
    `Analysis::select` builds the call tree, flame graph, method list and per-line statistics of
    one thread and/or a time range; per-thread line statistics are kept for every profile with
    lines. **Threads timeline**: drag across the strips to select a range (a time axis, the rest
    dimmed; a click still picks a thread), a ⏱ chip in the toolbar and Whole Run clear it, and
    every view, the Method List's hot lines and the editor gutter's heat marks follow the
    selected thread and range (`profiler.selectRange {startMs?, endMs?}`; `profiler.status`
    reports `range`, `selection`, `hasSampleTimes`). Agents: `profiler.report`,
    `profiler.hotspots` and `profiler.lineHits` take `thread` (index or name) and `range:
    {startMs, endMs}`. **Python memory over time**: the tracemalloc helper samples the traced
    memory every `interval` seconds (default 0.1; `interval: 0` = the old single snapshot) on a
    background thread, takes a snapshot whenever live memory reaches a new high (10 % above the
    last; the snapshot's own memory is subtracted) and writes the snapshot nearest the peak next
    to the profile (`….peak.json`); the profile carries `memory` (points, peak, when, the top
    allocation sites at the peak with their callers). A Memory view (chart of live memory and
    per-interval peaks, the snapshot marker, the allocations at the peak — click to open the
    line —, Open Snapshot at Peak), `profiler.memory`, `profiler.openPeakSnapshot`,
    `profiler.openLocation`, and a `memory` section in `profiler.report`. **Agent hotspots in a
    fixed order** (QA M14 #25): `codecraft_profile::hotspots` orders by self (default) or total
    weight, then the other, then name, file:line, module, frame — independent of the Method
    List's sort and of the IDE's thread/range selection; `sort: self|total` on
    `profiler.hotspots`, `profiler.report`, `profile_hotspots` and `profile_stop` (MCP schema:
    `sort`, plus `test` and `interval` on `profile_start`, additive), answers say `sort` and
    `order`. **Stop stops the build**: Run › Stop (the Run window's ■ and the toolbar) found no
    process during a profile's Cargo build (it runs outside the Run window's processes) and said
    "Nothing is running"; it now cancels the build and fails the job ("the build was stopped"),
    and Stop All / closing the project cancel profile builds too. Tests: profile crate (timed
    selections, per-thread lines, thread index remapping, hotspot order, Gecko times, unresolved
    addresses, symbols and the presymbolication file, the memory timeline, hostile input),
    engine unit tests (time ranges and threads through every view and the gutter on a two-thread
    xctrace export, QA #25 regression, report/lineHits params, profile at the caret with a fake
    py-spy, atos/addr2line parsing and a fake addr2line), real tools in
    `crates/engine/tests/profiler_pp.rs` (xctrace on the Rust test at the caret with a time range
    splitting its two phases, cProfile on the pytest test at the caret, tracemalloc's periodic
    snapshots and the peak, Stop during a real Cargo build) and in `profiler_convert` (real
    `atos` on a clang-built binary), egui_kittest `ui-egui/tests/profiler_pp_ui.rs` (dragging a
    range on the timeline, the Memory view, Profile in the gutter menu).
    Remaining: samply itself isn't installed here, so its `--save-only` output and the
    presymbolication file were exercised through fixtures written from samply's documented
    format (the `atos` path ran for real on a binary built here); symbols come only from the
    files at the libraries' recorded paths (no symbol servers, no separate `.dSYM` search beyond
    what `atos` does, no Windows); inlined frames are not expanded (one function per address);
    time ranges apply to xctrace and samply/Gecko snapshots (cProfile, tracemalloc, collapsed
    stacks, speedscope and perf script have no per-sample times here); the timeline's range is
    one span per drag (no zooming into the strips, no range per thread); timed samples are kept
    up to 4 M (later samples still count, but not in ranges); tracemalloc samples on a Python
    thread (busy native code without the GIL delays a sample) and the peak snapshot is taken at
    a sample, so a short spike between samples is in `peak` but not in the snapshot; profiling a
    pytest test also records it in the Test Runner (the run gets the usual JUnit report); C++
    tests whose configuration falls back to `ctest -R` profile ctest rather than the test
    binary; ~~profiling a test on a Docker/SSH target is not offered~~ (M16 RT: `profiler.atCaret`
    / `profile_start {test, target}`, item 62).

60. AI agents everywhere (track AI): every agent CLI gets CodeCraft's tools the way it documents,
    never by editing the user's files. Gemini Auto/Review jobs: a per-job settings file in the
    temp directory (`codecraft-agent-<pid>-<session>-job<N>/gemini-system-defaults.json`, mode
    0600, removed when the turn ends) named by `GEMINI_CLI_SYSTEM_DEFAULTS_PATH`, Gemini's
    documented lowest settings layer, holding the machine's own system defaults plus
    `mcpServers.codecraft` (Gemini merges `mcpServers` by name, so the user's servers stay);
    `~/.gemini` is never touched. Grok: its headless mode reads MCP servers only from
    `~/.grok/config.toml`/`.grok/config.toml` and its `GROK_CONFIG` overlay is documented not to
    add servers, so CodeCraft gives none, says so in the job's feed, and prints the one-time
    `grok mcp add codecraft-ide -- codecraft-cli mcp --ide`; every CLI job carries
    `CODECRAFT_IDE_PORT`, `CODECRAFT_IDE_LOCK_DIR`, `CODECRAFT_JOB`, `CODECRAFT_JOB_KEY` so such a
    user-registered bridge reaches this IDE as the job. Job tags need the job's key (a
    per-session secret per job, in the bridge's environment): a client that only has the lock
    file's token can no longer pass itself off as an Auto job. `--ide` bridges
    (`codecraft-cli mcp --ide`, `codecraft --mcp-bridge --ide`) find the IDE from the job's
    environment, else the live CodeCraft whose project holds the working directory
    (`lockfile::find_for_dir`). Review jobs' tool calls run in a headless session opened on the
    job's directory in its worktree (`engine/src/agent_worktree.rs`): files, runs, tests,
    inspections, problems, debugging, profiling and SQLite files are the worktree's; absolute
    paths of the open project are moved into the worktree, writes outside it refused, writes
    inside need no card (reviewed afterwards), the rest asks as for Ask jobs (SQL that writes is
    judged on its own, as the IDE may not know the worktree's data source); CodeCraft's
    `.codecraft/` state there is git-ignored so the review lists only the agent's changes; the
    session closes (in the background) when the job stops running. Cancellation: MCP
    `notifications/cancelled` cancels a call waiting for its approval card (the card is
    withdrawn, `Approvals::withdraw`) or for a stop, test results, a run's end, a profile or a
    language server; the transports send nothing for a cancelled request (`Inflight` in
    `crates/mcp`); a client that disconnects has its waiting calls dropped and cards withdrawn at
    once (`agent_tools::{cancel, client_gone}`, IDE server and stdio). QA M14 #24: `inspect`'s
    tools are `{tool, ok, outcome, commandLine}`, SQL column descriptions camelCase (`typeName`),
    command lines in `test_run`/`test_results`/`run_output`/`inspect` leave out CodeCraft's temp
    report files and their companion flags (pytest JUnit XML, GoogleTest/Catch2/doctest/Boost
    reports, jest/vitest JSON, clang-tidy fixes); `agent_results_camel_case.rs` walks every tool's
    result (debugpy, pytest, ruff, a fake profiler, SQLite) for snake_case keys and temp paths.
    `codecraft_execute` now waits for the project load like the other tools (`runConfig.create`
    right after `codecraft-cli mcp` started said "no project is open"). `codecraft-cli mcp
    --print-config claude|codex|gemini|cursor|grok|json [project] [--allow …] [--ide]` prints
    ready configuration with absolute paths; Agents › ⇄ and Settings › Tools › Agent Access ›
    Connect an External Agent… (`agent.connectExternal`) show the same per client (this IDE and
    headless) with Copy buttons. `docs/agents.md`: per-CLI delivery, Connect an external agent,
    Cancellation and disconnects, and a Playbook (debug a failing test, find a hotspot and verify
    the fix, fix lint problems in changed files, inspect a database table safely, review a
    branch) with sample results. Tests: fake Gemini/Grok/Claude CLIs (shell scripts), forged job
    tags, cancellation and disconnects over WebSocket and in-process stdio, a Review job's calls
    on its worktree (files, a remapped project path, a refused outside write, debugging and SQL in
    the worktree's session, the review without `.codecraft/`), and the built binary for
    `--print-config`, `--ide` and stdio cancellation. Remaining: Grok jobs get the tools only
    after the user's one-time `grok mcp add`, and whether Grok passes its environment to MCP
    servers (the job tag) was not verified against a real `grok` (never run with a prompt here),
    nor was Gemini's reading of `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` (checked in its 0.39 source,
    exercised with a fake); a `codecraft` server the user defined in `~/.gemini/settings.json`
    overrides the job's; a Review job's worktree session starts its own language servers and
    project scan (memory, a few seconds), and a data source it adds for a worktree SQLite file
    goes into that session's settings; cancelling a call stops the waiting, not work it already
    started (a test run, a debug session); `codecraft_execute` passes a command's own JSON
    through (older commands such as `debug.state` keep snake_case fields); the language-server
    tools' result keys are checked only where rust-analyzer runs (`agent_tools.rs`), not by the
    walker; Connect an External Agent has no UI test of its own (the command is tested).

61. QA hands-on pass 2 (track QB, `docs/qa-m15.md`): a second gallery
    (`ui-egui/tests/qa_gallery_m15_ui.rs`, PNGs with `CODECRAFT_QA_RENDER_DIR`) painted the
    Terminal, Python Console, Rust REPL (stand-in evcxr), a real Git repository (log, changelists,
    shelf, a real conflict in the merge editor), Remote Host / File Transfer / Deployment over a
    fake `ssh`, Services › Docker over a fake `docker`, and the M15 additions (Ruff's underline and
    Alt+Enter, Settings › Python, two debug sessions, a profiler time range, the Memory view,
    Connect an External Agent) at 1280×800 and 900×700 in both themes, and both galleries now flag
    glyphs drawn as empty boxes (`tests/support/glyphs.rs`); the M15 features were walked as a
    person on sample projects with the real tools (`engine/tests/qa_m15.rs`) and every playbook of
    `docs/agents.md` was run as written over the built `codecraft-cli mcp`
    (`apps/codecraft-cli/tests/agent_playbook.rs`, with two sessions, cancellation and
    `--print-config`). Fixed: profiling a C++ test at the caret (and Run › Profile of C++ test
    configurations) launched `exec` (the build-then-run wrapper's program is in its positional
    arguments); agents' `inspect {scope: "uncommitted"}` and `codecraft_execute vcs.*` right
    after the start said "not under Git" (they wait for the repository); `vcs.status`,
    `analysis.fileFindings` and other documented queries needed `write`/`debug`/`profile` (now
    reads; `analysis.analyzeFile` is `run`); `db_query` with `limit` said `hasMore: false` with
    rows left out (now true, with a note); CodeCraft's Cargo `--message-format` in `test_run`'s
    command line; Rust method calls in `debug_evaluate` failing with LLDB's C++ error (a hint says
    what works; the docs used `input.is_empty()`); debugpy's `special variables` in agents'
    locals; the playbook's sample results (cProfile hot lines and self time, `stop` → `exited`,
    scope labels, suites) corrected in `docs/agents.md`; Python files showed no Ruff underline
    until edited and saved (now analyzed when they open); CodeCraft's `.codecraft/` state listed
    as unversioned files to commit (a `.codecraft/.gitignore` like `.idea/.gitignore`); empty-box
    glyphs on macOS (stripe icons, Agents' ⇄, Reset Frame, ✕ buttons, ↶/↵/◆/⊘: the platform's
    monospace and symbol fonts are now fallbacks, ✕ → ✖, 🛢 → 🗄, 🦀 → "Rs"); the Python
    Console's Variables panel taking the width at 900 px; Connect an External Agent doing nothing
    from Find Action; the Memory view's rows not lining up with its header (and absolute paths);
    `isolate_home` not isolating Docker. Remaining: evcxr, samply, py-spy, js-debug and
    basedpyright aren't installed here (the REPL was painted with a stand-in); ~~analysis on open is
    Python only~~ (M16 LT, item 63: every language); a C++ test profiled at the caret shows the test report flag on its build step's
    command line; `.codecraft/.gitignore` itself is a new file to commit; Low polish listed in
    `docs/qa-m15.md` (log graph gaps, the range marker over its axis label, tight session-tab
    close buttons, "1 threads", a short program's two-sample memory chart, Cmd+F1 without the
    analyzer's name, `/var` vs `/private/var` in snapshot paths); Docker, remote hosts and GitHub
    only through fakes.

## M16 (2026-10-16)

62. Remote targets (track RT): a configuration's target — the local machine, an SSH server or a
    Docker image, running container or Compose service (`docker compose [-f file] run --rm -T`,
    new) — applies to Run, Debug, Test and Profile, as PyCharm's remote interpreters and CLion's
    remote toolchains do (`engine/src/target_exec.rs`; the scripts that run on the target are
    pure text in `remote/src/target_script.rs`). SSH targets sync the project to the deployment
    mapping (or the target's remote folder) and run there; Docker targets mount the project;
    the target's Python interpreter (`python` on the target, chosen per configuration) replaces
    the configuration's local one. **Debugging** (`debug/on_target.rs`): a preflight on the
    target reports the project folder's absolute path (`~/app` mappings work) and checks for the
    tools; Python then starts `python -m debugpy --listen <port> --wait-for-client (script | -m
    module) args` there, Rust builds there with `cargo build --message-format=json` (the
    executable read from the artifacts) and C/C++ runs the configuration's build step there (a
    prebuilt program is uploaded), then `lldb-server gdbserver`, `gdbserver` or `debugserver`
    (whichever the target has) serves the program; the launcher announces when the port listens
    (`/proc/net/tcp`, `ss`, `netstat` or `lsof`, never a probing connection: a stub serves one
    connection), the port is forwarded (`ssh -N -L` with the same port number on both sides, a
    published `-p 127.0.0.1:P:P` port for images and Compose services, or a local listener
    relayed through `docker exec -i <container>` + python3/nc/socat for running containers) and
    the local adapter attaches: debugpy with `pathMappings` (project ↔ the target's folder),
    lldb-dap with `gdb-remote` and `target.source-map`, breakpoints sent with the target's paths
    and frames mapped back, the remote binary (and a macOS host's `.dSYM`) copied back for
    symbols; stopping ends the program there (terminate, not detach); debugpy subprocesses
    connect through the same forward (port remapped for relays); pytest tests at the caret,
    `debug.test` and agents' `debug_start` debug on the target too; Rebuild/Compile and Reload
    restarts on the target. **Tests**: test runs on a target write their reports (pytest JUnit,
    C++ framework reports) into the project's `.codecraft/remote-run/` (the Docker mount, or
    copied back from the SSH host when the run ends, the run's exit status kept), the tree and
    `test_run` show local locations and the configured command line with `(on SSH: web)`, and
    Rerun / Rerun Failed go to the same target. **Profiling** (`profiler_target.rs`): one Run tab
    process records on the target and copies the snapshot back to `.codecraft/remote-run/
    profile-<time>/`: cProfile (converted there by CodeCraft's helper with the target's own
    interpreter: pstats depend on the Python version), tracemalloc (with the peak snapshot) and
    py-spy for Python, samply else perf (`perf script` there) for native code, Cargo targets built
    there first; frames' and allocation sites' paths are mapped back to the project
    (`Convert::Remap`), so reports, hotspots and gutter marks show local files; `seconds` uses
    the target's `timeout -s INT`. **Missing tools** fail with the command to run *there*, never
    run automatically (`debugpy is not installed for python3 on SSH: web. Install it there:
    python3 -m pip install debugpy`; `no gdb-remote debug server on SSH: web: install gdbserver
    (apt-get install -y gdbserver) or lldb-server …`; py-spy, samply/perf, cargo, python).
    **Remote interpreters** (`target_python.rs`, Settings › Languages & Frameworks › Python ›
    Remote Interpreters): detect `python3`/`python3.x` on the target's PATH and virtualenvs (the
    project's `.venv`/`venv`/`env`, `~/.virtualenvs`, pyenv, conda, `/opt`) with versions, list an
    interpreter's packages (importlib.metadata, no pip needed) and set the one a configuration
    uses there; Edit Configurations has the Compose service, Compose file and interpreter fields.
    **Manage Targets** saves named targets (`run.manageTargets.add/remove/resolve`,
    `.codecraft/targets.json`, an Add a target form in the dialog). **Commands and agents**: `run.run`,
    `run.debug`, `debug.atCaret`, `debug.test`, `debug.executable`, `run.contextConfiguration`,
    `run.testsInFile`, `test.runFiltered`, `test.rerun(Failed)`, `run.profile`, `profiler.record`,
    `profiler.atCaret` take `target` (a saved target or SSH server name, `ssh:<server>`,
    `docker:<image>`, `container:<name>`, `compose:<service>`, `local`, or an object), scoped by
    `Session::execute` and kept through before-launch tasks; the MCP tools `debug_start`,
    `profile_start`, `test_run` and `run_start` have `target` (additive schema); results show
    local paths. Tested without a real host or the Docker daemon: fake `ssh`/`rsync`/`scp`/
    `docker`/`perf` scripts that run the remote command locally in a temp "remote home" or
    mapped folder (`crates/engine/tests/remote_targets.rs`, 15 tests): the real debugpy on an SSH
    host, in a running container through the relay and in an image (a pytest test at the caret,
    published port), lldb-dap + Xcode's debugserver standing in for gdbserver on a C++ program
    built on the host and a Rust binary built there by cargo (Rust values, `target.source-map`),
    real pytest on the host (report copied back, rerun failed on the target), real cProfile and
    tracemalloc on the host and cProfile in an image (paths mapped back), Rust built there and
    profiled with a fake perf, missing debugpy / interpreter / debug server / py-spy messages, a
    Compose service run, remote interpreter detection and packages, and agents' `debug_start
    {target}` over the in-process MCP tools; unit tests for the scripts (run in `sh`, including
    the listening announcement against a real socket and the relay), path mapping, target
    references, Docker/SSH process building and profile remapping; egui_kittest
    `ui-egui/tests/remote_targets_ui.rs` (the Remote Interpreters section and the Add a target
    form). Remaining: no real SSH host or Docker daemon was used — real `ssh -L`, Docker port
    publishing and `docker exec` relays, Linux `gdbserver`/`lldb-server` (their argument shapes
    are unit-tested), perf, samply and py-spy on a target ran only through fakes; an SSH forward
    uses the same port number there (a port busy on the host fails the start with the server's
    error); without `/proc/net/tcp`, `ss`, `netstat` or `lsof` on the target the launcher assumes
    the server listens after 1.5 s; the debuggee's stdin is not connected on a target; stopping a
    plain SSH *run* still doesn't stop the remote process (debug sessions end theirs through the
    debugger); files a Docker image target writes must be inside the mount; the source and
    profile mappings cover the project root only (a target's site-packages or system headers
    keep their remote paths); native memory profiling, xctrace, leaks, heaptrack and memray run
    only locally; samply snapshots from a target are symbolicated with local tools only when the
    binaries' paths exist here; a remote profile's Stop also ends the copy back (no snapshot);
    interpreter detection doesn't follow `.python-version` or Poetry/uv project settings on the
    target; no WSL targets and no language server on the target.

63. Live analysis while typing (track LT): the analyzers re-run on the unsaved buffer shortly
    after the last edit, like PyCharm's on-the-fly inspections (`engine/src/analysis/live.rs`).
    Each pump compares the open documents' revisions with the last ones seen (a map lookup per
    open document; nothing is copied or re-lexed per keystroke); an edit re-arms the file's timer
    (Settings › Editor › Inspections › Analyze while typing › Delay, 500 ms, 100–10000) and
    cancels the run in flight for an older revision (its process is killed); when the timer
    fires a cheap snapshot of the document (the rope is shared) goes to a worker thread, which
    makes the text there, runs the analyzers and sends the findings back tagged with the
    revision they were computed for. A result for an older revision than the document's is
    mapped forward through the change log (findings whose text was edited are dropped) and never
    replaces findings computed for a newer revision (per analyzer and file, also against the
    analysis on save: `editor::take`, `FileFindings::revisions`); a reopened document starts
    afresh. **Python**: `ruff check --stdin-filename <path> -` with the inspection profile's rules
    (basedpyright/pyright findings stay live through the language server). **C/C++**: clang-tidy
    (only when installed) on a temporary copy of the buffer, compiled with the file's real
    command from `compile_commands.json` (the source argument rewritten to the copy, the file's
    own directory first on the include path, `-p` a one-entry database next to the copy; without
    an entry the defaults with the project's include directories), the real file's `.clang-tidy`
    passed with `--config-file`; findings and fixes are moved back to the real path and the copy
    removed. clangd's diagnostics are live for open documents through the language server (as
    before; now tested as you type). **SQL**: the SQL inspections of `.sql` files and database
    consoles (`sql_lang.rs`) wait the same delay and follow the same switch (off: an edited file
    is checked when it opens and after a save); a file without a connected data source is now
    checked on a worker thread (a 10k-line file took ~60 ms on the UI thread here; the pump that
    starts it now ~50 µs), with checks against a connected schema still on the UI thread.
    **Rust**: nothing new per keystroke (rust-analyzer's diagnostics are live, Clippy stays on
    save). **Analysis on open for every language** (QA M15 #8 was Python only): an open buffer is
    analyzed at once by the analysis while typing; the analysis on save also runs on open for what
    it covers there (clangd without its language server, Clippy when it runs on save, Ruff and
    clang-tidy when typing analysis is off). The analysis on save leaves out what the live
    analysis already keeps current for an open buffer (Ruff, clang-tidy), and Inspect Code's
    findings of those analyzers for an open document are not drawn twice. Settings: Analyze while
    typing per language (`analysis_while_typing_python`, `_cpp`, `_sql`, on by default) and the
    delay on Settings › Editor › Inspections; Power Save mode pauses it (runs in flight are
    cancelled; what was typed meanwhile is analyzed when it ends). Agents:
    `analysis.fileFindings` reports the open document's `revision`, `modified`, `pending` (a run
    due or in flight, live or on save), findings with `source: "live"` and the `revision` the run
    analyzed, and `live: {language, enabled, powerSave, analyzers, computedFor, pending, running,
    delayMs, last}`; `waitMs` through `codecraft_execute` waits without blocking the IDE
    (`agent_tools::Wait::Pending`, re-running the command each pump) and answers `timedOut: true`
    with the state so far when it runs out; `analysis.analyzeFile` also re-runs the live
    analyzers now. clang-tidy 22 fix: with no checks from the profile or a `.clang-tidy` it ran
    with only `clang-diagnostic-*` and refused ("no checks enabled"), so Inspect Code and the
    analysis on save got nothing from it (item 57); it now gets `clang-diagnostic-*,clang-analyzer-*`.
    Measured (this machine, test profile): 200 keystrokes in ~150 ms start one Ruff run; a pump
    after a keystroke on a 10k-line Python file costs ~10–25 µs with or without the live
    analysis; ~5–10 µs per keystroke on a 10k-line SQL file. Tests: unit tests (languages,
    compile-command rewriting, stdin processes with cancellation and 4 MB inputs, an older result
    never replacing newer findings, mapping forward and dropping touched findings, hostile and
    closed states), `crates/engine/tests/analysis_live.rs` (13: the real ruff typing, mapping and
    clearing, Alt+Enter's fix; 200 quick keystrokes → at most two runs and the last run read the
    final buffer; cancellation killing the run; a result for an older revision mapped forward;
    Power Save and the setting; `codecraft_execute analysis.fileFindings {waitMs}` and its
    timeout; per-keystroke cost on 10k-line Python and SQL files; a fake clang-tidy checking the
    copied buffer and the rewritten compile command; the real clang-tidy finding a typed compile
    error through the copied command; the real clangd reporting an unsaved edit over LSP; SQL as
    you type and with the setting off; Clippy on open for Rust with a stand-in cargo) and
    egui_kittest `crates/ui-egui/tests/analysis_live_ui.rs` (2: typing underlines an unused
    import without saving and undo clears it; the Inspections page's switches, the delay and the
    Power Save note). The M15 tests about the analysis on save turn the Python/C++ switches off
    (`analysis_editor.rs`), and `qa_m15.rs` expects `source: "live"` on open.
    Remaining: no basedpyright/pyright here, so Python's language-server findings while typing
    are untested (unchanged M15 path); Ruff runs per file (no project-wide re-check of files
    importing the edited one); clang-tidy re-runs the whole translation unit after each pause
    (seconds on heavy C++; cancelled by the next edit) and analyzes `.c/.cpp/.m` files, not
    headers (clangd covers those); SQL checks against a connected data source's schema still run
    on the UI thread, once per pause; with Analyze while typing off, an edited SQL file keeps its
    last problems at their old positions until it is saved; a Rust syntax pass while typing
    without rust-analyzer (the plan's "light syntax pass") was left out; at most two live runs
    run at once (others wait their turn) and buffers over 4 M chars are analyzed on save only;
    `waitMs` waits only through `codecraft_execute` (a direct `analysis.fileFindings` answers at
    once with a note).

64. DataGrip queries (track DQ): **bind parameters everywhere CodeCraft sends values**
    (`codecraft_db::bind`, `Connection::execute_bound`). Grid edits (Open Table and console
    results), data import (multi-row INSERTs, batches split under each server's parameter limit:
    SQL Server 2,000, SQLite 32,000), running a Compare Data sync script, full-text search
    (Data Tools), the console parameter prompt, `db.execute`/`db.runFile` `params`, Explain with
    parameters and agents' `db_query {sql, params}` all send values next to the SQL in the
    driver's native placeholders: PostgreSQL `$n` (extended protocol, text format typed by the
    server's inference — numeric, timestamptz, uuid, json/jsonb, enums, arrays parse as the
    server parses literals; bytea binary), MySQL/MariaDB `?` (binary protocol), SQLite `?n`,
    SQL Server `@Pn` (sp_executesql: nvarchar/bigint/float/bit/varbinary), ClickHouse
    `{pn:Type}` as HTTP `param_pn` in the Escaped format (and the user's own `{name:Type}`).
    NULL is always the `NULL` keyword. Previews and the Output log show the statement with
    placeholders and a `-- parameters: $1 = …` line (long values shortened); where a driver
    can't bind (DuckDB CLI, Redis) or generated bulk statements would put values in a URL
    (ClickHouse imports/sync) escaped literals remain and the preview says so on its first line.
    The prompt has a kind per parameter: Value (NULL, canonical integers, true/false, `'quoted'`
    text, else text — `007` stays text), Text (exactly as typed), SQL expression (inserted as
    typed); kinds are remembered per console. `params` take an object by name (with or without
    the sigil) or an array in order; strings are text, `{"hex": …}` bytes, `{"sql": …}` an
    expression (refused for agents; through `codecraft_execute db.execute` it is judged as part
    of the SQL, so the read-only classification never depends on values). Round trips of
    quotes, backslashes, NUL (SQLite text; PostgreSQL refuses NUL in text with a clear error
    and nothing is saved), unicode, emoji, 1 MiB text, all 256 byte values, NULL vs empty text,
    i16/i64/f64 limits, NaN/±Infinity, numeric(38 digits), json/jsonb, uuid, timestamps with
    zones and dates: SQLite and a real local PostgreSQL (`crates/db/tests/bind_params.rs`,
    `crates/engine/tests/database_dq.rs`); MySQL, SQL Server and ClickHouse bind values by unit
    tests and the ClickHouse fake server. **Console query results are editable** when the
    query reads one table (`codecraft_db::query_table`: no joins, subqueries, aggregates,
    window functions, DISTINCT, GROUP BY/HAVING, set operations, table functions, other
    databases or several statements) and the result shows its primary key, else a unique key;
    plain column references (aliases too) are editable, computed columns read-only
    (`db.getChanges` lists `editableColumns` and the `target`). Unqualified tables resolve in
    the console's schema (the IDE's switch, else the data source's default); after a typed
    `USE`/`SET search_path`/`SET ROLE`/… on that connection they must be qualified. The same
    pending-changes UI, savepoint submit inside an open transaction, exact errors and reload as
    Open Table; otherwise the grid toolbar says `read-only: <reason>`. Fixed on the way: the
    production-guard confirmation of a whole SQL file dropped its parameter values. Remaining:
    Create/Modify Table default values stay literals (no server binds parameters in DDL);
    the "open hit" filter of full-text search and hand-typed filters are SQL text; the grid
    still lets a computed column's cell enter edit mode (the engine refuses the change with the
    reason); a search_path changed inside a PostgreSQL function (or a server-side default
    the meta connection does not share) is not noticed, so qualify tables in such sessions;
    SQL Server's dbo fallback for names missing from the user's default schema is not followed
    (that result stays read-only); MySQL, MariaDB, SQL Server and
    ClickHouse binding not run against real servers here (none available); Explain on SQL
    Server inlines literals (SHOWPLAN runs batches).

65. Signed builds and CI (track SN, `docs/release.md`): `cargo xtask bundle --sign <identity>`
    (default ad hoc `-`, or `CODECRAFT_SIGN_IDENTITY`) signs nested code inside-out (nested
    bundles and Mach-O files, deepest first; no `--deep` signing), then the app with the hardened
    runtime (`--options runtime`, also for ad-hoc builds), a secure timestamp for real identities
    (`--timestamp=none` ad hoc) and a minimal, documented entitlements file
    (`apps/codecraft/macos/CodeCraft.entitlements`: only `automation.apple-events`, for programs
    run from the Terminal and run configurations, with `NSAppleEventsUsageDescription` in
    Info.plist; no JIT, unsigned memory, DYLD, library-validation, `cs.debugger` or
    `get-task-allow`), verifies with `codesign --verify --deep --strict --verbose=2` and fails
    unless `codesign --display` shows the runtime flag; `cargo xtask dmg --sign` signs and verifies
    the image too; `cargo xtask notarize --profile <keychain profile> [--dmg|--app] [--keychain]`
    runs `notarytool submit --wait --output-format json`, prints `notarytool log` when the
    verdict is not Accepted, then `stapler staple`/`validate` and `spctl -a -vv -t install` (`-t
    exec` for an app); credentials only through the user's notarytool keychain profile;
    `--dry-run` on every packaging task prints the exact commands and runs/writes nothing. Unit
    tests cover every command line (inside-out order, entitlements only on the app, no secrets in
    notarytool arguments, JSON verdict parsing, option parsing, dry runs writing nothing), the
    entitlements file agreeing with the documented list and `plutil -lint`, and a test that ad-hoc
    signs a tiny bundle with a nested helper and checks verification, the runtime flag on both,
    the embedded entitlements and that tampering is caught. `.github/workflows/ci.yml` (clippy
    `-D warnings`, `cargo test --workspace`, `xtask layers`, `xtask parity` + `git diff
    --exit-code` on macOS and Linux; `cargo check --workspace` on Windows; rustfmt skipped because
    the tree is not rustfmt-clean, ~1000 diffs) and `.github/workflows/release.yml` (tag `v*` must
    match the workspace version; macOS dmg Developer ID-signed from a p12 imported into a
    temporary keychain and notarized with credentials stored in that keychain when the secrets
    exist, ad hoc otherwise, keychain deleted in an `always()` step; Linux tarball; Windows zip;
    a draft GitHub release whose notes say whether the dmg is notarized); both pass `actionlint`.
    Cross-platform: the whole workspace (all targets) type-checks for
    `aarch64-unknown-linux-musl` with a check-only C compiler stand-in (recipe in
    `docs/release.md`); the non-Unix branches of 12 crates (text, syntax, fs, cargo, lsp,
    workspace, vcs, agent, dap, profile, remote, xtask) check cleanly on `wasm32-unknown-unknown`
    as a stand-in for Windows; `term`'s `signal_name` is now Unix-only (dead code elsewhere).
    Locally verified: an ad-hoc `cargo xtask dmg` of the real app (hardened runtime flags
    `adhoc,runtime`, entitlements embedded, the signed binary starts, the dmg's signature and
    checksum valid). Remaining: nothing has been signed with a Developer ID or notarized (no
    identity or Apple contact was allowed), so the notarytool/stapler/spctl path and the
    release workflow's keychain steps have never run; neither workflow has run on GitHub (Linux
    tests have never run, Windows has never compiled: no Windows target here); actions are pinned
    to exact tags, not commit SHAs; the macOS dmg is Apple silicon only (no universal binary); no
    `.deb`; test modules in `engine` (at least `profiler_cmds`, `profiler_agent_cmds`,
    `docker_cmds`) use `std::os::unix` without a cfg, so `cargo test` would not compile on Windows
    (left alone: other tracks own those files; CI's Windows job runs `cargo check` only); programs run from
    CodeCraft can't use the camera or microphone under the hardened runtime (entitlements not
    requested); the tree still needs a one-time `cargo fmt` before CI can check formatting.

66. Lead follow-ups (2026-10-17): `.codecraft/` is excluded from the project scan like `.idea`
    (Project view, Search Everywhere, Go to File, Find in Files, the TODO scan and the file
    watcher all use the default `ScanOptions`); its files still open by path. Agents always ask
    before acting on an SSH host or Docker container: a `remote` capability (Off or Ask, never
    Allow) is needed in addition to the call's own one for remote run targets (a `target` param
    or a configuration whose target is remote), `docker.*`, `remote.*`, deployment, SSH,
    remote-interpreter and `debug.pythonRemote` commands, and SQL on data sources behind an SSH
    tunnel; its approval card is once-only (no "Always", Auto jobs asked too) and headless
    servers refuse it. Remaining: a built-in agent's own shell tool (e.g. Claude Code running
    `ssh` or `docker` itself) is outside CodeCraft's tools and governed by that agent's own
    permission prompts and mode; when a call names no target or configuration (`debug_start {file}`), a project with any
    remote configuration asks (pass `target: "local"` to stay local).

67. Terminal sessions (2026-10-17): tabs can be renamed in place (double-click, right-click ›
    Rename Session…), and a given name wins over program titles. The project's saved session
    keeps its shell and Claude Code tabs (name, directory, selected tab); on reopen each gets a
    fresh shell with its **own command history** (zsh via a `ZDOTDIR` wrapper, bash via
    `--rcfile`, fish via `fish_history`; the user's history loads first, the tab's on top) and
    its **earlier output** above the new prompt. A `claude` shim first on the tab's `PATH` and
    CodeCraft's own Claude Code tabs pass `--settings` with a `SessionStart` hook that records
    the session id; a tab whose Claude Code was running when CodeCraft closed runs
    `claude --resume <id>` on restore (a fresh session when the transcript is gone). Files live
    in `<config>/terminals/<project>/`, never in the project. Remaining: verified with a fake
    `claude` only, never against the real CLI (that `--settings` hooks merge with the user's
    own and need no review prompt); flags the user started `claude` with (`--model`, permission
    mode) are not repeated on resume; restored output is plain text (no colours); other shells
    (nu, xonsh, sh) get no per-tab history; the shell's directory is read every 5 s, so a `cd`
    just before quitting is caught by the final save only.
    Remote projects (2026-11-22): a shell tab on the project's SSH host gets the same per-tab
    history and Claude Code tracking, kept **on the host** under `~/.codecraft/terminals/`
    (`terminal_remote.rs`): the one `ssh` command that opens the tab writes the startup files and
    `claude` shim there (private, rewritten on every connect) and starts the shell with its own
    `HISTFILE`; the tab's Claude record is read back every 10 s over the project's connection
    (one `ssh`, off the UI thread) so the snapshot holds the last known session without
    connecting at save time. A restored tab reconnects, starts in the directory Claude Code ran
    in, and runs `claude --resume <id>` there; closing a tab removes its files on the host.
    Remaining: the record is only as fresh as the last poll (a `claude` that ended in between
    is resumed anyway), the transcript is not checked (a missing one makes `claude` say so),
    only zsh/bash/fish get per-tab history, an unwritable `~/.codecraft` or a `$HOME` with odd
    characters falls back to the plain login shell, files of tabs never closed stay on the
    host, a `cd` in a remote tab is not tracked (remote shells send no OSC 7; Claude's own
    directory is), and `ssh host` typed into a local tab is not restored or reconnected. Tested
    against a fake `ssh` and `claude` only.
68. Releases and versions (2026-10-17): the display name is **Code Craft** (window title, app
    menu, About, Info.plist, desktop entry, installer); MIT only (`LICENSE`); Help › About shows
    the version, build commit and date, platform, license and links, with Copy Version Info;
    `codecraft --version` / `codecraft-cli --version`. `cargo xtask version` prints or bumps the
    workspace version (Cargo.toml and the workspace's Cargo.lock entries); `./release.sh
    patch|minor|major` (or Actions › New version) bumps, commits, tags and pushes; releases are
    started by hand (a tag push starts nothing): the Release workflow now also builds a `.deb`
    (on Ubuntu 22.04) and an Inno Setup installer, writes SHA256SUMS, and without a tag only
    builds the packages. Remaining: neither workflow has run on GitHub yet; macOS is Apple
    silicon only (no Intel or universal build); Linux and Windows are x64 only; Windows binaries
    aren't Authenticode-signed (SmartScreen warns) and `codecraft.exe` has no embedded icon; no
    AppImage/Flatpak, Homebrew cask or winget manifest; no in-app update check; file names keep
    `CodeCraft` (`CodeCraft.app`, `CodeCraft-<version>.dmg`); feedback on "CodeCraft itself"
    now prepares a managed source clone in packaged builds; `CODECRAFT_SOURCE_DIR` remains an optional developer override.

## M17 — SSH projects (pass 2, partial, 2026-10-20)

69. Remote projects retain pass 1's new-window opening, persistent marker/status, private
    ControlMaster, bounded ignore-aware rsync snapshots, conflict-preserving baseline and checked
    save uploads. Pass 2 adds automatic detection: bounded inotify over SSH with trailing
    debounce; a short SSH-side metadata fingerprint when inotify is absent or fails,
    with idle backoff (3/10/30/60 seconds), slower unfocused polling and a persistent interval/disable setting.
    `remote.project.autoRefresh` persists pause/resume and is exposed in the status menu and
    File Transfer. Disconnect stops detection; Reconnect resumes it. Engine commands, pump,
    saves and repository-changing Git workers coordinate mirror writes; dirty buffers stay
    protected even when edited during download. Clean editors reload and LSP gets watcher events.

    Responsiveness follow-up: each terminal now has an unshared lowdelay SSH connection,
    while helpers inherit nice/optional ionice. A fake-SSH PTY harness with 60 ms RTT, a
    64 KiB/s cap and competing traffic measured roughly 640–649 ms shared versus 62–65 ms
    isolated; this models queueing, not a real network. Inotify uses a fixed list capped at
    2,048 directories with fallback reasons, and polling has time/size/depth bounds. Events
    use trailing debounce and 2/5/15/30 s spacing; terminal activity postpones automatic work.
    `.claude/` and `.cache/` join project exclusions; ordinary logs remain included.
    `remote.project.autoRefresh {helpersDisabled:true}` persists a small-host helper stop.
    Mirror apply coordinates one file at a time; protected buffers no longer lock across
    reconciliation. Terminal input/pumping continues during apply, empty syncs skip UI tree
    work, and changed-file reads run on workers. Terminal snapshots/tick do not wait for the
    parser, and output wakes are capped near 60/s. Diagnostics exposes echo medians, refresh
    state/reasons, helper channel ages/counts and rate-limited named frame stalls, plus worker
    RTT/load probes. Real-host load, login-shell cost, AcceptEnv, Claude redraw and WAN
    performance remain unverified. See docs/m17-plan.md for evidence and gate results.

    New files/folders and refactor create/rename/delete propagate through a serialized checked
    operation queue. Destructive operations compare the accepted file/directory baseline on the
    host; failures retain local results and report how to reconcile them. Closed-file refactor
    edits use checked uploads. File Transfer lists conflicts with command-driven Compare,
    Keep Mine, Take Remote and Merge, reusing the diff/three-way merge views; editor tabs show
    a warning. Refused uploads fetch incoming conflicts and pause the upload queue while keeping
    the connection usable for resolution. Merge Apply refuses a changed incoming snapshot, and uploads still check the host.

    Rust-analyzer, clangd and basedpyright/pyright use SSH stdio. The standalone L0 mapper handles
    both directions at the JSON-RPC boundary: roots/options, URI object keys, diagnostics,
    locations, workspace/resource edits, watcher patterns and progress titles, with buffer/edit
    text left intact. Canonical roots resolve on reconnect; open-buffer server kinds restart.
    External sources fetch into a bounded read-only cache; refactoring refuses cache writes.
    Checked save completion sends didSave after upload; rust-analyzer's check/clippy runs remotely.
    Version probes reject broken proxies, cache per host/language until reconnect and extend PATH.
    Missing tools notify once with install/fallback commands. Explicit installs log output; local
    fallback clearly analyses the mirror without the remote toolchain. Crashes retry at 2/4/8 s,
    then stop after three retries. Bulk traffic uses its own master/socket; browsing stays concurrent.
    Master failures expose stderr. `remote.diagnostics` reports masters, sockets, work and bounded
    invocation timings, compares shared/fresh RTTs and checks the master with `ssh -O check`.

    New/restored shell terminals use SSH with a tty in the remote directory; session identity,
    titles/output and mapped OSC-7 cwd are retained. `terminal.newRemote` is explicit; ordinary
    new terminals default to it in a remote project. Local Claude tabs and known local Claude shell resumes keep their original machine.
    New/rebuilt run configurations and Run/Test/Debug/Profile default to the project's SSH
    target. Pending checked saves are reported before a run. Managed runs record a remote pgid
    under a private per-run directory, require setsid, and kill that group through SSH on Stop,
    Disconnect, close and quit. Stop is idempotent so repeat signals cannot cut off cleanup.
    Console/compiler paths map back to the mirror or the external source cache.

    Remaining (M17 is **not complete**): fallback polling uses GNU find metadata with default
    directory pruning; same-size/same-timestamp edits require inotify
    or an explicit checksum refresh. Per-directory .gitignore is enforced by rsync rather than
    the inotify event filter, so ignored events can trigger extra work. Generic recursive copy
    and generated populated subtrees still need full publication; directory operations refuse
    excluded remote contents absent from the baseline. File/directory type conflicts require
    manual reconciliation; file resolution actions refuse them without changing local contents.
    Remote root transfer paths keep the existing safe-character restriction. Tree intents are ordered but in-memory;
    durable reopen/reconnect replay remains track 6. Run starts require retry after pending
    uploads rather than waiting automatically. Remote terminal per-tab history and remote Claude
    hooks are not provided (ordinary host history and existing local Claude behavior remain).

    External processes cannot honor the in-process mirror lock, and there is no server-side
    atomic synchronization protocol. Cross-window/process queue ownership, physical-host alias
    deduplication, abandoned transfer/run-state cleanup, live byte progress and cancelling a busy
    transfer remain incomplete. Mirrored projects exclude .git; remote VCS is not implemented.
    Remote Debug/Profile target defaults do not replace track 5 debugger/profiler validation.
    Track 6 still owns ssh -G / Match, askpass and robust retained queues. ~~automatic
    reconnect~~ (2026-12-14: a lost connection, also one only a remote terminal noticed (its
    ssh ended with 255), reconnects by itself after 5/10/30/60 s, never after Disconnect or for
    authentication/host-key/configuration failures; once back, the mirror syncs (changes made on
    the host meanwhile were missed before) and the remote tabs the connection took down reopen
    in place, resuming the Claude Code or agent session they ran then, at most 3 times in two
    minutes; such tabs are also kept by the session snapshot for the next start).

    Follow-up verification: 46 focused remote engine and 7 remote UI tests pass, including proxy
    rejection, toolchain-aware probing, installation/fallback, bounded retries, adaptive polling,
    concurrent browsing, retained refresh intent, socket separation and master stderr/shutdown.
    All-target clippy for engine/remote/UI, layers and regenerated parity pass. Remote has 52
    passes and two existing loopback tests blocked with Operation not permitted. The broad engine
    run has 852 passing and 10 failing unit tests (socket/process permissions, watcher and notebook
    caches); later agent/debugger integrations fail or stall, so it was interrupted after over
    360 seconds of test runtime. Full UI completed 111 passes and 3 failures (debug adapter,
    GPU adapter, loopback socket), then was interrupted after over 360 seconds in the QA gallery.
    The full gate remains non-green. All SSH fixtures are fake;
    real-host authentication, actual socket reuse, aarch64 installation and WAN latency/throughput
    require a host rerun. Earlier LSP mapping, local Claude restore and mirror-permission checks
    remain recorded in docs/m17-plan.md.


## M18 — self-update safety and feedback builds

70. The standalone version store, stable release launcher/factory payload, atomic pointers,
    health supervision, automatic fallback, bounded configuration snapshots, running-version
    GC protection, logging and Help › Versions & Rollback… are implemented in pass 1.
    Pass 2 adds managed source, preflight, background builds and confirmed Accept/restart/session
    handoff. Native Dock/menu identity, Gatekeeper/TCC and ad-hoc rebuilt app
    behavior require manual macOS verification. Shift-launch detection is omitted; use
    `codecraft-launcher --factory` independently of corrupt pointer/metadata files.
    Design and exact validation: [m18-plan.md](m18-plan.md).

M18 pass 2 adds managed source, preflight, background payload builds, confirmed Accept/build/restart,
PID handoff, sensitive agent policy and a real offline rollback smoke. Native Dock/menu identity,
Gatekeeper/TCC, live GUI session restoration and real-agent acceptance still require manual checks;
see `docs/m18-plan.md` for validation and platform limits.

## M19 — Spec View

71. The Spec View (a tool window under Project; `docs/spec-view.md`) reads `specs/<feature>/`,
    links code to requirements, reports each requirement's status (spec changed / code changed /
    unlinked / linked / in sync, from text and code fingerprints), lists the public code no
    requirement covers, edits requirements and ticks tasks in place, and hands a requirement to a
    coding agent: **Implement** (a diff of code, tests and ticked tasks to approve) and **Reconcile**
    (for code that moved: the agent classifies the change as refactor / violation / evolution /
    addition and proposes a spec edit that a human accepts). Remaining: a failing-linked-test
    signal for "code changed", EARS linting in the view, choosing the agent and mode in the view,
    a setting for the specs directory, and auto-trigger (off by default; nothing starts an agent
    without a click or a command). The sync baseline is per checkout (`.codecraft/spec-state.json`),
    not shared through git. Spec files show once saved (the code side is live). Not verified on
    Windows or Linux.
