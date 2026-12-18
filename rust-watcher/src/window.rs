//! Cross-platform active window capture.
//!
//! On macOS: Uses Accessibility APIs to get the focused app name and window title.
//! All CF/AX objects are explicitly released. An autorelease pool wraps each call
//! to drain any autoreleased ObjC objects (NSWorkspace fallback path).


/// Basic window info.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub app: String,
    pub title: String,
}

/// CGWindowID of the window `info` describes, if it is still focused
/// (macOS only). OCR captures exactly this window, the one the privacy
/// filter checked.
pub fn window_id_for(info: &WindowInfo) -> Option<u32> {
    #[cfg(target_os = "macos")]
    return macos::window_id_for(info);

    #[cfg(not(target_os = "macos"))]
    {
        let _ = info;
        None
    }
}

/// Executable name of a process (Windows only), handle always closed.
#[cfg(target_os = "windows")]
pub fn process_image_name(pid: u32) -> Option<String> {
    windows::process_image_name(pid)
}

/// Get the currently focused window (app name + title).
///
/// This is the fast path called every 1s heartbeat. On macOS it uses
/// the Accessibility API (AXUIElement) which is lightweight and returns
/// immediately. No CGWindowList calls needed for the fast path.
pub fn get_current_window() -> Option<WindowInfo> {
    #[cfg(target_os = "macos")]
    return macos::get_current_window();

    #[cfg(target_os = "windows")]
    return windows::get_current_window();

    #[cfg(target_os = "linux")]
    return linux::get_current_window();

    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        warn!("Unsupported platform for window capture");
        None
    }
}

// ─── macOS ───────────────────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
mod macos {
    use super::WindowInfo;
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::string::CFString;
    use std::ffi::c_void;

    // Accessibility framework bindings (not in core-graphics crate)
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXUIElementCreateSystemWide() -> *mut c_void;
        fn AXUIElementCopyAttributeValue(
            element: *mut c_void,
            attribute: *const c_void, // CFStringRef
            value: *mut *mut c_void,
        ) -> i32; // AXError
        fn CFRelease(cf: *const c_void);
        fn AXUIElementGetPid(element: *mut c_void, pid: *mut i32) -> i32;
    }

    /// Name and pid of the AX focused application.
    fn ax_focused_app() -> Option<(String, i32)> {
        unsafe {
            let system_wide = AXUIElementCreateSystemWide();
            if system_wide.is_null() {
                return None;
            }
            let app = ax_get_element(system_wide, "AXFocusedApplication");
            CFRelease(system_wide);
            let app = app?;
            let name = ax_get_string(app, "AXTitle").unwrap_or_default();
            let mut pid: i32 = 0;
            let err = AXUIElementGetPid(app, &mut pid);
            CFRelease(app);
            (err == AX_ERROR_SUCCESS && pid > 0).then_some((name, pid))
        }
    }

    // AXError codes
    const AX_ERROR_SUCCESS: i32 = 0;

    /// Get CF string attribute from an AX element. Returns None on failure.
    unsafe fn ax_get_string(element: *mut c_void, attr: &str) -> Option<String> {
        let cf_attr = CFString::new(attr);
        let mut value: *mut c_void = std::ptr::null_mut();
        let err = AXUIElementCopyAttributeValue(
            element,
            cf_attr.as_concrete_TypeRef() as *const c_void,
            &mut value,
        );
        if err != AX_ERROR_SUCCESS || value.is_null() {
            return None;
        }

        // Try to read as CFString
        let cf_type = CFType::wrap_under_create_rule(value as _);
        let type_id = cf_type.type_of();
        if type_id == core_foundation::string::CFString::type_id() {
            let cf_str: CFString = CFString::wrap_under_get_rule(value as _);
            Some(cf_str.to_string())
        } else {
            None
        }
    }

    /// Get a child AX element attribute (e.g., AXFocusedWindow from AXFocusedApplication).
    unsafe fn ax_get_element(element: *mut c_void, attr: &str) -> Option<*mut c_void> {
        let cf_attr = CFString::new(attr);
        let mut value: *mut c_void = std::ptr::null_mut();
        let err = AXUIElementCopyAttributeValue(
            element,
            cf_attr.as_concrete_TypeRef() as *const c_void,
            &mut value,
        );
        if err != AX_ERROR_SUCCESS || value.is_null() {
            return None;
        }
        Some(value)
    }

    pub fn get_current_window() -> Option<WindowInfo> {
        unsafe {
            // Autorelease pool to drain ObjC autoreleased objects per call.
            // Called every 1s from the heartbeat thread — without this, objects leak.
            let pool = create_autorelease_pool();
            ensure_window_server_connection();

            let result = if let Some(info) = get_via_ax() {
                Some(info)
            } else {
                get_via_nsworkspace()
            };

            drain_autorelease_pool(pool);
            result
        }
    }

    /// AX queries from a process with no window-server connection fail with
    /// kAXErrorCannotComplete (-25204), so every title would come back empty.
    /// One CoreGraphics window-list call opens that connection. Measured on
    /// macOS 27.2: without it AXFocusedApplication failed on every call.
    fn ensure_window_server_connection() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            #[link(name = "CoreGraphics", kind = "framework")]
            extern "C" {
                fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> *const c_void;
            }
            let list = CGWindowListCopyWindowInfo(17, 0);
            if !list.is_null() {
                CFRelease(list);
            }
        });
    }

    unsafe fn create_autorelease_pool() -> *const c_void {
        #[link(name = "objc", kind = "dylib")]
        extern "C" {
            fn objc_getClass(name: *const u8) -> *const c_void;
            fn sel_registerName(name: *const u8) -> *const c_void;
        }
        extern "C" { fn objc_msgSend(); }
        type Send0 = unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void;
        let s: Send0 = std::mem::transmute(objc_msgSend as *const c_void);
        s(
            s(objc_getClass(b"NSAutoreleasePool\0".as_ptr()), sel_registerName(b"alloc\0".as_ptr())),
            sel_registerName(b"init\0".as_ptr()),
        )
    }

    unsafe fn drain_autorelease_pool(pool: *const c_void) {
        extern "C" {
            fn sel_registerName(name: *const u8) -> *const c_void;
        }
        extern "C" { fn objc_msgSend(); }
        type Send0 = unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void;
        let s: Send0 = std::mem::transmute(objc_msgSend as *const c_void);
        s(pool, sel_registerName(b"drain\0".as_ptr()));
    }

    /// Get window info via Accessibility API (requires permission).
    fn get_via_ax() -> Option<WindowInfo> {
        unsafe {
            let system_wide = AXUIElementCreateSystemWide();
            if system_wide.is_null() {
                return None;
            }

            let focused_app = ax_get_element(system_wide, "AXFocusedApplication");
            CFRelease(system_wide);

            let focused_app = match focused_app {
                Some(app) => app,
                None => return None,
            };

            let app_name = ax_get_string(focused_app, "AXTitle").unwrap_or_default();

            let title = if let Some(focused_window) =
                ax_get_element(focused_app, "AXFocusedWindow")
            {
                let t = ax_get_string(focused_window, "AXTitle").unwrap_or_default();
                CFRelease(focused_window);
                t
            } else {
                String::new()
            };

            CFRelease(focused_app);

            if app_name.is_empty() {
                return None;
            }

            if matches!(
                app_name.as_str(),
                "loginwindow" | "SecurityAgent" | "loginwindow.app"
            ) {
                return None;
            }

            Some(WindowInfo {
                app: app_name,
                title,
            })
        }
    }

    /// Fallback: get frontmost app via NSWorkspace (no Accessibility permission needed).
    fn get_via_nsworkspace() -> Option<WindowInfo> {
        use core_foundation::string::CFString;

        #[link(name = "objc", kind = "dylib")]
        extern "C" {
            fn objc_getClass(name: *const u8) -> *const c_void;
            fn sel_registerName(name: *const u8) -> *const c_void;
        }
        // Use typed fn pointer to avoid ARM64 variadic ABI mismatch
        extern "C" { fn objc_msgSend(); }
        type MsgSend0 = unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void;
        let send: MsgSend0 = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };

        unsafe {
            let workspace: *const c_void = send(
                objc_getClass(b"NSWorkspace\0".as_ptr()),
                sel_registerName(b"sharedWorkspace\0".as_ptr()),
            );
            if workspace.is_null() {
                return None;
            }

            let app: *const c_void = send(
                workspace,
                sel_registerName(b"frontmostApplication\0".as_ptr()),
            );
            if app.is_null() {
                return None;
            }

            let name_ns: *const c_void = send(
                app,
                sel_registerName(b"localizedName\0".as_ptr()),
            );
            if name_ns.is_null() {
                return None;
            }

            let cf_str = CFString::wrap_under_get_rule(name_ns as _);
            let app_name = cf_str.to_string();

            if app_name.is_empty()
                || matches!(
                    app_name.as_str(),
                    "loginwindow" | "SecurityAgent" | "loginwindow.app"
                )
            {
                return None;
            }

            Some(WindowInfo {
                app: app_name,
                title: String::new(),
            })
        }
    }

    /// CGWindowID of the window described by `info`: a normal-layer window of
    /// the AX focused app (checked to be `info.app`), preferring the one whose
    /// name equals `info.title`. `None` when focus moved or nothing matches.
    pub fn window_id_for(info: &WindowInfo) -> Option<u32> {
        let (name, pid) = ax_focused_app()?;
        if name != info.app {
            return None;
        }
        let windows = layer0_windows_of(pid);
        // Window names are readable only with Screen Recording permission,
        // which OCR needs anyway. Require an exact match; never guess.
        windows
            .iter()
            .find(|(_, n)| !n.is_empty() && *n == info.title)
            .map(|(wid, _)| *wid)
    }

    /// On-screen normal-layer windows of `pid`, front to back: (id, name).
    fn layer0_windows_of(pid: i32) -> Vec<(u32, String)> {
        use core_foundation::base::TCFType;
        use core_foundation::string::CFString;

        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> *const c_void;
        }
        #[link(name = "objc", kind = "dylib")]
        extern "C" {
            fn sel_registerName(name: *const u8) -> *const c_void;
        }
        extern "C" {
            fn objc_msgSend();
        }
        type Send0 = unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void;
        type Send1Ptr =
            unsafe extern "C" fn(*const c_void, *const c_void, *const c_void) -> *const c_void;
        type Send1Usize =
            unsafe extern "C" fn(*const c_void, *const c_void, usize) -> *const c_void;
        type SendI32 = unsafe extern "C" fn(*const c_void, *const c_void) -> i32;

        let mut out = Vec::new();
        unsafe {
            let pool = create_autorelease_pool();
            let msg = objc_msgSend as *const c_void;
            let send0: Send0 = std::mem::transmute(msg);
            let send1p: Send1Ptr = std::mem::transmute(msg);
            let send1u: Send1Usize = std::mem::transmute(msg);
            let send_i32: SendI32 = std::mem::transmute(msg);

            // kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements
            let list = CGWindowListCopyWindowInfo(17, 0);
            if !list.is_null() {
                let sel_count = sel_registerName(b"count\0".as_ptr());
                let sel_at = sel_registerName(b"objectAtIndex:\0".as_ptr());
                let sel_key = sel_registerName(b"objectForKey:\0".as_ptr());
                let sel_int = sel_registerName(b"intValue\0".as_ptr());
                let key_pid = CFString::new("kCGWindowOwnerPID");
                let key_wid = CFString::new("kCGWindowNumber");
                let key_layer = CFString::new("kCGWindowLayer");
                let key_name = CFString::new("kCGWindowName");
                let get = |dict: *const c_void, key: &CFString| {
                    send1p(dict, sel_key, key.as_concrete_TypeRef() as *const c_void)
                };

                let count = send0(list, sel_count) as usize;
                for i in 0..count {
                    let dict = send1u(list, sel_at, i);
                    if dict.is_null() {
                        continue;
                    }
                    let pid_val = get(dict, &key_pid);
                    if pid_val.is_null() || send_i32(pid_val, sel_int) != pid {
                        continue;
                    }
                    let layer_val = get(dict, &key_layer);
                    if layer_val.is_null() || send_i32(layer_val, sel_int) != 0 {
                        continue;
                    }
                    let wid_val = get(dict, &key_wid);
                    if wid_val.is_null() {
                        continue;
                    }
                    let wid = send_i32(wid_val, sel_int);
                    if wid <= 0 {
                        continue;
                    }
                    let name_val = get(dict, &key_name);
                    let name = if name_val.is_null() {
                        String::new()
                    } else {
                        CFString::wrap_under_get_rule(name_val as _).to_string()
                    };
                    out.push((wid as u32, name));
                }
                CFRelease(list);
            }
            drain_autorelease_pool(pool);
        }
        out
    }

}

// ─── Windows ─────────────────────────────────────────────────────────────────

#[cfg(target_os = "windows")]
mod windows {
    use super::WindowInfo;
    use ::windows::core::PWSTR;
    use ::windows::Win32::Foundation::CloseHandle;
    use ::windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use ::windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
    };

    pub fn get_current_window() -> Option<WindowInfo> {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return None;
            }

            // Get window title
            let mut title_buf = [0u16; 512];
            let len = GetWindowTextW(hwnd, &mut title_buf);
            let title = String::from_utf16_lossy(&title_buf[..len as usize]);

            // Get process ID
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));

            // App name from the process. Fail closed: without a name,
            // `exclude_apps` cannot be checked, so record nothing.
            let app = process_image_name(pid)?;

            Some(WindowInfo { app, title })
        }
    }

    /// Executable file name of `pid` (e.g. "KeePass.exe"). The handle is
    /// always closed. QueryFullProcessImageNameW works with
    /// PROCESS_QUERY_LIMITED_INFORMATION, which GetModuleFileNameExW does not.
    pub fn process_image_name(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            );
            let _ = CloseHandle(handle);
            ok.ok()?;
            let full_path = String::from_utf16_lossy(&buf[..len as usize]);
            full_path
                .rsplit('\\')
                .next()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
        }
    }
}

// ─── Linux ───────────────────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
mod linux {
    use super::WindowInfo;
    use std::process::Command;

    pub fn get_current_window() -> Option<WindowInfo> {
        // Use xdotool as a lightweight approach (works on X11)
        // For Wayland, would need different approach
        let output = Command::new("xdotool")
            .args(["getactivewindow", "getwindowname"])
            .output()
            .ok()?;

        if !output.status.success() {
            return None;
        }

        let title = String::from_utf8_lossy(&output.stdout).trim().to_string();

        // Get window class (app name)
        let class_output = Command::new("xdotool")
            .args(["getactivewindow", "getwindowclassname"])
            .output()
            .ok()?;

        let app = if class_output.status.success() {
            String::from_utf8_lossy(&class_output.stdout)
                .trim()
                .to_string()
        } else {
            "unknown".to_string()
        };

        Some(WindowInfo { app, title })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_current_window_returns_some_or_none() {
        // Should not panic regardless of platform
        let result = get_current_window();
        // In test environments (CI, headless), this may return None
        if let Some(info) = result {
            assert!(!info.app.is_empty());
        }
    }

    #[test]
    fn test_window_info_eq() {
        let a = WindowInfo {
            app: "Code".into(),
            title: "main.rs".into(),
        };
        let b = a.clone();
        assert_eq!(a, b);
    }

    /// Manual probe: `cargo test window_probe -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn window_probe() {
        let w = get_current_window();
        println!("window={:?}", w.as_ref().map(|w| (&w.app, w.title.len())));
        println!("window_id={:?}", w.as_ref().and_then(window_id_for));
    }
}
