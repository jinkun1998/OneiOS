//! `oneios-tool image sapd-patch`: stage the opt-in storefront-signing service
//! (`sapd`, tools/sapd) into an already-built OneiOS image set, so that on the
//! iOS boot the App Store / Weather chain can put a real `X-Apple-ActionSignature`
//! on its requests (docs/sapd.md). Local materials only — the built sapd
//! (scripts/sapd/build.sh) lives in out/sapd; nothing of Apple's is committed.
//!
//! What it does (the OneiOS-native mapping of the hakios STOREFRONT wiring):
//! - `oneios-init` service files under the Data seed tree (`/private/var/oneios`):
//!   `services.d/sapd.conf` + `enabled/sapd` start `sapd-ios` at boot in the
//!   guest, outside launchd (the repo's own service manager, docs/userland.md);
//! - the sapd binary, its SAP asset cache (`sapd-home/Library/Caches/ipatool/sap`),
//!   and hakios's inject dylibs under the seed tree, so the store daemons load
//!   the Mescal signing library and sapd finds its assets read-only on flash;
//! - `store.conf` (the hakios STORE_CONF switches) for the store library;
//! - optionally the launchd compiled-cache edit (--os-root) that adds
//!   `EnvironmentVariables: DYLD_INSERT_LIBRARIES` to the store/AMS daemons.
//!
//! Everything is opt-in (`--patch-sapd` in scripts/image/build.sh); the default
//! image is unchanged, and no S24 Ultra default is flipped.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

/// Files shipped under `out/sapd` by scripts/sapd/build.sh.
pub const SAPD_DAEMON: &str = "sapd-ios";
pub const SAPD_ASSETS_DIR: &str = "sapd-home/Library/Caches/ipatool/sap/apple-assets-v2";
pub const MESCAL_DYLIB: &str = "lib/libhakios-mescal.dylib";
pub const STORE_DYLIB: &str = "lib/libhakios-store.dylib";
/// The four pinned Apple files the cache directory must hold (validated by the
/// build; the stage only checks presence + non-zero size).
pub const ASSET_NAMES: [&str; 4] = ["CommerceKit", "CommerceCore", "CoreFP", "CoreFP.icxs"];

/// The store/AMS daemons whose launchd job gets the Mescal library, when the
/// launchd-cache edit is enabled (the hakios STORE_PROCS default, plus the
/// daemons the Today/Weather/catalog chain uses).
pub const DEFAULT_PROCS: [&str; 8] = [
    "appstored",
    "amsaccountsd",
    "accountsd",
    "itunesstored",
    "itunescloudd",
    "jetpackassetd",
    "com.apple.weatherd",
    "weatherservicesd",
];

const DEFAULT_SET: &str = "out/image/24A446";
const DEFAULT_SAPD_DIR: &str = "out/sapd";

struct Opts {
    set: PathBuf,
    sapd_dir: PathBuf,
    seed_tree: Option<PathBuf>,
    overlay: Option<PathBuf>,
    os_root: Option<PathBuf>,
    procs: Vec<String>,
    store_conf: Option<String>,
    no_launchd: bool,
}

fn usage() {
    eprintln!(
        "usage: oneios-tool image sapd-patch [SET|--set SET] [--sapd-dir DIR] [--seed-tree D]\n\
                [--overlay O] [--os-root R] [--procs \"a b c\"] [--store-conf \"K=V;K=V\"] [--no-launchd]"
    );
}

fn parse(args: &[String]) -> Option<Opts> {
    let mut o = Opts {
        set: PathBuf::from(DEFAULT_SET),
        sapd_dir: PathBuf::from(DEFAULT_SAPD_DIR),
        seed_tree: None,
        overlay: None,
        os_root: None,
        procs: DEFAULT_PROCS.iter().map(|s| s.to_string()).collect(),
        store_conf: None,
        no_launchd: false,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => return None,
            "--set" => { o.set = PathBuf::from(args.get(i + 1)?); i += 2; }
            "--sapd-dir" => { o.sapd_dir = PathBuf::from(args.get(i + 1)?); i += 2; }
            "--seed-tree" => { o.seed_tree = Some(PathBuf::from(args.get(i + 1)?)); i += 2; }
            "--overlay" => { o.overlay = Some(PathBuf::from(args.get(i + 1)?)); i += 2; }
            "--os-root" => { o.os_root = Some(PathBuf::from(args.get(i + 1)?)); i += 2; }
            "--procs" => {
                o.procs = args.get(i + 1)?.split_whitespace().map(|s| s.to_string()).collect();
                i += 2;
            }
            "--store-conf" => { o.store_conf = Some(args.get(i + 1)?.to_string()); i += 2; }
            "--no-launchd" => { o.no_launchd = true; i += 1; }
            a if a.starts_with('-') => return None,
            _ => { o.set = PathBuf::from(args[i].clone()); i += 1; }
        }
    }
    Some(o)
}

fn copy_file(src: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("{}", parent.display()))?;
    }
    std::fs::copy(src, dest).with_context(|| format!("copy {} -> {}", src.display(), dest.display()))?;
    Ok(())
}

fn write_bytes(dest: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("{}", parent.display()))?;
    }
    std::fs::write(dest, data).with_context(|| format!("write {}", dest.display()))?;
    Ok(())
}

/// Verify the out/sapd materials exist and are sane (sizes, and the four pinned
/// assets present + non-empty). The full SHA-256 verification happens at build
/// time in the sapd binary; this is a presence/plausibility check at stage time.
fn verify_materials(sapd_dir: &Path) -> Result<()> {
    let bin_ios = sapd_dir.join(SAPD_DAEMON);
    let bin_host = sapd_dir.join("sapd-host");
    let daemon = if bin_ios.is_file() {
        SAPD_DAEMON
    } else if bin_host.is_file() {
        "sapd-host" // a host test staged the port; the phone wants sapd-ios
    } else {
        bail!("no {} (or sapd-host) at {} — run scripts/sapd/build.sh first (docs/sapd.md)", SAPD_DAEMON, sapd_dir.display());
    };
    let assets = sapd_dir.join(SAPD_ASSETS_DIR);
    for name in ASSET_NAMES {
        let f = assets.join(name);
        let meta = std::fs::metadata(&f)
            .with_context(|| format!("missing Apple asset {} at {}", name, f.display()))?;
        if meta.len() == 0 {
            bail!("empty Apple asset {}", f.display());
        }
    }
    for dylib in [MESCAL_DYLIB, STORE_DYLIB] {
        if !sapd_dir.join(dylib).is_file() {
            eprintln!("oneios-tool sapd-patch: warning: no {} (the inject library) — the daemons will not be hooked", dylib);
        }
    }
    eprintln!("oneios-tool sapd-patch: materials OK (daemon = {daemon})");
    Ok(())
}

/// Stage the sapd files into a Data seed tree (the guest's /private/var/oneios).
fn stage_seed_tree(tree: &Path, sapd_dir: &Path, store_conf: Option<&str>) -> Result<()> {
    // binary (sapd-ios, or sapd-host for a host test) + cache
    let daemon_src = if sapd_dir.join(SAPD_DAEMON).is_file() {
        sapd_dir.join(SAPD_DAEMON)
    } else {
        sapd_dir.join("sapd-host")
    };
    copy_file(&daemon_src, &tree.join("oneios/sapd/sapd-ios"))?;
    for name in ASSET_NAMES {
        copy_file(
            &sapd_dir.join(SAPD_ASSETS_DIR).join(name),
            &tree.join("oneios/sapd").join(SAPD_ASSETS_DIR).join(name),
        )?;
    }
    // inject dylibs (optional: the build needs the iOS SDK + ldid)
    for (src, dest) in [
        (&sapd_dir.join(MESCAL_DYLIB), "oneios/sapd/lib/libhakios-mescal.dylib"),
        (&sapd_dir.join(STORE_DYLIB), "oneios/sapd/lib/libhakios-store.dylib"),
    ] {
        if src.is_file() {
            copy_file(src, &tree.join(dest))?;
        }
    }
    // the oneios-init service
    write_bytes(
        &tree.join("oneios/services.d/sapd.conf"),
        b"# sapd: the App Store / Weather action-signature service (docs/sapd.md)\n\
arg=/private/var/oneios/sapd/sapd-ios\n\
keepalive=1\n\
throttle=5\n",
    )?;
    write_bytes(&tree.join("oneios/enabled/sapd"), b"")?;
    // the store library's switches (hakios STORE_CONF)
    if let Some(conf) = store_conf {
        let mut text = String::new();
        for kv in conf.split(';') {
            if !kv.trim().is_empty() {
                text.push_str(kv.trim());
                text.push('\n');
            }
        }
        write_bytes(&tree.join("oneios/sapd/store.conf"), text.as_bytes())?;
    }
    Ok(())
}

/// Edit the OS-volume launchd compiled cache so the store/AMS daemons load the
/// Mescal library (EnvironmentVariables: DYLD_INSERT_LIBRARIES). Skipped when
/// --no-launchd, or when the cache has no such labels.
fn edit_launchd_cache(os_root: &Path, procs: &[String]) -> Result<()> {
    let cache_path = os_root.join("System/Library/xpc/launchd.plist");
    let data = std::fs::read(&cache_path).with_context(|| format!("read {}", cache_path.display()))?;
    let mut cache = oneios_tweaks::plist::loads(&data).map_err(|e| anyhow::anyhow!("cache: {e}"))?;
    let lib = "/private/var/oneios/sapd/lib/libhakios-mescal.dylib".to_string();

    let job_paths: Vec<String> = {
        let mut out = Vec::new();
        if let Some(daemons) = cache.get("LaunchDaemons") {
            for (path, job) in daemons.items() {
                if let Some(oneios_tweaks::plist::P::Str(label)) = job.get("Label") {
                    if procs.iter().any(|p| p == label || path.contains(&format!("/{p}.plist"))) {
                        out.push(path.clone());
                    }
                }
            }
        }
        out
    };

    if job_paths.is_empty() {
        eprintln!("oneios-tool sapd-patch: launchd cache has none of --procs ({}) — env injection skipped", procs.join(" "));
        return Ok(());
    }

    let mut changed = Vec::new();
    for path in &job_paths {
        let Some(job) = cache.get_mut("LaunchDaemons").and_then(|d| d.get_mut(path)) else { continue };
        let mut env = job.get("EnvironmentVariables").cloned().unwrap_or_else(oneios_tweaks::plist::P::dict);
        env.set("DYLD_INSERT_LIBRARIES", oneios_tweaks::plist::P::Str(lib.clone()));
        job.set("EnvironmentVariables", env);
        changed.push(path.clone());
    }
    if changed.is_empty() {
        return Ok(());
    }
    let out = oneios_tweaks::plist::dumps_binary(&cache).map_err(|e| anyhow::anyhow!("encode cache: {e}"))?;
    std::fs::write(&cache_path, &out).with_context(|| format!("write {}", cache_path.display()))?;
    eprintln!(
        "oneios-tool sapd-patch: added DYLD_INSERT_LIBRARIES to {} daemon jobs in the launchd cache",
        changed.len()
    );
    Ok(())
}

/// `oneios-tool image sapd-patch ARGS...`; returns the exit status.
pub fn main(args: &[String]) -> i32 {
    let Some(o) = parse(args) else {
        usage();
        return 2;
    };
    match run(&o) {
        Ok(()) => {
            println!("oneios-tool image sapd-patch: staged. Boot: oneios-init starts sapd; see docs/sapd.md for the evidence lines.");
            0
        }
        Err(e) => {
            eprintln!("oneios-tool image sapd-patch: {e:#}");
            1
        }
    }
}

fn run(o: &Opts) -> Result<()> {
    let _ = &o.set; // the set folder is where build.sh's seed/overlay get written
    verify_materials(&o.sapd_dir)?;

    if let Some(tree) = &o.seed_tree {
        stage_seed_tree(tree, &o.sapd_dir, o.store_conf.as_deref())
            .with_context(|| format!("stage into seed tree {}", tree.display()))?;
        eprintln!("oneios-tool sapd-patch: seed tree: /private/var/oneios staged (oneios-init service + sapd + cache + dylibs)");
    }
    if let Some(overlay) = &o.overlay {
        // A second copy under overlay/userland/sapd for the runtime to hand the
        // guest (fairplay's pattern); the seed tree is authoritative for oneios-init.
        let seed = overlay.join("userland/sapd");
        stage_seed_tree(&seed, &o.sapd_dir, o.store_conf.as_deref())
            .with_context(|| format!("stage into overlay {}", overlay.display()))?;
        eprintln!("oneios-tool sapd-patch: overlay: overlay/userland/sapd staged");
    }
    if !o.no_launchd {
        if let Some(os_root) = &o.os_root {
            edit_launchd_cache(os_root, &o.procs)?;
        } else {
            eprintln!("oneios-tool sapd-patch: no --os-root: launchd env injection skipped (pass --os-root OR --no-launchd to silence)");
        }
    }
    Ok(())
}