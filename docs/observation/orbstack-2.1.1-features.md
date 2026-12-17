# Observations of OrbStack 2.1.1

Captured on 2026-12-17 from a locally installed, running copy (macOS 14.5, arm64), to decide
which features the CodeCraft container engine (`vm/`, `docs/engine-design.md`) should match.
Method and limits follow `docs/clean-room.md`: `--help` output, the CLI's own configuration
listing, `Info.plist`, a directory listing of the bundle, `ps` and the public Docker API. Nothing
was decompiled, disassembled, extracted or copied; no OrbStack binary, kernel, image or asset is
used by the engine.

## Bundle facts

- `Info.plist`: bundle id `dev.kdrag0n.MacVirt`, version 2.1.1 (build 20026), minimum macOS 14.0.
- 731 MB installed. `Contents/MacOS/` holds the app, a helper app, `bin/` (`orb`, `orbctl`) and
  `xbin/` (`docker`, `docker-buildx`, `docker-compose`, `docker-credential-osxkeychain`,
  `kubectl`). Frameworks: Sparkle (updates), Sentry (crash reports).
- The install symlinks `xbin/*` into `/usr/local/bin` and `~/.docker/cli-plugins/`, and the user's
  `~/.docker/config.json` says `"credsStore": "osxkeychain"`. Consequence for us: uninstalling
  OrbStack removes the docker CLI, compose, buildx and the credential helper that config refers
  to, so our engine must ship its own (`ccengine install-cli`).
- State lives in `~/.orbstack/` (`run/docker.sock`, `vmconfig.json`, `log/`, `ssh/`).

## CLI surface (`orbctl --help`)

Linux machines (`create`, `list`, `run`, `ssh`, `push`/`pull` files, `export`/`import`, …),
containers (`debug` — "Pro only", `docker migrate` from Docker Desktop, `docker volume`
extensions, `k8s`), general (`config`, `doctor`, `logs`, `reset`, `start`, `status`, `stop`,
`update`, `version`, `login` for the license).

`orbctl config show` lists the settings that matter for a container-only user:

| Setting | Value seen | Our equivalent |
|---|---|---|
| `cpu`, `memory_mib` | 12, 16384 | `cpus`, `memory_mib` in `config.json` |
| `docker.expose_ports_to_lan` | true | `publish_on_all_interfaces` (default **false**: loopback only) |
| `docker.set_context` | true | we never switch the context; `ccengine docker-context` creates one |
| `machine.docker.mounts` | empty | `shares` (default: home + temp dirs, same paths in the VM) |
| `network.subnet4` | 192.168.138.0/23 | fixed uplink 10.200.0.0/24 (guest side only) |
| `network_proxy` | auto | not implemented (the host resolver/sockets are used directly) |
| `power.pause_in_sleep` | true | not implemented |
| `rosetta` | true | not implemented (arm64 images only, amd64 via qemu-user not bundled) |
| `k8s.enable` | false | not planned |

## Engine (public Docker API, `docker --context orbstack info`)

Docker Engine 29.4.0 on a 6.19 kernel, `overlay2`, cgroup v2, seccomp, all CPUs and 16 GiB
exposed, bridge/host/macvlan/ipvlan/overlay network drivers. With 13 containers running the
helper process showed 2.6 GB RSS and ~15 % CPU in `ps` (not an idle measurement; for scale only).

## What a container-only user relies on (our target list)

`docker` CLI + compose + buildx working unchanged; `-p` ports on `localhost`; bind mounts of
project directories with the same paths; `host.docker.internal`; fast start; low idle cost; the
VM stopping its CPU use when nothing runs. Linux machines, Kubernetes, `orb debug`, Rosetta and
the menu-bar app are out of scope for the first version.
