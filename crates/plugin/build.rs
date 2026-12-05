use std::env;
use std::fs;
use std::path::Path;

const REQUIRED_PREFIXES_IN_ORDER: &[&str] = &[
    "avutil-",
    "swresample-",
    "swscale-",
    "avcodec-",
    "avformat-",
];
const BANNED_GPL_SUBSTRINGS: &[&str] = &["x264", "x265", "xvid", "gpl"];

fn main() {
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let ffmpeg_dir = env::var_os("FFMPEG_DIR").unwrap_or_else(|| {
        panic!(
            "FFMPEG_DIR is not set. Point FFMPEG_DIR to a Windows x64 LGPL shared FFmpeg SDK \
             (containing include/, lib/, bin/). Do NOT point at C:\\ffmpeg."
        );
    });
    let ffmpeg_dir = Path::new(&ffmpeg_dir);
    let x64_lib_dir = ffmpeg_dir.join("lib").join("x64");
    println!("cargo:rerun-if-changed={}", x64_lib_dir.display());
    for lib in [
        "avutil.lib",
        "swresample.lib",
        "swscale.lib",
        "avcodec.lib",
        "avformat.lib",
    ] {
        let p = x64_lib_dir.join(lib);
        assert!(
            p.is_file(),
            "Missing MSVC short-import library {} required for /DELAYLOAD. \
             Generate it from %FFMPEG_DIR%\\lib\\*.def using `lib.exe /NOLOGO /MACHINE:X64 /DEF:<name>-<ver>.def /OUT:{}`.",
            p.display(),
            p.display()
        );
    }

    let bin_dir = ffmpeg_dir.join("bin");
    println!("cargo:rerun-if-changed={}", bin_dir.display());

    let entries = fs::read_dir(&bin_dir).unwrap_or_else(|e| {
        panic!(
            "failed to read FFMPEG_DIR bin directory {}: {e}",
            bin_dir.display()
        )
    });

    let mut all_dlls = Vec::new();
    for entry in entries {
        let entry = entry.expect("failed to read directory entry in FFMPEG_DIR\\bin");
        let path = entry.path();
        let is_dll = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("dll"));
        if !is_dll {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let lower = name.to_ascii_lowercase();
        for banned in BANNED_GPL_SUBSTRINGS {
            assert!(
                !lower.contains(banned),
                "Refusing GPL-contaminated FFmpeg DLL '{name}' in {} (matched '{banned}')",
                bin_dir.display()
            );
        }
        all_dlls.push(name);
    }

    println!("cargo:rustc-link-lib=delayimp");
    for prefix in REQUIRED_PREFIXES_IN_ORDER {
        let matched = all_dlls
            .iter()
            .find(|name| name.to_ascii_lowercase().starts_with(prefix))
            .unwrap_or_else(|| {
                panic!(
                    "Missing required LGPL FFmpeg DLL matching '{prefix}*.dll' in {}",
                    bin_dir.display()
                )
            });
        println!("cargo:rustc-link-arg=/DELAYLOAD:{matched}");
    }
}
