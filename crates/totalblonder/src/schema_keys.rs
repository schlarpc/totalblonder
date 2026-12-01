//! Test support: every key a `Deserialize` type accepts, by walking the type with a
//! deserializer that answers every struct with all of its fields and every list with one
//! element. Used to check that the example configuration lists every key
//! (`config::tests::the_example_lists_every_key_with_its_default`).
//!
//! Paths are dotted; an element of a list adds `[]` (`carrier[].program[].audio[].kbps`).
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::cell::RefCell;
use std::collections::BTreeSet;

use serde::Deserializer;
use serde::de::{self, DeserializeSeed, IntoDeserializer, MapAccess, SeqAccess, Visitor};

type Error = de::value::Error;

/// The struct name `serde_spanned` gives `Spanned<T>`: walked as `T`.
const SPANNED: &str = "$__serde_spanned_private_Spanned";

/// Every key path `T` accepts.
pub fn keys<T: serde::de::DeserializeOwned>() -> BTreeSet<String> {
    let out = RefCell::new(BTreeSet::new());
    T::deserialize(Rec {
        path: String::new(),
        out: &out,
    })
    .expect("the schema walks");
    out.into_inner()
}

struct Rec<'a> {
    path: String,
    out: &'a RefCell<BTreeSet<String>>,
}

impl Rec<'_> {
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
    ($($f:ident => $v:ident($($x:expr)?)),* $(,)?) => {
        $(fn $f<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> { v.$v($($x)?) })*
    };
}

impl<'de> Deserializer<'de> for Rec<'_> {
    type Error = Error;

    leaf! {
        deserialize_bool => visit_bool(false),
        deserialize_i8 => visit_i8(0),
        deserialize_i16 => visit_i16(0),
        deserialize_i32 => visit_i32(0),
        deserialize_i64 => visit_i64(0),
        deserialize_u8 => visit_u8(0),
        deserialize_u16 => visit_u16(0),
        deserialize_u32 => visit_u32(0),
        deserialize_u64 => visit_u64(0),
        deserialize_f32 => visit_f32(0.0),
        deserialize_f64 => visit_f64(0.0),
        deserialize_char => visit_char('x'),
        deserialize_bytes => visit_bytes(b""),
        deserialize_byte_buf => visit_bytes(b""),
        deserialize_unit => visit_unit(),
        deserialize_ignored_any => visit_unit(),
        // untagged enums: the first variant that takes a number (`dialnorm = 24`)
        deserialize_any => visit_u64(0),
    }

    fn deserialize_str<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
        v.visit_str(self.text())
    }
    fn deserialize_string<V: Visitor<'de>>(self, v: V) -> Result<V::Value, Error> {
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
        v.visit_seq(Elements {
            path: format!("{}[]", self.path),
            out: self.out,
            left: 1,
        })
    }
    fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, v: V) -> Result<V::Value, Error> {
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
        for f in fields {
            self.out.borrow_mut().insert(self.at(f));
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
    out: &'a RefCell<BTreeSet<String>>,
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
