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

use std::sync::Arc;

use databend_storages_common_table_meta::meta::BlockMeta;
use databend_storages_common_table_meta::meta::VirtualLayout;
use databend_storages_common_table_meta::meta::VirtualSegmentLayouts;

/// Selects the layout that most rows of the blocks of a rewrite were written
/// with. The output blocks are written with it, so that they share a layout
/// and need no planning.
#[derive(Default)]
pub(crate) struct DominantVirtualLayout {
    /// In the order they were first seen, with the rows written with each.
    layouts: Vec<(Arc<VirtualLayout>, u64)>,
}

impl DominantVirtualLayout {
    /// `layouts` are those of the segment of `block`. A block without a
    /// sidecar of a known layout adds none.
    pub(crate) fn add_block(&mut self, layouts: Option<&VirtualSegmentLayouts>, block: &BlockMeta) {
        if let Some(layout) = layouts
            .zip(block.virtual_block_meta.as_ref())
            .and_then(|(layouts, meta)| layouts.layout_of(meta))
        {
            self.add_rows(layout, block.row_count);
        }
    }

    fn add_rows(&mut self, layout: &VirtualLayout, row_count: u64) {
        match self
            .layouts
            .iter_mut()
            .find(|(seen, _)| seen.schema_fingerprint == layout.schema_fingerprint)
        {
            Some((_, rows)) => *rows += row_count,
            None => self.layouts.push((Arc::new(layout.clone()), row_count)),
        }
    }

    /// The first layout seen breaks a tie.
    pub(crate) fn build(self) -> Option<Arc<VirtualLayout>> {
        self.layouts
            .into_iter()
            .rev()
            .max_by_key(|(_, rows)| *rows)
            .map(|(layout, _)| layout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_selects_the_layout_of_most_rows() {
        let layout = |id: u8| VirtualLayout {
            schema_fingerprint: [id; 16],
            leaf_count: 0,
            names: Vec::new(),
            sources: Vec::new(),
            nodes: Vec::new(),
        };
        let select = |blocks: &[(u8, u64)]| {
            let mut layouts = DominantVirtualLayout::default();
            for &(id, rows) in blocks {
                layouts.add_rows(&layout(id), rows);
            }
            layouts.build().map(|layout| layout.schema_fingerprint[0])
        };
        assert_eq!(select(&[]), None);
        assert_eq!(select(&[(1, 5), (2, 8), (1, 4)]), Some(1));
        assert_eq!(select(&[(2, 5), (1, 5)]), Some(2));
    }
}
