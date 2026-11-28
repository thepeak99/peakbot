//! `peakbot::arena_cap` contract (glibc only).
//!
//! The production function runs before Tokio starts; tests never mutate this
//! process's allocator settings. Instead, non-ignored parents spawn the test
//! binary as a child (the `#[ignore]` fixture below), where applying
//! `mallopt(M_ARENA_MAX, 2)` is safe and isolated. Arena counts come from
//! glibc's own `malloc_stats()` output and are delta-based: once the cap is
//! applied, churning threads may add at most one non-main arena.

#![cfg(all(target_os = "linux", target_env = "gnu", feature = "host"))]

use std::process::{Command, Output};
use std::sync::{Arc, Barrier};

const CHILD_ENV: &str = "PEAKBOT_ARENA_CAP_TEST_CHILD";
const MODE_ENV: &str = "PEAKBOT_ARENA_CAP_TEST_MODE";
const CHILD_TEST: &str = "arena_cap_child_main";

fn run_child(mode: &str, malloc_arena_max: Option<&str>) -> Output {
    let mut cmd = Command::new(std::env::current_exe().expect("test binary path"));
    cmd.args([
        CHILD_TEST,
        "--exact",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ]);
    cmd.env(CHILD_ENV, "1").env(MODE_ENV, mode);
    match malloc_arena_max {
        Some(value) => cmd.env("MALLOC_ARENA_MAX", value),
        None => cmd.env_remove("MALLOC_ARENA_MAX"),
    };
    cmd.output().expect("spawn the child test process")
}

fn child_succeeds(mode: &str, malloc_arena_max: Option<&str>) {
    let output = run_child(mode, malloc_arena_max);
    assert!(
        output.status.success(),
        "child `{mode}` failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn unset_malloc_arena_max_applies_the_cap_and_bounds_new_arenas() {
    child_succeeds("capped", None);
}

#[test]
fn empty_malloc_arena_max_applies_the_cap_and_bounds_new_arenas() {
    child_succeeds("capped", Some(""));
}

#[test]
fn nonempty_malloc_arena_max_reports_env_override() {
    child_succeeds("override", Some("8"));
}

/// Spawned only by the parents above. Asserts inside the child so a failure
/// carries the child's own evidence.
#[test]
#[ignore = "spawned out-of-process by the non-ignored arena_cap parents"]
fn arena_cap_child_main() {
    assert_eq!(
        std::env::var(CHILD_ENV).as_deref(),
        Ok("1"),
        "this test is a child-process fixture"
    );
    let mode = std::env::var(MODE_ENV).expect("child mode");

    let cap = peakbot::arena_cap::apply_before_runtime();
    let reported = format!("{:?}", cap);
    cap.report();

    match mode.as_str() {
        "capped" => {
            assert!(
                reported.contains("Applied"),
                "unset/empty MALLOC_ARENA_MAX must apply the cap; report was {reported}"
            );
            let baseline = arena_count();
            churn_threads(8);
            let after = arena_count();
            assert!(
                after.saturating_sub(baseline) <= 1,
                "cap 2 allows at most one new non-main arena; observed {baseline} -> {after}"
            );
        }
        "override" => assert!(
            reported.contains("EnvOverride"),
            "a non-empty MALLOC_ARENA_MAX must not be overridden; report was {reported}"
        ),
        other => panic!("unknown child mode `{other}`"),
    }
}

/// glibc arena count from `malloc_stats()`'s `Arena N:` sections. Called only
/// in the child process, so redirecting fd 2 cannot corrupt test output.
fn arena_count() -> usize {
    use std::os::fd::AsRawFd;
    let path = std::env::temp_dir().join(format!(
        "peakbot-arena-stats-{}-{:?}.txt",
        std::process::id(),
        std::thread::current().id()
    ));
    let file = std::fs::File::create(&path).expect("stats file");

    let saved = unsafe { libc::dup(libc::STDERR_FILENO) };
    assert!(saved >= 0, "dup stderr");
    assert!(
        unsafe { libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO) } >= 0,
        "redirect stderr"
    );
    unsafe {
        libc::malloc_stats();
        libc::fflush(std::ptr::null_mut());
    }
    assert!(
        unsafe { libc::dup2(saved, libc::STDERR_FILENO) } >= 0,
        "restore stderr"
    );
    unsafe { libc::close(saved) };
    drop(file);

    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let _ = std::fs::remove_file(&path);
    text.lines()
        .filter(|line| line.trim_start().starts_with("Arena "))
        .count()
}

/// Force arena assignment: threads start together, then repeatedly allocate
/// and free sub-mmap-threshold blocks. With the cap in place glibc can mint
/// at most one non-main arena for all of them.
fn churn_threads(threads: usize) {
    let barrier = Arc::new(Barrier::new(threads));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            let barrier = Arc::clone(&barrier);
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..64 {
                    let mut block = vec![0u8; 64 * 1024];
                    block[0] = 1;
                    let last = block.len() - 1;
                    block[last] = 2;
                    std::hint::black_box(&block);
                }
            });
        }
    });
}
