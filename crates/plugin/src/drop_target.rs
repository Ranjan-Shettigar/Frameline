//! Cross-platform OS file drag-and-drop registration for the embedded plugin window.
//!
//! `egui-baseview 0.9.0` does not forward OS file drops into `egui::RawInput::dropped_files`.
//! On Windows, this module registers an OLE COM `IDropTarget` directly on the baseview child
//! `HWND` and revokes it cleanly when the editor window closes.

use raw_window_handle::RawWindowHandle;
use std::path::PathBuf;
use std::sync::Arc;

/// Callback invoked on the UI/OLE thread when a user drops a file onto the plugin viewport.
pub type DropCallback = Arc<dyn Fn(PathBuf) + Send + Sync>;

/// RAII guard owning OS drag-and-drop registration for an open plugin editor window.
pub struct DropTargetGuard {
    #[cfg(target_os = "windows")]
    _inner: windows_impl::WindowsDropGuard,
}

impl DropTargetGuard {
    /// Attaches OS file drag-and-drop handling to `window_handle`.
    ///
    /// Failures are logged and produce a harmless no-op guard so editor creation never fails.
    pub fn attach(window_handle: RawWindowHandle, on_drop: DropCallback) -> Self {
        #[cfg(target_os = "windows")]
        {
            Self {
                _inner: windows_impl::attach(window_handle, on_drop),
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (window_handle, on_drop);
            Self {}
        }
    }
}

/// Queries `(parent_client_px, child_client_px)` for an embedded plugin child window.
///
/// Returns `None` on non-Windows targets or when the window has no parent (such as standalone).
pub(crate) fn query_parent_and_child_client_sizes(
    window_handle: RawWindowHandle,
) -> Option<((i32, i32), (i32, i32))> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::query_parent_and_child_client_sizes(window_handle)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = window_handle;
        None
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use super::DropCallback;
    use raw_window_handle::RawWindowHandle;
    use std::ffi::OsString;
    use std::num::NonZeroIsize;
    use std::os::windows::ffi::OsStringExt;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::path::PathBuf;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::Win32::Foundation::{
        DRAGDROP_E_ALREADYREGISTERED, E_INVALIDARG, E_UNEXPECTED, HWND, LPARAM, LRESULT, POINTL,
        RECT, WPARAM,
    };
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL};
    use windows::Win32::System::Ole::{
        CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
        OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
    };
    use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Shell::{
        DefSubclassProc, DragQueryFileW, HDROP, RemoveWindowSubclass, SetWindowSubclass,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetParent, IsWindow, WM_DESTROY, WM_NCDESTROY,
    };
    use windows::core::{Ref, Result as WinResult, implement};

    const DROP_REVOKE_SUBCLASS_ID: usize = 0x5650_4452;

    /// Window subclass callback that revokes OLE `IDropTarget` before baseview destroys `HWND`.
    unsafe extern "system" fn drop_revoke_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        uid_subclass: usize,
        _ref_data: usize,
    ) -> LRESULT {
        catch_unwind(AssertUnwindSafe(|| {
            if msg == WM_DESTROY || msg == WM_NCDESTROY {
                // SAFETY: Runs on the owning UI STA thread while `hwnd` is being destroyed;
                // revoking here prevents leaked/dangling OLE drop targets when `nice-plug-egui`
                // does not invoke `editor_closed`, and is safe if already revoked.
                let _ = unsafe { RevokeDragDrop(hwnd) };
                // SAFETY: Removes our subclass handler installed in `attach` using matching ID.
                let _ = unsafe {
                    RemoveWindowSubclass(hwnd, Some(drop_revoke_subclass_proc), uid_subclass)
                };
            }
            // SAFETY: Forwards message to the previous window subclass / default procedure.
            unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
        }))
        .unwrap_or_else(|_| {
            tracing::error!("panic caught across Win32 subclass FFI boundary");
            LRESULT(0)
        })
    }

    pub(super) fn query_parent_and_child_client_sizes(
        window_handle: RawWindowHandle,
    ) -> Option<((i32, i32), (i32, i32))> {
        let RawWindowHandle::Win32(win32) = window_handle else {
            return None;
        };
        let hwnd = HWND(win32.hwnd.get() as *mut core::ffi::c_void);
        // SAFETY: `IsWindow` safely validates whether `hwnd` currently identifies a live window.
        if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            return None;
        }
        // SAFETY: `hwnd` was validated by `IsWindow` above; `GetParent` returns `Err` when unparented.
        let parent = unsafe { GetParent(hwnd) }.ok()?;
        // SAFETY: Verify `parent` is a valid live window handle before querying its client rect.
        if parent.is_invalid() || !unsafe { IsWindow(Some(parent)) }.as_bool() {
            return None;
        }
        let mut parent_rect = RECT::default();
        let mut child_rect = RECT::default();
        // SAFETY: Both `parent` and `hwnd` are valid live window handles, and both rect pointers
        // reference initialized stack storage for `GetClientRect`.
        unsafe {
            GetClientRect(parent, &mut parent_rect).ok()?;
            GetClientRect(hwnd, &mut child_rect).ok()?;
        }
        Some((
            (
                parent_rect.right.saturating_sub(parent_rect.left),
                parent_rect.bottom.saturating_sub(parent_rect.top),
            ),
            (
                child_rect.right.saturating_sub(child_rect.left),
                child_rect.bottom.saturating_sub(child_rect.top),
            ),
        ))
    }

    pub(super) struct WindowsDropGuard {
        registered_hwnd: Option<NonZeroIsize>,
        owner_thread_id: u32,
        subclass_installed: bool,
        ole_initialized: bool,
    }

    impl Drop for WindowsDropGuard {
        fn drop(&mut self) {
            // SAFETY: `GetCurrentThreadId` has no preconditions and always succeeds.
            let on_owner_thread = unsafe { GetCurrentThreadId() } == self.owner_thread_id;
            if !on_owner_thread {
                // Avoid cross-thread OLE/COM and HWND teardown if host drops editor off-thread;
                // `drop_revoke_subclass_proc` revokes the drop target on `WM_DESTROY`.
                self.registered_hwnd = None;
                self.subclass_installed = false;
                self.ole_initialized = false;
                return;
            }

            if let Some(raw_hwnd) = self.registered_hwnd.take() {
                let hwnd = HWND(raw_hwnd.get() as *mut core::ffi::c_void);
                // SAFETY: `IsWindow` validates that `hwnd` has not already been destroyed.
                if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                    if self.subclass_installed {
                        // SAFETY: Executed on `owner_thread_id` while `hwnd` is still valid.
                        let _ = unsafe {
                            RemoveWindowSubclass(
                                hwnd,
                                Some(drop_revoke_subclass_proc),
                                DROP_REVOKE_SUBCLASS_ID,
                            )
                        };
                    }
                    // SAFETY: `hwnd` was passed to `RegisterDragDrop` on this thread;
                    // `RevokeDragDrop` cleanly ignores already-revoked handles.
                    let _ = unsafe { RevokeDragDrop(hwnd) };
                }
                self.subclass_installed = false;
            }
            if self.ole_initialized {
                // SAFETY: Matches our single successful `OleInitialize(None)` call on this thread.
                unsafe { OleUninitialize() };
                self.ole_initialized = false;
            }
        }
    }

    pub(super) fn attach(
        window_handle: RawWindowHandle,
        on_drop: DropCallback,
    ) -> WindowsDropGuard {
        // SAFETY: `GetCurrentThreadId` has no preconditions and always succeeds.
        let owner_thread_id = unsafe { GetCurrentThreadId() };
        let RawWindowHandle::Win32(win32) = window_handle else {
            tracing::warn!("expected Win32 window handle for drag-and-drop registration");
            return WindowsDropGuard {
                registered_hwnd: None,
                owner_thread_id,
                subclass_installed: false,
                ole_initialized: false,
            };
        };

        let hwnd = HWND(win32.hwnd.get() as *mut core::ffi::c_void);
        if hwnd.is_invalid() {
            tracing::warn!("invalid HWND for drag-and-drop registration");
            return WindowsDropGuard {
                registered_hwnd: None,
                owner_thread_id,
                subclass_installed: false,
                ole_initialized: false,
            };
        }

        // SAFETY: `OleInitialize(None)` initializes OLE on the current UI STA thread; if the
        // host already initialized COM with a conflicting concurrency model, we log and skip.
        let ole_initialized = match unsafe { OleInitialize(None) } {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(error = %err, "OleInitialize failed; OS drag-and-drop disabled");
                return WindowsDropGuard {
                    registered_hwnd: None,
                    owner_thread_id,
                    subclass_installed: false,
                    ole_initialized: false,
                };
            }
        };

        let drop_target: IDropTarget = FileDropTarget {
            on_drop,
            accepts_drop: AtomicBool::new(false),
        }
        .into();

        // SAFETY: `hwnd` is a valid Win32 window handle belonging to this thread, and
        // `drop_target` is a valid COM `IDropTarget` implementation.
        let reg_result = match unsafe { RegisterDragDrop(hwnd, &drop_target) } {
            Ok(()) => Ok(()),
            Err(err) if err.code() == DRAGDROP_E_ALREADYREGISTERED => {
                // `baseview 0.4.2` registers an unused `IDropTarget` before `NiceEguiApp::build`;
                // revoke it cleanly and install our handler.
                // SAFETY: `hwnd` belongs to this UI thread and currently has a registered drop target.
                let _ = unsafe { RevokeDragDrop(hwnd) };
                // SAFETY: `hwnd` is valid on this thread and `drop_target` is a valid COM object.
                unsafe { RegisterDragDrop(hwnd, &drop_target) }
            }
            Err(err) => Err(err),
        };

        match reg_result {
            Ok(()) => {
                // SAFETY: `hwnd` belongs to the current UI thread; `drop_revoke_subclass_proc`
                // revokes `RegisterDragDrop` cleanly on `WM_DESTROY`/`WM_NCDESTROY`.
                let subclass_installed = unsafe {
                    SetWindowSubclass(
                        hwnd,
                        Some(drop_revoke_subclass_proc),
                        DROP_REVOKE_SUBCLASS_ID,
                        0,
                    )
                }
                .as_bool();
                if !subclass_installed {
                    tracing::warn!("SetWindowSubclass failed; relying on Drop revocation");
                }
                WindowsDropGuard {
                    registered_hwnd: Some(win32.hwnd),
                    owner_thread_id,
                    subclass_installed,
                    ole_initialized,
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "RegisterDragDrop failed; OS drag-and-drop disabled");
                // SAFETY: Balances the successful `OleInitialize(None)` call above.
                unsafe { OleUninitialize() };
                WindowsDropGuard {
                    registered_hwnd: None,
                    owner_thread_id,
                    subclass_installed: false,
                    ole_initialized: false,
                }
            }
        }
    }

    #[implement(IDropTarget)]
    struct FileDropTarget {
        on_drop: DropCallback,
        accepts_drop: AtomicBool,
    }

    impl IDropTarget_Impl for FileDropTarget_Impl {
        fn DragEnter(
            &self,
            pdataobj: Ref<'_, IDataObject>,
            _grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> WinResult<()> {
            catch_unwind(AssertUnwindSafe(|| {
                let accepts = pdataobj.as_ref().is_some_and(has_hdrop_format);
                self.accepts_drop.store(accepts, Ordering::Relaxed);
                write_drop_effect(
                    pdweffect,
                    if accepts {
                        DROPEFFECT_COPY
                    } else {
                        DROPEFFECT_NONE
                    },
                )
            }))
            .unwrap_or_else(|_| {
                let _ = write_drop_effect(pdweffect, DROPEFFECT_NONE);
                Err(E_UNEXPECTED.into())
            })
        }

        fn DragOver(
            &self,
            _grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> WinResult<()> {
            catch_unwind(AssertUnwindSafe(|| {
                let accepts = self.accepts_drop.load(Ordering::Relaxed);
                write_drop_effect(
                    pdweffect,
                    if accepts {
                        DROPEFFECT_COPY
                    } else {
                        DROPEFFECT_NONE
                    },
                )
            }))
            .unwrap_or_else(|_| {
                let _ = write_drop_effect(pdweffect, DROPEFFECT_NONE);
                Err(E_UNEXPECTED.into())
            })
        }

        fn DragLeave(&self) -> WinResult<()> {
            catch_unwind(AssertUnwindSafe(|| {
                self.accepts_drop.store(false, Ordering::Relaxed);
                Ok(())
            }))
            .unwrap_or_else(|_| Err(E_UNEXPECTED.into()))
        }

        fn Drop(
            &self,
            pdataobj: Ref<'_, IDataObject>,
            _grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> WinResult<()> {
            catch_unwind(AssertUnwindSafe(|| {
                self.accepts_drop.store(false, Ordering::Relaxed);
                let Some(data_obj) = pdataobj.as_ref() else {
                    let _ = write_drop_effect(pdweffect, DROPEFFECT_NONE);
                    return Err(E_INVALIDARG.into());
                };

                let fmt = hdrop_format();
                // SAFETY: `data_obj` is a valid COM `IDataObject` pointer passed by OLE for the
                // duration of `Drop`, and `fmt` describes `CF_HDROP` via `TYMED_HGLOBAL`.
                let mut medium = unsafe { data_obj.GetData(&fmt) }?;

                let dropped_path = extract_first_file_from_hdrop(&medium);
                // SAFETY: `medium` was populated by `IDataObject::GetData` above and must be
                // released exactly once regardless of whether extraction succeeded.
                unsafe { ReleaseStgMedium(&mut medium) };

                if let Some(path) = dropped_path {
                    let _ = write_drop_effect(pdweffect, DROPEFFECT_COPY);
                    // Defer file metadata checks to the media worker so slow/offline shares
                    // cannot block the DAW UI/OLE thread.
                    (self.on_drop)(path);
                } else {
                    let _ = write_drop_effect(pdweffect, DROPEFFECT_NONE);
                }
                Ok(())
            }))
            .unwrap_or_else(|_| {
                tracing::error!("panic caught across IDropTarget::Drop COM FFI boundary");
                let _ = write_drop_effect(pdweffect, DROPEFFECT_NONE);
                Err(E_UNEXPECTED.into())
            })
        }
    }

    fn hdrop_format() -> FORMATETC {
        FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        }
    }

    fn has_hdrop_format(data_obj: &IDataObject) -> bool {
        let fmt = hdrop_format();
        // SAFETY: `data_obj` is valid for this callback and `fmt` points to stack data.
        unsafe { data_obj.QueryGetData(&fmt) }.is_ok()
    }

    fn extract_first_file_from_hdrop(
        medium: &windows::Win32::System::Com::STGMEDIUM,
    ) -> Option<PathBuf> {
        if medium.tymed != TYMED_HGLOBAL.0 as u32 {
            return None;
        }
        // SAFETY: `medium.tymed == TYMED_HGLOBAL` guarantees the `hGlobal` union arm is active.
        let hglobal = unsafe { medium.u.hGlobal };
        let hdrop = HDROP(hglobal.0);
        if hdrop.is_invalid() {
            return None;
        }

        // SAFETY: `hdrop` is a valid `HDROP` handle owned by `medium` during this scope;
        // passing `None` queries the required UTF-16 character length for index `0`.
        let len_chars = unsafe { DragQueryFileW(hdrop, 0, None) };
        if len_chars == 0 {
            return None;
        }

        let mut buf = vec![0_u16; len_chars as usize + 1];
        // SAFETY: `buf` has space for `len_chars + 1` UTF-16 code units including NUL.
        let copied = unsafe { DragQueryFileW(hdrop, 0, Some(&mut buf)) };
        if copied == 0 {
            return None;
        }
        let os_str = OsString::from_wide(&buf[..copied as usize]);
        Some(PathBuf::from(os_str))
    }

    fn write_drop_effect(pdweffect: *mut DROPEFFECT, effect: DROPEFFECT) -> WinResult<()> {
        if pdweffect.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: OLE guarantees `pdweffect` points to a valid `DROPEFFECT` out-parameter when non-null.
        unsafe { *pdweffect = effect };
        Ok(())
    }
}
