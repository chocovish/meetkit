//! Gives memory back to the system once a recording is over.
//!
//! A recording needs about 100 MB, mostly for pictures and uploads. When glibc sees such large buffers
//! being freed, it decides to keep up to 64 MB per thread for the next time. A server that recorded
//! once would then hold on to that memory for good.

/// Call this once, at the start of the program. It applies to the whole process.
pub fn return_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // Safe: only changes settings. These are glibc's initial values, but setting them stops it from
    // raising them. That costs about 0.03 CPU cores while recording.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 << 10);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 128 << 10);
    }
}

/// Also give back what lies free between things still in use. Takes about a millisecond.
pub(crate) fn trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // Safe: only touches memory that nobody uses.
    unsafe {
        libc::malloc_trim(0);
    }
}
