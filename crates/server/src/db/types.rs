//! Column types that differ between Rust and SQL.

use std::borrow::Cow;
use std::fmt;

use magnetar_core::enrich::ids::{format_imdb, imdb_num};
use magnetar_core::model::Category;
use sqlx::encode::IsNull;
use sqlx::error::BoxDynError;
use sqlx::postgres::{PgArgumentBuffer, PgHasArrayType, PgTypeInfo, PgValueFormat, PgValueRef};
use sqlx::types::chrono::{DateTime, Utc};
use sqlx::{Decode, Encode, Postgres, Type};

/// The text of a `category` column.
pub(super) fn category(s: &str) -> Category {
    s.parse().unwrap_or(Category::Other)
}

/// Unix seconds in Rust, `timestamptz` in SQL: a moment of our own clock.
///
/// Reading cuts the fraction of a second. Never compare a `Ts` that was read with its column for
/// equality (`enrich_retry.due_at`, `trust_cache.computed_at`): keep a `DateTime<Utc>` for that.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ts(pub i64);

/// 2000-01-01, the zero of a binary `timestamptz`, in Unix seconds.
const PG_EPOCH: i64 = 946_684_800;
const MICROS: i64 = 1_000_000;

impl Type<Postgres> for Ts {
    fn type_info() -> PgTypeInfo {
        <DateTime<Utc> as Type<Postgres>>::type_info()
    }
}

impl PgHasArrayType for Ts {
    fn array_type_info() -> PgTypeInfo {
        <DateTime<Utc> as PgHasArrayType>::array_type_info()
    }
}

impl Encode<'_, Postgres> for Ts {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        let micros = self
            .0
            .checked_sub(PG_EPOCH)
            .and_then(|s| s.checked_mul(MICROS))
            .ok_or_else(|| format!("{} s is no timestamptz", self.0))?;
        <i64 as Encode<Postgres>>::encode(micros, buf)
    }
}

impl Decode<'_, Postgres> for Ts {
    fn decode(value: PgValueRef<'_>) -> Result<Self, BoxDynError> {
        match value.format() {
            // Not through chrono: it panics on `infinity`.
            PgValueFormat::Binary => match <i64 as Decode<Postgres>>::decode(value)? {
                i64::MIN | i64::MAX => Err("infinity is no moment".into()),
                micros => Ok(Ts(micros.div_euclid(MICROS) + PG_EPOCH)),
            },
            PgValueFormat::Text => {
                let t = <DateTime<Utc> as Decode<Postgres>>::decode(value)?;
                Ok(Ts(t.timestamp()))
            }
        }
    }
}

/// An IMDb title id: the number in `ttNNNNNNN`, 1 to 2,147,483,647, an `integer` in SQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Imdb(i32);

impl Imdb {
    pub fn new(n: u32) -> Option<Self> {
        i32::try_from(n).ok().filter(|n| *n > 0).map(Self)
    }

    /// From the text form `tt0133093`.
    pub fn parse(tt: &str) -> Option<Self> {
        imdb_num(tt).and_then(Self::new)
    }

    pub fn get(self) -> i32 {
        self.0
    }
}

/// `tt` and at least 7 digits.
impl fmt::Display for Imdb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&format_imdb(u64::from(self.0.unsigned_abs())))
    }
}

impl Type<Postgres> for Imdb {
    fn type_info() -> PgTypeInfo {
        <i32 as Type<Postgres>>::type_info()
    }
}

impl PgHasArrayType for Imdb {
    fn array_type_info() -> PgTypeInfo {
        <i32 as PgHasArrayType>::array_type_info()
    }
}

impl Encode<'_, Postgres> for Imdb {
    fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
        <i32 as Encode<Postgres>>::encode(self.0, buf)
    }
}

impl Decode<'_, Postgres> for Imdb {
    fn decode(value: PgValueRef<'_>) -> Result<Self, BoxDynError> {
        let n = <i32 as Decode<Postgres>>::decode(value)?;
        u32::try_from(n)
            .ok()
            .and_then(Self::new)
            .ok_or_else(|| format!("{n} is no IMDb id").into())
    }
}

/// Postgres text cannot hold NUL; everything else is kept verbatim.
pub(crate) fn clean(s: &str) -> Cow<'_, str> {
    if s.contains('\0') {
        Cow::Owned(s.replace('\0', ""))
    } else {
        Cow::Borrowed(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imdb_text_form() {
        for (n, tt) in [
            (1, "tt0000001"),
            (133_093, "tt0133093"),
            (31_392_065, "tt31392065"),
            (i32::MAX as u32, "tt2147483647"),
        ] {
            let id = Imdb::new(n).unwrap();
            assert_eq!(id.to_string(), tt);
            assert_eq!(Imdb::parse(tt), Some(id));
        }
        for bad in [
            "tt0000000",
            "tt9999999999",
            "tt2147483648",
            "0133093",
            "tt",
            "",
        ] {
            assert_eq!(Imdb::parse(bad), None, "{bad}");
        }
        assert_eq!(Imdb::new(0), None);
        assert_eq!(Imdb::new(i32::MAX as u32 + 1), None);
    }
}
