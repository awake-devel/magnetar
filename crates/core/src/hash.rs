//! Hashes as bytes: [`InfoHash`] (20) and [`Key32`] (32).
//!
//! Hex exists only at the edges, in the API and the worker protocol: `Display` and serde write
//! lowercase hex, exactly as the `String` fields of [`crate::model`] do. Order is byte order, the
//! same as `bytea` in Postgres and as the hex text.

use std::fmt;
use std::str::FromStr;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::Error;

macro_rules! hash {
    ($(#[$doc:meta])* $name:ident, $len:literal, $what:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub [u8; $len]);

        impl $name {
            pub fn as_bytes(&self) -> &[u8] {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut hex = [0u8; 2 * $len];
                hex::encode_to_slice(self.0, &mut hex).map_err(|_| fmt::Error)?;
                f.write_str(std::str::from_utf8(&hex).map_err(|_| fmt::Error)?)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, f)
            }
        }

        /// Hex of the exact length, either case.
        impl FromStr for $name {
            type Err = Error;
            fn from_str(s: &str) -> Result<Self, Error> {
                let mut out = [0u8; $len];
                hex::decode_to_slice(s, &mut out).map_err(|_| {
                    Error::Invalid(format!("{} is not {} hex digits", $what, 2 * $len))
                })?;
                Ok(Self(out))
            }
        }

        impl TryFrom<&[u8]> for $name {
            type Error = Error;
            fn try_from(b: &[u8]) -> Result<Self, Error> {
                b.try_into().map(Self).map_err(|_| {
                    Error::Invalid(format!("{} has {} bytes, not {}", $what, b.len(), $len))
                })
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                struct Hex;
                impl Visitor<'_> for Hex {
                    type Value = $name;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        write!(f, "{} hex digits", 2 * $len)
                    }
                    fn visit_str<E: de::Error>(self, v: &str) -> Result<$name, E> {
                        v.parse().map_err(E::custom)
                    }
                }
                d.deserialize_str(Hex)
            }
        }

        #[cfg(feature = "pg")]
        impl sqlx::Type<sqlx::Postgres> for $name {
            fn type_info() -> sqlx::postgres::PgTypeInfo {
                <&[u8] as sqlx::Type<sqlx::Postgres>>::type_info()
            }
        }

        #[cfg(feature = "pg")]
        impl sqlx::postgres::PgHasArrayType for $name {
            fn array_type_info() -> sqlx::postgres::PgTypeInfo {
                <&[u8] as sqlx::postgres::PgHasArrayType>::array_type_info()
            }
        }

        #[cfg(feature = "pg")]
        impl sqlx::Encode<'_, sqlx::Postgres> for $name {
            fn encode_by_ref(
                &self,
                buf: &mut sqlx::postgres::PgArgumentBuffer,
            ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
                <&[u8] as sqlx::Encode<sqlx::Postgres>>::encode(self.as_bytes(), buf)
            }
        }

        #[cfg(feature = "pg")]
        impl sqlx::Decode<'_, sqlx::Postgres> for $name {
            fn decode(
                value: sqlx::postgres::PgValueRef<'_>,
            ) -> Result<Self, sqlx::error::BoxDynError> {
                let bytes = <Vec<u8> as sqlx::Decode<sqlx::Postgres>>::decode(value)?;
                Ok(Self::try_from(bytes.as_slice())?)
            }
        }
    };
}

hash!(
    /// BitTorrent v1 infohash (SHA-1), or a v2 hash cut to 20 bytes as the DHT uses it.
    InfoHash,
    20,
    "infohash"
);
hash!(
    /// Nostr event id or public key, or a BitTorrent v2 infohash (SHA-256).
    Key32,
    32,
    "key"
);

#[cfg(test)]
mod tests {
    use super::*;

    const IH: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn hex_round_trip() {
        let h: InfoHash = IH.parse().unwrap();
        assert_eq!((h.0[0], h.0[19]), (0x01, 0x67));
        assert_eq!(h.to_string(), IH);
        assert_eq!(format!("{h:?}"), IH);
        assert_eq!(IH.to_uppercase().parse::<InfoHash>().unwrap(), h);
        let k = Key32([0xab; 32]);
        assert_eq!(k.to_string(), "ab".repeat(32));
        assert_eq!(k.to_string().parse::<Key32>().unwrap(), k);
        assert_eq!(InfoHash::try_from(h.as_bytes()).unwrap(), h);
    }

    #[test]
    fn wrong_lengths_and_digits_are_refused() {
        for s in [
            "",
            "01",
            &IH[1..],
            &IH[2..],
            &format!("{IH}00"),
            &"ab".repeat(32),
        ] {
            assert!(s.parse::<InfoHash>().is_err(), "{s}");
        }
        assert!(IH.replace('0', "g").parse::<InfoHash>().is_err());
        assert!(format!(" {}", &IH[1..]).parse::<InfoHash>().is_err());
        assert!(IH.parse::<Key32>().is_err());
        assert!(InfoHash::try_from([0u8; 32].as_slice()).is_err());
        assert!(Key32::try_from([0u8; 20].as_slice()).is_err());
        assert!(serde_json::from_str::<InfoHash>("\"01\"").is_err());
        assert!(serde_json::from_str::<InfoHash>("[1]").is_err());
    }

    /// The JSON is that of the hex `String` it replaces, as a value and as a map key.
    #[test]
    fn json_is_the_hex_string() {
        let h: InfoHash = IH.parse().unwrap();
        let json = serde_json::to_string(&h).unwrap();
        assert_eq!(json, serde_json::to_string(IH).unwrap());
        assert_eq!(serde_json::from_str::<InfoHash>(&json).unwrap(), h);
        let map = std::collections::BTreeMap::from([(h, 1)]);
        let json = serde_json::to_string(&map).unwrap();
        assert_eq!(json, format!("{{\"{IH}\":1}}"));
        let back: std::collections::BTreeMap<InfoHash, i32> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, map);
    }

    #[test]
    fn order_is_that_of_the_hex() {
        let (a, b) = (InfoHash([0x7f; 20]), InfoHash([0x80; 20]));
        assert!(a < b && a.to_string() < b.to_string());
    }
}
