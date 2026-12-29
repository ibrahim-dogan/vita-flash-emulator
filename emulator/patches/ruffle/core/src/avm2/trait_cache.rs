//! RuffleVita: remembers what names mean on objects of unknown type.
//!
//! `list[i].x` looks `x` up in the traits of whatever `list[i]` is, by hash
//! and namespaces, on every read. The same op mostly meets the same few
//! classes, so what it found is kept here.

use crate::avm2::property::Property;
use std::cell::Cell;

const ENTRIES: usize = 128;

#[derive(Clone, Copy)]
struct Entry {
    /// The addresses of the traits and of the op's multiname; 0 if unused.
    traits: usize,
    name: usize,
    found: Option<Property>,
}

const UNUSED: Entry = Entry { traits: 0, name: 0, found: None };

/// The addresses stay valid as long as nothing is collected, which can't
/// happen while the player runs code: `clear` has to be called before that
/// starts again.
pub struct TraitCache(Box<[Cell<Entry>]>);

impl TraitCache {
    pub fn new() -> Self {
        Self(vec![Cell::new(UNUSED); ENTRIES].into())
    }

    pub fn clear(&self) {
        for entry in &self.0 {
            entry.set(UNUSED);
        }
    }

    /// What `look_up` returns for the traits and the name at these addresses.
    #[inline(always)]
    pub fn get(&self, traits: usize, name: usize, look_up: impl FnOnce() -> Option<Property>) -> Option<Property> {
        let hash = (traits ^ name.rotate_left(13)).wrapping_mul(0x9e37_79b1) as u32;
        let slot = &self.0[(hash >> 25) as usize % ENTRIES];
        let entry = slot.get();
        if entry.traits == traits && entry.name == name {
            return entry.found;
        }
        let found = look_up();
        slot.set(Entry { traits, name, found });
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_until_cleared() {
        let cache = TraitCache::new();
        let slot = Some(Property::Slot { slot_id: 7 });
        assert_eq!(cache.get(16, 32, || slot), slot);
        assert_eq!(cache.get(16, 32, || None), slot);
        assert_eq!(cache.get(16, 40, || None), None);
        assert_eq!(cache.get(24, 32, || None), None);
        cache.clear();
        assert_eq!(cache.get(16, 32, || None), None);
    }
}
