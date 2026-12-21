//! Safe wrappers around glibc allocator tuning and `malloc_trim`.
//!
//! Kept in a tiny dependency crate so the server crate itself can stay under
//! `#![forbid(unsafe_code)]`; unsupported targets compile to no-ops.

/// Configure glibc to use one arena and a fixed small mmap threshold so large
/// transient request/media buffers are returned to the OS when freed.
pub fn configure() {
    imp::configure();
}

/// Ask glibc to return free heap pages to the OS. No-op elsewhere.
pub fn trim() {
    imp::trim();
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod imp {
    unsafe extern "C" {
        fn mallopt(param: i32, value: i32) -> i32;
        fn malloc_trim(pad: usize) -> i32;
    }

    const M_TRIM_THRESHOLD: i32 = -1;
    const M_MMAP_THRESHOLD: i32 = -3;
    const M_ARENA_MAX: i32 = -8;

    pub fn configure() {
        // SAFETY: mallopt only updates glibc malloc tuning parameters. These
        // constants are stable glibc <malloc.h> values on Linux; failures are
        // harmless and leave the default allocator behavior in place.
        unsafe {
            mallopt(M_MMAP_THRESHOLD, 128 * 1024);
            mallopt(M_TRIM_THRESHOLD, 128 * 1024);
            mallopt(M_ARENA_MAX, 1);
        }
    }

    pub fn trim() {
        // SAFETY: malloc_trim(0) has no pointer arguments and is safe to call
        // at any time from any thread; it only releases free heap pages.
        unsafe {
            malloc_trim(0);
        }
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
mod imp {
    pub fn configure() {}
    pub fn trim() {}
}
