use std::{
    marker::PhantomData,
    ops::{Index, IndexMut},
};

use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Eq, Hash, Clone)]
pub struct VecMap<K, V> {
    items: Vec<V>,
    id: PhantomData<K>,
}

impl<K, V> Default for VecMap<K, V> {
    fn default() -> Self {
        Self { items: Vec::new(), id: PhantomData }
    }
}

impl<K, V> VecMap<K, V> {
    /// A map holding the given value for each of its first keys, up to the given length
    pub fn filled(len: usize, value: V) -> Self
    where
        V: Clone,
    {
        Self { items: vec![value; len], id: PhantomData }
    }

    pub fn push(&mut self, item: V) -> K
    where
        K: From<usize>,
    {
        let key = K::from(self.items.len());
        self.items.push(item);
        key
    }

    /// Push the given value, asserting the index it is pushed into matches the expected.
    /// This will only push onto the end of the underlying [Vec], it will not insert into the middle.
    pub fn push_existing(&mut self, expected_key: K, value: V)
    where
        K: Into<usize> + From<usize>,
    {
        let next_id = self.items.len();
        assert_eq!(next_id, expected_key.into());
        self.push(value);
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn get(&self, index: K) -> Option<&V>
    where
        usize: From<K>,
    {
        self.items.get(usize::from(index))
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = (K, &V)> + DoubleEndedIterator
    where
        K: From<usize>,
    {
        self.items.iter().enumerate().map(|(i, v)| (K::from(i), v))
    }

    pub fn iter_mut(&mut self) -> impl ExactSizeIterator<Item = (K, &mut V)>
    where
        K: From<usize>,
    {
        self.items.iter_mut().enumerate().map(|(i, v)| (K::from(i), v))
    }

    pub fn values(&self) -> impl ExactSizeIterator<Item = &V> {
        self.items.iter()
    }

    pub fn values_mut(&mut self) -> impl ExactSizeIterator<Item = &mut V> {
        self.items.iter_mut()
    }

    /// Clears the map, invalidating any existing ids.
    pub fn clear(&mut self) {
        self.items.clear();
    }

    /// Truncate the map to the given length, invalidating any ids past `new_len`.
    pub fn truncate(&mut self, new_len: usize) {
        self.items.truncate(new_len);
    }
}

impl<K, V> Index<K> for VecMap<K, V>
where
    K: Into<usize>,
{
    type Output = V;

    fn index(&self, index: K) -> &Self::Output {
        &self.items[index.into()]
    }
}

impl<K, V> IndexMut<K> for VecMap<K, V>
where
    K: Into<usize>,
{
    fn index_mut(&mut self, index: K) -> &mut Self::Output {
        &mut self.items[index.into()]
    }
}

impl<K: From<usize>, V> IntoIterator for VecMap<K, V> {
    type Item = (K, V);
    type IntoIter = std::iter::Map<std::iter::Enumerate<std::vec::IntoIter<V>>, fn((usize, V)) -> (K, V)>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter().enumerate().map(|(i, v)| (K::from(i), v))
    }
}

impl<K, V> Serialize for VecMap<K, V>
where
    V: Serialize,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.items.serialize(serializer)
    }
}

impl<'de, K, V> Deserialize<'de> for VecMap<K, V>
where
    V: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let items = Deserialize::deserialize(deserializer)?;
        Ok(VecMap { items, id: PhantomData })
    }
}
