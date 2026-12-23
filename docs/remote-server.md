# Remote Development server mode

Remote projects run the way VS Code Remote-SSH and Zed's remote projects do: a small
`codecraft-server` process on the SSH host owns the project, and the IDE keeps only the files
you open. It replaces the full local mirror (a working copy plus `.snapshots` and `.baselines`
copies, three times the project's size) for every host CodeCraft has a server build for.

## How it works

```text
IDE (engine)                               SSH host
remote_agent::AgentLink  ── ssh -T ──▶  ~/.codecraft-server/<version>-<hash>/codecraft-server --stdio
  JSON lines (codecraft_remote::agent)       codecraft_fs: scan, find_in_files, watcher (inotify)
```

| What | Where it happens |
|---|---|
| Project tree | `scan` on the host (`.gitignore`, `target`, `node_modules`… left out), rebuilt locally as a `FileTree` |
| Opening a file | `read` downloads it into the cache, then it opens |
| Saving | `write` with the hash of the version it was based on; the host refuses it if the file changed there meanwhile (a conflict) |
| Changes on the host | `changed` events: cached files are fetched again unless edited here too (a conflict); new files rescan the tree |
| Find in Files | `find` on the host |
| New / rename / move / delete | `mkdir`, `rename`, `remove` |
| Language servers, terminals, runs | Unchanged: they already run on the host over ssh |

The local project folder (`~/.codecraft/remote/<host>/<project>`) holds only the files that were
opened, plus `.codecraft/remote-files.json`: the hash of each cached file's host version. Conflicts
keep both sides: the host's copy is in `~/.codecraft/remote/<host>/.conflicts/<project>`, and
Remote Conflicts offers compare, merge (from an empty base: no ancestor copy is kept), keep mine
(overwrites exactly the reviewed host version) and take remote.

## Installing the server

On connect, the IDE runs `uname -sm` on the host. If the build is not installed yet, it uploads
the matching build over ssh into `~/.codecraft-server/<version>-<hash>/`, the way VS Code installs
`~/.vscode-server`. The builds are static musl binaries for Linux aarch64 and x86_64 (about 3 MB),
made with the toolchain's `rust-lld`:

```sh
rustup target add aarch64-unknown-linux-musl x86_64-unknown-linux-musl   # once
cargo xtask server        # just the server builds
cargo xtask bundle        # puts them in CodeCraft.app/Contents/Resources/server/
```

`CODECRAFT_SKIP_SERVER=1` bundles without them. A development build finds them through
`CODECRAFT_SERVER_DIR` (a folder of `codecraft-server-<arch>-linux` files, or a cargo target
directory).

## Falling back to the mirror

- Hosts that are not Linux aarch64/x86_64, or app builds without server binaries, use the mirror.
  A project that never used server mode falls back on its own.
- `"serverMode": false` in the project's `.codecraft/deployment.json` keeps the mirror.

## Converting an existing mirror

The first time a mirrored project opens in server mode, CodeCraft converts it:

- Files identical to their baseline that are not open are deleted from the working copy; they
  are downloaded again when opened.
- Edited files stay, recorded with their baseline's hash, so the next upload is still checked
  against the version they started from.
- `.snapshots/<project>` and `.baselines/<project>` are deleted.

The notification says how much space this freed.

## Testing

- `cargo test -p codecraft-server --test it`: the protocol against a real server on pipes.
- `cargo test -p codecraft-engine --lib remote_agent::`: the IDE side end to end against a fake
  SSH host whose `codecraft-server` is the test binary itself.
- On a real host, read-only:
  `CODECRAFT_E2E_HOST=<host> CODECRAFT_E2E_PATH=<project> CODECRAFT_SERVER_DIR=<builds> cargo test -p codecraft-engine --lib real_host -- --ignored --nocapture`

## Not yet

- Several windows on the same project each start their own server.
- Inspections, TODO scanning and local history see only the cached files.
- Cargo metadata (run configuration discovery) is not read in server mode; SSH run
  configurations run Cargo on the host.
