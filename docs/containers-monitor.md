# Code Craft Containers (the container monitor)

A native window (egui/eframe, Rust only) for the CodeCraft container engine and any Docker
engine on this machine: OrbStack, Docker Desktop, Colima, Podman. It replaces OrbStack's GUI for
day-to-day use. Source: `apps/codecraft-containers` (package `codecraft-containers-app`, binary
`codecraft-containers`).

## Opening it

- From the IDE: **Tools › Services › Open Containers Monitor**, the **Monitor** button in
  Services › Docker, or the command `docker.monitor.open`. The IDE passes the selected engine's
  socket, the CodeCraft engine home and its theme. Each call opens another window; windows are
  independent (closing one never affects the IDE or the engine).
- Standalone: `codecraft-containers [--socket PATH] [--endpoint NAME] [--engine-home DIR]
  [--theme Dark|Light|"High Contrast"] [--tab containers|images|volumes|networks|events|migrate]`.
  Without arguments it opens the CodeCraft engine if installed, else the first engine found.

Where it is installed: macOS `CodeCraft.app/Contents/Helpers/Code Craft Containers.app` inside
the app that runs `codecraft` (the factory app of a release, or a version payload), so it has its
own name and Dock icon; Linux `bin/codecraft-containers`; Windows `codecraft-containers.exe`
beside `codecraft.exe`. `codecraft_engine::docker::find_monitor` looks there (and beside the
executable, which covers `cargo run`/`target/debug`).

## What it shows

- **Header**: engine picker (every socket found: Docker contexts, `DOCKER_HOST`, the CodeCraft
  engine), connection state, Docker version, CPUs and memory. For the CodeCraft engine: state,
  version, uptime, CPUs/RAM, last boot time, running containers, free disk; Start / Stop / Shut
  Down (Stop and Shut Down ask first when containers run).
- **Disk-guard banner** (CodeCraft engine): when `disk_guard` is `low` or `critical` or the guard
  stopped containers: free space, thresholds, the stopped containers, **Resume** (`disk_resume`),
  **Start in Maintenance Mode** (`start_low_disk`) and a shortcut to Images to free space.
- **Containers**, grouped by Compose project (start/stop all per project): state, live CPU %,
  memory, network and block I/O rates, a CPU sparkline, published ports (click opens
  `http://localhost:<port>`), start/stop/restart, pause/resume/kill, remove (asks; named volumes
  are never deleted, anonymous ones only when ticked). Selecting a container shows details, larger
  sparklines and its log (follow, search, copy; last 10 000 lines kept), and **Open Shell in
  Terminal** / **Copy Shell Command** (`docker --host unix://… exec -it <name> sh -c 'bash || sh'`).
- **Images** (largest first, used by which containers), remove; prune dangling images and the
  build cache. **Volumes** with sizes from `/system/df` and the containers that use them; a volume
  in use cannot be deleted; deleting one needs its name typed; pruning unused volumes needs
  "delete" typed. **Networks** (built-in ones cannot be removed). **Events** (last 2 000).
- **Migrate**: runs `ccengine migrate --from <context> --json --dry-run` first and shows the
  plan (items, sizes, free space, refusal, containers that would have to stop). Options:
  only one Compose project (`--project`), stop blocking source containers (`--stop-source`;
  stopped, never removed). The real run needs a plan for the same options and an explicit tick;
  progress per item with bytes and rate; Cancel stops it (re-running resumes). Afterwards
  **Restore Restart Policies** (`--restore-restart-policies`). The JSON-lines format is
  documented in `apps/codecraft-containers/src/migrate.rs`; parsing ignores unknown events and
  fields.

## Performance and safety

- All engine I/O runs on worker threads; the UI drains results each frame and never blocks.
- Repaints only on data or input, plus once a second while live stats stream. Stats stream only
  for running containers whose rows are on screen (at most 32), close 3 s after the rows leave
  the screen, and close by themselves when the window is not drawing (minimised): samples and log
  lines go to bounded buffers, never an unbounded queue.
- The CodeCraft engine: its Docker socket is used only while the VM runs (a connection would boot
  a stopped VM), and the events stream only while containers run, so an open monitor does not keep
  an idle engine from stopping. Status comes from the control socket every 5 s.
- A dropped engine shows as unreachable and is retried with backoff (1 s → 15 s); switching
  engines drops every stream of the previous one.
- Destructive actions always confirm; volume deletes need the name typed.

## Tests

`cargo test -p codecraft-containers-app`: view-model units (grouping, stats rates, ring buffers,
log search, JSON progress parsing, arguments, endpoint choice) and end-to-end tests that drive
the UI headlessly (egui_kittest) against a fake Docker API server and a fake engine control
socket (`tests/it/fake.rs`). They never touch OrbStack or the real engine.
