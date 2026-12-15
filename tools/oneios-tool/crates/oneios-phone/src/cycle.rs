//! `oneios-tool cycle`: one test cycle on the phone (docs/building.md section 6): build what changed, the host
//! tests, stage what differs from the phone, switch, watch the boot's markers, hold, return, collect the logs.
//! Every step can be left out (`--only`, `--skip`); `--dry-run` says what each would do and touches nothing.
//!
//! **Not run on the phone or with real builds yet**: tested with a stand-in checkout (its build scripts are
//! stand-ins) and the stand-in phone, `tests/cycle/run.sh`.

use crate::adb::{last_lines, Adb, STAGE};
use crate::log::{catch_stop, sleep_or_stop, stopped, Mark, Markers};
use crate::{app, phone, pull, session};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub const STEPS: [&str; 8] = ["build", "tests", "stage", "switch", "watch", "hold", "return", "collect"];
const SETTLE_MIN_SECS: u64 = 120;
/// The iOS build whose kernel collection and image set this is (24B156, iOS 27.2.1, since 2026-12-04;
/// kernel/prelink/build.sh's BUILD).
const BUILD: &str = "24B156";

#[derive(clap::Args)]
pub struct Args {
    /// Only these steps (comma separated): build, tests, stage, switch, watch, hold, return, collect
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
    /// Not these steps
    #[arg(long, value_delimiter = ',')]
    skip: Vec<String>,
    /// Say what each step would do; nothing is built and the phone is not touched
    #[arg(long)]
    dry_run: bool,
    /// The session's name: out/session-logs/DATE/NAME (default cycle-HHMMSS)
    #[arg(long)]
    name: Option<String>,
    /// build: output name for the hosted kernel and collection (out/kernel/BUILD-NAME/kernel.kc)
    /// Without it, use out/kernel/24B156/kernel.kc if present.
    #[arg(long)]
    kernel_out: Option<String>,
    /// build: make the runtime package of this version (oneios-tool build package VERSION) and stage it
    #[arg(long)]
    runtime_version: Option<String>,
    /// stage: an unpacked runtime package that is built already
    #[arg(long)]
    runtime: Option<String>,
    /// stage: files of the image set at their paths (default: the collection and its hash list)
    /// iOS plug-ins built elsewhere go here too
    #[arg(long)]
    image: Option<String>,
    /// build: also these parts whatever their state: kernel, prelink, runtime, plugins (macOS), app
    #[arg(long, value_delimiter = ',')]
    force: Vec<String>,
    /// tests: run runtime/host-tests.sh before staging
    #[arg(long)]
    tests: bool,
    /// hold: seconds to keep the session after it is ready (default: until Ctrl-C)
    #[arg(long)]
    hold: Option<u64>,
    /// hold: Ctrl-C leaves the session open instead of returning
    #[arg(long)]
    stay: bool,
    /// watch: seconds to wait for the first frame before returning
    #[arg(long, default_value_t = 300)]
    ready_timeout: u64,
    /// after the first frame: inject the repeatable ten-gesture UI exercise before the hold
    #[arg(long)]
    exercise: bool,
    /// after the hold: inject the repeatable ten-gesture UI exercise again to measure settled latency
    #[arg(long)]
    settled_exercise: bool,
    /// collect: also copy the Data store (phone pull-data) and run ioslog on it (boots, checks, and health into
    /// ioslog-health.txt). Without it, collect writes ioslog-health.txt from a data.img or an ioslog.txt that is
    /// already in the session's folder
    #[arg(long)]
    pull_data: bool,
    /// pull iOS's log as text (phone pull-log) and write its health, keyboard and haptics reports; retry after the
    /// return when the live store checkpoint does not contain the current boot yet
    #[arg(long)]
    pull_log: bool,
    /// The phone's adb serial (or ANDROID_SERIAL)
    #[arg(long, short = 's')]
    serial: Option<String>,
    /// The OneOS checkout, for the app's version and --force app (else as `oneios-tool app` finds it)
    #[arg(long)]
    oneos: Option<String>,
    /// Keep cycle scratch folders (out/cycle/*) and pulled data.img after the run
    #[arg(long)]
    keep_data: bool,
}

// ---------------------------------------------------------------- where things are

/// The OneiOS checkout: ONEIOS_ROOT, or the folder at or above the current one that has scripts/bg.sh and
/// oneos/interface.md.
pub fn repo_root() -> Result<PathBuf> {
    if let Some(root) = std::env::var("ONEIOS_ROOT").ok().filter(|r| !r.is_empty()) {
        return Ok(PathBuf::from(root));
    }
    let mut dir = std::env::current_dir().context("the current folder")?;
    loop {
        if dir.join("scripts/bg.sh").is_file() && dir.join("oneos/interface.md").is_file() {
            return Ok(dir);
        }
        if !dir.pop() {
            bail!("not inside a OneiOS checkout (no scripts/bg.sh and oneos/interface.md above the current folder; or ONEIOS_ROOT=)");
        }
    }
}

/// The main checkout of a worktree (its out/ is shared: the phone lock, the sym index); `root` itself otherwise.
pub fn main_checkout(root: &Path) -> PathBuf {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| Path::new(String::from_utf8_lossy(&o.stdout).trim()).parent().map(Path::to_path_buf))
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| root.to_path_buf())
}

/// (YYYY-MM-DD, HHMMSS) of this machine's clock.
pub fn local_date_time() -> (String, String) {
    // Safety: time and localtime_r only write the two values handed to them.
    let tm = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm
    };
    (format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday), format!("{:02}{:02}{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec))
}

fn sha256_file(path: &Path) -> Result<String> {
    Ok(oneios_common::sha256_file(path)?.1)
}

fn newer(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a).and_then(|m| m.modified()), fs::metadata(b).and_then(|m| m.modified())) {
        (Ok(a), Ok(b)) => a > b,
        (Ok(_), Err(_)) => true,
        _ => false,
    }
}

/// One phone, one cycle: an exclusive lock on out/phone.lock of the main checkout, held until the cycle ends.
fn phone_lock(root: &Path, name: &str) -> Result<fs::File> {
    let dir = main_checkout(root).join("out");
    fs::create_dir_all(&dir).with_context(|| dir.display().to_string())?;
    let path = dir.join("phone.lock");
    let file = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).with_context(|| path.display().to_string())?;
    // Safety: the descriptor is open; flock only takes the lock.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("the phone is taken: {} is locked by another cycle ({})", path.display(), fs::read_to_string(&path).unwrap_or_default().trim());
    }
    file.set_len(0).ok();
    fs::write(&path, format!("pid {} cycle {name}\n", std::process::id())).ok();
    Ok(file)
}

// ---------------------------------------------------------------- the run

struct Cycle<'a> {
    a: &'a Args,
    root: PathBuf,
    name: String,
    out: PathBuf,
    dry: bool,
    /// (step, seconds, how it ended)
    times: Vec<(String, f64, String)>,
    notes: Vec<String>,
    markers: Markers,
    marker_times: Vec<(f64, String)>,
    /// The watch step ran in this run: `marker_times` are the boot's markers, with their seconds after the switch.
    watched: bool,
    lines_seen: u64,
    switched: Option<Instant>,
    /// The first frame's time. A settled exercise waits this long after it so startup extensions cannot overlap it.
    ready_at: Option<Instant>,
    /// The phone's clock just before this cycle's switch. With it, `look` reads session/xnuhost.log only once the
    /// file was changed at or after that second: until the switch replaces it (about 40 s in, after One UI stops)
    /// the file is the last session's, and its first-frame line made the watch say "ready after 0 s" (phone,
    /// 2026-11-12 23:04).
    switch_epoch: Option<u64>,
    runtime_dir: Option<PathBuf>,
    image_dir: Option<PathBuf>,
    owned_runtime_dir: Option<PathBuf>,
    owned_image_dir: Option<PathBuf>,
    way_back: String,
    exercise_phases: Vec<ExercisePhase>,
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cleanup_owned_dirs(root: &Path, runtime_dir: Option<&Path>, image_dir: Option<&Path>) {
    for dir in [runtime_dir, image_dir].into_iter().flatten() {
        if dir.exists() && fs::remove_dir_all(dir).is_ok() {
            println!("  cleanup: removed {} (--keep-data to keep)", dir.display());
        }
    }
    let cycle_dir = root.join("out/cycle");
    if cycle_dir.is_dir()
        && fs::read_dir(&cycle_dir).map(|mut entries| entries.next().is_none()).unwrap_or(false)
    {
        let _ = fs::remove_dir(&cycle_dir);
    }
}

struct ExercisePhase {
    name: &'static str,
    start_line: usize,
    end_line: usize,
}

impl Cycle<'_> {
    fn say(&self, text: &str) {
        println!("{}{text}", if self.dry { "would: " } else { "" });
    }

    /// A long job in tmux (scripts/bg.sh), waited for; its exit code must be 0.
    fn job(&mut self, job: &str, cmd: &[String]) -> Result<()> {
        let shown = format!("scripts/bg.sh {job} {}", cmd.join(" "));
        self.say(&shown);
        if self.dry {
            return Ok(());
        }
        let exit = self.root.join(format!("logs/{job}.exit"));
        let status = Command::new(self.root.join("scripts/bg.sh")).arg(job).args(cmd).current_dir(&self.root).status().context("scripts/bg.sh")?;
        if !status.success() {
            bail!("scripts/bg.sh {job} did not start ({status})");
        }
        let start = Instant::now();
        let mut said = 0;
        while !exit.is_file() {
            if sleep_or_stop(Duration::from_secs(1)) {
                let _ = Command::new("tmux").args(["kill-session", "-t", &format!("oneios-{job}")]).status();
                bail!("stopped by Ctrl-C; the job {job} was ended");
            }
            let minutes = start.elapsed().as_secs() / 60;
            if minutes > said {
                said = minutes;
                println!("  {job}: running for {minutes} min (logs/{job}.log)");
            }
        }
        let code = fs::read_to_string(&exit).unwrap_or_default().trim().to_string();
        let log = fs::read_to_string(self.root.join(format!("logs/{job}.log"))).unwrap_or_default();
        if code != "0" {
            bail!("{job} ended with exit code {code}: {}", last_lines(&log, 4));
        }
        println!("  {job}: exit 0 after {} s: {}", start.elapsed().as_secs(), last_lines(&log, 1));
        Ok(())
    }

    // ------------------------------------------------------------ build

    fn build(&mut self) -> Result<()> {
        let forced = |part: &str| self.a.force.iter().any(|f| f == part);
        let root = self.root.clone();
        let tool = std::env::current_exe().context("this program's path")?.to_string_lossy().into_owned();
        let kc = self.a.kernel_out.as_ref().map_or_else(|| root.join(format!("out/kernel/{BUILD}/kernel.kc")), |name| {
            root.join(format!("out/kernel/{BUILD}-{name}/kernel.kc"))
        });
        // the hosted kernel: when its tree is named and older than the newest patch (or forced)
        let tree = self.a.kernel_out.as_ref().map(|n| root.join(format!("out/kernel/current-hosted-{n}-{BUILD}")));
        if let (Some(name), Some(tree)) = (&self.a.kernel_out, &tree) {
            let macho = tree.join("xnu.macho");
            let newest = fs::read_dir(root.join("kernel/patches/oneios-hosted")).ok().and_then(|d| d.flatten().filter_map(|e| e.metadata().ok()?.modified().ok()).max());
            let stale = match (fs::metadata(&macho).and_then(|m| m.modified()), newest) {
                (Ok(built), Some(patch)) => patch > built,
                (Err(_), _) => true,
                _ => false,
            };
            if stale || forced("kernel") {
                self.job("cycle-kernel", &[
                    tool.clone(),
                    "build".into(),
                    "kernel".into(),
                    "--profile".into(),
                    BUILD.into(),
                    "--out".into(),
                    name.clone(),
                    "--reference".into(),
                    "--no-prelink".into(),
                ])?;
            } else {
                self.say(&format!("kernel: up to date ({} is newer than every patch)", macho.display()));
            }
        } else {
            self.say("kernel: not built (no --kernel-out NAME)");
        }
        // the collection: when the kernel is newer than it; the audit and the stubs must be clean
        if let Some(tree) = &tree {
            let macho = tree.join("xnu.macho");
            if newer(&macho, &kc) || forced("prelink") || forced("kernel") || (self.dry && !kc.is_file()) {
                let name = self.a.kernel_out.as_ref().expect("the tree has its name").clone();
                let cmd = vec![tool.clone(), "build".into(), "kernel".into(), "--profile".into(), BUILD.into(), "--out".into(), name,
                    "--kernel".into(), macho.to_string_lossy().into_owned(), "--reference".into()];
                self.job("cycle-prelink", &cmd)?;
                self.say("the audit: the Rust prelink stops on a failure; then oneios-tool prelink stubs-check (every stub good, or the cycle stops)");
                if !self.dry {
                    // this binary's own step (it was kernel/prelink/stubs-check.py)
                    let out = Command::new(std::env::current_exe().context("this program's path")?).args(["prelink", "stubs-check"]).arg(&kc).current_dir(&root).output().context("prelink stubs-check")?;
                    let text = String::from_utf8_lossy(&out.stdout).to_string();
                    let line = text.lines().find(|l| l.starts_with("stubs: ")).unwrap_or("").to_string();
                    println!("  {line}");
                    if !out.status.success() || !line.ends_with(", 0 bad") {
                        // the count, then the first bad stubs (the check prints up to ten after its count line)
                        let first: Vec<&str> = text.lines().filter(|l| !l.starts_with("stubs: ")).take(3).map(str::trim).collect();
                        let first = if first.is_empty() { String::new() } else { format!(" ({})", first.join("; ")) };
                        bail!("the collection's stubs are not all good: {line}{first}");
                    }
                    self.notes.push(format!("prelink: audit 0 failures (Rust build exit 0), {line}"));
                }
            } else {
                self.say(&format!("prelink: up to date ({} is newer than the kernel)", kc.display()));
            }
        }
        // the runtime package
        if let Some(version) = &self.a.runtime_version {
            self.job("cycle-runtime", &[tool.clone(), "build".into(), "package".into(), version.clone()])?;
            let dir = root.join(format!("out/cycle/runtime-{version}"));
            let pack = root.join(format!("out/release/oneios-runtime-{version}-arm64.tar.zst"));
            self.say(&format!("unpack {} into {}", pack.display(), dir.display()));
            if !self.dry {
                let _ = fs::remove_dir_all(&dir);
                fs::create_dir_all(&dir)?;
                let status = Command::new("sh").arg("-c").arg("zstd -dc \"$1\" | tar -xf - -C \"$2\"").arg("sh").arg(&pack).arg(&dir).status()?;
                if !status.success() || !dir.join("runtime.json").is_file() {
                    bail!("unpacking {} gave no runtime.json", pack.display());
                }
                self.owned_runtime_dir = Some(dir.clone());
            }
            self.runtime_dir = Some(dir);
        } else if let Some(dir) = &self.a.runtime {
            self.say(&format!("runtime: the given package {dir}"));
            self.runtime_dir = Some(PathBuf::from(dir));
        } else {
            self.say("runtime: not built (no --runtime-version V) and none given (--runtime DIR)");
        }
        // the image set's parts that a cycle stages
        if let Some(dir) = &self.a.image {
            self.say(&format!("image parts: the given folder {dir}"));
            self.image_dir = Some(PathBuf::from(dir));
        } else {
            // only the kernel's files: manifest.json is made from the phone's at the stage step (out/image/<build>'s
            // is the Mac's own set, not the phone's: staged on 2026-11-12 it made xnuhost refuse the set), and
            // xnuhost.conf belongs to the image set on the phone (--image DIR stages one on purpose)
            let parts = [(kc.clone(), "kernel.kc"), (kc.with_file_name("kernel.kc.hashes"), "kernel.kc.hashes")];
            let dir = root.join("out/cycle/image");
            let have: Vec<&(PathBuf, &str)> = parts.iter().filter(|(src, _)| src.is_file()).collect();
            self.say(&format!("image parts: {} into {}", if have.is_empty() { "none built here".to_string() } else { have.iter().map(|p| p.1).collect::<Vec<_>>().join(", ") }, dir.display()));
            if !self.dry && !have.is_empty() {
                let _ = fs::remove_dir_all(&dir);
                for (src, rel) in have {
                    let dst = dir.join(rel);
                    fs::create_dir_all(dst.parent().expect("a file's folder"))?;
                    // a hard link where it can be: the collection is 90 MB
                    if fs::hard_link(src, &dst).is_err() {
                        fs::copy(src, &dst).with_context(|| dst.display().to_string())?;
                    }
                }
                self.owned_image_dir = Some(dir.clone());
                self.image_dir = Some(dir);
            }
        }
        // the iOS plug-ins: Xcode builds them
        if forced("plugins") {
            if cfg!(target_os = "macos") {
                self.job("cycle-guest", &[tool.clone(), "build".into(), "guest".into(), "all".into(), "--out".into(), root.join("out/userland").to_string_lossy().into_owned()])?;
            } else {
                bail!("the iOS plug-ins build on macOS only: build them there and give their files in --image DIR at their paths in the set");
            }
        } else {
            self.say("plug-ins: not built (macOS only, with --force plugins; from elsewhere: their files in --image DIR)");
        }
        // the app: said, and built only when asked. Its checkout is the one `oneios-tool app` finds (app::look:
        // --oneos, ONEOS_DIR, the current folder, app/ of this checkout, of the main checkout, OneOS beside it)
        match app::find_fork(self.a.oneos.as_deref()).and_then(|f| app::source_version(&f).map(|v| (f, v))) {
            // asked to build it and there is nothing to build: not a line to read past on the way to the phone
            Err(e) if forced("app") => bail!("--force app: {e:#}"),
            Err(e) => self.say(&format!("app: no source to compare ({e:#})")),
            Ok((fork, v)) => {
                let at = format!("{} ({})", fork.dir.display(), fork.how);
                if forced("app") {
                    self.say(&format!("app: oneios-tool app build && app install ({} {}) of {at}", v.name, v.code));
                    if !self.dry {
                        app::build(&fork, false)?;
                        app::install(Some(&fork), self.a.serial.as_deref(), None, None, "akshaynexus/OneOS", Path::new("out/app"))?;
                    }
                } else {
                    self.say(&format!("app: the source is {} (versionCode {}) in {at}; the stage step compares it with the installed app (--force app builds and installs it)", v.name, v.code));
                    self.notes.push(format!("app source: {} (versionCode {}) in {at}", v.name, v.code));
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ stage

    /// `phone sums` as a map: "image/kernel.kc" -> sha256, "data.seed" -> sha256, "runtime/<path>" -> sha256,
    /// and runtime.conf's "key=value" lines as "conf:key" -> value.
    fn sums(text: &str) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        for line in text.lines() {
            if let Some((key, value)) = line.split_once('=').filter(|(k, _)| !k.contains(' ')) {
                map.insert(format!("conf:{key}"), value.to_string());
            } else if let Some((sha, path)) = line.split_once("  ") {
                let key = if path.starts_with("image/") || path.starts_with("config/") || path == "data.seed" {
                    path.to_string()
                } else {
                    format!("runtime/{path}")
                };
                map.insert(key, sha.to_string());
            }
        }
        map
    }

    /// What of the local files differs from the phone's: (image files to stage, whether the runtime differs).
    fn differences(&self, phone: &BTreeMap<String, String>) -> Result<(Vec<String>, bool)> {
        let mut image = Vec::new();
        if let Some(dir) = &self.image_dir {
            for rel in ["kernel.kc", "kernel.kc.hashes", "manifest.json", "overlay/userland/xnuhost.conf"] {
                let path = dir.join(rel);
                if path.is_file() && phone.get(&format!("image/{rel}")) != Some(&sha256_file(&path)?) {
                    image.push(rel.to_string());
                }
            }
            if dir.join("data.seed").exists() {
                println!("  data.seed in {} is never staged by a cycle: a new seed starts the phone's Data store over", dir.display());
            }
        }
        let mut runtime = false;
        if let Some(dir) = &self.runtime_dir {
            let raw = fs::read(dir.join("runtime.json")).with_context(|| format!("{} has no runtime.json", dir.display()))?;
            let j: serde_json::Value = serde_json::from_slice(&raw).context("runtime.json")?;
            runtime = phone.get("runtime/runtime.json") != Some(&oneios_common::sha256_hex(&raw));
            for f in j.get("files").and_then(|f| f.as_array()).into_iter().flatten() {
                if let (Some(path), Some(sha)) = (f.get("path").and_then(|p| p.as_str()), f.get("sha256").and_then(|s| s.as_str())) {
                    runtime |= phone.get(&format!("runtime/{path}")).map(String::as_str) != Some(sha);
                }
            }
        }
        Ok((image, runtime))
    }

    fn stage(&mut self, adb: &Adb) -> Result<()> {
        if self.image_dir.is_none() && self.runtime_dir.is_none() {
            // the build step did not run: the same choices, without building
            self.image_dir = self.a.image.as_ref().map(PathBuf::from).or_else(|| Some(self.root.join("out/cycle/image")).filter(|d| d.is_dir()));
            self.runtime_dir = self.a.runtime.as_ref().map(PathBuf::from);
        }
        let before = Self::sums(&phone::sums_text(adb)?);
        let (image, runtime) = self.differences(&before)?;
        println!("  against the phone's sums: {}; the runtime {}", if image.is_empty() { "no image file differs".to_string() } else { format!("{} differ", image.join(", ")) }, match (&self.runtime_dir, runtime) {
            (None, _) => "is not given",
            (_, true) => "differs",
            _ => "is the same",
        });
        if !image.is_empty() {
            // only the files that differ, at their paths
            let part = self.root.join(format!("out/cycle/stage-{}", self.name));
            let _ = fs::remove_dir_all(&part);
            let _part_guard = TempDirGuard(part.clone());
            for rel in &image {
                let dst = part.join(rel);
                fs::create_dir_all(dst.parent().expect("a file's folder"))?;
                let src = self.image_dir.as_ref().expect("image files").join(rel);
                if fs::hard_link(&src, &dst).is_err() {
                    fs::copy(&src, &dst)?;
                }
            }
            let needs_manifest = image.iter().any(|rel| rel != "manifest.json" && !phone::is_session_config(rel));
            if needs_manifest && !image.iter().any(|rel| rel == "manifest.json") {
                // the files staged need their own entries in the set's manifest, or xnuhost refuses the set
                let (text, changed) = phone::manifest_for(adb, &part.display().to_string())?;
                fs::write(part.join("manifest.json"), text)?;
                println!("  manifest.json: the phone's, {}", if changed.is_empty() { "no entry changed".to_string() } else { format!("new entries: {}", changed.join(", ")) });
            }
            phone::stage(adb, "image", &part.display().to_string())?;
            let _ = fs::remove_dir_all(&part);
        }
        let n = phone::image_check(adb)?;
        println!("  image: manifest.json and the {n} files it lists agree");
        if runtime {
            phone::stage(adb, "runtime", &self.runtime_dir.as_ref().expect("a runtime").display().to_string())?;
        }
        // then the phone's sums against the local hashes
        let text = phone::sums_text(adb)?;
        fs::write(self.out.join("sums.txt"), &text)?;
        let after = Self::sums(&text);
        let (image, runtime) = self.differences(&after)?;
        if !image.is_empty() || runtime {
            bail!("after staging the phone's sums still differ from the local files: {}{}", image.join(", "), if runtime { " the runtime" } else { "" });
        }
        self.notes.push(format!("staged: kernel.kc {}, runtime {}", after.get("image/kernel.kc").map(|s| &s[..16]).unwrap_or("?"), after.get("conf:version").map(String::as_str).unwrap_or("?")));
        println!("  the phone's sums are the local files' (sums.txt)");
        if let Ok(Some((code, name))) = phone::installed_app(adb, phone::APP_ID) {
            self.notes.push(format!("app installed: {name} (versionCode {code})"));
        }
        Ok(())
    }

    // ------------------------------------------------------------ switch

    /// Before One UI is stopped: the way back must be there.
    fn way_back_ready(&self, adb: &Adb) -> Result<()> {
        adb.need_root()?;
        adb.refuse_in_session()?;
        let script = format!(
            "cd {STAGE} || {{ echo 'no stage'; exit 0; }}\n[ -f oneios_return.sh ] || echo 'oneios_return.sh is not staged'\n[ -f oneios_switch.sh ] || echo 'oneios_switch.sh is not staged'\n[ -f bin/oneios_root.sh ] || echo 'bin/oneios_root.sh is not staged'\n[ ! -e runtime.new ] || echo 'an import of a runtime is in progress (runtime.new)'\n[ ! -e image.new ] || echo 'an import of an image is in progress (image.new)'\n"
        );
        let wrong = adb.root_ok(&script, "the check of the way back")?;
        if !wrong.trim().is_empty() {
            bail!("no switch: {} (oneios-tool app stage-scripts stages the scripts)", wrong.trim().replace('\n', "; "));
        }
        let status = phone::root_status(adb)?;
        match status.iter().find(|l| l.starts_with("@@RESULT ready ")) {
            Some(line) if line.starts_with("@@RESULT ready 1") => Ok(()),
            Some(line) => bail!("no switch: the preflight refuses: {}", line.trim_start_matches("@@RESULT ready 0").trim()),
            None => bail!("no switch: oneios_root.sh status gave no ready line: {}", last_lines(&status.join("\n"), 2)),
        }
    }

    // ------------------------------------------------------------ watch and hold

    /// The repeatable Fold4 UI workload: unlock, page and Control Center swipes, app launch, then scrolls.
    fn exercise(&mut self, adb: &Adb, name: &'static str) -> Result<()> {
        if name == "settled" {
            self.wait_until_settled(adb)?;
        } else {
            if !self.markers.stage("SpringBoard") {
                println!("  waiting for SpringBoard before the {} exercise", name);
                if !self.wait_for_springboard(adb)? {
                    bail!("exercise: SpringBoard did not come up");
                }
            }
        }
        let start_line = self.log_lines(adb)?;
        let gestures = exercise_gestures();
        for (index, gesture) in gestures.iter().enumerate() {
            println!("  exercise {}: {}", index + 1, gesture_name(gesture));
            session::inject(adb, gesture)?;
            if index + 1 < gestures.len() && sleep_or_stop(Duration::from_secs(2)) {
                bail!("exercise stopped by Ctrl-C");
            }
        }
        let end_line = self.log_lines(adb)?;
        self.exercise_phases.push(ExercisePhase { name, start_line, end_line });
        Ok(())
    }

    /// Until SpringBoard appears, the session ends, Ctrl-C, or the ready timeout. Its first appearance is delayed
    /// by the 30-second process report, but it is still later than the first frame and avoids testing the lock
    /// screen while SpringBoard is still starting.
    fn wait_for_springboard(&mut self, adb: &Adb) -> Result<bool> {
        let start = Instant::now();
        loop {
            self.look(adb);
            if self.markers.stage("SpringBoard") {
                println!("  SpringBoard seen after {:.0} s", start.elapsed().as_secs_f64());
                return Ok(true);
            }
            if let Some(why) = self.ended() {
                self.notes.push(format!("exercise: {why} before SpringBoard"));
                return Ok(false);
            }
            if start.elapsed().as_secs() >= self.a.ready_timeout {
                self.notes.push(format!("exercise: no SpringBoard within {} s", self.a.ready_timeout));
                return Ok(false);
            }
            if sleep_or_stop(Duration::from_secs(2)) {
                self.notes.push("exercise: stopped by Ctrl-C".into());
                return Ok(false);
            }
        }
    }

    /// Wait through the extended startup transition before measuring settled input. SpringBoard's process marker
    /// can appear while its startup transition is still running, so the minimum wait is measured from the first
    /// frame instead.
    fn wait_until_settled(&mut self, adb: &Adb) -> Result<()> {
        if !self.markers.stage("SpringBoard") {
            println!("  waiting for SpringBoard before the settled exercise");
            if !self.wait_for_springboard(adb)? {
                bail!("settled exercise: SpringBoard did not come up");
            }
        }
        let deadline = settle_deadline(self.ready_at, Instant::now());
        let mut waited = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if waited {
                    println!("  startup transition settle time reached");
                }
                return Ok(());
            }
            waited = true;
            self.look(adb);
            if let Some(why) = self.ended() {
                bail!("settled exercise: {why} before startup settled");
            }
            if sleep_or_stop(remaining.min(Duration::from_secs(2))) {
                bail!("settled exercise: stopped by Ctrl-C");
            }
        }
    }

    fn log_lines(&self, adb: &Adb) -> Result<usize> {
        let ran = adb.root(&format!("wc -l < {STAGE}/session/xnuhost.log 2>/dev/null || echo 0"))?;
        Ok(ran.out.trim().parse().unwrap_or(0))
    }

    /// The log's new lines since the last look; the markers among them are printed. A failed look is not an error
    /// (adb drops while the framework stops).
    fn look(&mut self, adb: &Adb) {
        let log = format!("{STAGE}/session/xnuhost.log");
        let script = match self.switch_epoch {
            // a log older than this cycle's switch is the last session's: nothing of it counts
            Some(since) => format!(
                "[ -f {log} ] || exit 0\n[ \"$(stat -c %Z {log} 2>/dev/null || echo 0)\" -ge {since} ] || exit 0\ntail -n +{} {log} 2>/dev/null\n",
                self.lines_seen + 1
            ),
            None => format!("tail -n +{} {log} 2>/dev/null\n", self.lines_seen + 1),
        };
        let Ok(r) = adb.root(&script) else { return };
        if !r.ok() {
            return;
        }
        let since = self.switched.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
        // only whole lines count
        let whole = r.out.rfind('\n').map(|end| &r.out[..end]).unwrap_or("");
        for line in whole.lines() {
            self.lines_seen += 1;
            if let Some(mark) = self.markers.line(line) {
                let what = mark_name(&mark);
                println!("  +{since:5.0} s  {what:11} {line}");
                self.marker_times.push((since, format!("{what}: {line}")));
            }
        }
    }

    fn ended(&self) -> Option<&'static str> {
        if self.markers.found.iter().any(|(m, _)| *m == Mark::Panic) {
            return Some("a panic");
        }
        self.markers.found.iter().any(|(m, _)| *m == Mark::End).then_some("the session ended by itself")
    }

    /// Until the first frame, a panic, the session's own end, Ctrl-C or the time limit. Ok(true): ready.
    fn watch(&mut self, adb: &Adb) -> Result<bool> {
        let start = Instant::now();
        loop {
            self.look(adb);
            if self.markers.ready() {
                println!("  ready after {:.0} s", start.elapsed().as_secs_f64());
                self.ready_at = Some(Instant::now());
                return Ok(true);
            }
            if let Some(why) = self.ended() {
                self.notes.push(format!("watch: {why} before the first frame"));
                println!("  {why}: returning");
                return Ok(false);
            }
            if start.elapsed().as_secs() >= self.a.ready_timeout {
                self.notes.push(format!("watch: no first frame within {} s", self.a.ready_timeout));
                println!("  no first frame within {} s: returning", self.a.ready_timeout);
                return Ok(false);
            }
            if sleep_or_stop(Duration::from_secs(2)) {
                self.notes.push("watch: stopped by Ctrl-C".into());
                return Ok(false);
            }
        }
    }

    /// Keep the session: `--hold S` seconds, or until Ctrl-C. Ok(false): leave it open (Ctrl-C with --stay).
    fn hold(&mut self, adb: &Adb) -> Result<bool> {
        let start = Instant::now();
        match self.a.hold {
            Some(s) => println!("  holding the session for {s} s (Ctrl-C returns{})", if self.a.stay { "; with --stay it leaves the session open" } else { "" }),
            None => println!("  holding the session until Ctrl-C{}", if self.a.stay { " (--stay: the session is left open)" } else { " (which returns to One UI)" }),
        }
        loop {
            if self.a.hold.is_some_and(|s| start.elapsed().as_secs() >= s) {
                return Ok(true);
            }
            if sleep_or_stop(Duration::from_secs(2)) {
                self.notes.push(format!("hold: Ctrl-C after {} s", start.elapsed().as_secs()));
                return Ok(!self.a.stay);
            }
            self.look(adb);
            if let Some(why) = self.ended() {
                self.notes.push(format!("hold: {why} after {} s", start.elapsed().as_secs()));
                println!("  {why}: returning");
                return Ok(true);
            }
        }
    }

    // ------------------------------------------------------------ collect

    /// The collected xnuhost log as a boot summary and performance tables.
    fn analysis(&self) -> Result<()> {
        let path = self.out.join("xnuhost.log");
        let log = oneios_log::parse::load(&path)?;
        let mut text = "# OneiOS analysis\n\n".to_string();
        text.push_str(&oneios_log::summary::report(&log, oneios_log::summary::Window::default(), false));
        let (tables, notes) = oneios_log::reports::perf(&log);
        text.push_str("\n# Performance\n\n");
        text.push_str(&oneios_log::table::render(&tables, &notes, oneios_log::table::Format::Text));
        fs::write(self.out.join("analysis.md"), text).context("analysis.md")?;
        for phase in &self.exercise_phases {
            let report = if phase.name == "settled" {
                settled_exercise_report(&log, phase.start_line, phase.end_line)
            } else {
                exercise_report(&log, phase.start_line, phase.end_line)
            };
            let file = if phase.name == "settled" { "settled-exercise.md" } else { "exercise.md" };
            fs::write(self.out.join(file), report).with_context(|| file)?;
        }
        Ok(())
    }

    fn collect(&mut self, adb: &Adb) -> Result<()> {
        for (name, file) in [("xnuhost.log", "session/xnuhost.log"), ("switch.log", "switch.log"), ("return.log", "return.log"), ("return.outcome", "return.outcome")] {
            // the last 2000 lines of the fork's own logs, the whole session log
            let cmd = if name == "xnuhost.log" || name == "return.outcome" { adb.root_cmd(&format!("cat {STAGE}/{file}")) } else { adb.root_cmd(&format!("tail -n 2000 {STAGE}/{file}")) };
            let mut child = adb.exec_out(&cmd)?;
            let mut out = fs::File::create(self.out.join(name))?;
            std::io::copy(child.stdout.as_mut().expect("piped"), &mut out)?;
            let ok = child.wait()?.success();
            println!("  {name}: {} bytes{}", out.metadata()?.len(), if ok { "" } else { " (not there)" });
        }
        self.analysis()?;
        println!("  analysis.md: the boot summary and performance tables");
        for phase in &self.exercise_phases {
            let file = if phase.name == "settled" { "settled-exercise.md" } else { "exercise.md" };
            println!("  {file}: the ten gestures and the guest's response after each touch");
        }
        if !self.out.join("sums.txt").exists() && !adb.session_open().unwrap_or(true) {
            if let Ok(text) = phone::sums_text(adb) {
                fs::write(self.out.join("sums.txt"), text)?;
            }
        }
        if self.a.pull_data {
            // with ioslog: boots, checks, and health into this folder's ioslog-health.txt
            let data_img = self.out.join("data.img");
            pull::pull_data(adb, &data_img.display().to_string(), &pull::Options { ioslog: true, ..Default::default() })?;
            if !self.a.keep_data && data_img.exists() && fs::remove_file(&data_img).is_ok() {
                println!("  cleanup: removed data.img after writing ioslog-health.txt (--keep-data to keep)");
            }
        } else {
            // no copy in this run: the Data store's copy an earlier run of this name left here, else iOS's log as
            // text (`ioslog show -o`)
            match ["data.img", "ioslog.txt"].iter().map(|name| self.out.join(name)).find(|path| path.is_file()) {
                Some(source) => pull::ioslog_health(&source.display().to_string(), &self.out)?,
                None => println!(
                    "  {}: not written: this folder has no data.img (--pull-data copies the Data store) and no ioslog.txt (iOS's log as text, `oneios-tool ioslog show SOURCE --boot last -o`)",
                    pull::HEALTH_FILE
                ),
            }
        }
        Ok(())
    }

    /// summary.md's part with iOS's own counts: the head and the kinds' lines of this folder's ioslog-health.txt
    /// (the collect step's, of this run or of an earlier one of this name). Empty when the folder has none.
    fn health(&self) -> String {
        let Ok(report) = fs::read_to_string(self.out.join(pull::HEALTH_FILE)) else { return String::new() };
        let mut s = format!("\n## iOS's log: hangs, kills and timeouts (`ioslog health`; `{}` has the details)\n\n```\n", pull::HEALTH_FILE);
        s += report.lines().next().unwrap_or_default();
        s.push('\n');
        for line in oneios_ioslog::health::summary_of(&report) {
            s += &line;
            s.push('\n');
        }
        s + "```\n"
    }

    /// The summary's result: from the same step results as its Steps table (a step that failed is named, with its
    /// reason), and what stopped the cycle. "Every step ended well" only when the table has no failed step.
    fn result_line(&self, result: &Result<()>) -> String {
        let stopped = result.as_ref().err().map(|e| format!("{e:#}"));
        let failed: Vec<String> = self
            .times
            .iter()
            .filter_map(|(step, _, how)| how.strip_prefix("failed: ").map(|why| (step, why)))
            // the reason that stopped the cycle is not said twice
            .map(|(step, why)| if stopped.as_deref() == Some(why) { step.clone() } else { format!("{step} ({why})") })
            .collect();
        let mut parts = Vec::new();
        if let Some(why) = &stopped {
            parts.push(format!("**stopped**: {why}"));
        }
        if !failed.is_empty() {
            parts.push(format!("**failed {}**: {}", if failed.len() == 1 { "step" } else { "steps" }, failed.join("; ")));
        }
        if parts.is_empty() {
            "every step that ran ended well".to_string()
        } else {
            parts.join("; ")
        }
    }

    /// The markers of a run that did not watch (the watch ran in an earlier run of this name, or not at all): read
    /// from the collect step's copy of the session's log, else from the phone's session log by its name. Returns the
    /// marker lines, the markers, and where they were read from (empty: no log could be read).
    fn saved_markers(&self, adb: Option<&Adb>) -> (Vec<String>, Markers, String) {
        let (text, from) = match fs::read(self.out.join("xnuhost.log")).ok().filter(|text| !text.is_empty()) {
            Some(text) => (text, "`xnuhost.log` in this folder (the collect step's copy of the phone's `session/xnuhost.log`)".to_string()),
            None => match adb.and_then(|adb| adb.root(&format!("cat {STAGE}/session/xnuhost.log\n")).ok()).filter(|r| r.ok() && !r.out.is_empty()) {
                Some(r) => (r.out.into_bytes(), "the phone's `session/xnuhost.log` (`oneios-tool phone log --file xnuhost`; this folder has no copy of it)".to_string()),
                None => return (Vec::new(), Markers::default(), String::new()),
            },
        };
        let mut markers = Markers::default();
        let mut lines = Vec::new();
        for line in String::from_utf8_lossy(&text).lines() {
            if let Some(mark) = markers.line(line) {
                lines.push(format!("{}: {line}", mark_name(&mark)));
            }
        }
        (lines, markers, from)
    }

    fn summary(&self, result: &Result<()>, adb: Option<&Adb>) -> Result<()> {
        let mut s = format!("# Cycle {}\n\n", self.name);
        let (date, time) = local_date_time();
        s += &format!("- written {date} {time} by oneios-tool cycle; the result: {}\n", self.result_line(result));
        let commit = Command::new("git").arg("-C").arg(&self.root).args(["rev-parse", "--short", "HEAD"]).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        s += &format!("- OneiOS checkout: {} at {commit}\n", self.root.display());
        s += "\n## Versions and hashes\n\n";
        for note in &self.notes {
            s += &format!("- {note}\n");
        }
        if let Ok(sums) = fs::read_to_string(self.out.join("sums.txt")) {
            s += "\nThe phone's sums (`phone sums`, after staging):\n\n```\n";
            s += &sums;
            s += "```\n";
        }
        s += "\n## Steps\n\n| Step | Seconds | Result |\n|---|---|---|\n";
        for (step, seconds, how) in &self.times {
            s += &format!("| {step} | {seconds:.1} | {how} |\n");
        }
        let saved;
        let found = if self.watched {
            s += "\n## Markers (seconds after the switch was asked)\n\n";
            if self.marker_times.is_empty() {
                s += "none seen\n";
            }
            for (t, line) in &self.marker_times {
                s += &format!("- +{t:.0} s {line}\n");
            }
            &self.markers.found
        } else {
            // this run did not watch the boot: what it saw (nothing, or what a hold read) is not the boot's markers
            let (lines, markers, from) = self.saved_markers(adb);
            if from.is_empty() {
                s += "\n## Markers\n\nThe watch step did not run in this run, and no session log could be read (no `xnuhost.log` in this folder, none on the phone): no markers.\n";
            } else {
                s += &format!("\n## Markers (the stamps are the log's own)\n\nThe watch step did not run in this run (the boot was watched by an earlier run, or not at all): the markers were read from {from}.\n\n");
                if lines.is_empty() {
                    s += "none in that log\n";
                }
                for line in &lines {
                    s += &format!("- {line}\n");
                }
            }
            saved = markers;
            &saved.found
        };
        let panics: Vec<&String> = found.iter().filter(|(m, _)| *m == Mark::Panic).map(|(_, l)| l).collect();
        s += &format!("\n## Panics\n\n{}\n", if panics.is_empty() { "none".to_string() } else { panics.iter().map(|l| format!("- `{l}`")).collect::<Vec<_>>().join("\n") });
        s += &format!("\n## The way back\n\n{}\n", if self.way_back.is_empty() { "no return was made by this cycle" } else { &self.way_back });
        s += &self.health();
        fs::write(self.out.join("summary.md"), s).context("summary.md")
    }

    // ------------------------------------------------------------ the steps in order

    fn timed(&mut self, step: &str, start: Instant, result: &Result<()>) {
        let how = match result {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("failed: {e:#}"),
        };
        self.times.push((step.to_string(), start.elapsed().as_secs_f64(), how));
    }

    fn run(&mut self, steps: &[&str]) -> Result<()> {
        let on = |step: &str| steps.contains(&step);
        let phone_steps = ["stage", "switch", "watch", "hold", "return", "collect"].iter().any(|s| on(s));
        if on("build") {
            println!("== build");
            let start = Instant::now();
            let r = self.build();
            self.timed("build", start, &r);
            r?;
        }
        if on("tests") {
            println!("== tests");
            let start = Instant::now();
            let r = if self.a.tests { self.job("cycle-tests", &["runtime/host-tests.sh".to_string()]) } else {
                self.say("tests: not asked (--tests runs runtime/host-tests.sh)");
                Ok(())
            };
            self.timed("tests", start, &r);
            r?;
        }
        if !phone_steps {
            return Ok(());
        }
        if self.dry {
            for (step, what) in [
                ("stage", "phone sums; stage image (only the files whose sha256 differs) and stage runtime (when a file of it differs); phone sums again, which must equal the local hashes"),
                ("switch", "check the way back (root, no session, the return script staged, no import in progress, the preflight says ready), then phone switch with the installed app's versionCode"),
                ("watch", "read session/xnuhost.log's new lines every 2 s and print the markers (kernel, launchd, backboardd, SpringBoard, the first frame, a panic); return on a panic or after --ready-timeout without the first frame"),
                ("hold", "keep the session for --hold seconds, or until Ctrl-C (which returns unless --stay)"),
                ("return", "write session/return.request and wait for One UI's restore line"),
                ("collect", "xnuhost.log, switch.log, return.log, return.outcome, sums.txt and summary.md into the session's folder (--pull-data: also the Data store and ioslog; --pull-log: iOS's log was pulled before the return); ioslog-health.txt (iOS's hangs, kills and timeouts) from the folder's data.img or ioslog.txt; summary.md names every step that failed, and a run that did not watch reads the markers from the saved xnuhost.log"),
            ] {
                if on(step) {
                    println!("== {step}\nwould: {what}");
                }
            }
            if self.a.exercise && on("watch") {
            println!("== exercise\nwould: wait for SpringBoard, then inject the repeatable ten-gesture UI exercise");
                for (index, gesture) in exercise_gestures().iter().enumerate() {
                    println!("would: exercise {}: {}", index + 1, gesture_name(gesture));
                }
            }
            if self.a.settled_exercise && on("hold") {
                println!("== settled exercise\nwould: inject the repeatable ten-gesture UI exercise after the hold");
                for (index, gesture) in exercise_gestures().iter().enumerate() {
                    println!("would: settled exercise {}: {}", index + 1, gesture_name(gesture));
                }
            }
            if self.a.pull_log && on("watch") {
                println!("== pull log\nwould: pull iOS's log as text before returning, then write its health, keyboard and haptics reports");
            }
            println!("would write: {}", self.out.display());
            return Ok(());
        }
        fs::create_dir_all(&self.out).with_context(|| self.out.display().to_string())?;
        let _lock = phone_lock(&self.root, &self.name)?;
        let adb = Adb::connect(self.a.serial.as_deref())?;
        println!("phone: {} (the lock is taken); the logs go to {}", adb.serial, self.out.display());
        let result = self.phone_steps(&adb, steps);
        let outcome = if on("collect") {
            println!("== collect");
            let start = Instant::now();
            let r = self.collect(&adb);
            self.timed("collect", start, &r);
            if let Err(e) = &r {
                eprintln!("collect: {e:#}");
            }
            self.summary(&result, Some(&adb))?;
            println!("  summary.md in {}", self.out.display());
            // a collect that failed fails the cycle, as any other step does
            result.and(r.map_err(|e| anyhow!("collect: {e:#}")))
        } else {
            result
        };
        if on("stage") && !self.dry && !self.a.keep_data {
            cleanup_owned_dirs(&self.root, self.owned_runtime_dir.as_deref(), self.owned_image_dir.as_deref());
        }
        outcome
    }

    fn phone_steps(&mut self, adb: &Adb, steps: &[&str]) -> Result<()> {
        let on = |step: &str| steps.contains(&step);
        if on("stage") {
            println!("== stage");
            let start = Instant::now();
            let r = self.stage(adb);
            self.timed("stage", start, &r);
            r?;
        }
        if on("switch") {
            println!("== switch");
            let start = Instant::now();
            let r = self.way_back_ready(adb).and_then(|()| {
                self.switch_epoch = Some(phone::phone_epoch(adb)?);
                phone::switch(adb, None).map(|_| ())
            });
            self.timed("switch", start, &r);
            r?;
            self.switched = Some(start);
        }
        // from here on a session may be open: whatever happens, the way back is taken (unless --stay left it open)
        let mut back = true;
        let mut failure = None;
        let mut held = false;
        if on("watch") {
            println!("== watch");
            let start = Instant::now();
            let r = self.watch(adb);
            self.watched = true;
            // a boot that did not get ready is a failed watch in the Steps table too
            let ended = match &r {
                Ok(true) => Ok(()),
                Ok(false) => Err(anyhow!("the boot did not reach its first frame ({})", self.notes.last().cloned().unwrap_or_default())),
                Err(e) => Err(anyhow!("{e:#}")),
            };
            self.timed("watch", start, &ended);
            match ended {
                Ok(()) => {
                    if self.a.exercise {
                        println!("== exercise");
                        let start = Instant::now();
                        let r = self.exercise(adb, "startup");
                        self.timed("exercise", start, &r);
                        if let Err(e) = r {
                            failure = Some(e);
                        }
                    }
                    if failure.is_none() && on("hold") {
                        println!("== hold");
                        let start = Instant::now();
                        back = self.hold(adb).unwrap_or(true);
                        self.timed("hold", start, &Ok(()));
                        held = true;
                    }
                }
                Err(e) => failure = Some(e),
            }
        } else if on("hold") {
            println!("== hold");
            let start = Instant::now();
            back = self.hold(adb).unwrap_or(true);
            self.timed("hold", start, &Ok(()));
            held = true;
        }
        if self.a.settled_exercise && failure.is_none() && held {
            println!("== settled exercise");
            let start = Instant::now();
            let r = self.exercise(adb, "settled");
            self.timed("settled exercise", start, &r);
            if let Err(e) = r {
                failure = Some(e);
            }
        }
        let mut pull_log_error = None;
        if self.a.pull_log {
            println!("== pull log");
            let start = Instant::now();
            let result = crate::pulllog::pull_log(adb, &self.out.display().to_string(), "last", false, false);
            self.timed("pull log", start, &result);
            if let Err(error) = result {
                pull_log_error = Some(error);
            }
        }
        if on("return") && back {
            println!("== return");
            let start = Instant::now();
            let r = phone::return_to_one_ui(adb, &format!("oneios-tool cycle {}", self.name), 180);
            let outcome = adb.root(&format!("cat {STAGE}/return.outcome\n")).map(|r| r.out.trim().to_string()).unwrap_or_default();
            match &r {
                Ok(phone::Returned::Restored(seconds, line)) => {
                    self.way_back = format!("{line} ({seconds} s after the request); return.outcome: {outcome}");
                    println!("  {}", self.way_back);
                }
                Ok(phone::Returned::Nothing) => {
                    self.way_back = format!("no session was open when the return was due; return.outcome: {outcome}");
                    println!("  {}", self.way_back);
                }
                Err(e) => self.way_back = format!("**the return did not finish**: {e:#}"),
            }
            let r = r.map(|_| ());
            self.timed("return", start, &r);
            r?;
        } else if !back {
            self.way_back = "the session was left open (--stay): end it with oneios-tool phone return".into();
            println!("  {}", self.way_back);
        }
        if pull_log_error.is_some() && !adb.session_open().unwrap_or(true) {
            println!("== pull log after return");
            let start = Instant::now();
            let result = crate::pulllog::pull_log(adb, &self.out.display().to_string(), "last", false, false);
            self.timed("pull log after return", start, &result);
            pull_log_error = result.err();
        }
        if let Some(error) = pull_log_error {
            if failure.is_none() {
                failure = Some(error);
            }
        }
        match failure {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// A marker's name in the watch's lines and in the summary.
fn mark_name(mark: &Mark) -> String {
    match mark {
        Mark::Stage(name) => (*name).to_string(),
        Mark::Panic => "PANIC".to_string(),
        Mark::End => "end".to_string(),
    }
}

fn gesture_name(gesture: &session::Gesture) -> String {
    match gesture {
        session::Gesture::Tap { x, y } => format!("tap {x} {y}"),
        session::Gesture::Swipe { x1, y1, x2, y2, steps, ms } => format!("swipe {x1} {y1} {x2} {y2} ({steps} steps, {ms} ms)"),
    }
}

fn settle_deadline(ready_at: Option<Instant>, now: Instant) -> Instant {
    ready_at.unwrap_or(now) + Duration::from_secs(SETTLE_MIN_SECS)
}

fn exercise_gestures() -> Vec<session::Gesture> {
    use session::Gesture::{Swipe, Tap};
    vec![
        Swipe { x1: 50.0, y1: 92.0, x2: 50.0, y2: 20.0, steps: 12, ms: 200 },
        Swipe { x1: 85.0, y1: 50.0, x2: 15.0, y2: 50.0, steps: 12, ms: 200 },
        Swipe { x1: 15.0, y1: 50.0, x2: 85.0, y2: 50.0, steps: 12, ms: 200 },
        Swipe { x1: 85.0, y1: 4.0, x2: 85.0, y2: 45.0, steps: 12, ms: 200 },
        Swipe { x1: 50.0, y1: 92.0, x2: 50.0, y2: 25.0, steps: 12, ms: 200 },
        Tap { x: 25.0, y: 25.0 },
        Swipe { x1: 50.0, y1: 75.0, x2: 50.0, y2: 25.0, steps: 12, ms: 200 },
        Swipe { x1: 50.0, y1: 75.0, x2: 50.0, y2: 25.0, steps: 12, ms: 200 },
        Swipe { x1: 50.0, y1: 75.0, x2: 50.0, y2: 25.0, steps: 12, ms: 200 },
        Swipe { x1: 50.0, y1: 92.0, x2: 50.0, y2: 25.0, steps: 12, ms: 200 },
    ]
}

/// Runs the repeatable Fold4 UI workload in an open session. The cycle uses the same function before and after its
/// hold; this entry point makes the workload available without starting another session.
pub fn exercise_now(adb: &Adb) -> Result<()> {
    let start_line = exercise_log_lines(adb)?;
    let gestures = exercise_gestures();
    for (index, gesture) in gestures.iter().enumerate() {
        println!("exercise {}: {}", index + 1, gesture_name(gesture));
        session::inject(adb, gesture)?;
        if index + 1 < gestures.len() && sleep_or_stop(Duration::from_secs(2)) {
            bail!("exercise stopped by Ctrl-C");
        }
    }
    let end_line = exercise_log_lines(adb)?;
    let text = adb.root_ok(
        &format!("cat {STAGE}/session/xnuhost.log"),
        "reading the session log for the exercise report",
    )?;
    let log = oneios_log::parse::parse("xnuhost.log", text.as_bytes());
    print!("{}", exercise_summary(&log, start_line, end_line));
    Ok(())
}

fn exercise_log_lines(adb: &Adb) -> Result<usize> {
    let ran = adb.root(&format!("wc -l < {STAGE}/session/xnuhost.log 2>/dev/null || echo 0"))?;
    Ok(ran.out.trim().parse().unwrap_or(0))
}

fn exercise_gesture_role(index: usize) -> &'static str {
    [
        "unlock",
        "home page left",
        "home page right",
        "Control Center open",
        "Control Center dismiss",
        "app open",
        "scroll 1",
        "scroll 2",
        "scroll 3",
        "app close",
    ][index]
}

fn exercise_phase_log(log: &oneios_log::parse::Log, start_line: usize, end_line: usize) -> oneios_log::parse::Log {
    oneios_log::parse::Log {
        path: log.path.clone(),
        lines: end_line.saturating_sub(start_line),
        recs: log
            .recs
            .iter()
            .filter(|rec| rec.line > start_line && rec.line <= end_line)
            .cloned()
            .collect(),
    }
}

fn gesture_response(text: &str) -> String {
    if let Some(value) = text
        .split("the guest's next frame ")
        .nth(1)
        .and_then(|tail| tail.split_whitespace().next())
        .and_then(|value| value.parse::<f64>().ok())
    {
        return format!("{value:.1} ms");
    }
    if text.contains("NO guest frame from the touch-down to the lift") || text.contains("no guest frame after the touch-down") {
        return "no frame before lift".to_string();
    }
    "not measured".to_string()
}

fn gesture_latency(text: &str) -> Option<f64> {
    text.split("the guest's next frame ")
        .nth(1)
        .and_then(|tail| tail.split_whitespace().next())
        .and_then(|value| value.parse::<f64>().ok())
}

fn gesture_response_table(responses: &[String]) -> String {
    let mut out = "| # | action | touch-to-frame |\n|---:|---|---|\n".to_string();
    for index in 0..exercise_gestures().len() {
        let response = responses.get(index).map(String::as_str).unwrap_or("not measured");
        out.push_str(&format!("| {} | {} | {response} |\n", index + 1, exercise_gesture_role(index)));
    }
    out
}

fn exercise_summary(log: &oneios_log::parse::Log, start_line: usize, end_line: usize) -> String {
    let phase_log = exercise_phase_log(log, start_line, end_line);
    let records: Vec<&str> = phase_log
        .recs
        .iter()
        .filter(|rec| rec.text.starts_with("input: touch: "))
        .map(|rec| rec.text.as_str())
        .collect();
    let mut latencies = Vec::new();
    let mut missing = 0;
    for text in &records {
        if let Some(value) = gesture_latency(text) {
            latencies.push(value);
        } else if gesture_response(text) == "no frame before lift" {
            missing += 1;
        }
    }
    latencies.sort_by(f64::total_cmp);
    let percentile = |fraction: f64| {
        latencies
            .get(((latencies.len() as f64 * fraction).ceil() as usize).saturating_sub(1))
            .copied()
    };
    let mut out = "\nExercise response\n".to_string();
    out.push_str(&format!(
        "- frames measured: {} of {} gestures; {missing} had no frame before lift\n",
        latencies.len(),
        records.len()
    ));
    if let Some(value) = percentile(0.50) {
        out.push_str(&format!("- touch-to-frame: p50 {value:.1} ms"));
        if let Some(value) = percentile(0.95) {
            out.push_str(&format!(", p95 {value:.1} ms"));
        }
        if let Some(value) = latencies.last() {
            out.push_str(&format!(", max {value:.1} ms"));
        }
        out.push('\n');
    }
    let responses: Vec<String> = records.iter().map(|text| gesture_response(text)).collect();
    out.push('\n');
    out.push_str(&gesture_response_table(&responses));
    out
}

/// The repeatable exercise and the log's touch-to-frame answers. The timeline keeps each touch's time, frame count,
/// response time (or the missing frame), and any display swap that held the answer.
fn exercise_report(log: &oneios_log::parse::Log, start_line: usize, end_line: usize) -> String {
    let phase_log = exercise_phase_log(log, start_line, end_line);
    let responses: Vec<String> = phase_log
        .recs
        .iter()
        .filter(|rec| rec.text.starts_with("input: touch: "))
        .map(|rec| gesture_response(&rec.text))
        .collect();
    let mut out = "# Fold4 UI exercise\n\n## Gestures\n\n".to_string();
    for (index, gesture) in exercise_gestures().iter().enumerate() {
        out.push_str(&format!("{}. {} — {}\n", index + 1, exercise_gesture_role(index), gesture_name(gesture)));
    }
    out.push_str("\n## Per-gesture response\n\n");
    out.push_str(&gesture_response_table(&responses));
    out.push_str("\n## Guest response\n\n");
    out.push_str(&oneios_log::timeline::report(&phase_log).replacen(&phase_log.path, "xnuhost.log", 1));
    out
}

fn settled_exercise_report(log: &oneios_log::parse::Log, start_line: usize, end_line: usize) -> String {
    let phase_log = exercise_phase_log(log, start_line, end_line);
    let recs = phase_log.recs.clone();
    let mut latencies = Vec::new();
    let mut missing = 0;
    let mut unmeasured = 0;
    for rec in &recs {
        if !rec.text.starts_with("input: touch: ") {
            continue;
        }
        if let Some(value) = gesture_latency(&rec.text) {
            latencies.push(value);
        } else if gesture_response(&rec.text) == "no frame before lift" {
            missing += 1;
        } else {
            unmeasured += 1;
        }
    }
    latencies.sort_by(f64::total_cmp);
    let percentile = |fraction: f64| latencies.get(((latencies.len() as f64 * fraction).ceil() as usize).saturating_sub(1)).copied();
    let mut out = "# Fold4 settled UI exercise\n\n".to_string();
    let gestures = latencies.len() + missing + unmeasured;
    out.push_str(&format!(
        "- responses: {} of {} gestures drew a frame; {} had no frame before lift; {} were not measured\n",
        latencies.len(),
        gestures,
        missing,
        unmeasured
    ));
    if let Some(value) = percentile(0.50) {
        out.push_str(&format!("- frame latency: p50 {value:.1} ms"));
        if let Some(value) = percentile(0.95) {
            out.push_str(&format!(", p95 {value:.1} ms"));
        }
        if let Some(value) = latencies.last() {
            out.push_str(&format!(", max {value:.1} ms"));
        }
        out.push('\n');
    }
    out.push_str("\n## Gestures\n\n");
    for (index, gesture) in exercise_gestures().iter().enumerate() {
        out.push_str(&format!("{}. {} — {}\n", index + 1, exercise_gesture_role(index), gesture_name(gesture)));
    }
    let responses: Vec<String> = recs
        .iter()
        .filter(|rec| rec.text.starts_with("input: touch: "))
        .map(|rec| gesture_response(&rec.text))
        .collect();
    out.push_str("\n## Per-gesture response\n\n");
    out.push_str(&gesture_response_table(&responses));
    out.push_str("\n## Guest response\n\n");
    out.push_str(&oneios_log::timeline::report(&phase_log).replacen(&phase_log.path, "xnuhost.log", 1));
    out
}

pub fn main(a: Args) -> i32 {
    let run = || -> Result<()> {
        for s in a.only.iter().chain(&a.skip) {
            if !STEPS.contains(&s.as_str()) {
                bail!("{s} is not a step ({})", STEPS.join(", "));
            }
        }
        let steps: Vec<&str> = STEPS.iter().copied().filter(|s| (a.only.is_empty() || a.only.iter().any(|o| o == s)) && !a.skip.iter().any(|k| k == s)).collect();
        if a.exercise && !steps.contains(&"watch") {
            bail!("--exercise needs the watch step");
        }
        if a.settled_exercise && !steps.contains(&"hold") {
            bail!("--settled-exercise needs the hold step");
        }
        if a.pull_log && !steps.contains(&"watch") {
            bail!("--pull-log needs the watch step");
        }
        let root = repo_root()?;
        let (date, time) = local_date_time();
        let name = a.name.clone().unwrap_or_else(|| format!("cycle-{time}"));
        crate::adb::plain(&name, "the session's name")?;
        let out = root.join("out/session-logs").join(date).join(&name);
        catch_stop();
        println!("cycle {name}: {}{}", steps.join(", "), if a.dry_run { " (dry run: nothing is built, the phone is not touched)" } else { "" });
        let mut c = Cycle { a: &a, root, name, out, dry: a.dry_run, times: Vec::new(), notes: Vec::new(), markers: Markers::default(), marker_times: Vec::new(), watched: false, lines_seen: 0, switched: None, ready_at: None, switch_epoch: None, runtime_dir: None, image_dir: None, owned_runtime_dir: None, owned_image_dir: None, way_back: String::new(), exercise_phases: Vec::new() };
        let result = c.run(&steps);
        if stopped() && result.is_ok() {
            println!("cycle: ended by Ctrl-C");
        }
        result
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("oneios-tool cycle: {e:#}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{exercise_gestures, exercise_report, exercise_summary, gesture_name, settle_deadline, settled_exercise_report};
    use std::fs;
    use std::time::{Duration, Instant};

    #[test]
    fn exercise_is_the_repeatable_ten_gesture_fold4_workload() {
        let names: Vec<String> = exercise_gestures().iter().map(gesture_name).collect();
        assert_eq!(names.len(), 10);
        assert_eq!(names[0], "swipe 50 92 50 20 (12 steps, 200 ms)");
        assert_eq!(names[1], "swipe 85 50 15 50 (12 steps, 200 ms)");
        assert_eq!(names[2], "swipe 15 50 85 50 (12 steps, 200 ms)");
        assert_eq!(names[3], "swipe 85 4 85 45 (12 steps, 200 ms)");
        assert_eq!(names[4], "swipe 50 92 50 25 (12 steps, 200 ms)");
        assert_eq!(names[5], "tap 25 25");
        assert_eq!(names[6], "swipe 50 75 50 25 (12 steps, 200 ms)");
        assert_eq!(names[7], "swipe 50 75 50 25 (12 steps, 200 ms)");
        assert_eq!(names[8], "swipe 50 75 50 25 (12 steps, 200 ms)");
        assert_eq!(names[9], "swipe 50 92 50 25 (12 steps, 200 ms)");
    }

    #[test]
    fn settle_deadline_uses_the_first_frame() {
        let now = Instant::now();
        let ready = now + Duration::from_secs(10);
        assert_eq!(settle_deadline(Some(ready), now), ready + Duration::from_secs(120));
        assert_eq!(settle_deadline(None, now), now + Duration::from_secs(120));
    }

    #[test]
    fn exercise_report_keeps_the_touch_to_frame_answer() {
        let log = oneios_log::parse::Log {
            path: "test.log".to_string(),
            lines: 1,
            recs: vec![oneios_log::parse::Rec {
                line: 1,
                time: Some(1.0),
                src: oneios_log::parse::Src::Host('I'),
                text: "input: touch: 10 frames in 100 ms, 1 contact; the guest's next frame 12.5 ms after the touch-down".to_string(),
                appended: false,
                head_cut: false,
                tail_cut: false,
            }],
        };
        let report = exercise_report(&log, 0, 1);
        assert!(report.contains("1. unlock — swipe 50 92 50 20 (12 steps, 200 ms)"), "{report}");
        assert!(report.contains("| 1 | unlock | 12.5 ms |"), "{report}");
        assert!(report.contains("| 6 | app open | not measured |"), "{report}");
        assert!(report.contains("| 10 | app close | not measured |"), "{report}");
        assert!(!report.contains("test.log"), "{report}");
    }

    #[test]
    fn standalone_exercise_summary_reports_latency_and_each_action() {
        let log = oneios_log::parse::Log {
            path: "test.log".to_string(),
            lines: 2,
            recs: vec![
                oneios_log::parse::Rec {
                    line: 1,
                    time: Some(1.0),
                    src: oneios_log::parse::Src::Host('I'),
                    text: "input: touch: 10 frames in 100 ms, 1 contact; the guest's next frame 12.5 ms after the touch-down".to_string(),
                    appended: false,
                    head_cut: false,
                    tail_cut: false,
                },
                oneios_log::parse::Rec {
                    line: 2,
                    time: Some(2.0),
                    src: oneios_log::parse::Src::Host('I'),
                    text: "input: touch: 10 frames in 100 ms, 1 contact; no guest frame after the touch-down".to_string(),
                    appended: false,
                    head_cut: false,
                    tail_cut: false,
                },
            ],
        };
        let report = exercise_summary(&log, 0, 2);
        assert!(report.contains("frames measured: 1 of 2 gestures; 1 had no frame before lift"), "{report}");
        assert!(report.contains("touch-to-frame: p50 12.5 ms"), "{report}");
        assert!(report.contains("| 1 | unlock | 12.5 ms |"), "{report}");
        assert!(report.contains("| 2 | home page left | no frame before lift |"), "{report}");
    }

    #[test]
    fn settled_exercise_report_separates_frame_answers_from_missing_frames() {
        let log = oneios_log::parse::Log {
            path: "test.log".to_string(),
            lines: 4,
            recs: vec![
                oneios_log::parse::Rec {
                    line: 1,
                    time: Some(1.0),
                    src: oneios_log::parse::Src::Host('I'),
                    text: "input: touch: 10 frames in 100 ms, 1 contact; the guest's next frame 12.5 ms after the touch-down".to_string(),
                    appended: false,
                    head_cut: false,
                    tail_cut: false,
                },
                oneios_log::parse::Rec {
                    line: 2,
                    time: Some(2.0),
                    src: oneios_log::parse::Src::Host('I'),
                    text: "input: touch: 10 frames in 100 ms, 1 contact; no guest frame after the touch-down".to_string(),
                    appended: false,
                    head_cut: false,
                    tail_cut: false,
                },
                oneios_log::parse::Rec {
                    line: 3,
                    time: Some(3.0),
                    src: oneios_log::parse::Src::Host('I'),
                    text: "input: touch: 10 frames in 100 ms, 1 contact; the screen was not still at the touch-down".to_string(),
                    appended: false,
                    head_cut: false,
                    tail_cut: false,
                },
                oneios_log::parse::Rec {
                    line: 4,
                    time: Some(4.0),
                    src: oneios_log::parse::Src::Host('I'),
                    text: "input: touch: 10 frames in 100 ms, 1 contact; the guest's next frame 20.0 ms after the touch-down".to_string(),
                    appended: false,
                    head_cut: false,
                    tail_cut: false,
                },
            ],
        };
        let report = settled_exercise_report(&log, 0, 4);
        assert!(report.contains("responses: 2 of 4 gestures drew a frame; 1 had no frame before lift; 1 were not measured"), "{report}");
        assert!(report.contains("p50 12.5 ms"), "{report}");
        assert!(report.contains("| 1 | unlock | 12.5 ms |"), "{report}");
        assert!(report.contains("| 2 | home page left | no frame before lift |"), "{report}");
        assert!(report.contains("| 3 | home page right | not measured |"), "{report}");
        assert!(report.contains("| 4 | Control Center open | 20.0 ms |"), "{report}");
    }

    #[test]
    fn cleanup_owned_dirs_removes_cycle_scratch_and_empty_parent_without_touching_external() {
        let root = std::env::temp_dir().join(format!("oneios-cycle-cleanup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let runtime_dir = root.join("out/cycle/runtime-0.1.7");
        let image_dir = root.join("out/cycle/image");
        let external_dir = root.join("custom-runtime");
        fs::create_dir_all(&runtime_dir).unwrap();
        fs::create_dir_all(&image_dir).unwrap();
        fs::create_dir_all(&external_dir).unwrap();
        fs::write(runtime_dir.join("runtime.json"), "{}").unwrap();
        fs::write(image_dir.join("kernel.kc"), "kc").unwrap();
        fs::write(external_dir.join("keep.txt"), "keep").unwrap();

        super::cleanup_owned_dirs(&root, Some(&runtime_dir), Some(&image_dir));

        assert!(!runtime_dir.exists());
        assert!(!image_dir.exists());
        assert!(!root.join("out/cycle").exists());
        assert!(external_dir.join("keep.txt").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn temp_dir_guard_removes_partial_staging_dir_on_drop() {
        let dir = std::env::temp_dir().join(format!("oneios-cycle-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("kernel.kc"), "kc").unwrap();
        {
            let _guard = super::TempDirGuard(dir.clone());
            assert!(dir.is_dir());
        }
        assert!(!dir.exists());
    }
}
