"""Turn the menu probe's JSON into docs/menu-status.md.

    python3 tools/menu_probe_report.py full.json docs/menu-status.md [rerun.json ...]

`full.json` is a whole-menu run of `menu_probe` (crates/ui-egui/src/menu_probe.rs); each later
file holds re-probed items (e.g. with CODECRAFT_PROBE_LSP=1) that replace their first result.
The hand triage below (CONTEXT, NO_WIDGET, LEADS) explains items that are silent on the fixture.
"""
import json
import sys
from collections import Counter, OrderedDict

src, dst = sys.argv[1], sys.argv[2]
rows = json.load(open(src))
# Re-probed items (later files) replace their first-run results (same menu path and id).
for extra in sys.argv[3:]:
    fresh = {(r["menu"], r["id"]): r for r in json.load(open(extra))}
    rows = [fresh.get((r["menu"], r["id"]), r) for r in rows]

import re
HINT = re.compile(r"^(Cannot|No |Nothing|Not running|There (is|are) no)|offers none inside")
for r in rows:
    if r["verdict"] != "works" or r["id"].startswith("view.toolWindows.") or r.get("effects"):
        continue
    first = next((t for t in [r.get("status")] + r.get("added", []) if t), "")
    if HINT.search(first):
        r["verdict"] = "responds"
        r["note"] = f"“{first[:90]}”"

# Hand triage of items that ran without a visible change on the fixture (see "How to read").
CONTEXT = {
    "edit.paste.paste": "clipboard empty in the probe",
    "edit.find.unselectOccurrence": "needs a multi-occurrence selection",
    "edit.shrinkSelection": "needs a selection to shrink",
    "edit.convertIndents.toSpaces": "the fixture has no tab indents",
    "edit.convertCase.camelCase": "the word under the caret is already camelCase",
    "code.autoIndentLines": "the fixture is already indented",
    "view.toggleSoftWrap": "the fixture has no line long enough to wrap",
    "view.resetFontSizeInAllEditors": "the font size is already the default",
    "navigate.back": "no navigation history yet",
    "navigate.forward": "no navigation history yet",
    "navigate.lastEditLocation": "no edit made yet",
    "navigate.navigateInFile.nextLiveTemplateParameter": "needs an active live template",
    "navigate.navigateInFile.previousLiveTemplateParameter": "needs an active live template",
    "run.rerun": "nothing has run yet",
    "window.activeToolWindow.jumpToLastToolWindow": "no tool window was active before",
    "window.activeToolWindow.groupTabs": "the active tool window has no tabs",
    "window.editorTabs.selectNextTab": "only one editor tab open",
    "window.editorTabs.selectPreviousTab": "only one editor tab open",
    "window.editorTabs.closeOtherTabs": "only one editor tab open",
    "window.editorTabs.closeTabsToTheLeft": "only one editor tab open",
    "window.editorTabs.closeTabsToTheRight": "only one editor tab open",
    "window.editorTabs.closeAllReadOnly": "no read-only tab open",
    "window.editorTabs.keepTabOpen": "toggle; marks the tab as pinned against auto-close (no visible mark)",
    "window.processes.autoShow": "toggle; takes effect when a process starts",
    "view.appearance.statusBarWidgets.languageServices": "shows only while a language server runs (off in the probe)",
    "view.appearance.statusBarWidgets.powerSaveMode": "shows only in Power Save Mode",
    "view.appearance.statusBarWidgets.editorSelectionMode": "shows only in column selection mode",
    "view.appearance.statusBarWidgets.readOnlyAttribute": "shows only for read-only files",
    "view.appearance.statusBarWidgets.memoryIndicator": "the memory sample arrives after 5 s",
}
for k in ["expand", "expandRecursively", "expandAll", "expandDocComments", "collapseDocComments"]:
    CONTEXT["code.folding." + k] = "nothing folded / no doc comments in the fixture"
for n in range(1, 6):
    CONTEXT[f"code.folding.expandToLevel.{n}"] = "nothing folded in the fixture"
    CONTEXT[f"code.folding.expandAllToLevel.{n}"] = "nothing folded in the fixture"
# Status bar widgets CodeCraft does not draw (none since the menu-status fixes).
NO_WIDGET: set[str] = set()
CONTEXT["view.appearance.navigationBar.inStatusBar"] = "already the default placement"
CONTEXT["view.appearance.statusBarWidgets.aggregator"] = "nothing runs in the background in the fixture"
CONTEXT["view.appearance.statusBarWidgets.gridPosition"] = "no data grid is open in the fixture"
CONTEXT["view.appearance.statusBarWidgets.jsonSchema"] = "the fixture's open file is Rust, not JSON"
# Silent items that look like bugs (none open since the menu-status fixes).
LEADS: dict[str, str] = {}
for r in rows:
    if r["verdict"] != "no-visible-change":
        continue
    key = r["id"].rsplit(".", 1)[-1]
    if r["id"].startswith("view.appearance.statusBarWidgets.") and key in NO_WIDGET:
        r["verdict"] = "toggle-only"
        r["note"] = "the setting toggles and persists, but CodeCraft has no such widget yet"
    elif r["id"] in CONTEXT:
        r["verdict"] = "no-op-here"
        r["note"] = CONTEXT[r["id"]]
    elif r["id"] in LEADS:
        r["note"] = LEADS[r["id"]]

ORDER = [
    ("works", "Works", "ran and visibly did something (window, panel, dialog, editor change)"),
    ("responds", "Responds (empty/hint)", "ran and explained there is nothing to act on here; the action itself was not exercised"),
    ("works-paint-only", "Works (painted)", "ran; the change is only painted (gutter, highlighting), seen by pixel diff"),
    ("status-only", "Status message only", "ran; only the status bar changed: check it does what the label says"),
    ("no-visible-change", "No visible change", "ran without error and nothing on screen changed: likely broken or silent"),
    ("no-op-here", "No-op in this context", "ran; nothing to do in the fixture (reason given), expected"),
    ("toggle-only", "Toggle without a feature", "the setting flips but nothing uses it yet"),
    ("needs-params", "Needs params", "the menu sends no params and the command rejects that: broken from the menu"),
    ("error", "Error", "the command failed in the fixture project"),
    ("disabled", "Disabled", "greyed out in the fixture context (reason given)"),
    ("panic", "Panic", "crashed the UI frame"),
    ("not-implemented", "Not implemented", "shown in the menu with no command behind it"),
    ("skipped", "Skipped", "not run: quits, relaunches or leaves the sandbox"),
]
NAMES = {k: n for k, n, _ in ORDER}

def detail(r):
    v = r.get("verdict")
    parts = []
    if v in ("error", "needs-params", "panic", "disabled"):
        parts.append(r.get("error") or r.get("detail") or "")
    if r.get("effects"):
        parts.append("; ".join(r["effects"]))
    if v in ("works",) and r.get("added") and not r.get("effects"):
        parts.append("shows: " + ", ".join(f"“{a}”" for a in r["added"][:4]))
    if v == "status-only" or (v in ("works", "no-visible-change") and r.get("status")):
        if r.get("status"):
            parts.append(f"status: “{r['status']}”")
    if v == "works-paint-only":
        parts.append(f"{r.get('pixels', 0)} px changed")
    if r.get("note"):
        parts.insert(0, r["note"])
    text = " — ".join(p for p in parts if p)
    return text.replace("|", "\\|").replace("\n", " ")[:220]

menu_rows = [r for r in rows if not r["menu"].startswith("Editor context menu")]
ctx_rows = [r for r in rows if r["menu"].startswith("Editor context menu")]

def summary(rs):
    c = Counter(r["verdict"] for r in rs)
    lines = ["| Status | Items | Meaning |", "|---|---|---|"]
    for k, n, m in ORDER:
        if c.get(k):
            lines.append(f"| {n} | {c[k]} | {m} |")
    lines.append(f"| **Total** | **{len(rs)}** | |")
    return "\n".join(lines)

def by_top(rs):
    tops = OrderedDict()
    for r in rs:
        tops.setdefault(r["menu"].split(" › ")[0], []).append(r)
    lines = ["| Menu | Items | Works | Responds | Painted | Status only | No-op here | No change | Toggle only | Error | Disabled | Not impl. | Skipped |",
             "|---|---|---|---|---|---|---|---|---|---|---|---|---|"]
    for t, items in tops.items():
        c = Counter(r["verdict"] for r in items)
        lines.append(f"| {t} | {len(items)} | {c['works']} | {c['responds']} | {c['works-paint-only']} | {c['status-only']} | "
                     f"{c['no-op-here']} | {c['no-visible-change']} | {c['toggle-only']} | {c['error']} | {c['disabled']} | "
                     f"{c['not-implemented']} | {c['skipped']} |")
    return "\n".join(lines)

def attention(rs):
    out = []
    for key in ["panic", "needs-params", "no-visible-change", "toggle-only", "error", "not-implemented"]:
        items = [r for r in rs if r["verdict"] == key]
        if not items:
            continue
        out.append(f"### {NAMES[key]} ({len(items)})\n")
        out.append("| Menu | Item | Command | Detail |\n|---|---|---|---|")
        for r in items:
            out.append(f"| {r['menu']} | {r['label']} | `{r['id']}` | {detail(r)} |")
        out.append("")
    return "\n".join(out)

def full(rs):
    out = []
    cur = None
    for r in rs:
        top = r["menu"].split(" › ")[0]
        if top != cur:
            cur = top
            out.append(f"\n### {top}\n\n| Item | Command | Status | Detail |\n|---|---|---|---|")
        sub = " › ".join(r["menu"].split(" › ")[1:])
        label = f"{sub} › {r['label']}" if sub else r["label"]
        out.append(f"| {label} | `{r['id']}` | {NAMES.get(r['verdict'], r['verdict'])} | {detail(r)} |")
    return "\n".join(out)

doc = f"""# Menu status: what every menu item actually does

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

## Main menu bar ({len(menu_rows)} items)

{summary(menu_rows)}

{by_top(menu_rows)}

## Editor right-click menu ({len(ctx_rows)} items)

{summary(ctx_rows)}

## Needs attention

{attention(rows)}

## Every item
{full(rows)}
"""
open(dst, "w").write(doc)
print(dst)
