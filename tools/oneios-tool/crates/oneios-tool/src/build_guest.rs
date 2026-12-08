//! Guest component builds. Third-party Mesa and metal2vulkan keep their pinned build
//! systems; OneiOS's staging, orchestration, packaging and sapd pipeline live here.
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use clap::{Args, Parser, Subcommand, ValueEnum};
use oneios_common::job;
use oneios_ios::{macho::MachO, metal, sign};
use rayon::prelude::*;

#[path = "build_fairplay.rs"]
mod fairplay_build;
#[path = "build_metal.rs"]
mod metal_build;
#[path = "build_sapd.rs"]
mod sapd_build;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const CAMERA: &str = "H9ISP.mediacapture";

#[derive(Parser)]
#[command(name = "oneios-tool build guest")]
struct Cli {
    #[command(subcommand)]
    action: Action,
}

#[derive(Clone, Copy, ValueEnum)]
enum Build {
    #[value(name = "24A446")]
    A446,
    #[value(name = "24B156")]
    B156,
    #[value(name = "24B91034")]
    B91034,
}

impl Build {
    fn id(self) -> &'static str {
        match self {
            Self::A446 => "24A446",
            Self::B156 => "24B156",
            Self::B91034 => "24B91034",
        }
    }

    fn target(self) -> String {
        match self {
            Self::A446 => "iPhone18,2 24A446".into(),
            Self::B156 => "iPhone18,2 24B156".into(),
            Self::B91034 => "iPhone19,4 24B91034".into(),
        }
    }
}

#[derive(Args)]
struct GuestOutput {
    /// Target iPhone18,2 (24A446/24B156) or iPhone19,4 (24B91034) firmware build.
    #[arg(long, value_enum, default_value = "24B156")]
    build: Build,
    /// Directory for generated guest components.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Explicitly select the legacy 624bab3 bridge instead of metal2vulkan-rt.
    #[arg(long)]
    no_metal_rt: bool,
}

#[derive(Args)]
struct CameraOutput {
    #[command(flatten)]
    guest: GuestOutput,
    /// Exact camera kit directory (default: OUT/camera). Useful for legacy callers.
    #[arg(long)]
    camera_out: Option<PathBuf>,
}

#[derive(Args)]
struct MetalOutput {
    #[command(flatten)]
    guest: GuestOutput,
    /// Metal step to run (repeat or comma-separate; default: the whole build).
    #[arg(long, value_enum, value_delimiter = ',')]
    component: Vec<metal_build::Component>,
    /// Staging/build directory (default: out/metal-rt, or out/metal for legacy).
    #[arg(long)]
    work: Option<PathBuf>,
    /// Reference checkout directory (default: external).
    #[arg(long)]
    external: Option<PathBuf>,
}

#[derive(Args)]
struct RtOutput {
    /// RT action: source, check, test, or ios.
    #[arg(value_enum, default_value = "check")]
    action: metal_build::RtAction,
    /// RT work directory (default: out/m2v-rt).
    #[arg(long)]
    work: Option<PathBuf>,
    /// Destination of the arm64e static library for action `ios`.
    #[arg(long)]
    out: Option<PathBuf>,
}

#[derive(Args)]
struct AllOutput {
    #[command(flatten)]
    guest: GuestOutput,
    /// Omit the camera plugin explicitly (it is built by default).
    #[arg(long)]
    no_camera: bool,
    /// Omit the complete sapd host/iOS/assets/injection kit explicitly.
    #[arg(long)]
    no_sapd: bool,
    /// Omit validation/manifesting of the local FairPlay kit explicitly.
    #[arg(long)]
    no_fairplay: bool,
    /// sapd kit destination (default: out/sapd).
    #[arg(long)]
    sapd_out: Option<PathBuf>,
    /// Local FairPlay source directory or APK/XAPK.
    #[arg(long)]
    fairplay_source: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Action {
    /// Build the default kit: Metal RT, camera, sapd, FairPlay materials and addon.
    All(AllOutput),
    /// Build the Metal bundle with the metal2vulkan-rt bridge (default).
    Metal(MetalOutput),
    /// Build the camera plugin and camera-only GPU addon.
    Camera(CameraOutput),
    /// Assemble the existing components into a combined GPU addon.
    Addon(GuestOutput),
    /// Prepare the metal2vulkan-rt source, host checks/tests, or iOS bridge.
    MetalRt(RtOutput),
    /// Build sapd and fetch its verified assets; injection is explicit here.
    Sapd(sapd_build::Options),
    /// Validate and manifest local FairPlay/CoreFP materials (no network).
    Fairplay(fairplay_build::Options),
}

pub fn run(root: &Path, args: &[String]) -> i32 {
    let cli = match Cli::try_parse_from(
        std::iter::once("guest").chain(args.iter().map(String::as_str)),
    ) {
        Ok(cli) => cli,
        Err(error) => {
            let status = error.exit_code();
            let _ = error.print();
            return status;
        }
    };
    match execute(root, cli.action) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("oneios-tool build guest: {error}");
            1
        }
    }
}

fn execute(root: &Path, action: Action) -> Result<()> {
    if let Action::MetalRt(options) = &action {
        return metal_build::run_rt(
            root,
            options.action,
            options.work.clone(),
            options.out.clone(),
        );
    }
    if let Action::Sapd(options) = &action {
        return sapd_build::build(root, options);
    }
    if let Action::Fairplay(options) = &action {
        return fairplay_build::prepare(root, options.source.as_deref(), options.out.as_deref())
            .map(|_| ());
    }

    let settings = match &action {
        Action::All(settings) => &settings.guest,
        Action::Camera(settings) => &settings.guest,
        Action::Addon(settings) => settings,
        Action::Metal(settings) => &settings.guest,
        Action::MetalRt(_) | Action::Sapd(_) | Action::Fairplay(_) => unreachable!(),
    };
    let build = settings.build;
    let (runtime, suffix) = if settings.no_metal_rt {
        ("624bab3", "-legacy")
    } else {
        ("rt", "")
    };
    let out = settings.out.clone().unwrap_or_else(|| {
        root.join("out")
            .join(format!("guest-{}{suffix}", build.id()))
    });
    fs::create_dir_all(&out)?;
    let out = out.canonicalize()?;
    let camera = match &action {
        Action::Camera(options) => options
            .camera_out
            .clone()
            .unwrap_or_else(|| out.join("camera")),
        _ => out.join("camera"),
    };
    let bundle = out.join("NativeAdrenoMetal.bundle");

    if matches!(action, Action::All(_) | Action::Metal(_)) {
        if settings.no_metal_rt {
            eprintln!(
                "Metal: explicitly using legacy 624bab3. Frontends requiring the rt barrier or swizzle ABI will fail to link."
            );
        }
        let (components, work, external) = match &action {
            Action::Metal(options) => (
                options.component.clone(),
                options.work.clone(),
                options.external.clone(),
            ),
            _ => (Vec::new(), None, None),
        };
        metal_build::build(
            root,
            &metal_build::BuildOptions {
                out: &out,
                target: &build.target(),
                runtime,
                components: &components,
                work,
                external,
            },
        )?;
        if matches!(action, Action::All(_))
            || components.is_empty()
            || components.contains(&metal_build::Component::Finish)
        {
            check_metal_target(&bundle, build, runtime)?;
        }
    }
    let with_camera = match &action {
        Action::All(options) => !options.no_camera,
        Action::Camera(_) | Action::Addon(_) => true,
        _ => false,
    };
    if with_camera {
        build_camera(root, &camera)?;
    }
    if let Action::All(options) = &action {
        if !options.no_sapd {
            sapd_build::full_kit(root, options.sapd_out.clone())?;
        }
        if !options.no_fairplay {
            fairplay_build::prepare(
                root,
                options.fairplay_source.as_deref(),
                Some(&out.join("fairplay-kit.json")),
            )?;
        }
    }
    if matches!(action, Action::All(_) | Action::Addon(_)) {
        job::step("guest addon");
        check_metal_target(&bundle, build, runtime)?;
        metal::addon(
            &out.join("kernel.kc.gpuaddon"),
            Some(&bundle),
            with_camera.then_some(&camera),
            None,
        )?;
    }
    Ok(())
}

fn check_metal_target(bundle: &Path, build: Build, runtime: &str) -> Result<()> {
    let marker = bundle.join("oneios-target");
    let actual =
        fs::read_to_string(&marker).map_err(|err| format!("read {}: {err}", marker.display()))?;
    let expected = build.target();
    if actual.trim() != expected {
        return Err(format!(
            "{} targets {}, expected {expected}",
            bundle.display(),
            actual.trim()
        )
        .into());
    }
    let marker = bundle.with_extension("runtime");
    let actual =
        fs::read_to_string(&marker).map_err(|err| format!("read {}: {err}", marker.display()))?;
    if actual.trim() != runtime {
        return Err(format!(
            "{} uses Metal runtime {}, expected {runtime}",
            bundle.display(),
            actual.trim()
        )
        .into());
    }
    Ok(())
}

fn checked(command: &mut Command, step: &str) -> Result<()> {
    let status = command
        .status()
        .map_err(|error| format!("{step}: {error}"))?;
    if !status.success() {
        return Err(format!("{step}: {status}").into());
    }
    Ok(())
}

fn output_checked(command: &mut Command, step: &str) -> Result<Output> {
    let output = command
        .output()
        .map_err(|error| format!("{step}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{step}: {}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(output)
}

fn output_text(command: &mut Command, step: &str) -> Result<String> {
    Ok(
        String::from_utf8_lossy(&output_checked(command, step)?.stdout)
            .trim()
            .to_string(),
    )
}

fn build_jobs() -> usize {
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    if job::jobs_given() {
        job::jobs()
    } else {
        std::env::var("JOBS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|jobs| *jobs > 0)
            .map_or(available, |jobs| jobs.min(available))
    }
}

/// Rust form of scripts/ios/env.sh. The compiler wrappers still use that file;
/// build orchestration gets the same values without a shell configuration pass.
pub(super) struct IosEnv {
    pub host: String,
    pub sdk: PathBuf,
    pub sdk_version: String,
    pub ld: PathBuf,
    pub ld_version: String,
    pub cctools: PathBuf,
    pub tbd: PathBuf,
    pub min: String,
    pub target: String,
    pub clang: PathBuf,
    pub dir: PathBuf,
    pub repo: PathBuf,
}

impl IosEnv {
    pub fn load(root: &Path) -> Result<Self> {
        let env = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let host = std::env::var("IOS_HOST").unwrap_or_else(|_| {
            if cfg!(target_os = "macos") {
                "Darwin".into()
            } else {
                "Linux".into()
            }
        });
        let dir = env("IOS_DIR").unwrap_or_else(|| root.join("scripts/ios"));
        let repo = env("IOS_REPO").unwrap_or_else(|| root.to_path_buf());
        let darwin = host == "Darwin";
        let sdk = match env("IOS_SDK") {
            Some(path) => path,
            None if darwin => PathBuf::from(output_text(
                Command::new("xcrun").args(["--sdk", "iphoneos", "--show-sdk-path"]),
                "find the iPhoneOS SDK",
            )?),
            None => {
                let base = env("IOS_SDK_DIR").unwrap_or_else(|| {
                    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                        .join(".config/swiftpm/swift-sdks/darwin.artifactbundle/Developer/Platforms/iPhoneOS.platform/Developer/SDKs")
                });
                let mut sdks: Vec<PathBuf> = fs::read_dir(&base)
                    .map_err(|error| format!("list iPhoneOS SDKs in {}: {error}", base.display()))?
                    .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                    .filter(|path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| {
                                name.starts_with("iPhoneOS")
                                    && name.ends_with(".sdk")
                                    && name["iPhoneOS".len()..]
                                        .chars()
                                        .next()
                                        .is_some_and(|c| c.is_ascii_digit())
                            })
                    })
                    .collect();
                sdks.sort_by_key(|path| {
                    path.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .split(|c: char| !c.is_ascii_digit())
                        .filter(|part| !part.is_empty())
                        .filter_map(|part| part.parse::<u64>().ok())
                        .collect::<Vec<_>>()
                });
                sdks.pop().unwrap_or_else(|| base.join("iPhoneOS.sdk"))
            }
        };
        if !sdk.join("usr/include/stdio.h").is_file() {
            return Err(format!(
                "ios toolchain: no iPhoneOS SDK at {} (xtool sdk install Xcode.xip, or set IOS_SDK)",
                sdk.display()
            )
            .into());
        }
        let settings = sdk.join("SDKSettings.json");
        let sdk_version = env("IOS_SDK_VERSION")
            .map(|value| value.to_string_lossy().into_owned())
            .or_else(|| {
                fs::read_to_string(settings)
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                    .and_then(|value| value.get("Version")?.as_str().map(str::to_owned))
            })
            .unwrap_or_else(|| {
                sdk.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .trim_start_matches("iPhoneOS")
                    .trim_end_matches(".sdk")
                    .to_string()
            });
        let ld = match env("IOS_LD") {
            Some(path) => path,
            None if darwin => PathBuf::from(output_text(
                Command::new("xcrun").args(["--sdk", "iphoneos", "--find", "ld"]),
                "find the iPhoneOS linker",
            )?),
            None => repo.join("out/ios-toolchain/cctools/bin/ld"),
        };
        if !oneios_ios::is_executable(&ld) {
            return Err(format!(
                "ios toolchain: no ld64 at {} (scripts/setup/ios-toolchain.sh --ld builds it, or set IOS_LD)",
                ld.display()
            )
            .into());
        }
        let cctools = env("IOS_CCTOOLS")
            .unwrap_or_else(|| ld.parent().unwrap_or_else(|| Path::new(".")).to_path_buf());
        let ld_version = match std::env::var("IOS_LD_VERSION") {
            Ok(value) => value,
            Err(_) => Command::new(&ld)
                .arg("-v")
                .output()
                .ok()
                .and_then(|output| {
                    let text = format!(
                        "{}{}",
                        String::from_utf8_lossy(&output.stdout),
                        String::from_utf8_lossy(&output.stderr)
                    );
                    text.split("PROJECT:ld64-").nth(1).and_then(|rest| {
                        rest.split(|c: char| !(c.is_ascii_digit() || c == '.'))
                            .next()
                            .map(str::to_owned)
                    })
                })
                .unwrap_or_default(),
        };
        let tbd = env("IOS_TBD").unwrap_or_else(|| repo.join("out/ios27-tbd"));
        let min = std::env::var("IOS_MIN").unwrap_or_else(|_| "27.0".into());
        let target =
            std::env::var("IOS_TARGET").unwrap_or_else(|_| format!("arm64e-apple-ios{min}"));
        let clang = match env("IOS_CLANG") {
            Some(path) => path,
            None if darwin => PathBuf::from(output_text(
                Command::new("xcrun").args(["--sdk", "iphoneos", "--find", "clang"]),
                "find the iPhoneOS clang",
            )?),
            None => PathBuf::from("clang"),
        };
        Ok(Self {
            host,
            sdk,
            sdk_version,
            ld,
            ld_version,
            cctools,
            tbd,
            min,
            target,
            clang,
            dir,
            repo,
        })
    }

    pub fn apply<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        command
            .env("IOS_HOST", &self.host)
            .env("IOS_DIR", &self.dir)
            .env("IOS_REPO", &self.repo)
            .env("IOS_SDK", &self.sdk)
            .env("IOS_SDK_VERSION", &self.sdk_version)
            .env("IOS_LD", &self.ld)
            .env("IOS_LD_VERSION", &self.ld_version)
            .env("IOS_CCTOOLS", &self.cctools)
            .env("IOS_TBD", &self.tbd)
            .env("IOS_MIN", &self.min)
            .env("IOS_TARGET", &self.target)
            .env("IOS_CLANG", &self.clang)
    }
}

fn build_camera(root: &Path, out: &Path) -> Result<()> {
    let source = root.join("userland/camera");
    fs::create_dir_all(out)?;
    let out = out.canonicalize()?;
    let plugin = out.join(CAMERA);
    let ios = IosEnv::load(root)?;
    let expected_arch = if ios.target.starts_with("arm64e-") {
        "arm64e"
    } else if ios.target.starts_with("arm64-") {
        "arm64"
    } else {
        return Err(format!("camera: {}: not an arm64 or arm64e iOS target", ios.target).into());
    };
    eprintln!(
        "camera: SDK {} ({}); stubs {}; target {}",
        ios.sdk_version,
        ios.sdk.display(),
        if ios.tbd.join("usr/lib/libSystem.B.tbd").is_file() {
            ios.tbd.display().to_string()
        } else {
            "none: the SDK's own".into()
        },
        ios.target
    );
    let clang = || {
        let mut cmd = Command::new(root.join("scripts/ios/ios-clang"));
        cmd.current_dir(root).arg("-target").arg(&ios.target);
        ios.apply(&mut cmd);
        cmd
    };
    let objects = out.join(format!(".objects-{}", std::process::id()));
    fs::create_dir(&objects)?;
    let _cleanup = job::temp(objects.clone());
    let files = [
        "OneiOSCamera.c",
        "OneiOSCaptureDevice.c",
        "oneios_camera_formats.c",
        "oneios_camera_pool.c",
        "oneios_camera_scale.c",
        "oneios_camera_reader.c",
    ];
    job::step("camera compile");
    let progress = job::Progress::new("camera compile", "objects", files.len() as u64);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(build_jobs())
        .build()?;
    let compiled: std::result::Result<Vec<_>, String> = pool.install(|| {
        files
            .par_iter()
            .map(|file| {
                let object = objects.join(format!("{file}.o"));
                checked(
                    clang()
                        .args([
                            "-O2",
                            "-Wall",
                            "-Wextra",
                            "-Werror",
                            "-DONEIOS_CAMERA_IOKIT",
                        ])
                        .arg("-I")
                        .arg(&source)
                        .arg("-I")
                        .arg(root.join("drivers/camera"))
                        .arg("-c")
                        .arg(source.join(file))
                        .arg("-o")
                        .arg(&object),
                    file,
                )
                .map_err(|error| error.to_string())?;
                progress.add(1);
                Ok(object)
            })
            .collect()
    });
    let compiled = compiled?;
    progress.finish();
    job::step("camera link and sign");
    let mut clang = clang();
    clang
        .args([
            "-dynamiclib",
            "-install_name",
            "/System/Library/MediaCapture/H9ISP.mediacapture",
        ])
        .args(compiled);
    for framework in [
        "CoreFoundation",
        "CoreMedia",
        "CoreVideo",
        "IOSurface",
        "IOKit",
    ] {
        clang.args(["-framework", framework]);
    }
    checked(clang.arg("-o").arg(&plugin), "camera compiler")?;

    let data = fs::read(&plugin)?;
    let macho = MachO::parse(&data)?;
    if macho.arch() != expected_arch {
        return Err(format!("camera compiler did not produce an {expected_arch} plugin").into());
    }
    if !macho.symbols()?.iter().any(|symbol| {
        symbol.name == "_H9ISPCaptureDeviceCreate" && symbol.is_external() && !symbol.is_undefined()
    }) {
        return Err("camera plugin lacks its exported H9ISPCaptureDeviceCreate entry point".into());
    }

    let allocator = sign::allocator(root).or_else(|error| {
        if let Some(ld) = std::env::var_os("IOS_LD").filter(|value| !value.is_empty()) {
            let allocator = PathBuf::from(ld).with_file_name("codesign_allocate");
            if oneios_ios::is_executable(&allocator) {
                return Ok(allocator);
            }
        }
        if cfg!(target_os = "macos") {
            let result = Command::new("xcrun")
                .args(["--sdk", "iphoneos", "--find", "codesign_allocate"])
                .output()?;
            if result.status.success() {
                return Ok(PathBuf::from(
                    String::from_utf8_lossy(&result.stdout).trim(),
                ));
            }
        }
        Err(error)
    })?;
    let path = plugin
        .to_str()
        .ok_or("camera output path is not valid UTF-8")?;
    let signed = sign::sign(path, "com.oneios.H9ISP", None, &allocator)?;
    let line = signed.line();
    if !line.contains(&format!("{expected_arch} pages=4096")) {
        return Err(format!(
            "camera plugin is not {expected_arch} with 4 KiB signature pages: {line}"
        )
        .into());
    }
    fs::write(out.join("cdhashes.txt"), format!("{line}\n"))?;
    println!("{line}");
    metal::addon(&out.join("H9ISP.gpuaddon"), None, Some(&out), None)?;
    println!("built {}", plugin.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_metal_build(args: &[&str]) -> Build {
        let cli = Cli::try_parse_from(std::iter::once("guest").chain(args.iter().copied()))
            .expect("parse guest metal args");
        match cli.action {
            Action::Metal(options) => options.guest.build,
            _ => panic!("expected metal subcommand"),
        }
    }

    #[test]
    fn metal_build_targets_expected_device() {
        let default_build = parse_metal_build(&["metal"]);
        assert_eq!(default_build.id(), "24B156");
        assert_eq!(default_build.target(), "iPhone18,2 24B156");

        let a446 = parse_metal_build(&["metal", "--build", "24A446"]);
        assert_eq!(a446.id(), "24A446");
        assert_eq!(a446.target(), "iPhone18,2 24A446");

        let b91034 = parse_metal_build(&["metal", "--build", "24B91034"]);
        assert_eq!(b91034.id(), "24B91034");
        assert_eq!(b91034.target(), "iPhone19,4 24B91034");
    }
}
