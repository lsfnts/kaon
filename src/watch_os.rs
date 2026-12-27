//! Zero-dependency native OS filesystem watcher (`ReadDirectoryChangesW` on Windows,
//! `inotify` on Linux) with debounce coalescing for `kaon watch`.

use crate::util::{join, normalize, slashes};
use std::collections::HashSet;
use std::time::Duration;

/// Persistent native OS filesystem watcher that keeps the underlying directory handle /
/// inotify fd open across `wait_for_change` calls so edits made during rebuilds are queued.
#[cfg(windows)]
pub struct OsWatcher {
    root_dir: String,
    handle: *mut core::ffi::c_void,
    buf: Vec<u32>,
}

#[cfg(windows)]
mod win_ffi {
    pub type Handle = *mut core::ffi::c_void;
    pub const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    pub const FILE_LIST_DIRECTORY: u32 = 0x0001;
    pub const FILE_SHARE_READ: u32 = 0x00000001;
    pub const FILE_SHARE_WRITE: u32 = 0x00000002;
    pub const FILE_SHARE_DELETE: u32 = 0x00000004;
    pub const OPEN_EXISTING: u32 = 3;
    pub const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x02000000;
    pub const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x00000001;
    pub const FILE_NOTIFY_CHANGE_DIR_NAME: u32 = 0x00000002;
    pub const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x00000008;
    pub const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x00000010;

    #[repr(C)]
    pub struct FileNotifyInformation {
        pub next_entry_offset: u32,
        pub action: u32,
        pub file_name_length: u32,
    }

    unsafe extern "system" {
        pub fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut core::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: Handle,
        ) -> Handle;
        pub fn ReadDirectoryChangesW(
            h_directory: Handle,
            lp_buffer: *mut core::ffi::c_void,
            n_buffer_length: u32,
            b_watch_subtree: i32,
            dw_notify_filter: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut core::ffi::c_void,
            lp_completion_routine: *mut core::ffi::c_void,
        ) -> i32;
        pub fn CloseHandle(h_object: Handle) -> i32;
    }
}

#[cfg(windows)]
impl OsWatcher {
    pub fn new(root_dir: &str) -> Result<Self, String> {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;

        let wide: Vec<u16> = OsStr::new(&root_dir.replace('/', "\\")).encode_wide().chain(Some(0)).collect();
        let handle = unsafe {
            win_ffi::CreateFileW(
                wide.as_ptr(),
                win_ffi::FILE_LIST_DIRECTORY,
                win_ffi::FILE_SHARE_READ | win_ffi::FILE_SHARE_WRITE | win_ffi::FILE_SHARE_DELETE,
                core::ptr::null_mut(),
                win_ffi::OPEN_EXISTING,
                win_ffi::FILE_FLAG_BACKUP_SEMANTICS,
                core::ptr::null_mut(),
            )
        };
        if handle.is_null() || handle == win_ffi::INVALID_HANDLE_VALUE {
            return Err(format!("CreateFileW failed on {root_dir}"));
        }
        Ok(Self {
            root_dir: root_dir.to_string(),
            handle,
            buf: vec![0u32; 16384], // 64 KiB DWORD-aligned buffer
        })
    }

    pub fn wait_for_change(&mut self, debounce_ms: u64) -> Result<Vec<String>, String> {
        let mut bytes_returned = 0u32;
        let filter = win_ffi::FILE_NOTIFY_CHANGE_FILE_NAME
            | win_ffi::FILE_NOTIFY_CHANGE_DIR_NAME
            | win_ffi::FILE_NOTIFY_CHANGE_SIZE
            | win_ffi::FILE_NOTIFY_CHANGE_LAST_WRITE;

        let ok = unsafe {
            win_ffi::ReadDirectoryChangesW(
                self.handle,
                self.buf.as_mut_ptr().cast(),
                (self.buf.len() * 4) as u32,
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
        if bytes_returned == 0 {
            // Buffer overflow: OS dropped individual entries; return sentinel to force rebuild.
            if debounce_ms > 0 {
                std::thread::sleep(Duration::from_millis(debounce_ms.min(250)));
            }
            return Ok(vec!["*".to_string()]);
        }

        let mut changed = HashSet::new();
        let raw = unsafe { core::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>(), bytes_returned as usize) };
        let mut offset = 0usize;
        let hdr_size = core::mem::size_of::<win_ffi::FileNotifyInformation>();
        while offset + hdr_size <= raw.len() {
            let info = unsafe { core::ptr::read_unaligned(raw.as_ptr().add(offset).cast::<win_ffi::FileNotifyInformation>()) };
            let name_bytes = info.file_name_length as usize;
            let name_start = offset + hdr_size;
            if name_start.checked_add(name_bytes).is_some_and(|end| end <= raw.len()) {
                let mut u16_buf = Vec::with_capacity(name_bytes / 2);
                for chunk in raw[name_start..name_start + name_bytes].chunks_exact(2) {
                    u16_buf.push(u16::from_le_bytes([chunk[0], chunk[1]]));
                }
                let rel = String::from_utf16_lossy(&u16_buf);
                let abs = normalize(&slashes(&join(&self.root_dir, &rel)));
                changed.insert(abs);
            }
            if info.next_entry_offset == 0 {
                break;
            }
            match offset.checked_add(info.next_entry_offset as usize) {
                Some(next) if next > offset => offset = next,
                _ => break,
            }
        }

        // Short debounce sleep to let editor atomic-rename sequences settle.
        if debounce_ms > 0 {
            std::thread::sleep(Duration::from_millis(debounce_ms.min(250)));
        }
        let mut out: Vec<String> = changed.into_iter().collect();
        out.sort();
        Ok(out)
    }
}

#[cfg(windows)]
impl Drop for OsWatcher {
    fn drop(&mut self) {
        unsafe {
            win_ffi::CloseHandle(self.handle);
        }
    }
}

#[cfg(target_os = "linux")]
pub struct OsWatcher {
    fd: i32,
    wd_to_dir: std::collections::HashMap<i32, String>,
    mask: u32,
    buf: [u32; 4096], // 16 KiB aligned buffer
}

#[cfg(target_os = "linux")]
mod linux_ffi {
    pub const IN_MODIFY: u32 = 0x00000002;
    pub const IN_CLOSE_WRITE: u32 = 0x00000008;
    pub const IN_MOVED_TO: u32 = 0x00000080;
    pub const IN_CREATE: u32 = 0x00000100;
    pub const IN_DELETE: u32 = 0x00000200;
    pub const IN_Q_OVERFLOW: u32 = 0x00004000;
    pub const IN_ISDIR: u32 = 0x40000000;
    pub const IN_CLOEXEC: i32 = 0o2000000;

    #[repr(C)]
    pub struct InotifyEvent {
        pub wd: i32,
        pub mask: u32,
        pub cookie: u32,
        pub len: u32,
    }

    unsafe extern "C" {
        pub fn inotify_init1(flags: i32) -> i32;
        pub fn inotify_add_watch(fd: i32, pathname: *const core::ffi::c_char, mask: u32) -> i32;
        pub fn read(fd: i32, buf: *mut core::ffi::c_void, count: usize) -> isize;
        pub fn close(fd: i32) -> i32;
    }
}

#[cfg(target_os = "linux")]
impl OsWatcher {
    fn add_watch_tree(&mut self, start_dir: &str) {
        use std::ffi::CString;

        let mut stack = vec![start_dir.to_string()];
        while let Some(dir) = stack.pop() {
            if let Ok(cpath) = CString::new(dir.as_str()) {
                let wd = unsafe { linux_ffi::inotify_add_watch(self.fd, cpath.as_ptr(), self.mask) };
                if wd >= 0 {
                    self.wd_to_dir.insert(wd, dir.clone());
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
    }

    pub fn new(root_dir: &str) -> Result<Self, String> {
        let fd = unsafe { linux_ffi::inotify_init1(linux_ffi::IN_CLOEXEC) };
        if fd < 0 {
            return Err("inotify_init1 failed".into());
        }
        let mask = linux_ffi::IN_MODIFY
            | linux_ffi::IN_CLOSE_WRITE
            | linux_ffi::IN_MOVED_TO
            | linux_ffi::IN_CREATE
            | linux_ffi::IN_DELETE;
        let mut watcher = Self {
            fd,
            wd_to_dir: std::collections::HashMap::new(),
            mask,
            buf: [0u32; 4096],
        };
        // Watch root_dir and immediate/nested subdirectories (skipping .git and build dirs).
        watcher.add_watch_tree(root_dir);
        Ok(watcher)
    }

    pub fn wait_for_change(&mut self, debounce_ms: u64) -> Result<Vec<String>, String> {
        let n = unsafe { linux_ffi::read(self.fd, self.buf.as_mut_ptr().cast(), self.buf.len() * 4) };
        if n <= 0 {
            return Err("inotify read failed".into());
        }

        let mut changed = HashSet::new();
        let mut new_dirs = Vec::new();
        let mut overflow = false;
        let total = n as usize;
        let raw = unsafe { core::slice::from_raw_parts(self.buf.as_ptr().cast::<u8>(), total) };
        let hdr_size = core::mem::size_of::<linux_ffi::InotifyEvent>();
        let mut offset = 0usize;
        while offset + hdr_size <= total {
            let ev = unsafe { core::ptr::read_unaligned(raw.as_ptr().add(offset).cast::<linux_ffi::InotifyEvent>()) };
            let name_start = offset + hdr_size;
            let name_end = name_start.saturating_add(ev.len as usize).min(total);
            if ev.mask & linux_ffi::IN_Q_OVERFLOW != 0 {
                overflow = true;
            }
            if let Some(base) = self.wd_to_dir.get(&ev.wd) {
                let name_bytes = &raw[name_start..name_end];
                let nul = name_bytes.iter().position(|&b| b == 0).unwrap_or(name_bytes.len());
                let name = String::from_utf8_lossy(&name_bytes[..nul]);
                if !name.is_empty() {
                    let abs = normalize(&slashes(&join(base, &name)));
                    if ev.mask & linux_ffi::IN_ISDIR != 0
                        && ev.mask & (linux_ffi::IN_CREATE | linux_ffi::IN_MOVED_TO) != 0
                        && !matches!(name.as_ref(), ".git" | "target" | "build" | "node_modules")
                    {
                        new_dirs.push(abs.clone());
                    }
                    changed.insert(abs);
                }
            }
            offset = name_end;
        }
        for d in new_dirs {
            self.add_watch_tree(&d);
        }
        if debounce_ms > 0 {
            std::thread::sleep(Duration::from_millis(debounce_ms.min(250)));
        }
        if overflow {
            return Ok(vec!["*".to_string()]);
        }
        let mut out: Vec<String> = changed.into_iter().collect();
        out.sort();
        Ok(out)
    }
}

#[cfg(target_os = "linux")]
impl Drop for OsWatcher {
    fn drop(&mut self) {
        unsafe {
            linux_ffi::close(self.fd);
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
pub struct OsWatcher;

#[cfg(not(any(windows, target_os = "linux")))]
impl OsWatcher {
    pub fn new(_root_dir: &str) -> Result<Self, String> {
        Err("native OS watcher unavailable on this platform".into())
    }

    pub fn wait_for_change(&mut self, _debounce_ms: u64) -> Result<Vec<String>, String> {
        Err("native OS watcher unavailable on this platform".into())
    }
}

#[cfg(any(windows, target_os = "linux"))]
pub fn native_watch_supported() -> bool {
    true
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn native_watch_supported() -> bool {
    false
}
