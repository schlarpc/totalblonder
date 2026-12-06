//! Every key a `Deserialize` type accepts, by walking the type with a deserializer that
//! answers every struct with all of its fields and every list with one element. Used to
//! check that the example configuration lists every key
//! (`config::tests::the_example_lists_every_key_with_its_default`) and the OpenAPI document's
//! `Lineup` schema, and by the control API to place a key it adds where the schema has it
//! ([`ordered_keys`]).
//!
//! Paths are dotted; an element of a list adds `[]` (`carrier[].program[].audio[].kbps`).

use std::cell::RefCell;
use std::collections::BTreeMap;
#[cfg(test)]
use std::collections::BTreeSet;

use serde::Deserializer;
use serde::de::{self, DeserializeSeed, IntoDeserializer, MapAccess, SeqAccess, Visitor};

type Error = de::value::Error;

/// The struct name `serde_spanned` gives `Spanned<T>`: walked as `T`.
const SPANNED: &str = "$__serde_spanned_private_Spanned";

/// Every key path `T` accepts.
#[cfg(test)]
pub fn keys<T: serde::de::DeserializeOwned>() -> BTreeSet<String> {
    // (a list's element is not a key: `typed_keys` has it, for the element's type)
    typed_keys::<T>()
        .into_keys()
        .filter(|k| !k.ends_with("[]"))
        .collect()
}

/// Every key path `T` accepts, with its value's JSON type: `boolean`, `integer`, `number`,
/// `string`, `array`, `object`, or `any` (an untagged enum); and each list's element, as
/// `key[]`.
#[cfg(test)]
pub fn typed_keys<T: serde::de::DeserializeOwned>() -> BTreeMap<String, &'static str> {
    walk::<T>().types.into_inner()
}

/// Every key path `T` accepts, in the order its types declare them (a struct's fields in
/// their order, each followed by what is under it); each list's element as `key[]`.
pub fn ordered_keys<T: serde::de::DeserializeOwned>() -> Vec<String> {
    walk::<T>().order.into_inner()
}

fn walk<T: serde::de::DeserializeOwned>() -> Out {
    let out = Out::default();
    // (the walk answers every field, so it fails only for a type the file schema does not
    // have: what it found until then is kept)
    let _ = T::deserialize(Rec {
        path: String::new(),
        out: &out,
    });
    out
}

/// What a walk finds.
#[derive(Default)]
struct Out {
    types: RefCell<BTreeMap<String, &'static str>>,
    order: RefCell<Vec<String>>,
}

impl Out {
    fn set(&self, path: &str, t: &'static str, replace: bool) {
        let mut types = self.types.borrow_mut();
        if replace || !types.contains_key(path) {
            types.insert(path.to_owned(), t);
        }
        let mut order = self.order.borrow_mut();
        if !order.iter().any(|k| k == path) {
            order.push(path.to_owned());
        }
    }
}

struct Rec<'a> {
    path: String,
    out: &'a Out,
}

impl Rec<'_> {
    /// Records this path's type.
    fn ty(&self, t: &'static str) {
        if !self.path.is_empty() {
            self.out.set(&self.path, t, true);
        }
    }

    fn at(&self, key: &str) -> String {
        if self.path.is_empty() {
            key.to_owned()
        } else {
            format!("{}.{key}", self.path)
        }
    }
    /// A string that parses as the field's type: addresses by their key's name.
    fn text(&self) -> &'static str {
        let last = self.path.rsplit('.').next().unwrap_or("");
        match last {
            "bind" => "0.0.0.0:1",
            "address" | "sender" => "0.0.0.0",
            "url" | "logs_url" | "metrics_url" => "http://0.0.0.0/",
            _ => "x",
        }
    }
}

macro_rules! leaf {
    ($($f:ident => $v:ident($($x:expr)?): $t:literal),* $(,)?) => {
        $(fn $f<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
            self.ty($t);
            v.$v($($x)?)
        })*
    };
}

impl<'de> Deserializer<'de> for Rec<'_> {
    type Error = Error;

    leaf! {
        deserialize_bool => visit_bool(false): "boolean",
        deserialize_i8 => visit_i8(0): "integer",
        deserialize_i16 => visit_i16(0): "integer",
        deserialize_i32 => visit_i32(0): "integer",
        deserialize_i64 => visit_i64(0): "integer",
        deserialize_u8 => visit_u8(0): "integer",
        deserialize_u16 => visit_u16(0): "integer",
        deserialize_u32 => visit_u32(0): "integer",
        deserialize_u64 => visit_u64(0): "integer",
        deserialize_f32 => visit_f32(0.0): "number",
        deserialize_f64 => visit_f64(0.0): "number",
        deserialize_char => visit_char('x'): "string",
        deserialize_bytes => visit_bytes(b""): "string",
        deserialize_byte_buf => visit_bytes(b""): "string",
        deserialize_unit => visit_unit(): "any",
        deserialize_ignored_any => visit_unit(): "any",
        // untagged enums: the first variant that takes a number (`dialnorm = 24`)
        deserialize_any => visit_u64(0): "any",
    }

    fn deserialize_str<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        self.ty("string");
        v.visit_str(self.text())
    }
    fn deserialize_string<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        self.ty("string");
        v.visit_str(self.text())
    }
    fn deserialize_identifier<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        v.visit_str(self.text())
    }
    fn deserialize_option<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        v.visit_some(self)
    }
    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        v: V,
    ) -> Result<V::Value, Error> {
        v.visit_unit()
    }
    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        v: V,
    ) -> Result<V::Value, Error> {
        v.visit_newtype_struct(self)
    }
    fn deserialize_seq<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        self.ty("array");
        v.visit_seq(Elements {
            path: format!("{}[]", self.path),
            out: self.out,
            left: 1,
        })
    }
    fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, v: V) -> Result<V::Value, Error> {
        self.ty("array");
        v.visit_seq(Elements {
            path: format!("{}[]", self.path),
            out: self.out,
            left: len,
        })
    }
    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        len: usize,
        v: V,
    ) -> Result<V::Value, Error> {
        self.deserialize_tuple(len, v)
    }
    fn deserialize_map<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        // a table of free keys (`[telemetry.headers]`): the table is the key
        self.ty("object");
        v.visit_map(Fields {
            rec: self,
            fields: &[],
            at: 0,
        })
    }
    fn deserialize_struct<V: Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        v: V,
    ) -> Result<V::Value, Error> {
        if name == SPANNED {
            // start, end and the value: the value is at this path
            return v.visit_map(Spanned { rec: self, at: 0 });
        }
        self.ty("object");
        for f in fields {
            self.out.set(&self.at(f), "any", false);
        }
        v.visit_map(Fields {
            rec: self,
            fields,
            at: 0,
        })
    }
    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        _: V,
    ) -> Result<V::Value, Error> {
        Err(de::Error::custom("no tagged enums in the file schema"))
    }
}

struct Elements<'a> {
    path: String,
    out: &'a Out,
    left: usize,
}

impl<'de> SeqAccess<'de> for Elements<'_> {
    type Error = Error;
    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Error> {
        if self.left == 0 {
            return Ok(None);
        }
        self.left -= 1;
        seed.deserialize(Rec {
            path: self.path.clone(),
            out: self.out,
        })
        .map(Some)
    }
}

struct Fields<'a> {
    rec: Rec<'a>,
    fields: &'static [&'static str],
    at: usize,
}

impl<'de> MapAccess<'de> for Fields<'_> {
    type Error = Error;
    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        match self.fields.get(self.at) {
            Some(f) => seed.deserialize((*f).into_deserializer()).map(Some),
            None => Ok(None),
        }
    }
    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, Error> {
        let f = self.fields.get(self.at).copied().unwrap_or("");
        self.at += 1;
        seed.deserialize(Rec {
            path: self.rec.at(f),
            out: self.rec.out,
        })
    }
}

struct Spanned<'a> {
    rec: Rec<'a>,
    at: usize,
}

impl<'de> MapAccess<'de> for Spanned<'_> {
    type Error = Error;
    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        let key = [
            "$__serde_spanned_private_start",
            "$__serde_spanned_private_end",
            "$__serde_spanned_private_value",
        ]
        .get(self.at)
        .copied();
        match key {
            Some(k) => seed
                .deserialize(de::value::BorrowedStrDeserializer::<Error>::new(k))
                .map(Some),
            None => Ok(None),
        }
    }
    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, Error> {
        self.at += 1;
        if self.at <= 2 {
            return seed.deserialize(0usize.into_deserializer());
        }
        seed.deserialize(Rec {
            path: self.rec.path.clone(),
            out: self.rec.out,
        })
    }
}
