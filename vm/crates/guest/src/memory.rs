//! Giving guest memory back to the host.
//!
//! The VMM returns free guest pages to the host in 2 MiB blocks (virtio-balloon free page
//! reporting), but Linux keeps every file it read or wrote in the page cache until memory gets
//! tight, which in a 4 GiB VM on a 32 GB Mac is never. After a container wrote and read a 512 MB
//! file the VM process kept ~1.3 GB. Those cached pages are duplicates: `data.img` and the
//! virtio-fs files are cached by the host too, so a re-read after a drop is a cheap host-cache
//! hit, not a disk read.
//!
//! So the agent samples CPU, block I/O and memory every [`SAMPLE_SECS`] seconds and, once the VM
//! has been quiet for [`IDLE_SAMPLES`] samples in a row, drops the clean page cache and the
//! dentry/inode caches and compacts memory so the freed pages form whole 2 MiB blocks the VMM
//! can return. A busy VM (a build, a database under load) keeps its cache. This module holds the
//! pure policy; `setup::housekeeping_forever` reads `/proc` and carries out its decisions.

/// Seconds between samples.
pub const SAMPLE_SECS: u64 = 5;
/// Quiet samples in a row before the caches are dropped (15 s).
pub const IDLE_SAMPLES: u32 = 3;
/// Below this share of CPU time (all vCPUs together) the VM counts as quiet.
const IDLE_CPU_FRACTION: f64 = 0.10;
/// Below this much block I/O per sample (pages in + out, KiB) the VM counts as quiet.
const IDLE_IO_KIB: u64 = 8 * 1024;
/// Below this many context switches per sample the VM counts as quiet. Waiting on virtio-fs
/// (bind mounts) looks idle to the CPU counters and is not block I/O, but every request is a
/// sleep and a wakeup: an idle VM does ~300 per 5 s, a `dd` to a bind mount ~15 000.
const IDLE_CTXT: u64 = 5_000;
/// An idle drop needs at least this much droppable cache above what the last drop left behind
/// (mapped program text and such stay in the cache), so an idle VM is not dropped again and
/// again (KiB).
const MIN_RECLAIM_KIB: u64 = 64 * 1024;
/// A cache above a quarter of RAM is dropped even while busy, at most once per this many samples
/// (60 s), so a long build or pull does not thrash.
const OVERSIZED_EVERY: u32 = 12;

/// One reading of `/proc/stat`, `/proc/vmstat` and `/proc/meminfo`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sample {
    /// All CPU time, in clock ticks, summed over CPUs.
    pub cpu_total: u64,
    /// Idle + iowait ticks.
    pub cpu_idle: u64,
    /// KiB paged in and out since boot (`pgpgin` + `pgpgout`).
    pub io_kib: u64,
    /// Context switches since boot.
    pub ctxt: u64,
    pub mem_total_kib: u64,
    /// Page cache that a drop can free: `Cached` + `Buffers` − `Shmem` (tmpfs and shared memory
    /// live in `Cached` but cannot be dropped) + `SReclaimable` (dentries, inodes).
    pub reclaimable_kib: u64,
    /// `Cached` as reported (for the "cache above a quarter of RAM" rule).
    pub cached_kib: u64,
}

fn kib(meminfo: &str, key: &str) -> Option<u64> {
    meminfo.lines().find_map(|l| l.strip_prefix(key)?.trim().trim_end_matches("kB").trim().parse().ok())
}

impl Sample {
    /// Parses the three files; missing fields read as 0.
    pub fn parse(stat: &str, vmstat: &str, meminfo: &str) -> Self {
        let mut s = Self::default();
        if let Some(cpu) = stat.lines().find(|l| l.starts_with("cpu ")) {
            // user nice system idle iowait irq softirq steal (guest time is already in user).
            let fields: Vec<u64> = cpu.split_whitespace().skip(1).take(8).filter_map(|v| v.parse().ok()).collect();
            s.cpu_total = fields.iter().fold(0u64, |a, v| a.saturating_add(*v));
            s.cpu_idle = fields.get(3).copied().unwrap_or(0).saturating_add(fields.get(4).copied().unwrap_or(0));
        }
        s.ctxt = stat.lines().find_map(|l| l.strip_prefix("ctxt ").and_then(|v| v.trim().parse().ok())).unwrap_or(0);
        let vm = |key: &str| -> u64 {
            vmstat
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(' ')?;
                    if k == key { v.trim().parse().ok() } else { None }
                })
                .unwrap_or(0)
        };
        s.io_kib = vm("pgpgin").saturating_add(vm("pgpgout"));
        let m = |key: &str| kib(meminfo, key).unwrap_or(0);
        s.mem_total_kib = m("MemTotal:");
        s.cached_kib = m("Cached:");
        s.reclaimable_kib =
            m("Cached:").saturating_add(m("Buffers:")).saturating_sub(m("Shmem:")).saturating_add(m("SReclaimable:"));
        s
    }

    /// Whether the interval from `prev` to `self` was quiet.
    pub fn quiet_since(&self, prev: &Sample) -> bool {
        let total = self.cpu_total.saturating_sub(prev.cpu_total);
        let idle = self.cpu_idle.saturating_sub(prev.cpu_idle);
        let busy = total.saturating_sub(idle);
        let cpu_quiet = total == 0 || (busy as f64) < (total as f64) * IDLE_CPU_FRACTION;
        let io = self.io_kib.saturating_sub(prev.io_kib);
        let switches = self.ctxt.saturating_sub(prev.ctxt);
        cpu_quiet && io < IDLE_IO_KIB && switches < IDLE_CTXT
    }
}

/// What the agent should do after a sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// `sync`, drop clean page cache + dentries/inodes, compact memory.
    DropCaches,
}

/// The idle-reclaim state machine.
#[derive(Debug, Default)]
pub struct Reclaimer {
    prev: Option<Sample>,
    quiet: u32,
    since_drop: u32,
    /// Droppable cache right after the last drop.
    floor_kib: u64,
    just_dropped: bool,
}

impl Reclaimer {
    pub fn step(&mut self, now: Sample) -> Action {
        let Some(prev) = self.prev.replace(now) else { return Action::Nothing };
        self.since_drop = self.since_drop.saturating_add(1);
        if std::mem::take(&mut self.just_dropped) {
            self.floor_kib = now.reclaimable_kib;
        }
        if now.quiet_since(&prev) {
            self.quiet = self.quiet.saturating_add(1);
        } else {
            self.quiet = 0;
        }
        let quarter = now.mem_total_kib / 4;
        // A cache grown past a quarter of RAM goes even while busy (image pulls, builds).
        let oversized = now.mem_total_kib > 0 && now.cached_kib > quarter && self.since_drop >= OVERSIZED_EVERY;
        if oversized
            || (self.quiet >= IDLE_SAMPLES && now.reclaimable_kib >= self.floor_kib.saturating_add(MIN_RECLAIM_KIB))
        {
            // Wait for another quiet stretch before the next drop.
            self.quiet = 0;
            self.since_drop = 0;
            self.just_dropped = true;
            return Action::DropCaches;
        }
        Action::Nothing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAT: &str = "cpu  100 0 50 1000 20 0 5 0 0 0\ncpu0 1 2 3 4 5 6 7 8 9 10\nintr 1\nctxt 4242\n";
    const VMSTAT: &str = "nr_free_pages 100\npgpgin 2048\npgpgout 1024\npgpgoutx 9\n";
    const MEMINFO: &str = "MemTotal:        4000000 kB\nMemFree:  10 kB\nBuffers:            5000 kB\n\
        Cached:           700000 kB\nShmem:             20000 kB\nSReclaimable:      30000 kB\n";

    fn sample(cpu_busy: u64, cpu_idle: u64, io_kib: u64, reclaimable_kib: u64) -> Sample {
        Sample {
            cpu_total: cpu_busy + cpu_idle,
            cpu_idle,
            io_kib,
            ctxt: 0,
            mem_total_kib: 4_000_000,
            reclaimable_kib,
            cached_kib: reclaimable_kib,
        }
    }

    #[test]
    fn parses_proc_files() {
        let s = Sample::parse(STAT, VMSTAT, MEMINFO);
        assert_eq!(s.cpu_total, 1175);
        assert_eq!(s.cpu_idle, 1020);
        assert_eq!(s.io_kib, 3072);
        assert_eq!(s.ctxt, 4242);
        assert_eq!(s.mem_total_kib, 4_000_000);
        assert_eq!(s.cached_kib, 700_000);
        assert_eq!(s.reclaimable_kib, 700_000 + 5000 - 20_000 + 30_000);
    }

    #[test]
    fn garbage_parses_to_zero_and_never_panics() {
        let s = Sample::parse("cpu x y", "pgpgin", "Cached: lots");
        assert_eq!(s, Sample::default());
        let mut r = Reclaimer::default();
        for _ in 0..10 {
            assert_eq!(r.step(s), Action::Nothing);
        }
    }

    #[test]
    fn drops_after_a_quiet_stretch_then_waits_for_the_next() {
        let mut r = Reclaimer::default();
        // 50 % CPU: busy, nothing happens.
        for i in 0..5 {
            assert_eq!(r.step(sample(i * 400, i * 400, 0, 900_000)), Action::Nothing);
        }
        // Quiet from here on; it takes IDLE_SAMPLES quiet intervals.
        let quiet = |i: u64| sample(1600 + i, 1600 + i * 400, i * 100, 900_000);
        assert_eq!(r.step(quiet(1)), Action::Nothing);
        assert_eq!(r.step(quiet(2)), Action::Nothing);
        assert_eq!(r.step(quiet(3)), Action::DropCaches);
        // What the drop left behind (100 MB) is the new floor: an idle VM is not dropped again
        // until 64 MiB more cache builds up.
        let after = |i: u64, cache: u64| sample(1600 + i, 1600 + i * 400, i * 100, cache);
        for i in 4..10 {
            assert_eq!(r.step(after(i, 100_000)), Action::Nothing, "sample {i}");
        }
        assert_eq!(r.step(after(10, 200_000)), Action::DropCaches);
    }

    #[test]
    fn io_or_cpu_activity_resets_the_quiet_stretch() {
        let mut r = Reclaimer::default();
        assert_eq!(r.step(sample(0, 0, 0, 900_000)), Action::Nothing);
        assert_eq!(r.step(sample(1, 400, 0, 900_000)), Action::Nothing);
        assert_eq!(r.step(sample(2, 800, 0, 900_000)), Action::Nothing);
        // 64 MiB of I/O in this interval: not quiet.
        assert_eq!(r.step(sample(3, 1200, 65_536, 900_000)), Action::Nothing);
        assert_eq!(r.step(sample(4, 1600, 65_536, 900_000)), Action::Nothing);
        assert_eq!(r.step(sample(5, 2000, 65_536, 900_000)), Action::Nothing);
        // 20 % CPU: not quiet.
        assert_eq!(r.step(sample(105, 2400, 65_536, 900_000)), Action::Nothing);
        assert_eq!(r.step(sample(106, 2800, 65_536, 900_000)), Action::Nothing);
        assert_eq!(r.step(sample(107, 3200, 65_536, 900_000)), Action::Nothing);
        assert_eq!(r.step(sample(108, 3600, 65_536, 900_000)), Action::DropCaches);
    }

    #[test]
    fn waiting_on_a_bind_mount_is_not_idle() {
        // CPU idle and no block I/O, but thousands of wakeups: a virtio-fs workload.
        let mut r = Reclaimer::default();
        for i in 0..10u64 {
            let s = Sample { ctxt: i * 15_000, ..sample(i, i * 400, 0, 900_000) };
            assert_eq!(r.step(s), Action::Nothing, "sample {i}");
        }
    }

    #[test]
    fn small_caches_are_left_alone_but_huge_ones_go_even_when_busy() {
        let mut r = Reclaimer::default();
        for i in 0..10 {
            assert_eq!(r.step(sample(i, i * 400, 0, 10_000)), Action::Nothing, "sample {i}");
        }
        // Busy all along with a cache above a quarter of RAM: one drop a minute.
        let mut r = Reclaimer::default();
        let drops: Vec<u64> =
            (0..30u64).filter(|i| r.step(sample(i * 400, i * 400, i << 20, 1_500_000)) == Action::DropCaches).collect();
        assert_eq!(drops, vec![12, 24]);
    }
}
