//! What the operating system knows: free disk space and this process's peak memory.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Bytes available to this user on the filesystem that holds `path`, or would hold it: the
/// nearest existing ancestor is asked. `None` if that fails.
pub fn free_space(path: &Path) -> Option<u64> {
    let mut p = path;
    let p = loop {
        let probe = if p.as_os_str().is_empty() { Path::new(".") } else { p };
        if probe.exists() {
            break probe;
        }
        p = p.parent()?;
    };
    let c = CString::new(p.as_os_str().as_bytes()).ok()?;
    // SAFETY: `c` is a valid NUL-terminated path and `s` a writable statvfs.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)] // the field widths differ between platforms
    Some(s.f_bavail as u64 * s.f_frsize as u64)
}

/// This process's peak resident memory so far, in bytes.
pub fn peak_rss() -> Option<u64> {
    // SAFETY: `u` is a writable rusage.
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) } != 0 {
        return None;
    }
    let max = u64::try_from(u.ru_maxrss).ok()?;
    // macOS reports bytes; Linux and the BSDs report KiB.
    if cfg!(target_os = "macos") { Some(max) } else { Some(max * 1024) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_space_and_peak_rss_are_plausible() {
        let dir = tempfile::tempdir().unwrap();
        let free = free_space(dir.path()).unwrap();
        assert!(free > 0);
        // A path that doesn't exist yet is answered by its nearest existing ancestor.
        let later = free_space(&dir.path().join("not/yet/there")).unwrap();
        assert!(later.abs_diff(free) < 1 << 30, "{free} vs {later}");
        assert!(free_space(Path::new("relative-dir-that-does-not-exist")).is_some());
        let rss = peak_rss().unwrap();
        assert!((1 << 20..1 << 40).contains(&rss), "{rss}");
    }
}
