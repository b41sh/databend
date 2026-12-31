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

//! Shreds Jsonb rows into the columns of a layout, without losing a byte.
//!
//! Each row is walked once with [`RawJsonb::visit_leaves`], which records
//! what to append to which node on a tape. The tape is applied only once the
//! walk succeeds, so a row that cannot be walked, such as one with object
//! keys out of order, leaves no partial values: it is kept verbatim in the
//! `value` of its root instead. A constant column is walked once and its
//! tape applied for every row.
//!
//! At each slot of a node, which is a row for a root, a field for an object
//! child, and an element for a list element, the node gets one of:
//!
//! | Value at the slot              | `value`                     | `typed_value`        |
//! |--------------------------------|-----------------------------|----------------------|
//! | missing                        | null                        | null                 |
//! | exactly of the scalar kind     | null                        | the value            |
//! | an object at an object node    | its fields not in the layout, or null if none | valid |
//! | an array at a list node        | null                        | valid, its elements  |
//! | anything else, Jsonb null too  | the Jsonb value             | null                 |
//!
//! A value is typed only if decoding it from the typed leaf encodes the same
//! Jsonb bytes; see [`typed_value`].

use std::ops::Range;

use databend_common_exception::ErrorCode;
use databend_common_exception::Result;
use databend_storages_common_table_meta::meta::VirtualLayout;
use databend_storages_common_table_meta::meta::VirtualNodeShape;
use databend_storages_common_table_meta::meta::VirtualTypedKind;
use jsonb::ArrayVisit;
use jsonb::ExtensionValue;
use jsonb::Leaf;
use jsonb::LeafKind;
use jsonb::LeafSpan;
use jsonb::LeafValue;
use jsonb::LeafVisitor;
use jsonb::Number;
use jsonb::ObjectVisit;
use jsonb::RawJsonb;

use super::columns::NodeColumns;
use super::columns::TypedColumns;
use super::columns::TypedValue;
use super::residual_keys::ResidualKeysCollector;

/// The shapes and children of the nodes of a layout, for the walk.
pub(super) struct ShredPlan {
    shapes: Vec<VirtualNodeShape>,
    /// The fields of each object node, in byte order of their names.
    fields: Vec<Vec<(String, u32)>>,
    /// The element node of each list node.
    elements: Vec<Option<u32>>,
    pub(super) children: Vec<Vec<u32>>,
}

impl ShredPlan {
    pub(super) fn new(layout: &VirtualLayout, children: Vec<Vec<u32>>) -> Result<Self> {
        let mut fields = vec![Vec::new(); layout.nodes.len()];
        let mut elements = vec![None; layout.nodes.len()];
        for (node, node_children) in children.iter().enumerate() {
            match layout.nodes[node].shape {
                VirtualNodeShape::Object => {
                    for child in node_children {
                        let name = layout
                            .field_name(&layout.nodes[*child as usize].step)
                            .ok_or_else(|| invalid_layout("an object child is not a field"))?;
                        fields[node].push((name.to_string(), *child));
                    }
                    if !fields[node]
                        .windows(2)
                        .all(|pair| pair[0].0.as_bytes() < pair[1].0.as_bytes())
                    {
                        return Err(invalid_layout("object fields are not in byte order"));
                    }
                }
                VirtualNodeShape::List => elements[node] = node_children.first().copied(),
                VirtualNodeShape::Scalar(_) => (),
            }
        }
        Ok(Self {
            shapes: layout.nodes.iter().map(|node| node.shape.clone()).collect(),
            fields,
            elements,
            children,
        })
    }
}

/// Where a residual `value` comes from.
#[derive(Clone, Copy, Debug)]
enum ValueSource {
    /// A leaf of the row.
    Leaf(LeafSpan),
    /// The whole row, which could not be walked.
    Row,
}

/// What to append to the columns of a node.
#[derive(Clone, Debug)]
enum Op {
    /// No value at the slot.
    Missing(u32),
    /// A residual value; the typed value is missing.
    Value(u32, ValueSource),
    /// A typed value; the residual value is null.
    Typed(u32, TypedValue),
    /// An object at an object node; its fields follow.
    ObjectOpen(u32),
    /// The end of an object, with the residual object of its fields that
    /// are not in the layout, in the scratch buffer.
    ObjectClose(u32, Option<Range<usize>>),
    /// An array of this many elements at a list node; its elements follow.
    List(u32, u32),
}

/// A field of an object that is not in the layout.
struct ResidualMember {
    key: Range<usize>,
    pos: Option<LeafSpan>,
}

/// An object node whose members are being walked.
struct Frame {
    node: u32,
    /// The next field of the node to match.
    cursor: usize,
    /// The first of its residual members.
    residual_start: usize,
}

/// Buffers of a walk, reused for every row.
#[derive(Default)]
pub(super) struct WalkState {
    tape: Vec<Op>,
    frames: Vec<Frame>,
    residual_keys: String,
    residual_members: Vec<ResidualMember>,
    /// Residual objects, referenced by `Op::ObjectClose`.
    scratch: Vec<u8>,
    member: Vec<u8>,
    error: Option<ErrorCode>,
    /// The residual keys of every walked row, kept across rows.
    pub(super) seen_residual_keys: ResidualKeysCollector,
}

impl WalkState {
    /// Walks `doc` from `root` onto the tape. False if the row cannot be
    /// walked; the tape then holds the whole row as the root value.
    pub(super) fn walk(&mut self, plan: &ShredPlan, root: u32, doc: &[u8]) -> bool {
        self.tape.clear();
        self.frames.clear();
        self.residual_keys.clear();
        self.residual_members.clear();
        self.scratch.clear();
        self.error = None;
        let mut visitor = RowVisitor {
            plan,
            state: &mut *self,
            doc,
        };
        let walked = RawJsonb::new(doc)
            .visit_leaves(Slot::Node(root), &mut visitor)
            .is_ok();
        if walked && self.error.is_none() && self.frames.is_empty() {
            return true;
        }
        self.tape.clear();
        self.tape.push(Op::Value(root, ValueSource::Row));
        false
    }

    /// Appends the tape of the last walk of `doc` to the columns.
    pub(super) fn apply(
        &self,
        plan: &ShredPlan,
        columns: &mut [NodeColumns],
        doc: &[u8],
        buffer: super::leaf_tape::RowBuffer<'_>,
    ) -> Result<()> {
        for op in &self.tape {
            match op {
                Op::Missing(node) => {
                    columns[*node as usize].value.push_null();
                    append_typed_missing(plan, columns, *node);
                }
                Op::Value(node, source) => {
                    let columns_of_node = &mut columns[*node as usize];
                    match source {
                        ValueSource::Leaf(pos) => {
                            if pos.kind() != LeafKind::Null {
                                columns_of_node.residual_non_json_null += 1;
                            }
                            columns_of_node.value.push_jsonb(pos, doc)?
                        }
                        ValueSource::Row => {
                            columns_of_node.residual_non_json_null += 1;
                            columns_of_node.value.push(doc)
                        }
                    }
                    append_typed_missing(plan, columns, *node);
                }
                Op::Typed(node, typed) => {
                    let columns = &mut columns[*node as usize];
                    columns.value.push_null();
                    match &mut columns.typed {
                        TypedColumns::Scalar(column) => column.push(*typed, doc, buffer)?,
                        _ => return Err(ErrorCode::Internal("A typed value of a container")),
                    }
                }
                Op::ObjectOpen(node) => match &mut columns[*node as usize].typed {
                    TypedColumns::Object { validity } => validity.append(true),
                    _ => return Err(ErrorCode::Internal("An object at a node of another shape")),
                },
                Op::ObjectClose(node, residual) => {
                    let value = &mut columns[*node as usize].value;
                    match residual {
                        Some(range) => value.push(&self.scratch[range.clone()]),
                        None => value.push_null(),
                    }
                }
                Op::List(node, len) => {
                    let columns = &mut columns[*node as usize];
                    columns.value.push_null();
                    match &mut columns.typed {
                        TypedColumns::List { validity, offsets } => {
                            validity.append(true);
                            let end = offsets.last().copied().unwrap_or(0);
                            let len = i32::try_from(*len).map_err(|_| {
                                ErrorCode::Overflow("Too many array elements in a block")
                            })?;
                            let end = end.checked_add(len).ok_or_else(|| {
                                ErrorCode::Overflow("Too many array elements in a block")
                            })?;
                            offsets.push(end);
                        }
                        _ => {
                            return Err(ErrorCode::Internal("An array at a node of another shape"));
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Appends a missing typed value to `node`, and missing values to the
/// fields of an object node, which have a slot for each of its slots.
pub(super) fn append_typed_missing(plan: &ShredPlan, columns: &mut [NodeColumns], node: u32) {
    match &mut columns[node as usize].typed {
        TypedColumns::Scalar(column) => column.push_null(),
        TypedColumns::Object { validity } => {
            validity.append(false);
            for child in &plan.children[node as usize] {
                columns[*child as usize].value.push_null();
                append_typed_missing(plan, columns, *child);
            }
        }
        TypedColumns::List { validity, offsets } => {
            validity.append(false);
            offsets.push(offsets.last().copied().unwrap_or(0));
        }
    }
}

/// A node of the layout, or a value in the residual of its object.
#[derive(Clone, Copy, Debug)]
enum Slot {
    Node(u32),
    Residual,
}

struct RowVisitor<'s, 'a> {
    plan: &'s ShredPlan,
    state: &'s mut WalkState,
    doc: &'a [u8],
}

impl<'a> LeafVisitor<'a> for RowVisitor<'_, '_> {
    type Node = Slot;

    fn object(&mut self, slot: Slot, _len: usize) -> ObjectVisit {
        match slot {
            Slot::Node(node) if self.plan.shapes[node as usize] == VirtualNodeShape::Object => {
                self.state.tape.push(Op::ObjectOpen(node));
                self.state.frames.push(Frame {
                    node,
                    cursor: 0,
                    residual_start: self.state.residual_members.len(),
                });
                ObjectVisit::Members
            }
            // A residual object, or an object at a node of another shape,
            // is kept whole.
            _ => ObjectVisit::Leaf,
        }
    }

    fn member(&mut self, parent: Slot, key: &'a str) -> Slot {
        let state = &mut *self.state;
        let Some(frame) = state.frames.last_mut() else {
            state.error = Some(ErrorCode::Internal("A member outside of an object"));
            return Slot::Residual;
        };
        if !matches!(parent, Slot::Node(node) if node == frame.node) {
            state.error = Some(ErrorCode::Internal("A member of another object"));
            return Slot::Residual;
        }
        let fields = &self.plan.fields[frame.node as usize];
        while let Some((name, child)) = fields.get(frame.cursor) {
            if name.as_bytes() >= key.as_bytes() {
                break;
            }
            state.tape.push(Op::Missing(*child));
            frame.cursor += 1;
        }
        if let Some((name, child)) = fields.get(frame.cursor)
            && name == key
        {
            frame.cursor += 1;
            return Slot::Node(*child);
        }
        let start = state.residual_keys.len();
        state.residual_keys.push_str(key);
        state.residual_members.push(ResidualMember {
            key: start..state.residual_keys.len(),
            pos: None,
        });
        state.seen_residual_keys.add(frame.node, key);
        Slot::Residual
    }

    fn end_object(&mut self, slot: Slot) {
        let Slot::Node(node) = slot else {
            return;
        };
        let state = &mut *self.state;
        let Some(frame) = state.frames.pop() else {
            state.error = Some(ErrorCode::Internal("An object ends twice"));
            return;
        };
        for (_, child) in &self.plan.fields[node as usize][frame.cursor..] {
            state.tape.push(Op::Missing(*child));
        }
        let residual = match state.write_residual_object(frame.residual_start, self.doc) {
            Ok(residual) => residual,
            Err(err) => {
                state.error = Some(err);
                None
            }
        };
        state.tape.push(Op::ObjectClose(node, residual));
    }

    fn array(&mut self, slot: Slot, len: usize) -> ArrayVisit {
        match slot {
            Slot::Node(node) if self.plan.shapes[node as usize] == VirtualNodeShape::List => {
                match u32::try_from(len) {
                    Ok(len) => {
                        self.state.tape.push(Op::List(node, len));
                        ArrayVisit::Elements
                    }
                    Err(_) => {
                        self.state.error =
                            Some(ErrorCode::Overflow("Too many array elements in a block"));
                        ArrayVisit::Leaf
                    }
                }
            }
            _ => ArrayVisit::Leaf,
        }
    }

    fn element(&mut self, parent: Slot, _index: usize) -> Slot {
        match parent {
            Slot::Node(node) => match self.plan.elements[node as usize] {
                Some(element) => Slot::Node(element),
                None => {
                    self.state.error = Some(ErrorCode::Internal("A list without an element"));
                    Slot::Residual
                }
            },
            Slot::Residual => Slot::Residual,
        }
    }

    fn leaf(&mut self, slot: Slot, leaf: Leaf<'a>) {
        let pos = leaf.span();
        let node = match slot {
            Slot::Residual => {
                match self.state.residual_members.last_mut() {
                    Some(member) if member.pos.is_none() => member.pos = Some(pos),
                    _ => {
                        self.state.error =
                            Some(ErrorCode::Internal("A residual leaf without a key"))
                    }
                }
                return;
            }
            Slot::Node(node) => node,
        };
        let tape = &mut self.state.tape;
        match &self.plan.shapes[node as usize] {
            VirtualNodeShape::Scalar(kind) => match typed_value(kind, &leaf) {
                Some(value) => tape.push(Op::Typed(node, value)),
                None => tape.push(Op::Value(node, ValueSource::Leaf(pos))),
            },
            VirtualNodeShape::Object
                if leaf.kind() == LeafKind::Object && pos.is_empty_container() =>
            {
                tape.push(Op::ObjectOpen(node));
                for (_, child) in &self.plan.fields[node as usize] {
                    tape.push(Op::Missing(*child));
                }
                tape.push(Op::ObjectClose(node, None));
            }
            VirtualNodeShape::List
                if leaf.kind() == LeafKind::Array && pos.is_empty_container() =>
            {
                tape.push(Op::List(node, 0));
            }
            VirtualNodeShape::Object | VirtualNodeShape::List => {
                tape.push(Op::Value(node, ValueSource::Leaf(pos)));
            }
        }
    }
}

impl WalkState {
    /// Writes the residual members from `start` as one Jsonb object into the
    /// scratch buffer, and forgets them. `None` if there are none.
    fn write_residual_object(&mut self, start: usize, doc: &[u8]) -> Result<Option<Range<usize>>> {
        let Some(first) = self.residual_members.get(start) else {
            return Ok(None);
        };
        let keys_start = first.key.start;
        let members = &self.residual_members[start..];
        let begin = self.scratch.len();
        let keys = &self.residual_keys;
        let member = &mut self.member;
        jsonb::write_jsonb_to(&mut self.scratch, |writer| {
            writer.object(members.len(), |object| {
                for residual in members {
                    object.key(&keys[residual.key.clone()])?;
                }
                for residual in members {
                    let pos = residual.pos.ok_or(jsonb::Error::InvalidObject)?;
                    member.clear();
                    pos.write_jsonb_to(doc, member)?;
                    object.value(|value| value.raw(RawJsonb::new(member.as_slice())))?;
                }
                Ok(())
            })
        })
        .map_err(|err| ErrorCode::BadBytes(format!("Cannot write a residual object: {err}")))?;
        let range = begin..self.scratch.len();
        self.residual_members.truncate(start);
        self.residual_keys.truncate(keys_start);
        Ok(Some(range))
    }
}

/// The typed value of `leaf` for `kind`, or `None` if it must stay in the
/// residual `value`. A value is typed only if its type and parameters match
/// exactly, and if the stored bytes are those that the Jsonb encoder writes
/// for the decoded value, so that decoding the typed value restores them:
/// integers in their shortest width, NaN and infinities as their own tags,
/// decimals and timestamps with timezone in their current format.
pub(super) fn typed_value(kind: &VirtualTypedKind, leaf: &Leaf<'_>) -> Option<TypedValue> {
    let pos = leaf.span();
    let len = pos.payload_len();
    match (kind, leaf.kind()) {
        (VirtualTypedKind::Boolean, LeafKind::False) => Some(TypedValue::Boolean(false)),
        (VirtualTypedKind::Boolean, LeafKind::True) => Some(TypedValue::Boolean(true)),
        (VirtualTypedKind::String, LeafKind::String) => Some(TypedValue::Bytes(pos)),
        // The payload of a binary is its extension tag and its bytes.
        (VirtualTypedKind::Binary, LeafKind::Binary) if len >= 1 => Some(TypedValue::Bytes(pos)),
        (
            VirtualTypedKind::Integer | VirtualTypedKind::Int64 | VirtualTypedKind::UInt64,
            LeafKind::Int64 | LeafKind::UInt64,
        ) => {
            let value = match (kind, leaf.value().ok()?) {
                (
                    VirtualTypedKind::Integer | VirtualTypedKind::Int64,
                    LeafValue::Number(Number::Int64(value)),
                ) if value < 0 => value,
                // Zero is encoded as UInt64, so an Int64 zero cannot be restored.
                (VirtualTypedKind::Int64, LeafValue::Number(Number::Int64(value))) if value > 0 => {
                    value
                }
                (
                    VirtualTypedKind::Integer | VirtualTypedKind::UInt64,
                    LeafValue::Number(Number::UInt64(value)),
                ) => i64::try_from(value).ok()?,
                _ => return None,
            };
            let encoded_len = match leaf.kind() {
                LeafKind::Int64 => int64_len(value),
                _ => uint64_len(value as u64),
            };
            (len == encoded_len).then_some(TypedValue::Int64(value))
        }
        (VirtualTypedKind::Float64, LeafKind::Float64) => match leaf.value().ok()? {
            LeafValue::Number(Number::Float64(value)) => {
                let encoded_len = if value.is_finite() { 9 } else { 1 };
                (len == encoded_len).then_some(TypedValue::Float64(value))
            }
            _ => None,
        },
        (VirtualTypedKind::Decimal64 { scale }, LeafKind::Decimal) if len == 10 => {
            match leaf.value().ok()? {
                LeafValue::Number(Number::Decimal64(value)) if value.scale == *scale => {
                    Some(TypedValue::Int64(value.value))
                }
                _ => None,
            }
        }
        (VirtualTypedKind::Decimal128 { scale }, LeafKind::Decimal) if len == 18 => {
            match leaf.value().ok()? {
                LeafValue::Number(Number::Decimal128(value)) if value.scale == *scale => {
                    Some(TypedValue::Int128(value.value))
                }
                _ => None,
            }
        }
        (VirtualTypedKind::Date, LeafKind::Date) if len == 5 => match leaf.value().ok()? {
            LeafValue::Extension(ExtensionValue::Date(value)) => {
                Some(TypedValue::Int32(value.value))
            }
            _ => None,
        },
        (VirtualTypedKind::Timestamp, LeafKind::Timestamp) if len == 9 => {
            match leaf.value().ok()? {
                LeafValue::Extension(ExtensionValue::Timestamp(value)) => {
                    Some(TypedValue::Int64(value.value))
                }
                _ => None,
            }
        }
        (VirtualTypedKind::TimestampNtz, LeafKind::TimestampNtz) if len == 9 => {
            match leaf.value().ok()? {
                LeafValue::Extension(ExtensionValue::TimestampNtz(value)) => {
                    Some(TypedValue::Int64(value.value))
                }
                _ => None,
            }
        }
        // The older format stores the offset in hours, in 10 bytes.
        (VirtualTypedKind::TimestampTz { offset }, LeafKind::TimestampTz) if len == 13 => {
            match leaf.value().ok()? {
                LeafValue::Extension(ExtensionValue::TimestampTz(value))
                    if value.offset == *offset =>
                {
                    Some(TypedValue::Int64(value.value))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// The payload length of an Int64 as the Jsonb encoder writes it.
fn int64_len(value: i64) -> usize {
    if value == 0 {
        1
    } else if i8::try_from(value).is_ok() {
        2
    } else if i16::try_from(value).is_ok() {
        3
    } else if i32::try_from(value).is_ok() {
        5
    } else {
        9
    }
}

/// The payload length of a UInt64 as the Jsonb encoder writes it.
fn uint64_len(value: u64) -> usize {
    if value == 0 {
        1
    } else if u8::try_from(value).is_ok() {
        2
    } else if u16::try_from(value).is_ok() {
        3
    } else if u32::try_from(value).is_ok() {
        5
    } else {
        9
    }
}

fn invalid_layout(message: &str) -> ErrorCode {
    ErrorCode::StorageOther(format!("Invalid virtual column layout: {message}"))
}
