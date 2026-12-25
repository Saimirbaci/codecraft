# CodeCraft container engine: design

A free, small replacement for OrbStack/Docker Desktop for people who only run containers:
pull, run, stop, logs, exec, published ports, volumes, bind mounts, build, compose. The IDE, the
`docker` CLI and `docker compose` talk to it unchanged through a Docker-Engine-API socket.
Code: `vm/` (its own cargo workspace). User docs: `vm/README.md`. Feature survey of what we
match: `docs/observation/orbstack-2.1.1-features.md`.

Status (2026-12-19): first working version on macOS 14 / Apple silicon. Linux builds and its unit
tests pass on Linux, but the VM has not been booted on a KVM host yet. Windows builds and reports
"not supported yet"; the plan is in "Linux and Windows".

## 1. Architecture

```text
 docker CLI / compose / IDE              ccengine (CLI)
        │ HTTP over unix socket               │ JSON lines
        ▼                                     ▼
 ~/.codecraft/engine/docker.sock      ~/.codecraft/engine/engine.sock
        └──────────────┬──────────────────────┘
                 codecraft-engined  (daemon, 4 MB RSS, 0 % CPU idle)
                 │  starts on demand / idle-stops        ▲ run/host.sock
                 │  run/agent.sock (vsock 1024)          │ (vsock 1025: guest egress TCP, UDP + DNS)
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
| `ccengine` | `vm/crates/cli` | Start/stop/status/logs/shell/info/doctor/reset, `docker-context`, `install-cli`, `migrate`. |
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

So the runtime VM has no TSI and no virtio-net. The guest's uplink `cc0` (10.200.0.2/24, default
route via 10.200.0.1) is a TUN device the agent holds open. nftables redirects outbound TCP (from
the guest and, via `fib daddr oif "cc0"`, from containers) to the agent's transparent proxy on
:15001 before it reaches `cc0`; the proxy reads the original destination (`SO_ORIGINAL_DST`) and
asks the daemon over vsock to connect there. ICMP to the uplink is rejected so it fails fast.
Container bridge networking, ICC and compose service DNS stay entirely inside the guest kernel. A
user-space TCP/IP stack (gvproxy, passt, slirp) was not needed: the guest kernel terminates TCP
and we only splice streams.

Outbound UDP (2026-12-24; before, only DNS left the VM): the UDP datagrams the guest kernel routes
to `cc0` (after Docker's masquerade, so their source is 10.200.0.2) are read by the agent from the
TUN device as IPv4 packets (`proto/src/packet.rs`, `proto/src/udp_egress.rs`). Each flow (source
address:port, destination address:port) gets one vsock connection to the daemon opened with
`connect udp <dst>`, carrying one datagram per `Data` frame both ways, the same framing as a
published UDP port in the other direction (`proto/src/udp.rs`). The daemon sends from a host UDP
socket connected to the destination (256 KiB buffers: macOS otherwise refuses datagrams over
9216 bytes) and returns the replies; the agent writes each reply into the TUN device as an IPv4
packet from the destination to the flow's source (checksums computed), conntrack reverses the
masquerade and the kernel delivers it to the container. The TUN MTU is 65535, so datagrams up to
64 KiB reach the agent whole. Why TUN and not nftables TPROXY: the libkrunfw 5.6.4 kernel has
neither `NFT_TPROXY`/`NF_TPROXY_IPV4` nor `NFT_SOCKET`, and a UDP `redirect` loses the original
destination (`SO_ORIGINAL_DST` is TCP/SCTP only); `CONFIG_TUN=y` is there. If `/dev/net/tun`
cannot be opened the agent falls back to a dummy uplink and rejects UDP as before.
Bounds and policy: at most 1024 flows in the guest (the least recently used is closed to make
room) and 2048 on the host; a flow is closed after 30 s without traffic, or 180 s once it carried
two or more datagrams each way (VPN tunnels with a 25 s keepalive keep theirs). A destination the
daemon refuses (`network_egress: false`; 10.200.0.1 with `host_loopback_access: false`) is
answered by the agent with ICMP "administratively prohibited" for 5 s, so the application gets
`EHOSTUNREACH` at once (0.6 ms) instead of a timeout. Broadcast and multicast are not forwarded.
A flow's host socket is connected, so only the destination's replies come back (like a
port-restricted NAT); peer-to-peer protocols that expect replies from other addresses (STUN
hole punching) do not work. Counters are in `ccengine info` (`udp_egress`).
Measured (M2 Max, host load average 45–57, 2 vCPU guest; `python:3-alpine` client in a
container to a Python echo server on the host's loopback via `host.docker.internal`): round trip
of a 64-byte datagram p50 104–119 µs, p90 137–173 µs; 20 000 × 1200-byte datagrams echoed with 64
in flight: 510–560 Mbit/s each way (175 Mbit/s in a run while the host was busier); a 60 000-byte
datagram round-trips whole. Internet: DNS to 1.1.1.1:53 directly 19–25 ms (18–21 ms from the
host itself), an NTP query to time.cloudflare.com 52 ms. 1500 one-shot flows from one container
(new socket per query) in 1.1 s: all answered, the table stayed at 1024 flows (442 evicted), the
daemon at 2062 threads and 4120 descriptors, back to idle levels 30 s later.
Descriptor limits: that test first failed at ~500 flows because the agent ran with the kernel's
default 1024 open files (two per flow). The agent now sets 65536 soft / 1048576 hard, inherited by
dockerd and containers (they had 1024/4096 before, too few for databases and Elasticsearch),
and the daemon raises its soft limit to 65536 (a daemon started from a GUI app on macOS gets
256), inherited by the VM process.

DNS: the guest's resolver is the agent on 10.200.0.2:53 (UDP and TCP); every query goes to the
daemon, which answers A queries with the host's own resolver (`getaddrinfo`: VPN split DNS,
`/etc/hosts`, mDNS behave as for host apps), answers AAAA empty (the uplink is IPv4-only, so v6
answers would only cause failed connects), answers `host.docker.internal` /
`gateway.docker.internal` with 10.200.0.1, and forwards other types to the host's nameservers.
TCP to 10.200.0.1 reaches the host's loopback (`host.docker.internal:5432` → host Postgres).
dockerd's `host-gateway` is 10.200.0.1 too.

Firewall backend: the libkrunfw kernel has no `xt_addrtype`, which dockerd's iptables backend
requires, so dockerd runs with `firewall-backend: nftables` (supported since Docker 28).

### Guest kernel: our build is the default (VPN and Kubernetes workloads)

The stock libkrunfw 5.6.4 kernel (Linux 6.12.115, `config-libkrunfw_aarch64`) runs Docker,
compose and ordinary images, but lacks what VPN and Kubernetes containers need (checked against
its published config, then with the workloads, 2026-12-24):

| Missing in the stock kernel | Who needs it | What happens |
|---|---|---|
| `NETFILTER_XTABLES`, `NFT_COMPAT` and the `xt_*` matches (conntrack, comment, mark, statistic, addrtype, multiport, …); legacy `IP_NF_IPTABLES`/`IP6_NF_IPTABLES` | gluetun's firewall; kube-proxy in iptables mode; any image that runs `iptables -m …` | gluetun exits at start: `iptables --append OUTPUT -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT: Extension conntrack revision 0 not supported`. kind's kube-proxy cannot program Services: CoreDNS never gets ready |
| `IP_ADVANCED_ROUTER`/`IP_MULTIPLE_TABLES` (`ip rule`) | gluetun and wg-quick (fwmark routing), some CNIs | `ip rule`: `RTNETLINK answers: Not supported` |
| `NFT_NUMGEN` | kube-proxy in nftables mode (`kubeProxyMode: nftables`) | `numgen random mod 1` rejected; Services do not work |
| `WIREGUARD` | kernel WireGuard (gluetun falls back to wireguard-go on `/dev/net/tun`) | slower userspace tunnel |
| `NF_CONNTRACK_MARK`, `NFT_TPROXY`, `NFT_SOCKET`, `NETFILTER_NETLINK_QUEUE`, `IP_SET`, `VXLAN`/`MACVLAN`/`IPVLAN` | `ct mark` rules, transparent proxies, kindnet's network policies (nfqueue), Calico/Flannel-style CNIs, macvlan networks | rule load or network create fails |

Present and enough: `TUN` (`/dev/net/tun`), nftables with NAT/masquerade/redirect/fib/reject,
`NF_CT_NETLINK`, cgroup v2 with cpu/cpuset/io/memory/pids (kind's systemd and kubelet run fine),
`/dev/kmsg`, overlayfs, IPv6, bridge + `br_netfilter`, veth, user namespaces, seccomp, BPF.

`vm/scripts/build-kernel.sh` builds libkrunfw with the same kernel tree and config plus
`vm/scripts/kernel/libkrunfw-5.6.4-codecraft.config` (everything in the table), and installs it
into `lib/` (keeping the stock library as `libkrunfw.5.dylib.stock`). It compiles the kernel in
an Alpine container on the engine itself (or any Docker): 11.5 min on 2 vCPUs under heavy host
load, a ~1.6 GB build volume removed afterwards, ~40 s to re-run with `KEEP_BUILD=1`; libkrunfw's
`bin2cbundle.py` turns the Image into `kernel.c`, which the host compiler links into the
library, as `build-libkrun.sh` does with the release's pre-built bundle. The result is the same
size (24.6 MB vs 25.0 MB), boots as fast (0.39–0.70 s to Docker ready) and needs no engine
change: the agent and system image are the same for both kernels. Licensing is unchanged
(GPL-2.0 kernel in an LGPL-2.1 library): shipping it means shipping the libkrun kernel tarball
URL, libkrunfw's config and our additions file, which are all in this repository or public.
`ccengine doctor` says which kernel is installed (`lib/libkrunfw-kernel.config` is the built
kernel's `.config`) and warns about the stock one.

**It is the default** (2026-12-24): the app carries the engine with this kernel
(`Contents/Resources/engine`, see "Shipped with the app" below), and `cargo xtask bundle` refuses a
stock `libkrunfw` (it checks the staged `libkrunfw-kernel.config` against the additions file).
The engine folder holds `SOURCES.md` with the exact source URLs and the full kernel `.config`; a
release should also attach the libkrun kernel tarball (or offer it, GPL-2.0 §3).

Verified with our kernel (2026-12-24, 2 vCPU / 2 GiB guest):
- **gluetun** (`qmcgaw/gluetun`, `--cap-add NET_ADMIN --device /dev/net/tun`, custom WireGuard
  provider) against a WireGuard server in another container whose UDP port was published on the
  host, with gluetun's endpoint at `host.docker.internal` (10.200.0.1): so the tunnel ran over
  UDP egress → host → UDP port forward → container. Firewall enabled, kernel WireGuard, MTU
  discovery (1440), DNS over TLS, public-IP check and health check `healthy`; a container in
  `--network container:glu` reached the internet through the tunnel (50 MB download in ~3 s,
  ~2 s without the tunnel). With the stock kernel gluetun stops at its firewall setup.
- **kind** v0.33.0 with `kindest/node:v1.36.1` (`DOCKER_HOST` pointing at the engine): cluster
  ready in 15–16 s, all kube-system pods ready, both kube-proxy modes (iptables, nftables), a
  pod pulling `nginx:alpine`, a ClusterIP Service reached by name from another pod, pod egress
  over TCP and direct UDP DNS. With the stock kernel the control plane comes up but kube-proxy
  fails in both modes (CoreDNS never ready).

Two engine fixes this needed, independent of the kernel: dockerd refuses `docker network create
--ipv6` (kind's network) without IPv6 forwarding, so the agent sets
`net.ipv6.conf.{all,default}.forwarding=1`; and kind points its nodes' `resolv.conf` at the
gateway (10.200.0.1) expecting Docker's embedded DNS behind it, which it looks for only in
iptables rules (dockerd's nftables backend puts them in nftables), so the agent's ruleset sends
DNS to 10.200.0.1:53 (UDP and TCP) to its own resolver. The agent also raises
`fs.inotify.max_user_instances` (128 → 8192), `max_user_watches` (→ 524288) and
`vm.max_map_count` (65530 → 262144), as Docker Desktop and OrbStack do, for Kubernetes nodes,
file watchers and Elasticsearch.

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
`-p 127.0.0.1:…` is kept.

UDP ports (`-p 5353:53/udp`) are forwarded the same way, without a network device: the daemon
binds the host port and gives each host peer (client address) its own vsock connection to the
agent (`Target::Udp`), on which every `Data` frame is exactly one datagram in each direction. The
agent sends the datagrams from a socket connected to the port on the guest's loopback (dockerd's
userland proxy takes it from there) and returns the replies; the daemon sends them to the peer
from the published port. An association ends after 90 s without traffic (like Docker's proxy),
when the port is unpublished, or when either side closes; at most 1024 peers per socket
(`proto/src/udp.rs`, tested end to end over socket pairs with a UDP echo server).

A taken host port fails like Docker. dockerd only sees the guest's ports, so on its own it would
start a container whose host port another program (OrbStack, Docker Desktop, a dev server) holds,
and the port would silently keep going to that program. The daemon's Docker API proxy
(`daemon/src/api.rs`) follows HTTP/1.1 request framing in the client-to-guest direction (responses
and hijacked streams are not parsed; anything it does not understand drops to a raw copy) and,
before forwarding `POST /containers/{id}/start`, inspects the container and tries each fixed host
TCP port (`ports::check_start`): first a connect to it (something listening, including another
program's `*:port` listener, which macOS would let us bind over and steal loopback traffic from),
then a bind. A taken port gets Docker's answer, HTTP 500 `{"message": "driver failed programming
external connectivity on endpoint web: Bind for 127.0.0.1:8080 failed: port is already allocated
…"}`; `docker run` exits 125, compose reports it, and the container stays `created`. Ports this
engine already forwards are left to dockerd (which refuses duplicates itself). Starts that do not
pass the check (restart policies, `docker restart`, a port taken between check and listen) are
caught by the port watcher: when it cannot listen on a new forward it stops the container and sets
`status.last_error`. With `publish_on_all_interfaces` the check binds `0.0.0.0` and probes
loopback. A UDP port is checked with a bind only (there is nothing to connect to). The proxy costs nothing measurable on `docker
cp` (300 MB in 1.2 s either way) and ~10 % on a legacy-builder context upload (300 MB: 6.8 s vs
6.2 s); request bytes are coalesced into 64 KiB frames (writing each chunk-size line as its own
vsock frame made it 4× slower).

### File sharing

virtio-fs shares mounted at the same path in the guest: `$HOME`, `/private/tmp` (also bind-mounted
at the guest's `/tmp`, over the tmpfs the agent mounts there at boot) and `/private/var/folders` on
macOS; `$HOME` and `/tmp` on Linux. `docker run -v $PWD:/app` works for any path under them.
Configurable (`shares`, read-only shares). Files created by containers belong to the host user.

Coherency: libkrun's defaults (FUSE close-to-open caching, 5 s attribute and entry timeouts,
no writeback cache, no DAX) are kept, so a file saved on the host is seen by the next `open` in
the container (a `stat` may show old metadata for up to 5 s), and container writes reach the host
file before `write` returns.

Small-file performance and what was tried (M2 Max, macOS 14.5, host under load; 2000 × `echo x >
/w/m/$i` on a bind mount, timed inside the container): ours 0.8–0.9 s, OrbStack 0.22–0.3 s.
`cat` of the 2000 files 0.34 s vs 0.04 s, `rm -rf` 0.4 s vs 0.13 s, `ls -l` 0.03 s vs 0.01 s.
Each file costs five synchronous FUSE round trips (LOOKUP, CREATE, WRITE, FLUSH, RELEASE) through
one libkrun worker thread per share, ~40 µs each, plus the host syscalls (create + write + close
on APFS: 75–200 µs natively on this machine). OrbStack is faster than a native host loop, so its
file server answers some of these without waiting for the host. Options libkrun 1.19 exposes:
- DAX window (`krun_add_virtiofs3` `shm_size`, guest `-o dax=always`): works, but makes small
  files slower (`cat` 0.35 → 0.66 s; each open maps a window). Not used.
- `LinuxSimplified` permission semantics (`krun_add_virtiofs4`): no xattr per create, but libkrun
  then sets the attribute timeout to 0, so `ls -l` 0.03 → 0.26 s, `rm` 0.4 → 0.8 s, creates no
  faster. Not used.
- Cache policy, entry/attribute timeouts, writeback cache and the number of request queues are
  fixed inside libkrun (not in its C API); the guest kernel's virtio-fs mount has no `cache=`
  option (that is a virtiofsd setting).
- Raising the VMM threads' QoS class: no measurable change.
- Pinning the container to vCPU 0 (`--cpuset-cpus=0`, where all virtio interrupts land): creates
  0.9 → 0.65 s, `cat` 0.4 → 0.24 s. Cross-vCPU wakeups (an IPI to an idle vCPU = a host thread
  wakeup) are a large part of the round trip; not something a default can fix.
What did help is container start (part of every `docker run`): `rcu_expedited` (below) took the
user benchmark (`docker run --rm -v …` with the 2000-file loop) from 1.28–1.38 s to 0.94–1.10 s.

libkrun patches (2026-12-19, `vm/scripts/patches/libkrun-1.19.8-halt-poll-no-flush.patch`,
applied by `build-libkrun.sh`; both are switched by `codecraft-vmm`'s environment and do nothing
in a stock libkrun or when unset):
- **No FLUSH** (`KRUN_FS_NO_FLUSH=1`, set by the daemon): libkrun answered every FUSE FLUSH (one
  per `close()`) by `dup` + `close` of the host fd, a full round trip for nothing (writes are
  already synchronous: no writeback cache). Answering ENOSYS once makes the guest kernel stop
  sending FLUSH (`fc->no_flush`). Same benchmark, interleaved A/B runs of a stock and a patched
  engine on the same machine (load average 35–60, so absolute times vary; quiet pairs): 2000
  creates 0.70–1.35 s → 0.66–1.03 s (median of paired ratios 0.75), `cat` of them 0.38–0.47 s →
  0.28–0.40 s (0.79); `ls -l`, `stat` and `rm` unchanged; no idle cost. On by default.
- **Halt polling** (`KRUN_HALT_POLL_US`, like KVM's `halt_poll_ns`): a vCPU that executes WFI
  polls for a wake-up that long before its thread parks. With 200 µs on top of No FLUSH: creates
  ~1.0 s → 0.65–0.68 s, `cat` ~0.4 s → 0.19–0.28 s, but the idle VM's CPU went from 0.33 % to
  1.3 % (vCPU threads spin on every timer tick), which breaks the "≈ 0 % idle" goal. Off by
  default; set it in the daemon's environment to trade idle CPU for I/O latency. (An adaptive
  window that grows only while wake-ups arrive within it, as KVM does, would keep idle CPU flat;
  not done yet.)
The remaining gap to OrbStack needs a non-blocking virtio-fs worker (several requests in flight,
asynchronous RELEASE) inside libkrun; see Known gaps.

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
  free memory forms whole blocks). Free page reporting only returns *free* memory, and Linux keeps
  everything it read or wrote in the page cache, so after a container wrote and read a 512 MB file
  the VM kept ~1.3 GB RSS (700 MB footprint) indefinitely. The agent (`guest/src/memory.rs`) samples
  `/proc/stat` and `/proc/vmstat` every 5 s; after 15 s with CPU below 10 %, block I/O below 8 MiB
  and fewer than 5000 context switches per sample (waiting on virtio-fs looks idle to the CPU
  counters but is thousands of wakeups), it syncs, drops the page cache and dentries/inodes
  (`drop_caches=3`) and compacts memory. It drops again only after 64 MiB more cache builds up,
  so an idle VM is not woken over and over. A cache above a quarter of RAM is still dropped while
  busy, at most once a minute. The guest cache duplicates the host's: `data.img` and shared files
  are in macOS's cache too, so a re-read after a drop is a host-cache hit.
- `rcu_expedited=1` is set at boot: container create/start/remove wait for RCU grace periods many
  times (netns and veth setup/teardown, nftables commits, overlay mounts), and with mostly idle
  vCPUs a normal grace period takes tens of ms here. `docker run --rm alpine true` 0.42 s → 0.26 s
  (OrbStack 0.23 s); idle CPU unchanged (0.4 %).
- `data.img` is sparse; ext4 is mounted with `discard` and the agent runs `fstrim` every 10 min and
  at shutdown, which punches freed blocks out of the host file.

### Disk guard (low host disk space)

`data.img` only grows on write, so a full host disk is discovered by the guest as I/O errors on
`/var/lib/docker`, which can leave ext4 or a database inside a container (Postgres, MySQL)
corrupted. The daemon's disk guard (`daemon/src/disk.rs`) prevents that:

- A thread samples `statvfs` (`f_bavail × f_frsize`) of the filesystem holding `vm/` every 5 s,
  every second below the warning level. On macOS this excludes purgeable space, so it may read
  lower than Finder (the safe side). Levels in `config.json`: `disk_warn_free_gib` (10),
  `disk_stop_free_gib` (5; 0 turns the guard off), `disk_resume_free_gib` (stop + 1),
  `disk_restart_after_recovery` (false).
- **Low** (below warn): one desktop notification (`osascript` on macOS with the text passed as
  `argv`, never as script source; `notify-send` on Linux when installed; on its own thread,
  killed after 10 s), repeated at most every 30 min.
- **Critical** (below stop): every running container is stopped like `docker stop -t 30`, all at
  once (16 in parallel), then the guest runs `sync`. Each name is recorded in
  `run/disk-guard.json` (written atomically) *before* its stop, so a daemon restart still knows
  what to resume. The VM keeps running, so `docker ps`, `logs`, `inspect`, `rm`, `rmi`, `prune`
  and `volume rm` work (pruning frees host space: ext4 `discard` plus `fstrim`). The API proxy
  answers requests that grow the data disk with HTTP 507 and a Docker-style message: container
  create/start/restart/unpause, exec create/start, archive `PUT`, image pull/load/commit, build
  (including BuildKit's `/session` and `/grpc`), volume create, plugin pull. A container started
  behind the proxy's back (a restart policy, a raw stream) is stopped again on the next sample
  (≤ 1 s later, then its 30 s grace).
- **VM boot while critical**: refused with a clear error (and so is building the VM image), since
  dockerd would start `--restart always` containers on boot. `ccengine start --low-disk`
  (`{"op":"start_low_disk"}`) boots anyway for cleaning up; the guard stops those containers as
  above.
- **Recovery** (at or above resume; the gap to stop is the hysteresis): a notification; the
  containers stay stopped unless `disk_restart_after_recovery`. `ccengine resume-disk`
  (`{"op":"disk_resume"}`) restarts exactly the recorded set (refused while still critical; a
  container removed meanwhile is forgotten; one that fails to start, for example its host port is
  now taken, stays listed and the error names it).
- The daemon itself survives a full disk: log writes that fail are dropped (`eprintln!` would
  panic), state files are replaced atomically.
- Test hook: `CODECRAFT_ENGINE_TEST_FAKE_FREE_FILE=<file>` in the daemon's environment makes the
  guard read free bytes from that file (logged as TEST MODE, notifications marked "test"). Only
  the e2e test sets it. Never set it for a real engine: it turns off the real measurement.

### Sandbox policy

`network_egress: false` makes the VM offline: outbound TCP and UDP are refused by the daemon and
DNS only resolves the host names (image pulls fail too; pre-pull first). `host_loopback_access: false`
stops containers from reaching host services through `host.docker.internal`. Both are enforced on
the host side, where the guest cannot change them. Shares can be narrowed or made read-only.

### Migrating from OrbStack / Docker Desktop (`ccengine migrate`)

`vm/crates/cli/src/migrate/` (user docs: `vm/README.md`, "Move from OrbStack or Docker
Desktop"). Both engines are driven through the Docker Engine API only (`proto/src/http.rs`, now
with chunked request bodies); no files of the other engine are read, so the same code works for
OrbStack, Docker Desktop and any Docker socket.

- **Plan first** (`plan.rs`): `/info`, `/images/json`, `/containers/json?all=1`, `/volumes`,
  `/networks`, `/system/df?type=volume` from both sides, `inspect` of the selected images,
  networks and containers. The plan is the first JSON line (`event: plan`) and the dry-run
  output. A dry run builds its clients with `Api::read_only`, which refuses every method but
  `GET` before connecting (unit-tested, so running it against a real OrbStack is safe).
- **Consistency**: a volume mounted by a running/paused/restarting source container refuses the
  whole run (checked at plan time and again right before each copy). `--stop-source` stops those
  containers (`POST /stop?t=60`), never removes or restarts them.
- **Volume copy**: a helper container on each side (`dev.codecraft.migrate=1`, never started,
  network none, the volume at `/ccmigrate/v` with `NoCopy`, read-only on the source; the image's
  declared `VOLUME`s are covered with tmpfs so the helper creates no anonymous volumes);
  `GET /containers/{src}/archive?path=/ccmigrate/v` is streamed straight into
  `PUT /containers/{dst}/archive?path=/ccmigrate` in 256 KiB chunks (memory stays flat for any
  size; unit test with a 64 MiB body checks the producer never runs more than socket buffers
  ahead). The archive's top entry is the volume root, so its owner and mode (Postgres' 0700
  uid 999) are restored too. Helpers are removed afterwards (`v=0`) and leftovers of an
  interrupted run are removed at the start of the next.
- **Verification** (`tarscan.rs`): a streaming tar parser (ustar, GNU, PAX; bounded memory)
  computes an order-independent manifest while the bytes pass (XOR of per-entry SHA-256 over
  path, type, mode, uid, gid, mtime (not for directories), link target, device numbers, xattrs
  and content). After the copy the target volume is archived again and scanned; any difference
  fails the volume. Hard-linked groups may be stored in a different order on the other
  filesystem, so a second, looser digest (files and hard links alike, contents separately)
  accepts that case only.
- **Idempotent, resumable**: `<engine home>/migrate/<hash of source socket>.json` (atomic write
  after every step) records images (source → target id), networks, volumes (`created`, `done`,
  digest) and containers. A volume `created && !done` is removed and copied again; a volume the
  tool did not create is only replaced if it is empty and unused (`df` size 0, ref count 0),
  never otherwise.
- **Images**: `GET /images/get?names=<tags>` (or the id for untagged images a container uses)
  streamed into `POST /images/load`; errors in the load's JSON stream fail the image. Images whose
  architecture differs from the host's are skipped.
- **Containers** (`container.rs`): the create body is the source's `Config` + `HostConfig` +
  one endpoint per network (aliases without the old short id, static IPs). Changes: restart
  policy `no` (original in a label; dockerd starts `always`/`unless-stopped` containers when it
  boots, and a copy must never run next to its original), anonymous volumes mounted by name,
  `MaskedPaths`/`ReadonlyPaths` dropped (daemon defaults), non-runc runtimes and cgroup parents
  dropped with a warning, `container:<id>`/links/volumes-from rewritten to names and created in
  dependency order, binds outside the engine's shares reported. A container is not created when
  one of its volumes is not on the target (Docker would silently create an empty one).
- **Disk**: host free space on the engine's filesystem must stay ≥ 5 GiB + 1.1 × the copy, and
  the data disk must have 1.1 × the copy free.

Measured (2026-12-24, two scratch engines on the same M2 Max, 2 vCPU each): 0.8 GB (3 images,
4 volumes incl. a 200 MB random file and a 44 MB Postgres data dir, 2 networks, 4 containers) in
20 s; volumes 55–70 MB/s, image loads 25–35 MB/s. The migrated Postgres started with identical
data (row count and md5 of all rows), `docker compose up -d` adopted the migrated project (same
container id, redis data kept). A dry run against a real OrbStack (26 images, 33 containers,
72 volumes) planned 14.7 GB in ~1 s.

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
| `docker run --rm alpine true`, warm (2026-12-17, with `rcu_expedited`) | 0.24–0.32 s (before 0.40–0.45 s; OrbStack 0.22–0.27 s) | — |
| `docker run --rm -v $DIR:/w alpine sh -c '…2000 × echo x > /w/m/$i'` | 0.94–1.10 s (before 1.28–1.38 s; OrbStack 0.42–1.1 s) | OrbStack |
| 512 MB `dd … conv=fsync` + read back on a bind mount, whole `docker run` | 1.5–2.5 s (OrbStack 4.3–5.0 s) | — |
| VM memory after that 512 MB run, idle | footprint 680 MB → 159 MB, RSS 1.44 GB → 396 MB, 20–25 s after the run (before: stayed ~1.3 GB RSS / 700 MB footprint) | < 60 s |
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

## Shipped with the app

`cargo xtask bundle` (macOS) builds the engine's release programs (`ccengine`,
`codecraft-engined`, `codecraft-vmm`, the static guest agent) and lays them out with libkrun, the
CodeCraft kernel and their license texts in the running app's `Contents/Resources/engine/`
(`bin/`, `guest/`, `lib/`, `SOURCES.md`, `manifest.json` with every file's size and SHA-256 and an
`id` over all of them). The Mach-O files are signed when they are laid out, before the
manifest records them (the app's inside-out signing skips this folder, and its seal still covers
it): `codecraft-vmm` with `vm/hvf-entitlements.plist` (Hypervisor.framework), or, for ad-hoc
builds, `vm/hvf-entitlements-adhoc.plist`, which adds `disable-library-validation`. Without a Team
ID the hardened runtime refuses to load libkrun/libkrunfw ("mapping process and mapped file have
different Team IDs"); a Developer ID build shares one team and needs only the hypervisor
entitlement. libkrun and the kernel are staged
beforehand, once per version bump, in `vm/dist/lib` (git-ignored; `CODECRAFT_ENGINE_LIBS` points
elsewhere):

```sh
CODECRAFT_ENGINE_HOME=$PWD/vm/dist vm/scripts/build-libkrun.sh
CODECRAFT_ENGINE_HOME=$PWD/vm/dist DOCKER=<engine>/bin/docker DOCKER_HOST=unix://<engine>/docker.sock \
  vm/scripts/build-kernel.sh      # compiles the kernel on a running engine (~12–25 min)
```

`CODECRAFT_SKIP_ENGINE=1` bundles without it. In the IDE, Services › Docker shows **Install**
(no engine yet) or **Update** (the installed files differ from the app's) on the CodeCraft Engine
line (commands `docker.engine.install`, `docker.engine.restart`). Installing copies exactly the
manifest's files into `~/.codecraft/engine` (`codecraft_containers::bundle`): each is copied next
to its destination and compared byte for byte with the app's copy first, then swapped in with an
atomic rename, and a failure puts the replaced files back. `vm/` (images, containers, volumes),
`config.json`, logs and the `docker` CLI are never touched. A running engine keeps running on the
files it has open; the panel then offers **Restart to Update** (a clean shutdown, so containers
stop as with `ccengine shutdown`, then a start). What was installed is recorded in
`~/.codecraft/engine/.bundle.json`.

## 5. Contract with the IDE

- **Engine home**: `~/.codecraft/engine` (override: `CODECRAFT_ENGINE_HOME`). Layout in
  `vm/crates/proto/src/paths.rs`.
- **Docker API**: `DOCKER_HOST=unix://$HOME/.codecraft/engine/docker.sock`. Standard Docker Engine
  API (dockerd 29.10, API 1.57, min 1.40); everything passes through untouched, including
  hijacked attach/exec streams and half-close. The first request after the VM stopped waits for
  the boot (~1 s; up to ~60 s on the very first start while the image is built): use a generous
  timeout for the first call, or call `start` first. If the VM cannot start, the socket answers
  `HTTP 503` with a Docker-style JSON body `{"message": "CodeCraft engine: …"}`. A container
  start whose published host port is taken on the host answers `HTTP 500` `{"message": "… Bind
  for 127.0.0.1:8080 failed: port is already allocated …"}`, as Docker does; a container stopped
  by the port watcher for the same reason is named in `status.last_error`.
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
  `last_error`, disk guard: `disk_free_bytes` (null if unknown), `disk_guard`
  (`ok|low|critical`), `disk_stopped_containers[]` (names), `disk_warn_free_bytes`,
  `disk_stop_free_bytes`, `disk_resume_free_bytes` (0 when the guard is off),
  `disk_guard_message`. Fields are only ever added. Disk guard ops: `{"op":"disk_resume"}`
  (restart the containers it stopped; answers a `Status`) and `{"op":"start_low_disk"}`. While the
  guard is critical, data-growing Docker requests answer `HTTP 507` `{"message": "CodeCraft
  engine: only 4.2 GiB free on disk …"}`, and a VM boot fails with a message.
- **Migration**: `ccengine migrate --from <context|socket> [--dry-run] --json` prints JSON lines
  on stdout (human text on stderr): first `{"event":"plan","items":[{"kind","name","action":
  "copy|create|skip|blocked","reason"?,"size_bytes"?,"project"?}],"estimated_bytes",
  "host_free_bytes","guest_free_bytes","ok","refusal"?,"to_stop":[…]}`, then
  `{"event":"item","kind","name","status":"start|done|skipped|failed","message"?,"bytes"?}`,
  `{"event":"progress","kind","name","bytes","total_bytes","rate_bytes_per_sec"}` (~1/s),
  `{"event":"warning"|"error","message","kind"?,"name"?}` and last
  `{"event":"done","ok","done","skipped","failed","bytes","secs","stopped_source_containers"}`.
  Exit 0 = everything planned done or skipped (dry run: plan acceptable), 1 = refused or some
  item failed, 2 = usage. It starts the engine itself. `--restore-restart-policies` ends with
  `{"event":"done","ok":true,"restored":N}`.
- **Is it installed?** `~/.codecraft/engine/bin/ccengine` exists; `ccengine doctor` prints a
  checklist (non-zero exit if something is missing).
- **CLI tools**: `~/.codecraft/engine/bin/docker`, `bin/docker-compose` (standalone), plugins in
  `~/.codecraft/engine/cli-plugins/` (`docker compose` needs that directory in
  `cliPluginsExtraDirs`, added by `ccengine install-cli --register-plugins` on request).
- **Logs**: `~/.codecraft/engine/logs/{daemon,console,provision,vmm}.log` (`console` = agent +
  dockerd).
- **Monitor**: Code Craft Containers (`apps/codecraft-containers`, `docs/containers-monitor.md`)
  reads `status` over the control socket every 5 s (this never boots the VM), uses `docker.sock`
  only while `state` is `running`, holds its events stream only while containers run (so it does
  not defeat the idle stop), shows the disk-guard fields and sends `disk_resume` /
  `start_low_disk`.
- **Agents/sandboxes**: an IDE-driven agent sandbox can use the same engine with
  `network_egress: false`, narrowed `shares` and read-only mounts, or run its own engine home
  (`CODECRAFT_ENGINE_HOME`) with its own VM.

## 6. Linux and Windows

Which hosts can run the VM is one function, `proto::host::check()`: macOS needs Apple silicon;
Linux needs `/dev/kvm` to open read-write (a missing device or a missing `kvm` group membership
gets a message saying what to do); anything else gets "not supported yet". The daemon calls it
before every VM start, `ccengine doctor` shows it.

**Linux** (same design, KVM instead of HVF): the whole workspace builds and its unit tests pass on
Linux (run in an aarch64 Alpine container, 2026-12-19; `cargo clippy --target
aarch64-unknown-linux-musl --all-targets` is clean on macOS too). Paths, shares (`$HOME`, `/tmp`)
and library names (`libkrun.so.1`, `libkrunfw.so.5`) are handled. That container run found two
Linux-only problems, both fixed: as root the default config was invalid (`$HOME` = `/root`, which
the guest needs; a reserved home is no longer shared by default), and a statically linked
`codecraft-vmm` (musl's default) cannot `dlopen` libkrun (it now says so, and `install.sh` links
the host binaries dynamically on musl hosts). `build-libkrun.sh` links the distribution's
`libkrun.so.1`/`libkrunfw.so.5` into `lib/` (or from `LIBKRUN_LIB_DIR`) and warns when
`/dev/kvm` is not usable. Still not booted on a real KVM host (no Linux machine with KVM here:
Apple silicon has no nested virtualization for OrbStack's VM): first boot, virtio-fs ownership
with a non-root host user, and x86_64 (the minirootfs checksum is pinned, the guest builds for
`x86_64-unknown-linux-musl`) need that test. A "native" mode (dockerd directly on the host, no
VM) would be cheaper on Linux but loses the isolation the sandbox use-case wants.

**Windows**: all binaries build for `x86_64-pc-windows-msvc` (`cargo clippy --target
x86_64-pc-windows-msvc --all-targets` is clean): the unix-socket daemon and CLI are compiled only
on Unix (`app.rs`), and on Windows `ccengine` and `codecraft-engined` print that the host is not
supported yet and exit 1; `codecraft-vmm --check` reports no backend. Plan, in order of cost:
1. **WSL2 host** (most practical): run the Linux build of `codecraft-engined` inside a small WSL2
   distribution (WSL2 is itself a Hyper-V VM with a real Linux kernel, so dockerd can run there
   directly, no libkrun), and have the Windows `ccengine` start it (`wsl.exe -d codecraft --exec
   …`) and expose the Docker API as the named pipe `//./pipe/codecraft_engine` (Docker CLI and
   the IDE accept `npipe://`), relaying to the daemon's unix socket over `wsl.exe`/AF_UNIX
   (Windows supports AF_UNIX sockets since 1803, so the relay is a small splice). Shares: WSL2
   mounts `C:\` at `/mnt/c` (9p; slow for small files, the same trade-off Docker Desktop's WSL2
   backend makes).
2. **Hyper-V/WHPX backend** for the same `VmSpec`: the Host Compute Service (HCS) creates a
   utility VM with Hyper-V sockets (`AF_HYPERV`, the vsock equivalent: the guest agent needs only
   a different address family) and Plan 9 or virtio-fs shares; libkrun has no Windows port, so this
   is a new `Hypervisor` implementation plus named-pipe servers in the daemon. The guest side
   (agent, system image, wire protocol) is reused unchanged.

## 7. Known gaps

- `ccengine migrate`: xattrs other than `security.capability` are lost (Docker's archive API
  does not carry them), sparse files become full-size, only `local` volumes and bridge networks;
  items are copied one at a time (images ~30 MB/s, volumes ~60 MB/s here; parallel copies would
  help multi-GB migrations); amd64-only images are skipped.
- IPv6 egress (the uplink is IPv4 only; IPv6 *inside* the VM works: `docker network create
  --ipv6`). ICMP egress (`ping` to the internet fails at once). UDP egress works per flow through
  a connected host socket, so replies from other addresses than the destination (STUN hole
  punching, some P2P) are not delivered.
- Small-file I/O on bind mounts is still 2–3× slower than OrbStack (see File sharing): libkrun's
  virtio-fs answers every request synchronously on one thread per share, and waking an idle vCPU
  costs a host thread wakeup. The FLUSH round trip is gone (patch); halt polling helps but costs
  idle CPU unless made adaptive; async RELEASE and more requests in flight need deeper libkrun
  changes. Our patches are worth offering upstream.
- The port check covers starts through the API; a container started by a restart policy at VM
  boot whose host port is taken is stopped after the fact (`status.last_error` says why).
- Pausing the VM during host sleep; clock resync after long sleeps (libkrun's guest clock
  continues; not yet tested across sleep).
- Rosetta/amd64 images (only arm64 images run on Apple silicon; no binfmt emulation bundled).
- `ccengine shell` window-resize is polled (500 ms), not signal-driven.
- `docker cp`/`build` contexts stream through the proxy at vsock speed (fine for typical sizes;
  not benchmarked for multi-GB contexts).
- The keychain credential helper installed by `install-cli` is a new binary: macOS asks once for
  keychain access to credentials saved by OrbStack's/Docker's helper (a pull through it blocks
  until that dialog is answered).
- No built-in Kubernetes (kind works with our kernel, see "Guest kernel"); no Linux "machines".
  (The GUI is Code Craft Containers, `docs/containers-monitor.md`.)
- gluetun, kind and other iptables/policy-routing workloads need `vm/scripts/build-kernel.sh`;
  the stock libkrunfw kernel cannot run them. Not tested: OpenVPN in gluetun (same TUN + UDP
  path as WireGuard), multi-node kind.
- Proxies (`HTTP_PROXY`) of the host are not applied to the guest (corporate proxy setups).
- Signing/notarization of `codecraft-vmm` for distribution (ad-hoc signing works locally).
- Disk guard: it watches the host filesystem, not the guest's ext4 (a full `data.img`, at
  `data_disk_gib`, is still a plain ENOSPC inside the VM). A stop that takes longer than the
  1 s sample cannot outrun a write burst that fills the last 5 GiB faster. The system disk
  (`system.img`, rewritten only on provisioning) is not guarded separately. An idle VM in the
  critical state still idle-stops after `idle_timeout_secs`; the next Docker request then gets the
  low-disk boot error.
