//! Which processes hold the microphone, and whether a camera is in use.
//!
//! Microphone: Core Audio's per-process objects (macOS 14.2+).
//! `kAudioHardwarePropertyProcessObjectList` yields one object per process
//! doing audio; each carries its pid, bundle id and whether it has an active
//! input stream (`IsRunningInput`). That flag clears within ~1.5 s of the
//! stream closing, a background app merely holding a mic context reports
//! false, and playback alone never sets it. No TCC permission is needed.
//!
//! Camera: CoreMediaIO's `kCMIODevicePropertyDeviceIsRunningSomewhere`, true
//! while any process streams from a video device.
//!
//! Raw FFI on purpose: no bindgen/libclang needed to build.

/// One process currently holding the microphone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicHolder {
    pub pid: u32,
    /// e.g. `com.microsoft.teams2.modulehost`; `None` for bare binaries.
    pub bundle_id: Option<String>,
}

/// Processes holding the mic, or `None` when the API is unavailable (macOS
/// older than 14.2, a Core Audio error, or another platform). `None` means
/// "unknown", never "nobody".
pub fn mic_holders() -> Option<Vec<MicHolder>> {
    #[cfg(target_os = "macos")]
    {
        macos::mic_holders()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Whether any camera is streaming, or `None` when it cannot be read.
pub fn camera_in_use() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        macos::camera_in_use()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::MicHolder;
    use core_foundation::base::TCFType;
    use core_foundation::string::{CFString, CFStringRef};
    use std::ffi::c_void;

    const fn fourcc(s: &[u8; 4]) -> u32 {
        ((s[0] as u32) << 24) | ((s[1] as u32) << 16) | ((s[2] as u32) << 8) | s[3] as u32
    }

    #[repr(C)]
    struct PropertyAddress {
        selector: u32,
        scope: u32,
        element: u32,
    }

    const SYSTEM_OBJECT: u32 = 1;
    const SCOPE_GLOBAL: u32 = fourcc(b"glob");
    const ELEMENT_MAIN: u32 = 0;
    // CoreAudio/AudioHardware.h
    const PROCESS_OBJECT_LIST: u32 = fourcc(b"prs#");
    const PROCESS_PID: u32 = fourcc(b"ppid");
    const PROCESS_BUNDLE_ID: u32 = fourcc(b"pbid");
    const PROCESS_IS_RUNNING_INPUT: u32 = fourcc(b"piri");
    // CoreMediaIO/CMIOHardware*.h
    const CMIO_DEVICES: u32 = fourcc(b"dev#");
    const CMIO_DEVICE_IS_RUNNING_SOMEWHERE: u32 = fourcc(b"gone");

    #[link(name = "CoreAudio", kind = "framework")]
    extern "C" {
        fn AudioObjectGetPropertyDataSize(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            out_size: *mut u32,
        ) -> i32;
        fn AudioObjectGetPropertyData(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            io_size: *mut u32,
            out_data: *mut c_void,
        ) -> i32;
    }

    #[link(name = "CoreMediaIO", kind = "framework")]
    extern "C" {
        fn CMIOObjectGetPropertyDataSize(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            out_size: *mut u32,
        ) -> i32;
        fn CMIOObjectGetPropertyData(
            object: u32,
            address: *const PropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            data_size: u32,
            data_used: *mut u32,
            out_data: *mut c_void,
        ) -> i32;
    }

    fn addr(selector: u32) -> PropertyAddress {
        PropertyAddress {
            selector,
            scope: SCOPE_GLOBAL,
            element: ELEMENT_MAIN,
        }
    }

    fn audio_u32(object: u32, selector: u32) -> Option<u32> {
        let a = addr(selector);
        let mut value: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        // SAFETY: `a` and `value` outlive the call; `size` is the size of `value`.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                &a,
                0,
                std::ptr::null(),
                &mut size,
                &mut value as *mut u32 as *mut c_void,
            )
        };
        (status == 0).then_some(value)
    }

    fn audio_bundle_id(object: u32) -> Option<String> {
        let a = addr(PROCESS_BUNDLE_ID);
        let mut value: CFStringRef = std::ptr::null();
        let mut size = std::mem::size_of::<CFStringRef>() as u32;
        // SAFETY: Core Audio writes one CFStringRef into `value`.
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                &a,
                0,
                std::ptr::null(),
                &mut size,
                &mut value as *mut CFStringRef as *mut c_void,
            )
        };
        if status != 0 || value.is_null() {
            return None;
        }
        // SAFETY: the caller owns the returned string (create rule); taking
        // ownership here releases it instead of leaking one per poll.
        let s = unsafe { CFString::wrap_under_create_rule(value) }.to_string();
        (!s.is_empty()).then_some(s)
    }

    pub(super) fn mic_holders() -> Option<Vec<MicHolder>> {
        let a = addr(PROCESS_OBJECT_LIST);
        let mut size: u32 = 0;
        // SAFETY: `a` and `size` outlive the call.
        let status = unsafe {
            AudioObjectGetPropertyDataSize(SYSTEM_OBJECT, &a, 0, std::ptr::null(), &mut size)
        };
        if status != 0 {
            return None;
        }
        let mut objects = vec![0u32; size as usize / 4];
        if !objects.is_empty() {
            // SAFETY: `objects` has room for `size` bytes.
            let status = unsafe {
                AudioObjectGetPropertyData(
                    SYSTEM_OBJECT,
                    &a,
                    0,
                    std::ptr::null(),
                    &mut size,
                    objects.as_mut_ptr() as *mut c_void,
                )
            };
            if status != 0 {
                return None;
            }
            objects.truncate(size as usize / 4);
        }
        Some(
            objects
                .into_iter()
                .filter(|&o| audio_u32(o, PROCESS_IS_RUNNING_INPUT) == Some(1))
                .filter_map(|o| {
                    Some(MicHolder {
                        pid: audio_u32(o, PROCESS_PID)?,
                        bundle_id: audio_bundle_id(o),
                    })
                })
                .collect(),
        )
    }

    pub(super) fn camera_in_use() -> Option<bool> {
        let a = addr(CMIO_DEVICES);
        let mut size: u32 = 0;
        // SAFETY: `a` and `size` outlive the call.
        let status = unsafe {
            CMIOObjectGetPropertyDataSize(SYSTEM_OBJECT, &a, 0, std::ptr::null(), &mut size)
        };
        if status != 0 {
            return None;
        }
        let mut devices = vec![0u32; size as usize / 4];
        if devices.is_empty() {
            return Some(false);
        }
        let mut used: u32 = 0;
        // SAFETY: `devices` has room for `size` bytes.
        let status = unsafe {
            CMIOObjectGetPropertyData(
                SYSTEM_OBJECT,
                &a,
                0,
                std::ptr::null(),
                size,
                &mut used,
                devices.as_mut_ptr() as *mut c_void,
            )
        };
        if status != 0 {
            return None;
        }
        devices.truncate(used as usize / 4);
        let running = addr(CMIO_DEVICE_IS_RUNNING_SOMEWHERE);
        Some(devices.into_iter().any(|d| {
            let mut value: u32 = 0;
            let mut used: u32 = 0;
            // SAFETY: `value` is 4 bytes, matching the size passed.
            let status = unsafe {
                CMIOObjectGetPropertyData(
                    d,
                    &running,
                    0,
                    std::ptr::null(),
                    4,
                    &mut used,
                    &mut value as *mut u32 as *mut c_void,
                )
            };
            status == 0 && value != 0
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both reads must complete and be well formed on the test machine
    /// (macOS 14.2+); repeated calls exercise the CFString release path.
    #[cfg(target_os = "macos")]
    #[test]
    fn reads_work_and_are_stable() {
        let holders = mic_holders().expect("Core Audio process list needs macOS 14.2+");
        assert!(holders.iter().all(|h| h.pid > 0));
        for _ in 0..200 {
            let _ = mic_holders();
        }
        assert!(camera_in_use().is_some());
    }

    /// Manual probe: `cargo test live_probe -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_probe() {
        println!("mic_holders={:?}", mic_holders());
        println!("camera_in_use={:?}", camera_in_use());
    }
}
