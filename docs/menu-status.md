# Menu status: what every menu item actually does

Generated from the menu probe (`crates/ui-egui/src/menu_probe.rs`). Unlike
`docs/parity-checklist.md`, which counts a menu item as live once a command is registered for it,
the probe **runs** each item the way a click does (the command with the params the menu sends) in
a headless window on a fixture Cargo project in a Git repository (one committed file with an
uncommitted edit, caret on an identifier, toolbar hidden), and records what changed on screen.

Limits: the whole-menu run has rust-analyzer off; the items it greys out were re-probed with
rust-analyzer running (`CODECRAFT_PROBE_LSP=1`). The network is not used, so remote features
report what they do without it; native dialogs, browser tabs and the clipboard are captured,
not shown; each item starts from a fresh project, so items needing a prior step (a running
debugger, a selection, a test run) show their idle behaviour. "No visible change" and "Status
message only" are leads to check by hand, not proven bugs.

Regenerate: run the probe as its module docs say, then `python3 tools/menu_probe_report.py`.

## Findings

- **Fixed: Git windows with the toolbar hidden.** The Compare window (Show Diff, Compare with
  Revision/Branch), the Git dialogs, the gutter hunk popup and the merge editor were drawn by the
  toolbar's branch widget, so with View › Appearance › Toolbar off they never appeared. They are
  now drawn every frame.
- **Fixed: Branches popup with the toolbar hidden.** Git › Branches…, VCS Operations (⌃V) and the
  editor menu's Git › Branches… opened a popup anchored to the same widget; it now opens at the
  top of the window when the widget is not shown.
- **Fixed: navigation path in the status bar.** The default placement (In Status Bar) drew the
  path only while the status bar had no message, and messages stay, so the path was rarely seen.
  The path and the message are now shown side by side.
- **Fixed: Change Signature.** rust-analyzer has no change-signature refactoring, so the item only
  ever answered “No signature refactorings available here”. It is now native: a dialog (types,
  order, added parameters with the value calls pass, removed parameters, return type) that
  rewrites the definition and every call the call hierarchy finds, also inside macro arguments.
- **Fixed: Inline applied twice.** Pressing Inline again before rust-analyzer answered applied
  every answer, the later ones to text the first had already changed (a corrupted file). An
  answer for text that changed since is now dropped. Inline itself works on calls; inside macro
  arguments (`println!(…, greet(who))`) rust-analyzer offers nothing, and the message now says so.
- **Fixed: Run menu labels.** “Run  with Coverage” (two spaces) and friends now name the selected
  configuration, as RustRover does: “Run 'demo' with Coverage”, or “Run with Coverage” without one.
- **Fixed: status bar widgets without a feature.** File System Sync (watcher state; click reloads
  from disk), Aggregator (background work count; click opens Processes), Grid Position (selected
  cell of a data grid), JSON Schema (the `$schema` a JSON file names) and Rust Resolve Context (the
  package and target the file is analysed in) are drawn.
- **Greyed out instead of failing:** Window › Active Tool Window › Select Next/Previous Tab and
  Close Active Tab when the tool window has no tabs; Tools › Run setup.py Task… without a setup.py.
- **Not checkable headlessly:** the other errors are missing preconditions or tools (no templates,
  no saved contexts or layouts, no upstream branch, `cargo-llvm-cov`, Valgrind on macOS, `evcxr`);
  the disabled items need a debugger session, a split editor or similar state.

## Main menu bar (449 items)

| Status | Items | Meaning |
|---|---|---|
| Works | 280 | ran and visibly did something (window, panel, dialog, editor change) |
| Responds (empty/hint) | 33 | ran and explained there is nothing to act on here; the action itself was not exercised |
| Works (painted) | 27 | ran; the change is only painted (gutter, highlighting), seen by pixel diff |
| No-op in this context | 46 | ran; nothing to do in the fixture (reason given), expected |
| Error | 11 | the command failed in the fixture project |
| Disabled | 48 | greyed out in the fixture context (reason given) |
| Skipped | 4 | not run: quits, relaunches or leaves the sandbox |
| **Total** | **449** | |

| Menu | Items | Works | Responds | Painted | Status only | No-op here | No change | Toggle only | Error | Disabled | Not impl. | Skipped |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Code Craft | 4 | 2 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 2 |
| File | 33 | 30 | 0 | 0 | 0 | 0 | 0 | 0 | 1 | 1 | 0 | 1 |
| Edit | 61 | 46 | 5 | 3 | 0 | 4 | 0 | 0 | 1 | 2 | 0 | 0 |
| View | 75 | 54 | 5 | 5 | 0 | 11 | 0 | 0 | 0 | 0 | 0 | 0 |
| Navigate | 30 | 16 | 8 | 1 | 0 | 5 | 0 | 0 | 0 | 0 | 0 | 0 |
| Code | 67 | 34 | 7 | 7 | 0 | 15 | 0 | 0 | 1 | 3 | 0 | 0 |
| Refactor | 11 | 7 | 4 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| Build | 5 | 5 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| Run | 50 | 21 | 4 | 3 | 0 | 1 | 0 | 0 | 2 | 19 | 0 | 0 |
| Tools | 22 | 15 | 0 | 0 | 0 | 0 | 0 | 0 | 1 | 6 | 0 | 0 |
| Git | 35 | 33 | 0 | 1 | 0 | 0 | 0 | 0 | 1 | 0 | 0 | 0 |
| Window | 53 | 15 | 0 | 7 | 0 | 10 | 0 | 0 | 4 | 17 | 0 | 0 |
| Help | 3 | 2 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 |

## Editor right-click menu (30 items)

| Status | Items | Meaning |
|---|---|---|
| Works | 21 | ran and visibly did something (window, panel, dialog, editor change) |
| Responds (empty/hint) | 4 | ran and explained there is nothing to act on here; the action itself was not exercised |
| Works (painted) | 1 | ran; the change is only painted (gutter, highlighting), seen by pixel diff |
| No-op in this context | 2 | ran; nothing to do in the fixture (reason given), expected |
| Error | 1 | the command failed in the fixture project |
| Disabled | 1 | greyed out in the fixture context (reason given) |
| **Total** | **30** | |

## Needs attention

### Error (12)

| Menu | Item | Command | Detail |
|---|---|---|---|
| File › New | From Template… | `file.newFromTemplate` | there are no file templates (File › Save File as Template…) |
| Edit › Bookmarks | Edit Bookmark Description… | `edit.bookmarks.editDescription` | no bookmark on this line |
| Code | Save as Live Template… | `code.saveAsLiveTemplate` | select the code to save as a live template |
| Run | Run with Coverage | `run.runWithCoverage` | Install cargo-llvm-cov to collect Rust coverage: cargo install cargo-llvm-cov && rustup component add llvm-tools-preview |
| Run | Run with Valgrind Memcheck | `run.runWithValgrindMemcheck` | Valgrind is not available on this system: it runs on Linux. Use a sanitizer instead (AddressSanitizer finds the same memory errors): cpp.runConfig.setSanitizers for a C/C++ configuration or cmake.setSanitizers for the CM |
| Tools › Tasks & Contexts | Load Context… | `tools.tasksContexts.loadContext` | there are no saved contexts (Save Context…) |
| Git | Update Project... | `git.updateProject` | The current branch has no tracked branch: push it first |
| Window › Layouts › Custom | Restore | `window.layouts.custom.restore` | there are no custom layouts (Save Current Layout as New…) |
| Window › Layouts › Custom | Save Changes | `window.layouts.custom.saveChanges` | there are no custom layouts (Save Current Layout as New…) |
| Window › Layouts › Custom | Rename | `window.layouts.custom.rename` | there are no custom layouts (Save Current Layout as New…) |
| Window › Layouts › Custom | Delete… | `window.layouts.custom.delete` | there are no custom layouts (Save Current Layout as New…) |
| Editor context menu › Rust | Send Selection to Rust REPL | `rust.repl.sendSelection` | The Rust REPL needs evcxr. Install it with `cargo install --locked evcxr_repl` (see https://github.com/evcxr/evcxr), then press ▶ to start it. |


## Every item

### Code Craft

| Item | Command | Status | Detail |
|---|---|---|---|
| About Code Craft | `app.aboutRustRover` | Works | shows: “A native IDE written in Rust for Rust, Python, C/C++, SQL”, “A native IDE written in Rust for Rust, Python, C/C++, SQL and more, built for people and coding agents alike.”, “About Code Craft”, “Close window” |
| Settings… | `app.settings` | Works | shows: “1.0”, “13.0”, “24.0”, “AI Agents” |
| Quit Code Craft | `app.quitRustRover` | Skipped |  |
| Quit and Keep Windows | `app.quitAndKeepWindows` | Skipped |  |

### File

| Item | Command | Status | Detail |
|---|---|---|---|
| New › Project… | `file.new.project` | Works | opens a native folder/file dialog |
| New › Project from Version Control… | `file.new.projectFromVersionControl` | Works | shows: “/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p5”, “Cancel”, “Clone”, “Clone Repository” |
| New › Directory | `file.new.directory` | Works | shows: “Cancel”, “New Directory”, “OK” |
| New › Python Package | `file.new.pythonPackage` | Works | shows: “Cancel”, “New Python Package”, “OK” |
| New › Cargo Crate | `file.new.cargoCrate` | Works | shows: “Cancel”, “New Cargo Crate”, “OK” |
| New › File | `file.new.file` | Works | shows: “Cancel”, “New File”, “OK” |
| New › Scratch File | `file.new.scratchFile` | Works | shows: “C  (.c)”, “C++  (.cpp)”, “Close window”, “JSON  (.json)” |
| New › From Template… | `file.newFromTemplate` | Error | there are no file templates (File › Save File as Template…) |
| Open… | `file.open` | Works | opens a native folder/file dialog |
| Close Project | `file.closeProject` | Works | shows: “A native Rust IDE”, “New Project”, “Open”, “Recent Projects” |
| Remote Development… | `file.remoteDevelopment` | Works | shows: “Browse Folders…”, “Cancel”, “Close window”, “Open Project in New Window” |
| File Properties › File Encoding | `file.fileProperties.fileEncoding` | Works | shows: “Close window”, “Convert”, “Current: UTF-8”, “File Encoding” |
| File Properties › Remove BOM | `file.fileProperties.removeBom` | Disabled | the file has no BOM |
| File Properties › Add BOM | `file.fileProperties.addBom` | Works | shows: “Added BOM”, “UTF-8 BOM” — status: “Added BOM” |
| File Properties › Associate with File Type… | `file.fileProperties.associateWithFileType` | Works | shows: “*.rs”, “Close window”, “File name pattern:”, “File type:” |
| File Properties › Make file read-only | `file.fileProperties.makeFileReadOnly` | Works | shows: “The file is read-only”, “🔒” — status: “The file is read-only” |
| File Properties › Line Separators › CRLF - Windows (\r\n) | `file.fileProperties.lineSeparators.crlfWindows` | Works | shows: “CRLF”, “Line separator: CRLF” — status: “Line separator: CRLF” |
| File Properties › Line Separators › LF - Unix and macOS (\n) | `file.fileProperties.lineSeparators.lfUnixAndMacOS` | Works | shows: “Line separator: LF” — status: “Line separator: LF” |
| Local History › Show History… | `file.localHistory.showHistory` | Works | shows: “Close window”, “Local History: main.rs”, “No local history yet. Snapshots are taken when files are saved or change on disk.” |
| Local History › Show History for Selection… | `file.localHistory.showHistoryForSelection` | Works | shows: “Close window”, “Local History: main.rs lines 7–7”, “No local changes to the selected lines.” |
| Local History › Show Project History… | `file.localHistory.showProjectHistory` | Works | shows: “Close window”, “Local History: Project”, “No local history yet. Snapshots are taken when files are saved or change on disk.” |
| Local History › Recent Changes | `file.localHistory.recentChanges` | Works | shows: “Close window”, “No local history yet. Snapshots are taken when files are saved or change on disk.”, “Recent Changes” |
| Local History › Put Label… | `file.localHistory.putLabel` | Works | shows: “Cancel”, “Close window”, “Label name:”, “OK” |
| Save All | `file.saveAll` | Works | shows: “All files are saved” — status: “All files are saved” |
| Reload All from Disk | `file.reloadAllFromDisk` | Works | shows: “Reloaded 1 file(s) from disk” — status: “Reloaded 1 file(s) from disk” |
| Invalidate Caches… | `file.invalidateCaches` | Skipped |  |
| New Projects Setup › Settings for New Projects… | `file.newProjectsSetup.settingsForNewProjects` | Works | shows: “1.0”, “13.0”, “24.0”, “AI Agents” |
| New Projects Setup › Run Configuration Templates… | `file.newProjectsSetup.runConfigurationTemplates` | Works | shows: “+ Add”, “--message-format=json-diagnostic-rendered-ansi”, “Apply”, “Cancel” |
| Save File as Template… | `file.saveFileAsTemplate` | Works | shows: “Cancel”, “Close window”, “Extension:”, “Name:” |
| Export › Files or Selection to HTML… | `file.export.filesOrSelectionToHtml` | Works | opens file:///var/folders/z0/n9568ly91c71c32h2ph5g5km0000gn/T/codecraft-export/main.rs.html — status: “Exported to /var/folders/z0/n9568ly91c71c32h2ph5g5km0000gn/T/codecraft-export/main.rs.html” |
| Print… | `file.print` | Works | opens file:///var/folders/z0/n9568ly91c71c32h2ph5g5km0000gn/T/codecraft-export/main.rs.html — status: “Opened a printable page in the browser” |
| Power Save Mode | `file.powerSaveMode` | Works | shows: “Power Save”, “Power Save Mode is on: code insight and background tasks are limited” — status: “Power Save Mode is on: code insight and background tasks are limited” |
| Scratches | `file.scratches` | Works | shows: “Close window”, “New Scratch File…”, “No scratch files. Create one with Shift+Cmd+N.”, “Scratches” |

### Edit

| Item | Command | Status | Detail |
|---|---|---|---|
| Undo | `edit.undo` | Responds (empty/hint) | “Nothing to undo” |
| Redo | `edit.redo` | Responds (empty/hint) | “Nothing to redo” |
| Cut | `edit.cut` | Works | copies to clipboard (32 chars) |
| Copy | `edit.copy` | Works | copies to clipboard (32 chars) |
| Copy as Plain Text | `edit.copyAsPlainText` | Works | copies to clipboard (32 chars) |
| Copy Path/Reference… | `edit.copyPathReference` | Works | copies to clipboard (92 chars) — status: “Copied /private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p42/demo/src/main.rs” |
| Paste › Paste | `edit.paste.paste` | No-op in this context | clipboard empty in the probe |
| Paste › Paste from History… | `edit.paste.pasteFromHistory` | Works | shows: “The clipboard history is empty” — status: “The clipboard history is empty” |
| Paste › Paste as Plain Text | `edit.paste.pasteAsPlainText` | Works | shows: “8:1” |
| Delete | `edit.delete` | Works (painted) | 1431 px changed |
| Search In Selection | `edit.searchInSelection` | Works | shows: “.*”, “0 results”, “Cc”, “W” |
| Find › Find… | `edit.find.find` | Works | shows: “.*”, “0 results”, “Cc”, “W” |
| Find › Replace… | `edit.find.replace` | Works | shows: “.*”, “0 results”, “Cc”, “Replace” |
| Find › Find Next Occurrence | `edit.find.findNextOccurrence` | Works | shows: “.*”, “13:13 (5 chars)”, “3/4”, “Cc” |
| Find › Find Previous Occurrence | `edit.find.findPreviousOccurrence` | Works | shows: “.*”, “2/4”, “7:25 (5 chars)”, “Cc” |
| Find › Select All Occurrences | `edit.find.selectAllOccurrences` | Works | shows: “7:25 (5 chars)” |
| Find › Add Selection for Next Occurrence | `edit.find.addSelectionForNextOccurrence` | Works | shows: “7:25 (5 chars)” |
| Find › Unselect Occurrence | `edit.find.unselectOccurrence` | No-op in this context | needs a multi-occurrence selection |
| Find › Search In Selection | `edit.find.searchInSelection` | Works | shows: “.*”, “0 results”, “Cc”, “W” |
| Find › Scroll to Results During Typing | `edit.find.scrollToResultsDuringTyping` | Works | shows: “Scroll to results during typing: off” — status: “Scroll to results during typing: off” |
| Find › Next Occurrence of the Word at Caret | `edit.find.nextOccurrenceOfTheWordAtCaret` | Works | shows: “14:32 (5 chars)” |
| Find › Previous Occurrence of the Word at Caret | `edit.find.previousOccurrenceOfTheWordAtCaret` | Works | shows: “1:9 (5 chars)” |
| Find › Find in Files… | `edit.find.findInFiles` | Works | shows: “.*”, “Cancel”, “Cc”, “File mask:” |
| Find › Replace in Files… | `edit.find.replaceInFiles` | Works | shows: “.*”, “Cancel”, “Cc”, “File mask:” |
| Find › Search Structurally… | `edit.find.searchStructurally` | Works | shows: “Cancel”, “Close window”, “Find”, “Language:” |
| Find › Replace Structurally… | `edit.find.replaceStructurally` | Works | shows: “Cancel”, “Close window”, “Find and Preview”, “Language:” |
| Find Usages › Find Usages | `edit.findUsages.findUsages` | Works | shows: “1  fn greet(name: &str) -> String {”, “14  assert_eq!(super::greet("a"), "Hi, a!");”, “3 result(s) in 1 file(s)”, “3 usage(s) found” — status: “3 usage(s) found” |
| Find Usages › Find Usages Settings… | `edit.findUsages.findUsagesSettings` | Works | shows: “Cancel”, “Close window”, “Current file”, “Find” |
| Find Usages › Show Usages | `edit.findUsages.showUsages` | Works | shows: “Usages of 'greet' (3)” |
| Find Usages › Find Usages in File | `edit.findUsages.findUsagesInFile` | Works | shows: “1  fn greet(name: &str) -> String {”, “14  assert_eq!(super::greet("a"), "Hi, a!");”, “3 result(s) in 1 file(s)”, “3 usage(s) of 'greet' found in the file (Escape removes the highlighting)” — status: “3 usage(s)  |
| Find Usages › Highlight Usages in File | `edit.findUsages.highlightUsagesInFile` | Works | shows: “3 usage(s) of 'greet' found in the file (Escape removes the highlighting)” — status: “3 usage(s) of 'greet' found in the file (Escape removes the highlighting)” |
| Find Usages › Next Highlighted Usage | `edit.findUsages.nextHighlightedUsage` | Works | shows: “14:27”, “Usage 3 of 3” — status: “Usage 3 of 3” |
| Find Usages › Previous Highlighted Usage | `edit.findUsages.previousHighlightedUsage` | Works | shows: “1:4”, “Usage 1 of 3” — status: “Usage 1 of 3” |
| Find Usages › Recent Find Usages | `edit.findUsages.recentFindUsages` | Disabled | no usages were searched yet |
| Column Selection Mode | `edit.columnSelectionMode` | Works | shows: “Column”, “Column selection mode on” — status: “Column selection mode on” |
| Select All | `edit.selectAll` | Works | shows: “17:1 (245 chars)” |
| Add Carets to Ends of Selected Lines | `edit.addCaretsToEndsOfSelectedLines` | Works | shows: “7:32” |
| Extend Selection | `edit.extendSelection` | Works | shows: “7:25 (5 chars)” |
| Shrink Selection | `edit.shrinkSelection` | No-op in this context | needs a selection to shrink |
| Toggle Case | `edit.toggleCase` | Works (painted) | 1167 px changed |
| Join Lines | `edit.joinLines` | Works | shows: “7:32” |
| Duplicate Selection | `edit.duplicateSelection` | Works | shows: “8:25” |
| Fill Paragraph | `edit.fillParagraph` | Works | shows: “6:51” |
| Sort Lines | `edit.sortLines` | Works | shows: “7:15” |
| Reverse Lines | `edit.reverseLines` | Works | shows: “10:8” |
| Transpose | `edit.transpose` | Works | shows: “7:26” |
| Indent Selection | `edit.indentSelection` | Works | shows: “7:29” |
| Unindent Line or Selection | `edit.unindentLineOrSelection` | Works | shows: “7:21” |
| Convert Indents › To Spaces | `edit.convertIndents.toSpaces` | No-op in this context | the fixture has no tab indents |
| Convert Indents › To Tabs | `edit.convertIndents.toTabs` | Works | shows: “7:22”, “Tab” |
| Macros › Play Back Last Macro | `edit.macros.playBackLastMacro` | Disabled | no macro has been recorded |
| Macros › Start Macro Recording | `edit.macros.startMacroRecording` | Works | shows: “Macro recording started”, “● Recording macro (0)” — status: “Macro recording started” |
| Macros › Edit Macros | `edit.macros.editMacros` | Works | shows: “Close window”, “Edit Macros”, “No saved macros. Record one with Edit › Macros › Start Macro Recording.” |
| Macros › Play Saved Macros… | `edit.macros.playSavedMacros` | Responds (empty/hint) | “There are no saved macros (Edit › Macros › Start Macro Recording)” |
| Bookmarks › Previous Line Bookmark | `edit.bookmarks.previousLineBookmark` | Responds (empty/hint) | “No bookmarks in this file” |
| Bookmarks › Next Line Bookmark | `edit.bookmarks.nextLineBookmark` | Responds (empty/hint) | “No bookmarks in this file” |
| Bookmarks › Show Line Bookmarks… | `edit.bookmarks.showLineBookmarks` | Works | shows: “Bookmarks”, “Close window”, “No bookmarks. Toggle one with F3.”, “Open Bookmarks Tool Window” |
| Bookmarks › Go to Mnemonic… | `edit.bookmarks.goToMnemonic` | Works | shows: “Bookmarks”, “Close window”, “No bookmarks. Toggle one with F3.”, “Open Bookmarks Tool Window” |
| Bookmarks › Toggle Bookmark | `edit.bookmarks.toggle` | Works (painted) | 154 px changed |
| Bookmarks › Toggle Bookmark with Mnemonic | `edit.bookmarks.toggleWithMnemonic` | Works | shows: “0”, “1”, “2”, “3” |
| Bookmarks › Edit Bookmark Description… | `edit.bookmarks.editDescription` | Error | no bookmark on this line |

### View

| Item | Command | Status | Detail |
|---|---|---|---|
| Tool Windows › Commit | `view.toolWindows.commit` | Works | shows: “1 file”, “Amend”, “Analyze code”, “Changes” |
| Tool Windows › Project | `view.toolWindows.project` | Works |  |
| Tool Windows › Bookmarks | `view.toolWindows.bookmarks` | Works | shows: “0 bookmark(s)”, “Bookmarks”, “Delete All”, “No bookmarks. Toggle one with F3, or with a” |
| Tool Windows › Find | `view.toolWindows.find` | Works | shows: “Find”, “Use Find in Files (⇧⌘F) or Find Usages (⌥F7).” |
| Tool Windows › Run | `view.toolWindows.run` | Works | shows: “Nothing has run yet. Run › Run (⌃R).” |
| Tool Windows › Debug | `view.toolWindows.debug` | Works | shows: “Breakpoints”, “Console”, “Debug”, “Disassembly” |
| Tool Windows › Problems | `view.toolWindows.problems` | Works | shows: “File: main.rs  0”, “No problems found”, “Problems”, “Project  0” |
| Tool Windows › Structure | `view.toolWindows.structure` | Works | shows: “Structure”, “function greet”, “function greets”, “function main” |
| Tool Windows › Services | `view.toolWindows.services` | Works | shows: “Database”, “Docker”, “Execute a query in an SQL console (⌘↩) to see results here”, “HTTP Requests” |
| Tool Windows › Git | `view.toolWindows.git` | Works | shows: “Branch: All branches”, “Console”, “Log”, “⟳” |
| Tool Windows › Build | `view.toolWindows.build` | Works | shows: “Build output appears here (Build › Build Project).” |
| Tool Windows › Coverage | `view.toolWindows.coverage` | Works | shows: “Coverage”, “Coverage.”, “Manage Coverage Reports…”, “No coverage data. Run tests with Run › Run with” |
| Tool Windows › Database | `view.toolWindows.database` | Works | shows: “+”, “Add MySQL…”, “Add PostgreSQL…”, “Add SQLite…” |
| Tool Windows › Database Changes | `view.toolWindows.databaseChanges` | Works | shows: “0 table(s) with pending changes”, “Database Changes”, “No pending changes. Edit cells of a table opened from the Database tool window.”, “Revert All” |
| Tool Windows › Hierarchy | `view.toolWindows.hierarchy` | Works | shows: “Hierarchy”, “Hierarchy (⌃H) on a symbol.”, “Use Navigate › Call Hierarchy (⌃⌥H) or Type”, “Use Navigate › Call Hierarchy (⌃⌥H) or Type Hierarchy (⌃H) on a symbol.” |
| Tool Windows › Notifications | `view.toolWindows.notifications` | Works | shows: “No notifications”, “Notifications” |
| Tool Windows › Python Console | `view.toolWindows.pythonConsole` | Works | shows: “>>>”, “Clear”, “No variables”, “Not running” |
| Tool Windows › Python Packages | `view.toolWindows.pythonPackages` | Works | shows: “Install”, “Install:”, “Listing packages”, “Listing packages…” |
| Tool Windows › Python Process Output | `view.toolWindows.pythonProcessOutput` | Works | shows: “Clear”, “No Python processes are running”, “Python Process Output” |
| Tool Windows › Cargo | `view.toolWindows.cargo` | Works | shows: “Cargo”, “Check”, “Clippy”, “Doc” |
| Tool Windows › Terminal | `view.toolWindows.terminal` | Works | shows: “+”, “Local”, “Terminal”, “…” |
| Tool Windows › TODO | `view.toolWindows.todo` | Works | shows: “Filter: All patterns”, “Found 0 TODO item(s) in 0 file(s)”, “No TODO items found.”, “TODO” |
| Tool Windows › TypeScript | `view.toolWindows.typeScript` | Works | shows: “The project has no tsconfig.json.”, “TypeScript”, “no tsconfig.json”, “tsconfig” |
| Tool Windows › Zig | `view.toolWindows.zig` | Works | shows: “The project has no build.zig”, “Zig”, “▶ Run”, “⟳ Reload” |
| Tool Windows › Spec View | `view.toolWindows.spec` | Works | shows: “A spec is a folder specs/<feature>/ with requirements.md, design.md”, “Draft Spec from Code…”, “New Spec…”, “No specs yet.” |
| Appearance › Enter Presentation Mode | `view.appearance.enterPresentationMode` | Works | full screen true |
| Appearance › Enter Distraction Free Mode | `view.appearance.enterDistractionFreeMode` | Works |  |
| Appearance › Enter Full Screen | `view.appearance.enterFullScreen` | Works | full screen true |
| Appearance › Enter Zen Mode | `view.appearance.enterZenMode` | Works | full screen true |
| Appearance › Compact Mode | `view.appearance.compactMode` | Works (painted) | 30593 px changed |
| Appearance › Zoom IDE… | `view.appearance.zoomIde` | Works | shows: “+”, “100%”, “Close window”, “Reset” |
| Appearance › Presentation Assistant | `view.appearance.presentationAssistant` | Works | shows: “Presentation Assistant”, “Presentation Assistant on”, “View › Appearance” — status: “Presentation Assistant on” |
| Appearance › Toolbar | `view.appearance.toolbar` | Works | shows: “Run demo”, “demo ▾”, “main ▾”, “■” |
| Appearance › Navigation Bar › Top | `view.appearance.navigationBar.top` | Works | shows: “demo”, “main()”, “src”, “›” |
| Appearance › Navigation Bar › In Status Bar | `view.appearance.navigationBar.inStatusBar` | No-op in this context | already the default placement |
| Appearance › Navigation Bar › Don't Show | `view.appearance.navigationBar.dontShow` | Works |  |
| Appearance › Navigation Bar › Show Members | `view.appearance.navigationBar.showMembers` | Works |  |
| Appearance › Tool Window Bars | `view.appearance.toolWindowBars` | Works |  |
| Appearance › Status Bar | `view.appearance.statusBar` | Works |  |
| Appearance › Status Bar Widgets › Status Text | `view.appearance.statusBarWidgets.statusText` | Works | shows: “demo”, “main()”, “src”, “›” |
| Appearance › Status Bar Widgets › File System Sync | `view.appearance.statusBarWidgets.fileSystemSync` | Works |  |
| Appearance › Status Bar Widgets › Rust External Linter | `view.appearance.statusBarWidgets.rustExternalLinter` | Works |  |
| Appearance › Status Bar Widgets › Aggregator | `view.appearance.statusBarWidgets.aggregator` | No-op in this context | nothing runs in the background in the fixture |
| Appearance › Status Bar Widgets › Grid Position | `view.appearance.statusBarWidgets.gridPosition` | No-op in this context | no data grid is open in the fixture |
| Appearance › Status Bar Widgets › Line:Column Number | `view.appearance.statusBarWidgets.lineColumnNumber` | Works |  |
| Appearance › Status Bar Widgets › Language Services | `view.appearance.statusBarWidgets.languageServices` | No-op in this context | shows only while a language server runs (off in the probe) |
| Appearance › Status Bar Widgets › Line Separator | `view.appearance.statusBarWidgets.lineSeparator` | Works |  |
| Appearance › Status Bar Widgets › File Encoding | `view.appearance.statusBarWidgets.fileEncoding` | Works |  |
| Appearance › Status Bar Widgets › Power Save Mode | `view.appearance.statusBarWidgets.powerSaveMode` | No-op in this context | shows only in Power Save Mode |
| Appearance › Status Bar Widgets › Editor Selection Mode | `view.appearance.statusBarWidgets.editorSelectionMode` | No-op in this context | shows only in column selection mode |
| Appearance › Status Bar Widgets › Indentation | `view.appearance.statusBarWidgets.indentation` | Works |  |
| Appearance › Status Bar Widgets › JSON Schema | `view.appearance.statusBarWidgets.jsonSchema` | No-op in this context | the fixture's open file is Rust, not JSON |
| Appearance › Status Bar Widgets › Git Branch | `view.appearance.statusBarWidgets.gitBranch` | Works | shows: “⎇ main” |
| Appearance › Status Bar Widgets › Read-Only Attribute | `view.appearance.statusBarWidgets.readOnlyAttribute` | No-op in this context | shows only for read-only files |
| Appearance › Status Bar Widgets › Rust Resolve Context | `view.appearance.statusBarWidgets.rustResolveContext` | Works |  |
| Appearance › Status Bar Widgets › Memory Indicator | `view.appearance.statusBarWidgets.memoryIndicator` | No-op in this context | the memory sample arrives after 5 s |
| Quick Definition | `view.quickDefinition` | Works | shows: “#[cfg(test)]”, “#[test]”, “/private/tmp/claude-501/s/595486229858/scratchpad/probe-lsp/probe-work/p154/demo/src/main.rs”, “assert_eq!(super::greet("a"), "Hi, a!");” |
| Quick Type Definition | `view.quickTypeDefinition` | Responds (empty/hint) | “Cannot find type declaration” |
| Parameter Info | `view.parameterInfo` | Responds (empty/hint) | “No parameters” |
| Context Info | `view.contextInfo` | Works | shows: “5  fn main() {” |
| Error Description | `view.errorDescription` | Responds (empty/hint) | “No problems at the caret” |
| Recent Locations | `view.recentLocations` | Responds (empty/hint) | “Nothing found” |
| Recent Files | `view.recentFiles` | Works | shows: “Recent Files” |
| Recently Changed Files | `view.recentlyChangedFiles` | Responds (empty/hint) | “No recently changed files” |
| Recent Changes | `view.recentChanges` | Works | shows: “Close window”, “No local history yet. Snapshots are taken when files are saved or change on disk.”, “Recent Changes” |
| Compare With… | `view.compareWith` | Works | shows: “Browse…”, “Cargo.toml”, “Close window”, “Compare With…” |
| Compare with Clipboard | `view.compareWithClipboard` | Works | shows: “+16”, “Clipboard  →  main.rs”, “Clipboard vs main.rs”, “Close window” |
| Quick Switch Scheme… | `view.quickSwitchScheme` | Works | shows: “1. Editor Color Scheme  ›”, “2. Keymap  ›”, “3. Theme  ›”, “Switch…” |
| Active Editor › Soft-Wrap | `view.toggleSoftWrap` | No-op in this context | the fixture has no line long enough to wrap |
| Active Editor › Show Whitespaces | `view.toggleWhitespace` | Works (painted) | 100 px changed |
| Increase Font Size in All Editors | `view.increaseFontSizeInAllEditors` | Works (painted) | 11816 px changed |
| Decrease Font Size in All Editors | `view.decreaseFontSizeInAllEditors` | Works (painted) | 11069 px changed |
| Reset Font Size in All Editors | `view.resetFontSizeInAllEditors` | No-op in this context | the font size is already the default |
| Quick Documentation | `view.quickDocumentation` | Works | shows: “demo”, “fn greet(name: &str) -> String” |
| Show Line Numbers | `view.toggleLineNumbers` | Works (painted) | 7555 px changed |

### Navigate

| Item | Command | Status | Detail |
|---|---|---|---|
| Back | `navigate.back` | No-op in this context | no navigation history yet |
| Forward | `navigate.forward` | No-op in this context | no navigation history yet |
| Search Everywhere | `navigate.searchEverywhere` | Works | shows: “Search Everywhere” |
| Type... | `navigate.type` | Responds (empty/hint) | “Nothing found” |
| File… | `navigate.file` | Works | shows: “Files” |
| Symbol… | `navigate.symbol` | Responds (empty/hint) | “Nothing found” |
| Text… | `navigate.text` | Works | shows: “.*”, “Cancel”, “Cc”, “File mask:” |
| Line:Column… | `navigate.lineColumn` | Works | shows: “Cancel”, “Go to Line:Column”, “OK” |
| Next Highlighted Error | `navigate.nextHighlightedError` | Responds (empty/hint) | “No errors or warnings in this file” |
| Previous Highlighted Error | `navigate.previousHighlightedError` | Responds (empty/hint) | “No errors or warnings in this file” |
| Last Edit Location | `navigate.lastEditLocation` | No-op in this context | no edit made yet |
| Next Edit Location | `navigate.nextEditLocation` | Responds (empty/hint) | “No next edit location” |
| Navigate in File › Next Method | `navigate.navigateInFile.nextMethod` | Works | shows: “11:5” |
| Navigate in File › Previous Method | `navigate.navigateInFile.previousMethod` | Works | shows: “5:4” |
| Navigate in File › Move Caret to Matching Brace | `navigate.navigateInFile.moveCaretToMatchingBrace` | Works | shows: “7:29” |
| Navigate in File › Next Live Template Parameter | `navigate.navigateInFile.nextLiveTemplateParameter` | No-op in this context | needs an active live template |
| Navigate in File › Previous Live Template Parameter | `navigate.navigateInFile.previousLiveTemplateParameter` | No-op in this context | needs an active live template |
| Navigate in File › Custom Folding… | `navigate.navigateInFile.customFolding` | Responds (empty/hint) | “No custom folding regions in this file” |
| Select In… | `navigate.selectIn` | Works (painted) | 6802 px changed |
| Jump to Navigation Bar | `navigate.jumpToNavigationBar` | Works | shows: “ƒ  greet()”, “ƒ  main()”, “ƒ  tests” |
| Declaration or Usages | `navigate.declarationOrUsages` | Works | shows: “1:4”, “demo”, “greet()”, “src” |
| Implementation(s) | `navigate.implementations` | Responds (empty/hint) | “No implementations found” |
| Type Declaration | `navigate.typeDeclaration` | Responds (empty/hint) | “Cannot find type declaration” |
| Super Method | `navigate.superMethod` | Works | shows: “1:4” |
| Related Symbol… | `navigate.relatedSymbol` | Works | shows: “1:1”, “Cargo.toml”, “TOML” |
| File Structure | `navigate.fileStructure` | Works | shows: “File Structure” |
| File Path | `navigate.filePath` | Works | shows: “/”, “/private”, “/private/tmp”, “/private/tmp/claude-501” |
| Type Hierarchy | `navigate.typeHierarchy` | Works | shows: “Hierarchy”, “No implementations found”, “Type Hierarchy”, “✖” |
| Method Hierarchy | `navigate.methodHierarchy` | Works | shows: “Hierarchy”, “Method Hierarchy”, “No implementations found”, “✖” |
| Call Hierarchy | `navigate.callHierarchy` | Works | shows: “Call Hierarchy”, “Callees”, “Callers”, “Hierarchy” |

### Code

| Item | Command | Status | Detail |
|---|---|---|---|
| Override Methods… | `code.overrideMethods` | Responds (empty/hint) | “No methods to override have been found” |
| Implement Methods… | `code.implementMethods` | Responds (empty/hint) | “No methods to implement have been found” |
| Generate… | `code.generate` | Responds (empty/hint) | “Nothing to generate here” |
| Modify Selected Code… | `code.modifySelectedCode` | Works | shows: “Close window”, “Modify Selected Code”, “Send” |
| Code Completion › Basic | `code.codeCompletion.basic` | Works (painted) | 11504 px changed |
| Code Completion › Type-Matching | `code.codeCompletion.typeMatching` | Works | shows: “Expected type unknown; sorted by relevance” |
| Code Completion › Complete Current Statement | `code.codeCompletion.completeCurrentStatement` | Works | shows: “8:5” |
| Code Completion › Cyclic Expand Word | `code.codeCompletion.cyclicExpandWord` | Works | shows: “7:26” |
| Code Completion › Cyclic Expand Word (Backward) | `code.codeCompletion.cyclicExpandWordBackward` | Works | shows: “7:26” |
| Code Completion › Call Inline Completion | `code.codeCompletion.callInlineCompletion` | Works | shows: “Inline completion from OpenRouter…” — status: “Inline completion from OpenRouter…” |
| Code Completion › Insert Inline Proposal | `code.codeCompletion.insertInlineProposal` | Disabled | there is no inline proposal |
| Code Completion › Insert Inline Proposal's Word | `code.codeCompletion.insertInlineProposalsWord` | Disabled | there is no inline proposal |
| Code Completion › Insert Inline Proposal's Line | `code.codeCompletion.insertInlineProposalsLine` | Disabled | there is no inline proposal |
| Code Completion › Enable Command Completion | `code.codeCompletion.enableCommandCompletion` | Works | shows: “Command completion on: type .. in the editor to see actions” — status: “Command completion on: type .. in the editor to see actions” |
| Inspect Code… | `code.inspectCode` | Works | shows: “Analyze”, “Cancel”, “Close window”, “Configure…” |
| Code Cleanup… | `code.codeCleanup` | Works | shows: “Applies every machine-applicable fix, then rustfmt / ruff format / zig fmt, in a preview.”, “Cancel”, “Close window”, “Custom scope” |
| Analyze Code › Silent Code Cleanup | `code.analyzeCode.silentCodeCleanup` | Works | shows: “Code Cleanup: nothing to clean up” — status: “Code Cleanup: nothing to clean up” |
| Analyze Code › Run Inspection by Name… | `code.analyzeCode.runInspectionByName` | Works | shows: “Clang Static Analyzer   ·   Clang Static Analyzer”, “Clippy   ·   Clippy”, “Close window”, “Current File” |
| Analyze Code › Configure Current File Analysis… | `code.analyzeCode.configureCurrentFileAnalysis` | Works | shows: “All Problems”, “Close window”, “Essential”, “Highlighting Level: main.rs” |
| Analyze Code › View Offline Inspection Results… | `code.analyzeCode.viewOfflineInspectionResults` | Works | opens a native dialog “View Offline Inspection Results” |
| Analyze Code › Locate Duplicates… | `code.analyzeCode.locateDuplicates` | Works | shows: “40”, “Anonymize identifiers (find renamed copies)”, “Anonymize literals”, “Cancel” |
| Analyze Code › Data Flow to Here… | `code.analyzeCode.dataFlowToHere` | Works | shows: “Approximated from the code's text (names and calls); double-click a node to open it.”, “Close window”, “Data Flow to Here”, “Data flow: 0 node(s)” — status: “Data flow: 0 node(s)” |
| Analyze Code › Data Flow from Here… | `code.analyzeCode.dataFlowFromHere` | Works | shows: “Approximated from the code's text (names and calls); double-click a node to open it.”, “Close window”, “Data Flow from Here”, “Data flow: 0 node(s)” — status: “Data flow: 0 node(s)” |
| Analyze Stack Trace or Thread Dump… | `code.analyzeStackTraceOrThreadDump` | Works | shows: “Analyze”, “Analyze Stack Trace”, “Cancel”, “Close window” |
| Insert Live Template… | `code.insertLiveTemplate` | Works | shows: “Insert Live Template” |
| Save as Live Template… | `code.saveAsLiveTemplate` | Error | select the code to save as a live template |
| Surround With… | `code.surroundWith` | Works | shows: “Surround With” |
| Unwrap/Remove… | `code.unwrapRemove` | Responds (empty/hint) | “Nothing to unwrap or remove here” |
| Folding › Expand | `code.folding.expand` | No-op in this context | nothing folded / no doc comments in the fixture |
| Folding › Expand Recursively | `code.folding.expandRecursively` | No-op in this context | nothing folded / no doc comments in the fixture |
| Folding › Expand All | `code.folding.expandAll` | No-op in this context | nothing folded / no doc comments in the fixture |
| Folding › Collapse | `code.folding.collapse` | Works (painted) | 7101 px changed |
| Folding › Collapse Recursively | `code.folding.collapseRecursively` | Works (painted) | 7129 px changed |
| Folding › Collapse All | `code.folding.collapseAll` | Works (painted) | 7256 px changed |
| Folding › Expand to Level › 1 | `code.folding.expandToLevel.1` | No-op in this context | nothing folded in the fixture |
| Folding › Expand to Level › 2 | `code.folding.expandToLevel.2` | No-op in this context | nothing folded in the fixture |
| Folding › Expand to Level › 3 | `code.folding.expandToLevel.3` | No-op in this context | nothing folded in the fixture |
| Folding › Expand to Level › 4 | `code.folding.expandToLevel.4` | No-op in this context | nothing folded in the fixture |
| Folding › Expand to Level › 5 | `code.folding.expandToLevel.5` | No-op in this context | nothing folded in the fixture |
| Folding › Expand All to Level › 1 | `code.folding.expandAllToLevel.1` | Works (painted) | 1826 px changed |
| Folding › Expand All to Level › 2 | `code.folding.expandAllToLevel.2` | No-op in this context | nothing folded in the fixture |
| Folding › Expand All to Level › 3 | `code.folding.expandAllToLevel.3` | No-op in this context | nothing folded in the fixture |
| Folding › Expand All to Level › 4 | `code.folding.expandAllToLevel.4` | No-op in this context | nothing folded in the fixture |
| Folding › Expand All to Level › 5 | `code.folding.expandAllToLevel.5` | No-op in this context | nothing folded in the fixture |
| Folding › Expand Doc Comments | `code.folding.expandDocComments` | No-op in this context | nothing folded / no doc comments in the fixture |
| Folding › Collapse Doc Comments | `code.folding.collapseDocComments` | No-op in this context | nothing folded / no doc comments in the fixture |
| Folding › Toggle Folding | `code.folding.toggleFolding` | Works (painted) | 7129 px changed |
| Folding › Fold Selection / Remove Region | `code.folding.foldSelectionRemoveRegion` | Responds (empty/hint) | “No Fold Selection region at the caret” |
| Folding › Fold Code Block | `code.folding.foldCodeBlock` | Works (painted) | 7101 px changed |
| Comment with Line Comment | `code.commentWithLineComment` | Works | shows: “8:2” |
| Comment with Block Comment | `code.commentWithBlockComment` | Works | shows: “7:27” |
| Reformat Code | `code.reformatCode` | Works | shows: “Reformatted with rustfmt (no changes)” — status: “Reformatted with rustfmt (no changes)” |
| Reformat File… | `code.reformatFile` | Works | shows: “Reformatted with rustfmt (no changes)” — status: “Reformatted with rustfmt (no changes)” |
| Auto-Indent Lines | `code.autoIndentLines` | No-op in this context | the fixture is already indented |
| Optimize Imports | `code.optimizeImports` | Works | shows: “Optimize Imports needs a language server (rust-analyzer is not running)” — status: “Optimize Imports needs a language server (rust-analyzer is not running)” |
| Rearrange Code | `code.rearrangeCode` | Works | shows: “Rearrange Code: the items are already in order” — status: “Rearrange Code: the items are already in order” |
| Move Statement Down | `code.moveStatementDown` | Works | shows: “8:25” |
| Move Statement Up | `code.moveStatementUp` | Works | shows: “6:25” |
| Move Element Left | `code.moveElementLeft` | Works | shows: “7:19” |
| Move Element Right | `code.moveElementRight` | Responds (empty/hint) | “Nothing to move here” |
| Move Line Down | `code.moveLineDown` | Works | shows: “8:25” |
| Move Line Up | `code.moveLineUp` | Works | shows: “6:25” |
| Update Copyright… | `code.updateCopyright` | Works | shows: “Cancel”, “Close window”, “Copyright (c) $year $project.name contributors.”, “Copyright (c) $year $project.name contributors. Licensed under the terms in the LICENSE file.” |
| Reformat File with Rustfmt | `code.reformatFileWithRustfmt` | Works | shows: “Reformatted with rustfmt (no changes)” — status: “Reformatted with rustfmt (no changes)” |
| Reformat Cargo Project with Rustfmt | `code.reformatCargoProjectWithRustfmt` | Works | shows: “0.1s”, “Process finished with exit code 0”, “Scroll to end”, “cargo fmt” — status: “cargo fmt: finished” |
| Show Context Actions | `code.showContextActions` | Responds (empty/hint) | “No context actions available here” |
| Show Assembly | `code.showAssembly` | Works | shows: “Generating assembly for demo::main…” — status: “Generating assembly for demo::main…” |

### Refactor

| Item | Command | Status | Detail |
|---|---|---|---|
| Refactor This… | `refactor.refactorThis` | Works | shows: “Refactor This” |
| Rename… | `refactor.rename` | Works | shows: “7:25 (5 chars)”, “Rename 'greet' (3 occurrence(s) in this file): Enter to refactor, Escape to cancel” — status: “Rename 'greet' (3 occurrence(s) in this file): Enter to refactor, Escape to cancel” |
| Move File… | `refactor.moveFile` | Works | shows: “/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p272/demo/src”, “Cancel”, “Close window”, “Move main.rs” |
| Copy File… | `refactor.copyFile` | Works | shows: “/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p273/demo/src”, “Cancel”, “Close window”, “Copy” |
| Safe Delete… | `refactor.safeDelete` | Works | shows: “Cancel”, “Close window”, “Delete”, “Delete file src/main.rs?” |
| Extract Variable… | `refactor.extract.variable` | Responds (empty/hint) | “Cannot perform refactoring: select an expression to extract into a variable” |
| Extract Constant… | `refactor.extract.constant` | Responds (empty/hint) | “Cannot perform refactoring: select a constant expression to extract” |
| Extract Function… | `refactor.extract.function` | Responds (empty/hint) | “Cannot perform refactoring: select statements or an expression to extract” |
| Inline… | `refactor.inline` | Responds (empty/hint) | “Inline: rust-analyzer offers none inside the arguments of println!(…): move the code out o” |
| Change Signature… | `refactor.changeSignature` | Works | shows: “&str”, “+ Add Parameter”, “2 call(s) in 1 file(s) will be updated”, “Cancel” |
| Rename File… | `refactor.renameFile` | Works | shows: “Cancel”, “Close window”, “Rename main.rs”, “Rename src/main.rs to:” |

### Build

| Item | Command | Status | Detail |
|---|---|---|---|
| Build Project | `build.buildProject` | Works | shows: “0.5s”, “Build: finished”, “Compiling demo v0.1.0 (/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p281/demo)”, “Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.44s” — statu |
| Rebuild Project | `build.rebuildProject` | Works | shows: “Rebuild: running”, “Scroll to end”, “cargo clean”, “↻ Rerun” — status: “Rebuild: running” |
| Cargo Check | `cargo.check` | Works | shows: “0.2s”, “Check: finished”, “Checking demo v0.1.0 (/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p283/demo)”, “Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.12s” — status |
| Run Clippy | `cargo.clippy` | Works | shows: “0.2s”, “Checking demo v0.1.0 (/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p284/demo)”, “Clippy: finished”, “Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.12s” — statu |
| Cargo Doc | `cargo.doc` | Works | shows: “0.4s”, “Doc: finished”, “Documenting demo v0.1.0 (/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p285/demo)”, “Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.39s” — statu |

### Run

| Item | Command | Status | Detail |
|---|---|---|---|
| Run | `run.run` | Works | shows: “0.3s”, “Compiling demo v0.1.0 (/private/tmp/claude-501/s/595486229858/scratchpad/probe-fix/probe-work/p286/demo)”, “Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.10s”, “Hi, world!” — status: “Ru |
| Debug | `run.debug` | Works | shows: “Breakpoints”, “Clear”, “Compiling demo v0.1.0 (/private/tmp/claude-501/s/595486229858/scratchpad/probe-fix/probe-work/p287/demo)”, “Console” — status: “Debugging finished (exit code 0)” |
| Run with Coverage | `run.runWithCoverage` | Error | Install cargo-llvm-cov to collect Rust coverage: cargo install cargo-llvm-cov && rustup component add llvm-tools-preview |
| Profile 'Run' › Profile 'Run' | `run.profileRun.profile` | Works | shows: “Scroll to end”, “cargo build --package demo --bin demo --message-format=json-diagnostic-rendered-ansi”, “↻ Rerun”, “■ Stop” |
| Run with Valgrind Memcheck | `run.runWithValgrindMemcheck` | Error | Valgrind is not available on this system: it runs on Linux. Use a sanitizer instead (AddressSanitizer finds the same memory errors): cpp.runConfig.setSanitizers for a C/C++ configuration or cmake.setSanitizers for the CM |
| Run… | `run.chooseAndRun` | Works (painted) | 22192 px changed |
| Debug… | `run.chooseAndDebug` | Works | shows: “Attach to Python Debug Server…”, “Breakpoints”, “Cancel”, “Console” |
| Attach to Process… | `run.attachToProcess` | Works | shows: “All users”, “Attach”, “Attach to Process”, “Cancel” |
| Attach to an Unstarted Process… | `run.attachToAnUnstartedProcess` | Works | shows: “Attach”, “Attach to an Unstarted Process”, “Cancel”, “Close window” |
| Edit Configurations… | `run.editConfigurations` | Works | shows: “+ Add”, “--message-format=json-diagnostic-rendered-ansi”, “Apply”, “Cancel” |
| Manage Targets… | `run.manageTargets` | Works | shows: “Add Target”, “Add a target”, “Close window”, “Kind:” |
| Import Valgrind XML Results | `run.importValgrindXmlResults` | Works | opens a native file dialog (directly from the UI) |
| Stop | `run.stop` | Responds (empty/hint) | “Nothing is running” |
| Stop Background Processes… | `run.stopBackgroundProcesses` | Works | shows: “Close window”, “Nothing is running.”, “Stop Background Processes” |
| Show Running List | `run.showRunningList` | Responds (empty/hint) | “Nothing is running” |
| Debugging Actions › Compile and Reload Modified Files | `run.debuggingActions.compileAndReloadModifiedFiles` | Disabled | nothing is being debugged |
| Debugging Actions › Step Over | `run.debuggingActions.stepOver` | Disabled | the program is not paused in the debugger |
| Debugging Actions › Force Step Over | `run.debuggingActions.forceStepOver` | Disabled | the program is not paused in the debugger |
| Debugging Actions › Step Into | `run.debuggingActions.stepInto` | Disabled | the program is not paused in the debugger |
| Debugging Actions › Force Step Into | `run.debuggingActions.forceStepInto` | Disabled | the program is not paused in the debugger |
| Debugging Actions › Smart Step Into | `run.debuggingActions.smartStepInto` | Disabled | the program is not paused in the debugger |
| Debugging Actions › Step Out | `run.debuggingActions.stepOut` | Disabled | the program is not paused in the debugger |
| Debugging Actions › Run to Cursor | `run.debuggingActions.runToCursor` | Disabled | the program is not paused in the debugger |
| Debugging Actions › Force Run to Cursor | `run.debuggingActions.forceRunToCursor` | Disabled | the program is not paused in the debugger |
| Debugging Actions › Reset Frame | `run.debuggingActions.resetFrame` | Disabled | the program is not paused |
| Debugging Actions › Pause All Programs | `run.debuggingActions.pauseAllPrograms` | Disabled | no program is running in the debugger |
| Debugging Actions › Resume Program | `run.debuggingActions.resumeProgram` | Disabled | the program is not paused in the debugger |
| Debugging Actions › Resume All Programs | `run.debuggingActions.resumeAllPrograms` | Disabled | no program is paused in the debugger |
| Debugging Actions › Stop All Programs | `run.debuggingActions.stopAllPrograms` | Disabled | nothing is running |
| Debugging Actions › Evaluate Expression… | `run.debuggingActions.evaluateExpression` | Disabled | the program is not paused in the debugger |
| Debugging Actions › Show Execution Point | `run.debuggingActions.showExecutionPoint` | Disabled | the program is not paused in the debugger |
| Debugging Actions › Jump to Line | `debug.jumpToLine` | Disabled | the program is not paused in the debugger |
| Debugging Actions › Step Over Instruction | `debug.disassembly.stepOverInstruction` | Disabled | the program is not paused in the debugger |
| Debugging Actions › Step Into Instruction | `debug.disassembly.stepIntoInstruction` | Disabled | the program is not paused in the debugger |
| Toggle Breakpoint › Line Breakpoint | `run.toggleBreakpoint.lineBreakpoint` | Works (painted) | 122 px changed |
| Toggle Breakpoint › Temporary Line Breakpoint | `run.toggleBreakpoint.temporaryLineBreakpoint` | Works (painted) | 112 px changed |
| Toggle Breakpoint › Toggle Breakpoint Enabled | `run.toggleBreakpoint.toggleBreakpointEnabled` | Responds (empty/hint) | “No breakpoint on this line” |
| View Breakpoints… | `run.viewBreakpoints` | Works | shows: “Breakpoints”, “C++ catch”, “C++ throw”, “Console” |
| Test History › Show Test History… | `run.testHistory` | Responds (empty/hint) | “No test history yet” |
| Test History › Import Tests from File… | `run.importTestsFromFile` | Works | opens a native file dialog (directly from the UI) |
| Manage Coverage Reports… | `run.manageCoverageReports` | Works | shows: “Close window”, “Coverage Reports”, “Hide Coverage Data”, “Import LCOV…” |
| Attach Profiler to Process… | `run.attachProfilerToProcess` | Works | shows: “All users”, “Attach Profiler to Process”, “Cancel”, “Close window” |
| Open Profiler Snapshot › Open… | `run.openProfilerSnapshot.open` | Works | opens a native file dialog (directly from the UI) |
| Debug Context Configuration | `debug.atCaret` | Works | shows: “Breakpoints”, “Clear”, “Compiling demo v0.1.0 (/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p329/demo)”, “Console” — status: “Debugging finished (exit code 0)” |
| Debug Core Dump… | `debug.coreDump` | Works | shows: “Attach to Python Debug Server…”, “Breakpoints”, “Cancel”, “Console” |
| Remote Debug… | `debug.remote` | Works | shows: “Attach to Python Debug Server…”, “Breakpoints”, “Cancel”, “Connect to” |
| Attach to Python Debug Server… | `debug.pythonRemote` | Works | shows: “Attach to Python Debug Server…”, “Breakpoints”, “Cancel”, “Connect to” |
| Run Context Configuration | `run.contextConfiguration` | Works | shows: “0.3s”, “Compiling demo v0.1.0 (/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p333/demo)”, “Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.11s”, “Hi, world!” — status: “R |
| Test Workspace | `cargo.test` | Works | shows: “(/Users/saimirbaci/Dev/opsync/repos/automations/rust_rover/target-”, “0.3s”, “Collapse All”, “Expand All” — status: “Test: 1 passed, 0 failed” |
| Rerun | `run.rerun` | No-op in this context | nothing has run yet |

### Tools

| Item | Command | Status | Detail |
|---|---|---|---|
| Tasks & Contexts › Switch Task… | `tools.tasksContexts.switchTask` | Works | shows: “Close window”, “Create New Task…”, “Default task  (active)”, “Switch Task” |
| Tasks & Contexts › Open Task… | `tools.tasksContexts.openTask` | Works | shows: “Cancel”, “Close window”, “Create a Git branch for the task”, “OK” |
| Tasks & Contexts › Close Active Task… | `tools.tasksContexts.closeActiveTask` | Disabled | the default task cannot be closed |
| Tasks & Contexts › Edit 'Default task' | `tools.tasksContexts.editDefaultTask` | Works | shows: “Cancel”, “Close window”, “Default task”, “Edit Task” |
| Tasks & Contexts › Add Change List for 'Default task' | `tools.tasksContexts.addChangeListForDefaultTask` | Works | shows: “0 files”, “1 file”, “Amend”, “Analyze code” — status: “Changelist 'Default task' is active” |
| Tasks & Contexts › Show Description | `tools.tasksContexts.showDescription` | Disabled | the active task has no description |
| Tasks & Contexts › Open in Browser | `tools.tasksContexts.openInBrowser` | Disabled | the active task has no URL |
| Tasks & Contexts › Analyze Stack Trace From Task… | `tools.tasksContexts.analyzeStackTraceFromTask` | Disabled | the active task has no description |
| Tasks & Contexts › Configure Servers… | `tools.tasksContexts.configureServers` | Works | shows: “Close”, “Task Servers”, “task with a summary, description and URL.” |
| Tasks & Contexts › Time Tracking › Start Timer | `tools.tasksContexts.timeTracking.startTimer` | Works | shows: “Default task ⏱ 0m 00s” |
| Tasks & Contexts › Save Context… | `tools.tasksContexts.saveContext` | Works | shows: “Cancel”, “Close window”, “OK”, “Save Context” |
| Tasks & Contexts › Load Context… | `tools.tasksContexts.loadContext` | Error | there are no saved contexts (Save Context…) |
| Tasks & Contexts › Clear Context | `tools.tasksContexts.clearContext` | Works | shows: “Context cleared”, “Drop files here to open them”, “Go to File   ⇧⌘O”, “Navigation Bar   ⌘↑” — status: “Context cleared” |
| Markdown › Export Markdown File To… | `tools.markdown.exportMarkdownFileTo` | Disabled | the active file is not Markdown |
| Rust › Reformat File with Rustfmt | `tools.rust.reformatFileWithRustfmt` | Works | shows: “Reformatted with rustfmt (no changes)” — status: “Reformatted with rustfmt (no changes)” |
| Rust › Reformat Cargo Project with Rustfmt | `tools.rust.reformatCargoProjectWithRustfmt` | Works | shows: “0.1s”, “Process finished with exit code 0”, “Scroll to end”, “cargo fmt” — status: “cargo fmt: finished” |
| Rust › Rust REPL | `tools.rust.rustRepl` | Works | shows: “>>”, “Clear”, “Not running”, “Rust REPL” — status: “evcxr is not installed” |
| Python or Debug Console | `tools.pythonOrDebugConsole` | Works | shows: “>>>”, “Clear”, “No variables”, “Python Console” |
| Create setup.py | `tools.createSetupPy` | Works | shows: “1:1”, “Python”, “Python: python3”, “setup.py” |
| Run setup.py Task… | `tools.runSetupPyTask` | Disabled | the project has no setup.py (Tools › Create setup.py) |
| Manage Python Packages… | `tools.managePythonPackages` | Works | shows: “Install”, “Install:”, “Listing packages”, “Listing packages…” |
| Draw Feedback for an Agent | `feedback.toggle` | Works | shows: “0 marks”, “Agent”, “Antigravity”, “Ask” |

### Git

| Item | Command | Status | Detail |
|---|---|---|---|
| Commit… | `git.commit` | Works | shows: “1 file”, “Amend”, “Analyze code”, “Changes” |
| Push… | `git.push` | Works | shows: “:”, “Cancel”, “Close window”, “Force push (with lease)” |
| Update Project... | `git.updateProject` | Error | The current branch has no tracked branch: push it first |
| Pull… | `git.pull` | Works | shows: “Branch”, “Cancel”, “Close window”, “Pull” |
| Fetch | `git.fetch` | Works | shows: “Fetch: Fetched all remotes” — status: “Fetch: Fetched all remotes” |
| Merge… | `git.merge` | Works | shows: “Cancel”, “Choose a branch”, “Close window”, “Merge” |
| Rebase… | `git.rebase` | Works | shows: “Cancel”, “Choose a branch”, “Close window”, “Rebase” |
| Branches… | `git.branches` | Works | shows: “Commit… ⌘K”, “Fetch”, “Local”, “New Branch… ⌥⌘N” |
| New Branch… | `git.newBranch` | Works | shows: “Cancel”, “Checkout branch”, “Close window”, “Create” |
| New Tag… | `git.newTag` | Works | shows: “Cancel”, “Close window”, “Commit”, “Create New Tag” |
| Reset HEAD… | `git.resetHead` | Works | shows: “Cancel”, “Close window”, “Discard all local changes (they cannot be recovered).”, “Git Reset” |
| New Worktree… | `git.newWorktree` | Works | shows: “/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p369/demo-worktree”, “Branch”, “Cancel”, “Close window” |
| Worktrees… | `git.worktrees` | Works | shows: “/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p370/demo”, “Close”, “Close window”, “Force Remove” |
| Show Git Log | `git.showGitLog` | Works | shows: “Branch: All branches”, “Console”, “Log”, “⟳” |
| Patch › Create Patch from Local Changes… | `git.patch.createPatchFromLocalChanges` | Works | shows: “/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p372/demo/local-changes.patch”, “1 file with changes”, “Cancel”, “Close window” |
| Patch › Apply Patch… | `git.patch.applyPatch` | Works | shows: “Apply”, “Apply Patch”, “Cancel”, “Close window” |
| Patch › Apply Patch from Clipboard… | `git.patch.applyPatchFromClipboard` | Works | shows: “Apply”, “Apply Patch”, “Cancel”, “Close window” |
| Uncommitted Changes › Shelve Changes… | `git.uncommittedChanges.shelveChanges` | Works | shows: “Cancel”, “Changes to shelve”, “Close window”, “Keep the changes in the working tree” |
| Uncommitted Changes › Show Shelf | `git.uncommittedChanges.showShelf` | Works | shows: “Changes”, “Commit”, “No shelved changes”, “Refresh” |
| Uncommitted Changes › Stash Changes… | `git.uncommittedChanges.stashChanges` | Works | shows: “Cancel”, “Close window”, “Create Stash”, “Include unversioned files” |
| Uncommitted Changes › Unstash Changes… | `git.uncommittedChanges.unstashChanges` | Works | shows: “Cancel”, “Close window”, “No stashes”, “Pop Stash” |
| Uncommitted Changes › Rollback… | `git.uncommittedChanges.rollback` | Works | shows: “Cancel”, “Close window”, “Roll back 1 file to HEAD?”, “Rollback” |
| Current File › Annotate with Git Blame | `git.currentFile.annotate` | Works (painted) | 19061 px changed |
| Current File › Show History | `git.currentFile.showHistory` | Works | shows: “Branch: All branches”, “Console”, “Log”, “Path: src/main.rs ×” |
| Current File › Compare with Revision… | `git.currentFile.compareWithRevision` | Works | shows: “Cancel”, “Close window”, “Compare”, “Compare with Revision” |
| Current File › Compare with Branch… | `git.currentFile.compareWithBranch` | Works | shows: “Cancel”, “Close window”, “Compare”, “Compare with Branch” |
| Current File › Rollback… | `git.currentFile.rollback` | Works | shows: “Cancel”, “Close window”, “Roll back 1 file to HEAD?”, “Rollback” |
| GitLab › Clone Repository… | `git.gitLab.cloneRepository` | Works | shows: “/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p385”, “Cancel”, “Clone”, “Clone Repository” |
| GitLab › Manage Accounts… | `git.gitLab.manageAccounts` | Works | shows: “Close window”, “GitLab Accounts”, “To add an account, run `glab auth login` in the Terminal tool window (GitLab CLI: https://gitlab.com/gitlab-org/cli).”, “`glab` was not found on PATH. Install it to manage accou |
| GitHub › Create Pull Request… | `git.gitHub.createPullRequest` | Works | shows: “Cancel”, “Close window”, “Create Pull Request”, “Draft” |
| GitHub › Clone Repository… | `git.gitHub.cloneRepository` | Works | shows: “/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p388”, “Cancel”, “Clone”, “Clone Repository” |
| GitHub › Manage Accounts… | `git.gitHub.manageAccounts` | Works | shows: “Checking accounts…”, “Close window”, “GitHub Accounts”, “To add an account, run `gh auth login` in the Terminal tool window (GitHub CLI: https://cli.github.com).” |
| Manage Remotes… | `git.manageRemotes` | Works | shows: “Add”, “Close”, “Close window”, “Git Remotes” |
| Clone… | `git.clone` | Works | shows: “/private/tmp/claude-501/s/595486229858/scratchpad/probe-full/probe-work/p391”, “Cancel”, “Clone”, “Clone Repository” |
| VCS Operations Popup… | `git.vcsOperationsPopup` | Works | shows: “Commit… ⌘K”, “Fetch”, “Local”, “New Branch… ⌥⌘N” |

### Window

| Item | Command | Status | Detail |
|---|---|---|---|
| Layouts › Default | `window.layouts.default` | Works | shows: “Restored the default layout” — status: “Restored the default layout” |
| Layouts › Custom › Restore | `window.layouts.custom.restore` | Error | there are no custom layouts (Save Current Layout as New…) |
| Layouts › Custom › Save Changes | `window.layouts.custom.saveChanges` | Error | there are no custom layouts (Save Current Layout as New…) |
| Layouts › Custom › Rename | `window.layouts.custom.rename` | Error | there are no custom layouts (Save Current Layout as New…) |
| Layouts › Custom › Delete… | `window.layouts.custom.delete` | Error | there are no custom layouts (Save Current Layout as New…) |
| Layouts › Save Current Layout as New… | `window.layouts.saveCurrentLayoutAsNew` | Works | shows: “Cancel”, “Close window”, “OK”, “Save Current Layout as New” |
| Active Tool Window › Hide Active Tool Window | `window.activeToolWindow.hideActiveToolWindow` | Works |  |
| Active Tool Window › Hide Side Tool Windows | `window.activeToolWindow.hideSideToolWindows` | Works |  |
| Active Tool Window › Hide All Windows | `window.activeToolWindow.hideAllWindows` | Works |  |
| Active Tool Window › Jump to Last Tool Window | `window.activeToolWindow.jumpToLastToolWindow` | No-op in this context | no tool window was active before |
| Active Tool Window › Maximize Tool Window | `window.activeToolWindow.maximizeToolWindow` | Works (painted) | 8786 px changed |
| Active Tool Window › Select Next Tab | `window.activeToolWindow.selectNextTab` | Disabled | the Project tool window has no tabs |
| Active Tool Window › Select Previous Tab | `window.activeToolWindow.selectPreviousTab` | Disabled | the Project tool window has no tabs |
| Active Tool Window › Close Active Tab | `window.activeToolWindow.closeActiveTab` | Disabled | the Project tool window has no tabs |
| Active Tool Window › Group Tabs | `window.activeToolWindow.groupTabs` | No-op in this context | the active tool window has no tabs |
| Active Tool Window › Resize › Stretch to Left | `window.activeToolWindow.resize.stretchToLeft` | Works (painted) | 12344 px changed |
| Active Tool Window › Resize › Stretch to Right | `window.activeToolWindow.resize.stretchToRight` | Works (painted) | 12372 px changed |
| Active Tool Window › Resize › Stretch to Top | `window.activeToolWindow.resize.stretchToTop` | Works | shows: “The Project tool window cannot stretch that way” — status: “The Project tool window cannot stretch that way” |
| Active Tool Window › Resize › Stretch to Bottom | `window.activeToolWindow.resize.stretchToBottom` | Works | shows: “The Project tool window cannot stretch that way” — status: “The Project tool window cannot stretch that way” |
| Editor Tabs › Select Next Tab | `window.editorTabs.selectNextTab` | No-op in this context | only one editor tab open |
| Editor Tabs › Select Previous Tab | `window.editorTabs.selectPreviousTab` | No-op in this context | only one editor tab open |
| Editor Tabs › Pin Tab | `window.editorTabs.pinTab` | Works | shows: “📌 main.rs” |
| Editor Tabs › Keep Tab Open | `window.editorTabs.keepTabOpen` | No-op in this context | toggle; marks the tab as pinned against auto-close (no visible mark) |
| Editor Tabs › Show Hidden Tabs | `window.editorTabs.showHiddenTabs` | Works | shows: “Tabs”, “main.rs — src/main.rs” |
| Editor Tabs › Close Tab | `window.editorTabs.closeTab` | Works | shows: “Drop files here to open them”, “Go to File   ⇧⌘O”, “Navigation Bar   ⌘↑”, “Recent Files   ⌘E” |
| Editor Tabs › Close Other Tabs | `window.editorTabs.closeOtherTabs` | No-op in this context | only one editor tab open |
| Editor Tabs › Close All Tabs | `window.editorTabs.closeAllTabs` | Works | shows: “Drop files here to open them”, “Go to File   ⇧⌘O”, “Navigation Bar   ⌘↑”, “Recent Files   ⌘E” |
| Editor Tabs › Close Unmodified Tabs | `window.editorTabs.closeUnmodifiedTabs` | Works | shows: “Drop files here to open them”, “Go to File   ⇧⌘O”, “Navigation Bar   ⌘↑”, “Recent Files   ⌘E” |
| Editor Tabs › Close All but Pinned | `window.editorTabs.closeAllButPinned` | Works | shows: “Drop files here to open them”, “Go to File   ⇧⌘O”, “Navigation Bar   ⌘↑”, “Recent Files   ⌘E” |
| Editor Tabs › Close Tabs to the Left | `window.editorTabs.closeTabsToTheLeft` | No-op in this context | only one editor tab open |
| Editor Tabs › Close Tabs to the Right | `window.editorTabs.closeTabsToTheRight` | No-op in this context | only one editor tab open |
| Editor Tabs › Close All Read-Only | `window.editorTabs.closeAllReadOnly` | No-op in this context | no read-only tab open |
| Editor Tabs › Split Right | `window.editorTabs.splitRight` | Works (painted) | 7230 px changed |
| Editor Tabs › Split and Move Right | `window.editorTabs.splitAndMoveRight` | Works (painted) | 7230 px changed |
| Editor Tabs › Split Down | `window.editorTabs.splitDown` | Works (painted) | 7260 px changed |
| Editor Tabs › Split and Move Down | `window.editorTabs.splitAndMoveDown` | Works (painted) | 7260 px changed |
| Editor Tabs › Stretch Editor to Top | `window.editorTabs.stretchEditorToTop` | Disabled | the editor is not split |
| Editor Tabs › Stretch Editor to Left | `window.editorTabs.stretchEditorToLeft` | Disabled | the editor is not split |
| Editor Tabs › Stretch Editor to Bottom | `window.editorTabs.stretchEditorToBottom` | Disabled | the editor is not split |
| Editor Tabs › Stretch Editor to Right | `window.editorTabs.stretchEditorToRight` | Disabled | the editor is not split |
| Editor Tabs › Change Splitter Orientation | `window.editorTabs.changeSplitterOrientation` | Disabled | the editor is not split |
| Editor Tabs › Maximize Editor/Normalize Splits | `window.editorTabs.maximizeEditorNormalizeSplits` | Disabled | the editor is not split |
| Editor Tabs › Unsplit | `window.editorTabs.unsplit` | Disabled | the editor is not split |
| Editor Tabs › Unsplit All | `window.editorTabs.unsplitAll` | Disabled | the editor is not split |
| Editor Tabs › Go to Next Splitter | `window.editorTabs.goToNextSplitter` | Disabled | the editor is not split |
| Editor Tabs › Go to Previous Splitter | `window.editorTabs.goToPreviousSplitter` | Disabled | the editor is not split |
| Editor Tabs › Configure Editor Tabs… | `window.editorTabs.configureEditorTabs` | Works | shows: “0”, “AI Agents”, “Agent Access”, “Appearance” |
| Notifications › Close First | `window.notifications.closeFirst` | Disabled | there are no notifications |
| Notifications › Close All | `window.notifications.closeAll` | Disabled | there are no notifications |
| Processes › Show | `window.processes.show` | Works | shows: “Close window”, “No background tasks.”, “Nothing is running.”, “Processes” |
| Processes › Auto Show | `window.processes.autoShow` | No-op in this context | toggle; takes effect when a process starts |
| Next Project Window | `window.nextProjectWindow` | Disabled | only one project window is open |
| Previous Project Window | `window.previousProjectWindow` | Disabled | only one project window is open |

### Help

| Item | Command | Status | Detail |
|---|---|---|---|
| Find Action… | `help.findAction` | Works | shows: “Actions” |
| Help | `help.help` | Works | shows: “($XDG_CONFIG_HOME/codecraft elsewhere).”, “- Go to File ⇧⌘O, Go to Symbol ⌥⌘O, Recent Files ⌘E, Back/Forward ⌘[ / ⌘].”, “- Open a project: File › Open… (a Cargo workspace or any directory). With a project already |
| Versions & Rollback… | `version.list` | Skipped |  |

### Editor context menu

| Item | Command | Status | Detail |
|---|---|---|---|
| Cut | `edit.cut` | Works | copies to clipboard (32 chars) |
| Copy | `edit.copy` | Works | copies to clipboard (32 chars) |
| Paste | `edit.paste.paste` | No-op in this context | clipboard empty in the probe |
| Convert Case › camelCase | `edit.convertCase.camelCase` | No-op in this context | the word under the caret is already camelCase |
| Send to Chat | `agent.sendToChat` | Disabled | select some text first |
| Refactor › Rename… | `refactor.rename` | Works | shows: “7:25 (5 chars)”, “Rename 'greet' (3 occurrence(s) in this file): Enter to refactor, Escape to cancel” — status: “Rename 'greet' (3 occurrence(s) in this file): Enter to refactor, Escape to cancel” |
| Refactor › Extract Variable… | `refactor.extract.variable` | Responds (empty/hint) | “Cannot perform refactoring: select an expression to extract into a variable” |
| Refactor › Extract Function… | `refactor.extract.function` | Responds (empty/hint) | “Cannot perform refactoring: select statements or an expression to extract” |
| Go To › Declaration or Usages | `navigate.declarationOrUsages` | Works | shows: “1:4”, “demo”, “greet()”, “src” |
| Go To › Find Usages | `edit.findUsages.findUsages` | Works | shows: “1  fn greet(name: &str) -> String {”, “14  assert_eq!(super::greet("a"), "Hi, a!");”, “3 result(s) in 1 file(s)”, “3 usage(s) found” — status: “3 usage(s) found” |
| Code › Reformat Code | `code.reformatCode` | Works | shows: “Reformatted with rustfmt (no changes)” — status: “Reformatted with rustfmt (no changes)” |
| Code › Comment with Line Comment | `code.commentWithLineComment` | Works | shows: “8:2” |
| Code › Surround With… | `code.surroundWith` | Works | shows: “Surround With” |
| Code › Generate… | `code.generate` | Responds (empty/hint) | “Nothing to generate here” |
| Rust › Optimize Imports | `code.optimizeImports` | Works | shows: “Optimize Imports needs a language server (rust-analyzer is not running)” — status: “Optimize Imports needs a language server (rust-analyzer is not running)” |
| Rust › Show Recursive Macro Expansion | `rust.showRecursiveMacroExpansion` | Responds (empty/hint) | “No macro call at the caret” |
| Rust › Send Selection to Rust REPL | `rust.repl.sendSelection` | Error | The Rust REPL needs evcxr. Install it with `cargo install --locked evcxr_repl` (see https://github.com/evcxr/evcxr), then press ▶ to start it. |
| Git › Show Diff | `git.currentFile.showDiff` | Works | shows: “Close window”, “Loading…”, “Side by side”, “src/main.rs: … ↔” |
| Git › Compare with Revision… | `git.currentFile.compareWithRevision` | Works | shows: “Cancel”, “Close window”, “Compare”, “Compare with Revision” |
| Git › Compare with Branch… | `git.currentFile.compareWithBranch` | Works | shows: “Cancel”, “Close window”, “Compare”, “Compare with Branch” |
| Git › Annotate with Git Blame | `git.currentFile.annotate` | Works (painted) | 19142 px changed |
| Git › Show History | `git.currentFile.showHistory` | Works | shows: “Branch: All branches”, “Console”, “Log”, “Path: src/main.rs ×” |
| Git › Rollback… | `git.currentFile.rollback` | Works | shows: “Cancel”, “Close window”, “Roll back 1 file to HEAD?”, “Rollback” |
| Git › Commit… | `git.commit` | Works | shows: “1 file”, “Amend”, “Analyze code”, “Changes” |
| Git › Push… | `git.push` | Works | shows: “:”, “Cancel”, “Close window”, “Force push (with lease)” |
| Git › Pull… | `git.pull` | Works | shows: “Branch”, “Cancel”, “Close window”, “Pull” |
| Git › Fetch | `git.fetch` | Works | shows: “Fetch: Fetched all remotes” — status: “Fetch: Fetched all remotes” |
| Git › Branches… | `git.branches` | Works | shows: “Commit… ⌘K”, “Fetch”, “Local”, “New Branch… ⌥⌘N” |
| Git › Stash Changes… | `git.uncommittedChanges.stashChanges` | Works | shows: “Cancel”, “Close window”, “Create Stash”, “Include unversioned files” |
| Git › Show Git Log | `git.showGitLog` | Works | shows: “Branch: All branches”, “Console”, “Log”, “⟳” |
