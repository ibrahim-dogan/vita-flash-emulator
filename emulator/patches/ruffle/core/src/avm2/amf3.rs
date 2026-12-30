//! RuffleVita: a reader for AMF3 objects whose class reads itself from the
//! stream (`flash.utils.IExternalizable`). `flash-lso` parses a whole object
//! before anything is made of it, and can't call the game's `readExternal` in
//! between, so it gives up on them (Interactive Buddy 2 keeps its game data in
//! such objects). This one is only asked then.

use crate::avm2::bytearray::ByteArrayStorage;
use crate::avm2::function::FunctionArgs;
use crate::avm2::object::{
    ArrayObject, ByteArrayObject, ClassObject, Object, TObject, VectorObject,
};
use crate::avm2::vector::VectorStorage;
use crate::avm2::{Activation, ArrayStorage, Error, Value};
use crate::string::AvmString;
use gc_arena::Collect;

/// What later parts of a stream can refer to. `readObject` called from within
/// a `readExternal` goes on with the same tables.
#[derive(Collect)]
#[collect(no_drop)]
pub struct Tables<'gc> {
    source: Object<'gc>,
    strings: Vec<AvmString<'gc>>,
    objects: Vec<Value<'gc>>,
    traits: Vec<Traits<'gc>>,
}

#[derive(Clone, Collect)]
#[collect(no_drop)]
struct Traits<'gc> {
    alias: AvmString<'gc>,
    external: bool,
    dynamic: bool,
    names: Vec<AvmString<'gc>>,
}

fn invalid<'gc>() -> Error<'gc> {
    "Error: Invalid object".into()
}

/// Whether an object is being read from `source` right now.
pub fn is_reading<'gc>(activation: &mut Activation<'_, 'gc>, source: Object<'gc>) -> bool {
    activation.avm2().amf3_tables.last().is_some_and(|t| t.source == source)
}

/// Reads an object at the position of the ByteArray `source`, and puts the
/// position after it.
pub fn read_object<'gc>(
    activation: &mut Activation<'_, 'gc>,
    source: Object<'gc>,
) -> Result<Value<'gc>, Error<'gc>> {
    if is_reading(activation, source) {
        return Reader { source }.value(activation);
    }
    activation.avm2().amf3_tables.push(Tables {
        source,
        strings: vec![],
        objects: vec![],
        traits: vec![],
    });
    let result = Reader { source }.value(activation);
    activation.avm2().amf3_tables.pop();
    result
}

struct Reader<'gc> {
    source: Object<'gc>,
}

impl<'gc> Reader<'gc> {
    fn bytes<T>(&self, len: usize, take: impl FnOnce(&[u8]) -> T) -> Result<T, Error<'gc>> {
        let bytes = self.source.as_bytearray().ok_or_else(invalid)?;
        bytes.read_bytes(len).map(take).map_err(|_| invalid())
    }

    fn u8(&self) -> Result<u8, Error<'gc>> {
        self.bytes(1, |b| b[0])
    }

    fn f64(&self) -> Result<f64, Error<'gc>> {
        self.bytes(8, |b| f64::from_be_bytes(b.try_into().expect("eight bytes")))
    }

    fn u32(&self) -> Result<u32, Error<'gc>> {
        self.bytes(4, |b| u32::from_be_bytes(b.try_into().expect("four bytes")))
    }

    fn u29(&self) -> Result<u32, Error<'gc>> {
        let mut value = 0;
        for _ in 0..3 {
            let byte = u32::from(self.u8()?);
            value = value << 7 | byte & 0x7f;
            if byte < 0x80 {
                return Ok(value);
            }
        }
        Ok(value << 8 | u32::from(self.u8()?))
    }

    fn tables<'a>(&self, activation: &'a mut Activation<'_, 'gc>) -> &'a mut Tables<'gc> {
        activation.avm2().amf3_tables.last_mut().expect("read_object pushed them")
    }

    fn string(&self, activation: &mut Activation<'_, 'gc>) -> Result<AvmString<'gc>, Error<'gc>> {
        let len = self.u29()?;
        if len & 1 == 0 {
            let strings = &self.tables(activation).strings;
            return strings.get(len as usize >> 1).copied().ok_or_else(invalid);
        }
        let text = self.bytes(len as usize >> 1, |b| String::from_utf8_lossy(b).into_owned())?;
        let string = AvmString::new_utf8(activation.gc(), &text);
        if !text.is_empty() {
            self.tables(activation).strings.push(string);
        }
        Ok(string)
    }

    /// The length of something that later parts can refer to, or what this
    /// refers to.
    fn length(
        &self,
        activation: &mut Activation<'_, 'gc>,
    ) -> Result<Result<usize, Value<'gc>>, Error<'gc>> {
        let len = self.u29()? as usize;
        if len & 1 != 0 {
            return Ok(Ok(len >> 1));
        }
        let object = self.tables(activation).objects.get(len >> 1).copied();
        object.map(Err).ok_or_else(invalid)
    }

    fn add(&self, activation: &mut Activation<'_, 'gc>, value: Value<'gc>) -> usize {
        let objects = &mut self.tables(activation).objects;
        objects.push(value);
        objects.len() - 1
    }

    fn class(activation: &mut Activation<'_, 'gc>, alias: AvmString<'gc>) -> ClassObject<'gc> {
        let class = activation.avm2().get_class_by_alias(alias);
        class.unwrap_or_else(|| activation.avm2().classes().object)
    }

    fn value(&self, activation: &mut Activation<'_, 'gc>) -> Result<Value<'gc>, Error<'gc>> {
        Ok(match self.u8()? {
            0 => Value::Undefined,
            1 => Value::Null,
            2 => false.into(),
            3 => true.into(),
            // 29 bits with a sign.
            4 => (((self.u29()? << 3) as i32) >> 3).into(),
            5 => self.f64()?.into(),
            6 => self.string(activation)?.into(),
            7 | 11 => {
                let len = match self.length(activation)? {
                    Ok(len) => len,
                    Err(known) => return Ok(known),
                };
                let text = self.bytes(len, |b| String::from_utf8_lossy(b).into_owned())?;
                let text = AvmString::new_utf8(activation.gc(), &text);
                let class = activation.avm2().classes().xml;
                let xml = class.construct(activation, &[text.into()])?;
                self.add(activation, xml);
                xml
            }
            8 => {
                if let Err(known) = self.length(activation)? {
                    return Ok(known);
                }
                let time = self.f64()?;
                let class = activation.avm2().classes().date;
                let date = class.construct(activation, &[time.into()])?;
                self.add(activation, date);
                date
            }
            9 => self.array(activation)?,
            10 => self.object(activation)?,
            12 => {
                let len = match self.length(activation)? {
                    Ok(len) => len,
                    Err(known) => return Ok(known),
                };
                let bytes = self.bytes(len, |b| b.to_vec())?;
                let storage = ByteArrayStorage::from_vec(activation.context, bytes);
                let bytes = ByteArrayObject::from_storage(activation, storage).into();
                self.add(activation, bytes);
                bytes
            }
            kind @ 13..=16 => self.vector(activation, kind)?,
            17 => self.dictionary(activation)?,
            _ => return Err(invalid()),
        })
    }

    fn array(&self, activation: &mut Activation<'_, 'gc>) -> Result<Value<'gc>, Error<'gc>> {
        let len = match self.length(activation)? {
            Ok(len) => len,
            Err(known) => return Ok(known),
        };
        let array = ArrayObject::from_storage(activation, ArrayStorage::new(0));
        self.add(activation, array.into());
        let mut named = vec![];
        loop {
            let name = self.string(activation)?;
            if name.is_empty() {
                break;
            }
            named.push((name, self.value(activation)?));
        }
        let mut values = vec![];
        for _ in 0..len {
            values.push(Some(self.value(activation)?));
        }
        array.storage_mut(activation.gc()).replace_dense_storage(values);
        for (name, value) in named {
            if let Some(index) = ArrayObject::as_array_index(&name) {
                array.set_element(activation.gc(), index, value);
            } else {
                array.set_dynamic_property(name, value, activation.gc());
            }
        }
        Ok(array.into())
    }

    fn traits(
        &self,
        activation: &mut Activation<'_, 'gc>,
        flags: usize,
    ) -> Result<Traits<'gc>, Error<'gc>> {
        // (`flags` are without the lowest bit, which says that it's no reference.)
        if flags & 1 == 0 {
            let traits = &self.tables(activation).traits;
            return traits.get(flags >> 1).cloned().ok_or_else(invalid);
        }
        let alias = self.string(activation)?;
        let external = flags & 2 != 0;
        let mut names = vec![];
        if !external {
            for _ in 0..flags >> 3 {
                names.push(self.string(activation)?);
            }
        }
        let traits = Traits { alias, external, dynamic: !external && flags & 4 != 0, names };
        self.tables(activation).traits.push(traits.clone());
        Ok(traits)
    }

    fn object(&self, activation: &mut Activation<'_, 'gc>) -> Result<Value<'gc>, Error<'gc>> {
        let flags = match self.length(activation)? {
            Ok(flags) => flags,
            Err(known) => return Ok(known),
        };
        let traits = self.traits(activation, flags)?;
        let object = Self::class(activation, traits.alias).construct(activation, &[])?;
        self.add(activation, object);
        if traits.external {
            // Without the class nobody knows where the object ends.
            let name = AvmString::new_utf8(activation.gc(), "readExternal");
            if activation.avm2().get_class_by_alias(traits.alias).is_none() {
                tracing::warn!("AMF3: no class is registered as {}", traits.alias);
                return Err(invalid());
            }
            let args = [self.source.into()];
            object.call_public_property(name, FunctionArgs::from_slice(&args), activation)?;
            return Ok(object);
        }
        for name in traits.names {
            let value = self.value(activation)?;
            Self::set(activation, object, name, value);
        }
        while traits.dynamic {
            let name = self.string(activation)?;
            if name.is_empty() {
                break;
            }
            let value = self.value(activation)?;
            Self::set(activation, object, name, value);
        }
        Ok(object)
    }

    /// Flash goes on with the other properties when one can't be set.
    fn set(
        activation: &mut Activation<'_, 'gc>,
        object: Value<'gc>,
        name: AvmString<'gc>,
        value: Value<'gc>,
    ) {
        if let Err(e) = object.set_public_property(name, value, activation) {
            tracing::warn!("Ignoring error deserializing AMF property for field {name:?}: {e:?}");
        }
    }

    fn vector(
        &self,
        activation: &mut Activation<'_, 'gc>,
        kind: u8,
    ) -> Result<Value<'gc>, Error<'gc>> {
        let len = match self.length(activation)? {
            Ok(len) => len,
            Err(known) => return Ok(known),
        };
        let fixed = self.u8()? != 0;
        let defs = activation.avm2().class_defs();
        let class = match kind {
            13 => defs.int,
            14 => defs.uint,
            15 => defs.number,
            _ => {
                let alias = self.string(activation)?;
                Self::class(activation, alias).inner_class_definition()
            }
        };
        let vector = VectorObject::from_vector(VectorStorage::new(0, fixed, Some(class)), activation);
        self.add(activation, vector.into());
        let mut values = vec![];
        for _ in 0..len {
            values.push(match kind {
                13 => (self.u32()? as i32).into(),
                14 => self.u32()?.into(),
                15 => self.f64()?.into(),
                _ => match self.value(activation)? {
                    // There's no Vector.<void>.
                    Value::Undefined => Value::Null,
                    value => value,
                },
            });
        }
        vector.storage_mut(activation.gc()).replace_storage(values);
        Ok(vector.into())
    }

    fn dictionary(&self, activation: &mut Activation<'_, 'gc>) -> Result<Value<'gc>, Error<'gc>> {
        let len = match self.length(activation)? {
            Ok(len) => len,
            Err(known) => return Ok(known),
        };
        let weak = self.u8()? != 0;
        let class = activation.avm2().classes().dictionary;
        let value = class.construct(activation, &[weak.into()])?;
        self.add(activation, value);
        let object = value.as_object().ok_or_else(invalid)?;
        let dictionary = object.as_dictionary_object().ok_or_else(invalid)?;
        for _ in 0..len {
            let key = self.value(activation)?;
            let value = self.value(activation)?;
            if let Value::Object(key) = key {
                dictionary.set_property_by_object(key, value, activation.gc());
            } else {
                let key = key.coerce_to_string(activation)?;
                dictionary.set_dynamic_property(key, value, activation.gc());
            }
        }
        Ok(value)
    }
}
