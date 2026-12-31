//! A storage for inc-complete which decodes each output of a metadata file when it is first used
use std::{hash::Hash, ops::Range, sync::Arc};

use dashmap::{DashMap, mapref::entry::Entry};
use inc_complete::{Cell, CellSet, Computation, StorageFor};
use rustc_hash::FxBuildHasher;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned, ser::SerializeSeq};

use crate::shared_arc::{Source, encode, recycle};

/// Like inc-complete's `HashMapStorage`, with outputs that stay encoded until they are needed
pub struct LazyStorage<K: Computation> {
    key_to_cell: DashMap<K, Cell, FxBuildHasher>,
    cell_to_key: DashMap<Cell, (K, Slot<K::Output>), FxBuildHasher>,

    /// The metadata file each [Slot::Encoded] output is in
    source: Option<Arc<Source>>,
}

enum Slot<T> {
    Unset,
    /// The output's bytes within the storage's source
    Encoded(Range<usize>),
    Decoded(T),
}

impl<K: Computation + Eq + Hash> Default for LazyStorage<K> {
    fn default() -> Self {
        Self { key_to_cell: Default::default(), cell_to_key: Default::default(), source: None }
    }
}

impl<K> LazyStorage<K>
where
    K: Computation + Eq + Hash,
    K::Output: DeserializeOwned + Clone,
{
    fn source(&self) -> &Arc<Source> {
        self.source.as_ref().expect("an encoded output always has a source")
    }

    /// Decode the output at `range`, storing it for later calls
    fn decode(&self, cell: Cell, range: Range<usize>) -> K::Output {
        let output: K::Output = self
            .source()
            .decode(range)
            .unwrap_or_else(|error| panic!("failed to decode a cached {}: {error}", std::any::type_name::<K>()));

        let mut entry = self.cell_to_key.get_mut(&cell).unwrap();
        match &entry.1 {
            // Another thread decoded or replaced it first, and its copy is the one to share
            Slot::Decoded(existing) => existing.clone(),
            _ => {
                entry.1 = Slot::Decoded(output.clone());
                output
            },
        }
    }
}

impl<K> StorageFor<K> for LazyStorage<K>
where
    K: Computation + Clone + Eq + Hash,
    K::Output: DeserializeOwned + Eq + Clone,
{
    fn get_cell_for_computation(&self, key: &K) -> Option<Cell> {
        self.key_to_cell.get(key).map(|value| *value)
    }

    fn insert_new_cell(&self, cell: Cell, key: K) {
        // key_to_cell must be written last to avoid data races
        self.cell_to_key.insert(cell, (key.clone(), Slot::Unset));
        self.key_to_cell.insert(key, cell);
    }

    fn get_or_insert_cell(&self, key: K, new_cell: impl FnOnce() -> Cell) -> Cell {
        if let Some(cell) = self.get_cell_for_computation(&key) {
            return cell;
        }

        // The entry holds this key's shard lock so only one thread can create its cell
        match self.key_to_cell.entry(key) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let cell = new_cell();
                self.cell_to_key.insert(cell, (entry.key().clone(), Slot::Unset));
                entry.insert(cell);
                cell
            },
        }
    }

    fn try_get_input(&self, cell: Cell) -> Option<K> {
        Some(self.cell_to_key.get(&cell)?.0.clone())
    }

    fn get_output(&self, cell: Cell) -> Option<K::Output> {
        // The lock on the entry is released before decoding
        let range = match &self.cell_to_key.get(&cell).unwrap().1 {
            Slot::Unset => return None,
            Slot::Decoded(output) => return Some(output.clone()),
            Slot::Encoded(range) => range.clone(),
        };
        Some(self.decode(cell, range))
    }

    fn has_output(&self, cell: Cell) -> bool {
        !matches!(self.cell_to_key.get(&cell).unwrap().1, Slot::Unset)
    }

    fn update_output(&self, cell: Cell, new_value: K::Output) -> bool {
        let previous = if K::ASSUME_CHANGED { None } else { self.get_output(cell) };
        let changed = previous.is_none_or(|previous| previous != new_value);
        self.cell_to_key.get_mut(&cell).unwrap().1 = Slot::Decoded(new_value);
        changed
    }

    fn gc(&mut self, used_cells: &CellSet) {
        self.cell_to_key.retain(|cell, _| used_cells.contains(*cell));
        self.key_to_cell.retain(|_, cell| used_cells.contains(*cell));
    }
}

/// Written as a byte string, which can be skipped over without decoding it
struct Bytes<'a>(&'a [u8]);

impl Serialize for Bytes<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(self.0)
    }
}

impl<K> Serialize for LazyStorage<K>
where
    K: Serialize + Computation + Clone + Eq + Hash,
    K::Output: Serialize + DeserializeOwned + Eq + Clone,
{
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error;
        let mut seq = serializer.serialize_seq(Some(self.cell_to_key.len()))?;
        for entry in self.cell_to_key.iter() {
            let (key, slot) = entry.value();
            let bytes = match slot {
                Slot::Unset => None,
                Slot::Decoded(output) => Some(encode(output)),
                // A still-encoded output holds ids of its old file's shared Arcs, so it is encoded again
                Slot::Encoded(range) => {
                    let output: K::Output = self.source().decode(range.clone()).map_err(S::Error::custom)?;
                    Some(encode(&output))
                },
            };
            let bytes = bytes.transpose().map_err(S::Error::custom)?;
            seq.serialize_element(&(entry.key(), key, bytes.as_deref().map(Bytes)))?;
            if let Some(bytes) = bytes {
                recycle(bytes);
            }
        }
        seq.end()
    }
}

impl<'de, K> Deserialize<'de> for LazyStorage<K>
where
    K: Deserialize<'de> + Computation + Clone + Eq + Hash,
    K::Output: DeserializeOwned,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let cells: Vec<(Cell, K, Option<&'de [u8]>)> = Deserialize::deserialize(deserializer)?;
        let source = Source::current();

        let key_to_cell = DashMap::with_capacity_and_hasher(cells.len(), FxBuildHasher);
        let cell_to_key = DashMap::with_capacity_and_hasher(cells.len(), FxBuildHasher);
        for (cell, key, output) in cells {
            let slot = match output {
                None => Slot::Unset,
                Some(bytes) => match source.as_ref().and_then(|source| source.range_of(bytes)) {
                    Some(range) => Slot::Encoded(range),
                    None => Slot::Decoded(postcard::from_bytes(bytes).map_err(D::Error::custom)?),
                },
            };
            key_to_cell.insert(key.clone(), cell);
            cell_to_key.insert(cell, (key, slot));
        }
        Ok(LazyStorage { key_to_cell, cell_to_key, source })
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        find_files::populate_crates_and_files,
        incremental::{
            Db, GetCrateGraph, GetTypeCheckSCC, OverflowChecks, Parse, TargetPointerSize, TypeCheck, TypeCheckSCC,
        },
        name_resolution::namespace::CrateId,
        parser::ids::TopLevelId,
        shared_arc::{Shared, Source, write},
    };

    fn local_items(db: &Db) -> Vec<TopLevelId> {
        let crates = GetCrateGraph.get(db);
        let files = crates[&CrateId::LOCAL].source_files().values();
        files
            .flat_map(|file| Parse(*file).get(db).cst.top_level_items.iter().map(|item| item.id).collect::<Vec<_>>())
            .collect()
    }

    fn reload(db: &Db) -> Db {
        let mut bytes = Vec::new();
        write(db, &mut bytes).unwrap();
        Source::new(bytes, 0).unwrap().decode_root().unwrap()
    }

    #[test]
    fn outputs_decoded_on_demand_stay_shared_and_can_be_rewritten() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("main.an");
        std::fs::write(&file, "first = 1\nsecond = first\n").unwrap();

        let mut db = Db::default();
        populate_crates_and_files(&mut db, directory.path(), &[file]);
        TargetPointerSize.set(&mut db, 8);
        OverflowChecks.set(&mut db, true);

        let items = local_items(&db);
        assert_eq!(items.len(), 2);
        let expected: Vec<_> = items.iter().map(|item| TypeCheck(*item).get(&db)).collect();

        // The second reload writes outputs which the first one never decoded
        let reloaded = reload(&db);
        for db in [&reloaded, &reload(&reloaded)] {
            assert_eq!(local_items(db), items);
            for (item, expected) in items.iter().zip(&expected) {
                let checked = TypeCheck(*item).get(db);
                assert!(*checked == **expected);

                // These are separate outputs which are each decoded when first read
                let scc = TypeCheckSCC(GetTypeCheckSCC(*item).get(db)).get(db);
                assert!(Shared::ptr_eq(&checked.result, &scc.items[item]));
            }
        }
    }
}
