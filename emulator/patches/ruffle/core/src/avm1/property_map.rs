//! The map of property names to values used by the ActionScript VM.
//! This allows for dynamically choosing case-sensitivity at runtime,
//! because SWFv6 and below is case-insensitive. This also maintains
//! the insertion order of properties, which is necessary for accurate
//! enumeration order.

use crate::string::{utils as string_utils, AvmString, Units, WStr, WString};
use gc_arena::collect::Trace;
use gc_arena::Collect;
use indexmap::{Equivalent, IndexMap};
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

type NameMap<K, V> = IndexMap<K, V, BuildHasherDefault<NameHasher>>;

/// RuffleVita: passes on the hash that a name already has (`key_hash`), with
/// its upper half mixed in, as 32-bit CPUs only use the lower one.
#[derive(Default)]
struct NameHasher(u64);

impl Hasher for NameHasher {
    fn write(&mut self, _: &[u8]) {
        unreachable!("names write their hash only");
    }

    #[inline]
    fn write_u64(&mut self, hash: u64) {
        self.0 = hash ^ (hash >> 32);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

/// A map from property names to values.
///
/// RuffleVita: with a filter of the names in it. Most searches go through an
/// object and its prototypes and find nothing in nearly all of them.
#[derive(Clone, Debug)]
pub struct PropertyMap<'gc, V>(NameMap<PropertyName<'gc>, V>, NameFilter);

impl<V> Default for PropertyMap<'_, V> {
    fn default() -> Self {
        Self(NameMap::default(), NameFilter::default())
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
        self.0.reserve_exact(more);
    }

    pub fn contains_key<T: PropertyKey>(&self, key: T, case_sensitive: bool) -> bool {
        if !self.1.may_have(key.key_hash()) {
            return false;
        }
        if case_sensitive {
            self.0.contains_key(&CaseSensitive::new(&key))
        } else {
            self.0.contains_key(&CaseInsensitive::new(&key))
        }
    }

    /// RuffleVita: whether one of `names`, in any case, is in here.
    pub fn contains_any(&self, names: &[AvmString<'gc>], filter: NameFilter) -> bool {
        // (The names' hashes are known.)
        self.1.meets(filter) && names.iter().any(|&name| self.contains_key(name, false))
    }

    pub fn entry<'a>(&'a mut self, key: AvmString<'gc>, case_sensitive: bool) -> Entry<'gc, 'a, V> {
        // (Something is written if it's there.)
        if key.key_hash() == PROTO_HASH && !self.0.is_empty() {
            enter_frame_may_appear();
        }
        if case_sensitive {
            match self.0.get_index_of(&CaseSensitive::new(&key)) {
                Some(index) => Entry::Occupied(OccupiedEntry {
                    map: &mut self.0,
                    index,
                }),
                None => Entry::Vacant(VacantEntry {
                    map: &mut self.0,
                    filter: &mut self.1,
                    key,
                }),
            }
        } else {
            match self.0.get_index_of(&CaseInsensitive::new(&key)) {
                Some(index) => Entry::Occupied(OccupiedEntry {
                    map: &mut self.0,
                    index,
                }),
                None => Entry::Vacant(VacantEntry {
                    map: &mut self.0,
                    filter: &mut self.1,
                    key,
                }),
            }
        }
    }

    /// Gets the value for the specified property.
    pub fn get<T: PropertyKey>(&self, key: T, case_sensitive: bool) -> Option<&V> {
        crate::rv_deep_zone!(Avm1PropMap);
        if !self.1.may_have(key.key_hash()) {
            return None;
        }
        if case_sensitive {
            self.0.get(&CaseSensitive::new(&key))
        } else {
            self.0.get(&CaseInsensitive::new(&key))
        }
    }

    /// Gets a mutable reference to the value for the specified property.
    /// RuffleVita: `get` for a name that mostly is the first one in the map.
    pub fn get_likely_first(&self, key: AvmString<'gc>, case_sensitive: bool) -> Option<&V> {
        if let Some((name, value)) = self.0.get_index(0) {
            if std::ptr::eq(name.0.as_wstr(), key.as_wstr()) {
                return Some(value);
            }
        }
        self.get(key, case_sensitive)
    }

    pub fn get_mut<T: PropertyKey>(&mut self, key: T, case_sensitive: bool) -> Option<&mut V> {
        if key.key_hash() == PROTO_HASH {
            enter_frame_may_appear();
        }
        if !self.1.may_have(key.key_hash()) {
            return None;
        }
        if case_sensitive {
            self.0.get_mut(&CaseSensitive::new(&key))
        } else {
            self.0.get_mut(&CaseInsensitive::new(&key))
        }
    }

    /// Gets a value by index, based on insertion order.
    pub fn get_index(&self, index: usize) -> Option<&V> {
        self.0.get_index(index).map(|(_, v)| v)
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
        self.0.iter().rev().map(|(k, v)| (k.0, v))
    }

    /// Returns the key-value tuples in Flash's iteration order (most recently added first).
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (AvmString<'gc>, &mut V)> {
        self.0.iter_mut().rev().map(|(k, v)| (k.0, v))
    }

    pub fn remove<T: PropertyKey>(&mut self, key: T, case_sensitive: bool) -> Option<V> {
        // Note that we must use shift_remove to maintain order in case this object is enumerated.
        if case_sensitive {
            self.0.shift_remove(&CaseSensitive::new(&key))
        } else {
            self.0.shift_remove(&CaseInsensitive::new(&key))
        }
    }
}

unsafe impl<'gc, V: Collect<'gc>> Collect<'gc> for PropertyMap<'gc, V> {
    fn trace<C: Trace<'gc>>(&self, cc: &mut C) {
        for (key, value) in &self.0 {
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
    map: &'a mut NameMap<PropertyName<'gc>, V>,
    index: usize,
}

impl<'gc, V> OccupiedEntry<'gc, '_, V> {
    pub fn remove_entry(&mut self) -> (AvmString<'gc>, V) {
        let (k, v) = self.map.shift_remove_index(self.index).unwrap();
        (k.0, v)
    }

    pub fn get(&self) -> &V {
        self.map.get_index(self.index).unwrap().1
    }

    pub fn get_mut(&mut self) -> &mut V {
        self.map.get_index_mut(self.index).unwrap().1
    }

    pub fn insert(self, value: V) -> V {
        std::mem::replace(self.map.get_index_mut(self.index).unwrap().1, value)
    }
}

pub struct VacantEntry<'gc, 'a, V> {
    map: &'a mut NameMap<PropertyName<'gc>, V>,
    filter: &'a mut NameFilter,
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
        self.filter.add(self.key.key_hash());
        self.map.insert(PropertyName(self.key), value);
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

/// Wraps a str-like type, causing the hash map to use a case insensitive hash and equality.
struct CaseInsensitive<'a, T> {
    key: &'a T,
    hash: u64,
}

impl<'a, T: PropertyKey> CaseInsensitive<'a, T> {
    #[inline]
    fn new(key: &'a T) -> Self {
        Self { key, hash: key.key_hash() }
    }
}

impl<T> Hash for CaseInsensitive<'_, T> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

impl<'gc, T: PropertyKey> Equivalent<PropertyName<'gc>> for CaseInsensitive<'_, T> {
    #[inline]
    fn equivalent(&self, key: &PropertyName<'gc>) -> bool {
        self.key.is_same_ignore_case(&key.0)
    }
}

/// Wraps an str-like type, causing the property map to use a case insensitive hash lookup,
/// but case sensitive equality.
struct CaseSensitive<'a, T> {
    key: &'a T,
    hash: u64,
}

impl<'a, T: PropertyKey> CaseSensitive<'a, T> {
    #[inline]
    fn new(key: &'a T) -> Self {
        Self { key, hash: key.key_hash() }
    }
}

impl<T> Hash for CaseSensitive<'_, T> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

impl<'gc, T: PropertyKey> Equivalent<PropertyName<'gc>> for CaseSensitive<'_, T> {
    #[inline]
    fn equivalent(&self, key: &PropertyName<'gc>) -> bool {
        self.key.is_same(&key.0)
    }
}

/// The property keys stored in the property map.
/// This uses a case insensitive hash to ensure that properties can be found in
/// SWFv6, which is case insensitive. The equality check is handled by the `Equivalent`
/// impls above, which allow it to be either case-sensitive or insensitive.
/// Note that the property of if key1 == key2 -> hash(key1) == hash(key2) still holds.
#[derive(Debug, Clone, PartialEq, Eq, Collect)]
#[collect(no_drop)]
struct PropertyName<'gc>(AvmString<'gc>);

impl Hash for PropertyName<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.0.key_hash());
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
