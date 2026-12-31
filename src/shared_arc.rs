//! Serializing many [Arc]s to the same value and deserializing them typically results in each
//! previously shared [Arc] being given a fresh allocation, leading to a lot of extra memory and
//! duplicate work. This file implements a [Shared] wrapper which is written once per allocation,
//! and a [Source] which decodes each allocation the first time something refers to it.
//!
//! TODO: We could consider using interning instead in ante or in inc-complete directly.
use std::{
    any::Any,
    cell::RefCell,
    io::Write,
    ops::Range,
    sync::{Arc, OnceLock},
};

use rustc_hash::FxHashMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};

type AnyArc = Arc<dyn Any + Send + Sync>;

/// Size of the lengths written before a root value: its length and the number of allocations
const HEADER_SIZE: usize = 12;

/// The allocations written so far by [write]
#[derive(Default)]
struct Writer {
    /// Id of each allocation already written. The `Arc` keeps its address from being reused.
    ids: FxHashMap<usize, (u32, AnyArc)>,

    /// The encoding of every allocation, in order of their ids
    blobs: Vec<u8>,

    /// Where each allocation ends in `blobs`
    ends: Vec<u32>,

    /// Buffers kept to encode later allocations into
    spare: Vec<Vec<u8>>,
}

std::thread_local! {
    static WRITER: RefCell<Option<Writer>> = const { RefCell::new(None) };

    /// The source being decoded from on this thread
    static READER: RefCell<Option<Arc<Source>>> = const { RefCell::new(None) };
}

/// Encode `value` into a spare buffer of the current [Writer], returning `None` outside of [write]
fn encode<T: Serialize + ?Sized>(value: &T) -> Option<postcard::Result<Vec<u8>>> {
    let spare = WRITER.with(|writer| Some(writer.borrow_mut().as_mut()?.spare.pop().unwrap_or_default()))?;
    Some(postcard::to_extend(value, spare))
}

/// Give a buffer from [encode] back to the current [Writer]
fn recycle(mut buffer: Vec<u8>) {
    buffer.clear();
    WRITER.with(|writer| {
        if let Some(writer) = writer.borrow_mut().as_mut() {
            writer.spare.push(buffer);
        }
    });
}

/// Call `f` with the encoding of `value` alone. Returns `None` outside of [write].
pub fn with_encoded<T: Serialize + ?Sized, R>(value: &T, f: impl FnOnce(&[u8]) -> R) -> Option<postcard::Result<R>> {
    Some(encode(value)?.map(|buffer| {
        let result = f(&buffer);
        recycle(buffer);
        result
    }))
}

/// Write `value` followed by each shared allocation it refers to
pub fn write<T: Serialize>(value: &T, output: &mut impl Write) -> Result<(), String> {
    let previous = WRITER.with(|writer| writer.replace(Some(Writer::default())));
    let root = postcard::to_stdvec(value);
    let writer = WRITER.with(|writer| writer.replace(previous)).unwrap();
    let root = root.map_err(|error| error.to_string())?;

    let mut write = |bytes: &[u8]| output.write_all(bytes).map_err(|error| error.to_string());
    write(&(root.len() as u64).to_le_bytes())?;
    write(&(writer.ends.len() as u32).to_le_bytes())?;
    write(&root)?;
    for end in &writer.ends {
        write(&end.to_le_bytes())?;
    }
    write(&writer.blobs)
}

/// The bytes [write] produced, along with each shared allocation decoded from them so far
pub struct Source {
    bytes: Vec<u8>,
    root: Range<usize>,

    /// Where the end of each allocation is stored, as an offset from `blobs`
    ends: usize,
    blobs: usize,

    /// Each allocation decoded so far, indexed by id
    decoded: Box<[OnceLock<AnyArc>]>,
}

impl Source {
    /// `bytes[start..]` must be the output of [write]. Returns `None` if it is cut short.
    pub fn new(bytes: Vec<u8>, start: usize) -> Option<Arc<Source>> {
        let header = bytes.get(start..start.checked_add(HEADER_SIZE)?)?;
        let root_len = usize::try_from(u64::from_le_bytes(header[..8].try_into().unwrap())).ok()?;
        let count = u32::from_le_bytes(header[8..].try_into().unwrap()) as usize;

        let root = start + HEADER_SIZE..(start + HEADER_SIZE).checked_add(root_len)?;
        let ends = root.end;
        let blobs = ends.checked_add(count.checked_mul(4)?)?;
        if blobs > bytes.len() {
            return None;
        }
        let decoded = (0..count).map(|_| OnceLock::new()).collect();
        Some(Arc::new(Source { bytes, root, ends, blobs, decoded }))
    }

    /// Decode the value given to [write]
    pub fn decode_root<T: DeserializeOwned>(self: &Arc<Self>) -> postcard::Result<T> {
        self.decode(self.root.clone())
    }

    /// Decode the value encoded at the given range of this source's bytes
    pub fn decode<T: DeserializeOwned>(self: &Arc<Self>, range: Range<usize>) -> postcard::Result<T> {
        let bytes = self.bytes.get(range).ok_or(postcard::Error::DeserializeUnexpectedEnd)?;
        let previous = READER.with(|reader| reader.replace(Some(self.clone())));
        let result = postcard::from_bytes(bytes);
        READER.with(|reader| reader.replace(previous));
        result
    }

    /// The source being decoded from on this thread, if any
    pub fn current() -> Option<Arc<Source>> {
        READER.with(|reader| reader.borrow().clone())
    }

    /// The range of this source's bytes that `slice` is, if it is part of them
    pub fn range_of(&self, slice: &[u8]) -> Option<Range<usize>> {
        let start = (slice.as_ptr() as usize).checked_sub(self.bytes.as_ptr() as usize)?;
        let end = start.checked_add(slice.len())?;
        (end <= self.bytes.len()).then_some(start..end)
    }

    fn end_of_blob(&self, id: usize) -> Option<usize> {
        let end = self.bytes.get(self.ends + id * 4..self.ends + id * 4 + 4)?;
        Some(u32::from_le_bytes(end.try_into().unwrap()) as usize)
    }

    /// The allocation with the given id, decoding it if this is its first use
    fn shared<T: DeserializeOwned + Send + Sync + 'static>(self: &Arc<Self>, id: u32) -> Result<Arc<T>, String> {
        let slot = self.decoded.get(id as usize).ok_or_else(|| format!("unknown shared Arc id {id}"))?;
        let value = match slot.get() {
            Some(value) => value.clone(),
            None => {
                let start = if id == 0 { Some(0) } else { self.end_of_blob(id as usize - 1) };
                let range =
                    start.zip(self.end_of_blob(id as usize)).map(|(start, end)| self.blobs + start..self.blobs + end);
                let range = range.ok_or_else(|| format!("shared Arc id {id} is cut short"))?;
                let value: T = self.decode(range).map_err(|error| error.to_string())?;
                // Another thread may have decoded it first, in which case its copy is the shared one
                slot.get_or_init(|| Arc::new(value)).clone()
            },
        };
        value.downcast().map_err(|_| format!("shared Arc id {id} has the wrong type"))
    }
}

/// An `Arc` which is (de)serialized once per allocation when using [write]
#[derive(Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Shared<T>(Arc<T>);

impl<T> Shared<T> {
    pub fn new(value: T) -> Self {
        Shared(Arc::new(value))
    }

    pub fn ptr_eq(this: &Self, other: &Self) -> bool {
        Arc::ptr_eq(&this.0, &other.0)
    }

    pub fn as_ptr(this: &Self) -> *const T {
        Arc::as_ptr(&this.0)
    }

    pub fn into_arc(this: Self) -> Arc<T> {
        this.0
    }
}

impl<T: Clone> Shared<T> {
    pub fn make_mut(this: &mut Self) -> &mut T {
        Arc::make_mut(&mut this.0)
    }

    pub fn unwrap_or_clone(this: Self) -> T {
        Arc::unwrap_or_clone(this.0)
    }
}

impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        Shared(self.0.clone())
    }
}

impl<T> std::ops::Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> AsRef<T> for Shared<T> {
    fn as_ref(&self) -> &T {
        &self.0
    }
}

impl<T> std::borrow::Borrow<T> for Shared<T> {
    fn borrow(&self) -> &T {
        &self.0
    }
}

impl<T: std::fmt::Display> std::fmt::Display for Shared<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl<T: Serialize + Send + Sync + 'static> Serialize for Shared<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error;
        let address = Arc::as_ptr(&self.0) as *const () as usize;
        let existing = WRITER.with(|writer| Some(writer.borrow().as_ref()?.ids.get(&address)?.0));
        if let Some(id) = existing {
            return serializer.serialize_u32(id);
        }

        // The writer must not be borrowed while encoding since this allocation may hold others
        let blob =
            encode(self.0.as_ref()).ok_or_else(|| S::Error::custom("a shared Arc was written outside of `write`"))?;
        let blob = blob.map_err(S::Error::custom)?;
        let id = WRITER.with(|writer| {
            let mut writer = writer.borrow_mut();
            let writer = writer.as_mut().unwrap();
            writer.blobs.extend_from_slice(&blob);
            let end =
                u32::try_from(writer.blobs.len()).map_err(|_| S::Error::custom("too many shared Arcs to write"))?;
            let id = writer.ends.len() as u32;
            writer.ends.push(end);
            writer.ids.insert(address, (id, self.0.clone()));
            Ok(id)
        })?;
        recycle(blob);
        serializer.serialize_u32(id)
    }
}

impl<'de, T: DeserializeOwned + Send + Sync + 'static> Deserialize<'de> for Shared<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let id = u32::deserialize(deserializer)?;
        let source =
            Source::current().ok_or_else(|| D::Error::custom("a shared Arc was read outside of a `Source`"))?;
        source.shared(id).map(Shared).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::{Shared, Source, write};

    #[derive(Serialize, Deserialize, PartialEq, Debug)]
    struct Inner(String);

    #[derive(Serialize, Deserialize)]
    struct Outer {
        inner: Shared<Inner>,
    }

    #[derive(Serialize, Deserialize)]
    struct Root {
        outers: Vec<Shared<Outer>>,
        inners: Vec<Shared<Inner>>,
    }

    #[test]
    fn shared_arcs_are_written_once_and_stay_shared() {
        let inner = Shared::new(Inner("x".repeat(1000)));
        let outer = Shared::new(Outer { inner: inner.clone() });
        let root = Root {
            outers: vec![outer.clone(), outer, Shared::new(Outer { inner: inner.clone() })],
            inners: vec![inner],
        };

        // Something before the written value, as a metadata file's stamp is
        let mut bytes = vec![7; 3];
        write(&root, &mut bytes).unwrap();
        assert!(bytes.len() < 1100, "{}", bytes.len());

        let source = Source::new(bytes.clone(), 3).unwrap();
        let root: Root = source.decode_root().unwrap();
        assert!(Shared::ptr_eq(&root.outers[0], &root.outers[1]));
        assert!(Shared::ptr_eq(&root.outers[0].inner, &root.outers[2].inner));
        assert!(Shared::ptr_eq(&root.outers[0].inner, &root.inners[0]));
        assert_eq!(root.inners[0].as_ref().0.len(), 1000);

        // Shared Arcs can't be written or read on their own
        assert!(postcard::to_stdvec(&root).is_err());
        assert!(postcard::from_bytes::<Root>(&bytes[15..]).is_err());

        bytes.truncate(10);
        assert!(Source::new(bytes, 3).is_none());
    }
}
