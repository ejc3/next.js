use std::{
    cmp::Reverse,
    collections::hash_map::Entry,
    hash::{BuildHasher, Hash},
};

use anyhow::{Context, Result, bail};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use tracing::Instrument;
use turbo_bitset::Bitset;
use turbo_tasks::{FxIndexMap, FxIndexSet, ResolvedVc, TryFlatJoinIterExt, TryJoinIterExt, Vc};

use crate::{
    chunk::{
        ChunkableModule, ChunkingType, MergeableModule, MergeableModuleExposure, MergeableModules,
        MergeableModulesExposed,
    },
    module::Module,
    module_graph::{GraphTraversalAction, ModuleGraph, RefData, SingleModuleGraphNode},
    resolve::ExportUsage,
};

#[turbo_tasks::value(transparent, cell = "keyed")]
#[allow(clippy::type_complexity)]
pub struct MergedModulesReplacements(
    FxHashMap<ResolvedVc<Box<dyn Module>>, Option<ResolvedVc<Box<dyn ChunkableModule>>>>,
);

#[turbo_tasks::value(transparent, cell = "keyed")]
#[allow(clippy::type_complexity)]
pub struct MergedModulesOriginalModules(
    FxHashMap<ResolvedVc<Box<dyn Module>>, ResolvedVc<Box<dyn Module>>>,
);

#[turbo_tasks::value]
pub struct MergedModuleInfo {
    /// A map of modules describing how they participate in module merging:
    /// - Not present: the module is not affected by merging and a regular chunk item should be
    ///   created for it.
    /// - Present with `Some(replacement)`: the module should be replaced with the given merged
    ///   module when creating a chunk item.
    /// - Present with `None`: the module is already included in some other merged module returned
    ///   by a `Some(replacement)` entry and no chunk item should be created for it.
    pub replacements: ResolvedVc<MergedModulesReplacements>,
    /// A map of replacement modules to their corresponding chunk group info (which is the same as
    /// the chunk group info of the original module it replaced).
    pub replacements_to_original: ResolvedVc<MergedModulesOriginalModules>,
}

impl MergedModuleInfo {
    /// Returns the merging decision for the given module:
    /// - `None`: the module is not affected by merging, keep it as-is.
    /// - `Some(None)`: the module is already included in another merged module, skip it.
    /// - `Some(Some(replacement))`: the module should be replaced with `replacement`.
    pub async fn should_replace_module(
        &self,
        module: ResolvedVc<Box<dyn Module>>,
    ) -> Result<Option<Option<ResolvedVc<Box<dyn ChunkableModule>>>>> {
        Ok(self.replacements.get(&module).await?.as_deref().copied())
    }

    /// Returns the original module for the given replacement module (useful for retrieving the
    /// chunk group info).
    pub async fn get_original_module(
        &self,
        module: ResolvedVc<Box<dyn Module>>,
    ) -> Result<Option<ResolvedVc<Box<dyn Module>>>> {
        Ok(self
            .replacements_to_original
            .get(&module)
            .await?
            .as_deref()
            .copied())
    }
}

/// Assigns each distinct bitmap a dense id, starting at 0, so that callers can hash and compare a
/// `u32` instead of a whole bitmap. Equal bitmaps get the same id. Returns the id of every key and
/// the number of distinct bitmaps.
fn intern_bitmaps<'a, K: Eq + Hash>(
    entries: impl IntoIterator<Item = (K, &'a Bitset)>,
    capacity: usize,
) -> (FxHashMap<K, u32>, usize) {
    let mut ids: FxHashMap<&'a Bitset, u32> = FxHashMap::default();
    let mut result = FxHashMap::with_capacity_and_hasher(capacity, Default::default());
    for (key, bitmap) in entries {
        let next_id = ids.len() as u32;
        result.insert(key, *ids.entry(bitmap).or_insert(next_id));
    }
    (result, ids.len())
}

/// Merges maps of sets (or of any collection `S` that can be extended with its own items, such as
/// an index map) into one map. The result is exactly what extending an empty map with each part in
/// order gives (`result.entry(key).or_default().extend(set)`): keys in order of first appearance,
/// and each key's set extended part by part. Disjoint key shards are merged in parallel, and the
/// first set of each key is moved rather than copied. With a single shard, the parts are merged
/// serially into the first part instead.
fn merge_index_maps_of_sets<K, S>(
    parts: Vec<FxIndexMap<K, S>>,
    shard_count: usize,
) -> FxIndexMap<K, S>
where
    K: Hash + Eq + Send + Sync,
    S: IntoIterator + Extend<S::Item> + Send + Sync,
{
    /// Entries of one shard from one part, with each key's position (part index, index in part).
    type Bucket<K, S> = Vec<((usize, usize), K, S)>;

    let shard_count = shard_count.max(1);
    if shard_count == 1 {
        let mut parts = parts.into_iter();
        let Some(mut result) = parts.next() else {
            return FxIndexMap::default();
        };
        let rest = parts.collect::<Vec<_>>();
        result.reserve(rest.iter().map(|part| part.len()).sum());
        for part in rest {
            for (key, set) in part {
                match result.entry(key) {
                    indexmap::map::Entry::Occupied(mut e) => e.get_mut().extend(set),
                    indexmap::map::Entry::Vacant(e) => {
                        e.insert(set);
                    }
                }
            }
        }
        return result;
    }
    // Use the high bits of the hash, so the keys of one shard don't all share the low bits that the
    // per-shard hash tables use for bucket selection.
    let shard_of =
        |key: &K| ((FxBuildHasher.hash_one(key) as u128 * shard_count as u128) >> 64) as usize;

    // Split every part into per-shard buckets.
    let bucketed: Vec<Vec<Bucket<K, S>>> = turbo_tasks::parallel::map_collect_owned(
        parts.into_iter().enumerate().collect::<Vec<_>>(),
        |(part_idx, part)| {
            let mut buckets: Vec<Bucket<K, S>> = (0..shard_count).map(|_| Vec::new()).collect();
            for (i, (key, set)) in part.into_iter().enumerate() {
                buckets[shard_of(&key)].push(((part_idx, i), key, set));
            }
            buckets
        },
    );

    // Regroup by shard, keeping the part order.
    let mut per_shard: Vec<Vec<Bucket<K, S>>> = (0..shard_count)
        .map(|_| Vec::with_capacity(bucketed.len()))
        .collect();
    for buckets in bucketed {
        for (shard, bucket) in buckets.into_iter().enumerate() {
            per_shard[shard].push(bucket);
        }
    }

    // Merge each shard. A key's first position is where the serial merge would insert it.
    let merged: Vec<Bucket<K, S>> =
        turbo_tasks::parallel::map_collect_owned(per_shard, |buckets| {
            let mut map: FxIndexMap<K, ((usize, usize), S)> = FxIndexMap::default();
            for bucket in buckets {
                for (pos, key, set) in bucket {
                    if let Some((_, existing)) = map.get_mut(&key) {
                        existing.extend(set);
                    } else {
                        map.insert(key, (pos, set));
                    }
                }
            }
            map.into_iter()
                .map(|(key, (pos, set))| (pos, key, set))
                .collect::<Vec<_>>()
        });

    let mut all = merged.into_iter().flatten().collect::<Vec<_>>();
    // Each shard's output is already sorted by position (keys are inserted on first sight, in
    // position order), so a stable sort merges these runs instead of sorting from scratch.
    // Positions are unique, so stability doesn't change the result.
    all.sort_by_key(|(pos, _, _)| *pos);
    all.into_iter().map(|(_, key, set)| (key, set)).collect()
}

/// Determine which modules can be merged together:
/// - if all chunks execute a sequence of modules in the same order, they can be merged together and
///   treated as one.
/// - if a merged module has an incoming edge not contained in the group, it has to expose its
///   exports into the module cache.
pub async fn compute_merged_modules(module_graph: Vc<ModuleGraph>) -> Result<Vc<MergedModuleInfo>> {
    let span_outer = tracing::info_span!(
        "compute merged modules",
        module_count = tracing::field::Empty,
        visit_count = tracing::field::Empty,
        merged_groups = tracing::field::Empty,
        included_modules = tracing::field::Empty
    );

    let span = span_outer.clone();
    async move {
        let async_module_info = module_graph.async_module_info();
        let chunk_group_info = module_graph.chunk_group_info().await?;
        let all_chunk_groups = chunk_group_info.chunk_groups.await?;
        let module_graph = module_graph.await?;

        let graphs = &module_graph.graphs;
        let module_count = graphs.iter().map(|g| g.graph.node_count()).sum::<usize>();
        span.record("module_count", module_count);

        // Use all entries from all graphs
        let entries = module_graph
            .all_chunk_group_entry_modules()
            .collect::<Vec<_>>();

        // First, rank every module in reverse postorder, so that a module is visited after the
        // modules importing it. The ranks from the entries of the graph are shared with other
        // analyses of this graph (e.g. the chunk group info).
        let module_rank = {
            let _inner_span = tracing::info_span!("compute reverse postorder").entered();
            module_graph.entry_ranks()?
        };

        // For each module, the indices in the bitmap store which merge group entry modules
        // transitively import that module. The bitmap can be treated as an opaque value, merging
        // all modules with the same bitmap.
        let mut module_merged_groups: FxHashMap<ResolvedVc<Box<dyn Module>>, Bitset> =
            FxHashMap::with_capacity_and_hasher(module_count, Default::default());
        // Entries that started a new merge group for some deopt reason
        let mut entry_modules =
            FxHashSet::with_capacity_and_hasher(module_count, Default::default());

        let inner_span = tracing::info_span!("collect mergeable modules");
        let mergeable = module_graph
            .iter_reachable_nodes()?
            .map(async |(idx, node)| {
                match node {
                    SingleModuleGraphNode::Module(module) => {
                        // Read the eagerly-resolved `is_mergeable` from the graph. The graph must
                        // be built with `ModuleGraphOptions::include_mergeable` (we enable it
                        // wherever the chunking context merges modules), so a missing value is a
                        // misconfigured graph; `node_is_mergeable` bails rather than silently
                        // treating everything as non-mergeable.
                        // Tracked read: the producing task was resolved at graph construction, so
                        // this is cheap while still depending on the value correctly.
                        let is_mergeable = module_graph
                            .node_is_mergeable(idx)?
                            .context("Module nodes always have mergeability when collected")?;
                        Ok(is_mergeable.await?.then_some(*module))
                    }
                    // VisitedModule nodes belong to a parent graph; their mergeability was already
                    // accounted for there.
                    SingleModuleGraphNode::VisitedModule { .. } => Ok(None),
                }
            })
            .try_flat_join()
            .instrument(inner_span)
            .await?
            .into_iter()
            .collect::<FxHashSet<_>>();

        // Pre-fetch async status for all mergeable modules using keyed access to avoid
        // reading the full AsyncModulesInfo set during the synchronous traversal below.
        let inner_span = tracing::info_span!("pre-fetch async module status");
        let async_modules: FxHashSet<_> = mergeable
            .iter()
            .map(async |&module| Ok(async_module_info.is_async(module).await?.then_some(module)))
            .try_flat_join()
            .instrument(inner_span)
            .await?
            .into_iter()
            .collect();

        let inner_span = tracing::info_span!("fixed point traversal").entered();

        let mut next_index = 0u32;
        let visit_count = module_graph.traverse_edges_fixed_point_with_priority(
            entries
                .iter()
                .map(|e| {
                    Ok((
                        *e,
                        Reverse(*module_rank.get(e).context("Module rank not found")?),
                    ))
                })
                .collect::<Result<Vec<_>>>()?,
            &mut (),
            |parent_info: Option<(ResolvedVc<Box<dyn Module>>, &'_ RefData, _)>,
             node: ResolvedVc<Box<dyn Module>>,
             _,
             _|
             -> Result<GraphTraversalAction> {
                // On the down traversal, establish which edges are mergeable and set the list
                // indices.
                let (parent_module, hoisted) =
                    parent_info.map_or((None, false), |(node, ty, _)| {
                        (
                            Some(node),
                            match &ty.chunking_type {
                                ChunkingType::Parallel { hoisted, .. } => *hoisted,
                                _ => false,
                            },
                        )
                    });
                let module = node;

                Ok(if parent_module.is_some_and(|p| p == module) {
                    // A self-reference
                    GraphTraversalAction::Skip
                } else if hoisted
                    && let Some(parent_module) = parent_module
                    && mergeable.contains(&parent_module)
                    && mergeable.contains(&module)
                    && !async_modules.contains(&parent_module)
                    && !async_modules.contains(&module)
                {
                    // ^ TODO technically we could merge a sync child into an async parent

                    // A hoisted reference from a mergeable module to a non-async mergeable
                    // module, inherit bitmaps from parent.
                    module_merged_groups.entry(node).or_default();
                    let [Some(parent_merged_groups), Some(current_merged_groups)] =
                        module_merged_groups.get_disjoint_mut([&parent_module, &node])
                    else {
                        // All modules are inserted in the previous iteration
                        bail!("unreachable except for eventual consistency");
                    };

                    // On the initial visit, `union_with` copies the parent's bitmap.
                    if current_merged_groups.union_with(parent_merged_groups) {
                        // Added bits from parent, continue traversal because changed
                        GraphTraversalAction::Continue
                    } else {
                        // Unchanged, no need to forward to children
                        GraphTraversalAction::Skip
                    }
                } else {
                    // Either a non-hoisted reference or an incompatible parent or child module

                    if entry_modules.insert(module) {
                        // Not assigned a new group before, create a new one.
                        let idx = next_index;
                        next_index += 1;

                        if module_merged_groups.entry(module).or_default().insert(idx) {
                            // Mark and continue traversal because modified (or first visit)
                            GraphTraversalAction::Continue
                        } else {
                            // Unchanged, no need to forward to children
                            GraphTraversalAction::Skip
                        }
                    } else {
                        // Already visited and assigned a new group, no need to forward to
                        // children.
                        GraphTraversalAction::Skip
                    }
                })
            },
            |successor, _| {
                // Visit modules in reverse postorder (lowest rank first, the traversal visits the
                // highest priority first), as we are propagating bitmaps downwards.
                Ok(Reverse(
                    *module_rank
                        .get(&successor)
                        .context("Module rank not found")?,
                ))
            },
        )?;

        drop(inner_span);

        // The traversals below look up and compare the bitmaps of many modules (once per visit),
        // so use a dense id per distinct bitmap instead of the bitmaps themselves.
        let module_bitmap_ids = {
            let _inner_span = tracing::info_span!("intern bitmaps").entered();
            intern_bitmaps(
                module_merged_groups
                    .iter()
                    .map(|(&module, bitmap)| (module, bitmap)),
                module_merged_groups.len(),
            )
            .0
        };
        let bitmap_id = |module: ResolvedVc<Box<dyn Module>>| {
            module_bitmap_ids
                .get(&module)
                .copied()
                .context("every module should have a bitmap")
        };

        let inner_span = tracing::info_span!("chunk group collection").entered();

        span.record("visit_count", visit_count);

        /// Where a module occurs: `(chunk group, list) -> entry`, the module being
        /// `lists[chunk group][list][entry]`. A module occurs at most once in a list.
        type ListOccurrences = FxIndexMap<(usize, usize), usize>;

        // A list of all different execution traces (orderings) of all modules, initially a union of
        // the partition of each chunk's modules (one for each ESM subtree in each chunks), but
        // further split up later on.
        // This is a list (one per chunk group, initially) of lists (one per ESM subtree) of modules
        let mut lists;
        let mut lists_reverse_indices: FxIndexMap<ResolvedVc<Box<dyn Module>>, ListOccurrences>;

        // Once we do the reconciliation below, we need to insert new lists, but the lists are per
        // chunk group, so we put them into this one.
        #[allow(non_snake_case)]
        let LISTS_COMMON_IDX: usize;

        // A map of all references between modules with the same bitmap. These are all references,
        // including reexecution edges and cycles. Used to expose additional modules if the
        // bitmap-groups are split up further.
        #[allow(clippy::type_complexity)]
        let mut intra_group_references: FxIndexMap<
            ResolvedVc<Box<dyn Module>>,
            FxIndexSet<ResolvedVc<Box<dyn Module>>>,
        > = FxIndexMap::default();
        // A map of all references between modules with the same bitmap. These are only the
        // references relevant for execution (ignoring cycles), to find the entries of a group.
        #[allow(clippy::type_complexity)]
        let intra_group_references_rev: FxIndexMap<
            ResolvedVc<Box<dyn Module>>,
            FxIndexSet<ResolvedVc<Box<dyn Module>>>,
        >;

        {
            struct ChunkGroupResult {
                first_chunk_group_idx: usize,
                #[allow(clippy::type_complexity)]
                list_lists: Vec<Vec<Vec<ResolvedVc<Box<dyn MergeableModule>>>>>,
                lists_reverse_indices: FxIndexMap<ResolvedVc<Box<dyn Module>>, ListOccurrences>,
                #[allow(clippy::type_complexity)]
                intra_group_references_rev: FxIndexMap<
                    ResolvedVc<Box<dyn Module>>,
                    FxIndexSet<ResolvedVc<Box<dyn Module>>>,
                >,
            }
            let span = tracing::info_span!("map chunk groups").entered();

            let result = turbo_tasks::parallel::map_collect_chunked_owned::<_, _, Result<Vec<_>>>(
                // TODO without collect
                all_chunk_groups.iter().enumerate().collect(),
                |chunk| {
                    let mut list_lists = vec![];
                    let mut lists_reverse_indices: FxIndexMap<
                        ResolvedVc<Box<dyn Module>>,
                        ListOccurrences,
                    > = FxIndexMap::default();
                    #[allow(clippy::type_complexity)]
                    let mut intra_group_references_rev: FxIndexMap<
                        ResolvedVc<Box<dyn Module>>,
                        FxIndexSet<ResolvedVc<Box<dyn Module>>>,
                    > = FxIndexMap::default();

                    let mut chunk = chunk.peekable();
                    let first_chunk_group_idx = chunk.peek().unwrap().0;

                    for (chunk_group_idx, chunk_group) in chunk {
                        let mut lists = vec![];

                        // A partition of all modules in the chunk into several execution traces
                        // (orderings), stored in the top-level lists and referenced here by
                        // index.
                        // Keyed by bitmap id.
                        let mut chunk_lists: FxHashMap<u32, usize> =
                            FxHashMap::with_capacity_and_hasher(
                                module_merged_groups.len() / all_chunk_groups.len(),
                                Default::default(),
                            );

                        // This is necessary to have the correct order with cycles: a `a -> b -> a`
                        // graph would otherwise be visited as `b->a`, `a->b`,
                        // leading to the list `a, b` which is not execution order.
                        let mut visited = FxHashSet::default();

                        module_graph.traverse_edges_dfs(
                            chunk_group.entries(),
                            &mut (),
                            |parent_info, node, _| {
                                if parent_info.is_none_or(|(_, r)| r.chunking_type.is_parallel())
                                    && visited.insert(node)
                                {
                                    Ok(GraphTraversalAction::Continue)
                                } else {
                                    Ok(GraphTraversalAction::Exclude)
                                }
                            },
                            |parent_info, node, _| {
                                let module = node;
                                let bitmap = bitmap_id(module)?;

                                if mergeable.contains(&module) {
                                    let mergeable_module =
                                        ResolvedVc::try_downcast::<Box<dyn MergeableModule>>(
                                            module,
                                        )
                                        .context(
                                            "found mergeable module which is not a MergeableModule",
                                        )?;
                                    match chunk_lists.entry(bitmap) {
                                        Entry::Vacant(e) => {
                                            // New list, insert the module
                                            let idx = lists.len();
                                            e.insert(idx);
                                            lists.push(vec![mergeable_module]);
                                            lists_reverse_indices
                                                .entry(module)
                                                .or_default()
                                                .insert((chunk_group_idx, idx), 0);
                                        }
                                        Entry::Occupied(e) => {
                                            let list_idx = *e.get();
                                            let list = &mut lists[list_idx];
                                            list.push(mergeable_module);
                                            lists_reverse_indices
                                                .entry(module)
                                                .or_default()
                                                .insert(
                                                    (chunk_group_idx, list_idx),
                                                    list.len() - 1,
                                                );
                                        }
                                    }
                                }

                                if let Some((parent, _)) = parent_info {
                                    let same_bitmap = bitmap_id(parent)? == bitmap;

                                    if same_bitmap {
                                        intra_group_references_rev
                                            .entry(module)
                                            .or_default()
                                            .insert(parent);
                                    }
                                }
                                Ok(())
                            },
                            false,
                            false,
                        )?;

                        list_lists.push(lists);
                    }
                    Ok(ChunkGroupResult {
                        first_chunk_group_idx,
                        list_lists,
                        lists_reverse_indices,
                        intra_group_references_rev,
                    })
                },
            )?;

            drop(span);
            let _span = tracing::info_span!("merging chunk group lists").entered();

            lists = vec![Default::default(); all_chunk_groups.len() + 1];
            LISTS_COMMON_IDX = result.len();
            let mut reverse_index_parts = Vec::with_capacity(result.len());
            let mut intra_group_references_rev_parts = Vec::with_capacity(result.len());
            for ChunkGroupResult {
                first_chunk_group_idx,
                list_lists: result_lists,
                lists_reverse_indices: result_lists_reverse_indices,
                intra_group_references_rev: result_intra_group_references_rev,
            } in result
            {
                lists.splice(
                    first_chunk_group_idx..(first_chunk_group_idx + result_lists.len()),
                    result_lists,
                );
                reverse_index_parts.push(result_lists_reverse_indices);
                intra_group_references_rev_parts.push(result_intra_group_references_rev);
            }
            let shard_count = turbo_tasks::parallel::available_parallelism().map_or(1, |n| n.get());
            lists_reverse_indices = merge_index_maps_of_sets(reverse_index_parts, shard_count);
            intra_group_references_rev =
                merge_index_maps_of_sets(intra_group_references_rev_parts, shard_count);
        }

        drop(inner_span);
        let inner_span = tracing::info_span!("exposed computation").entered();

        // We use list.pop() below, so reverse order using negation
        lists_reverse_indices.sort_by_cached_key(|_, b| b.values().min().map(|&v| -(v as i64)));

        // Modules that are referenced from outside the group, so their exports need to be exposed.
        // Initially these are set based on the bitmaps (and namespace imports), but more modules
        // might need to be exposed if the lists are split up further below.
        let mut exposed_modules_imported: FxHashSet<ResolvedVc<Box<dyn Module>>> =
            FxHashSet::with_capacity_and_hasher(module_merged_groups.len(), Default::default());
        let mut exposed_modules_namespace: FxHashSet<ResolvedVc<Box<dyn Module>>> =
            FxHashSet::with_capacity_and_hasher(module_merged_groups.len(), Default::default());

        module_graph.traverse_edges_dfs(
            entries,
            &mut (),
            |_, _, _| Ok(GraphTraversalAction::Continue),
            |parent_info, node, _| {
                let module = node;

                if let Some((parent, _)) = parent_info {
                    let same_bitmap = bitmap_id(parent)? == bitmap_id(module)?;

                    if same_bitmap {
                        intra_group_references
                            .entry(parent)
                            .or_default()
                            .insert(module);
                    }
                }

                if match parent_info {
                    None => true,
                    Some((parent, _)) => bitmap_id(parent)? != bitmap_id(module)?,
                } {
                    // This module needs to be exposed:
                    // - referenced from another group or
                    // - an entry module (TODO assume it will be required for Node/Edge, but not
                    // necessarily needed for browser),
                    exposed_modules_imported.insert(module);
                }
                if parent_info.is_some_and(|(_, r)| {
                    matches!(
                        r.binding_usage.export,
                        ExportUsage::All
                            | ExportUsage::PartialNamespaceObject(_)
                            | ExportUsage::Passthrough { .. }
                    )
                }) {
                    // This module needs to be exposed:
                    // - namespace import from another group
                    exposed_modules_namespace.insert(module);
                }
                Ok(())
            },
            false,
            false,
        )?;

        drop(inner_span);
        let inner_span = tracing::info_span!("reconciliation").entered();
        // The modules referencing each module inside its group (`intra_group_references`
        // reversed).
        #[allow(clippy::type_complexity)]
        let mut intra_group_referrers: FxHashMap<
            ResolvedVc<Box<dyn Module>>,
            Vec<ResolvedVc<Box<dyn Module>>>,
        > = FxHashMap::default();
        for (&referrer, referenced) in &intra_group_references {
            for &module in referenced {
                intra_group_referrers
                    .entry(module)
                    .or_default()
                    .push(referrer);
            }
        }
        // Where each module that was already taken from `lists_reverse_indices` is: it occurs in
        // exactly one list, `(chunk group, list, entry)`, and does not move anymore (only the
        // modules after or in the common part of a split move, and their occurrences have to be
        // in `lists_reverse_indices`).
        let mut settled: FxHashMap<ResolvedVc<Box<dyn Module>>, (usize, usize, usize)> =
            FxHashMap::default();

        while let Some((module, common_occurrences)) = lists_reverse_indices.pop() {
            if common_occurrences.len() < 2 {
                // Module exists only in one list, no need to split
                if let Some((&(chunk_group, list), &entry)) = common_occurrences.first() {
                    settled.insert(module, (chunk_group, list, entry));
                }
                continue;
            }
            // The module occurs in multiple lists, which need to split up so that there is exactly
            // one list containing the module.

            let (&(first_chunk_group, first_list), &first_entry) = common_occurrences
                .first()
                .context("occurrences are not empty")?;

            // Find the longest common sequence in the lists, starting from the given module.
            let mut common_length = 2;
            loop {
                let m = lists[first_chunk_group][first_list].get(first_entry + common_length - 1);
                if m.is_some()
                    && common_occurrences
                        .iter()
                        .skip(1)
                        .all(|(&(chunk_group, list), &entry)| {
                            lists[chunk_group][list].get(entry + common_length - 1) == m
                        })
                {
                    common_length += 1;
                    continue;
                }

                // Went one too far, the common length is what the previous iteration verified
                common_length -= 1;
                break;
            }

            // Split into three lists:
            // - "common" [occurrence.entry .. occurrence.entry + common_length) -- same for all
            // - "before" [0 .. occurrence.entry)
            // - "after"  [occurrence.entry + common_length .. ]
            let common_list = lists[first_chunk_group][first_list]
                [first_entry..first_entry + common_length]
                .to_vec();

            let common_list_index = lists[LISTS_COMMON_IDX].len();
            lists[LISTS_COMMON_IDX].push(common_list.clone());
            settled.insert(module, (LISTS_COMMON_IDX, common_list_index, 0));

            // Insert occurrences for the "common" list, skip the first because that is now
            // guaranteed to exist only once
            for (i, &m) in common_list.iter().enumerate().skip(1) {
                let occurrences = lists_reverse_indices
                    .get_mut(&ResolvedVc::upcast(m))
                    .context("every module should have occurrences")?;
                // All occurrences of `m` are the ones in the common sequence, so they are all
                // replaced by the single new one. This holds because modules in one list share a
                // merge bitmap, so they are contained in the same chunk groups, and a module that
                // follows the popped module in every one of its lists has no other occurrences.
                debug_assert_eq!(occurrences.len(), common_occurrences.len());
                debug_assert!(
                    common_occurrences
                        .iter()
                        .all(|(key, &entry)| { occurrences.get(key) == Some(&(entry + i)) })
                );
                occurrences.clear();
                occurrences.insert((LISTS_COMMON_IDX, common_list_index), i);
            }

            let common_set = common_list
                .iter()
                .map(|&m| ResolvedVc::upcast::<Box<dyn Module>>(m))
                .collect::<FxHashSet<_>>();

            // For all previously merged references (intra_group_references) that now cross
            // "before", "common" and "after" of one of the lists, mark the referenced modules as
            // exposed.
            // Note that due to circular dependencies, there can be
            // references that go against execution order (e.g. from "before" to
            // "common").
            //
            // Such a reference has an end in "common" or "after", so only the references of those
            // modules are looked at. Where the other end is in a list is looked up in its
            // occurrences (or, for a module already taken from `lists_reverse_indices`, its
            // settled position) instead of collecting "before", which can be long. A module that
            // is already exposed does not need to be looked up again.

            // A reference between a module in "common" and one outside of it crosses the split in
            // every list that holds both. (A list without a "before" and an "after" part holds no
            // module outside of "common".)
            let in_any_split_list = |m: ResolvedVc<Box<dyn Module>>| -> bool {
                if let Some(occurrences) = lists_reverse_indices.get(&m) {
                    if occurrences.len() < common_occurrences.len() {
                        occurrences
                            .keys()
                            .any(|key| common_occurrences.contains_key(key))
                    } else {
                        common_occurrences
                            .keys()
                            .any(|key| occurrences.contains_key(key))
                    }
                } else if let Some(&(chunk_group, list, _)) = settled.get(&m) {
                    common_occurrences.contains_key(&(chunk_group, list))
                } else {
                    false
                }
            };
            for &m in &common_list {
                let m = ResolvedVc::upcast::<Box<dyn Module>>(m);
                if !exposed_modules_imported.contains(&m)
                    && let Some(referrers) = intra_group_referrers.get(&m)
                    && referrers
                        .iter()
                        .any(|&r| !common_set.contains(&r) && in_any_split_list(r))
                {
                    exposed_modules_imported.insert(m);
                }
                if let Some(referenced) = intra_group_references.get(&m) {
                    for &r in referenced {
                        if !exposed_modules_imported.contains(&r)
                            && !common_set.contains(&r)
                            && in_any_split_list(r)
                        {
                            exposed_modules_imported.insert(r);
                        }
                    }
                }
            }

            for (&(chunk_group, list), &entry) in &common_occurrences {
                let after_list = lists[chunk_group][list].split_off(entry + common_length);
                lists[chunk_group][list].truncate(entry);

                // A reference between a module in "after" and one in "before" or "common" of this
                // list.
                {
                    let before_or_common = |m: ResolvedVc<Box<dyn Module>>| -> bool {
                        if common_set.contains(&m) {
                            return true;
                        }
                        let m_entry = if let Some(occurrences) = lists_reverse_indices.get(&m) {
                            occurrences.get(&(chunk_group, list)).copied()
                        } else {
                            settled
                                .get(&m)
                                .and_then(|&(m_chunk_group, m_list, m_entry)| {
                                    ((m_chunk_group, m_list) == (chunk_group, list))
                                        .then_some(m_entry)
                                })
                        };
                        m_entry.is_some_and(|m_entry| m_entry < entry)
                    };
                    for &m in &after_list {
                        let m = ResolvedVc::upcast::<Box<dyn Module>>(m);
                        if !exposed_modules_imported.contains(&m)
                            && let Some(referrers) = intra_group_referrers.get(&m)
                            && referrers.iter().any(|&r| before_or_common(r))
                        {
                            exposed_modules_imported.insert(m);
                        }
                        if let Some(referenced) = intra_group_references.get(&m) {
                            for &r in referenced {
                                if !exposed_modules_imported.contains(&r) && before_or_common(r) {
                                    exposed_modules_imported.insert(r);
                                }
                            }
                        }
                    }
                }

                // The occurrences for the "before" list (`list`) are still valid, need to update
                // the occurrences for the "after" list
                if !after_list.is_empty() {
                    let after_index = lists[LISTS_COMMON_IDX].len();
                    for (i, &m) in after_list.iter().enumerate() {
                        let Some(occurrences) =
                            lists_reverse_indices.get_mut(&ResolvedVc::upcast(m))
                        else {
                            bail!("Couldn't find module in reverse list");
                        };

                        let removed = occurrences.swap_remove(&(chunk_group, list));
                        debug_assert_eq!(removed, Some(entry + common_length + i));

                        occurrences.insert((LISTS_COMMON_IDX, after_index), i);
                    }
                    lists[LISTS_COMMON_IDX].push(after_list);
                }
            }
        }

        // Dedupe the lists
        let lists = lists.into_iter().flatten().collect::<FxHashSet<_>>();

        drop(inner_span);
        let inner_span = tracing::info_span!("merging");
        // Call MergeableModule impl to merge the modules.
        let result = lists
            .into_iter()
            .map(async |list| {
                if list.len() < 2 {
                    // Nothing to merge
                    return Ok(None);
                }

                let list_set = list
                    .iter()
                    .map(|&m| ResolvedVc::upcast::<Box<dyn Module>>(m))
                    .collect::<FxIndexSet<_>>();

                let entry_points = list
                    .iter()
                    .filter(|m| {
                        intra_group_references_rev
                            .get(&ResolvedVc::upcast(**m))
                            .is_none_or(|refs| refs.is_disjoint(&list_set))
                    })
                    .copied()
                    .collect::<Box<[_]>>();
                debug_assert_ne!(entry_points.len(), 0);

                let list_exposed = list
                    .iter()
                    .map(|&m| {
                        (
                            m,
                            if exposed_modules_imported.contains(&ResolvedVc::upcast(m)) {
                                MergeableModuleExposure::External
                            } else if exposed_modules_namespace.contains(&ResolvedVc::upcast(m)) {
                                MergeableModuleExposure::Internal
                            } else {
                                MergeableModuleExposure::None
                            },
                        )
                    })
                    .collect::<Box<[_]>>();

                let entry = *list.last().unwrap();
                let result = entry
                    .merge(
                        MergeableModulesExposed::interned(list_exposed),
                        MergeableModules::interned(entry_points),
                    )
                    .to_resolved()
                    .await?;

                let list_len = list.len();
                Ok(Some((
                    ResolvedVc::upcast::<Box<dyn Module>>(entry),
                    result,
                    list.into_iter()
                        .take(list_len - 1)
                        .map(ResolvedVc::upcast::<Box<dyn Module>>)
                        .collect::<Vec<_>>(),
                )))
            })
            .try_join()
            .instrument(inner_span)
            .await?;

        #[allow(clippy::type_complexity)]
        let mut replacements: FxHashMap<
            ResolvedVc<Box<dyn Module>>,
            Option<ResolvedVc<Box<dyn ChunkableModule>>>,
        > = Default::default();
        #[allow(clippy::type_complexity)]
        let mut replacements_to_original: FxHashMap<
            ResolvedVc<Box<dyn Module>>,
            ResolvedVc<Box<dyn Module>>,
        > = Default::default();
        let mut merged_groups = 0;
        let mut included_modules = 0;

        for (original, replacement, replacement_included) in result.into_iter().flatten() {
            replacements.insert(original, Some(replacement));
            replacements_to_original.insert(ResolvedVc::upcast(replacement), original);
            merged_groups += 1;
            included_modules += replacement_included.len();
            for included in replacement_included {
                replacements.insert(included, None);
            }
        }

        span.record("merged_groups", merged_groups);
        span.record("included_modules", included_modules);

        Ok(MergedModuleInfo {
            replacements: ResolvedVc::cell(replacements),
            replacements_to_original: ResolvedVc::cell(replacements_to_original),
        }
        .cell())
    }
    .instrument(span_outer)
    .await
}

#[cfg(test)]
mod tests {
    use turbo_rcstr::{RcStr, rcstr};
    use turbo_tasks::ValueToString;
    use turbo_tasks_backend::{BackendOptions, TurboTasksBackend, noop_backing_storage};
    use turbo_tasks_fs::{FileSystem, FileSystemPath, VirtualFileSystem};

    use super::*;
    use crate::{
        asset::{Asset, AssetContent},
        chunk::{ChunkItem, ChunkingContext},
        ident::AssetIdent,
        module::ModuleSideEffects,
        module_graph::{
            GraphEntries, ModuleGraphOptions, SingleModuleGraph,
            chunk_group_info::{ChunkGroupEntry, EntryHeuristics},
        },
        reference::{ModuleReference, ModuleReferences},
        resolve::ModuleResolveResult,
        source::OptionSource,
    };

    fn bitmap(bits: &[u32]) -> Bitset {
        bits.iter().copied().collect()
    }

    #[test]
    fn intern_bitmaps_gives_equal_bitmaps_equal_ids() {
        let a = bitmap(&[1, 5, 100_000]);
        let a_reordered = bitmap(&[100_000, 1, 5]);
        let b = bitmap(&[1, 5]);
        let empty = bitmap(&[]);
        let empty2 = bitmap(&[]);
        let entries = [
            ("a", &a),
            ("b", &b),
            ("a_reordered", &a_reordered),
            ("empty", &empty),
            ("empty2", &empty2),
        ];

        let (ids, distinct) = intern_bitmaps(entries.iter().copied(), entries.len());

        assert_eq!(distinct, 3);
        assert_eq!(ids.len(), entries.len());
        assert_eq!(ids["a"], ids["a_reordered"]);
        assert_eq!(ids["empty"], ids["empty2"]);
        assert_ne!(ids["a"], ids["b"]);
        assert_ne!(ids["a"], ids["empty"]);
        assert_ne!(ids["b"], ids["empty"]);
        // Ids are dense and start at zero.
        let mut all = ids.values().copied().collect::<Vec<_>>();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all, vec![0, 1, 2]);
    }

    /// The serial merge that `merge_index_maps_of_sets` replaces.
    fn serial_merge(
        parts: Vec<FxIndexMap<u32, FxIndexSet<u32>>>,
    ) -> FxIndexMap<u32, FxIndexSet<u32>> {
        let mut result: FxIndexMap<u32, FxIndexSet<u32>> = FxIndexMap::default();
        for part in parts {
            for (key, set) in part {
                result.entry(key).or_default().extend(set);
            }
        }
        result
    }

    /// Deterministic pseudo-random parts with overlapping keys, values repeated across parts and
    /// some empty parts.
    fn generate_parts(seed: u64, part_count: usize) -> Vec<FxIndexMap<u32, FxIndexSet<u32>>> {
        let mut state = seed;
        let mut next = move |bound: u32| {
            // xorshift64
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as u32
        };
        (0..part_count)
            .map(|_| {
                let mut part: FxIndexMap<u32, FxIndexSet<u32>> = FxIndexMap::default();
                if next(4) == 0 {
                    return part;
                }
                for _ in 0..next(40) {
                    let set = part.entry(next(50)).or_default();
                    for _ in 0..next(6) {
                        set.insert(next(20));
                    }
                }
                part
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn merge_index_maps_of_sets_matches_serial_merge() {
        for seed in 1..=20 {
            for shard_count in [0, 1, 3, 64] {
                let parts = generate_parts(seed, 1 + seed as usize % 9);
                let expected = serial_merge(parts.clone());
                let actual = merge_index_maps_of_sets(parts, shard_count);
                // Compare as vectors, so the key order and each set's order are checked too.
                assert_eq!(
                    actual
                        .iter()
                        .map(|(k, v)| (*k, v.iter().copied().collect::<Vec<_>>()))
                        .collect::<Vec<_>>(),
                    expected
                        .iter()
                        .map(|(k, v)| (*k, v.iter().copied().collect::<Vec<_>>()))
                        .collect::<Vec<_>>(),
                    "seed {seed}, shard count {shard_count}"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn merge_index_maps_of_sets_handles_empty_input() {
        for shard_count in [0, 1, 4] {
            let parts: Vec<FxIndexMap<u32, FxIndexSet<u32>>> = vec![Default::default(); 3];
            assert!(merge_index_maps_of_sets(parts, shard_count).is_empty());
            assert!(
                merge_index_maps_of_sets(
                    Vec::<FxIndexMap<u32, FxIndexSet<u32>>>::new(),
                    shard_count
                )
                .is_empty()
            );
        }
    }

    /// With one shard the merge is serial, so it needs no runtime for parallelism.
    #[test]
    fn merge_index_maps_of_sets_single_shard_is_serial() {
        for seed in 1..=20 {
            for shard_count in [0, 1] {
                let parts = generate_parts(seed, 1 + seed as usize % 9);
                let expected = serial_merge(parts.clone());
                let actual = merge_index_maps_of_sets(parts, shard_count);
                assert_eq!(
                    actual
                        .iter()
                        .map(|(k, v)| (*k, v.iter().copied().collect::<Vec<_>>()))
                        .collect::<Vec<_>>(),
                    expected
                        .iter()
                        .map(|(k, v)| (*k, v.iter().copied().collect::<Vec<_>>()))
                        .collect::<Vec<_>>(),
                    "seed {seed}, shard count {shard_count}"
                );
            }
        }
        for shard_count in [0, 1] {
            assert!(
                merge_index_maps_of_sets(
                    Vec::<FxIndexMap<u32, FxIndexSet<u32>>>::new(),
                    shard_count
                )
                .is_empty()
            );
        }
    }

    /// The imports of every module of a test graph, each with whether the reference is hoisted.
    #[turbo_tasks::value(shared)]
    struct TestImports {
        imports: FxHashMap<FileSystemPath, Vec<(FileSystemPath, bool)>>,
    }

    /// A mergeable module whose references are its imports in [`TestImports`].
    #[turbo_tasks::value]
    struct TestModule {
        path: FileSystemPath,
        imports: ResolvedVc<TestImports>,
    }

    #[turbo_tasks::value_impl]
    impl TestModule {
        #[turbo_tasks::function]
        fn new(path: FileSystemPath, imports: ResolvedVc<TestImports>) -> Vc<Self> {
            Self { path, imports }.cell()
        }
    }

    #[turbo_tasks::value_impl]
    impl Asset for TestModule {
        #[turbo_tasks::function]
        fn content(&self) -> Vc<AssetContent> {
            panic!("TestModule::content shouldn't be called")
        }
    }

    #[turbo_tasks::value_impl]
    impl Module for TestModule {
        #[turbo_tasks::function]
        fn ident(&self) -> Vc<AssetIdent> {
            AssetIdent::from_path(self.path.clone()).into_vc()
        }

        #[turbo_tasks::function]
        fn source(&self) -> Vc<OptionSource> {
            Vc::cell(None)
        }

        #[turbo_tasks::function]
        async fn references(&self) -> Result<Vc<ModuleReferences>> {
            let imports = self.imports.await?;
            let references = match imports.imports.get(&self.path) {
                Some(imports) => {
                    imports
                        .iter()
                        .map(async |(path, hoisted)| {
                            let module = TestModule::new(path.clone(), *self.imports)
                                .to_resolved()
                                .await?;
                            Vc::upcast::<Box<dyn ModuleReference>>(
                                TestReference {
                                    module: ResolvedVc::upcast(module),
                                    description: rcstr!("import"),
                                    hoisted: *hoisted,
                                }
                                .cell(),
                            )
                            .to_resolved()
                            .await
                        })
                        .try_join()
                        .await?
                }
                None => vec![],
            };
            Ok(Vc::cell(references))
        }

        #[turbo_tasks::function]
        fn side_effects(self: Vc<Self>) -> Vc<ModuleSideEffects> {
            ModuleSideEffects::SideEffectful.cell()
        }
    }

    #[turbo_tasks::value_impl]
    impl MergeableModule for TestModule {
        #[turbo_tasks::function]
        async fn merge(
            self: Vc<Self>,
            modules: Vc<MergeableModulesExposed>,
            entry_points: Vc<MergeableModules>,
        ) -> Result<Vc<Box<dyn ChunkableModule>>> {
            Ok(Vc::upcast(
                TestMergedModule {
                    modules: modules.to_resolved().await?,
                    entry_points: entry_points.to_resolved().await?,
                }
                .cell(),
            ))
        }
    }

    /// What [`TestModule`]s are merged into: it records the arguments of `merge`.
    #[turbo_tasks::value]
    struct TestMergedModule {
        modules: ResolvedVc<MergeableModulesExposed>,
        entry_points: ResolvedVc<MergeableModules>,
    }

    #[turbo_tasks::value_impl]
    impl Asset for TestMergedModule {
        #[turbo_tasks::function]
        fn content(&self) -> Vc<AssetContent> {
            panic!("TestMergedModule::content shouldn't be called")
        }
    }

    #[turbo_tasks::value_impl]
    impl Module for TestMergedModule {
        #[turbo_tasks::function]
        fn ident(&self) -> Vc<AssetIdent> {
            panic!("TestMergedModule::ident shouldn't be called")
        }

        #[turbo_tasks::function]
        fn source(&self) -> Vc<OptionSource> {
            Vc::cell(None)
        }

        #[turbo_tasks::function]
        fn side_effects(self: Vc<Self>) -> Vc<ModuleSideEffects> {
            ModuleSideEffects::SideEffectful.cell()
        }
    }

    #[turbo_tasks::value_impl]
    impl ChunkableModule for TestMergedModule {
        #[turbo_tasks::function]
        fn as_chunk_item(
            self: Vc<Self>,
            _module_graph: Vc<ModuleGraph>,
            _chunking_context: Vc<Box<dyn ChunkingContext>>,
        ) -> Vc<Box<dyn ChunkItem>> {
            panic!("TestMergedModule::as_chunk_item shouldn't be called")
        }
    }

    #[turbo_tasks::value]
    #[derive(ValueToString)]
    #[value_to_string(self.description)]
    struct TestReference {
        module: ResolvedVc<Box<dyn Module>>,
        description: RcStr,
        hoisted: bool,
    }

    #[turbo_tasks::value_impl]
    impl ModuleReference for TestReference {
        #[turbo_tasks::function]
        fn resolve_reference(&self) -> Vc<ModuleResolveResult> {
            *ModuleResolveResult::module(self.module)
        }

        fn chunking_type(&self) -> Option<ChunkingType> {
            Some(ChunkingType::Parallel {
                inherit_async: true,
                hoisted: self.hoisted,
            })
        }
    }

    /// A test graph: every entry is the entry of a chunk group of its own, and every module lists
    /// its imports in order, each with whether the reference is hoisted.
    type TestGraph = (Vec<RcStr>, Vec<(RcStr, Vec<(RcStr, bool)>)>);

    /// One merged module: its modules in execution order, each with whether it is exposed to
    /// modules outside of the merged module ([`MergeableModuleExposure::External`]), and its
    /// entry points.
    type MergedList = (Vec<(RcStr, bool)>, Vec<RcStr>);

    #[turbo_tasks::value(shared)]
    struct TestMergeResult {
        /// Sorted, so the result does not depend on the order `merge` was called in.
        lists: Vec<MergedList>,
    }

    /// Builds the graph, runs [`compute_merged_modules`] on it and returns what was merged.
    #[turbo_tasks::function(operation, root)]
    async fn merge_test_operation(
        entries: Vec<RcStr>,
        imports: Vec<(RcStr, Vec<(RcStr, bool)>)>,
    ) -> Result<Vc<TestMergeResult>> {
        let fs = VirtualFileSystem::new_with_name(rcstr!("test"));
        let root = fs.root().await?;

        let mut names = entries.clone();
        let mut import_map = FxHashMap::default();
        for (from, to) in imports {
            names.push(from.clone());
            names.extend(to.iter().map(|(to, _)| to.clone()));
            import_map.insert(
                root.join(from.as_str())?,
                to.iter()
                    .map(|(to, hoisted)| Ok((root.join(to.as_str())?, *hoisted)))
                    .collect::<Result<Vec<_>>>()?,
            );
        }
        names.sort();
        names.dedup();
        let imports = TestImports {
            imports: import_map,
        }
        .cell();
        let module = async |name: &RcStr| {
            anyhow::Ok(ResolvedVc::upcast::<Box<dyn Module>>(
                TestModule::new(root.join(name.as_str())?, imports)
                    .to_resolved()
                    .await?,
            ))
        };

        let chunk_groups = entries
            .iter()
            .map(async |entry| {
                Ok(ChunkGroupEntry::Entry {
                    modules: vec![module(entry).await?],
                    heuristics: EntryHeuristics::default(),
                })
            })
            .try_join()
            .await?;
        let graph = SingleModuleGraph::new_with_entries(
            GraphEntries::from_chunk_groups(chunk_groups).resolved_cell(),
            ModuleGraphOptions {
                include_mergeable: true,
                ..Default::default()
            },
        );
        let merged = ModuleGraph::from_graphs(vec![graph], None)
            .connect()
            .merged_modules()
            .await?;

        let name_of = async |module: ResolvedVc<Box<dyn MergeableModule>>| {
            anyhow::Ok(module.ident().await?.path.path.clone())
        };
        let mut lists = Vec::new();
        for name in &names {
            let Some(Some(replacement)) = merged.should_replace_module(module(name).await?).await?
            else {
                continue;
            };
            let replacement = ResolvedVc::try_downcast_type::<TestMergedModule>(replacement)
                .context("test modules are merged into a TestMergedModule")?
                .await?;
            let modules = replacement
                .modules
                .await?
                .iter()
                .map(async |&(module, exposure)| {
                    Ok((
                        name_of(module).await?,
                        exposure == MergeableModuleExposure::External,
                    ))
                })
                .try_join()
                .await?;
            let entry_points = replacement
                .entry_points
                .await?
                .iter()
                .map(|&module| name_of(module))
                .try_join()
                .await?;
            // A merged module replaces the last module of its list.
            assert_eq!(modules.last().map(|(last, _)| last), Some(name));
            lists.push((modules, entry_points));
        }
        lists.sort();
        Ok(TestMergeResult { lists }.cell())
    }

    /// Checks what the reconciliation in [`compute_merged_modules`] has to guarantee for a graph
    /// of mergeable modules, whichever way it gets there: every module is in at most one merged
    /// list, and a module is exposed exactly when it is the entry of a chunk group or a module
    /// outside of its list references it. (A module that was not merged is a list by itself.)
    fn check_merged_lists(graph: &TestGraph, lists: &[MergedList], context: &str) {
        let (entries, imports) = graph;
        let imports = imports
            .iter()
            .map(|(from, to)| (from, to))
            .collect::<FxHashMap<_, _>>();
        let mut reachable = FxHashSet::default();
        let mut queue = entries.iter().collect::<Vec<_>>();
        while let Some(module) = queue.pop() {
            if reachable.insert(module) {
                queue.extend(
                    imports
                        .get(module)
                        .into_iter()
                        .flat_map(|to| to.iter())
                        .map(|(to, _)| to),
                );
            }
        }

        let mut list_of = FxHashMap::default();
        for (i, (modules, entry_points)) in lists.iter().enumerate() {
            assert!(
                modules.len() >= 2,
                "a merged list has several modules ({context})"
            );
            assert!(
                !entry_points.is_empty()
                    && entry_points
                        .iter()
                        .all(|entry_point| modules.iter().any(|(module, _)| module == entry_point)),
                "the entry points {entry_points:?} are modules of the list {modules:?} ({context})"
            );
            for (module, _) in modules {
                assert!(
                    reachable.contains(module),
                    "{module} is not in the graph ({context})"
                );
                assert_eq!(
                    list_of.insert(module, i),
                    None,
                    "{module} is in two merged lists ({context})"
                );
            }
        }

        for (i, (modules, _)) in lists.iter().enumerate() {
            for (module, exposed) in modules {
                let referenced_from_outside = reachable.iter().any(|&referrer| {
                    referrer != module
                        && list_of.get(referrer) != Some(&i)
                        && imports
                            .get(referrer)
                            .is_some_and(|to| to.iter().any(|(to, _)| to == module))
                });
                assert_eq!(
                    *exposed,
                    entries.contains(module) || referenced_from_outside,
                    "exposure of {module} in {modules:?} of {lists:?} ({context})"
                );
            }
        }
    }

    fn test_graph(entries: &[&str], imports: &[(&str, &[&str])]) -> TestGraph {
        (
            entries.iter().map(|&entry| entry.into()).collect(),
            imports
                .iter()
                .map(|&(from, to)| {
                    (
                        from.into(),
                        to.iter().map(|&to| (to.into(), true)).collect(),
                    )
                })
                .collect(),
        )
    }

    fn merged_lists(lists: &[(&[(&str, bool)], &[&str])]) -> Vec<MergedList> {
        lists
            .iter()
            .map(|&(modules, entry_points)| {
                (
                    modules
                        .iter()
                        .map(|&(module, exposed)| (module.into(), exposed))
                        .collect(),
                    entry_points.iter().map(|&module| module.into()).collect(),
                )
            })
            .collect()
    }

    /// Chunk groups that hold the same modules in different orders: the lists are split until
    /// every module is in one list, and a module referenced across a split is exposed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn compute_merged_modules_splits_lists_shared_by_chunk_groups() {
        let cases: Vec<(&str, TestGraph, Vec<MergedList>)> = vec![
            (
                "one chunk group: everything below the entry is one list",
                test_graph(
                    &["e1.js"],
                    &[("e1.js", &["a.js", "c.js"]), ("c.js", &["a.js", "b.js"])],
                ),
                merged_lists(&[(
                    &[
                        ("a.js", false),
                        ("b.js", false),
                        ("c.js", false),
                        ("e1.js", true),
                    ],
                    &["e1.js"],
                )]),
            ),
            (
                // The lists are b1 b2 c1 c2 a1 a2 and c1 c2 b1 b2 a1 a2. The first split is
                // around "c1 c2", with "b1 b2" before and "a1 a2" after it in the first list.
                // a2 references c1 (from "after" into "common") and b1 (from "after" into
                // "before"), which exposes them.
                "three runs in a different order, with references across the splits",
                test_graph(
                    &["e1.js", "e2.js"],
                    &[
                        ("e1.js", &["b2.js", "c2.js", "a2.js"]),
                        ("e2.js", &["c2.js", "b2.js", "a2.js"]),
                        ("b2.js", &["b1.js"]),
                        ("c2.js", &["c1.js"]),
                        ("a2.js", &["a1.js", "c1.js", "b1.js"]),
                    ],
                ),
                merged_lists(&[
                    (&[("a1.js", false), ("a2.js", true)], &["a2.js"]),
                    (&[("b1.js", true), ("b2.js", true)], &["b2.js"]),
                    (&[("c1.js", true), ("c2.js", true)], &["c2.js"]),
                ]),
            ),
            (
                "the same runs without the references across the splits",
                test_graph(
                    &["e1.js", "e2.js"],
                    &[
                        ("e1.js", &["b2.js", "c2.js", "a2.js"]),
                        ("e2.js", &["c2.js", "b2.js", "a2.js"]),
                        ("b2.js", &["b1.js"]),
                        ("c2.js", &["c1.js"]),
                        ("a2.js", &["a1.js"]),
                    ],
                ),
                merged_lists(&[
                    (&[("a1.js", false), ("a2.js", true)], &["a2.js"]),
                    (&[("b1.js", false), ("b2.js", true)], &["b2.js"]),
                    (&[("c1.js", false), ("c2.js", true)], &["c2.js"]),
                ]),
            ),
            (
                "two entries reach a, b and c in an order that leaves no run of two",
                test_graph(
                    &["e1.js", "e2.js"],
                    &[
                        ("e1.js", &["a.js", "c.js"]),
                        ("e2.js", &["b.js", "c.js"]),
                        ("c.js", &["a.js", "b.js"]),
                    ],
                ),
                merged_lists(&[]),
            ),
            (
                "a cycle entered from both sides",
                test_graph(
                    &["e1.js", "e2.js"],
                    &[
                        ("e1.js", &["a.js"]),
                        ("e2.js", &["b.js"]),
                        ("a.js", &["b.js", "x.js"]),
                        ("b.js", &["a.js", "y.js"]),
                    ],
                ),
                merged_lists(&[
                    (&[("x.js", false), ("a.js", true)], &["a.js"]),
                    (&[("y.js", false), ("b.js", true)], &["b.js"]),
                ]),
            ),
            (
                "three chunk groups, and references back into an earlier part",
                test_graph(
                    &["e1.js", "e2.js", "e3.js"],
                    &[
                        ("e1.js", &["a.js", "b.js", "c.js", "d.js", "f.js"]),
                        ("e2.js", &["a.js", "b.js", "c.js", "f.js", "d.js"]),
                        ("e3.js", &["c.js", "a.js", "b.js", "d.js", "f.js"]),
                        ("d.js", &["a.js"]),
                        ("f.js", &["b.js", "d.js"]),
                        ("b.js", &["a.js"]),
                    ],
                ),
                merged_lists(&[
                    (&[("a.js", true), ("b.js", true)], &["a.js", "b.js"]),
                    (&[("d.js", true), ("f.js", true)], &["f.js"]),
                ]),
            ),
        ];

        let tt = turbo_tasks::TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async move {
            for (name, graph, expected) in cases {
                let result = merge_test_operation(graph.0.clone(), graph.1.clone())
                    .read_strongly_consistent()
                    .await?;
                check_merged_lists(&graph, &result.lists, name);
                assert_eq!(result.lists, expected, "{name}");
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    /// A deterministic pseudo-random graph: 2 to 4 entries importing some of 4 to 12 modules in a
    /// random order, and modules importing each other, mostly forward and sometimes back (which
    /// makes cycles). One reference in eight is not hoisted, which starts a new group.
    fn generate_graph(seed: u64) -> TestGraph {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |bound: usize| {
            // xorshift64
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        let entry_count = 2 + next(3);
        let module_count = 4 + next(9);
        let module = |i: usize| RcStr::from(format!("m{i:02}.js"));
        let mut imports = Vec::new();
        for entry in 0..entry_count {
            let mut to: Vec<(RcStr, bool)> = Vec::new();
            for _ in 0..1 + next(4) {
                let target = module(next(module_count));
                if to.iter().all(|(module, _)| *module != target) {
                    to.push((target, next(8) != 0));
                }
            }
            imports.push((RcStr::from(format!("e{entry}.js")), to));
        }
        for i in 0..module_count {
            let mut to: Vec<(RcStr, bool)> = Vec::new();
            for _ in 0..next(4) {
                let target = if i + 1 < module_count && next(4) != 0 {
                    i + 1 + next(module_count - i - 1)
                } else {
                    next(module_count)
                };
                let target = module(target);
                if target != module(i) && to.iter().all(|(module, _)| *module != target) {
                    to.push((target, next(8) != 0));
                }
            }
            imports.push((module(i), to));
        }
        (
            (0..entry_count)
                .map(|entry| RcStr::from(format!("e{entry}.js")))
                .collect(),
            imports,
        )
    }

    /// On generated graphs, every module is in at most one merged list, and exactly the modules
    /// referenced from outside of their list are exposed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn compute_merged_modules_exposes_references_between_lists() {
        let tt = turbo_tasks::TurboTasks::new(TurboTasksBackend::new(
            BackendOptions::default(),
            noop_backing_storage(),
        ));
        tt.run_once(async move {
            let mut merged_lists = 0;
            let mut exposed_shared = 0;
            for seed in 1..=400 {
                let graph = generate_graph(seed);
                let result = merge_test_operation(graph.0.clone(), graph.1.clone())
                    .read_strongly_consistent()
                    .await?;
                check_merged_lists(&graph, &result.lists, &format!("seed {seed}: {graph:?}"));
                merged_lists += result.lists.len();
                exposed_shared += result
                    .lists
                    .iter()
                    .flat_map(|(modules, _)| modules)
                    .filter(|(_, exposed)| *exposed)
                    .count();
            }
            // The graphs are not degenerate: modules are merged, and some of them are exposed.
            assert!(merged_lists > 400, "{merged_lists} merged lists");
            assert!(exposed_shared > 400, "{exposed_shared} exposed modules");
            Ok(())
        })
        .await
        .unwrap();
    }
}
