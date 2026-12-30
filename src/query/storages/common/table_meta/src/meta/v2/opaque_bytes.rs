// Copyright 2021 Datafuse Labs
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `#[serde(with)]` encoding of optional metadata that may gain enum variants.
//!
//! A variant that a binary does not know fails the deserialization of the whole
//! segment. A field encoded with this module is a byte string in its segment: a
//! binary that cannot decode the bytes reads the default value, as if the field
//! had not been written, and still reads the rest of the segment. Use it only
//! for fields whose absence is safe.
//!
//! The bytes are a little-endian `u16` version followed by MessagePack with
//! named fields.

use log::info;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde::de::DeserializeOwned;
use serde::ser::Error;

/// Raise it for a change that older binaries would decode but misread, such as
/// another encoding of the residual values. A new enum variant does not need
/// it, as older binaries fail to decode it, nor does a field that they may
/// ignore.
const VERSION: u16 = 1;

pub(super) fn serialize<T, S>(value: &T, serializer: S) -> Result<S::Ok, S::Error>
where
    T: Serialize + Default + PartialEq,
    S: Serializer,
{
    if *value == T::default() {
        return serializer.serialize_none();
    }
    let mut bytes = VERSION.to_le_bytes().to_vec();
    rmp_serde::encode::write_named(&mut bytes, value).map_err(S::Error::custom)?;
    serializer.serialize_some(serde_bytes::Bytes::new(&bytes))
}

pub(super) fn deserialize<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: DeserializeOwned + Default,
    D: Deserializer<'de>,
{
    let Some(bytes) = Option::<serde_bytes::ByteBuf>::deserialize(deserializer)? else {
        return Ok(T::default());
    };
    Ok(decode(&bytes).unwrap_or_else(|reason| {
        info!(
            "Ignore {} that this version cannot decode: {reason}",
            std::any::type_name::<T>()
        );
        T::default()
    }))
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    let Some((version, payload)) = bytes.split_first_chunk() else {
        return Err("the version is missing".to_string());
    };
    let version = u16::from_le_bytes(*version);
    if version > VERSION {
        return Err(format!("unsupported version {version}"));
    }
    rmp_serde::from_slice(payload).map_err(|err| err.to_string())
}
