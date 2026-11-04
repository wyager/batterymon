//! A tiny allocation-free JSON writer for the polling endpoint.
//!
//! Values go through [`Value`], so every field is either a typed number,
//! a string (escaped), a bool, or `null`; the writer handles commas and
//! nesting. Decimal quantities stay integers on the device and are printed
//! with [`Fixed`], so there's no float formatting.

use core::fmt::{self, Write};

/// An integer scaled by `10^-decimals`: `Fixed::new(-143, 2)` prints `-1.43`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fixed {
    value: i64,
    decimals: u8,
}

impl Fixed {
    pub const fn new(value: i64, decimals: u8) -> Self {
        Self { value, decimals }
    }
}

impl fmt::Display for Fixed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.decimals == 0 {
            return write!(f, "{}", self.value);
        }
        let scale = 10u64.pow(u32::from(self.decimals));
        let abs = self.value.unsigned_abs();
        let sign = if self.value < 0 { "-" } else { "" };
        write!(
            f,
            "{sign}{}.{:0width$}",
            abs / scale,
            abs % scale,
            width = usize::from(self.decimals)
        )
    }
}

pub enum Value<'a> {
    Null,
    Bool(bool),
    Int(i64),
    Fixed(Fixed),
    Str(&'a str),
}

impl From<bool> for Value<'_> {
    fn from(v: bool) -> Self {
        Value::Bool(v)
    }
}
impl From<Fixed> for Value<'_> {
    fn from(v: Fixed) -> Self {
        Value::Fixed(v)
    }
}
impl<'a> From<&'a str> for Value<'a> {
    fn from(v: &'a str) -> Self {
        Value::Str(v)
    }
}
macro_rules! int_value {
    ($($t:ty),*) => {$(
        impl From<$t> for Value<'_> {
            fn from(v: $t) -> Self {
                Value::Int(i64::from(v))
            }
        }
    )*};
}
int_value!(u8, u16, u32, i8, i16, i32, i64);
impl<'a, T: Into<Value<'a>>> From<Option<T>> for Value<'a> {
    fn from(v: Option<T>) -> Self {
        v.map_or(Value::Null, Into::into)
    }
}

fn write_value(out: &mut impl Write, v: Value<'_>) -> fmt::Result {
    match v {
        Value::Null => out.write_str("null"),
        Value::Bool(b) => write!(out, "{b}"),
        Value::Int(i) => write!(out, "{i}"),
        Value::Fixed(x) => write!(out, "{x}"),
        Value::Str(s) => write_str(out, s),
    }
}

fn write_str(out: &mut impl Write, s: &str) -> fmt::Result {
    out.write_char('"')?;
    for c in s.chars() {
        match c {
            '"' => out.write_str("\\\"")?,
            '\\' => out.write_str("\\\\")?,
            c if (c as u32) < 0x20 => write!(out, "\\u{:04x}", c as u32)?,
            c => out.write_char(c)?,
        }
    }
    out.write_char('"')
}

/// Writes one JSON object. Fields are emitted in call order.
pub struct Object<'w, W: Write> {
    out: &'w mut W,
    first: bool,
}

impl<'w, W: Write> Object<'w, W> {
    pub fn new(out: &'w mut W) -> Result<Self, fmt::Error> {
        out.write_char('{')?;
        Ok(Self { out, first: true })
    }

    fn key(&mut self, key: &str) -> fmt::Result {
        if !self.first {
            self.out.write_char(',')?;
        }
        self.first = false;
        write_str(self.out, key)?;
        self.out.write_char(':')
    }

    pub fn field<'v>(&mut self, key: &str, v: impl Into<Value<'v>>) -> fmt::Result {
        self.key(key)?;
        write_value(self.out, v.into())
    }

    /// A nested object, filled in by `f`.
    pub fn object(
        &mut self,
        key: &str,
        f: impl FnOnce(&mut Object<'_, W>) -> fmt::Result,
    ) -> fmt::Result {
        self.key(key)?;
        let mut inner = Object::new(self.out)?;
        f(&mut inner)?;
        inner.end()
    }

    pub fn array<'v, V: Into<Value<'v>>>(
        &mut self,
        key: &str,
        items: impl IntoIterator<Item = V>,
    ) -> fmt::Result {
        self.key(key)?;
        self.out.write_char('[')?;
        for (i, v) in items.into_iter().enumerate() {
            if i > 0 {
                self.out.write_char(',')?;
            }
            write_value(self.out, v.into())?;
        }
        self.out.write_char(']')
    }

    pub fn end(self) -> fmt::Result {
        self.out.write_char('}')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_formats_sign_and_padding() {
        extern crate std;
        use std::string::ToString;
        assert_eq!(Fixed::new(-143, 2).to_string(), "-1.43");
        assert_eq!(Fixed::new(-5, 2).to_string(), "-0.05");
        assert_eq!(Fixed::new(1326, 2).to_string(), "13.26");
        assert_eq!(Fixed::new(7, 0).to_string(), "7");
    }
}
