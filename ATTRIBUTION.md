# Attribution

CodeCraft contains no third-party code, fonts, icons or other assets beyond its Cargo
dependencies (each under its own license, see `Cargo.lock`).

| What | Source | License | Use |
|---|---|---|---|
| Menu structure and shortcuts of RustRover 2026.1 | Observed from the running application (`docs/observation/`) | Functional facts, recorded clean-room | Command ids and default keymap |
| rust-analyzer | Run as an external process | MIT OR Apache-2.0 | Language intelligence |
| `ra-ap-rustc_lexer` | crates.io | MIT OR Apache-2.0 | Rust lexing for highlighting |
| fzf's v2 matching algorithm (idea only, no code) | github.com/junegunn/fzf | MIT | Scoring scheme of `codecraft_fs::fuzzy_match` |
| libkrun | github.com/containers/libkrun | Apache-2.0 | Container engine VMM (`vm/`), loaded at run time, built by `vm/scripts/build-libkrun.sh` |
| libkrunfw (Linux kernel for the engine VM) | github.com/containers/libkrunfw | LGPL-2.1-only (library), GPL-2.0-only (kernel) | Separate library loaded by libkrun; source at the matching libkrunfw release |
| Alpine Linux minirootfs and packages | alpinelinux.org | various (GPL-2.0, MIT, Apache-2.0, …) | Downloaded on the user's machine to build the engine VM image; not redistributed |
| Docker CLI, Compose, Buildx; docker-credential-helpers | github.com/docker | Apache-2.0; MIT | Official binaries downloaded by `ccengine install-cli` |
| OrbStack feature set (behaviour only) | Observed from the installed app (`docs/observation/orbstack-2.1.1-features.md`) | Functional facts, recorded clean-room | Which container features the engine matches |
| craft-pdf (with its hayro, vello_cpu, kurbo and skrifa forks) | github.com/storytold/craft-libs | MIT OR Apache-2.0 (hayro: Apache-2.0 OR MIT) | PDF pages and text in `docview/`, a separate helper program (Cargo dependency) |
| WordCraft docx, doc, layout, render, fonts crates (and their bundled OFL fonts: Source Serif 4, Source Sans 3, Inter, JetBrains Mono, …) | github.com/storytold/wordcraft | MIT OR Apache-2.0; fonts SIL OFL 1.1 | DOCX pages and text in `docview/` (Cargo dependency; the fonts are compiled into the helper binary) |

The UI uses the platform's own fonts at runtime (or egui's bundled fonts); no font files are
committed. The `docview` helper embeds WordCraft's OFL fonts through its dependency. Colours are CodeCraft's own approximations of a dark IDE theme.
