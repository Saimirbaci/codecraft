CodeCraft is a native Rust IDE with RustRover's menus, shortcuts and tool windows. Every action is a
command: find any of them with **Find Action** (⇧⌘A) or **Search Everywhere** (double ⇧).

## Getting around

- Open a project: File › Open… (a Cargo workspace or any directory). With a project already open,
  choose This Window or New Window; Window › Next Project Window switches between them.
- Go to File ⇧⌘O, Go to Symbol ⌥⌘O, Recent Files ⌘E, Back/Forward ⌘[ / ⌘].
- Quick Documentation F1, Parameter Info ⌘P, Show Context Actions ⌥↩, Rename ⇧F6.
- Run ⌃R, Debug ⌃D, Run Context Configuration ⌃⇧R, Stop ⌘F2.
- Tool windows: Project ⌘1, Problems ⌘6, Run ⌘4, Terminal ⌥F12, Git ⌘9.

## Terminal Mode

View › Appearance › Terminal Mode (⌃⌘T) turns the window into a grid of terminal and web panes.
⌘D / ⇧⌘D split right / down, ⌘⌥ + arrows move between panes, ⌘1…9 jump to a pane (hold ⌘ to see
the numbers), ⇧⌘↩ maximizes one, ⌃⌘ + arrows resize, ⇧⌘⌥ + arrows swap, ⌥⌘I types into every
terminal at once. The strip at the top lays the panes out as 2×2, 2×3 or 3×3.

⌘L opens a web pane: an address or search words, shown as readable text with ads, trackers and
scripts removed. In a page, `f` numbers the links (type the number to follow, ⇧F for a new pane),
j/k and Space scroll, ⇧H/⇧L go back/forward, ⇧O opens the page in your browser. Your own block
rules go in `web-filters.txt` next to `state.json` (`||host^`, `##.class`, `###id`).

## Containers and sandboxes

Services › Docker talks to the container engine's socket directly (OrbStack, Docker Desktop,
Colima, Podman or the CodeCraft engine; no `docker` program needed for lists, start/stop, logs,
inspect or pulls), updates when the engine reports a change, and shows each running container's
CPU and memory. Under 🛡 Sandboxes, **New for Project** makes a container with only the project
mounted, no network, 4 GB and 2 CPUs; **Light Terminal** opens your shell under the OS sandbox
(writes only to the project; SSH keys and cloud credentials unreadable). The agent composer's
**Sandbox** box (and Settings › Tools) runs agent jobs in that OS sandbox.

The **CodeCraft Engine** line at the top of Services › Docker (shown when the engine is installed
in `~/.codecraft/engine`) starts CodeCraft's own container engine, a small Linux VM with Docker
inside, in about a second, and switches the panel to it; **Stop** shuts it down with its
containers. It runs side by side with OrbStack or Docker Desktop.

## Language support

rust-analyzer provides completion, navigation, diagnostics and refactorings. Install it with
`rustup component add rust-analyzer`; CodeCraft finds it on PATH or through rustup. Without it,
editing, highlighting, Cargo build/run/test and search keep working.

## Settings and keymaps

CodeCraft › Settings… (⌘,) holds appearance, editor, keymap (macOS or Windows/Linux, with your own
bindings) and tool options. Settings live in `~/Library/Application Support/CodeCraft/state.json`
(`$XDG_CONFIG_HOME/codecraft` elsewhere).

## Agents and the command line

`codecraft-cli commands` lists every command with its parameters; `codecraft-cli run <project>
<command> '<json>'` drives the same engine headlessly.

## More

The project README and `docs/` (architecture, development, parity checklist) describe what works
and what is planned.
