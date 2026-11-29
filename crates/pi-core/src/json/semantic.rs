use std::collections::BTreeMap;
use std::io::{Error as IoError, Read};
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use super::compat::parse_legacy_number;
use super::{
    JsonBudget, JsonCursorEvent, JsonDocument, JsonError, JsonErrorKind, JsonFragment, JsonKind,
    JsonStringRef,
};

const DEADLINE_CHECK_INTERVAL: usize = 4 * 1024;

/// Semantic policy for comparing validated raw JSON documents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonSemanticPolicy {
    /// Matches the historical `serde_json::Value` reducer behavior where that value domain exists.
    LegacySerdeValue,
}

/// Compares two validated documents under an explicit semantic and resource policy.
///
/// The comparison is iterative. Objects ignore member order and use the final occurrence of a
/// decoded member name, while arrays retain their order. Resource exhaustion is returned as an
/// error rather than being interpreted as inequality.
pub fn semantic_eq(
    left: &JsonDocument,
    right: &JsonDocument,
    policy: JsonSemanticPolicy,
    budget: &mut JsonBudget,
) -> Result<bool, JsonError> {
    admit_documents(left, right, budget)?;
    match policy {
        JsonSemanticPolicy::LegacySerdeValue => legacy_serde_value_eq(left, right, budget),
    }
}

fn admit_documents(
    left: &JsonDocument,
    right: &JsonDocument,
    budget: &mut JsonBudget,
) -> Result<(), JsonError> {
    budget
        .admit_input(u64::try_from(left.byte_len()).expect("JSON document length must fit u64"))?;
    budget
        .admit_input(u64::try_from(right.byte_len()).expect("JSON document length must fit u64"))?;
    budget.checkpoint()
}

fn legacy_serde_value_eq(
    left: &JsonDocument,
    right: &JsonDocument,
    budget: &mut JsonBudget,
) -> Result<bool, JsonError> {
    if left.root_kind() != right.root_kind() {
        budget.charge_work(1)?;
        budget.checkpoint()?;
        return Ok(false);
    }

    let left = IndexedDocument::build(left, budget)?;
    let right = IndexedDocument::build(right, budget)?;
    let mut pairs = vec![(left.root, right.root)];

    while let Some((left_id, right_id)) = pairs.pop() {
        budget.charge_work(1)?;
        budget.checkpoint()?;
        let left_node = left
            .nodes
            .get(left_id)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
        let right_node = right
            .nodes
            .get(right_id)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;

        match (&left_node.value, &right_node.value) {
            (IndexedValue::Scalar(left), IndexedValue::Scalar(right)) => {
                if !scalar_eq(left, right, budget)? {
                    return Ok(false);
                }
            }
            (IndexedValue::Array(left), IndexedValue::Array(right)) => {
                if left.len() != right.len() {
                    return Ok(false);
                }
                reserve_pair_stack(&mut pairs, left.len(), budget)?;
                let mut transitions = LoopWorkProgress::new();
                for (left, right) in left.iter().zip(right).rev() {
                    transitions.advance(budget, 1)?;
                    pairs.push((*left, *right));
                }
                transitions.finish(budget)?;
            }
            (IndexedValue::Object(left), IndexedValue::Object(right)) => {
                if left.entries.len() != right.entries.len() {
                    return Ok(false);
                }
                reserve_pair_stack(&mut pairs, left.entries.len(), budget)?;
                let mut transitions = LoopWorkProgress::new();
                for (name, left_value) in left.entries.iter().rev() {
                    transitions.advance(budget, 1)?;
                    let Some(right_value) = right.lookup(name, budget)? else {
                        return Ok(false);
                    };
                    pairs.push((*left_value, right_value));
                }
                transitions.finish(budget)?;
            }
            _ => return Ok(false),
        }
    }

    Ok(true)
}

fn reserve_pair_stack(
    pairs: &mut Vec<(usize, usize)>,
    additional: usize,
    budget: &mut JsonBudget,
) -> Result<(), JsonError> {
    budget.charge_work(
        u64::try_from(additional).expect("semantic comparison pair count must fit u64"),
    )?;
    pairs.reserve(additional);
    budget.checkpoint()
}

fn scalar_eq(
    left: &JsonFragment<'_>,
    right: &JsonFragment<'_>,
    budget: &mut JsonBudget,
) -> Result<bool, JsonError> {
    if left.kind() != right.kind() {
        return Ok(false);
    }
    match left.kind() {
        JsonKind::Null => Ok(true),
        JsonKind::Bool => Ok(left.as_bool()? == right.as_bool()?),
        JsonKind::Number => number_eq(left.number_lexeme()?, right.number_lexeme()?, budget),
        JsonKind::String => {
            let left = left.as_str(budget)?;
            let right = right.as_str(budget)?;
            budgeted_bytes_eq(left.as_bytes(), right.as_bytes(), budget)
        }
        JsonKind::Array | JsonKind::Object => {
            Err(JsonError::new(JsonErrorKind::InvalidRange, None))
        }
    }
}

struct IndexedDocument<'doc> {
    nodes: Vec<IndexedNode<'doc>>,
    root: usize,
}

struct IndexedNode<'doc> {
    value: IndexedValue<'doc>,
}

enum IndexedValue<'doc> {
    Scalar(JsonFragment<'doc>),
    Array(Vec<usize>),
    Object(ObjectIndex),
}

struct PendingObject {
    members: Vec<(std::ops::Range<usize>, usize)>,
}

enum PendingValue {
    Scalar {
        range: std::ops::Range<usize>,
        kind: JsonKind,
    },
    Array(Vec<usize>),
    Object(PendingObject),
}

struct PendingNode {
    value: PendingValue,
}

enum BuildFrame {
    Array {
        node: usize,
    },
    Object {
        node: usize,
        pending_name: Option<std::ops::Range<usize>>,
    },
}

impl<'doc> IndexedDocument<'doc> {
    fn build(document: &'doc JsonDocument, budget: &mut JsonBudget) -> Result<Self, JsonError> {
        let mut nodes = Vec::<PendingNode>::new();
        let mut stack = Vec::<BuildFrame>::new();
        let mut root = None;

        {
            let mut cursor = document.cursor(budget)?;
            while let Some(event) = cursor.next_event()? {
                match event {
                    JsonCursorEvent::StartArray => {
                        let node = nodes.len();
                        nodes.push(PendingNode {
                            value: PendingValue::Array(Vec::new()),
                        });
                        attach_node(node, &mut nodes, &mut stack, &mut root)?;
                        stack.push(BuildFrame::Array { node });
                    }
                    JsonCursorEvent::EndArray => match stack.pop() {
                        Some(BuildFrame::Array { .. }) => {}
                        _ => return Err(JsonError::new(JsonErrorKind::InvalidRange, None)),
                    },
                    JsonCursorEvent::StartObject => {
                        let node = nodes.len();
                        nodes.push(PendingNode {
                            value: PendingValue::Object(PendingObject {
                                members: Vec::new(),
                            }),
                        });
                        attach_node(node, &mut nodes, &mut stack, &mut root)?;
                        stack.push(BuildFrame::Object {
                            node,
                            pending_name: None,
                        });
                    }
                    JsonCursorEvent::ObjectName(name) => {
                        let Some(BuildFrame::Object { pending_name, .. }) = stack.last_mut() else {
                            return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
                        };
                        if pending_name
                            .replace(source_range(document, name.raw_bytes())?)
                            .is_some()
                        {
                            return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
                        }
                    }
                    JsonCursorEvent::EndObject => match stack.pop() {
                        Some(BuildFrame::Object {
                            pending_name: None, ..
                        }) => {}
                        _ => return Err(JsonError::new(JsonErrorKind::InvalidRange, None)),
                    },
                    JsonCursorEvent::Scalar(fragment) => {
                        let node = nodes.len();
                        nodes.push(PendingNode {
                            value: PendingValue::Scalar {
                                range: fragment.range.clone(),
                                kind: fragment.kind,
                            },
                        });
                        attach_node(node, &mut nodes, &mut stack, &mut root)?;
                    }
                }
            }
        }

        if !stack.is_empty() {
            return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
        }
        let root = root.ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
        budget.charge_work(
            u64::try_from(nodes.len()).expect("pending JSON node count must fit u64"),
        )?;
        let mut indexed_nodes = Vec::with_capacity(nodes.len());
        budget.checkpoint()?;
        let mut materialization = LoopWorkProgress::new();
        for node in nodes {
            materialization.advance(budget, 1)?;
            let value = match node.value {
                PendingValue::Scalar { range, kind } => {
                    IndexedValue::Scalar(JsonFragment::new(document, range, kind))
                }
                PendingValue::Array(children) => IndexedValue::Array(children),
                PendingValue::Object(object) => {
                    let mut index = ObjectIndex::new();
                    for (name, value) in object.members {
                        let name = JsonStringRef::new(document, name).copy_decoded(budget)?;
                        index.insert(name, value, budget)?;
                    }
                    IndexedValue::Object(index)
                }
            };
            indexed_nodes.push(IndexedNode { value });
        }
        materialization.finish(budget)?;

        Ok(Self {
            nodes: indexed_nodes,
            root,
        })
    }
}

fn source_range(
    document: &JsonDocument,
    bytes: &[u8],
) -> Result<std::ops::Range<usize>, JsonError> {
    let source_start = document.source_bytes().as_ptr() as usize;
    let range_start = (bytes.as_ptr() as usize)
        .checked_sub(source_start)
        .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
    let range_end = range_start
        .checked_add(bytes.len())
        .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
    if range_end > document.source_bytes().len() {
        return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
    }
    Ok(range_start..range_end)
}

fn attach_node(
    child: usize,
    nodes: &mut [PendingNode],
    stack: &mut [BuildFrame],
    root: &mut Option<usize>,
) -> Result<(), JsonError> {
    let Some(frame) = stack.last_mut() else {
        if root.replace(child).is_some() {
            return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
        }
        return Ok(());
    };

    match frame {
        BuildFrame::Array { node } => match &mut nodes
            .get_mut(*node)
            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?
            .value
        {
            PendingValue::Array(children) => children.push(child),
            _ => return Err(JsonError::new(JsonErrorKind::InvalidRange, None)),
        },
        BuildFrame::Object { node, pending_name } => {
            let name = pending_name
                .take()
                .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
            match &mut nodes
                .get_mut(*node)
                .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?
                .value
            {
                PendingValue::Object(object) => object.members.push((name, child)),
                _ => return Err(JsonError::new(JsonErrorKind::InvalidRange, None)),
            }
        }
    }
    Ok(())
}

struct ObjectIndex {
    trie: NameTrie,
    entries: Vec<(String, usize)>,
}

impl ObjectIndex {
    fn new() -> Self {
        Self {
            trie: NameTrie::new(),
            entries: Vec::new(),
        }
    }

    fn insert(
        &mut self,
        name: String,
        value: usize,
        budget: &mut JsonBudget,
    ) -> Result<(), JsonError> {
        if let Some(entry) = self.trie.lookup(name.as_bytes(), budget)? {
            self.entries[entry].1 = value;
            budget.charge_work(1)?;
            budget.checkpoint()?;
            return Ok(());
        }

        let entry = self.entries.len();
        self.trie.insert(name.as_bytes(), entry, budget)?;
        self.entries.push((name, value));
        budget.charge_work(1)?;
        budget.checkpoint()
    }

    fn lookup(&self, name: &str, budget: &mut JsonBudget) -> Result<Option<usize>, JsonError> {
        let Some(entry) = self.trie.lookup(name.as_bytes(), budget)? else {
            return Ok(None);
        };
        Ok(self.entries.get(entry).map(|entry| entry.1))
    }
}

struct NameTrie {
    nodes: Vec<NameTrieNode>,
}

struct NameTrieNode {
    children: BTreeMap<u8, usize>,
    entry: Option<usize>,
}

impl NameTrie {
    fn new() -> Self {
        Self {
            nodes: vec![NameTrieNode {
                children: BTreeMap::new(),
                entry: None,
            }],
        }
    }

    fn lookup(&self, name: &[u8], budget: &mut JsonBudget) -> Result<Option<usize>, JsonError> {
        let mut node = 0_usize;
        let mut progress = WorkProgress::new(budget);
        for byte in name {
            progress.advance(1)?;
            let Some(next) = self.nodes[node].children.get(byte).copied() else {
                progress.finish()?;
                return Ok(None);
            };
            node = next;
        }
        progress.advance(1)?;
        progress.finish()?;
        Ok(self.nodes[node].entry)
    }

    fn insert(
        &mut self,
        name: &[u8],
        entry: usize,
        budget: &mut JsonBudget,
    ) -> Result<(), JsonError> {
        let mut node = 0_usize;
        let mut progress = WorkProgress::new(budget);
        for byte in name {
            progress.advance(1)?;
            let next = if let Some(next) = self.nodes[node].children.get(byte).copied() {
                next
            } else {
                let next = self.nodes.len();
                self.nodes.push(NameTrieNode {
                    children: BTreeMap::new(),
                    entry: None,
                });
                self.nodes[node].children.insert(*byte, next);
                next
            };
            node = next;
        }
        progress.advance(1)?;
        self.nodes[node].entry = Some(entry);
        progress.finish()
    }
}

fn number_eq(left: &str, right: &str, budget: &mut JsonBudget) -> Result<bool, JsonError> {
    let left_legacy = parse_legacy_number_budgeted(left, budget)?;
    let right_legacy = parse_legacy_number_budgeted(right, budget)?;

    if let (Some(left), Some(right)) = (left_legacy, right_legacy) {
        return Ok(left == right);
    }

    let left = NormalizedDecimal::parse(left, budget)?;
    let right = NormalizedDecimal::parse(right, budget)?;
    left.eq_budgeted(&right, budget)
}

fn parse_legacy_number_budgeted(
    lexeme: &str,
    budget: &mut JsonBudget,
) -> Result<Option<serde_json::Number>, JsonError> {
    let mut reader = BudgetedNumberRead::new(lexeme.as_bytes(), budget);
    parse_legacy_number_from_budgeted_reader(&mut reader)
}

#[cfg(test)]
fn parse_legacy_number_budgeted_for_test(
    lexeme: &str,
    budget: &mut JsonBudget,
    actual_read_bytes: Arc<AtomicUsize>,
) -> Result<Option<serde_json::Number>, JsonError> {
    let mut reader =
        BudgetedNumberRead::with_observer(lexeme.as_bytes(), budget, actual_read_bytes);
    parse_legacy_number_from_budgeted_reader(&mut reader)
}

fn parse_legacy_number_from_budgeted_reader(
    reader: &mut BudgetedNumberRead<'_, '_>,
) -> Result<Option<serde_json::Number>, JsonError> {
    reader.budget.checkpoint()?;
    let parsed = parse_legacy_number(&mut *reader);
    if let Some(error) = reader.failure.take() {
        return Err(error);
    }
    reader.budget.checkpoint()?;
    Ok(parsed.ok())
}

struct BudgetedNumberRead<'bytes, 'budget> {
    bytes: &'bytes [u8],
    position: usize,
    since_checkpoint: usize,
    budget: &'budget mut JsonBudget,
    failure: Option<JsonError>,
    #[cfg(test)]
    actual_read_bytes: Option<Arc<AtomicUsize>>,
}

impl<'bytes, 'budget> BudgetedNumberRead<'bytes, 'budget> {
    fn new(bytes: &'bytes [u8], budget: &'budget mut JsonBudget) -> Self {
        Self {
            bytes,
            position: 0,
            since_checkpoint: 0,
            budget,
            failure: None,
            #[cfg(test)]
            actual_read_bytes: None,
        }
    }

    #[cfg(test)]
    fn with_observer(
        bytes: &'bytes [u8],
        budget: &'budget mut JsonBudget,
        actual_read_bytes: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            actual_read_bytes: Some(actual_read_bytes),
            ..Self::new(bytes, budget)
        }
    }

    fn record_failure(&mut self, error: JsonError) -> IoError {
        if self.failure.is_none() {
            self.failure = Some(error);
        }
        IoError::other("budgeted legacy JSON number parse failed")
    }

    fn checkpoint(&mut self) -> std::io::Result<()> {
        self.budget
            .checkpoint()
            .map_err(|error| self.record_failure(error))
    }
}

impl Read for BudgetedNumberRead<'_, '_> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if self.failure.is_some() {
            return Err(IoError::other("budgeted legacy JSON number parse failed"));
        }
        if self.since_checkpoint == DEADLINE_CHECK_INTERVAL {
            self.checkpoint()?;
            self.since_checkpoint = 0;
        }
        if self.position == self.bytes.len() {
            self.checkpoint()?;
            return Ok(0);
        }
        if output.is_empty() {
            return Ok(0);
        }

        let available = DEADLINE_CHECK_INTERVAL - self.since_checkpoint;
        let amount = output
            .len()
            .min(self.bytes.len() - self.position)
            .min(available);
        if let Err(error) = self
            .budget
            .charge_work(u64::try_from(amount).expect("number read length must fit u64"))
        {
            return Err(self.record_failure(error));
        }
        output[..amount].copy_from_slice(&self.bytes[self.position..self.position + amount]);
        self.position += amount;
        self.since_checkpoint += amount;
        #[cfg(test)]
        if let Some(actual_read_bytes) = &self.actual_read_bytes {
            actual_read_bytes.fetch_add(amount, Ordering::SeqCst);
        }
        Ok(amount)
    }
}

struct NormalizedDecimal {
    negative: bool,
    digits: Vec<u8>,
    exponent: SignedDecimal,
}

impl NormalizedDecimal {
    fn parse(lexeme: &str, budget: &mut JsonBudget) -> Result<Self, JsonError> {
        let bytes = lexeme.as_bytes();
        let mut progress = WorkProgress::new(budget);
        let mut position = 0_usize;
        let negative = bytes.first() == Some(&b'-');
        if negative {
            progress.advance(1)?;
            position += 1;
        }

        let mut all_digits = Vec::with_capacity(bytes.len());
        let mut fraction_digits = 0_usize;
        let mut in_fraction = false;
        while position < bytes.len() && !matches!(bytes[position], b'e' | b'E') {
            let byte = bytes[position];
            progress.advance(1)?;
            position += 1;
            match byte {
                b'.' if !in_fraction => in_fraction = true,
                b'0'..=b'9' => {
                    all_digits.push(byte - b'0');
                    if in_fraction {
                        fraction_digits = fraction_digits
                            .checked_add(1)
                            .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
                    }
                }
                _ => return Err(JsonError::new(JsonErrorKind::InvalidRange, None)),
            }
        }

        let mut exponent = if position < bytes.len() {
            progress.advance(1)?;
            position += 1;
            let exponent_negative = bytes.get(position) == Some(&b'-');
            if matches!(bytes.get(position), Some(b'+' | b'-')) {
                progress.advance(1)?;
                position += 1;
            }
            let exponent_digits = bytes
                .get(position..)
                .ok_or_else(|| JsonError::new(JsonErrorKind::InvalidRange, None))?;
            SignedDecimal::from_ascii(exponent_negative, exponent_digits, &mut progress)?
        } else {
            SignedDecimal::zero()
        };

        let mut first_nonzero = None;
        let mut last_nonzero = None;
        for (index, digit) in all_digits.iter().copied().enumerate() {
            progress.advance(1)?;
            if digit != 0 {
                first_nonzero.get_or_insert(index);
                last_nonzero = Some(index);
            }
        }
        let Some(first_nonzero) = first_nonzero else {
            progress.finish()?;
            return Ok(Self {
                negative: false,
                digits: vec![0],
                exponent: SignedDecimal::zero(),
            });
        };
        let last_nonzero = last_nonzero.expect("a first nonzero digit guarantees a last one");
        let trailing_zeroes = all_digits.len() - last_nonzero - 1;
        let mut digits = Vec::with_capacity(last_nonzero - first_nonzero + 1);
        for digit in &all_digits[first_nonzero..=last_nonzero] {
            progress.advance(1)?;
            digits.push(*digit);
        }
        progress.finish()?;

        exponent.add_usize(true, fraction_digits, budget)?;
        exponent.add_usize(false, trailing_zeroes, budget)?;

        Ok(Self {
            negative,
            digits,
            exponent,
        })
    }

    fn eq_budgeted(&self, other: &Self, budget: &mut JsonBudget) -> Result<bool, JsonError> {
        if self.negative != other.negative {
            return Ok(false);
        }
        if !budgeted_bytes_eq(&self.digits, &other.digits, budget)? {
            return Ok(false);
        }
        self.exponent.eq_budgeted(&other.exponent, budget)
    }
}

struct SignedDecimal {
    negative: bool,
    // Base-10 digits in least-significant-first order, with no high zeroes.
    magnitude: Vec<u8>,
}

impl SignedDecimal {
    fn zero() -> Self {
        Self {
            negative: false,
            magnitude: vec![0],
        }
    }

    fn from_ascii(
        negative: bool,
        digits: &[u8],
        progress: &mut WorkProgress<'_>,
    ) -> Result<Self, JsonError> {
        if digits.is_empty() {
            return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
        }
        let mut first_nonzero = None;
        for (index, digit) in digits.iter().copied().enumerate() {
            progress.advance(1)?;
            if !digit.is_ascii_digit() {
                return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
            }
            if digit != b'0' {
                first_nonzero.get_or_insert(index);
            }
        }
        let Some(first_nonzero) = first_nonzero else {
            return Ok(Self::zero());
        };
        let mut magnitude = Vec::with_capacity(digits.len() - first_nonzero);
        for digit in digits[first_nonzero..].iter().rev() {
            progress.advance(1)?;
            magnitude.push(*digit - b'0');
        }
        Ok(Self {
            negative,
            magnitude,
        })
    }

    fn add_usize(
        &mut self,
        negative: bool,
        value: usize,
        budget: &mut JsonBudget,
    ) -> Result<(), JsonError> {
        if value == 0 {
            budget.charge_work(1)?;
            return budget.checkpoint();
        }
        let magnitude = magnitude_from_usize(value, budget)?;
        self.add_signed(negative, &magnitude, budget)
    }

    fn add_signed(
        &mut self,
        negative: bool,
        magnitude: &[u8],
        budget: &mut JsonBudget,
    ) -> Result<(), JsonError> {
        if self.negative == negative {
            self.magnitude = add_magnitudes(&self.magnitude, magnitude, budget)?;
        } else {
            match compare_magnitudes(&self.magnitude, magnitude, budget)? {
                std::cmp::Ordering::Greater => {
                    self.magnitude = subtract_magnitudes(&self.magnitude, magnitude, budget)?;
                }
                std::cmp::Ordering::Less => {
                    self.magnitude = subtract_magnitudes(magnitude, &self.magnitude, budget)?;
                    self.negative = negative;
                }
                std::cmp::Ordering::Equal => {
                    self.magnitude.clear();
                    self.magnitude.push(0);
                    self.negative = false;
                }
            }
        }
        if self.magnitude == [0] {
            self.negative = false;
        }
        Ok(())
    }

    fn eq_budgeted(&self, other: &Self, budget: &mut JsonBudget) -> Result<bool, JsonError> {
        if self.negative != other.negative {
            return Ok(false);
        }
        budgeted_bytes_eq(&self.magnitude, &other.magnitude, budget)
    }
}

fn magnitude_from_usize(mut value: usize, budget: &mut JsonBudget) -> Result<Vec<u8>, JsonError> {
    let mut magnitude = Vec::new();
    let mut progress = WorkProgress::new(budget);
    while value > 0 {
        progress.advance(1)?;
        magnitude.push((value % 10) as u8);
        value /= 10;
    }
    progress.finish()?;
    Ok(magnitude)
}

fn compare_magnitudes(
    left: &[u8],
    right: &[u8],
    budget: &mut JsonBudget,
) -> Result<std::cmp::Ordering, JsonError> {
    if left.len() != right.len() {
        budget.charge_work(1)?;
        budget.checkpoint()?;
        return Ok(left.len().cmp(&right.len()));
    }
    let mut progress = WorkProgress::new(budget);
    for (left, right) in left.iter().rev().zip(right.iter().rev()) {
        progress.advance(1)?;
        if left != right {
            let ordering = left.cmp(right);
            progress.finish()?;
            return Ok(ordering);
        }
    }
    progress.finish()?;
    Ok(std::cmp::Ordering::Equal)
}

fn add_magnitudes(
    left: &[u8],
    right: &[u8],
    budget: &mut JsonBudget,
) -> Result<Vec<u8>, JsonError> {
    let length = left.len().max(right.len());
    let mut result = Vec::with_capacity(length + 1);
    let mut carry = 0_u8;
    let mut progress = WorkProgress::new(budget);
    for index in 0..length {
        progress.advance(1)?;
        let sum =
            left.get(index).copied().unwrap_or(0) + right.get(index).copied().unwrap_or(0) + carry;
        result.push(sum % 10);
        carry = sum / 10;
    }
    if carry != 0 {
        progress.advance(1)?;
        result.push(carry);
    }
    progress.finish()?;
    Ok(result)
}

fn subtract_magnitudes(
    larger: &[u8],
    smaller: &[u8],
    budget: &mut JsonBudget,
) -> Result<Vec<u8>, JsonError> {
    let mut result = Vec::with_capacity(larger.len());
    let mut borrow = 0_i8;
    let mut progress = WorkProgress::new(budget);
    for (index, larger) in larger.iter().copied().enumerate() {
        progress.advance(1)?;
        let smaller = smaller.get(index).copied().unwrap_or(0) as i8;
        let mut digit = larger as i8 - smaller - borrow;
        if digit < 0 {
            digit += 10;
            borrow = 1;
        } else {
            borrow = 0;
        }
        result.push(digit as u8);
    }
    if borrow != 0 {
        return Err(JsonError::new(JsonErrorKind::InvalidRange, None));
    }
    while result.len() > 1 && result.last() == Some(&0) {
        progress.advance(1)?;
        result.pop();
    }
    progress.finish()?;
    Ok(result)
}

fn budgeted_bytes_eq(
    left: &[u8],
    right: &[u8],
    budget: &mut JsonBudget,
) -> Result<bool, JsonError> {
    budget.charge_work(1)?;
    if left.len() != right.len() {
        budget.checkpoint()?;
        return Ok(false);
    }
    let mut progress = WorkProgress::new(budget);
    for (left, right) in left.iter().zip(right) {
        progress.advance(1)?;
        if left != right {
            progress.finish()?;
            return Ok(false);
        }
    }
    progress.finish()?;
    Ok(true)
}

struct LoopWorkProgress {
    since_checkpoint: usize,
}

impl LoopWorkProgress {
    fn new() -> Self {
        Self {
            since_checkpoint: 0,
        }
    }

    fn advance(&mut self, budget: &mut JsonBudget, mut amount: usize) -> Result<(), JsonError> {
        while amount > 0 {
            let available = DEADLINE_CHECK_INTERVAL - self.since_checkpoint;
            let step = amount.min(available);
            budget.charge_work(
                u64::try_from(step).expect("semantic loop work amount must fit u64"),
            )?;
            self.since_checkpoint += step;
            amount -= step;
            if self.since_checkpoint == DEADLINE_CHECK_INTERVAL {
                budget.checkpoint()?;
                self.since_checkpoint = 0;
            }
        }
        Ok(())
    }

    fn finish(self, budget: &JsonBudget) -> Result<(), JsonError> {
        budget.checkpoint()
    }
}

struct WorkProgress<'a> {
    budget: &'a mut JsonBudget,
    since_checkpoint: usize,
}

impl<'a> WorkProgress<'a> {
    fn new(budget: &'a mut JsonBudget) -> Self {
        Self {
            budget,
            since_checkpoint: 0,
        }
    }

    fn advance(&mut self, mut amount: usize) -> Result<(), JsonError> {
        while amount > 0 {
            let available = DEADLINE_CHECK_INTERVAL - self.since_checkpoint;
            let step = amount.min(available);
            self.budget
                .charge_work(u64::try_from(step).expect("semantic work amount must fit u64"))?;
            self.since_checkpoint += step;
            amount -= step;
            if self.since_checkpoint == DEADLINE_CHECK_INTERVAL {
                self.budget.checkpoint()?;
                self.since_checkpoint = 0;
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<(), JsonError> {
        self.budget.checkpoint()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use super::*;
    use crate::json::{JsonErrorKind, JsonPolicy};

    static NUMBER_TEST_POLICY: JsonPolicy = JsonPolicy::new(
        "test.semantic-number-reader",
        1024 * 1024,
        1024 * 1024,
        Duration::from_secs(10),
    );

    #[test]
    fn semantic_equality_interrupts_actual_legacy_number_parse() {
        let lexeme = format!("0.{}1", "0".repeat(16 * 1024));
        assert!(serde_json::from_str::<serde_json::Number>(&lexeme).is_ok());
        let actual_read_bytes = Arc::new(AtomicUsize::new(0));
        let observed_read_bytes = Arc::clone(&actual_read_bytes);
        let now = Instant::now();
        let mut budget = JsonBudget::start_with_clock(&NUMBER_TEST_POLICY, None, move || {
            if observed_read_bytes.load(Ordering::SeqCst) < 4 * 1024 {
                now
            } else {
                now + Duration::from_secs(11)
            }
        })
        .unwrap();

        let error = parse_legacy_number_budgeted_for_test(
            &lexeme,
            &mut budget,
            Arc::clone(&actual_read_bytes),
        )
        .unwrap_err();
        assert_eq!(
            error.kind,
            JsonErrorKind::DeadlineExceeded {
                policy: "test.semantic-number-reader",
            }
        );
        assert!(
            (4 * 1024..=4 * 1024 + 1).contains(&actual_read_bytes.load(Ordering::SeqCst)),
            "deadline must follow actual serde reader progress by at most one requested byte",
        );
    }

    #[test]
    fn semantic_equality_exactly_one_outside_fallback_is_budget_observable() {
        let accepted = "-0e9999999999999999999999999999999999999999";
        let outside = format!("1e{}", "9".repeat(400));
        let mut classification_budget = JsonBudget::start(&NUMBER_TEST_POLICY, None).unwrap();
        assert!(
            parse_legacy_number_budgeted(accepted, &mut classification_budget)
                .unwrap()
                .is_some()
        );
        assert!(
            parse_legacy_number_budgeted(&outside, &mut classification_budget)
                .unwrap()
                .is_none()
        );
        let classification_work = classification_budget.work_used();
        let fallback_policy = Box::leak(Box::new(
            JsonPolicy::new(
                "test.semantic-one-outside-fallback",
                1024 * 1024,
                1024 * 1024,
                Duration::from_secs(10),
            )
            .with_max_work_units(classification_work),
        ));
        let mut fallback_budget = JsonBudget::start(fallback_policy, None).unwrap();

        let error = number_eq(accepted, &outside, &mut fallback_budget).unwrap_err();
        assert_eq!(
            error.kind,
            JsonErrorKind::WorkLimitExceeded {
                policy: "test.semantic-one-outside-fallback",
                limit: classification_work,
            }
        );
        assert_eq!(fallback_budget.work_used(), classification_work);
    }

    #[test]
    fn semantic_equality_fallback_canonicalizes_zero() {
        let outside = format!("1e{}", "9".repeat(400));
        assert!(serde_json::from_str::<serde_json::Number>(&outside).is_err());
        let giant_exponent = "9".repeat(400);
        let negative_zero = format!("-0.000e+{giant_exponent}");
        assert!(serde_json::from_str::<serde_json::Number>(&negative_zero).is_ok());
        let mut budget = JsonBudget::start(&NUMBER_TEST_POLICY, None).unwrap();
        let negative_zero = NormalizedDecimal::parse(&negative_zero, &mut budget).unwrap();
        let canonical_zero = NormalizedDecimal::parse("0", &mut budget).unwrap();
        assert!(
            negative_zero
                .eq_budgeted(&canonical_zero, &mut budget)
                .unwrap()
        );
        assert!(!negative_zero.negative);
        assert_eq!(negative_zero.digits, [0]);
        assert!(!negative_zero.exponent.negative);
        assert_eq!(negative_zero.exponent.magnitude, [0]);
    }
}
