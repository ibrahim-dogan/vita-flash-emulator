//! The map of property names to values used by the ActionScript VM.
//! This allows for dynamically choosing case-sensitivity at runtime,
//! because SWFv6 and below is case-insensitive. This also maintains
//! the insertion order of properties, which is necessary for accurate
//! enumeration order.

use crate::string::{utils as string_utils, AvmString, Units, WStr, WString};
use gc_arena::collect::Trace;
use gc_arena::Collect;
use hashbrown::HashTable;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// A map from property names to values.
///
/// RuffleVita: not an `IndexMap`. Games keep hundreds of thousands of objects
/// with a few properties each. The first eight names are found by a byte of
/// their hashes, right here in the object, without asking for any other memory;
/// only objects with more properties have a hash table. And as most searches go
/// through an object and its prototypes and find nothing in nearly all of them,
/// there is a filter of the names.
#[derive(Clone, Debug)]
pub struct PropertyMap<'gc, V> {
    /// In the order in which they were added.
    entries: Vec<(AvmString<'gc>, V)>,
    filter: NameFilter,
    /// The `tag`s of the first eight names, four in each word, 0 where there's none.
    tags: [u32; 2],
    /// Where in `entries` the names are, once there are more than eight.
    table: Option<Box<HashTable<u32>>>,
}

#[cfg(target_arch = "arm")]
const _: () = assert!(std::mem::size_of::<PropertyMap<'static, u64>>() == 32);

/// How many names have a tag.
const TAGGED: usize = 8;

#[inline]
fn tag(hash: u64) -> u32 {
    (hash >> 56) as u32 | 0x80
}

/// The hash for the table, which on 32-bit CPUs only looks at the lower half.
#[inline]
fn table_hash(hash: u64) -> u64 {
    hash ^ (hash >> 32)
}

impl<V> Default for PropertyMap<'_, V> {
    #[inline]
    fn default() -> Self {
        Self { entries: Vec::new(), filter: NameFilter::default(), tags: [0; 2], table: None }
    }
}

/// RuffleVita: one bit of 64 for each name's hash. A name whose bit isn't set
/// isn't there. (Halves, to be aligned like the rest on 32-bit CPUs.)
#[derive(Default, Clone, Copy, Debug)]
pub struct NameFilter([u32; 2]);

impl NameFilter {
    #[inline]
    pub fn add(&mut self, hash: u64) {
        let hash = hash as u32 >> 8;
        self.0[(hash & 1) as usize] |= 1 << ((hash >> 1) & 31);
    }

    pub fn of(names: &[AvmString<'_>]) -> Self {
        let mut filter = Self::default();
        for name in names {
            filter.add(name.key_hash());
        }
        filter
    }

    /// Whether a name may be in both.
    #[inline]
    pub fn meets(&self, other: Self) -> bool {
        (self.0[0] & other.0[0]) | (self.0[1] & other.0[1]) != 0
    }

    #[inline]
    pub fn may_have(&self, hash: u64) -> bool {
        let hash = hash as u32 >> 8;
        self.0[(hash & 1) as usize] & (1 << ((hash >> 1) & 31)) != 0
    }
}

impl<'gc, V> PropertyMap<'gc, V> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reserve_exact(&mut self, more: usize) {
        self.entries.reserve_exact(more);
    }

    /// Where in `entries` a name is.
    #[inline]
    fn find<T: PropertyKey>(&self, key: &T, case_sensitive: bool) -> Option<usize> {
        let found = self.search(key, case_sensitive);
        #[cfg(debug_assertions)]
        if self.entries.len() <= 64 {
            let is_it = |(name, _): &(AvmString<'gc>, V)| {
                if case_sensitive {
                    name.as_wstr() == key.key_str()
                } else {
                    name.eq_ignore_case(key.key_str())
                }
            };
            match found {
                Some(index) => assert!(is_it(&self.entries[index])),
                None => assert!(!self.entries.iter().any(is_it)),
            }
        }
        found
    }

    #[inline]
    fn search<T: PropertyKey>(&self, key: &T, case_sensitive: bool) -> Option<usize> {
        let hash = key.key_hash();
        if !self.filter.may_have(hash) {
            return None;
        }
        let is_it = |index: usize| {
            self.entries.get(index).is_some_and(|(name, _)| {
                if case_sensitive {
                    key.is_same(name)
                } else {
                    key.is_same_ignore_case(name)
                }
            })
        };
        if let Some(table) = &self.table {
            return table.find(table_hash(hash), |&index| is_it(index as usize)).map(|&index| index as usize);
        }
        let wanted = tag(hash) * 0x0101_0101;
        for (word, first) in self.tags.into_iter().zip([0, 4]) {
            // The highest bit of each byte that is the same, and now and then
            // of one above it that isn't.
            let differs = word ^ wanted;
            let mut same = differs.wrapping_sub(0x0101_0101) & !differs & 0x8080_8080;
            while same != 0 {
                let index = first + same.trailing_zeros() as usize / 8;
                if is_it(index) {
                    return Some(index);
                }
                same &= same - 1;
            }
        }
        None
    }

    /// Adds a name that isn't there.
    fn push(&mut self, key: AvmString<'gc>, value: V) {
        let (hash, index) = (key.key_hash(), self.entries.len());
        if index == self.entries.capacity() {
            // 3, 7, 15...: many objects have two or three properties.
            self.entries.reserve_exact((index + 1).max(3));
        }
        self.filter.add(hash);
        self.entries.push((key, value));
        let entries = &self.entries;
        let hash_of = |&index: &u32| table_hash(entries[index as usize].0.key_hash());
        if let Some(table) = &mut self.table {
            table.insert_unique(table_hash(hash), index as u32, hash_of);
        } else if index < TAGGED {
            self.tags[index / 4] |= tag(hash) << (index % 4 * 8);
        } else {
            let mut table = HashTable::with_capacity(entries.capacity());
            for index in 0..entries.len() as u32 {
                table.insert_unique(hash_of(&index), index, hash_of);
            }
            self.table = Some(Box::new(table));
        }
    }

    /// Takes a property out; the others stay in order.
    fn take(&mut self, index: usize) -> (AvmString<'gc>, V) {
        if let Some(table) = &mut self.table {
            let hash = table_hash(self.entries[index].0.key_hash());
            if let Ok(entry) = table.find_entry(hash, |&other| other as usize == index) {
                entry.remove();
            }
            if index + 1 < self.entries.len() {
                for other in table.iter_mut().filter(|other| **other as usize > index) {
                    *other -= 1;
                }
            }
        } else {
            let tags = u64::from(self.tags[0]) | u64::from(self.tags[1]) << 32;
            let below = (1 << (index * 8)) - 1;
            let tags = (tags & below) | ((tags >> 8) & !below);
            self.tags = [tags as u32, (tags >> 32) as u32];
        }
        self.entries.remove(index)
    }

    pub fn contains_key<T: PropertyKey>(&self, key: T, case_sensitive: bool) -> bool {
        self.find(&key, case_sensitive).is_some()
    }

    /// RuffleVita: whether one of `names`, in any case, is in here.
    pub fn contains_any(&self, names: &[AvmString<'gc>], filter: NameFilter) -> bool {
        // (The names' hashes are known.)
        self.filter.meets(filter) && names.iter().any(|&name| self.contains_key(name, false))
    }

    pub fn entry<'a>(&'a mut self, key: AvmString<'gc>, case_sensitive: bool) -> Entry<'gc, 'a, V> {
        // (Something is written if it's there.)
        if key.key_hash() == PROTO_HASH && !self.entries.is_empty() {
            enter_frame_may_appear();
        }
        match self.find(&key, case_sensitive) {
            Some(index) => Entry::Occupied(OccupiedEntry { map: self, index }),
            None => Entry::Vacant(VacantEntry { map: self, key }),
        }
    }

    /// Gets the value for the specified property.
    pub fn get<T: PropertyKey>(&self, key: T, case_sensitive: bool) -> Option<&V> {
        crate::rv_deep_zone!(Avm1PropMap);
        let index = self.find(&key, case_sensitive)?;
        Some(&self.entries[index].1)
    }

    /// Gets a mutable reference to the value for the specified property.
    /// RuffleVita: `get` for a name that mostly is the first one in the map.
    pub fn get_likely_first(&self, key: AvmString<'gc>, case_sensitive: bool) -> Option<&V> {
        if let Some((name, value)) = self.entries.first() {
            if std::ptr::eq(name.as_wstr(), key.as_wstr()) {
                return Some(value);
            }
        }
        self.get(key, case_sensitive)
    }

    pub fn get_mut<T: PropertyKey>(&mut self, key: T, case_sensitive: bool) -> Option<&mut V> {
        if key.key_hash() == PROTO_HASH {
            enter_frame_may_appear();
        }
        let index = self.find(&key, case_sensitive)?;
        Some(&mut self.entries[index].1)
    }

    /// Gets a value by index, based on insertion order.
    pub fn get_index(&self, index: usize) -> Option<&V> {
        self.entries.get(index).map(|(_, v)| v)
    }

    pub fn insert(&mut self, key: AvmString<'gc>, value: V, case_sensitive: bool) -> Option<V> {
        match self.entry(key, case_sensitive) {
            Entry::Occupied(entry) => Some(entry.insert(value)),
            Entry::Vacant(entry) => {
                entry.insert(value);
                None
            }
        }
    }

    /// Returns the value tuples in Flash's iteration order (most recently added first).
    pub fn iter(&self) -> impl Iterator<Item = (AvmString<'gc>, &V)> {
        self.entries.iter().rev().map(|(k, v)| (*k, v))
    }

    /// Returns the key-value tuples in Flash's iteration order (most recently added first).
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (AvmString<'gc>, &mut V)> {
        self.entries.iter_mut().rev().map(|(k, v)| (*k, v))
    }

    pub fn remove<T: PropertyKey>(&mut self, key: T, case_sensitive: bool) -> Option<V> {
        // The others stay in order in case this object is enumerated.
        let index = self.find(&key, case_sensitive)?;
        Some(self.take(index).1)
    }
}

unsafe impl<'gc, V: Collect<'gc>> Collect<'gc> for PropertyMap<'gc, V> {
    fn trace<C: Trace<'gc>>(&self, cc: &mut C) {
        for (key, value) in &self.entries {
            cc.trace(key);
            cc.trace(value);
        }
    }
}

pub enum Entry<'gc, 'a, V> {
    Occupied(OccupiedEntry<'gc, 'a, V>),
    Vacant(VacantEntry<'gc, 'a, V>),
}

pub struct OccupiedEntry<'gc, 'a, V> {
    map: &'a mut PropertyMap<'gc, V>,
    index: usize,
}

impl<'gc, V> OccupiedEntry<'gc, '_, V> {
    pub fn remove_entry(&mut self) -> (AvmString<'gc>, V) {
        self.map.take(self.index)
    }

    pub fn get(&self) -> &V {
        &self.map.entries[self.index].1
    }

    pub fn get_mut(&mut self) -> &mut V {
        &mut self.map.entries[self.index].1
    }

    pub fn insert(self, value: V) -> V {
        std::mem::replace(&mut self.map.entries[self.index].1, value)
    }
}

pub struct VacantEntry<'gc, 'a, V> {
    map: &'a mut PropertyMap<'gc, V>,
    key: AvmString<'gc>,
}

impl<V> VacantEntry<'_, '_, V> {
    pub fn insert(self, value: V) {
        if self.key.key_hash() == resolve_hash() {
            RESOLVE_DEFINED.store(true, Ordering::Relaxed);
            enter_frame_may_appear();
        }
        if self.key.key_hash() == ENTER_FRAME_HASH {
            enter_frame_may_appear();
        }
        self.map.push(self.key, value);
    }
}

/// RuffleVita: a property name to look up, with its case-insensitive hash.
/// `AvmString`s (nearly every lookup) memoize the hash, which is otherwise
/// recomputed on every property access and for every object on the
/// prototype chain.
/// RuffleVita: whether any object ever got a property named `__resolve`. Very
/// few movies have one, and every read of a missing property looks for it.
static RESOLVE_DEFINED: AtomicBool = AtomicBool::new(false);

pub fn is_resolve_defined() -> bool {
    RESOLVE_DEFINED.load(Ordering::Relaxed)
}

const PROTO_HASH: u64 = hash_ascii(b"__proto__") | 1;
const ENTER_FRAME_HASH: u64 = hash_ascii(b"onenterframe") | 1;

/// RuffleVita: goes up whenever an object might have got an `onEnterFrame`: a
/// property (or a child) of that name appeared somewhere, or an object that was
/// in use got another prototype. A clip that had none before still has none
/// while this stays the same, and needn't be asked in each frame.
static ENTER_FRAMES: AtomicU32 = AtomicU32::new(1);

pub fn enter_frame_generation() -> u32 {
    ENTER_FRAMES.load(Ordering::Relaxed)
}

pub fn is_enter_frame(name: AvmString<'_>) -> bool {
    name.key_hash() == ENTER_FRAME_HASH
}

pub fn enter_frame_may_appear() {
    // (0 stands for "not known".)
    if ENTER_FRAMES.fetch_add(1, Ordering::Relaxed) == u32::MAX {
        ENTER_FRAMES.store(1, Ordering::Relaxed);
    }
}

#[inline]
fn resolve_hash() -> u64 {
    const HASH: u64 = hash_ascii(b"__resolve") | 1;
    HASH
}

pub trait PropertyKey {
    fn key_str(&self) -> &WStr;
    fn key_hash(&self) -> u64;

    #[inline]
    fn is_same(&self, name: &AvmString<'_>) -> bool {
        name == self.key_str()
    }

    #[inline]
    fn is_same_ignore_case(&self, name: &AvmString<'_>) -> bool {
        name.eq_ignore_case(self.key_str())
    }
}

impl PropertyKey for AvmString<'_> {
    #[inline]
    fn key_str(&self) -> &WStr {
        self.as_wstr()
    }

    #[inline]
    fn key_hash(&self) -> u64 {
        self.cached_hash(swf_hash_string_ignore_case)
    }

    #[inline]
    fn is_same(&self, name: &AvmString<'_>) -> bool {
        // Mostly the very same string, or both are interned.
        std::ptr::eq(self.key_str(), name.key_str()) || self.key_str() == name.key_str()
    }

    #[inline]
    fn is_same_ignore_case(&self, name: &AvmString<'_>) -> bool {
        self.is_same(name) || name.eq_ignore_case(self.key_str())
    }
}

impl<T: PropertyKey + ?Sized> PropertyKey for &T {
    #[inline]
    fn key_str(&self) -> &WStr {
        (**self).key_str()
    }

    #[inline]
    fn key_hash(&self) -> u64 {
        (**self).key_hash()
    }

    #[inline]
    fn is_same(&self, name: &AvmString<'_>) -> bool {
        (**self).is_same(name)
    }

    #[inline]
    fn is_same_ignore_case(&self, name: &AvmString<'_>) -> bool {
        (**self).is_same_ignore_case(name)
    }
}

impl PropertyKey for WStr {
    #[inline]
    fn key_str(&self) -> &WStr {
        self
    }

    #[inline]
    fn key_hash(&self) -> u64 {
        swf_hash_string_ignore_case(self) | 1
    }
}

impl PropertyKey for WString {
    #[inline]
    fn key_str(&self) -> &WStr {
        self.as_wstr()
    }

    #[inline]
    fn key_hash(&self) -> u64 {
        swf_hash_string_ignore_case(self) | 1
    }
}

const HASH_FACTOR: u64 = 0x517c_c1b7_2722_0a95;

/// `swf_hash_string_ignore_case` of a lower-case ASCII name.
const fn hash_ascii(name: &[u8]) -> u64 {
    let (mut hash, mut i) = (0u64, 0);
    while i < name.len() {
        hash = (hash.rotate_left(5) ^ name[i] as u64).wrapping_mul(HASH_FACTOR);
        i += 1;
    }
    hash
}

/// RuffleVita: the name folded into one `u64` with a multiply per code unit,
/// case-insensitive, and the same for the 8-bit and 16-bit representations of
/// a string. Callers set the low bit (see `AvmString::cached_hash`).
#[inline]
fn swf_hash_string_ignore_case(s: &WStr) -> u64 {
    #[inline(always)]
    fn fold(hash: u64, unit: u16) -> u64 {
        let lower = if unit < 0x80 {
            u16::from((unit as u8).to_ascii_lowercase())
        } else {
            string_utils::swf_to_lowercase(unit)
        };
        (hash.rotate_left(5) ^ u64::from(lower)).wrapping_mul(HASH_FACTOR)
    }
    match s.units() {
        Units::Bytes(units) => units.iter().fold(0, |h, &u| fold(h, u16::from(u))),
        Units::Wide(units) => units.iter().fold(0, |h, &u| fold(h, u)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_hash_is_the_names() {
        assert_eq!(WStr::from_units(b"__Resolve").key_hash(), resolve_hash());
    }
}
