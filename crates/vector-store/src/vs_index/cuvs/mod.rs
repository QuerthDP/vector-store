/*
 * Copyright 2026-present ScyllaDB
 * SPDX-License-Identifier: LicenseRef-ScyllaDB-Source-Available-1.1
 */

mod device;
mod index;
mod params;

use crate::ColumnName;
use crate::Config;
use crate::IndexKey;
use crate::Limit;
use crate::Vector;
use crate::VsIndexFactory;
use crate::db_index::DbIndex;
use crate::perf;
use crate::table::PartitionId;
use crate::table::Table;
use crate::table::TableSearch;
use crate::vs_index;
use crate::vs_index::Message;
use crate::vs_index::VsIndexModify;
use crate::vs_index::VsIndexSearch;
use crate::vs_index::actor::AnnR;
use crate::vs_index::actor::empty_column_values;
use crate::vs_index::factory::VsIndexConfiguration;
use anyhow::anyhow;
use anyhow::bail;
use index::CuvsIndex;
use params::CagraParams;
use std::sync::Arc;
use std::sync::RwLock;
use std::thread;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tracing::Instrument;
use tracing::debug;
use tracing::debug_span;
use tracing::error;
use tracing::warn;

const BUILD_INTERVAL: Duration = Duration::from_secs(5);

pub struct CuvsIndexFactory {
    build_interval: Duration,
}

impl VsIndexFactory for CuvsIndexFactory {
    fn create_index(
        &self,
        index: VsIndexConfiguration,
        table: Arc<RwLock<Table>>,
        _db_index: mpsc::Sender<DbIndex>,
    ) -> anyhow::Result<(mpsc::Sender<VsIndexModify>, mpsc::Sender<VsIndexSearch>)> {
        let is_global = table
            .read()
            .unwrap()
            .index_id(&index.key)
            .is_some_and(|id| id.is_global());
        if !is_global {
            bail!("cuVS does not support local indexes yet: {}", index.key);
        }
        let params = CagraParams::try_from(&index)?;
        new(index.key, params, self.build_interval, table)
    }

    fn index_engine_version(&self) -> String {
        match cuvs::version::version() {
            Ok((major, minor, patch)) => format!("cuvs-{major}.{minor}.{patch}"),
            Err(err) => format!("cuvs-unknown ({err})"),
        }
    }
}

pub fn new_cuvs(config_rx: watch::Receiver<Arc<Config>>) -> anyhow::Result<CuvsIndexFactory> {
    cuvs::Resources::new().map_err(|err| {
        anyhow!(
            "failed to initialize cuVS/CUDA resources: {err}. \
             Check that the machine has a GPU with a working NVIDIA driver, \
             or unset VECTOR_STORE_USE_GPU to fall back to the default USearch backend."
        )
    })?;
    let build_interval = config_rx
        .borrow()
        .cuvs_build_interval
        .unwrap_or(BUILD_INTERVAL);
    Ok(CuvsIndexFactory { build_interval })
}

enum Request {
    Message(Message),
    Flush,
}

fn new(
    index_key: IndexKey,
    params: CagraParams,
    build_interval: Duration,
    table: Arc<RwLock<impl TableSearch + Send + Sync + 'static>>,
) -> anyhow::Result<(mpsc::Sender<VsIndexModify>, mpsc::Sender<VsIndexSearch>)> {
    let channel_size = perf::channel_size().into();
    let (tx_modify, mut rx_modify) = mpsc::channel(channel_size);
    let (tx_search, mut rx_search) = mpsc::channel(channel_size);
    let (tx_gpu, mut rx_gpu) = mpsc::channel(channel_size);
    let built = Arc::new(Notify::new());
    let batch_size = channel_size;

    let thread_key = index_key.clone();
    let thread_built = Arc::clone(&built);
    thread::Builder::new()
        .name(format!("cuvs-{index_key}"))
        .spawn(move || {
            let mut index = match CuvsIndex::new(params) {
                Ok(index) => index,
                Err(err) => {
                    error!("unable to create cuVS index for {thread_key}: {err}");
                    // Draining keeps senders from blocking, so every search gets
                    // an error rather than hanging.
                    while let Some(request) = rx_gpu.blocking_recv() {
                        if let Request::Message(msg) = request {
                            reject(msg, anyhow!("cuVS index is unavailable: {err}"));
                        }
                    }
                    return;
                }
            };

            debug!("cuVS thread starting for {thread_key}");
            // Searches queued back to back go to the GPU together, so they
            // share the transfers and stream syncs of a single search.
            let mut searches = Vec::new();
            loop {
                let request = if searches.is_empty() {
                    let Some(request) = rx_gpu.blocking_recv() else {
                        break;
                    };
                    request
                } else {
                    let Ok(request) = rx_gpu.try_recv() else {
                        ann(&index, table.as_ref(), std::mem::take(&mut searches));
                        continue;
                    };
                    request
                };
                handle(
                    &mut index,
                    &thread_built,
                    table.as_ref(),
                    &thread_key,
                    &mut searches,
                    request,
                );
                if searches.len() >= batch_size {
                    ann(&index, table.as_ref(), std::mem::take(&mut searches));
                }
            }
            debug!("cuVS thread finished for {thread_key}");
        })
        .map_err(|err| anyhow!("unable to spawn cuVS thread for {index_key}: {err}"))?;

    let span_key = index_key.clone();
    tokio::spawn(perf::hotpath_async(
        async move {
            debug!("starting");

            // Restarts after each build, so a long build can't trigger the next one right away.
            let next_build = tokio::time::sleep(Duration::ZERO);
            tokio::pin!(next_build);
            let mut build_queued = false;

            loop {
                tokio::select! {
                    // Prefer real work over firing the rebuild timer.
                    biased;

                    msg = vs_index::recv(&mut rx_search, &mut rx_modify) => {
                        let Some(msg) = msg else {
                            break;
                        };
                        if tx_gpu.send(Request::Message(msg)).await.is_err() {
                            break;
                        }
                    }
                    _ = &mut next_build, if !build_queued => {
                        build_queued = true;
                        if tx_gpu.send(Request::Flush).await.is_err() {
                            break;
                        }
                    }
                    _ = built.notified(), if build_queued => {
                        build_queued = false;
                        next_build
                            .as_mut()
                            .reset(tokio::time::Instant::now() + build_interval);
                    }
                }
            }

            debug!("finished");
        }
        .instrument(debug_span!("cuvs", "{span_key}")),
    ));

    Ok((tx_modify, tx_search))
}

fn reject(msg: Message, err: anyhow::Error) {
    match msg {
        Message::Search(VsIndexSearch::Ann { tx, .. } | VsIndexSearch::FilteredAnn { tx, .. }) => {
            _ = tx.send(Err(err));
        }
        Message::Search(VsIndexSearch::Count { tx, .. }) => {
            _ = tx.send(Err(err));
        }
        Message::Modify(_) => {}
    }
}

fn handle(
    index: &mut CuvsIndex,
    built: &Notify,
    table: &RwLock<impl TableSearch>,
    index_key: &IndexKey,
    searches: &mut Vec<AnnRequest>,
    request: Request,
) {
    match request {
        Request::Flush => {
            // A build replaces the graph, so the searches queued before it
            // are answered first.
            ann(index, table, std::mem::take(searches));
            if let Err(err) = index.build() {
                error!("Unable to build cuVS index {index_key}: {err}");
            }
            built.notify_one();
        }
        Request::Message(Message::Modify(VsIndexModify::AddVector {
            primary_id,
            embedding,
            in_progress,
            ..
        })) => {
            index.add(primary_id, &embedding, in_progress);
        }
        Request::Message(Message::Modify(VsIndexModify::RemoveVector {
            primary_id,
            in_progress,
            ..
        })) => {
            index.remove(primary_id, in_progress);
        }
        Request::Message(Message::Modify(VsIndexModify::RemovePartition { .. })) => {
            warn!("not implemented yet");
        }
        Request::Message(Message::Search(VsIndexSearch::Count { index_key, tx })) => {
            let result = match table.read().unwrap().index_id(&index_key) {
                Some(_) => Ok(index.count()),
                None => Err(anyhow!("index id not found for index key {index_key}")),
            };
            _ = tx.send(result);
        }
        Request::Message(Message::Search(VsIndexSearch::Ann {
            index_key,
            embedding,
            limit,
            return_columns,
            tx,
        })) => {
            searches.push(AnnRequest {
                index_key,
                embedding,
                limit,
                return_columns,
                tx,
            });
        }
        Request::Message(Message::Search(VsIndexSearch::FilteredAnn { tx, .. })) => {
            _ = tx.send(Err(anyhow!(
                "cuVS index filtered search is not implemented yet"
            )));
        }
    }
}

struct AnnRequest {
    index_key: IndexKey,
    embedding: Vector,
    limit: Limit,
    return_columns: Arc<[ColumnName]>,
    tx: oneshot::Sender<AnnR>,
}

/// Answers every request, searching the graph once for those that are valid.
fn ann(index: &CuvsIndex, table: &RwLock<impl TableSearch>, requests: Vec<AnnRequest>) {
    let mut searches = Vec::with_capacity(requests.len());
    for request in requests {
        match prepare_ann(index, table, &request) {
            Ok(Some(partition_id)) => searches.push((request, partition_id)),
            Ok(None) => {
                _ = request.tx.send(Ok((
                    vec![],
                    vec![],
                    empty_column_values(&request.return_columns),
                )));
            }
            Err(err) => {
                _ = request.tx.send(Err(err));
            }
        }
    }
    if searches.is_empty() {
        return;
    }

    let queries: Vec<_> = searches
        .iter()
        .map(|(request, _)| (&request.embedding, request.limit))
        .collect();
    let found = match index.search(&queries) {
        Ok(found) => found,
        Err(err) => {
            // `anyhow::Error` is not `Clone`, so each request gets its own.
            for (request, _) in searches {
                _ = request.tx.send(Err(anyhow!("{err:#}")));
            }
            return;
        }
    };

    let table = table.read().unwrap();
    for ((request, partition_id), matches) in searches.into_iter().zip(found) {
        let mut primary_keys = Vec::new();
        let mut distances = Vec::new();
        let mut column_values = empty_column_values(&request.return_columns);
        for (primary_id, distance) in matches {
            let Some(primary_key) = table.primary_key(partition_id, primary_id) else {
                continue;
            };
            primary_keys.push(primary_key);
            distances.push(distance);
            for (column, values) in &mut column_values {
                values.push(table.column_value_for(partition_id, primary_id, column));
            }
        }
        _ = request
            .tx
            .send(Ok((primary_keys, distances, column_values)));
    }
}

/// Checks what can fail for one request alone, so that it does not fail the
/// whole batch, and finds its partition, if the index has one.
fn prepare_ann(
    index: &CuvsIndex,
    table: &RwLock<impl TableSearch>,
    request: &AnnRequest,
) -> anyhow::Result<Option<PartitionId>> {
    index.validate(&request.embedding)?;

    let table = table.read().unwrap();
    let Some((partition_id, _)) = table.partition_id(&request.index_key, None) else {
        warn!(
            "partition id not found for index key {} during ann",
            request.index_key
        );
        return Ok(None);
    };

    // The graph keeps the vectors on the GPU only, so the indexed column
    // cannot be returned.
    if let Some(target_column) = table
        .target_column(partition_id.index_id())
        .filter(|target_column| request.return_columns.contains(target_column))
    {
        bail!("returning the indexed column '{target_column}' is not supported by cuVS");
    }
    Ok(Some(partition_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Connectivity;
    use crate::Dimensions;
    use crate::ExpansionAdd;
    use crate::ExpansionSearch;
    use crate::IndexKey;
    use crate::NonemptyArc;
    use crate::Quantization;
    use crate::SpaceType;
    use scylla::cluster::metadata::NativeType;
    use std::collections::HashMap;
    use std::num::NonZeroUsize;

    #[test]
    fn index_engine_version_reports_cuvs_library_version() {
        let factory = CuvsIndexFactory {
            build_interval: BUILD_INTERVAL,
        };
        let (major, minor, patch) = cuvs::version::version().unwrap();
        assert_eq!(
            factory.index_engine_version(),
            format!("cuvs-{major}.{minor}.{patch}")
        );
    }

    #[tokio::test]
    async fn create_index_rejects_a_local_index() {
        let index_key = IndexKey::new(&"vector".into(), &"store".into());
        let table = Arc::new(RwLock::new(
            Table::new(
                index_key.clone(),
                NonemptyArc::new(["pk"]).unwrap(),
                NonZeroUsize::new(1).unwrap(),
                Some(NonemptyArc::new(["pk"]).unwrap()),
                NonemptyArc::new(["embedding"]).unwrap(),
                Arc::new([]),
                Arc::new(HashMap::from([("pk".into(), NativeType::Int)])),
            )
            .unwrap(),
        ));

        let factory = CuvsIndexFactory {
            build_interval: BUILD_INTERVAL,
        };
        let err = factory
            .create_index(
                VsIndexConfiguration {
                    key: index_key,
                    dimensions: Dimensions::from(NonZeroUsize::new(3).unwrap()),
                    connectivity: Connectivity::default(),
                    expansion_add: ExpansionAdd::default(),
                    expansion_search: ExpansionSearch::default(),
                    space_type: SpaceType::default(),
                    quantization: Quantization::default(),
                },
                table,
                mpsc::channel(1).0,
            )
            .unwrap_err();
        assert!(err.to_string().contains("local indexes"));
    }
}
