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
//! They are kept in the block metadata as hashes, so that a query for a key
//! outside the layout reads a residual `value` leaf only if the key may be in
//! it. The keys of a node are recorded up to a bound, and past it the node may
//! hold any key.

use std::cmp::Reverse;
use std::collections::HashSet;

use databend_storages_common_table_meta::meta::VirtualResidualKeysV2;

/// Distinct keys recorded for one node.
const MAX_KEYS_PER_NODE: usize = 64;
/// Key hashes of a sidecar recorded in its block metadata, 4 bytes each.
/// Past it, the nodes with the most keys may hold any key.
const MAX_KEY_HASHES: usize = 1024;

/// The residual keys of the object nodes seen in the rows of a sidecar.
#[derive(Default)]
pub(super) struct ResidualKeysCollector {
    /// By node; `None` for a node without residual keys.
    nodes: Vec<Option<NodeKeys>>,
}

enum NodeKeys {
    /// Their [`VirtualResidualKeysV2::key_hash`].
    Hashes(HashSet<u32>),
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
        let keys = self.nodes[index].get_or_insert_with(|| NodeKeys::Hashes(HashSet::new()));
        let NodeKeys::Hashes(hashes) = keys else {
            return;
        };
        let hash = VirtualResidualKeysV2::key_hash(node, key);
        if hashes.contains(&hash) {
            return;
        }
        if hashes.len() >= MAX_KEYS_PER_NODE {
            *keys = NodeKeys::Any;
            return;
        }
        hashes.insert(hash);
    }

    pub(super) fn finish(mut self) -> VirtualResidualKeysV2 {
        let key_count = |keys: &Option<NodeKeys>| match keys {
            Some(NodeKeys::Hashes(hashes)) => hashes.len(),
            _ => 0,
        };
        let mut total: usize = self.nodes.iter().map(key_count).sum();
        if total > MAX_KEY_HASHES {
            let mut largest: Vec<usize> = (0..self.nodes.len()).collect();
            largest.sort_by_key(|node| Reverse(key_count(&self.nodes[*node])));
            for node in largest {
                if total <= MAX_KEY_HASHES {
                    break;
                }
                total -= key_count(&self.nodes[node]);
                self.nodes[node] = Some(NodeKeys::Any);
            }
        }

        let mut hashes = Vec::with_capacity(total);
        let mut any_key_nodes = Vec::new();
        for (node, keys) in self.nodes.into_iter().enumerate() {
            match keys {
                Some(NodeKeys::Hashes(node_hashes)) => hashes.extend(node_hashes),
                Some(NodeKeys::Any) => any_key_nodes.push(node as u32),
                None => {}
            }
        }
        // Keys of different nodes may share a hash.
        hashes.sort_unstable();
        hashes.dedup();
        VirtualResidualKeysV2 {
            key_hashes: VirtualResidualKeysV2::encode_key_hashes(&hashes),
            any_key_nodes,
        }
    }
}
