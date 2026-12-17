# CodeCraft container engine: design

A free, small replacement for OrbStack/Docker Desktop for people who only run containers:
pull, run, stop, logs, exec, published ports, volumes, bind mounts, build, compose. The IDE, the
`docker` CLI and `docker compose` talk to it unchanged through a Docker-Engine-API socket.
Code: `vm/` (its own cargo workspace). User docs: `vm/README.md`. Feature survey of what we
match: `docs/observation/orbstack-2.1.1-features.md`.

Status (2026-12-17): first working version on macOS 14 / Apple silicon. Linux builds and is
designed for, but has not been run on a Linux host yet. Windows is not started.

## 1. Architecture

```text
 docker CLI / compose / IDE              ccengine (CLI)
        │ HTTP over unix socket               │ JSON lines
        ▼                                     ▼
 ~/.codecraft/engine/docker.sock      ~/.codecraft/engine/engine.sock
        └──────────────┬──────────────────────┘
                 codecraft-engined  (daemon, 4 MB RSS, 0 % CPU idle)
                 │  starts on demand / idle-stops        ▲ run/host.sock
                 │  run/agent.sock (vsock 1024)          │ (vsock 1025: guest egress TCP + DNS)
                 ▼                                       │
            codecraft-vmm  ── libkrun (HVF on macOS, KVM on Linux), one process = the VM
                 │ virtio-blk: system.img (/), data.img (/var/lib/docker)
                 │ virtio-fs: guest/ (ro, agent), $HOME, /private/tmp, /private/var/folders
                 ▼
          Linux 6.12 (libkrunfw) ─ init.krun ─ codecraft-guest (agent) ─ dockerd ─ containerd ─ runc
```

Processes and responsibilities:

| Binary | Crate | Role |
|---|---|---|
| `codecraft-engined` | `vm/crates/daemon` | Owns both sockets; provisions the system image; starts the VM on the first Docker API connection; splices API connections to dockerd in the guest; watches Docker events and forwards published ports; serves guest egress and DNS; stops the VM when idle; adopts a VM that survived a daemon crash. |
| `codecraft-vmm` | `vm/crates/vmm` | `Hypervisor` trait + libkrun backend (loaded with `dlopen`). Reads a `VmSpec` (JSON) and becomes the VM. The only host binary that needs the `com.apple.security.hypervisor` entitlement. |
| `codecraft-guest` | `vm/crates/guest` | Static musl binary run as the guest workload: mounts disks and shares, sets up the uplink, nftables and DNS, serves the host on vsock, supervises dockerd, housekeeping. |
| `ccengine` | `vm/crates/cli` | Start/stop/status/logs/shell/info/doctor/reset, `docker-context`, `install-cli`. |
| — | `vm/crates/proto` | Shared: paths, config, wire + control protocols, splice, DNS codec, HTTP/1.1 client. |

Everything is plain `std` threads (no tokio): connections are few and long-lived, and blocking I/O
keeps the code small. Unsafe code is confined to three small modules with `SAFETY` comments
(`vmm/src/ffi.rs`, `guest/src/sys.rs`, `daemon/src/sys.rs`); the workspace denies it elsewhere.
Same quality rules as the IDE: no `unwrap`/`expect`/`panic` outside tests, errors as values.

## 2. Decisions

### Hypervisor: libkrun

Considered: Apple Virtualization.framework (macOS only, needs Objective-C bindings and a separate
Linux/Windows story), QEMU (heavy, GPL process, slow boot), wrapping Lima/Colima (more moving
parts, QEMU/VZ underneath), and libkrun. libkrun is a small library VMM (Apache-2.0) with one API
over **HVF on macOS and KVM on Linux**, virtio-fs, virtio-blk, vsock-to-unix-socket bridging and
virtio-balloon free page reporting, and boots a kernel in ~150 ms. It is what Podman's `krunkit`
and `muvm` use. The `Hypervisor` trait keeps a Windows (WHPX/Hyper-V) backend possible: it maps
the same `VmSpec` (vCPUs, RAM, disks, virtio-fs shares, vsock ports, console, workload).

libkrun is loaded at run time with `dlopen` (crate `libloading`), so the engine builds and its
tests run without libkrun installed, and a missing library is an error message, not a link
failure. `codecraft-vmm` preloads `libkrunfw` by absolute path; libkrun's own `dlopen` of the bare
name then finds the loaded image, so no `DYLD_LIBRARY_PATH` is needed (SIP strips it anyway).

Homebrew has `libkrun`, but on macOS 14 it builds from source (LLVM, Rust, kernel). Instead
`vm/scripts/build-libkrun.sh` builds libkrunfw from its release's pre-built kernel bundle
(`kernel.c`, only a C compiler needed) and libkrun with cargo (Rust's `rust-lld` stands in for
`ld.lld` to cross-link libkrun's guest init). Versions: libkrun 1.19.8 with libkrunfw 5.6.4
(libkrun 1.19 loads libkrunfw ABI 5; libkrunfw 6.x is ABI 6).

### One shared VM, Alpine + the real dockerd

Like OrbStack and Colima: one lightweight VM running the real Docker Engine (29.10 from Alpine
3.25), so API compatibility is exact (attach/exec hijack, events, build via BuildKit, compose).
A Docker-API shim over containerd would be lighter but is a large compatibility project.

### Root filesystem on an ext4 disk, built reproducibly

The root is `system.img` (2 GiB sparse, ~200 MB used), mounted with
`krun_set_root_disk_remount` (libkrun boots its init from a hidden virtio-fs root, then switches
to `/dev/vda`). A virtio-fs root on APFS was rejected: case-insensitive, slower, and ownership
emulated through xattrs. `system.img` is built on first start (`daemon/src/provision.rs`):
download the pinned Alpine 3.25.1 minirootfs (SHA-256 checked), extract it, boot a throwaway VM
with it as a virtio-fs root and TSI networking, and `apk --root` the packages (docker-engine,
containerd, runc, nftables, iptables, e2fsprogs, busybox, ca-certificates) into the formatted
disk. ~10 s on a good connection. Bumping `SYSTEM_IMAGE_VERSION` rebuilds it; the data disk
(`data.img`, 64 GiB sparse, `/var/lib/docker` + `/var/lib/containerd`) is separate and kept, so
engine upgrades keep images, containers and volumes. The agent binary is not baked in: it is read
from the read-only `guest/` share at every boot, so upgrading the engine upgrades the agent.

### Networking: vsock only, egress through the host (TSI rejected)

libkrun's default network is TSI (transparent socket impersonation: guest `AF_INET` sockets become
host sockets). It works for a single workload (we use it to provision), but tested with dockerd it
is wrong for containers: TSI also hijacks sockets inside container network namespaces, so
container-to-container traffic (`172.17.x`) went to the host and timed out, and a container
listening on `:80` was exposed on the host's `*:80` on all interfaces. Connected-UDP DNS
(Go, busybox `nslookup`) also failed through TSI.

So the runtime VM has no TSI and no virtio-net. The guest has a dummy uplink `cc0` (10.200.0.2/24,
default route via 10.200.0.1). nftables redirects outbound TCP (from the guest and, via
`fib daddr oif "cc0"`, from containers) to the agent's transparent proxy on :15001, which reads
the original destination (`SO_ORIGINAL_DST`) and asks the daemon over vsock to connect there.
Non-TCP traffic to the uplink is rejected so it fails fast. Container bridge networking, ICC and
compose service DNS stay entirely inside the guest kernel. A user-space TCP/IP stack (gvproxy,
passt, slirp) was not needed: the guest kernel terminates TCP and we only splice streams.

DNS: the guest's resolver is the agent on 10.200.0.2:53 (UDP and TCP); every query goes to the
daemon, which answers A queries with the host's own resolver (`getaddrinfo`: VPN split DNS,
`/etc/hosts`, mDNS behave as for host apps), answers AAAA empty (the uplink is IPv4-only, so v6
answers would only cause failed connects), answers `host.docker.internal` /
`gateway.docker.internal` with 10.200.0.1, and forwards other types to the host's nameservers.
TCP to 10.200.0.1 reaches the host's loopback (`host.docker.internal:5432` → host Postgres).
dockerd's `host-gateway` is 10.200.0.1 too.

Firewall backend: the libkrunfw kernel has no `xt_addrtype`, which dockerd's iptables backend
requires, so dockerd runs with `firewall-backend: nftables` (supported since Docker 28).

### The vsock protocol and half-close

libkrun bridges a guest vsock port to a host unix socket. Finding: when the host side
half-closes (`shutdown(SHUT_WR)`), libkrun resets the whole guest connection. Docker's attach
protocol uses half-close for stdin EOF (`echo x | docker run -i …`, `docker exec -i db psql <
dump.sql`). So every vsock connection starts with one JSON request line (`connect` to a unix or
TCP target, `exec`, `dns`, `ping`, `info`, `shutdown`), then carries length-prefixed frames
(`data`, `eof`, `resize`, `exit`); EOF travels in-band and the vsock connection is only ever
fully closed. `proto/src/wire.rs` and `proto/src/splice.rs`; tested with socket pairs.

### Ports

The daemon follows `/events` (container start/die/…) and re-lists `/containers/json` on each event
and every 30 s; each published TCP port gets a host listener that splices connections to the same
port on the guest's loopback, where dockerd's userland proxy forwards to the container. Default
bind is **127.0.0.1** (and `::1` for browsers' `localhost`) even when the container asks for all
interfaces; `publish_on_all_interfaces: true` restores Docker's `0.0.0.0`. An explicit host IP in
`-p 127.0.0.1:…` is kept. UDP ports are not forwarded yet.

### File sharing

virtio-fs shares mounted at the same path in the guest: `$HOME`, `/private/tmp` (also bind-mounted
at the guest's `/tmp`) and `/private/var/folders` on macOS; `$HOME` and `/tmp` on Linux.
`docker run -v $PWD:/app` works for any path under them. Configurable (`shares`, read-only
shares). Files created by containers belong to the host user.

### Lifecycle

- Socket activation: the daemon owns `docker.sock` while the VM is stopped and boots it on the
  first connection (~0.8 s), so `docker ps` "just works".
- Idle stop: no API/tunnel/port-forward connection and no running container for
  `idle_timeout_secs` (default 600) → clean shutdown (dockerd stopped, `fstrim`, sync, power off).
- Adoption: the daemon writes `run/vm.pid`; a restarted daemon that finds a live, answering VM
  adopts it (containers survive a daemon crash/upgrade), else kills it, so two VMs never share
  the disks. One daemon per engine home (`run/daemon.lock`, `flock`).
- SIGTERM/SIGINT to the daemon stop the VM cleanly; SIGHUP is ignored.

### Memory and disk

- Guest RAM (default 4 GiB) is only host memory once touched. libkrun's free page reporting in
  `REPLACE` mode returns freed 2 MiB blocks to macOS; the agent compacts memory every minute (so
  free memory forms whole blocks) and drops the page cache when it exceeds a quarter of RAM.
- `data.img` is sparse; ext4 is mounted with `discard` and the agent runs `fstrim` every 10 min and
  at shutdown, which punches freed blocks out of the host file.

### Sandbox policy

`network_egress: false` makes the VM offline: outbound TCP is refused by the daemon and DNS only
resolves the host names (image pulls fail too; pre-pull first). `host_loopback_access: false`
stops containers from reaching host services through `host.docker.internal`. Both are enforced on
the host side, where the guest cannot change them. Shares can be narrowed or made read-only.

## 3. Licenses

| Component | License | How we use it | May we ship it? |
|---|---|---|---|
| CodeCraft engine (`vm/`) | MIT | our code | yes |
| libkrun 1.19.8 | Apache-2.0 | `dlopen`ed by `codecraft-vmm`; built from source | yes, with its LICENSE/NOTICE |
| libkrunfw 5.6.4 | library LGPL-2.1-only; embedded Linux kernel GPL-2.0-only | separate dylib/so loaded by libkrun at run time; the guest runs the kernel | yes as a separate, unmodified library; must ship or offer the corresponding source (the libkrunfw release tarball = kernel source + config + patches) and the license texts. Our code is not a derivative of it (it is a VM guest, not linked into our binaries). |
| Alpine Linux packages (busybox GPL-2.0, e2fsprogs GPL-2.0, iptables/nftables GPL-2.0, musl MIT, Docker Engine/containerd/runc Apache-2.0, …) | various | downloaded from Alpine's mirrors **on the user's machine** at first start | we do not redistribute them today; if we ever ship a pre-built `system.img`, GPL source-offer obligations apply |
| Docker CLI 29.10.2, Compose v5.8.1, Buildx v0.39.1 | Apache-2.0 | `ccengine install-cli` downloads Docker's official static binaries (checksums verified) | yes, with license texts |
| docker-credential-helpers v0.9.14 | MIT | same | yes |
| OrbStack | proprietary | observed only (help output, config listing, bundle listing; `docs/observation/`) | nothing used |

## 4. Measurements

Apple M2 Max, 32 GB, macOS 14.5; VM 4 vCPU / 4 GiB; engine release build.

| What | Result | Goal |
|---|---|---|
| First start ever (download + build system image + format data disk + boot) | 14.7 s (image 9.9 s) | — |
| Daemon not running → `ccengine start` → `docker ps` answered | **0.92 s** | < 3 s |
| VM stopped, daemon up → `docker ps` (socket activation) | **0.79 s** | < 3 s |
| VM process start → dockerd `/_ping` OK (warm, from daemon log) | 0.75–0.80 s (agent up after ~160 ms) | — |
| `docker run --rm alpine echo hi` (image present) | 0.70 s | — |
| Idle CPU, VM + daemon (`top`, 30 s) | 0.3 % + 0.0 % | ≈ 0 |
| Idle memory, VM process, dockerd running, no containers | `footprint`: 162–166 MB; RSS 235–244 MB after the first housekeeping pass (566 MB right after boot); Activity Monitor's phys_footprint 422 MB (2 GiB guest) / 528 MB (4 GiB guest) | < 300 MB |
| Free page reporting | 1.5 GB tmpfs in a container: 645 MB → 2.1 GB → back to 636 MB within 15 s of deleting it | — |
| Daemon RSS | 3.7–4.4 MB | — |
| virtio-fs (bind mount), 1 GiB sequential | write 353 MB/s (fsync), read 1.6 GB/s (host cache warm) | — |
| Container disk (ext4 on `data.img`), 1 GiB | write 350 MB/s (fsync), read 3.8 GB/s | — |
| virtio-fs metadata | 2000 small-file creates 0.97 s; `ls -l` of 2000 files 0.04 s | — |
| `data.img` after deleting 1 GiB | 1.4 GB → 354 MB on disk after `fstrim` | — |

The phys_footprint figure (what Activity Monitor shows) stays higher than `footprint`/RSS and
scales with the configured guest RAM (~1/8–1/10 of it); it looks like Hypervisor.framework's
accounting of mapped guest memory. Lowering `memory_mib` lowers it.

Verified end to end (macOS, docker CLI 29.10.2 against the engine): `docker run --rm alpine echo
hi`; `echo x | docker run -i alpine cat` (stdin EOF); DNS + HTTP/HTTPS egress from containers;
`docker run -d -p 18080:80 nginx:alpine` + `curl localhost:18080`; container-to-container by IP
and by name on a user network; bind mounts read/write (`$TMPDIR`, the repo under `$HOME`);
`host.docker.internal` to a host HTTP server; `docker compose up -d` (nginx with a bind-mounted
site + published port, redis, a client resolving services by name; `compose exec`, `logs`,
`down`); `docker build`; `docker exec`, `exec -i`, `logs`, `stats`; `ccengine shell`; idle stop
and socket-activated restart; daemon `kill -9` → restart adopts the VM, container and port
survive; offline sandbox policy. Automated: `CODECRAFT_ENGINE_E2E=1 cargo test -p ccengine --test
e2e` (3.2 s).

## 5. Contract with the IDE

- **Engine home**: `~/.codecraft/engine` (override: `CODECRAFT_ENGINE_HOME`). Layout in
  `vm/crates/proto/src/paths.rs`.
- **Docker API**: `DOCKER_HOST=unix://$HOME/.codecraft/engine/docker.sock`. Standard Docker Engine
  API (dockerd 29.10, API 1.57, min 1.40); everything passes through untouched, including
  hijacked attach/exec streams and half-close. The first request after the VM stopped waits for
  the boot (~1 s; up to ~60 s on the very first start while the image is built): use a generous
  timeout for the first call, or call `start` first. If the VM cannot start, the socket answers
  `HTTP 503` with a Docker-style JSON body `{"message": "CodeCraft engine: …"}`.
- **Start**: run `~/.codecraft/engine/bin/ccengine start --json` (idempotent; launches the daemon
  detached if needed, waits until Docker answers, prints a `Status` JSON on stdout, non-zero exit
  with a message on stderr on failure). Or speak the control socket.
- **Control socket** `~/.codecraft/engine/engine.sock`: one JSON line in, one JSON line out.
  Requests `{"op":"status"}`, `{"op":"start"}`, `{"op":"stop"}`, `{"op":"shutdown"}`,
  `{"op":"tunnel"}`; responses `{"ok":true,"data":{…Status…}}` or
  `{"ok":false,"error":"…"}`. `Status` (`vm/crates/proto/src/control.rs`): `engine_version`,
  `state` (`stopped|provisioning|starting|running|stopping|failed`), `daemon_pid`, `vm_pid`,
  `uptime_secs`, `last_boot_ms`, `docker_host`, `containers_running`, `active_connections`,
  `ports[] {host_ip, host_port, protocol, container}`, `cpus`, `memory_mib`, `idle_timeout_secs`,
  `last_error`. Fields are only ever added.
- **Is it installed?** `~/.codecraft/engine/bin/ccengine` exists; `ccengine doctor` prints a
  checklist (non-zero exit if something is missing).
- **CLI tools**: `~/.codecraft/engine/bin/docker`, `bin/docker-compose` (standalone), plugins in
  `~/.codecraft/engine/cli-plugins/` (`docker compose` needs that directory in
  `cliPluginsExtraDirs`, added by `ccengine install-cli --register-plugins` on request).
- **Logs**: `~/.codecraft/engine/logs/{daemon,console,provision,vmm}.log` (`console` = agent +
  dockerd).
- **Agents/sandboxes**: an IDE-driven agent sandbox can use the same engine with
  `network_egress: false`, narrowed `shares` and read-only mounts, or run its own engine home
  (`CODECRAFT_ENGINE_HOME`) with its own VM.

## 6. Linux and Windows

**Linux** (same design, KVM instead of HVF): the daemon, CLI and vmm compile for Linux
(`cargo clippy --target aarch64-unknown-linux-musl` is clean); `paths`, shares (`$HOME`, `/tmp`)
and library names (`libkrun.so.1`, `libkrunfw.so.5`) are handled. Not yet run on a Linux host.
Missing: an install path for libkrun/libkrunfw (`build-libkrun.sh` only automates macOS; on Fedora
`dnf install libkrun libkrunfw` then symlink into `lib/`; elsewhere build libkrunfw's kernel), a
`/dev/kvm` permission check in `start` (only `doctor` checks), x86_64 testing (minirootfs checksum
is pinned, the guest builds for `x86_64-unknown-linux-musl`). A "native" mode (dockerd directly on
the host, no VM) would be cheaper on Linux but loses the isolation the sandbox use-case wants.

**Windows**: needs a `Hypervisor` backend over WHPX (Windows Hypervisor Platform) or Hyper-V
(HCS), a vsock equivalent (Hyper-V sockets, `AF_HYPERV`), virtio-fs or 9p/SMB shares, and named
pipes (`//./pipe/docker_engine`) instead of unix sockets in the daemon and CLI. The guest side
(agent, system image, protocol) is reusable as is. Alternatively WSL2 could host dockerd directly.

## 7. Known gaps

- UDP port publishing; IPv6 egress; UDP egress other than DNS (QUIC falls back to TCP).
- Pausing the VM during host sleep; clock resync after long sleeps (libkrun's guest clock
  continues; not yet tested across sleep).
- Rosetta/amd64 images (only arm64 images run on Apple silicon; no binfmt emulation bundled).
- `ccengine shell` window-resize is polled (500 ms), not signal-driven.
- `docker cp`/`build` contexts stream through the proxy at vsock speed (fine for typical sizes;
  not benchmarked for multi-GB contexts).
- The keychain credential helper installed by `install-cli` is a new binary: macOS asks once for
  keychain access to credentials saved by OrbStack's/Docker's helper (a pull through it blocks
  until that dialog is answered).
- No GUI; no Kubernetes; no Linux "machines".
- Proxies (`HTTP_PROXY`) of the host are not applied to the guest (corporate proxy setups).
- Signing/notarization of `codecraft-vmm` for distribution (ad-hoc signing works locally).
