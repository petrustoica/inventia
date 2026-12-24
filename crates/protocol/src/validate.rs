//! Numeric validation of decoded wire requests. bincode happily decodes NaN and
//! infinity, so every `ClientRequest` is checked before the engine sees it:
//! [`ClientRequest::validate`] walks the whole request through its `Serialize` impl and
//! refuses any non-finite `f32` / `f64`, then applies per-variant rules (extrude depth must
//! not be zero).

use serde::ser::{self, Serialize};
use std::fmt;

use crate::features::FeatureNode;
use crate::messages::ClientRequest;

/// Returns `Err(path)` for the first non-finite float inside `value` (`path` names the
/// field, e.g. `UpsertSketch.sketch.points`).
pub fn find_non_finite<T: Serialize + ?Sized>(value: &T) -> Result<(), String> {
    let mut walker = FiniteWalker { path: Vec::new() };
    value.serialize(&mut walker).map_err(|e| e.0)
}

impl ClientRequest {
    /// Refuses a request the engine must never see: any NaN / infinite number anywhere in it,
    /// or an extrude with a zero depth (a negative depth is valid: it extrudes the other way).
    pub fn validate(&self) -> Result<(), String> {
        find_non_finite(self).map_err(|path| format!("invalid request: {path} is not a finite number"))?;
        let zero_depth = match self {
            ClientRequest::AddExtrude { depth_mm, .. } | ClientRequest::UpdateExtrude { depth_mm, .. } => *depth_mm == 0.0,
            ClientRequest::UpsertFeature { feature: FeatureNode::Extrude(e) } => e.depth_mm == 0.0,
            _ => false,
        };
        if zero_depth {
            return Err("invalid request: extrude depth must not be zero".into());
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Found(String);

impl fmt::Display for Found {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Found {}

impl ser::Error for Found {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        Found(msg.to_string())
    }
}

struct FiniteWalker {
    path: Vec<&'static str>,
}

impl FiniteWalker {
    fn check(&self, finite: bool) -> Result<(), Found> {
        if finite { Ok(()) } else { Err(Found(if self.path.is_empty() { "value".into() } else { self.path.join(".") })) }
    }

    fn field<T: Serialize + ?Sized>(&mut self, name: &'static str, value: &T) -> Result<(), Found> {
        self.path.push(name);
        let r = value.serialize(&mut *self);
        self.path.pop();
        r
    }
}

type Res = Result<(), Found>;

impl<'a> ser::Serializer for &'a mut FiniteWalker {
    type Ok = ();
    type Error = Found;
    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = Self;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    fn serialize_bool(self, _: bool) -> Res {
        Ok(())
    }
    fn serialize_i8(self, _: i8) -> Res {
        Ok(())
    }
    fn serialize_i16(self, _: i16) -> Res {
        Ok(())
    }
    fn serialize_i32(self, _: i32) -> Res {
        Ok(())
    }
    fn serialize_i64(self, _: i64) -> Res {
        Ok(())
    }
    fn serialize_u8(self, _: u8) -> Res {
        Ok(())
    }
    fn serialize_u16(self, _: u16) -> Res {
        Ok(())
    }
    fn serialize_u32(self, _: u32) -> Res {
        Ok(())
    }
    fn serialize_u64(self, _: u64) -> Res {
        Ok(())
    }
    fn serialize_i128(self, _: i128) -> Res {
        Ok(())
    }
    fn serialize_u128(self, _: u128) -> Res {
        Ok(())
    }
    fn serialize_f32(self, v: f32) -> Res {
        self.check(v.is_finite())
    }
    fn serialize_f64(self, v: f64) -> Res {
        self.check(v.is_finite())
    }
    fn serialize_char(self, _: char) -> Res {
        Ok(())
    }
    fn serialize_str(self, _: &str) -> Res {
        Ok(())
    }
    fn serialize_bytes(self, _: &[u8]) -> Res {
        Ok(())
    }
    fn serialize_none(self) -> Res {
        Ok(())
    }
    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Res {
        value.serialize(self)
    }
    fn serialize_unit(self) -> Res {
        Ok(())
    }
    fn serialize_unit_struct(self, _: &'static str) -> Res {
        Ok(())
    }
    fn serialize_unit_variant(self, _: &'static str, _: u32, _: &'static str) -> Res {
        Ok(())
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(self, _: &'static str, value: &T) -> Res {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(self, _: &'static str, _: u32, variant: &'static str, value: &T) -> Res {
        self.field(variant, value)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self, Found> {
        Ok(self)
    }
    fn serialize_tuple(self, _: usize) -> Result<Self, Found> {
        Ok(self)
    }
    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Self, Found> {
        Ok(self)
    }
    fn serialize_tuple_variant(self, _: &'static str, _: u32, variant: &'static str, _: usize) -> Result<Self, Found> {
        self.path.push(variant);
        Ok(self)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self, Found> {
        Ok(self)
    }
    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self, Found> {
        Ok(self)
    }
    fn serialize_struct_variant(self, _: &'static str, _: u32, variant: &'static str, _: usize) -> Result<Self, Found> {
        self.path.push(variant);
        Ok(self)
    }
}

impl ser::SerializeSeq for &mut FiniteWalker {
    type Ok = ();
    type Error = Found;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Res {
        value.serialize(&mut **self)
    }
    fn end(self) -> Res {
        Ok(())
    }
}

impl ser::SerializeTuple for &mut FiniteWalker {
    type Ok = ();
    type Error = Found;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Res {
        value.serialize(&mut **self)
    }
    fn end(self) -> Res {
        Ok(())
    }
}

impl ser::SerializeTupleStruct for &mut FiniteWalker {
    type Ok = ();
    type Error = Found;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Res {
        value.serialize(&mut **self)
    }
    fn end(self) -> Res {
        Ok(())
    }
}

impl ser::SerializeTupleVariant for &mut FiniteWalker {
    type Ok = ();
    type Error = Found;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Res {
        value.serialize(&mut **self)
    }
    fn end(self) -> Res {
        self.path.pop();
        Ok(())
    }
}

impl ser::SerializeMap for &mut FiniteWalker {
    type Ok = ();
    type Error = Found;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Res {
        key.serialize(&mut **self)
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Res {
        value.serialize(&mut **self)
    }
    fn end(self) -> Res {
        Ok(())
    }
}

impl ser::SerializeStruct for &mut FiniteWalker {
    type Ok = ();
    type Error = Found;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Res {
        self.field(key, value)
    }
    fn end(self) -> Res {
        Ok(())
    }
}

impl ser::SerializeStructVariant for &mut FiniteWalker {
    type Ok = ();
    type Error = Found;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Res {
        self.field(key, value)
    }
    fn end(self) -> Res {
        self.path.pop();
        Ok(())
    }
}
