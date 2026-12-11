/*
 * Copyright 2026-present ScyllaDB
 * SPDX-License-Identifier: LicenseRef-ScyllaDB-Source-Available-1.1
 */

use crate::db_basic;
use crate::db_basic::RangeScanFn;
use crate::vs_index::cuvs_test_config;
use crate::vs_index::setup_store;
use crate::vs_index::setup_store_and_wait_for_index;
use crate::wait_for_value;
use futures::future::join_all;
use httpapi::IndexStatus;
use httpapi::PostIndexAnnResponse;
use scylla::cluster::metadata::NativeType;
use scylla::value::CqlValue;
use std::num::NonZeroUsize;
use std::time::Duration;
use tokio::sync::mpsc;
use vector_store::DbIndexPartitioning;

/// Serves the first batch of rows, then the next one a second later.
fn scan_in_two_batches(mut first: RangeScanFn, mut next: RangeScanFn) -> RangeScanFn {
    Box::new(move || {
        let (tx, rx) = mpsc::channel(1);
        let (mut first, mut next) = (first(), next());
        tokio::spawn(async move {
            while let Some(row) = first.recv().await {
                if tx.send(row).await.is_err() {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            while let Some(row) = next.recv().await {
                if tx.send(row).await.is_err() {
                    return;
                }
            }
        });
        rx
    })
}

#[tokio::test]
async fn full_scan_is_serving_only_once_its_rows_are_built() {
    crate::enable_tracing();

    // The last row comes after a build, so it waits for the next one.
    let first = db_basic::range_scan_fn_vectors([
        ([CqlValue::Int(1)], Some(vec![1., 1., 1.].into()), [], 10),
        ([CqlValue::Int(2)], Some(vec![2., -2., 2.].into()), [], 10),
        ([CqlValue::Int(3)], Some(vec![3., 3., 3.].into()), [], 10),
    ]);
    let last = db_basic::range_scan_fn_vectors([(
        [CqlValue::Int(4)],
        Some(vec![4., 4., 4.].into()),
        [],
        10,
    )]);
    let range_scan_fn = scan_in_two_batches(first, last);
    let (run, index, _db) = setup_store(
        cuvs_test_config(),
        DbIndexPartitioning::Global,
        ["pk".into()],
        1,
        [("pk".to_string().into(), NativeType::Int)],
        Some(range_scan_fn),
        None,
    )
    .await;
    let (client, _server, _config_tx) = run.await;

    let keyspace_name = index.keyspace_name.clone().into();
    let index_name = index.index_name.clone().into();
    let status = wait_for_value(
        || async {
            client
                .index_status(&keyspace_name, &index_name)
                .await
                .ok()
                .filter(|status| status.status == IndexStatus::Serving)
        },
        "Waiting for index to be serving",
    )
    .await;
    assert_eq!(status.count, 4);
}

#[tokio::test]
async fn a_non_finite_vector_does_not_stall_the_full_scan() {
    crate::enable_tracing();

    setup_store_and_wait_for_index(
        cuvs_test_config(),
        DbIndexPartitioning::Global,
        ["pk".into()],
        1,
        [("pk".to_string().into(), NativeType::Int)],
        Some(db_basic::range_scan_fn_vectors([
            ([CqlValue::Int(1)], Some(vec![1., 1., 1.].into()), [], 10),
            ([CqlValue::Int(2)], Some(vec![2., -2., 2.].into()), [], 10),
            ([CqlValue::Int(3)], Some(vec![3., 3., 3.].into()), [], 10),
            ([CqlValue::Int(4)], Some(vec![f32::NAN; 3].into()), [], 10),
        ])),
        None,
        Some(3),
    )
    .await;
}

#[tokio::test]
async fn a_non_finite_update_is_served_only_once_the_old_row_is_built_out() {
    crate::enable_tracing();

    // The update comes after a build, so the old row waits for the next one.
    let first = db_basic::range_scan_fn_vectors([
        ([CqlValue::Int(1)], Some(vec![1., 1., 1.].into()), [], 10),
        ([CqlValue::Int(2)], Some(vec![2., -2., 2.].into()), [], 10),
        ([CqlValue::Int(3)], Some(vec![3., 3., 3.].into()), [], 10),
    ]);
    let update = db_basic::range_scan_fn_vectors([(
        [CqlValue::Int(1)],
        Some(vec![f32::NAN; 3].into()),
        [],
        20,
    )]);
    let range_scan_fn = scan_in_two_batches(first, update);
    let (run, index, _db) = setup_store(
        cuvs_test_config(),
        DbIndexPartitioning::Global,
        ["pk".into()],
        1,
        [("pk".to_string().into(), NativeType::Int)],
        Some(range_scan_fn),
        None,
    )
    .await;
    let (client, _server, _config_tx) = run.await;

    let keyspace_name = index.keyspace_name.clone().into();
    let index_name = index.index_name.clone().into();
    let status = wait_for_value(
        || async {
            client
                .index_status(&keyspace_name, &index_name)
                .await
                .ok()
                .filter(|status| status.status == IndexStatus::Serving)
        },
        "Waiting for index to be serving",
    )
    .await;
    assert_eq!(status.count, 2);
}

#[tokio::test]
async fn concurrent_searches_each_get_their_own_answer() {
    crate::enable_tracing();

    const ROWS: i32 = 64;
    let row = |pk: i32| vec![pk as f32, -(pk as f32), 1.];
    let (index, client, _db, _server) = setup_store_and_wait_for_index(
        cuvs_test_config(),
        DbIndexPartitioning::Global,
        ["pk".into()],
        1,
        [("pk".to_string().into(), NativeType::Int)],
        Some(db_basic::range_scan_fn_vectors(
            (0..ROWS)
                .map(|pk| ([CqlValue::Int(pk)], Some(row(pk).into()), [], 10))
                .collect::<Vec<_>>(),
        )),
        None,
        Some(ROWS as usize),
    )
    .await;

    let keyspace_name = index.keyspace_name.clone().into();
    let index_name = index.index_name.clone().into();
    let limit = NonZeroUsize::new(1).unwrap().into();
    // Every fourth request has the wrong dimensions, so it fails among the others.
    let responses = join_all((0..ROWS).map(|pk| {
        let vector = if pk % 4 == 2 {
            vec![pk as f32; 2]
        } else {
            row(pk)
        };
        client.post_ann(&keyspace_name, &index_name, vector.into(), None, limit)
    }))
    .await;

    for (pk, response) in (0..ROWS).zip(responses) {
        if pk % 4 == 2 {
            assert!(!response.status().is_success(), "request {pk} must fail");
            continue;
        }
        let response = response.json::<PostIndexAnnResponse>().await.unwrap();
        let found: Vec<_> = response.primary_keys[&"pk".into()]
            .iter()
            .map(|pk| pk.as_i64().unwrap())
            .collect();
        assert_eq!(found, vec![pk as i64], "request {pk} got another answer");
    }
}
