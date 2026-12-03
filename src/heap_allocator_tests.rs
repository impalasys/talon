// Copyright (C) 2026 Impala Systems, Inc.
// SPDX-License-Identifier: AGPL-3.0-only

//! Integration checks shared by the three heap-profile host binary tests.

fn thread_allocated() -> u64 {
    let mut allocated = 0_u64;
    let mut size = std::mem::size_of_val(&allocated);
    // SAFETY: thread.allocated returns a uint64_t into an appropriately sized
    // buffer. This read does not retain the pointer or change allocator state.
    let status = unsafe {
        tikv_jemalloc_sys::mallctl(
            c"thread.allocated".as_ptr(),
            (&mut allocated as *mut u64).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    assert_eq!(status, 0, "jemalloc thread accounting is available");
    allocated
}

#[test]
fn rust_allocations_reach_jemalloc() {
    let before = thread_allocated();
    let bytes = std::hint::black_box(vec![0_u8; 8 * 1024 * 1024]);
    let after = thread_allocated();
    assert!(after >= before + bytes.len() as u64);
    std::hint::black_box(&bytes);
}

#[test]
fn application_heap_profiler_writes_profile_and_stats() {
    let directory = tempfile::tempdir().unwrap();
    crate::talon::observability::profiling::init_heap_profiler_from_env(|name| match name {
        "TALON_HEAP_PROFILE_ENABLED" => Some("true".to_string()),
        "TALON_HEAP_PROFILE_DIR" => Some(directory.path().to_string_lossy().into_owned()),
        _ => None,
    })
    .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let files = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.metadata().is_ok_and(|metadata| metadata.len() > 0))
            .collect::<Vec<_>>();
        let has = |extension| {
            files
                .iter()
                .any(|path| path.extension().is_some_and(|value| value == extension))
        };
        if has("heap") && has("json") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the application profiler did not write both artifacts: {files:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
