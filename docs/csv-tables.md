# CSV and TSV tables

`.csv`, `.tsv` and `.tab` files open as an editable table, not as text. Files of any size
open at once: the table is usable while the file is still being read.

## Using it

- **Open:** double-click the file in the Project view, use File | Open, or run `codecraft data.csv`
  in a terminal (see below). The file opens in the focused window even when it is not part of
  the project.
- **Edit:** to edit a cell, double-click it, press Enter or F2, or start typing. Enter commits
  and moves down; Tab commits and moves right; Escape cancels. Delete clears a cell. Pasting
  tab-separated text (from a spreadsheet) fills a block of cells from the selected one.
- **Rows and columns:** right-click a cell to insert a row above or below, delete a row,
  insert a column left or right, delete a column, or copy the row. Columns can be added or
  removed once the whole file has been read.
- **Undo and save:** ⌘Z / ⇧⌘Z undo and redo the table's changes. ⌘S (Save All) saves, as do
  closing the tab and quitting. Changed cells are tinted and new rows are green until saved.
- **Toolbar:**
  - the row count (and reading progress);
  - the delimiter (`,` `;` tab `|`), detected from the file and changeable;
  - **Header row** (show the first row as column names, else A, B, C…);
  - Find (case-insensitive; Enter finds the next match);
  - Go to row;
  - Undo, Redo, Save;
  - **Open as Text** (files up to 50 MB). The command `csv.openAsTable` switches a text tab
    back.

## How it stays fast and safe

| Concern | What happens |
|---|---|
| Opening | A worker thread scans the file once and records where every 512th row starts: a few bytes per thousand rows. |
| Scrolling | Only the blocks of rows in view (and one on each side) are read and parsed, on worker threads. About 96 MB of parsed rows are kept per table; the farthest blocks are dropped first. Scrolling is by row number, so a table of hundreds of millions of rows scrolls as well as a small one. |
| Find | The file is streamed from disk, with your edits applied. |
| Editing | Edits are an overlay over the file (changed cells, inserted and deleted rows and columns); the file is not touched until you save. |
| Saving | The file is streamed through the overlay into a new file next to it, flushed to disk, then renamed over the original. Rows you did not change keep their exact bytes (quoting, spacing, line endings); changed and new rows are written in the file's delimiter and line ending. The BOM and the presence of a final line break are kept. A failed save leaves the original as it was. |
| Changes on disk | Without unsaved edits, the table reloads. With edits, Save refuses and offers **Reload** (discard yours) or **Save Anyway**. |
| Damaged files | A quote that never closes makes the rows after it one huge field. A block over 256 MB is shown as an error instead of being loaded. |

Undo history does not survive a save. Hot exit does not keep table edits: they are saved when
the app quits.

## For agents

Every action is a command (see `crates/engine/src/csvtable_cmds.rs`):

| Group | Commands |
|---|---|
| Read | `csv.state`, `csv.rows {start, count}` |
| Edit cells | `csv.setCell {row, column, value}`, `csv.setCells {cells}` |
| Rows and columns | `csv.insertRows`, `csv.deleteRows`, `csv.insertColumn`, `csv.deleteColumn` |
| History and file | `csv.undo`, `csv.redo`, `csv.save {force?}`, `csv.reload` |
| Find and navigate | `csv.find {query, from?}`, `csv.findNext`, `csv.goToRow` |
| View | `csv.setDelimiter`, `csv.header`, `csv.openAsText`, `csv.openAsTable` |

Rows and columns are 0-based table positions; with a header row, row 0 is the header. Each
command takes an optional `path` to address a table other than the active tab's.

The file work (index, parser, overlay, save, find) is the standalone crate `crates/csv`, which
has no workspace dependencies.

## The `codecraft` command

**Tools | Create Command-line Launcher…** writes a `codecraft` script:

- to `/usr/local/bin` if that directory is writable;
- else to `~/.local/bin` or `~/bin`, whichever is on your PATH;
- else to `~/.local/bin`, in which case it tells you to add that to your PATH.

The script runs the installed app's stable executable. Run it as:

```sh
codecraft data.csv              # open in the running Code Craft (focused window)
codecraft src/main.rs:120:5     # at a line and column
codecraft ~/projects/app        # a folder opens as a project
codecraft -r ~/projects/app     # … in the current window
```

If Code Craft is not running, the script starts it. Every file type Code Craft opens works:

- text and source;
- CSV/TSV as tables;
- PDF/DOCX in the viewer;
- notebooks.
