//! Building `system.img`: the VM's root filesystem (Alpine Linux + dockerd + containerd + runc +
//! nftables), made reproducibly from the official Alpine minirootfs.
//!
//! 1. Download the pinned minirootfs tarball (checksum verified) into `cache/`.
//! 2. Extract it into `vm/stage/`.
//! 3. Boot a throwaway VM with `stage/` as its root (virtio-fs) and TSI networking, running
//!    `provision.sh`: it formats `system.img` (attached as `/dev/vda`) as ext4 and installs the
//!    packages into it with `apk --root`.
//! 4. Write `vm/system.version`, delete `stage/`.
//!
//! The data disk is separate, so re-provisioning (an engine upgrade bumping
//! `SYSTEM_IMAGE_VERSION`) keeps images, containers and volumes.

use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process::Command;
use std::time::Instant;

use codecraft_engine_proto::boot::SYSTEM_IMAGE_VERSION;
use codecraft_engine_proto::paths::EnginePaths;
use codecraft_vmm::{Disk, Exec, Network, Root, VmSpec};
use sha2::{Digest, Sha256};

use crate::log;

/// Alpine release the system image is built from.
pub const ALPINE_BRANCH: &str = "v3.25";
pub const ALPINE_VERSION: &str = "3.25.1";

/// Packages of the system image.
pub const PACKAGES: &[&str] = &[
    "alpine-baselayout",
    "busybox",
    "busybox-binsh",
    "apk-tools",
    "alpine-keys",
    "ca-certificates",
    "docker-engine",
    "containerd",
    "runc",
    "nftables",
    "iptables",
    "e2fsprogs",
];

/// System image size (sparse; ~200 MB used).
pub const SYSTEM_IMG_BYTES: u64 = 2 << 30;

/// The guest architecture matching this host.
pub fn guest_arch() -> &'static str {
    if cfg!(target_arch = "x86_64") { "x86_64" } else { "aarch64" }
}

/// Download URL and SHA-256 of the minirootfs for `arch`.
pub fn minirootfs(arch: &str) -> Option<(String, &'static str)> {
    let sha = match arch {
        "aarch64" => "ec3045bc27d4fdb0a6f4405f7f8a71058477832225c03f853f062e949d442964",
        "x86_64" => "b1382140c8e6c1b83d2aa7a1e2f1ea96d049110e9e75f79ea64af63ec0fa5a53",
        _ => return None,
    };
    Some((
        format!(
            "https://dl-cdn.alpinelinux.org/alpine/{ALPINE_BRANCH}/releases/{arch}/alpine-minirootfs-{ALPINE_VERSION}-{arch}.tar.gz"
        ),
        sha,
    ))
}

/// First usable nameserver of a resolv.conf (for the provisioning VM, whose sockets are the
/// host's through TSI), else a public resolver.
pub fn host_nameserver(resolv_conf: &str) -> String {
    resolv_conf
        .lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .map(str::trim)
        .find(|ip| ip.parse::<std::net::Ipv4Addr>().is_ok_and(|a| !a.is_loopback()))
        .map(str::to_string)
        .unwrap_or_else(|| "1.1.1.1".to_string())
}

/// The script run inside the provisioning VM.
pub fn provision_script() -> String {
    let packages = PACKAGES.join(" ");
    format!(
        r#"#!/bin/sh
set -eu
echo "codecraft: provisioning system image {SYSTEM_IMAGE_VERSION} (Alpine {ALPINE_VERSION})"
apk add --no-cache --quiet e2fsprogs
mkfs.ext4 -q -F -L ccsys /dev/vda
mount -t ext4 /dev/vda /mnt
mkdir -p /mnt/etc/apk /mnt/opt/codecraft /mnt/data
cp -a /etc/apk/keys /mnt/etc/apk/
cp /etc/apk/repositories /mnt/etc/apk/
apk --root /mnt --initdb --no-cache --quiet add {packages}
cat > /mnt/sbin/codecraft-boot <<'BOOT'
#!/bin/sh
# Mount the engine's guest directory (agent binary + boot.json) and hand over to the agent.
mount -t virtiofs -o ro ccguest /opt/codecraft || exit 120
exec /opt/codecraft/codecraft-guest init
BOOT
chmod 755 /mnt/sbin/codecraft-boot
echo "{SYSTEM_IMAGE_VERSION}" > /mnt/etc/codecraft-system
du -sh /mnt | sed 's/^/codecraft: system image size /'
sync
umount /mnt
echo PROVISION-OK
"#
    )
}

/// Whether `system.img` must be (re)built.
pub fn needs_provisioning(paths: &EnginePaths) -> bool {
    let stamp = fs::read_to_string(paths.system_stamp()).unwrap_or_default();
    !paths.system_img().exists() || stamp.trim() != SYSTEM_IMAGE_VERSION.to_string()
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut f = fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(buf.get(..n).unwrap_or_default());
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn run(cmd: &mut Command, what: &str) -> Result<(), String> {
    let out = cmd.output().map_err(|e| format!("{what}: cannot run: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("{what} failed ({}): {}", out.status, String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Downloads (or reuses) the minirootfs tarball; returns its path.
fn fetch_rootfs(paths: &EnginePaths) -> Result<std::path::PathBuf, String> {
    let arch = guest_arch();
    let (url, sha) = minirootfs(arch).ok_or_else(|| format!("no rootfs for {arch}"))?;
    let name = url.rsplit('/').next().unwrap_or("rootfs.tar.gz");
    fs::create_dir_all(paths.cache_dir()).map_err(|e| e.to_string())?;
    let tarball = paths.cache_dir().join(name);
    if tarball.exists() && sha256_file(&tarball).map_err(|e| e.to_string())? == sha {
        return Ok(tarball);
    }
    log!("downloading {url}");
    let partial = tarball.with_extension("partial");
    run(Command::new("curl").args(["-fsSL", "--retry", "3", "-o"]).arg(&partial).arg(&url), "download")?;
    let got = sha256_file(&partial).map_err(|e| e.to_string())?;
    if got != sha {
        let _ = fs::remove_file(&partial);
        return Err(format!("checksum mismatch for {name}: got {got}, want {sha}"));
    }
    fs::rename(&partial, &tarball).map_err(|e| e.to_string())?;
    Ok(tarball)
}

/// The provisioning VM.
pub fn provision_spec(paths: &EnginePaths, cpus: u8) -> VmSpec {
    VmSpec {
        cpus: cpus.clamp(1, 4),
        memory_mib: 1024,
        root: Root::Dir { path: paths.stage_dir() },
        disks: vec![Disk { id: "system".into(), path: paths.system_img(), read_only: false }],
        shares: vec![],
        vsock_ports: vec![],
        network: Network::Tsi,
        exec: Exec {
            path: "/provision.sh".into(),
            args: vec![],
            env: vec!["PATH=/usr/sbin:/usr/bin:/sbin:/bin".into(), "HOME=/root".into()],
            workdir: None,
        },
        console_log: Some(paths.provision_log()),
        free_page_reporting: false,
        log_level: 1,
    }
}

/// Builds `system.img`. Takes ~15-60 s depending on the network.
pub fn provision(
    paths: &EnginePaths,
    cpus: u8,
    launch: impl Fn(&VmSpec, &Path) -> io::Result<std::process::Child>,
) -> Result<(), String> {
    let started = Instant::now();
    let tarball = fetch_rootfs(paths)?;
    let stage = paths.stage_dir();
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
    run(Command::new("tar").arg("-xzf").arg(&tarball).arg("-C").arg(&stage), "extract rootfs")?;
    let resolv = fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    fs::write(stage.join("etc/resolv.conf"), format!("nameserver {}\n", host_nameserver(&resolv)))
        .map_err(|e| e.to_string())?;
    let script = stage.join("provision.sh");
    fs::write(&script, provision_script()).map_err(|e| e.to_string())?;
    set_mode(&script, 0o755)?;

    let img = paths.system_img();
    let tmp_img = img.with_extension("img.new");
    let _ = fs::remove_file(&tmp_img);
    fs::File::create(&tmp_img)
        .and_then(|f| f.set_len(SYSTEM_IMG_BYTES))
        .map_err(|e| format!("cannot create {}: {e}", tmp_img.display()))?;
    let _ = fs::create_dir_all(paths.logs_dir());
    let _ = fs::remove_file(paths.provision_log());

    let mut spec = provision_spec(paths, cpus);
    if let Some(d) = spec.disks.first_mut() {
        d.path = tmp_img.clone();
    }
    let spec_path = paths.run_dir().join("provision.json");
    let mut child = launch(&spec, &spec_path).map_err(|e| format!("cannot start the provisioning VM: {e}"))?;
    let status = child.wait().map_err(|e| e.to_string())?;
    let log = fs::read_to_string(paths.provision_log()).unwrap_or_default();
    let _ = fs::remove_dir_all(&stage);
    if !status.success() || !log.contains("PROVISION-OK") {
        let _ = fs::remove_file(&tmp_img);
        let tail: Vec<&str> = log.lines().rev().take(15).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        return Err(format!("provisioning failed ({status}); log tail:\n{}", tail.join("\n")));
    }
    fs::rename(&tmp_img, &img).map_err(|e| e.to_string())?;
    fs::write(paths.system_stamp(), format!("{SYSTEM_IMAGE_VERSION}\n")).map_err(|e| e.to_string())?;
    log!("system image ready in {:.1} s", started.elapsed().as_secs_f32());
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rootfs_is_pinned_per_arch() {
        let (url, sha) = minirootfs("aarch64").unwrap();
        assert!(url.ends_with("alpine-minirootfs-3.25.1-aarch64.tar.gz"));
        assert_eq!(sha.len(), 64);
        assert!(minirootfs("x86_64").is_some());
        assert!(minirootfs("riscv64").is_none());
    }

    #[test]
    fn nameserver_selection() {
        assert_eq!(host_nameserver("# x\nnameserver 192.168.1.1\nnameserver 8.8.8.8\n"), "192.168.1.1");
        assert_eq!(host_nameserver("nameserver 127.0.0.53\nnameserver 9.9.9.9"), "9.9.9.9");
        assert_eq!(host_nameserver("nameserver fe80::1%en0\n"), "1.1.1.1");
        assert_eq!(host_nameserver(""), "1.1.1.1");
    }

    #[test]
    fn script_installs_the_engine_packages_and_boot_hook() {
        let s = provision_script();
        assert!(s.contains("apk --root /mnt --initdb"));
        for p in PACKAGES {
            assert!(s.contains(p));
        }
        assert!(s.contains("exec /opt/codecraft/codecraft-guest init"));
        assert!(s.trim_end().ends_with("echo PROVISION-OK"));
    }

    #[test]
    fn provisioning_is_needed_until_stamped() {
        let dir = std::env::temp_dir().join(format!("cc-prov-{}", std::process::id()));
        let paths = EnginePaths::new(&dir);
        assert!(needs_provisioning(&paths));
        fs::create_dir_all(paths.vm_dir()).unwrap();
        fs::write(paths.system_img(), b"").unwrap();
        assert!(needs_provisioning(&paths));
        fs::write(paths.system_stamp(), format!("{SYSTEM_IMAGE_VERSION}\n")).unwrap();
        assert!(!needs_provisioning(&paths));
        fs::write(paths.system_stamp(), "0\n").unwrap();
        assert!(needs_provisioning(&paths));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn sha256_of_a_file() {
        let p = std::env::temp_dir().join(format!("cc-sha-{}", std::process::id()));
        fs::write(&p, b"abc").unwrap();
        assert_eq!(sha256_file(&p).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let _ = fs::remove_file(p);
    }
}
