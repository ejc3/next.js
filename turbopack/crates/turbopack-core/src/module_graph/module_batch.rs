use std::fmt::Debug;

use anyhow::{Context, Result};
use bincode::{Decode, Encode};
use serde::{Deserialize, Serialize};
use turbo_bitset::Bitset;
use turbo_rcstr::RcStr;
use turbo_tasks::{ReadRef, ResolvedVc, TryJoinIterExt, Vc};

use crate::{
    chunk::ChunkableModule, module::Module, module_graph::chunk_group_info::ModuleToChunkGroups,
};

/// Where the chunk groups of a batch or batch group are read from: the module graph's keyed
/// module -> chunk groups map and one module of the batch. All modules of a batch (and all items
/// of a batch group) are in the same chunk groups.
///
/// This is the task input of [`ModuleBatch::new`] and [`ModuleBatchGroup::new`] in place of the
/// chunk groups themselves, which are indices into one numbering of the chunk groups: adding a
/// chunk group renumbers them and adds a member to the set of every module it shares, and either
/// would make the same modules a new batch.
pub type ChunkGroupsSource = (
    ResolvedVc<ModuleToChunkGroups>,
    ResolvedVc<Box<dyn Module>>,
);

async fn read_chunk_groups((map, module): ChunkGroupsSource) -> Result<Bitset> {
    Ok((*map
        .get(&module)
        .await?
        .context("all modules need to have chunk group info")?)
    .clone())
}

#[turbo_tasks::task_input]
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, Serialize, Deserialize, Encode, Decode)]
pub enum ModuleOrBatch {
    Module(ResolvedVc<Box<dyn Module>>),
    Batch(ResolvedVc<ModuleBatch>),
    None(usize),
}

impl ModuleOrBatch {
    pub async fn ident_strings(self) -> Result<IdentStrings> {
        Ok(match self {
            ModuleOrBatch::Module(module) => {
                IdentStrings::Single(module.ident_string().owned().await?)
            }
            ModuleOrBatch::Batch(batch) => IdentStrings::Multiple(batch.ident_strings().await?),
            ModuleOrBatch::None(_) => IdentStrings::None,
        })
    }
}

#[turbo_tasks::task_input]
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, Encode, Decode)]
pub enum ChunkableModuleOrBatch {
    Module(ResolvedVc<Box<dyn ChunkableModule>>),
    Batch(ResolvedVc<ModuleBatch>),
    None(usize),
}

impl ChunkableModuleOrBatch {
    pub fn from_module_or_batch(module_or_batch: ModuleOrBatch) -> Option<Self> {
        match module_or_batch {
            ModuleOrBatch::Module(module) => ResolvedVc::try_downcast(module).map(Self::Module),
            ModuleOrBatch::Batch(batch) => Some(Self::Batch(batch)),
            ModuleOrBatch::None(i) => Some(Self::None(i)),
        }
    }

    pub async fn ident_strings(self) -> Result<IdentStrings> {
        Ok(match self {
            ChunkableModuleOrBatch::Module(module) => {
                IdentStrings::Single(module.ident_string().owned().await?)
            }
            ChunkableModuleOrBatch::Batch(batch) => {
                IdentStrings::Multiple(batch.ident_strings().await?)
            }
            ChunkableModuleOrBatch::None(_) => IdentStrings::None,
        })
    }
}

impl From<ChunkableModuleOrBatch> for ModuleOrBatch {
    fn from(chunkable_module_or_batch: ChunkableModuleOrBatch) -> Self {
        match chunkable_module_or_batch {
            ChunkableModuleOrBatch::Module(module) => Self::Module(ResolvedVc::upcast(module)),
            ChunkableModuleOrBatch::Batch(batch) => Self::Batch(batch),
            ChunkableModuleOrBatch::None(i) => Self::None(i),
        }
    }
}

pub enum IdentStrings {
    None,
    Single(RcStr),
    Multiple(ReadRef<Vec<RcStr>>),
}

impl Debug for IdentStrings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IdentStrings::None => write!(f, "None"),
            IdentStrings::Single(ident) => ident.fmt(f),
            IdentStrings::Multiple(idents) => idents.fmt(f),
        }
    }
}

#[turbo_tasks::value]
pub struct ModuleBatch {
    pub modules: Box<[ResolvedVc<Box<dyn ChunkableModule>>]>,
    pub chunk_groups: Option<Bitset>,
    pub chunk_groups_source: Option<ChunkGroupsSource>,
}

#[turbo_tasks::value_impl]
impl ModuleBatch {
    #[turbo_tasks::function]
    pub async fn new(
        modules: Box<[ResolvedVc<Box<dyn ChunkableModule>>]>,
        chunk_groups_source: Option<ChunkGroupsSource>,
    ) -> Result<Vc<Self>> {
        let chunk_groups = match chunk_groups_source {
            Some(source) => Some(read_chunk_groups(source).await?),
            None => None,
        };
        Ok(Self {
            modules,
            chunk_groups,
            chunk_groups_source,
        }
        .cell())
    }

    #[turbo_tasks::function]
    pub async fn ident_strings(&self) -> Result<Vc<Vec<RcStr>>> {
        Ok(Vc::cell(
            self.modules
                .iter()
                .map(|module| module.ident_string().owned())
                .try_join()
                .await?,
        ))
    }
}

#[turbo_tasks::value]
pub struct ModuleBatchGroup {
    pub items: Vec<ModuleOrBatch>,
    pub chunk_groups: Bitset,
    pub chunk_groups_source: ChunkGroupsSource,
}

#[turbo_tasks::value_impl]
impl ModuleBatchGroup {
    #[turbo_tasks::function]
    pub async fn new(
        items: Vec<ModuleOrBatch>,
        chunk_groups_source: ChunkGroupsSource,
    ) -> Result<Vc<Self>> {
        Ok(Self {
            items,
            chunk_groups: read_chunk_groups(chunk_groups_source).await?,
            chunk_groups_source,
        }
        .cell())
    }
}

#[turbo_tasks::value]
pub struct ChunkableModuleBatchGroup {
    pub items: Vec<ChunkableModuleOrBatch>,
    pub chunk_groups: Bitset,
}

#[turbo_tasks::value_impl]
impl ChunkableModuleBatchGroup {
    #[turbo_tasks::function]
    pub async fn from_module_batch_group(batch_group: Vc<ModuleBatchGroup>) -> Result<Vc<Self>> {
        let batch_group = batch_group.await?;
        let items = batch_group
            .items
            .iter()
            .filter_map(|batch| match *batch {
                ModuleOrBatch::Module(module) => {
                    ResolvedVc::try_downcast(module).map(ChunkableModuleOrBatch::Module)
                }
                ModuleOrBatch::Batch(batch) => Some(ChunkableModuleOrBatch::Batch(batch)),
                ModuleOrBatch::None(_) => None,
            })
            .collect();
        Ok(Self {
            items,
            chunk_groups: batch_group.chunk_groups.clone(),
        }
        .cell())
    }
}
