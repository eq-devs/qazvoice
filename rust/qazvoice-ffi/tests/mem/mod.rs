//! Memory readings for the memory tests (Linux only; `None` elsewhere).

/// Memory of this process that is its own (not a file's pages), in MB, after
/// the allocator has handed back what it only keeps for later.
pub fn resident_mb() -> Option<f64> {
    trim();
    let roll = std::fs::read_to_string("/proc/self/smaps_rollup").ok()?;
    field(&roll, "Anonymous:")
}

/// The most memory this process has held at once, in MB.
#[allow(dead_code)]
pub fn peak_mb() -> Option<f64> {
    field(&std::fs::read_to_string("/proc/self/status").ok()?, "VmHWM:")
}

/// Forgets the peak so far, so [`peak_mb`] reports the peak from here on.
#[allow(dead_code)]
pub fn reset_peak() {
    // "5" clears the peak resident set size (proc(5), Linux 4.0 and later).
    // Where it cannot be written the peak simply stays, and a test that
    // compares against it fails on the safe side.
    let _ = std::fs::write("/proc/self/clear_refs", "5");
}

fn field(text: &str, key: &str) -> Option<f64> {
    let kb: f64 = text.lines().find(|l| l.starts_with(key))?.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb / 1024.0)
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim() {
    extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    // glibc keeps freed memory for reuse; other allocators hand it back sooner.
    unsafe { malloc_trim(0) };
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim() {}
