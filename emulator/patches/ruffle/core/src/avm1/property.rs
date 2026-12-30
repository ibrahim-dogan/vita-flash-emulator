//! User-defined properties

use crate::avm1::{Object, Value};
use bitflags::bitflags;
use core::fmt;
use gc_arena::Collect;

bitflags! {
    /// Attributes of properties in the AVM runtime.
    /// The values are significant and should match the order used by `object::as_set_prop_flags`.
    #[derive(Clone, Copy, Debug)]
    pub struct Attribute: u16 {
        const DONT_ENUM     = 1 << 0;
        const DONT_DELETE   = 1 << 1;
        const READ_ONLY     = 1 << 2;

        const VERSION_MASK  = 0x1FFF << 3;
        const VERSION_5     = 0b0000_0000_0000_0000;
        const VERSION_6     = 0b0000_0000_1000_0000;
        const VERSION_7     = 0b0000_0101_0000_0000;
        const VERSION_8     = 0b0001_0000_0000_0000;
        const VERSION_9     = 0b0010_0000_0000_0000;
        const VERSION_10    = 0b0100_0000_0000_0000;
    }
}

/// To check if a property is available in a specific SWF version, mask the property attributes
/// against the entry in this array. If the result is non-zero, the property should be hidden.
const VERSION_MASKS: [u16; 10] = [
    // SWFv4 and earlier: always hide
    // Shouldn't really be used because SWFv4 did not have much AS support.
    0b0111_1111_1111_1000,
    0b0111_1111_1111_1000,
    0b0111_1111_1111_1000,
    0b0111_1111_1111_1000,
    0b0111_1111_1111_1000,
    // SWFv5 and above
    0b0111_0100_1000_0000, // v5
    0b0111_0101_0000_0000, // v6
    0b0111_0000_0000_0000, // v7
    0b0110_0000_0000_0000, // v8
    0b0100_0000_0000_0000, // v9
];

#[derive(Clone, Collect)]
#[collect(no_drop)]
pub struct Property<'gc> {
    data: Value<'gc>,
    /// RuffleVita: in a box, as few properties have them and some games keep
    /// hundreds of thousands of properties.
    accessors: Option<Box<Accessors<'gc>>>,
    #[collect(require_static)]
    attributes: Attribute,
    /// RuffleVita: this is the `prototype` of a function that nobody has read
    /// yet, and `data` is what the prototype object will inherit from.
    unmade_prototype: bool,
}

#[derive(Clone, Collect)]
#[collect(no_drop)]
struct Accessors<'gc> {
    getter: Object<'gc>,
    setter: Option<Object<'gc>>,
}

#[cfg(target_arch = "arm")]
const _: () = assert!(std::mem::size_of::<Property<'static>>() == 24);

impl<'gc> Property<'gc> {
    pub fn new_stored(data: Value<'gc>, attributes: Attribute) -> Self {
        Self {
            data,
            accessors: None,
            attributes,
            unmade_prototype: false,
        }
    }

    pub fn new_virtual(
        getter: Object<'gc>,
        setter: Option<Object<'gc>>,
        attributes: Attribute,
    ) -> Self {
        Self {
            data: Value::Undefined,
            accessors: Some(Box::new(Accessors { getter, setter })),
            attributes,
            unmade_prototype: false,
        }
    }

    pub fn data(&self) -> Value<'gc> {
        debug_assert!(!self.unmade_prototype);
        self.data
    }

    /// The `prototype` of a new function, see `Object::make_prototype`.
    pub fn new_unmade_prototype(parent: Object<'gc>) -> Self {
        Self {
            unmade_prototype: true,
            ..Self::new_stored(parent.into(), Attribute::empty())
        }
    }

    #[inline]
    pub fn is_unmade_prototype(&self) -> bool {
        self.unmade_prototype
    }

    /// Puts the prototype object in place, and returns what it inherits from.
    pub fn prototype_made(&mut self, prototype: Object<'gc>) -> Value<'gc> {
        self.unmade_prototype = false;
        std::mem::replace(&mut self.data, prototype.into())
    }

    pub fn getter(&self) -> Option<Object<'gc>> {
        self.accessors.as_ref().map(|accessors| accessors.getter)
    }

    pub fn setter(&self) -> Option<Object<'gc>> {
        self.accessors.as_ref().and_then(|accessors| accessors.setter)
    }

    /// Store data on this property, ignoring virtual setters.
    ///
    /// Read-only properties are not affected.
    pub fn set_data(&mut self, data: Value<'gc>) {
        if self.is_overwritable() {
            self.data = data;
            self.unmade_prototype = false;
            // Overwriting a property also clears SWF version requirements.
            self.attributes.remove(Attribute::VERSION_MASK);
        }
    }

    /// Make this property virtual by attaching a getter/setter to it.
    pub fn set_virtual(&mut self, getter: Object<'gc>, setter: Option<Object<'gc>>) {
        self.accessors = Some(Box::new(Accessors { getter, setter }));
    }

    /// List this property's attributes.
    pub fn attributes(&self) -> Attribute {
        self.attributes
    }

    /// Re-define this property's attributes.
    pub fn set_attributes(&mut self, attributes: Attribute) {
        self.attributes = attributes;
    }

    pub fn is_enumerable(&self) -> bool {
        !self.attributes.contains(Attribute::DONT_ENUM)
    }

    pub fn can_delete(&self) -> bool {
        !self.attributes.contains(Attribute::DONT_DELETE)
    }

    pub fn is_overwritable(&self) -> bool {
        !self.attributes.contains(Attribute::READ_ONLY)
    }

    pub fn is_virtual(&self) -> bool {
        self.accessors.is_some()
    }

    /// Checks if this property is accessible in the given SWF version.
    /// If `false`, the property should be returned as `undefined`.
    pub fn allow_swf_version(&self, swf_version: u8) -> bool {
        let mask = VERSION_MASKS
            .get(usize::from(swf_version))
            .copied()
            .unwrap_or_default();
        (self.attributes.bits() & mask) == 0
    }
}

impl fmt::Debug for Property<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Property")
            .field("data", &self.data)
            .field("getter", &self.getter())
            .field("setter", &self.setter())
            .field("attributes", &self.attributes)
            .finish()
    }
}
