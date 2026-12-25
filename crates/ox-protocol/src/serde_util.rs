//! Shared serde helpers for forward-compatible wire deserialization.

use serde::de::DeserializeOwned;
use serde::{Deserialize as _, Deserializer};
use serde_json::Value;

/// Deserializes a JSON array element by element, dropping items whose variant or shape is not
/// recognized by this protocol version instead of failing the enclosing payload.
///
/// Non-array inputs still fail deserialization so structural schema errors are not masked.
pub(crate) fn deserialize_tolerant_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let items = Vec::<Value>::deserialize(deserializer)?;
    Ok(items
        .into_iter()
        .filter_map(|item| serde_json::from_value(item).ok())
        .collect())
}
