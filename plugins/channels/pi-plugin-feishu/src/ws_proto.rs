#![allow(dead_code)]

use std::collections::HashMap;
use std::time::{Duration, Instant};

pub(crate) const FRAME_METHOD_CONTROL: i32 = 0;
pub(crate) const FRAME_METHOD_DATA: i32 = 1;

pub(crate) const HEADER_TYPE: &str = "type";
pub(crate) const HEADER_MESSAGE_ID: &str = "message_id";
pub(crate) const HEADER_SUM: &str = "sum";
pub(crate) const HEADER_SEQ: &str = "seq";
pub(crate) const HEADER_TRACE_ID: &str = "trace_id";
pub(crate) const HEADER_BIZ_RT: &str = "biz_rt";

pub(crate) const MESSAGE_TYPE_PING: &str = "ping";
pub(crate) const MESSAGE_TYPE_PONG: &str = "pong";
pub(crate) const MESSAGE_TYPE_EVENT: &str = "event";
pub(crate) const MESSAGE_TYPE_CARD: &str = "card";

const WIRE_VARINT: u8 = 0;
const WIRE_FIXED64: u8 = 1;
const WIRE_LEN: u8 = 2;
const WIRE_FIXED32: u8 = 5;

const DEFAULT_FRAGMENT_TTL: Duration = Duration::from_secs(30);
const MAX_FRAGMENTS_PER_MESSAGE: usize = 256;
const MAX_PENDING_MESSAGES: usize = 1024;
const MAX_ASSEMBLED_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ProtoError {
    #[error("unexpected end of protobuf buffer")]
    UnexpectedEof,
    #[error("varint overflow while decoding protobuf field")]
    VarintOverflow,
    #[error("invalid protobuf field number: {0}")]
    InvalidFieldNumber(u32),
    #[error("unsupported protobuf wire type: {0}")]
    UnsupportedWireType(u8),
    #[error("wire type mismatch for field {field}: expected {expected}, got {actual}")]
    WireTypeMismatch {
        field: u32,
        expected: u8,
        actual: u8,
    },
    #[error("invalid UTF-8 string in protobuf field {field}")]
    InvalidUtf8 { field: u32 },
}

/// Key/value metadata header inside a Feishu `pbbp2.Frame` (field 5).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Pbbp2Header {
    pub key: String,
    pub value: String,
}

impl Pbbp2Header {
    fn encode_into(&self, out: &mut Vec<u8>) {
        // Always emit fields 1 & 2 (required in Feishu proto2, valid in proto3).
        encode_bytes_field(1, self.key.as_bytes(), out);
        encode_bytes_field(2, self.value.as_bytes(), out);
    }

    fn decode(input: &[u8]) -> Result<Self, ProtoError> {
        let mut header = Self::default();
        let mut pos = 0;
        while pos < input.len() {
            let (field, wire_type) = decode_tag(input, &mut pos)?;
            match field {
                1 => {
                    expect_wire_type(field, WIRE_LEN, wire_type)?;
                    header.key = decode_string(input, &mut pos, field)?;
                }
                2 => {
                    expect_wire_type(field, WIRE_LEN, wire_type)?;
                    header.value = decode_string(input, &mut pos, field)?;
                }
                _ => skip_unknown_field(input, &mut pos, wire_type)?,
            }
        }
        Ok(header)
    }
}

/// Binary WebSocket frame defined by Feishu `pbbp2.Frame` (tags 1..=9).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Pbbp2Frame {
    pub seq_id: u64,
    pub log_id: u64,
    pub service: i32,
    pub method: i32,
    pub headers: Vec<Pbbp2Header>,
    pub payload_encoding: String,
    pub payload_type: String,
    pub payload: Vec<u8>,
    pub log_id_new: String,
}

impl Pbbp2Frame {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.payload.len());
        // Always write fields 1..=4 even when 0 so Feishu's proto2 server decoder accepts
        // `required` fields (`SeqID`, `LogID`, `service`, `method`) and proto3 decoders match.
        encode_tag(1, WIRE_VARINT, &mut out);
        encode_varint(self.seq_id, &mut out);

        encode_tag(2, WIRE_VARINT, &mut out);
        encode_varint(self.log_id, &mut out);

        encode_tag(3, WIRE_VARINT, &mut out);
        encode_varint(i64::from(self.service) as u64, &mut out);

        encode_tag(4, WIRE_VARINT, &mut out);
        encode_varint(i64::from(self.method) as u64, &mut out);

        let mut header_buf = Vec::new();
        for header in &self.headers {
            header_buf.clear();
            header.encode_into(&mut header_buf);
            encode_bytes_field(5, &header_buf, &mut out);
        }

        if !self.payload_encoding.is_empty() {
            encode_bytes_field(6, self.payload_encoding.as_bytes(), &mut out);
        }
        if !self.payload_type.is_empty() {
            encode_bytes_field(7, self.payload_type.as_bytes(), &mut out);
        }
        if !self.payload.is_empty() {
            encode_bytes_field(8, &self.payload, &mut out);
        }
        if !self.log_id_new.is_empty() {
            encode_bytes_field(9, self.log_id_new.as_bytes(), &mut out);
        }

        out
    }

    pub(crate) fn decode(input: &[u8]) -> Result<Self, ProtoError> {
        let mut frame = Self::default();
        let mut pos = 0;
        while pos < input.len() {
            let (field, wire_type) = decode_tag(input, &mut pos)?;
            match field {
                1 => {
                    expect_wire_type(field, WIRE_VARINT, wire_type)?;
                    frame.seq_id = decode_varint(input, &mut pos)?;
                }
                2 => {
                    expect_wire_type(field, WIRE_VARINT, wire_type)?;
                    frame.log_id = decode_varint(input, &mut pos)?;
                }
                3 => {
                    expect_wire_type(field, WIRE_VARINT, wire_type)?;
                    frame.service = decode_varint(input, &mut pos)? as i32;
                }
                4 => {
                    expect_wire_type(field, WIRE_VARINT, wire_type)?;
                    frame.method = decode_varint(input, &mut pos)? as i32;
                }
                5 => {
                    expect_wire_type(field, WIRE_LEN, wire_type)?;
                    let bytes = decode_bytes(input, &mut pos)?;
                    frame.headers.push(Pbbp2Header::decode(bytes)?);
                }
                6 => {
                    expect_wire_type(field, WIRE_LEN, wire_type)?;
                    frame.payload_encoding = decode_string(input, &mut pos, field)?;
                }
                7 => {
                    expect_wire_type(field, WIRE_LEN, wire_type)?;
                    frame.payload_type = decode_string(input, &mut pos, field)?;
                }
                8 => {
                    expect_wire_type(field, WIRE_LEN, wire_type)?;
                    frame.payload = decode_bytes(input, &mut pos)?.to_vec();
                }
                9 => {
                    expect_wire_type(field, WIRE_LEN, wire_type)?;
                    frame.log_id_new = decode_string(input, &mut pos, field)?;
                }
                _ => skip_unknown_field(input, &mut pos, wire_type)?,
            }
        }
        Ok(frame)
    }

    pub(crate) fn header(&self, key: &str) -> Option<&str> {
        self.headers
            .iter()
            .rev()
            .find(|header| header.key == key)
            .map(|header| header.value.as_str())
    }

    pub(crate) fn header_usize(&self, key: &str) -> Option<usize> {
        self.header(key)?.trim().parse::<usize>().ok()
    }

    pub(crate) fn set_header(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let key = key.into();
        let value = value.into();
        let mut updated = false;
        self.headers.retain_mut(|header| {
            if header.key != key {
                return true;
            }
            if !updated {
                header.value = value.clone();
                updated = true;
                true
            } else {
                false
            }
        });
        if !updated {
            self.headers.push(Pbbp2Header { key, value });
        }
    }
}

struct PendingFragments {
    chunks: Vec<Option<Vec<u8>>>,
    received: usize,
    total_bytes: usize,
    created_at: Instant,
}

/// TTL-bounded reassembler for multi-frame Feishu `pbbp2` data payloads (`sum > 1`).
pub(crate) struct FragmentAssembler {
    ttl: Duration,
    pending: HashMap<String, PendingFragments>,
}

impl FragmentAssembler {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            pending: HashMap::new(),
        }
    }

    pub(crate) fn push(
        &mut self,
        message_id: &str,
        sum: usize,
        seq: usize,
        payload: Vec<u8>,
        now: Instant,
    ) -> Option<Vec<u8>> {
        self.evict_expired(now);

        if sum <= 1 {
            return (seq == 0).then_some(payload);
        }
        if message_id.is_empty()
            || seq >= sum
            || sum > MAX_FRAGMENTS_PER_MESSAGE
            || payload.len() > MAX_ASSEMBLED_BYTES
        {
            return None;
        }

        if !self.pending.contains_key(message_id)
            && self.pending.len() >= MAX_PENDING_MESSAGES
            && let Some(oldest_key) = self
                .pending
                .iter()
                .min_by_key(|(_, entry)| entry.created_at)
                .map(|(key, _)| key.clone())
        {
            self.pending.remove(&oldest_key);
        }

        let entry = self
            .pending
            .entry(message_id.to_owned())
            .or_insert_with(|| PendingFragments {
                chunks: vec![None; sum],
                received: 0,
                total_bytes: 0,
                created_at: now,
            });

        if entry.chunks.len() != sum {
            *entry = PendingFragments {
                chunks: vec![None; sum],
                received: 0,
                total_bytes: 0,
                created_at: now,
            };
        }

        if entry.chunks[seq].is_none() {
            let Some(new_total) = entry.total_bytes.checked_add(payload.len()) else {
                self.pending.remove(message_id);
                return None;
            };
            if new_total > MAX_ASSEMBLED_BYTES {
                self.pending.remove(message_id);
                return None;
            }
            entry.total_bytes = new_total;
            entry.chunks[seq] = Some(payload);
            entry.received += 1;
        }

        if entry.received < sum {
            return None;
        }

        let completed = self.pending.remove(message_id)?;
        let mut combined = Vec::with_capacity(completed.total_bytes);
        for chunk in completed.chunks {
            combined.extend_from_slice(&chunk?);
        }
        Some(combined)
    }

    pub(crate) fn evict_expired(&mut self, now: Instant) -> usize {
        let before = self.pending.len();
        self.pending
            .retain(|_, entry| now.saturating_duration_since(entry.created_at) < self.ttl);
        before - self.pending.len()
    }

    pub(crate) fn len(&self) -> usize {
        self.pending.len()
    }
}

impl Default for FragmentAssembler {
    fn default() -> Self {
        Self::new(DEFAULT_FRAGMENT_TTL)
    }
}

fn encode_tag(field_number: u32, wire_type: u8, out: &mut Vec<u8>) {
    encode_varint((u64::from(field_number) << 3) | u64::from(wire_type), out);
}

fn encode_bytes_field(field_number: u32, bytes: &[u8], out: &mut Vec<u8>) {
    encode_tag(field_number, WIRE_LEN, out);
    encode_varint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn decode_tag(input: &[u8], pos: &mut usize) -> Result<(u32, u8), ProtoError> {
    let raw = decode_varint(input, pos)?;
    let wire_type = (raw & 0x07) as u8;
    let field_number = u32::try_from(raw >> 3).map_err(|_| ProtoError::InvalidFieldNumber(0))?;
    if field_number == 0 {
        return Err(ProtoError::InvalidFieldNumber(0));
    }
    Ok((field_number, wire_type))
}

fn decode_varint(input: &[u8], pos: &mut usize) -> Result<u64, ProtoError> {
    let mut result = 0_u64;
    let mut shift = 0_u32;
    for step in 0..10 {
        if *pos >= input.len() {
            return Err(ProtoError::UnexpectedEof);
        }
        let byte = input[*pos];
        *pos += 1;
        if step == 9 && byte > 1 {
            return Err(ProtoError::VarintOverflow);
        }
        result |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err(ProtoError::VarintOverflow)
}

fn decode_bytes<'a>(input: &'a [u8], pos: &mut usize) -> Result<&'a [u8], ProtoError> {
    let len = usize::try_from(decode_varint(input, pos)?).map_err(|_| ProtoError::UnexpectedEof)?;
    let end = pos.checked_add(len).ok_or(ProtoError::UnexpectedEof)?;
    if end > input.len() {
        return Err(ProtoError::UnexpectedEof);
    }
    let slice = &input[*pos..end];
    *pos = end;
    Ok(slice)
}

fn decode_string(input: &[u8], pos: &mut usize, field: u32) -> Result<String, ProtoError> {
    let bytes = decode_bytes(input, pos)?;
    String::from_utf8(bytes.to_vec()).map_err(|_| ProtoError::InvalidUtf8 { field })
}

fn expect_wire_type(field: u32, expected: u8, actual: u8) -> Result<(), ProtoError> {
    if expected == actual {
        Ok(())
    } else {
        Err(ProtoError::WireTypeMismatch {
            field,
            expected,
            actual,
        })
    }
}

fn skip_unknown_field(input: &[u8], pos: &mut usize, wire_type: u8) -> Result<(), ProtoError> {
    match wire_type {
        WIRE_VARINT => {
            let _ = decode_varint(input, pos)?;
            Ok(())
        }
        WIRE_FIXED64 => {
            let end = pos.checked_add(8).ok_or(ProtoError::UnexpectedEof)?;
            if end > input.len() {
                return Err(ProtoError::UnexpectedEof);
            }
            *pos = end;
            Ok(())
        }
        WIRE_LEN => {
            let _ = decode_bytes(input, pos)?;
            Ok(())
        }
        WIRE_FIXED32 => {
            let end = pos.checked_add(4).ok_or(ProtoError::UnexpectedEof)?;
            if end > input.len() {
                return Err(ProtoError::UnexpectedEof);
            }
            *pos = end;
            Ok(())
        }
        other => Err(ProtoError::UnsupportedWireType(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pbbp2_frame_roundtrips_all_nine_fields_including_varints_and_repeated_headers() {
        let mut frame = Pbbp2Frame {
            seq_id: 0x1234_5678_9abc_def0,
            log_id: 9_876_543_210,
            service: -42,
            method: FRAME_METHOD_DATA,
            headers: vec![
                Pbbp2Header {
                    key: HEADER_TYPE.to_owned(),
                    value: MESSAGE_TYPE_EVENT.to_owned(),
                },
                Pbbp2Header {
                    key: HEADER_MESSAGE_ID.to_owned(),
                    value: "msg-roundtrip-1".to_owned(),
                },
                Pbbp2Header {
                    key: HEADER_SUM.to_owned(),
                    value: "2".to_owned(),
                },
            ],
            payload_encoding: "utf-8".to_owned(),
            payload_type: "application/json".to_owned(),
            payload: br#"{"event":"im.message.receive_v1","seq":1}"#.to_vec(),
            log_id_new: "log-new-uuid-0001".to_owned(),
        };

        assert_eq!(frame.header(HEADER_TYPE), Some(MESSAGE_TYPE_EVENT));
        frame.set_header(HEADER_SUM, "3");
        assert_eq!(frame.header(HEADER_SUM), Some("3"));
        frame.set_header(HEADER_BIZ_RT, "17");
        assert_eq!(frame.header(HEADER_BIZ_RT), Some("17"));
        assert_eq!(frame.headers.len(), 4);

        let encoded = frame.encode();
        // Verify exact protobuf tag bytes for fields 1..=9 are encoded on wire:
        // 1:varint=0x08, 2:varint=0x10, 3:varint=0x18, 4:varint=0x20,
        // 5:len=0x2a, 6:len=0x32, 7:len=0x3a, 8:len=0x42, 9:len=0x4a.
        assert_eq!(encoded[0], 0x08, "field 1 (seq_id) tag must be 0x08");
        for expected_tag in [0x08_u8, 0x10, 0x18, 0x20, 0x2a, 0x32, 0x3a, 0x42, 0x4a] {
            assert!(
                encoded.contains(&expected_tag),
                "encoded bytes missing expected protobuf tag 0x{expected_tag:02x}"
            );
        }

        let decoded = Pbbp2Frame::decode(&encoded).expect("decode 9-field pbbp2 frame");
        assert_eq!(decoded, frame);

        // Append unknown fields across all standard wire types (0=varint, 1=64-bit, 2=len, 5=32-bit)
        // and verify decoder skips them cleanly.
        let mut with_unknowns = encoded.clone();
        // field 15, wire type 0 (varint): (15 << 3) | 0 = 0x78, value 150 = [0x96, 0x01]
        with_unknowns.extend_from_slice(&[0x78, 0x96, 0x01]);
        // field 16, wire type 1 (64-bit): (16 << 3) | 1 = 0x81, 0x01 + 8 bytes
        with_unknowns.extend_from_slice(&[0x81, 0x01, 1, 2, 3, 4, 5, 6, 7, 8]);
        // field 17, wire type 2 (len-delimited): (17 << 3) | 2 = 0x8a, 0x01, len=3, "xyz"
        with_unknowns.extend_from_slice(&[0x8a, 0x01, 0x03, b'x', b'y', b'z']);
        // field 18, wire type 5 (32-bit): (18 << 3) | 5 = 0x95, 0x01 + 4 bytes
        with_unknowns.extend_from_slice(&[0x95, 0x01, 0xaa, 0xbb, 0xcc, 0xdd]);

        let decoded_with_unknowns =
            Pbbp2Frame::decode(&with_unknowns).expect("skip unknown wire types cleanly");
        assert_eq!(decoded_with_unknowns, frame);

        // Zero-valued control ping frame still encodes required fields 1..=4 for Feishu proto2 compatibility.
        let ping = Pbbp2Frame {
            seq_id: 0,
            log_id: 0,
            service: 0,
            method: FRAME_METHOD_CONTROL,
            headers: vec![Pbbp2Header {
                key: HEADER_TYPE.to_owned(),
                value: MESSAGE_TYPE_PING.to_owned(),
            }],
            ..Pbbp2Frame::default()
        };
        let ping_encoded = ping.encode();
        assert_eq!(
            &ping_encoded[..8],
            &[0x08, 0x00, 0x10, 0x00, 0x18, 0x00, 0x20, 0x00]
        );
        assert_eq!(Pbbp2Frame::decode(&ping_encoded).unwrap(), ping);

        // Truncated wire buffer returns error instead of panicking.
        assert!(Pbbp2Frame::decode(&encoded[..encoded.len() - 3]).is_err());
    }

    #[test]
    fn set_header_deduplicates_duplicate_keys_and_matches_header_lookup() {
        let mut frame = Pbbp2Frame {
            seq_id: 7,
            log_id: 9,
            service: 42,
            method: FRAME_METHOD_DATA,
            headers: vec![
                Pbbp2Header {
                    key: HEADER_TYPE.to_owned(),
                    value: MESSAGE_TYPE_EVENT.to_owned(),
                },
                Pbbp2Header {
                    key: HEADER_MESSAGE_ID.to_owned(),
                    value: "msg-dup-1".to_owned(),
                },
                Pbbp2Header {
                    key: HEADER_TYPE.to_owned(),
                    value: MESSAGE_TYPE_CARD.to_owned(),
                },
                Pbbp2Header {
                    key: HEADER_BIZ_RT.to_owned(),
                    value: "1".to_owned(),
                },
                Pbbp2Header {
                    key: HEADER_BIZ_RT.to_owned(),
                    value: "2".to_owned(),
                },
            ],
            ..Pbbp2Frame::default()
        };

        assert_eq!(frame.header(HEADER_TYPE), Some(MESSAGE_TYPE_CARD));
        assert_eq!(frame.header(HEADER_BIZ_RT), Some("2"));

        frame.set_header(HEADER_TYPE, MESSAGE_TYPE_PONG);
        frame.set_header(HEADER_BIZ_RT, "42");

        assert_eq!(frame.header(HEADER_TYPE), Some(MESSAGE_TYPE_PONG));
        assert_eq!(frame.header(HEADER_BIZ_RT), Some("42"));
        assert_eq!(frame.header(HEADER_MESSAGE_ID), Some("msg-dup-1"));
        assert_eq!(
            frame
                .headers
                .iter()
                .filter(|header| header.key == HEADER_TYPE)
                .count(),
            1
        );
        assert_eq!(
            frame
                .headers
                .iter()
                .filter(|header| header.key == HEADER_BIZ_RT)
                .count(),
            1
        );
        assert_eq!(frame.headers.len(), 3);

        let roundtripped = Pbbp2Frame::decode(&frame.encode()).expect("decode deduplicated frame");
        assert_eq!(roundtripped, frame);
        assert_eq!(roundtripped.header(HEADER_TYPE), Some(MESSAGE_TYPE_PONG));
        assert_eq!(roundtripped.header(HEADER_BIZ_RT), Some("42"));
    }

    #[test]
    fn fragment_assembler_reassembles_out_of_order_chunks_and_evicts_expired_partials() {
        let mut assembler = FragmentAssembler::new(Duration::from_secs(10));
        let t0 = Instant::now();

        // Single-fragment pass-through.
        assert_eq!(
            assembler.push("single", 1, 0, b"solo".to_vec(), t0),
            Some(b"solo".to_vec())
        );
        assert_eq!(assembler.len(), 0);

        // Out-of-order 3-part assembly with a duplicate chunk.
        assert_eq!(assembler.push("m1", 3, 2, b"-three".to_vec(), t0), None);
        assert_eq!(assembler.push("m1", 3, 0, b"one".to_vec(), t0), None);
        // Duplicate seq 2 must not count toward completion.
        assert_eq!(assembler.push("m1", 3, 2, b"-three".to_vec(), t0), None);
        assert_eq!(assembler.len(), 1);
        let assembled = assembler.push("m1", 3, 1, b"-two".to_vec(), t0);
        assert_eq!(assembled, Some(b"one-two-three".to_vec()));
        assert_eq!(assembler.len(), 0);

        // Partial message evicted once TTL elapses.
        assert_eq!(assembler.push("stale-1", 2, 0, b"part0".to_vec(), t0), None);
        assert_eq!(assembler.len(), 1);
        assert_eq!(assembler.evict_expired(t0 + Duration::from_secs(5)), 0);
        assert_eq!(assembler.len(), 1);

        let after_ttl = t0 + Duration::from_secs(11);
        // Pushing another message after TTL evicts `stale-1`.
        assert_eq!(
            assembler.push("fresh-1", 2, 0, b"hello".to_vec(), after_ttl),
            None
        );
        assert_eq!(assembler.len(), 1);
        // Late second fragment for `stale-1` starts fresh instead of combining with evicted chunk 0.
        assert_eq!(
            assembler.push("stale-1", 2, 1, b"part1".to_vec(), after_ttl),
            None
        );
        assert_eq!(assembler.len(), 2);
    }
}
