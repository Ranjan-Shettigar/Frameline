//! Host-safe dynamic loading of LGPL FFmpeg shared libraries.
//!
//! On Windows, VST3/CLAP plugins run inside a DAW host process and must never call
//! process-wide search-path mutators such as `SetDllDirectoryW`. Instead, FFmpeg DLLs
//! are linked with `/DELAYLOAD` and pre-loaded here in topological order from the
//! plugin module's own directory using `LoadLibraryExW`.

use crate::error::MediaError;
use std::sync::OnceLock;

include!(concat!(env!("OUT_DIR"), "/ffmpeg_dlls.rs"));

static INIT: OnceLock<Result<(), (String, String)>> = OnceLock::new();

/// Returns `true` if [`ensure_ffmpeg_loaded`] has already been invoked.
///
/// Used in tests to confirm `Plugin::default()` does not eagerly load FFmpeg.
pub fn is_ffmpeg_loaded() -> bool {
    INIT.get().is_some()
}

/// Returns the `libavutil` build license string reported by the loaded FFmpeg runtime.
///
/// # Errors
///
/// Returns [`MediaError`] if FFmpeg DLL loading or initialization fails.
pub fn ffmpeg_avutil_license() -> Result<String, MediaError> {
    ensure_ffmpeg_loaded()?;
    // SAFETY: `ensure_ffmpeg_loaded()` succeeded and `avutil_license()` returns a
    // static NUL-terminated ASCII C string owned by `libavutil`.
    let ptr = unsafe { ffmpeg_next::ffi::avutil_license() };
    if ptr.is_null() {
        return Ok(String::new());
    }
    // SAFETY: `ptr` is non-null and NUL-terminated per FFmpeg's `avutil_license()` API.
    Ok(unsafe { std::ffi::CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned())
}

/// Ensures FFmpeg runtime DLLs are loaded and `ffmpeg_next::init()` has succeeded.
///
/// # Errors
///
/// Returns [`MediaError::DllLoadFailed`] if a required DLL could not be loaded on Windows,
/// or [`MediaError::Ffmpeg`] if `ffmpeg_next::init()` fails.
pub fn ensure_ffmpeg_loaded() -> Result<(), MediaError> {
    let result = INIT.get_or_init(init_once);
    match result {
        Ok(()) => Ok(()),
        Err((dll, detail)) => Err(MediaError::DllLoadFailed {
            dll: dll.clone(),
            detail: detail.clone(),
        }),
    }
}

fn init_once() -> Result<(), (String, String)> {
    #[cfg(target_os = "windows")]
    windows_impl::preload_ffmpeg_dlls()?;

    ffmpeg_next::init().map_err(|err| ("ffmpeg_next::init".to_string(), err.to_string()))
}

#[cfg(target_os = "windows")]
mod windows_impl {
    #[cfg(any(test, debug_assertions))]
    use super::DEV_FFMPEG_BIN_DIR;
    use super::FFMPEG_RUNTIME_DLLS;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleExW, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LoadLibraryExW,
    };
    use windows::core::PCWSTR;

    pub(super) fn preload_ffmpeg_dlls() -> Result<(), (String, String)> {
        let candidates = build_candidate_dirs();

        for &dll_name in FFMPEG_RUNTIME_DLLS {
            load_single_dll(dll_name, &candidates)?;
        }

        Ok(())
    }

    fn build_candidate_dirs() -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(module_dir) = current_module_dir() {
            dirs.push(module_dir);
        }
        if let Some(ffmpeg_dir) = std::env::var_os("FFMPEG_DIR") {
            let bin = PathBuf::from(ffmpeg_dir).join("bin");
            if bin.is_dir() && !dirs.contains(&bin) {
                dirs.push(bin);
            }
        }
        #[cfg(any(test, debug_assertions))]
        if let Some(dev_bin) = DEV_FFMPEG_BIN_DIR {
            let bin = PathBuf::from(dev_bin);
            if bin.is_dir() && !dirs.contains(&bin) {
                dirs.push(bin);
            }
        }
        dirs
    }

    fn current_module_dir() -> Option<PathBuf> {
        let mut hmodule = HMODULE::default();
        // SAFETY: `current_module_dir` is a valid function address inside this module's text
        // segment, and `GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT` ensures the returned
        // handle does not need `FreeLibrary`.
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                PCWSTR(current_module_dir as *const () as *const u16),
                &mut hmodule,
            )
        };
        if ok.is_err() || hmodule.is_invalid() {
            return None;
        }

        let mut buf = vec![0_u16; 512];
        loop {
            // SAFETY: `hmodule` is a valid non-null module handle obtained above and `buf` is
            // writable for `buf.len()` UTF-16 code units.
            let len = unsafe { GetModuleFileNameW(Some(hmodule), &mut buf) } as usize;
            if len == 0 {
                return None;
            }
            if len < buf.len() {
                let path_str = String::from_utf16_lossy(&buf[..len]);
                return Path::new(&path_str).parent().map(Path::to_path_buf);
            }
            if buf.len() >= 32_768 {
                return None;
            }
            buf.resize(buf.len() * 2, 0);
        }
    }

    fn load_single_dll(dll_name: &str, candidates: &[PathBuf]) -> Result<(), (String, String)> {
        let mut last_err = String::from("not found in module or FFMPEG_DIR candidate directories");

        for dir in candidates {
            let full_path = dir.join(dll_name);
            if !full_path.is_file() {
                continue;
            }
            let wide = to_wide_nul(full_path.as_os_str());
            // SAFETY: `wide` is a NUL-terminated UTF-16 absolute path to an existing DLL file;
            // `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS` resolves
            // sibling dependencies from `dir` without mutating process-wide DLL search order.
            match unsafe {
                LoadLibraryExW(
                    PCWSTR(wide.as_ptr()),
                    None,
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
                )
            } {
                Ok(_) => return Ok(()),
                Err(err) => {
                    last_err = format!("{} ({err})", full_path.display());
                }
            }
        }

        let wide_name = to_wide_nul(OsStr::new(dll_name));
        // SAFETY: `wide_name` is a NUL-terminated UTF-16 DLL filename; using only
        // `LOAD_LIBRARY_SEARCH_DEFAULT_DIRS` safely searches standard system/app paths.
        match unsafe {
            LoadLibraryExW(
                PCWSTR(wide_name.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
            )
        } {
            Ok(_) => Ok(()),
            Err(err) => Err((
                dll_name.to_string(),
                format!("{last_err}; default search failed ({err})"),
            )),
        }
    }

    fn to_wide_nul(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }
}
