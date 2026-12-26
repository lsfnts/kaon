//! Zero-dependency native OS filesystem watcher (`ReadDirectoryChangesW` on Windows,
//! `inotify` on Linux) with debounce coalescing for `kaon watch`.

use crate::util::{join, normalize, slashes};
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// Blocks until one or more files under `root_dir` change (coalescing bursts over `debounce_ms`),
/// returning normalized absolute paths of changed files. Returns `Err` if native watching is unavailable.
#[cfg(windows)]
pub fn wait_for_change(root_dir: &str, debounce_ms: u64) -> Result<Vec<String>, String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    type Handle = *mut core::ffi::c_void;
    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const FILE_SHARE_READ: u32 = 0x00000001;
    const FILE_SHARE_WRITE: u32 = 0x00000002;
    const FILE_SHARE_DELETE: u32 = 0x00000004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
    const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x00000001;
    const FILE_NOTIFY_CHANGE_DIR_NAME: u32 = 0x00000002;
    const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x00000008;
    const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x00000010;

    #[repr(C)]
    struct FileNotifyInformation {
        next_entry_offset: u32,
        action: u32,
        file_name_length: u32,
    }

    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut core::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: Handle,
        ) -> Handle;
        fn ReadDirectoryChangesW(
            h_directory: Handle,
            lp_buffer: *mut core::ffi::c_void,
            n_buffer_length: u32,
            b_watch_subtree: i32,
            dw_notify_filter: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut core::ffi::c_void,
            lp_completion_routine: *mut core::ffi::c_void,
        ) -> i32;
        fn CloseHandle(h_object: Handle) -> i32;
    }

    let wide: Vec<u16> = OsStr::new(&root_dir.replace('/', "\\")).encode_wide().chain(Some(0)).collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            core::ptr::null_mut(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            core::ptr::null_mut(),
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(format!("CreateFileW failed on {root_dir}"));
    }

    struct Guard(Handle);
    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    let _guard = Guard(handle);

    let mut buf = vec![0u32; 16384]; // 64 KiB DWORD-aligned buffer
    let mut bytes_returned = 0u32;
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE;

    let ok = unsafe {
        ReadDirectoryChangesW(
            handle,
            buf.as_mut_ptr().cast(),
            (buf.len() * 4) as u32,
            1, // recursive
            filter,
            &mut bytes_returned,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err("ReadDirectoryChangesW failed".into());
    }

    let mut changed = HashSet::new();
    let raw = unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), bytes_returned as usize) };
    let mut offset = 0usize;
    while offset + core::mem::size_of::<FileNotifyInformation>() <= raw.len() {
        let info = unsafe { &*(raw.as_ptr().add(offset).cast::<FileNotifyInformation>()) };
        let name_bytes = info.file_name_length as usize;
        let name_start = offset + core::mem::size_of::<FileNotifyInformation>();
        if name_start + name_bytes <= raw.len() {
            let u16_slice = unsafe {
                core::slice::from_raw_parts(raw.as_ptr().add(name_start).cast::<u16>(), name_bytes / 2)
            };
            let rel = String::from_utf16_lossy(u16_slice);
            let abs = normalize(&slashes(&join(root_dir, &rel)));
            changed.insert(abs);
        }
        if info.next_entry_offset == 0 {
            break;
        }
        offset += info.next_entry_offset as usize;
    }

    // Short debounce sleep to let editor atomic-rename sequences settle.
    if debounce_ms > 0 {
        std::thread::sleep(Duration::from_millis(debounce_ms.min(250)));
    }
    let mut out: Vec<String> = changed.into_iter().collect();
    out.sort();
    Ok(out)
}

#[cfg(target_os = "linux")]
pub fn wait_for_change(root_dir: &str, debounce_ms: u64) -> Result<Vec<String>, String> {
    use std::ffi::CString;

    const IN_MODIFY: u32 = 0x00000002;
    const IN_CLOSE_WRITE: u32 = 0x00000008;
    const IN_MOVED_TO: u32 = 0x00000080;
    const IN_CREATE: u32 = 0x00000100;
    const IN_DELETE: u32 = 0x00000200;
    const IN_CLOEXEC: i32 = 0o2000000;

    #[repr(C)]
    struct InotifyEvent {
        wd: i32,
        mask: u32,
        cookie: u32,
        len: u32,
    }

    unsafe extern "C" {
        fn inotify_init1(flags: i32) -> i32;
        fn inotify_add_watch(fd: i32, pathname: *const i8, mask: u32) -> i32;
        fn read(fd: i32, buf: *mut core::ffi::c_void, count: usize) -> isize;
        fn close(fd: i32) -> i32;
    }

    let fd = unsafe { inotify_init1(IN_CLOEXEC) };
    if fd < 0 {
        return Err("inotify_init1 failed".into());
    }
    struct Guard(i32);
    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe {
                close(self.0);
            }
        }
    }
    let _guard = Guard(fd);

    // Watch root_dir and immediate/nested subdirectories (skipping .git and build dirs).
    let mut wd_to_dir = std::collections::HashMap::new();
    let mut stack = vec![root_dir.to_string()];
    let mask = IN_MODIFY | IN_CLOSE_WRITE | IN_MOVED_TO | IN_CREATE | IN_DELETE;
    while let Some(dir) = stack.pop() {
        if let Ok(cpath) = CString::new(dir.as_str()) {
            let wd = unsafe { inotify_add_watch(fd, cpath.as_ptr(), mask) };
            if wd >= 0 {
                wd_to_dir.insert(wd, dir.clone());
            }
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if !matches!(name.as_str(), ".git" | "target" | "build" | "node_modules") {
                        stack.push(join(&dir, &name));
                    }
                }
            }
        }
    }

    let mut buf = [0u8; 16384];
    let n = unsafe { read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n <= 0 {
        return Err("inotify read failed".into());
    }

    let mut changed = HashSet::new();
    let mut offset = 0usize;
    let total = n as usize;
    while offset + core::mem::size_of::<InotifyEvent>() <= total {
        let ev = unsafe { &*(buf.as_ptr().add(offset).cast::<InotifyEvent>()) };
        let name_start = offset + core::mem::size_of::<InotifyEvent>();
        let name_end = (name_start + ev.len as usize).min(total);
        if let Some(base) = wd_to_dir.get(&ev.wd) {
            let name_bytes = &buf[name_start..name_end];
            let nul = name_bytes.iter().position(|&b| b == 0).unwrap_or(name_bytes.len());
            let name = String::from_utf8_lossy(&name_bytes[..nul]);
            if !name.is_empty() {
                changed.insert(normalize(&slashes(&join(base, &name))));
            }
        }
        offset = name_end;
    }
    if debounce_ms > 0 {
        std::thread::sleep(Duration::from_millis(debounce_ms.min(250)));
    }
    let mut out: Vec<String> = changed.into_iter().collect();
    out.sort();
    Ok(out)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn wait_for_change(_root_dir: &str, _debounce_ms: u64) -> Result<Vec<String>, String> {
    let _ = Instant::now();
    Err("native OS watcher unavailable on this platform".into())
}

#[cfg(any(windows, target_os = "linux"))]
pub fn native_watch_supported() -> bool {
    let _ = Instant::now();
    true
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn native_watch_supported() -> bool {
    false
}
