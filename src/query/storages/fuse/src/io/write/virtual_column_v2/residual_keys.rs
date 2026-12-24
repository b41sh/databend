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

//! The keys of the residual objects of the object nodes of a sidecar.
//!
//! They are kept in the block metadata so that a query for a key outside the
//! layout reads a residual `value` leaf only if the key is in it. The keys of
//! a node are recorded up to a bound, and past it the node may hold any key.

use std::cmp::Reverse;
use std::collections::BTreeSet;

use databend_storages_common_table_meta::meta::VirtualNodeResidualKeysV2;
use databend_storages_common_table_meta::meta::VirtualResidualKeysV2;

/// Distinct keys recorded for one node.
const MAX_KEYS_PER_NODE: usize = 64;
/// A longer key is not recorded, and its node may hold any key.
const MAX_KEY_BYTES: usize = 256;
/// Bytes of the keys of a sidecar recorded in its block metadata. Past it,
/// the nodes with the most bytes of keys may hold any key.
const MAX_BYTES: usize = 16 * 1024;

/// The residual keys of the object nodes seen in the rows of a sidecar.
#[derive(Default)]
pub(super) struct ResidualKeysCollector {
    /// By node; `None` for a node without residual keys.
    nodes: Vec<Option<NodeKeys>>,
}

enum NodeKeys {
    Keys(BTreeSet<String>),
    /// Too many keys to record.
    Any,
}

impl ResidualKeysCollector {
    /// Records that the residual object of `node` holds `key` in a row.
    pub(super) fn add(&mut self, node: u32, key: &str) {
        let index = node as usize;
        if self.nodes.len() <= index {
            self.nodes.resize_with(index + 1, || None);
        }
        let keys = self.nodes[index].get_or_insert_with(|| NodeKeys::Keys(BTreeSet::new()));
        let NodeKeys::Keys(set) = keys else {
            return;
        };
        if set.contains(key) {
            return;
        }
        if set.len() >= MAX_KEYS_PER_NODE || key.len() > MAX_KEY_BYTES {
            *keys = NodeKeys::Any;
            return;
        }
        set.insert(key.to_string());
    }

    pub(super) fn finish(self) -> VirtualResidualKeysV2 {
        let mut nodes: Vec<VirtualNodeResidualKeysV2> = self
            .nodes
            .into_iter()
            .enumerate()
            .filter_map(|(node, keys)| {
                Some(VirtualNodeResidualKeysV2 {
                    node: node as u32,
                    keys: match keys? {
                        NodeKeys::Keys(set) => Some(set.into_iter().collect()),
                        NodeKeys::Any => None,
                    },
                })
            })
            .collect();
        let bytes = |node: &VirtualNodeResidualKeysV2| {
            node.keys
                .as_ref()
                .map_or(0, |keys| keys.iter().map(String::len).sum::<usize>())
        };
        let mut total: usize = nodes.iter().map(bytes).sum();
        if total > MAX_BYTES {
            let mut largest: Vec<usize> = (0..nodes.len()).collect();
            largest.sort_by_key(|index| Reverse(bytes(&nodes[*index])));
            for index in largest {
                if total <= MAX_BYTES {
                    break;
                }
                total -= bytes(&nodes[index]);
                nodes[index].keys = None;
            }
        }
        VirtualResidualKeysV2 { nodes }
    }
}
