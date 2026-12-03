//! Serde for `u128` token amounts.
//!
//! Written as a decimal string: exact in JSON and in JavaScript (whose
//! numbers lose precision above 2^53), and supported by every encoding the
//! node uses (JSON, MessagePack). Read from a string or a non-negative
//! integer, so clients that send a plain JSON number keep working.

use serde::{de, Deserializer, Serializer};
use std::fmt;

pub fn serialize<S: Serializer>(value: &u128, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u128, D::Error> {
    struct AmountVisitor;

    impl<'de> de::Visitor<'de> for AmountVisitor {
        type Value = u128;

        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("an amount as a decimal string or a non-negative integer")
        }

        fn visit_u64<E: de::Error>(self, v: u64) -> Result<u128, E> {
            Ok(v as u128)
        }

        fn visit_u128<E: de::Error>(self, v: u128) -> Result<u128, E> {
            Ok(v)
        }

        fn visit_i64<E: de::Error>(self, v: i64) -> Result<u128, E> {
            u128::try_from(v).map_err(|_| E::custom("amount cannot be negative"))
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<u128, E> {
            v.trim()
                .parse::<u128>()
                .map_err(|_| E::custom(format!("invalid amount {:?}", v)))
        }
        // No visit_f64: a float (e.g. a JSON number above u64::MAX) may have
        // lost precision; send large amounts as strings.
    }

    deserializer.deserialize_any(AmountVisitor)
}

#[cfg(test)]
mod tests {
    #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
    struct T {
        #[serde(with = "super")]
        v: u128,
    }

    #[test]
    fn reads_strings_and_numbers_writes_strings() {
        let big = T { v: u128::MAX };
        let json = serde_json::to_string(&big).unwrap();
        assert_eq!(json, format!("{{\"v\":\"{}\"}}", u128::MAX));
        assert_eq!(serde_json::from_str::<T>(&json).unwrap(), big);
        assert_eq!(
            serde_json::from_str::<T>("{\"v\":42}").unwrap(),
            T { v: 42 }
        );
        assert!(serde_json::from_str::<T>("{\"v\":-1}").is_err());
        assert!(serde_json::from_str::<T>("{\"v\":1.5}").is_err());
        let packed = crate::wire::encode(&big).unwrap();
        assert_eq!(crate::wire::decode::<T>(&packed).unwrap(), big);
    }
}
