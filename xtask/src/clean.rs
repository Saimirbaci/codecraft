//! `cargo xtask clean-target [<target dir>] [--dry-run] [--keep-hours N] [--max-age-days N]
//! [--lockfile <Cargo.lock> | --no-lockfile]`: prune stale build output from a cargo target dir
//! without throwing away what the current build still uses (unlike `cargo clean`).
//!
//! Cargo keeps one directory per compilation unit, named by a hash of everything that went into
//! it (dependency versions, features, profile, compiler). When any of that changes, a new
//! directory appears and the old one stays forever. A unit is
//! `<profile>/build/<package>/<hash>/` (cargo's new build-dir layout: `fingerprint/`, `out/`, ...)
//! or `<profile>/.fingerprint/<package>-<hash>/` plus `deps/*-<hash>*` and `build/<package>-<hash>/`
//! (the classic layout). Its fingerprint JSON says what the unit is.
//!
//! What goes, never touching anything built in the last `--keep-hours` (default 24, so a
//! running build and alternating `cargo test -p A` / `-p B` runs are safe):
//! * a unit superseded by a newer build of the same thing (same package, target, profile,
//!   features, source path; only the hash changed, i.e. its dependencies or compiler did);
//! * an older variant (other source path, i.e. another version of the package) not built for
//!   `--max-age-days` (default 14), when a newer one exists;
//! * a unit of a package no longer in `Cargo.lock`, not built for `--max-age-days`;
//! * a unit directory without a fingerprint (an interrupted build);
//! * older `incremental/<crate>-<hash>` caches (the newest per crate stays).
//!
//! Everything else is left alone: uplifted binaries, `examples/`, `doc/`, `tmp/`, other folders.
//! Deleting a unit cargo still wanted only costs a rebuild of that unit.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::Value;

const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;

#[derive(Debug, Clone)]
pub struct Options {
    pub target: PathBuf,
    pub dry_run: bool,
    /// Units built more recently than this are never removed.
    pub keep_recent: Duration,
    /// Older variants and packages gone from the lockfile are removed after this long.
    pub max_age: Duration,
    /// Package names in the lockfile, when there is one.
    pub lockfile: Option<PathBuf>,
}

impl Options {
    pub fn parse(root: &Path, args: &[String]) -> Result<Self, String> {
        let mut target: Option<PathBuf> = None;
        let mut dry_run = false;
        let mut keep_hours: u64 = 24;
        let mut max_days: u64 = 14;
        let mut lockfile: Option<PathBuf> = None;
        let mut no_lockfile = false;
        let mut it = args.iter();
        let number = |v: Option<&String>, flag: &str| -> Result<u64, String> {
            v.ok_or(format!("{flag} needs a number"))?.parse::<u64>().map_err(|_| format!("{flag} needs a number"))
        };
        while let Some(a) = it.next() {
            match a.as_str() {
                "--dry-run" | "-n" => dry_run = true,
                "--keep-hours" => keep_hours = number(it.next(), a)?,
                "--max-age-days" => max_days = number(it.next(), a)?,
                "--lockfile" => lockfile = Some(PathBuf::from(it.next().ok_or("--lockfile needs a path")?)),
                "--no-lockfile" => no_lockfile = true,
                s if s.starts_with('-') => return Err(format!("unknown option {s}")),
                s if target.is_none() => target = Some(PathBuf::from(s)),
                s => return Err(format!("unexpected argument {s}")),
            }
        }
        let target = target.unwrap_or_else(|| root.join("target"));
        if lockfile.is_none() && !no_lockfile {
            // The lockfile of the project the target dir belongs to, else this workspace's.
            let beside = target.parent().map(|p| p.join("Cargo.lock"));
            lockfile = beside.filter(|p| p.is_file()).or_else(|| Some(root.join("Cargo.lock")).filter(|p| p.is_file()));
        }
        if no_lockfile {
            lockfile = None;
        }
        Ok(Options {
            target,
            dry_run,
            keep_recent: Duration::from_secs(keep_hours.saturating_mul(HOUR)),
            max_age: Duration::from_secs(max_days.saturating_mul(DAY)),
            lockfile,
        })
    }
}

/// One path to delete and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    pub path: PathBuf,
    pub bytes: u64,
    pub reason: String,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub removals: Vec<Removal>,
    /// Size of the whole target dir before.
    pub total_bytes: u64,
}

impl Plan {
    pub fn freed(&self) -> u64 {
        self.removals.iter().map(|r| r.bytes).sum()
    }
}

/// A compilation unit found in a profile dir.
#[derive(Debug)]
struct Unit {
    package: String,
    /// The paths that make up the unit (its dir, and in the classic layout its deps files).
    paths: Vec<PathBuf>,
    /// When it was last built (newest file in its fingerprint).
    built: SystemTime,
    /// Fingerprint fields; `None` when the unit has no readable fingerprint.
    fingerprint: Option<Fingerprint>,
}

#[derive(Debug, Clone)]
struct Fingerprint {
    /// Unit names (`lib-serde`, `test-integration-test-it`, `run-build-script-build-script-build`).
    names: String,
    /// Fields that identify the same unit across rebuilds, without the source path.
    variant: String,
    path: String,
}

impl Fingerprint {
    fn exact_key(&self, package: &str) -> String {
        format!("{package}\u{0}{}\u{0}{}\u{0}{}", self.names, self.variant, self.path)
    }
    fn variant_key(&self, package: &str) -> String {
        format!("{package}\u{0}{}\u{0}{}", self.names, self.variant)
    }
}

/// Work out what to delete. Reads only; nothing is removed.
pub fn plan(opts: &Options, now: SystemTime) -> Result<Plan, String> {
    let target = &opts.target;
    let meta = std::fs::symlink_metadata(target).map_err(|e| format!("{}: {e}", target.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", target.display()));
    }
    if !target.join("CACHEDIR.TAG").is_file() {
        return Err(format!("{} has no CACHEDIR.TAG; it does not look like a cargo target dir", target.display()));
    }
    let locked = match &opts.lockfile {
        Some(p) => Some(lock_packages(p)?),
        None => None,
    };
    let keep_after = now.checked_sub(opts.keep_recent).unwrap_or(SystemTime::UNIX_EPOCH);
    let old_before = now.checked_sub(opts.max_age).unwrap_or(SystemTime::UNIX_EPOCH);
    let mut plan = Plan { total_bytes: size_of(target), ..Default::default() };
    for profile in profile_dirs(target) {
        let units = if profile.join(".fingerprint").is_dir() { classic_units(&profile) } else { new_units(&profile) };
        plan_units(&units, keep_after, old_before, locked.as_ref(), &mut plan.removals);
        plan_incremental(&profile.join("incremental"), keep_after, &mut plan.removals);
    }
    plan.removals.sort_by(|a, b| a.path.cmp(&b.path));
    plan.removals.dedup_by(|a, b| a.path == b.path);
    Ok(plan)
}

fn plan_units(
    units: &[Unit],
    keep_after: SystemTime,
    old_before: SystemTime,
    locked: Option<&BTreeSet<String>>,
    out: &mut Vec<Removal>,
) {
    let mut newest_exact: BTreeMap<String, SystemTime> = BTreeMap::new();
    let mut newest_variant: BTreeMap<String, SystemTime> = BTreeMap::new();
    for u in units {
        if let Some(f) = &u.fingerprint {
            let e = newest_exact.entry(f.exact_key(&u.package)).or_insert(u.built);
            *e = (*e).max(u.built);
            let v = newest_variant.entry(f.variant_key(&u.package)).or_insert(u.built);
            *v = (*v).max(u.built);
        }
    }
    for u in units {
        if u.built > keep_after {
            continue;
        }
        let reason = match &u.fingerprint {
            None => Some("unit without a fingerprint (interrupted build)".to_string()),
            Some(f) => {
                let exact = newest_exact.get(&f.exact_key(&u.package)).copied().unwrap_or(u.built);
                let variant = newest_variant.get(&f.variant_key(&u.package)).copied().unwrap_or(u.built);
                if u.built < exact {
                    Some(format!("{} {}: superseded by a newer build", u.package, f.names))
                } else if u.built < variant && u.built < old_before {
                    Some(format!("{} {}: older variant, not built recently", u.package, f.names))
                } else if locked.is_some_and(|l| !l.contains(&u.package)) && u.built < old_before {
                    Some(format!("{}: no longer in Cargo.lock", u.package))
                } else {
                    None
                }
            }
        };
        if let Some(reason) = reason {
            for p in &u.paths {
                out.push(Removal { path: p.clone(), bytes: size_of(p), reason: reason.clone() });
            }
        }
    }
}

fn plan_incremental(dir: &Path, keep_after: SystemTime, out: &mut Vec<Removal>) {
    let mut by_crate: BTreeMap<String, Vec<(SystemTime, PathBuf)>> = BTreeMap::new();
    for (name, path) in child_dirs(dir) {
        let Some((krate, hash)) = name.rsplit_once('-') else { continue };
        if krate.is_empty() || hash.is_empty() || !hash.chars().all(|c| c.is_ascii_alphanumeric()) {
            continue;
        }
        by_crate.entry(krate.to_string()).or_default().push((newest_mtime(&path, 2), path));
    }
    for (krate, mut caches) in by_crate {
        caches.sort_by_key(|c| std::cmp::Reverse(c.0));
        for (built, path) in caches.into_iter().skip(1) {
            if built <= keep_after {
                let bytes = size_of(&path);
                out.push(Removal { path, bytes, reason: format!("{krate}: older incremental cache") });
            }
        }
    }
}

/// `debug`, `release`, `<triple>/debug`, ...: directories with cargo build output.
fn profile_dirs(target: &Path) -> Vec<PathBuf> {
    let is_profile = |p: &Path| p.join("build").is_dir() || p.join(".fingerprint").is_dir();
    let mut out = Vec::new();
    for (_, child) in child_dirs(target) {
        if is_profile(&child) {
            out.push(child);
        } else {
            out.extend(child_dirs(&child).into_iter().map(|(_, p)| p).filter(|p| is_profile(p)));
        }
    }
    out
}

/// New layout: `build/<package>/<16 hex>/{fingerprint,out,...}`.
fn new_units(profile: &Path) -> Vec<Unit> {
    let mut units = Vec::new();
    for (package, pkg_dir) in child_dirs(&profile.join("build")) {
        for (hash, unit_dir) in child_dirs(&pkg_dir) {
            if !is_hash(&hash) {
                continue;
            }
            let fp_dir = unit_dir.join("fingerprint");
            let (built, fingerprint) = if fp_dir.is_dir() {
                (newest_mtime(&fp_dir, 1), read_fingerprint(&fp_dir))
            } else {
                (newest_mtime(&unit_dir, 1), None)
            };
            units.push(Unit { package: package.clone(), paths: vec![unit_dir], built, fingerprint });
        }
    }
    units
}

/// Classic layout: `.fingerprint/<package>-<hash>/`, `deps/*-<hash>*`, `build/<package>-<hash>/`.
fn classic_units(profile: &Path) -> Vec<Unit> {
    let deps: Vec<(String, PathBuf)> = std::fs::read_dir(profile.join("deps"))
        .map(|rd| rd.flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), e.path())).collect())
        .unwrap_or_default();
    let mut units = Vec::new();
    for (name, fp_dir) in child_dirs(&profile.join(".fingerprint")) {
        let Some((package, hash)) = name.rsplit_once('-') else { continue };
        if package.is_empty() || !is_hash(hash) {
            continue;
        }
        let mut paths = vec![fp_dir.clone()];
        let build_dir = profile.join("build").join(&name);
        if build_dir.is_dir() {
            paths.push(build_dir);
        }
        let tag = format!("-{hash}");
        paths.extend(
            deps.iter()
                .filter(|(n, _)| n.split('.').next().is_some_and(|stem| stem.ends_with(&tag)))
                .map(|(_, p)| p.clone()),
        );
        let fingerprint = read_fingerprint(&fp_dir);
        units.push(Unit { package: package.to_string(), paths, built: newest_mtime(&fp_dir, 1), fingerprint });
    }
    units
}

fn read_fingerprint(dir: &Path) -> Option<Fingerprint> {
    let mut names = Vec::new();
    let mut fields: Option<Value> = None;
    for (name, path) in child_files(dir) {
        let Some(stem) = name.strip_suffix(".json") else { continue };
        names.push(stem.to_string());
        if fields.is_none() {
            let text = std::fs::read_to_string(&path).ok()?;
            fields = serde_json::from_str(&text).ok();
        }
    }
    let fields = fields?;
    names.sort();
    let field = |k: &str| fields.get(k).map(Value::to_string).unwrap_or_default();
    let variant = ["features", "target", "profile", "rustflags", "config", "compile_kind"]
        .iter()
        .map(|k| field(k))
        .collect::<Vec<_>>()
        .join(";");
    Some(Fingerprint { names: names.join(","), variant, path: field("path") })
}

/// Package names in a Cargo.lock (`name = "..."` lines of `[[package]]` tables).
fn lock_packages(path: &Path) -> Result<BTreeSet<String>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let names: BTreeSet<String> = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("name = \""))
        .filter_map(|rest| rest.strip_suffix('"'))
        .map(str::to_string)
        .collect();
    if names.is_empty() {
        return Err(format!("{} lists no packages", path.display()));
    }
    Ok(names)
}

fn is_hash(s: &str) -> bool {
    s.len() == 16 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Child directories (not symlinks), sorted by name.
fn child_dirs(dir: &Path) -> Vec<(String, PathBuf)> {
    children(dir, true)
}

fn child_files(dir: &Path) -> Vec<(String, PathBuf)> {
    children(dir, false)
}

fn children(dir: &Path, dirs: bool) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<(String, PathBuf)> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| if dirs { t.is_dir() } else { t.is_file() }))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    out.sort();
    out
}

/// The newest modification time of the files under `path`, `depth` directory levels down
/// (directory times are ignored: they change when anything is added or removed); a directory
/// without files counts with its own time.
fn newest_mtime(path: &Path, depth: u32) -> SystemTime {
    newest_file_mtime(path, depth)
        .unwrap_or_else(|| std::fs::symlink_metadata(path).and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH))
}

fn newest_file_mtime(path: &Path, depth: u32) -> Option<SystemTime> {
    let mut newest: Option<SystemTime> = None;
    for e in std::fs::read_dir(path).ok()?.flatten() {
        let Ok(kind) = e.file_type() else { continue };
        let t = if kind.is_dir() {
            if depth == 0 {
                continue;
            }
            newest_file_mtime(&e.path(), depth - 1)
        } else if kind.is_file() {
            e.metadata().and_then(|m| m.modified()).ok()
        } else {
            None
        };
        newest = newest.max(t);
    }
    newest
}

/// Bytes under `path` (apparent size; symlinks are not followed).
pub fn size_of(path: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return 0 };
    if !meta.is_dir() {
        return meta.len();
    }
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let Ok(m) = std::fs::symlink_metadata(e.path()) else { continue };
            if m.is_dir() {
                stack.push(e.path());
            } else {
                total = total.saturating_add(m.len());
            }
        }
    }
    total
}

/// Remove what the plan lists. Paths outside the target dir are refused. Returns the errors.
pub fn apply(opts: &Options, plan: &Plan) -> Vec<String> {
    let mut errors = Vec::new();
    for r in &plan.removals {
        if !r.path.starts_with(&opts.target) || r.path == opts.target {
            errors.push(format!("refusing to remove {} (outside the target dir)", r.path.display()));
            continue;
        }
        let res = match std::fs::symlink_metadata(&r.path) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&r.path),
            Ok(_) => std::fs::remove_file(&r.path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(e) = res {
            errors.push(format!("{}: {e}", r.path.display()));
        }
    }
    errors
}

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < UNITS.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS.get(i).copied().unwrap_or("B")) }
}

/// `cargo xtask clean-target`.
pub fn run(root: &Path, args: &[String]) -> Result<(), String> {
    let opts = Options::parse(root, args)?;
    let plan = plan(&opts, SystemTime::now())?;
    let mut reasons: BTreeMap<String, (usize, u64)> = BTreeMap::new();
    for r in &plan.removals {
        let kind = r.reason.split(": ").last().unwrap_or(&r.reason).to_string();
        let e = reasons.entry(kind).or_default();
        e.0 += 1;
        e.1 = e.1.saturating_add(r.bytes);
    }
    println!("{}: {}", opts.target.display(), human(plan.total_bytes));
    if let Some(l) = &opts.lockfile {
        println!("packages from {}", l.display());
    }
    for (kind, (n, bytes)) in &reasons {
        println!("  {n:>5} × {kind}: {}", human(*bytes));
    }
    let verb = if opts.dry_run { "would free" } else { "freeing" };
    println!("{verb} {} of {} ({} paths)", human(plan.freed()), human(plan.total_bytes), plan.removals.len());
    if opts.dry_run {
        for r in &plan.removals {
            println!("  {}  {}", human(r.bytes), r.path.display());
        }
        return Ok(());
    }
    let errors = apply(&opts, &plan);
    for e in &errors {
        eprintln!("  {e}");
    }
    println!("{}: {} now", opts.target.display(), human(size_of(&opts.target)));
    if errors.is_empty() { Ok(()) } else { Err(format!("{} paths could not be removed", errors.len())) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const H1: &str = "00000000000000a1";
    const H2: &str = "00000000000000a2";
    const H3: &str = "00000000000000a3";
    const H4: &str = "00000000000000a4";

    fn days_ago(n: u64) -> SystemTime {
        SystemTime::now() - Duration::from_secs(n * DAY)
    }

    fn touch_tree(path: &Path, t: SystemTime) {
        if path.is_dir() {
            for e in fs::read_dir(path).unwrap().flatten() {
                touch_tree(&e.path(), t);
            }
        } else {
            fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
        }
    }

    /// A new-layout unit: `build/<pkg>/<hash>/{fingerprint/<name>.json, out/<file of `size`>}`.
    fn unit(profile: &Path, pkg: &str, hash: &str, name: &str, json: &str, size: usize, built: SystemTime) -> PathBuf {
        let dir = profile.join("build").join(pkg).join(hash);
        fs::create_dir_all(dir.join("fingerprint")).unwrap();
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(dir.join("fingerprint").join(format!("{name}.json")), json).unwrap();
        fs::write(dir.join("fingerprint").join("invoked.timestamp"), "").unwrap();
        fs::write(dir.join("out").join("lib.rlib"), vec![0u8; size]).unwrap();
        touch_tree(&dir, built);
        dir
    }

    fn fp(profile: u64, path: u64) -> String {
        format!(
            r#"{{"rustc":1,"features":"[]","target":7,"profile":{profile},"path":{path},"deps":[],"compile_kind":0}}"#
        )
    }

    fn target() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let t = d.path().join("target");
        fs::create_dir_all(t.join("debug/build")).unwrap();
        fs::write(t.join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55").unwrap();
        (d, t)
    }

    fn opts(t: &Path) -> Options {
        Options {
            target: t.to_path_buf(),
            dry_run: false,
            keep_recent: Duration::from_secs(DAY),
            max_age: Duration::from_secs(14 * DAY),
            lockfile: None,
        }
    }

    fn removed(plan: &Plan) -> Vec<PathBuf> {
        plan.removals.iter().map(|r| r.path.clone()).collect()
    }

    #[test]
    fn superseded_units_go_and_the_newest_of_each_kind_stays() {
        let (_d, t) = target();
        let p = t.join("debug");
        let old_lib = unit(&p, "engine", H1, "lib-engine", &fp(1, 9), 1000, days_ago(3));
        let new_lib = unit(&p, "engine", H2, "lib-engine", &fp(1, 9), 1000, days_ago(2));
        // A check build (other profile hash) of the same lib is its own kind: kept.
        let check = unit(&p, "engine", H3, "lib-engine", &fp(2, 9), 10, days_ago(5));
        // A test unit is its own kind too.
        let test = unit(&p, "engine", H4, "test-lib-engine", &fp(1, 9), 10, days_ago(5));
        let plan = plan(&opts(&t), SystemTime::now()).unwrap();
        assert_eq!(removed(&plan), vec![old_lib.clone()]);
        assert!(plan.freed() >= 1000);
        assert!(plan.total_bytes >= 2020);
        assert!(apply(&opts(&t), &plan).is_empty());
        assert!(!old_lib.exists());
        assert!(new_lib.exists() && check.exists() && test.exists());
    }

    #[test]
    fn recent_units_are_never_removed() {
        let (_d, t) = target();
        let p = t.join("debug");
        // Both built within the last day (alternating builds with different dependency features).
        let a = unit(&p, "engine", H1, "lib-engine", &fp(1, 9), 10, SystemTime::now() - Duration::from_secs(3 * HOUR));
        let b = unit(&p, "engine", H2, "lib-engine", &fp(1, 9), 10, SystemTime::now() - Duration::from_secs(HOUR));
        let plan = plan(&opts(&t), SystemTime::now()).unwrap();
        assert!(plan.removals.is_empty(), "{:?}", plan.removals);
        assert!(a.exists() && b.exists());
    }

    #[test]
    fn older_versions_go_only_after_max_age() {
        let (_d, t) = target();
        let p = t.join("debug");
        // Two versions of a package (different source paths).
        let v1 = unit(&p, "syn", H1, "lib-syn", &fp(1, 100), 10, days_ago(20));
        let v2 = unit(&p, "syn", H2, "lib-syn", &fp(1, 200), 10, days_ago(2));
        let plan = plan(&opts(&t), SystemTime::now()).unwrap();
        assert_eq!(removed(&plan), vec![v1.clone()]);
        // Not yet old enough: kept (both versions may be in use).
        let mut o = opts(&t);
        o.max_age = Duration::from_secs(30 * DAY);
        assert!(super::plan(&o, SystemTime::now()).unwrap().removals.is_empty());
        assert!(v2.exists());
    }

    #[test]
    fn packages_gone_from_the_lockfile_go_after_max_age() {
        let (d, t) = target();
        let p = t.join("debug");
        let gone = unit(&p, "old_dep", H1, "lib-old_dep", &fp(1, 1), 10, days_ago(30));
        let fresh_gone = unit(&p, "new_dep", H1, "lib-new_dep", &fp(1, 1), 10, days_ago(3));
        let kept = unit(&p, "serde", H1, "lib-serde", &fp(1, 1), 10, days_ago(30));
        let lock = d.path().join("Cargo.lock");
        fs::write(&lock, "version = 4\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n").unwrap();
        let mut o = opts(&t);
        o.lockfile = Some(lock);
        let plan = plan(&o, SystemTime::now()).unwrap();
        assert_eq!(removed(&plan), vec![gone]);
        assert!(fresh_gone.exists() && kept.exists());
    }

    #[test]
    fn interrupted_units_and_old_incremental_caches_go() {
        let (_d, t) = target();
        let p = t.join("debug");
        let broken = p.join("build/engine").join(H1);
        fs::create_dir_all(broken.join("out")).unwrap();
        fs::write(broken.join("out/x.o"), "x").unwrap();
        touch_tree(&broken, days_ago(2));
        // Not a unit (name is not a hash): never touched.
        let other = p.join("build/engine/notes");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("f"), "x").unwrap();
        touch_tree(&other, days_ago(40));
        let inc = p.join("incremental");
        for (name, age) in [("engine-1aaa", 9), ("engine-2bbb", 3), ("cli-3ccc", 9)] {
            fs::create_dir_all(inc.join(name).join("s-1")).unwrap();
            fs::write(inc.join(name).join("s-1/dep-graph.bin"), "x").unwrap();
            touch_tree(&inc.join(name), days_ago(age));
        }
        let plan = plan(&opts(&t), SystemTime::now()).unwrap();
        assert_eq!(removed(&plan), vec![broken, inc.join("engine-1aaa")]);
        assert!(other.exists());
    }

    #[test]
    fn classic_layout_units_take_their_deps_files_along() {
        let (_d, t) = target();
        let p = t.join("debug");
        for (hash, age) in [(H1, 5), (H2, 2)] {
            let fpd = p.join(".fingerprint").join(format!("serde-{hash}"));
            fs::create_dir_all(&fpd).unwrap();
            fs::write(fpd.join("lib-serde.json"), fp(1, 1)).unwrap();
            fs::create_dir_all(p.join("deps")).unwrap();
            fs::write(p.join("deps").join(format!("libserde-{hash}.rlib")), "rlib").unwrap();
            fs::write(p.join("deps").join(format!("serde-{hash}.d")), "d").unwrap();
            touch_tree(&fpd, days_ago(age));
        }
        fs::write(p.join("deps").join("libunrelated-0000000000000000.rlib"), "x").unwrap();
        let plan = plan(&opts(&t), SystemTime::now()).unwrap();
        let mut want = vec![
            p.join(".fingerprint").join(format!("serde-{H1}")),
            p.join("deps").join(format!("libserde-{H1}.rlib")),
            p.join("deps").join(format!("serde-{H1}.d")),
        ];
        want.sort();
        assert_eq!(removed(&plan), want);
    }

    #[test]
    fn refuses_what_is_not_a_cargo_target_dir() {
        let d = tempfile::tempdir().unwrap();
        let err = plan(&opts(d.path()), SystemTime::now()).unwrap_err();
        assert!(err.contains("CACHEDIR.TAG"), "{err}");
        assert!(plan(&opts(&d.path().join("missing")), SystemTime::now()).is_err());
        // A plan entry outside the target dir is refused, not removed.
        let (_d2, t) = target();
        let outside = d.path().join("keep.txt");
        fs::write(&outside, "x").unwrap();
        let bad =
            Plan { removals: vec![Removal { path: outside.clone(), bytes: 1, reason: "x".into() }], total_bytes: 1 };
        assert_eq!(apply(&opts(&t), &bad).len(), 1);
        assert!(outside.exists());
    }

    #[test]
    fn options_parse() {
        let root = Path::new("/ws");
        let o = Options::parse(root, &["--dry-run".into(), "--no-lockfile".into()]).unwrap();
        assert!(o.dry_run);
        assert_eq!(o.target, root.join("target"));
        assert!(o.lockfile.is_none());
        let o = Options::parse(
            root,
            &["/x/t".into(), "--keep-hours".into(), "2".into(), "--max-age-days".into(), "3".into()],
        )
        .unwrap();
        assert_eq!(o.target, PathBuf::from("/x/t"));
        assert_eq!(o.keep_recent, Duration::from_secs(2 * HOUR));
        assert_eq!(o.max_age, Duration::from_secs(3 * DAY));
        assert!(Options::parse(root, &["--keep-hours".into()]).is_err());
        assert!(Options::parse(root, &["--bogus".into()]).is_err());
        assert!(Options::parse(root, &["a".into(), "b".into()]).is_err());
        assert_eq!(human(512), "512 B");
        assert_eq!(human(5 * 1024 * 1024 * 1024), "5.0 GB");
    }
}
