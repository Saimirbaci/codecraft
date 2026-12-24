# CodeCraft container engine

A Docker-compatible container engine in a lightweight Linux VM, built for CodeCraft and usable on
its own: the `docker` CLI, `docker compose` and the IDE work unchanged against
`unix://~/.codecraft/engine/docker.sock`. It boots in under a second, idles at ~0 % CPU, stops
its VM when nothing runs, and runs on macOS (Apple silicon, Hypervisor.framework) with Linux
(KVM) designed in. Design, decisions, licenses and measurements: `../docs/engine-design.md`.

This directory is its own cargo workspace (it needs `unsafe` for the hypervisor FFI, which the
IDE workspace forbids). Build it with `CARGO_TARGET_DIR=vm/target`.

## Install (macOS, Apple silicon)

Needs Rust (stable), Xcode command line tools, `curl`, `git`. No sudo, no Homebrew formula.

```sh
vm/scripts/build-libkrun.sh      # libkrun + libkrunfw (guest kernel) -> ~/.codecraft/engine/lib  (~1 min)
vm/scripts/install.sh            # engine binaries -> ~/.codecraft/engine/bin, guest agent -> guest/
~/.codecraft/engine/bin/ccengine install-cli    # docker 29.10, compose v5, buildx (optional)
~/.codecraft/engine/bin/ccengine start          # first start builds the VM image (~15 s)
eval "$(~/.codecraft/engine/bin/ccengine env)"  # DOCKER_HOST + PATH for this shell
docker run --rm alpine echo hi
```

`install.sh` signs `codecraft-vmm` ad hoc with the `com.apple.security.hypervisor` entitlement
(`hvf-entitlements.plist`); that is all macOS needs to let it create VMs.

Nothing outside `~/.codecraft/engine` is changed: no shell profile edits, nothing in
`/usr/local/bin`, the current docker context is left alone. Optional, on request:

```sh
ccengine docker-context                  # creates the `codecraft` docker context (does not switch)
ccengine install-cli --register-plugins  # adds ~/.codecraft/engine/cli-plugins to cliPluginsExtraDirs
                                         # in ~/.docker/config.json so `docker compose`/`buildx` work
```

`docker-compose` (standalone, in `bin/`) works without registering plugins.

### VPN containers and Kubernetes (gluetun, kind)

The stock guest kernel has no iptables matches, policy routing or WireGuard, which gluetun and
kind's kube-proxy need. Build the engine's own kernel once (~12 min, uses the running engine to
compile it; the stock library is kept as `lib/libkrunfw.5.dylib.stock`):

```sh
ccengine start && vm/scripts/build-kernel.sh && ccengine shutdown && ccengine start
ccengine doctor        # [info] guest kernel: CodeCraft build (iptables matches, policy routing, WireGuard, ...)
```

Then `docker run --cap-add NET_ADMIN --device /dev/net/tun qmcgaw/gluetun …` and
`kind create cluster` work against the engine. What is missing and why: `../docs/engine-design.md`,
"Guest kernel".

## Linux

Same engine on KVM. Install libkrun and libkrunfw from your distribution (Fedora:
`dnf install libkrun libkrunfw`), make sure you can open `/dev/kvm` read-write (`sudo usermod
-aG kvm $USER`, then log in again), then run `vm/scripts/build-libkrun.sh` (it links the
distribution's `libkrun.so.1` and `libkrunfw.so.5` into `~/.codecraft/engine/lib/`; set
`LIBKRUN_LIB_DIR` if they live elsewhere) and `install.sh`. `ccengine doctor` checks `/dev/kvm`.
Builds and unit tests pass on Linux; the VM has not been booted on a KVM host yet (see the design
doc).

## Windows

Not supported yet: the binaries build and say so. The plan (a WSL2-hosted daemon behind a named
pipe, or a Hyper-V backend) is in the design doc, "Linux and Windows".

## Use

| Command | What |
|---|---|
| `ccengine start [--json]` | Start the daemon (detached) and the VM; waits until Docker answers. |
| `ccengine status [--json]` | State, last boot time, running containers, published ports. |
| `ccengine stop` | Stop the VM. The daemon stays and boots it again on the next Docker request. |
| `ccengine shutdown` | Stop the VM and the daemon. |
| `ccengine shell [-- cmd …]` | A shell (or one command) inside the VM. |
| `ccengine logs [console\|daemon\|provision\|vmm] [-f]` | Logs (`console` = guest agent + dockerd). |
| `ccengine info` | Guest memory, load, data disk usage. |
| `ccengine doctor` | Checks libraries, binaries, hypervisor, CLI, config. |
| `ccengine reset --yes` | Delete the VM disks (all images, containers, volumes). |
| `ccengine config` | Print the effective configuration. |

You rarely need `start`: the first `docker` command after a stop boots the VM (~0.8 s).

## Configure

`~/.codecraft/engine/config.json` (all fields optional; restart with `ccengine shutdown`):

```json
{
  "cpus": 4,
  "memory_mib": 4096,
  "data_disk_gib": 64,
  "idle_timeout_secs": 600,
  "publish_on_all_interfaces": false,
  "network_egress": true,
  "host_loopback_access": true,
  "shares": [
    { "host_path": "/Users/me" },
    { "host_path": "/private/tmp", "aliases": ["/tmp"] },
    { "host_path": "/Volumes/work", "read_only": true }
  ],
  "dockerd": { "registry-mirrors": ["https://mirror.example"] }
}
```

- Memory is only used as the guest touches it and is given back when freed; when the VM has been
  quiet for ~15 s the guest drops its file caches so that memory goes back to macOS too.
- Published TCP and UDP ports bind to `127.0.0.1` (and `::1`) unless `publish_on_all_interfaces`
  is true. A
  host port already used by another program (OrbStack, Docker Desktop, a dev server) fails the
  start like Docker: `Bind for 127.0.0.1:8080 failed: port is already allocated`.
- Bind mounts work for paths under the shares, at the same paths as on the host.
- `host.docker.internal` reaches services on the host's loopback (TCP and UDP).
- Outbound TCP and UDP (DNS to any resolver, NTP, QUIC, WireGuard/OpenVPN over UDP) leave
  through the host, so the host's VPN and firewall apply. IPv4 only; no ICMP (`ping`) to the
  outside.
- Sandboxing agents: `"network_egress": false` makes the VM offline (pre-pull images first);
  `"host_loopback_access": false` hides host services; narrow `shares` or make them read-only.
- `dockerd` is merged into dockerd's `daemon.json`.

## How it works

```text
docker / compose / IDE ──► docker.sock ─┐
ccengine ────────────────► engine.sock ─┤ codecraft-engined ──vsock──► codecraft-guest ─► dockerd
                                        │   ports, TCP/UDP egress, DNS,        (in the VM)
                                        │   idle stop
                                        └─► codecraft-vmm (libkrun: HVF/KVM) = the VM
```

| Crate | Binary | |
|---|---|---|
| `crates/proto` | — | paths, config, wire/control protocols, splice, UDP forwarding and egress, DNS, HTTP |
| `crates/vmm` | `codecraft-vmm` | `Hypervisor` trait, libkrun backend (dlopen) |
| `crates/daemon` | `codecraft-engined` | sockets, VM lifecycle, provisioning, ports, egress/DNS |
| `crates/guest` | `codecraft-guest` | in-VM agent (static musl) |
| `crates/cli` | `ccengine` | CLI |

Files: `~/.codecraft/engine/{docker.sock, engine.sock, config.json, bin/, lib/, guest/, vm/
(system.img, data.img), logs/, run/}`.

## Develop

```sh
cd vm
CARGO_TARGET_DIR=target cargo test                 # unit tests, no VM needed
CARGO_TARGET_DIR=target cargo clippy --all-targets -- -D warnings
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld \
  CARGO_TARGET_DIR=target cargo clippy --target aarch64-unknown-linux-musl --all-targets  # Linux code paths
scripts/install.sh && CODECRAFT_ENGINE_E2E=1 CARGO_TARGET_DIR=target cargo test -p ccengine --test e2e
```

E2E extras: `CODECRAFT_ENGINE_E2E_INTERNET=1` (direct DNS to 1.1.1.1 over UDP),
`CODECRAFT_ENGINE_E2E_KERNEL=1` (the engine runs the kernel from `scripts/build-kernel.sh`).

Rules as in the IDE (`../AGENTS.md`): no `unwrap`/`expect`/`panic` outside tests; `unsafe` only in
`vmm/src/ffi.rs`, `guest/src/sys.rs` and `daemon/src/sys.rs`, each block with a `SAFETY` comment;
tests that need a VM skip cleanly when it is unavailable.

## Troubleshooting

- `ccengine doctor` first. `ccengine logs console` shows the guest agent and dockerd,
  `ccengine logs daemon` the host side, `ccengine logs provision` the first-start image build.
- A pull hangs with the engine's `docker-credential-osxkeychain` on `PATH`: macOS is asking for
  keychain access for that new binary; answer the dialog.
- `docker run -p …` fails with `port is already allocated`: something on the host (another
  container engine, a dev server) holds that port; `lsof -nP -iTCP:<port> -sTCP:LISTEN` shows what.
  A container stopped for this reason after a restart is named in `ccengine status` (last error).
- Start fails right after an upgrade: `ccengine shutdown && ccengine start` (the agent is
  reloaded on every boot; the system image is rebuilt automatically when its version changes).
