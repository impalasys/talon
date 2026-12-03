// Copyright (C) 2026 Impala Systems, Inc.
// SPDX-License-Identifier: AGPL-3.0-only

use std::{env, path::PathBuf, time::Duration};

use monty_pool::{on_print_sync, Pool, PoolConfig, ReplConfig, TurnEvent};
use monty_types::{ExcType, MontyObject, ResourceLimits};

async fn executes_code_in(binary: PathBuf) {
    let mut config = PoolConfig::subprocess(binary);
    config.min_processes = 0;
    config.max_processes = 1;
    config.checkout_timeout = Some(Duration::from_secs(5));
    config.request_timeout = Some(Duration::from_secs(5));

    let pool = Pool::new(config)
        .await
        .expect("embedded worker pool starts");
    let mut session = pool
        .checkout(&ReplConfig::default())
        .await
        .expect("embedded worker checkout succeeds");
    let mut on_print = on_print_sync(|_, _| {});
    let event = session
        .feed("1 + 1", vec![], vec![], true, &mut on_print)
        .await
        .expect("embedded worker executes code");

    match event {
        TurnEvent::Complete(value) => assert_eq!(value, MontyObject::int(2)),
        event => panic!("expected completion, got {event:?}"),
    }
}

#[tokio::test]
async fn talon_host_binaries_embed_monty_worker() {
    executes_code_in(PathBuf::from(env!("CARGO_BIN_EXE_talon-node"))).await;
    executes_code_in(PathBuf::from(env!("CARGO_BIN_EXE_talon-worker"))).await;
    executes_code_in(PathBuf::from(env!("CARGO_BIN_EXE_talon-server"))).await;
}

async fn refuses_oversized_allocation_in(binary: PathBuf) {
    let mut config = PoolConfig::subprocess(binary.clone());
    config.min_processes = 0;
    config.max_processes = 1;
    config.request_timeout = Some(Duration::from_secs(10));
    config.checkout_timeout = Some(Duration::from_secs(10));
    let pool = Pool::new(config).await.unwrap();
    let mut session = pool
        .checkout(&ReplConfig {
            limits: Some(ResourceLimits::default().max_memory(1024 * 1024)),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut on_print = on_print_sync(|_, _| {});
    let error = session
        .feed(
            "'x' * (32 * 1024 * 1024)",
            vec![],
            vec![],
            true,
            &mut on_print,
        )
        .await
        .unwrap_err();
    match error {
        monty_pool::PoolError::Runtime(exception) => {
            assert_eq!(exception.exc_type(), ExcType::MemoryError)
        }
        error => panic!("expected a memory-limit error, got {error:?}"),
    }
    // An exhausted worker must not damage its Talon host or future workers.
    executes_code_in(binary).await;
}

#[tokio::test]
async fn embedded_workers_enforce_allocator_memory_limits() {
    for binary in [
        env!("CARGO_BIN_EXE_talon-node"),
        env!("CARGO_BIN_EXE_talon-worker"),
        env!("CARGO_BIN_EXE_talon-server"),
    ] {
        refuses_oversized_allocation_in(PathBuf::from(binary)).await;
    }
}

#[tokio::test]
async fn embedded_type_checker_reads_bundled_python_stubs() {
    let config = PoolConfig::subprocess(PathBuf::from(env!("CARGO_BIN_EXE_talon-node")));
    let pool = Pool::new(config).await.unwrap();
    let mut session = pool
        .checkout(&ReplConfig {
            type_check: true,
            limits: Some(ResourceLimits::default().max_memory(64 * 1024 * 1024)),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut on_print = on_print_sync(|_, _| {});
    let event = session
        .feed(
            "import math\nmath.sqrt(9.0)",
            vec![],
            vec![],
            false,
            &mut on_print,
        )
        .await
        .unwrap();
    match event {
        TurnEvent::Complete(value) => assert_eq!(value, MontyObject::float(3.0)),
        event => panic!("expected type-checked completion, got {event:?}"),
    }
}
