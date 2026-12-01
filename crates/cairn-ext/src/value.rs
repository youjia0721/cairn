//! The value protocol (specification §3).
//!
//! Rust types cannot cross a dynamic-library boundary: `Arc<dyn Any>` has no C
//! representation and `TypeId` is only meaningful inside one compilation unit.
//! Everything that leaves a component therefore becomes an [`ExtValue`] — a
//! schema identifier plus a JSON payload — and the host wraps it back into a
//! [`HostBinding`], which *is* a concrete Rust type the core can store.

use cairn_core::Key;
use serde_json::Value;
use std::sync::Arc;

/// A schema-qualified value. `schema` is what a consumer checks before use; the
/// payload is the value itself. JSON is the P1 encoding; the ABI reserves a
/// byte buffer so a later P2 loader can switch encodings without a new spec.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtValue {
    pub schema: String,
    pub payload: Value,
}

impl ExtValue {
    pub fn new(schema: impl Into<String>, payload: Value) -> ExtValue {
        ExtValue {
            schema: schema.into(),
            payload,
        }
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&self.payload).map_err(|e| e.to_string())
    }

    pub fn from_bytes(schema: impl Into<String>, bytes: &[u8]) -> Result<ExtValue, String> {
        let payload = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        Ok(ExtValue {
            schema: schema.into(),
            payload,
        })
    }
}

/// The concrete type installed into `cairn-core`'s store. The core only ever
/// sees this; the extension only ever sees [`ExtValue`]. That asymmetry is the
/// whole point of the boundary.
#[derive(Clone, Debug)]
pub struct HostBinding {
    pub key: Key,
    pub value: ExtValue,
    pub provider: Arc<str>,
}

impl HostBinding {
    pub fn new(
        key: Key,
        schema: impl Into<String>,
        payload: Value,
        provider: impl Into<String>,
    ) -> HostBinding {
        HostBinding {
            key,
            value: ExtValue::new(schema, payload),
            provider: Arc::from(provider.into().into_boxed_str()),
        }
    }

    pub fn value(&self) -> ExtValue {
        self.value.clone()
    }

    pub fn schema(&self) -> &str {
        &self.value.schema
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trips_through_the_byte_protocol() {
        let value = ExtValue::new("acme.x/y.v1", json!({"objects": 42}));
        let bytes = value.to_bytes().unwrap();
        let back = ExtValue::from_bytes("acme.x/y.v1", &bytes).unwrap();
        assert_eq!(value, back);
    }
}
