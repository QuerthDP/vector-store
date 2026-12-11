/*
 * Copyright 2026-present ScyllaDB
 * SPDX-License-Identifier: LicenseRef-ScyllaDB-Source-Available-1.1
 */

use crate::AsyncInProgress;
use crate::Dimensions;
use crate::Distance;
use crate::Limit;
use crate::Vector;
use crate::table::PrimaryId;
use crate::vs_index::cuvs::device::DeviceMatrix;
use crate::vs_index::cuvs::params::CagraParams;
use crate::vs_index::validator;
use anyhow::anyhow;
use cuvs::Resources;
use cuvs::neighbors::cagra::Index;
use cuvs::neighbors::cagra::IndexParams;
use cuvs::neighbors::cagra::SearchParams;
use std::collections::HashMap;
use tracing::warn;

#[derive(Debug)]
struct Rows {
    dimensions: usize,
    values: Vec<f32>,
    ids: Vec<PrimaryId>,
    positions: HashMap<PrimaryId, usize>,
}

impl Rows {
    fn new(dimensions: Dimensions) -> Self {
        Self {
            dimensions: dimensions.0.get(),
            values: Vec::new(),
            ids: Vec::new(),
            positions: HashMap::new(),
        }
    }

    fn upsert(&mut self, primary_id: PrimaryId, embedding: &Vector) {
        let values = embedding.as_slice();
        assert_eq!(values.len(), self.dimensions);
        if let Some(&row) = self.positions.get(&primary_id) {
            let start = row * self.dimensions;
            self.values[start..start + self.dimensions].copy_from_slice(values);
            return;
        }
        self.positions.insert(primary_id, self.ids.len());
        self.ids.push(primary_id);
        self.values.extend_from_slice(values);
    }

    fn remove(&mut self, primary_id: PrimaryId) -> bool {
        let Some(row) = self.positions.remove(&primary_id) else {
            return false;
        };
        let last = self.ids.len() - 1;
        let last_start = last * self.dimensions;
        if row != last {
            let start = row * self.dimensions;
            self.values
                .copy_within(last_start..last_start + self.dimensions, start);
            self.ids[row] = self.ids[last];
            self.positions.insert(self.ids[row], row);
        }
        self.ids.pop();
        self.values.truncate(last_start);
        true
    }
}

/// A CAGRA index and the device memory it reads, which `Index<'d>` only borrows.
#[derive(Debug)]
struct BuiltIndex {
    // DO NOT REORDER: `index` borrows `_dataset` and must drop first.
    index: Index<'static>,
    _dataset: DeviceMatrix<f32>,
    /// The id of each graph row at build time.
    ids: Vec<PrimaryId>,
}

impl BuiltIndex {
    fn build(
        resources: &Resources,
        index_params: &IndexParams,
        rows: &Rows,
    ) -> anyhow::Result<Self> {
        let row_count = rows.ids.len();
        let dataset = DeviceMatrix::from_host(resources, &rows.values, row_count, rows.dimensions)?;

        let index = Index::build(resources, index_params, &dataset)
            .map_err(|err| anyhow!("failed to build cuVS CAGRA index: {err}"))?;

        // The build returns before its kernels finish, so wait for them here.
        resources
            .sync_stream()
            .map_err(|err| anyhow!("failed to build cuVS CAGRA index: {err}"))?;

        // SAFETY: the index keeps a pointer to the device rows of `dataset`
        // rather than a copy. Moving `dataset` into the struct below doesn't
        // move those rows, and `index` is dropped before `_dataset`.
        let index: Index<'static> = unsafe { std::mem::transmute(index) };

        Ok(Self {
            index,
            _dataset: dataset,
            ids: rows.ids.clone(),
        })
    }

    /// Searches `queries`, packed rows of `dimensions` values, in one call,
    /// returning `limit` slots per query.
    fn search(
        &self,
        resources: &Resources,
        params: &SearchParams,
        queries: &[f32],
        dimensions: usize,
        limit: usize,
    ) -> anyhow::Result<Vec<Vec<(PrimaryId, f32)>>> {
        let count = queries.len() / dimensions;
        let queries = DeviceMatrix::from_host(resources, queries, count, dimensions)?;

        let mut neighbors = DeviceMatrix::<u32>::new(count, limit)?;
        let mut distances = DeviceMatrix::<f32>::new(count, limit)?;
        self.index
            .search(resources, params, &queries, &mut neighbors, &mut distances)
            .map_err(|err| anyhow!("failed to search cuVS CAGRA index: {err}"))?;

        let neighbors = neighbors.to_host(resources)?;
        let distances = distances.to_host(resources)?;
        Ok(neighbors
            .chunks(limit)
            .zip(distances.chunks(limit))
            .map(|(neighbors, distances)| {
                neighbors
                    .iter()
                    .zip(distances)
                    // Skip the slots CAGRA found no row for.
                    .filter_map(|(&row, &distance)| Some((*self.ids.get(row as usize)?, distance)))
                    .collect()
            })
            .collect())
    }
}

#[derive(Debug)]
pub(super) struct CuvsIndex {
    params: CagraParams,
    rows: Rows,
    built: Option<BuiltIndex>,
    // DO NOT REORDER: `built` was allocated with these and must drop first.
    resources: Resources,
    /// Guards for staged writes, released by the next build, so the index is
    /// not reported as caught up before one has tried to include them.
    pending: Vec<AsyncInProgress>,
    /// Whether the staged rows changed since the last successful build.
    stale: bool,
}

impl CuvsIndex {
    pub(super) fn new(params: CagraParams) -> anyhow::Result<Self> {
        let resources =
            Resources::new().map_err(|err| anyhow!("failed to create cuVS resources: {err}"))?;
        Ok(Self {
            params,
            rows: Rows::new(params.dimensions),
            built: None,
            resources,
            pending: Vec::new(),
            stale: false,
        })
    }

    pub(super) fn add(
        &mut self,
        primary_id: PrimaryId,
        embedding: &Vector,
        in_progress: AsyncInProgress,
    ) {
        // A row whose norm overflows, which NaN and infinity also cause, fails
        // the build, and every rebuild would include it until it is removed.
        let squared_norm: f32 = embedding.as_slice().iter().map(|value| value * value).sum();
        let skipped = if embedding.len() != self.rows.dimensions {
            Some(format!(
                "it has {} dimensions, not {}",
                embedding.len(),
                self.rows.dimensions
            ))
        } else if !squared_norm.is_finite() {
            Some("its squared norm is not finite".to_owned())
        } else {
            None
        };
        if let Some(reason) = skipped {
            warn!("cuVS skips vector {primary_id:?}: {reason}");
            self.stale |= self.rows.remove(primary_id);
            // Keep the guard until the next build drops an update's old row.
            if self.stale {
                self.pending.push(in_progress);
            }
            return;
        }

        self.rows.upsert(primary_id, embedding);
        self.pending.push(in_progress);
        self.stale = true;
    }

    pub(super) fn remove(&mut self, primary_id: PrimaryId, in_progress: AsyncInProgress) {
        if self.rows.remove(primary_id) {
            self.pending.push(in_progress);
            self.stale = true;
        }
    }

    /// Vectors in the last built graph, deliberately not the staged row count.
    pub(super) fn count(&self) -> usize {
        self.built.as_ref().map_or(0, |built| built.ids.len())
    }

    pub(super) fn validate(&self, query: &Vector) -> anyhow::Result<()> {
        validator::embedding_dimensions(query, self.params.dimensions)
    }

    /// Searches the last built graph for every query in one pass, so rows
    /// staged since then are not found. The graph is searched for the largest
    /// limit, and each query's matches are cut to its own.
    pub(super) fn search(
        &self,
        queries: &[(&Vector, Limit)],
    ) -> anyhow::Result<Vec<Vec<(PrimaryId, Distance)>>> {
        for (query, _) in queries {
            self.validate(query)?;
        }

        let Some(built) = &self.built else {
            return Ok(vec![Vec::new(); queries.len()]);
        };
        let Some(limit) = queries.iter().map(|(_, limit)| limit.0.get()).max() else {
            return Ok(Vec::new());
        };

        let limit = limit.min(built.ids.len());
        let search_params = self.params.to_search_params(limit)?;
        let values: Vec<f32> = queries
            .iter()
            .flat_map(|(query, _)| query.as_slice())
            .copied()
            .collect();

        built
            .search(
                &self.resources,
                &search_params,
                &values,
                self.params.dimensions.0.get(),
                limit,
            )?
            .into_iter()
            .zip(queries)
            .map(|(matches, (_, limit))| {
                matches
                    .into_iter()
                    .take(limit.0.get())
                    .map(|(primary_id, distance)| Ok((primary_id, self.params.distance(distance)?)))
                    .collect()
            })
            .collect()
    }

    /// Rebuilds from the staged rows if they changed, releasing their guards
    /// once it returns, even on failure, since a failure that repeats would
    /// otherwise stall the pipeline. A failure keeps the previous graph and
    /// leaves the index stale, so the next build retries.
    pub(super) fn build(&mut self) -> anyhow::Result<()> {
        if !self.stale {
            return Ok(());
        }
        let _released = std::mem::take(&mut self.pending);
        let Some(params) = self.params.fit(self.rows.ids.len()) else {
            // CAGRA rejects fewer than two rows. Dropping the graph is what such
            // a set means.
            self.built = None;
            self.stale = false;
            return Ok(());
        };

        let index_params = params.to_index_params()?;
        self.built = Some(BuiltIndex::build(
            &self.resources,
            &index_params,
            &self.rows,
        )?);
        self.stale = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Connectivity;
    use crate::ExpansionAdd;
    use crate::ExpansionSearch;
    use cuvs::distance::DistanceType;
    use rstest::rstest;
    use std::num::NonZeroUsize;

    fn dimensions(value: usize) -> Dimensions {
        Dimensions::from(NonZeroUsize::new(value).unwrap())
    }

    fn params(dims: usize) -> CagraParams {
        CagraParams {
            dimensions: dimensions(dims),
            metric: DistanceType::L2Expanded,
            graph_degree: *Connectivity::default().as_ref(),
            intermediate_graph_degree: *ExpansionAdd::default().as_ref(),
            expansion_search: *ExpansionSearch::default().as_ref(),
        }
    }

    fn vector(values: &[f32]) -> Vector {
        Vector::from(values.to_vec())
    }

    #[test]
    fn upsert_appends_new_rows() {
        let mut rows = Rows::new(dimensions(2));
        rows.upsert(1.into(), &vector(&[1.0, 2.0]));
        rows.upsert(2.into(), &vector(&[3.0, 4.0]));

        assert_eq!(rows.ids.len(), 2);
        assert_eq!(rows.values, vec![1.0, 2.0, 3.0, 4.0]);
        assert_eq!(rows.ids, vec![1.into(), 2.into()]);
    }

    #[test]
    fn upsert_replaces_existing_row_in_place() {
        let mut rows = Rows::new(dimensions(2));
        rows.upsert(1.into(), &vector(&[1.0, 2.0]));
        rows.upsert(2.into(), &vector(&[3.0, 4.0]));
        rows.upsert(1.into(), &vector(&[9.0, 9.0]));

        assert_eq!(rows.ids.len(), 2, "replacing must not append a row");
        assert_eq!(rows.values, vec![9.0, 9.0, 3.0, 4.0]);
    }

    #[test]
    fn remove_swaps_the_last_row_into_the_hole() {
        let mut rows = Rows::new(dimensions(2));
        rows.upsert(1.into(), &vector(&[1.0, 2.0]));
        rows.upsert(2.into(), &vector(&[3.0, 4.0]));
        rows.upsert(3.into(), &vector(&[5.0, 6.0]));

        assert!(rows.remove(1.into()));

        assert_eq!(rows.ids.len(), 2);
        assert_eq!(rows.values, vec![5.0, 6.0, 3.0, 4.0]);
        assert_eq!(rows.ids, vec![3.into(), 2.into()]);

        rows.upsert(3.into(), &vector(&[7.0, 7.0]));

        assert_eq!(rows.ids.len(), 2, "the swapped row lost its position");
        assert_eq!(rows.values, vec![7.0, 7.0, 3.0, 4.0]);
    }

    #[test]
    fn remove_empties_the_row_set() {
        let mut rows = Rows::new(dimensions(2));
        rows.upsert(1.into(), &vector(&[1.0, 2.0]));

        assert!(rows.remove(1.into()));

        assert_eq!(rows.ids.len(), 0);
        assert!(rows.values.is_empty());
    }

    #[test]
    fn remove_reports_an_id_it_never_held() {
        let mut rows = Rows::new(dimensions(2));
        rows.upsert(1.into(), &vector(&[1.0, 2.0]));

        assert!(!rows.remove(9.into()));
        assert_eq!(rows.ids.len(), 1);
    }

    fn many_vectors(count: usize, dims: usize) -> Vec<Vector> {
        (0..count)
            .map(|row| {
                vector(
                    &(0..dims)
                        .map(|col| (row * dims + col) as f32 * 0.001)
                        .collect::<Vec<_>>(),
                )
            })
            .collect()
    }

    #[test]
    fn count_is_zero_until_a_build_succeeds() {
        let mut index = CuvsIndex::new(params(4)).unwrap();
        for (row, embedding) in many_vectors(256, 4).iter().enumerate() {
            index.add((row as u64).into(), embedding, AsyncInProgress::none());
        }

        assert_eq!(index.count(), 0, "staged rows must not be counted");
        assert_eq!(index.pending.len(), 256);

        index.build().unwrap();

        assert_eq!(index.count(), 256);
        assert_eq!(index.pending.len(), 0);
    }

    #[test]
    fn emptying_the_row_set_drops_the_graph() {
        let mut index = CuvsIndex::new(params(4)).unwrap();
        for (row, embedding) in many_vectors(256, 4).iter().enumerate() {
            index.add((row as u64).into(), embedding, AsyncInProgress::none());
        }
        index.build().unwrap();

        for row in 0..256u64 {
            index.remove(row.into(), AsyncInProgress::none());
        }
        index.build().unwrap();

        assert_eq!(index.count(), 0, "the emptied graph must not be reported");
        assert_eq!(index.pending.len(), 0, "the guards must not be held");
    }

    #[rstest]
    fn a_set_too_small_for_the_degrees_still_gets_a_graph(
        #[values(2, 3, 17, 128, 129)] rows: usize,
    ) {
        let mut index = CuvsIndex::new(params(4)).unwrap();
        for (row, embedding) in many_vectors(rows, 4).iter().enumerate() {
            index.add((row as u64).into(), embedding, AsyncInProgress::none());
        }

        index.build().unwrap();

        assert_eq!(index.count(), rows);
        assert_eq!(index.pending.len(), 0);
    }

    #[test]
    fn a_single_row_gets_no_graph() {
        let mut index = CuvsIndex::new(params(4)).unwrap();
        for (row, embedding) in many_vectors(256, 4).iter().enumerate() {
            index.add((row as u64).into(), embedding, AsyncInProgress::none());
        }
        index.build().unwrap();

        for row in 1..256u64 {
            index.remove(row.into(), AsyncInProgress::none());
        }
        index.build().unwrap();

        assert_eq!(index.count(), 0, "a single row has no graph to count");
        assert_eq!(index.pending.len(), 0, "the guards must not be held");
    }

    #[rstest]
    fn an_unbuildable_vector_is_skipped(
        #[values(vec![f32::NAN; 4], vec![f32::INFINITY; 4], vec![1e20; 4])] values: Vec<f32>,
    ) {
        let mut index = CuvsIndex::new(params(4)).unwrap();
        for (row, embedding) in many_vectors(256, 4).iter().enumerate() {
            index.add((row as u64).into(), embedding, AsyncInProgress::none());
        }
        index.add(256.into(), &vector(&values), AsyncInProgress::none());

        index.build().unwrap();

        assert_eq!(index.count(), 256);
    }

    #[test]
    fn a_vector_of_the_wrong_dimensions_is_skipped() {
        let mut index = CuvsIndex::new(params(4)).unwrap();
        index.add(1.into(), &vector(&[1.0, 2.0, 3.0]), AsyncInProgress::none());

        assert!(index.rows.ids.is_empty());
        assert!(!index.stale);
    }

    #[test]
    fn an_unbuildable_update_removes_the_row() {
        let mut index = CuvsIndex::new(params(4)).unwrap();
        for (row, embedding) in many_vectors(256, 4).iter().enumerate() {
            index.add((row as u64).into(), embedding, AsyncInProgress::none());
        }
        index.add(0.into(), &vector(&[f32::NAN; 4]), AsyncInProgress::none());

        index.build().unwrap();

        assert_eq!(index.count(), 255);
    }

    #[test]
    fn a_failed_build_releases_the_guards_and_retries() {
        let mut index = CuvsIndex::new(params(4)).unwrap();
        for (row, embedding) in many_vectors(256, 4).iter().enumerate() {
            index.add((row as u64).into(), embedding, AsyncInProgress::none());
        }
        index.build().unwrap();

        // Bypasses the check in `add` to stage a row cuVS cannot build.
        index.rows.upsert(256.into(), &vector(&[f32::NAN; 4]));
        index.pending.push(AsyncInProgress::none());
        index.stale = true;

        assert!(index.build().is_err());
        assert_eq!(index.count(), 256, "the previous graph must be kept");
        assert_eq!(index.pending.len(), 0, "the guards must not be held");
        assert!(index.stale, "the next build must retry");
    }

    fn limit(value: usize) -> Limit {
        Limit::from(NonZeroUsize::new(value).unwrap())
    }

    fn built_index(rows: usize) -> CuvsIndex {
        let mut index = CuvsIndex::new(params(4)).unwrap();
        for (row, embedding) in many_vectors(rows, 4).iter().enumerate() {
            index.add((row as u64).into(), embedding, AsyncInProgress::none());
        }
        index.build().unwrap();
        index
    }

    #[rstest]
    fn search_returns_at_most_every_row(#[values(1, 64, 512, 513, 1024, 2048)] value: usize) {
        let rows = 1024;
        let index = built_index(rows);

        let found = index.search(&[(&vector(&[0.5; 4]), limit(value))]).unwrap();

        assert_eq!(found.len(), 1);
        assert!(found[0].len() <= value.min(rows));
    }

    #[test]
    fn search_answers_each_query_of_a_batch_with_its_own_limit() {
        let vectors = many_vectors(1024, 4);
        let index = built_index(vectors.len());
        let queries = [
            (&vectors[10], limit(1)),
            (&vectors[500], limit(10)),
            (&vectors[1000], limit(3)),
        ];

        let found = index.search(&queries).unwrap();

        assert_eq!(found.len(), queries.len());
        for ((row, limit), matches) in [(10, 1), (500, 10), (1000, 3)].into_iter().zip(&found) {
            assert!(matches.len() <= limit);
            assert_eq!(
                matches.first().map(|(id, _)| *id),
                Some((row as u64).into())
            );
        }
    }

    #[test]
    fn search_rejects_a_query_of_the_wrong_dimensions() {
        let index = built_index(256);

        let err = index
            .search(&[
                (&vector(&[1.0; 4]), limit(1)),
                (&vector(&[1.0; 3]), limit(1)),
            ])
            .unwrap_err();

        assert!(
            matches!(
                err.downcast_ref::<validator::Error>(),
                Some(validator::Error::WrongEmbeddingDimension {
                    expected: 4,
                    actual: 3
                })
            ),
            "got: {err}"
        );
    }
}
