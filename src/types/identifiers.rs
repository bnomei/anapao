//! Validated identifier newtypes for scenarios, nodes, edges, and metrics.
//!
//! Wrappers reject empty and control-character values so persisted graphs and
//! artifact keys stay printable and non-blank. Fixture constructors panic on
//! invalid input so tests can use stable string literals without bubbling errors.

use std::{fmt, sync::Arc};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
/// Rejected empty or control-character identifier values.
pub enum IdentifierError {
    #[error("{kind} cannot be empty")]
    Empty { kind: &'static str },
    #[error("{kind} cannot contain control characters")]
    ContainsControl { kind: &'static str },
}

macro_rules! define_identifier {
    ($name:ident, $kind:literal) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[doc = concat!("Validated ", $kind, " wrapper used in persisted/session-facing APIs.")]
        ///
        /// Clones share one allocation: runs copy identifiers into every snapshot,
        /// transfer record and event.
        pub struct $name(Arc<str>);

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: Deserializer<'de>,
            {
                String::deserialize(deserializer)
                    .and_then(|value| Self::try_from(value).map_err(serde::de::Error::custom))
            }
        }

        impl $name {
            #[doc = concat!("Creates a validated ", $kind, ".")]
            pub fn new(value: impl Into<String>) -> Result<Self, IdentifierError> {
                Self::validated(&value.into())
            }

            fn validated(value: &str) -> Result<Self, IdentifierError> {
                if value.trim().is_empty() {
                    return Err(IdentifierError::Empty { kind: $kind });
                }
                if value.chars().any(char::is_control) {
                    return Err(IdentifierError::ContainsControl { kind: $kind });
                }
                Ok(Self(value.into()))
            }

            #[doc = concat!("Creates a fixture ", $kind, " and panics if invalid.")]
            pub fn fixture(value: impl Into<String>) -> Self {
                Self::new(value).expect(concat!("invalid ", $kind, " fixture identifier"))
            }

            #[doc = concat!("Returns the ", $kind, " as `&str`.")]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        // Part of the public API, like `TryFrom<String>` below.
        #[allow(clippy::try_from_instead_of_from_str)]
        impl TryFrom<&str> for $name {
            type Error = IdentifierError;

            fn try_from(value: &str) -> Result<Self, Self::Error> {
                Self::validated(value)
            }
        }

        impl TryFrom<String> for $name {
            type Error = IdentifierError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.as_str().to_owned()
            }
        }
    };
}

define_identifier!(ScenarioId, "scenario id");
define_identifier!(NodeId, "node id");
define_identifier!(EdgeId, "edge id");
define_identifier!(MetricKey, "metric key");
