use anyhow::{Context, bail};
use std::fs;
use std::path::{Path, PathBuf};

const REQUIRED_PREFIXES: &[&str] = &[
    "avutil-",
    "swresample-",
    "swscale-",
    "avcodec-",
    "avformat-",
];
const BANNED_GPL_SUBSTRINGS: &[&str] = &["x264", "x265", "xvid", "gpl"];

const PLUGIN_PACKAGE: &str = "video-player-vst3";
const STANDALONE_BIN_EXE: &str = "video-player-standalone.exe";
const BUNDLED_STANDALONE_EXE: &str = "Frameline.exe";
const BUNDLED_VST3_NAME: &str = "Frameline.vst3";
const BUNDLED_CLAP_NAME: &str = "Frameline.clap";

fn main() -> nice_plug_xtask::Result<()> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let is_bundle = raw_args.first().map(String::as_str) == Some("bundle");
    let prepared_args = prepare_xtask_args(&raw_args);

    nice_plug_xtask::main_with_args("cargo xtask", prepared_args)?;

    if is_bundle {
        #[cfg(target_os = "windows")]
        bundle_windows_lgpl_ffmpeg(&raw_args)?;
    }

    Ok(())
}

/// Strips custom `--no-standalone` before forwarding args to `nice_plug_xtask` and adds
/// `--no-default-features` when needed so `cpal` and `video-player-standalone` are skipped.
fn prepare_xtask_args(raw_args: &[String]) -> Vec<String> {
    let is_bundle = raw_args.first().map(String::as_str) == Some("bundle");
    let mut has_no_standalone = false;
    let mut has_no_default_or_lib = false;
    let mut prepared = Vec::with_capacity(raw_args.len() + 1);

    for arg in raw_args {
        if arg == "--no-standalone" {
            has_no_standalone = true;
            continue;
        }
        if arg == "--no-default-features" || arg == "--lib" {
            has_no_default_or_lib = true;
        }
        prepared.push(arg.clone());
    }

    if is_bundle && has_no_standalone && !has_no_default_or_lib {
        prepared.push("--no-default-features".to_owned());
    }

    prepared
}

#[cfg(target_os = "windows")]
struct BundleOptions<'a> {
    bundles_plugin: bool,
    include_standalone: bool,
    profile_dir: &'a str,
    cargo_profile: Option<&'a str>,
    target_triple: Option<&'a str>,
}

#[cfg(target_os = "windows")]
fn parse_bundle_options(args: &[String]) -> BundleOptions<'_> {
    let mut profile_dir = "debug";
    let mut cargo_profile: Option<&str> = None;
    let mut target_triple: Option<&str> = None;
    let mut has_explicit_package_flag = false;
    let mut bundles_plugin = false;
    let mut disable_standalone = false;

    let mut i = 1_usize; // skip leading "bundle"
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-p" | "--package" => {
                has_explicit_package_flag = true;
                if let Some(pkg) = args.get(i + 1) {
                    if pkg == PLUGIN_PACKAGE {
                        bundles_plugin = true;
                    }
                    i += 1;
                }
            }
            a if a.starts_with("--package=") => {
                has_explicit_package_flag = true;
                if a.strip_prefix("--package=") == Some(PLUGIN_PACKAGE) {
                    bundles_plugin = true;
                }
            }
            "--no-standalone" | "--no-default-features" | "--lib" => {
                disable_standalone = true;
            }
            "--release" => {
                profile_dir = "release";
                cargo_profile = Some("release");
            }
            "--profile" => {
                if let Some(val) = args.get(i + 1) {
                    cargo_profile = Some(val.as_str());
                    profile_dir = if val == "dev" { "debug" } else { val.as_str() };
                    i += 1;
                }
            }
            a if a.starts_with("--profile=") => {
                if let Some(val) = a.strip_prefix("--profile=") {
                    cargo_profile = Some(val);
                    profile_dir = if val == "dev" { "debug" } else { val };
                }
            }
            "--target" => {
                if let Some(val) = args.get(i + 1) {
                    target_triple = Some(val.as_str());
                    i += 1;
                }
            }
            a if a.starts_with("--target=") => {
                target_triple = a.strip_prefix("--target=");
            }
            _ => {}
        }
        i += 1;
    }

    if !has_explicit_package_flag {
        bundles_plugin = args.get(1).map(String::as_str) == Some(PLUGIN_PACKAGE);
    }

    BundleOptions {
        bundles_plugin,
        include_standalone: bundles_plugin && !disable_standalone,
        profile_dir,
        cargo_profile,
        target_triple,
    }
}

#[cfg(target_os = "windows")]
fn build_standalone_binary(opts: &BundleOptions<'_>) -> anyhow::Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut cmd = std::process::Command::new(cargo);
    cmd.args([
        "build",
        "--package",
        PLUGIN_PACKAGE,
        "--bin",
        "video-player-standalone",
    ]);
    match opts.cargo_profile {
        Some("release") => {
            cmd.arg("--release");
        }
        Some(profile) if profile != "dev" => {
            cmd.args(["--profile", profile]);
        }
        _ => {}
    }
    if let Some(triple) = opts.target_triple {
        cmd.args(["--target", triple]);
    }
    let status = cmd
        .status()
        .context("Failed to execute cargo build for video-player-standalone")?;
    if !status.success() {
        bail!("Building video-player-standalone failed with status {status}");
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn bundle_windows_lgpl_ffmpeg(args: &[String]) -> anyhow::Result<()> {
    let ffmpeg_dir = std::env::var_os("FFMPEG_DIR")
        .context("FFMPEG_DIR must be set when bundling on Windows")?;
    let ffmpeg_root = PathBuf::from(ffmpeg_dir);
    let bin_dir = ffmpeg_root.join("bin");
    let license_src = ffmpeg_root.join("LICENSE.txt");

    if !license_src.is_file() {
        bail!(
            "Missing FFmpeg LGPL license file at {}",
            license_src.display()
        );
    }
    let license_text = fs::read_to_string(&license_src).with_context(|| {
        format!(
            "Failed reading FFmpeg license notice at {}",
            license_src.display()
        )
    })?;
    if !license_text
        .to_ascii_uppercase()
        .contains("LESSER GENERAL PUBLIC LICENSE")
    {
        bail!(
            "Refusing non-LGPL license file at {} (expected LGPL notice)",
            license_src.display()
        );
    }

    let dll_paths = collect_lgpl_dlls(&bin_dir)?;

    let bundled_root = Path::new("target").join("bundled");
    if !bundled_root.is_dir() {
        bail!(
            "Expected bundle directory {} does not exist",
            bundled_root.display()
        );
    }

    // Abort if any banned GPL DLL slipped into target/bundled.
    audit_no_gpl_dlls(&bundled_root)?;

    let opts = parse_bundle_options(args);
    let dst_exe = bundled_root.join(BUNDLED_STANDALONE_EXE);
    if opts.bundles_plugin && opts.include_standalone {
        build_standalone_binary(&opts)?;
        let mut src_exe = PathBuf::from("target");
        if let Some(triple) = opts.target_triple {
            src_exe.push(triple);
        }
        src_exe.push(opts.profile_dir);
        src_exe.push(STANDALONE_BIN_EXE);
        if !src_exe.is_file() {
            bail!(
                "Expected rebuilt standalone binary missing at {}",
                src_exe.display()
            );
        }
        fs::copy(&src_exe, &dst_exe).with_context(|| {
            format!(
                "Failed copying standalone binary {} to {}",
                src_exe.display(),
                dst_exe.display()
            )
        })?;
        eprintln!("Bundled standalone executable into '{}'", dst_exe.display());
    } else if opts.bundles_plugin && dst_exe.is_file() {
        fs::remove_file(&dst_exe).with_context(|| {
            format!(
                "Failed removing stale standalone executable '{}'",
                dst_exe.display()
            )
        })?;
    }

    let vst3_arch_dir = bundled_root
        .join(BUNDLED_VST3_NAME)
        .join("Contents")
        .join("x86_64-win");
    if vst3_arch_dir.is_dir() {
        copy_lgpl_artifacts(&dll_paths, &license_src, &vst3_arch_dir)?;
    }

    let has_clap_or_exe = bundled_root.join(BUNDLED_CLAP_NAME).is_file()
        || bundled_root.join(BUNDLED_STANDALONE_EXE).is_file();
    if has_clap_or_exe {
        copy_lgpl_artifacts(&dll_paths, &license_src, &bundled_root)?;
    }

    audit_no_gpl_dlls(&bundled_root)?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn collect_lgpl_dlls(bin_dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let entries = fs::read_dir(bin_dir)
        .with_context(|| format!("Failed to read FFmpeg bin directory {}", bin_dir.display()))?;

    let mut all_dlls = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            check_not_gpl(&name, bin_dir)?;
            all_dlls.push(path);
        }
    }

    let mut matched = Vec::with_capacity(REQUIRED_PREFIXES.len());
    for prefix in REQUIRED_PREFIXES {
        let found = all_dlls
            .iter()
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().starts_with(prefix))
            })
            .with_context(|| {
                format!(
                    "Missing required LGPL FFmpeg DLL matching '{prefix}*.dll' in {}",
                    bin_dir.display()
                )
            })?;
        matched.push(found.clone());
    }
    Ok(matched)
}

#[cfg(target_os = "windows")]
fn copy_lgpl_artifacts(
    dll_paths: &[PathBuf],
    license_src: &Path,
    dest_dir: &Path,
) -> anyhow::Result<()> {
    for src in dll_paths {
        let file_name = src.file_name().context("DLL path missing file name")?;
        let dst = dest_dir.join(file_name);
        fs::copy(src, &dst)
            .with_context(|| format!("Failed copying {} to {}", src.display(), dst.display()))?;
    }

    let license_dst = dest_dir.join("FFMPEG-LGPL-LICENSE.txt");
    fs::copy(license_src, &license_dst).with_context(|| {
        format!(
            "Failed copying {} to {}",
            license_src.display(),
            license_dst.display()
        )
    })?;

    eprintln!(
        "Bundled {} LGPL FFmpeg DLLs + FFMPEG-LGPL-LICENSE.txt into '{}'",
        dll_paths.len(),
        dest_dir.display()
    );
    Ok(())
}

#[cfg(target_os = "windows")]
fn audit_no_gpl_dlls(dir: &Path) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            audit_no_gpl_dlls(&path)?;
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            check_not_gpl(&name, dir)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn check_not_gpl(dll_name: &str, dir: &Path) -> anyhow::Result<()> {
    let lower = dll_name.to_ascii_lowercase();
    for banned in BANNED_GPL_SUBSTRINGS {
        if lower.contains(banned) {
            bail!(
                "Refusing GPL-licensed DLL '{}' in '{}' (matched '{}')",
                dll_name,
                dir.display(),
                banned
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn prepare_xtask_args_strips_no_standalone_and_disables_default_features() {
        let prepared = prepare_xtask_args(&s(&[
            "bundle",
            "video-player-vst3",
            "--release",
            "--no-standalone",
        ]));
        assert_eq!(
            prepared,
            s(&[
                "bundle",
                "video-player-vst3",
                "--release",
                "--no-default-features",
            ])
        );

        let already_disabled = prepare_xtask_args(&s(&[
            "bundle",
            "video-player-vst3",
            "--no-standalone",
            "--no-default-features",
        ]));
        assert_eq!(
            already_disabled,
            s(&["bundle", "video-player-vst3", "--no-default-features"])
        );

        let untouched = prepare_xtask_args(&s(&["bundle", "video-player-vst3", "--release"]));
        assert_eq!(untouched, s(&["bundle", "video-player-vst3", "--release"]));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn parse_bundle_options_handles_standalone_flags() {
        let default_args = s(&["bundle", "video-player-vst3", "--release"]);
        let default_opts = parse_bundle_options(&default_args);
        assert!(default_opts.bundles_plugin);
        assert!(default_opts.include_standalone);
        assert_eq!(default_opts.profile_dir, "release");

        let no_standalone_args = s(&[
            "bundle",
            "video-player-vst3",
            "--release",
            "--no-standalone",
        ]);
        let no_standalone = parse_bundle_options(&no_standalone_args);
        assert!(no_standalone.bundles_plugin);
        assert!(!no_standalone.include_standalone);

        let no_default_args = s(&["bundle", "-p", "video-player-vst3", "--no-default-features"]);
        let no_default = parse_bundle_options(&no_default_args);
        assert!(no_default.bundles_plugin);
        assert!(!no_default.include_standalone);
    }
}
