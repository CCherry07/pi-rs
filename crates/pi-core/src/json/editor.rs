use std::collections::HashSet;
use std::ops::Range;

use super::cursor::{collect_array_elements, collect_object_members};
use super::writer::encode_json_string;
use super::{
    JsonBudget, JsonDocument, JsonError, JsonErrorKind, JsonFragment, JsonKind, JsonStringRef,
};

const COPY_CHECK_INTERVAL: usize = 4 * 1024;

/// An explicit occurrence-aware path from the root JSON value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JsonAddress(Vec<JsonAddressSegment>);

impl JsonAddress {
    /// Returns the root address.
    pub fn root() -> Self {
        Self::default()
    }

    /// Returns this address's ordered path segments.
    pub fn segments(&self) -> &[JsonAddressSegment] {
        &self.0
    }
}

impl From<Vec<JsonAddressSegment>> for JsonAddress {
    fn from(segments: Vec<JsonAddressSegment>) -> Self {
        Self(segments)
    }
}

/// One explicit address segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JsonAddressSegment {
    /// An immediate array element, indexed from zero.
    ArrayIndex(usize),
    /// One explicitly selected object-member occurrence.
    ObjectMember {
        /// Decoded member name.
        name: String,
        /// Duplicate-name occurrence selector.
        occurrence: MemberOccurrence,
    },
}

/// Duplicate object-member occurrence selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberOccurrence {
    /// First occurrence in wire order.
    First,
    /// Last occurrence in wire order.
    Last,
    /// Zero-based occurrence in wire order.
    Nth(usize),
}

/// Narrow raw editor for occurrence-addressed replacements and removals.
pub struct JsonEditor<'doc> {
    source: &'doc JsonDocument,
    budget: JsonBudget,
    patches: Vec<Patch>,
    next_order: usize,
    root_kind: JsonKind,
    poisoned: Option<JsonError>,
}

impl<'doc> JsonEditor<'doc> {
    /// Starts an editor over one immutable source document.
    pub fn new(source: &'doc JsonDocument, budget: JsonBudget) -> Self {
        Self {
            source,
            budget,
            patches: Vec::new(),
            next_order: 0,
            root_kind: source.root_kind(),
            poisoned: None,
        }
    }

    /// Replaces the value selected by `address` with exact validated raw bytes.
    pub fn replace(
        &mut self,
        address: &JsonAddress,
        value: JsonFragment<'_>,
    ) -> Result<(), JsonError> {
        self.ensure_active()?;
        let target = self.resolve(address)?;
        self.add_patch(target.value_range, Replacement::Raw(value.share()))?;
        if address.0.is_empty() {
            self.root_kind = value.kind();
        }
        Ok(())
    }

    /// Removes the array element or object-member occurrence selected by `address`.
    pub fn remove(&mut self, address: &JsonAddress) -> Result<(), JsonError> {
        self.ensure_active()?;
        if address.0.is_empty() {
            return Err(JsonError::new(JsonErrorKind::InvalidEdit, None));
        }
        let target = self.resolve(address)?;
        self.add_patch(target.removal_range, Replacement::Empty)
    }

    /// Replaces the unique named member or appends it to the selected object.
    pub fn upsert_object_member(
        &mut self,
        object: &JsonAddress,
        name: &str,
        value: JsonFragment<'_>,
    ) -> Result<(), JsonError> {
        self.ensure_active()?;
        let object_target = self.resolve(object)?;
        if object_target.value_kind != JsonKind::Object {
            return Err(type_mismatch(JsonKind::Object, object_target.value_kind));
        }
        let members = collect_object_members(
            self.source,
            object_target.value_range.clone(),
            &mut self.budget,
        )?;
        let mut matches = Vec::new();
        for (index, member) in members.iter().enumerate() {
            let name_ref = JsonStringRef::new(self.source, member.name_range.clone());
            if name_ref.eq_decoded(name, &mut self.budget)? {
                matches.push(index);
            }
        }
        match matches.as_slice() {
            [index] => self.add_patch(
                members[*index].value_range.clone(),
                Replacement::Raw(value.share()),
            ),
            [] => {
                let insertion = object_target
                    .value_range
                    .end
                    .checked_sub(1)
                    .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidEdit, None))?;
                let already_inserting = self.has_empty_patch_at(insertion)?;
                let leading = if !members.is_empty() || already_inserting {
                    b",".as_slice()
                } else {
                    b""
                };
                let prefix = encode_json_string(name, leading, b":", &mut self.budget)?;
                self.add_patch(
                    insertion..insertion,
                    Replacement::InsertedMember {
                        prefix,
                        value: value.share(),
                    },
                )
            }
            _ => Err(JsonError::new(
                JsonErrorKind::DuplicateField {
                    name: name.to_string(),
                },
                None,
            )),
        }
    }

    /// Overlays every unique member from an object fragment onto the top-level object.
    pub fn overlay_top_level_object(&mut self, overlay: JsonFragment<'_>) -> Result<(), JsonError> {
        self.ensure_active()?;
        match self.overlay_top_level_object_inner(overlay) {
            Ok(()) => Ok(()),
            Err(error) => self.fail(error),
        }
    }

    fn overlay_top_level_object_inner(
        &mut self,
        overlay: JsonFragment<'_>,
    ) -> Result<(), JsonError> {
        if self.source.root_kind() != JsonKind::Object || overlay.kind() != JsonKind::Object {
            return Err(JsonError::new(JsonErrorKind::UnsupportedTransform, None));
        }
        let overlay_document = overlay.share();
        let members = collect_object_members(
            &overlay_document,
            overlay_document.value_range(),
            &mut self.budget,
        )?;
        let mut seen = HashSet::new();
        let mut staged = Vec::with_capacity(members.len());
        for member in members {
            let name_ref = JsonStringRef::new(&overlay_document, member.name_range);
            let name = name_ref.copy_decoded(&mut self.budget)?;
            if !seen.insert(name.clone()) {
                return Err(JsonError::new(JsonErrorKind::DuplicateField { name }, None));
            }
            staged.push((name, member.value_range, member.value_kind));
        }
        for (name, value_range, value_kind) in staged {
            let value = JsonFragment::new(&overlay_document, value_range, value_kind);
            self.upsert_object_member(&JsonAddress::root(), &name, value)?;
        }
        Ok(())
    }

    /// Applies all edits and returns one complete document.
    ///
    /// A no-op returns a shallow source-sharing clone without reparsing.
    pub fn finish(mut self) -> Result<JsonDocument, JsonError> {
        if let Some(error) = self.poisoned.take() {
            return Err(error);
        }
        if self.patches.is_empty() {
            self.budget.checkpoint()?;
            return Ok(self.source.clone());
        }
        self.sort_patches()?;
        let document_range = self.source.document_range();
        let leading = self
            .source
            .value_range()
            .start
            .checked_sub(document_range.start)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidEdit, None))?;
        let trailing = document_range
            .end
            .checked_sub(self.source.value_range().end)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidEdit, None))?;

        let mut final_length = document_range.len();
        let mut pre_admitted_output = 0_usize;
        for index in 0..self.patches.len() {
            self.charge_bookkeeping_unit()?;
            let patch = &self.patches[index];
            if patch.range.start < document_range.start || patch.range.end > document_range.end {
                return Err(JsonError::new(JsonErrorKind::InvalidEdit, None));
            }
            final_length = final_length
                .checked_sub(patch.range.len())
                .and_then(|length| length.checked_add(patch.replacement.len()))
                .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidEdit, None))?;
            pre_admitted_output = pre_admitted_output
                .checked_add(patch.replacement.pre_admitted_output())
                .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidEdit, None))?;
        }
        let remaining_output = final_length
            .checked_sub(pre_admitted_output)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidEdit, None))?;
        self.budget.admit_output(
            u64::try_from(remaining_output).expect("JSON output length must fit u64"),
        )?;
        self.budget.checkpoint()?;

        let mut output = Vec::with_capacity(final_length);
        let mut source_position = document_range.start;
        let patches = std::mem::take(&mut self.patches);
        for patch in patches {
            self.copy_bytes(
                &mut output,
                &self.source.source_bytes()[source_position..patch.range.start],
            )?;
            patch.replacement.write_to(&mut output, &mut self.budget)?;
            source_position = patch.range.end;
        }
        self.copy_bytes(
            &mut output,
            &self.source.source_bytes()[source_position..document_range.end],
        )?;
        if output.len() != final_length {
            return Err(JsonError::new(JsonErrorKind::InvalidEdit, None));
        }
        let value_end = final_length
            .checked_sub(trailing)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidEdit, None))?;
        self.budget.checkpoint()?;
        Ok(JsonDocument::from_validated_parts(
            super::JsonBuffer::from_vec(output),
            0..final_length,
            leading..value_end,
            self.root_kind,
        ))
    }

    fn resolve(&mut self, address: &JsonAddress) -> Result<ResolvedTarget, JsonError> {
        let mut current = ResolvedTarget {
            value_range: self.source.value_range(),
            removal_range: self.source.value_range(),
            value_kind: self.source.root_kind(),
        };
        for segment in &address.0 {
            current = match segment {
                JsonAddressSegment::ArrayIndex(index) => {
                    if current.value_kind != JsonKind::Array {
                        return Err(type_mismatch(JsonKind::Array, current.value_kind));
                    }
                    let elements =
                        collect_array_elements(self.source, current.value_range, &mut self.budget)?;
                    let element = elements
                        .get(*index)
                        .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidEdit, None))?;
                    let removal_range = if elements.len() == 1 {
                        element.item_range.clone()
                    } else if *index + 1 < elements.len() {
                        element.item_range.start..elements[*index + 1].item_range.start
                    } else {
                        elements[*index - 1].item_range.end..element.item_range.end
                    };
                    ResolvedTarget {
                        value_range: element.value_range.clone(),
                        removal_range,
                        value_kind: element.value_kind,
                    }
                }
                JsonAddressSegment::ObjectMember { name, occurrence } => {
                    if current.value_kind != JsonKind::Object {
                        return Err(type_mismatch(JsonKind::Object, current.value_kind));
                    }
                    let members =
                        collect_object_members(self.source, current.value_range, &mut self.budget)?;
                    let mut matching = Vec::new();
                    for (index, member) in members.iter().enumerate() {
                        let candidate = JsonStringRef::new(self.source, member.name_range.clone());
                        if candidate.eq_decoded(name, &mut self.budget)? {
                            matching.push(index);
                        }
                    }
                    let selected = match occurrence {
                        MemberOccurrence::First => matching.first().copied(),
                        MemberOccurrence::Last => matching.last().copied(),
                        MemberOccurrence::Nth(index) => matching.get(*index).copied(),
                    }
                    .ok_or_else(|| {
                        JsonError::new(JsonErrorKind::MissingField { name: name.clone() }, None)
                    })?;
                    let member = &members[selected];
                    let removal_range = if members.len() == 1 {
                        member.member_range.clone()
                    } else if selected + 1 < members.len() {
                        member.member_range.start..members[selected + 1].member_range.start
                    } else {
                        members[selected - 1].member_range.end..member.member_range.end
                    };
                    ResolvedTarget {
                        value_range: member.value_range.clone(),
                        removal_range,
                        value_kind: member.value_kind,
                    }
                }
            };
        }
        Ok(current)
    }

    fn add_patch(
        &mut self,
        range: Range<usize>,
        replacement: Replacement,
    ) -> Result<(), JsonError> {
        for index in 0..self.patches.len() {
            self.charge_bookkeeping_unit()?;
            if ranges_overlap(&range, &self.patches[index].range) {
                return Err(JsonError::new(JsonErrorKind::InvalidEdit, None));
            }
        }
        self.charge_bookkeeping_unit()?;
        let order = self.next_order;
        self.next_order = self
            .next_order
            .checked_add(1)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidEdit, None))?;
        self.patches.push(Patch {
            range,
            replacement,
            order,
        });
        Ok(())
    }

    fn ensure_active(&self) -> Result<(), JsonError> {
        match &self.poisoned {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    fn fail<T>(&mut self, error: JsonError) -> Result<T, JsonError> {
        if self.poisoned.is_none() {
            self.poisoned = Some(error);
        }
        Err(self.poisoned.as_ref().expect("poison was set").clone())
    }

    fn has_empty_patch_at(&mut self, position: usize) -> Result<bool, JsonError> {
        for index in 0..self.patches.len() {
            self.charge_bookkeeping_unit()?;
            let patch = &self.patches[index];
            if patch.range.start == position && patch.range.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn sort_patches(&mut self) -> Result<(), JsonError> {
        for index in 1..self.patches.len() {
            let mut current = index;
            while current > 0 {
                self.charge_bookkeeping_unit()?;
                let previous_key = (
                    self.patches[current - 1].range.start,
                    self.patches[current - 1].order,
                );
                let current_key = (
                    self.patches[current].range.start,
                    self.patches[current].order,
                );
                if previous_key <= current_key {
                    break;
                }
                self.charge_bookkeeping_unit()?;
                self.patches.swap(current - 1, current);
                current -= 1;
            }
        }
        Ok(())
    }

    fn charge_bookkeeping_unit(&mut self) -> Result<(), JsonError> {
        self.budget.charge_work(1)?;
        self.budget.checkpoint()
    }

    fn copy_bytes(&mut self, output: &mut Vec<u8>, bytes: &[u8]) -> Result<(), JsonError> {
        copy_budgeted(output, bytes, &mut self.budget)
    }
}

struct ResolvedTarget {
    value_range: Range<usize>,
    removal_range: Range<usize>,
    value_kind: JsonKind,
}

struct Patch {
    range: Range<usize>,
    replacement: Replacement,
    order: usize,
}

enum Replacement {
    Empty,
    Raw(JsonDocument),
    InsertedMember {
        prefix: Vec<u8>,
        value: JsonDocument,
    },
}

impl Replacement {
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Raw(value) => value.as_value_bytes().len(),
            Self::InsertedMember { prefix, value } => prefix.len() + value.as_value_bytes().len(),
        }
    }

    fn pre_admitted_output(&self) -> usize {
        match self {
            Self::InsertedMember { prefix, .. } => prefix.len(),
            Self::Empty | Self::Raw(_) => 0,
        }
    }

    fn write_to(self, output: &mut Vec<u8>, budget: &mut JsonBudget) -> Result<(), JsonError> {
        match self {
            Self::Empty => Ok(()),
            Self::Raw(value) => copy_budgeted(output, value.as_value_bytes(), budget),
            Self::InsertedMember { prefix, value } => {
                copy_budgeted(output, &prefix, budget)?;
                copy_budgeted(output, value.as_value_bytes(), budget)
            }
        }
    }
}

fn copy_budgeted(
    output: &mut Vec<u8>,
    bytes: &[u8],
    budget: &mut JsonBudget,
) -> Result<(), JsonError> {
    for chunk in bytes.chunks(COPY_CHECK_INTERVAL) {
        budget.charge_work(u64::try_from(chunk.len()).expect("chunk length fits u64"))?;
        budget.checkpoint()?;
        output.extend_from_slice(chunk);
    }
    Ok(())
}

fn ranges_overlap(left: &Range<usize>, right: &Range<usize>) -> bool {
    if left.is_empty() && right.is_empty() {
        return false;
    }
    if left.is_empty() {
        return right.start < left.start && left.start < right.end;
    }
    if right.is_empty() {
        return left.start < right.start && right.start < left.end;
    }
    left.start < right.end && right.start < left.end
}

fn type_mismatch(expected: JsonKind, actual: JsonKind) -> JsonError {
    JsonError::new(JsonErrorKind::TypeMismatch { expected, actual }, None)
}
