use std::io::{self, BufRead, Read};
use std::time::Duration;

use pi_core::json::{JsonBudget, JsonErrorKind, JsonPolicy, read_json_line};

static LINE_POLICY: JsonPolicy = JsonPolicy::new("test.jsonl-line", 8, 0, Duration::from_secs(5));

static FRAMING_POLICY: JsonPolicy =
    JsonPolicy::new("test.jsonl-framing", 1024, 0, Duration::from_secs(5));

struct OneBuffer {
    bytes: Vec<u8>,
    consumed: usize,
}

impl Read for OneBuffer {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let length = available.len().min(output.len());
        output[..length].copy_from_slice(&available[..length]);
        self.consume(length);
        Ok(length)
    }
}

impl BufRead for OneBuffer {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        Ok(&self.bytes[self.consumed..])
    }

    fn consume(&mut self, amount: usize) {
        self.consumed = (self.consumed + amount).min(self.bytes.len());
    }
}

#[test]
fn jsonl_reader_rejects_limit_plus_one_before_full_line_allocation() {
    let mut reader = OneBuffer {
        bytes: b"123456789\n".to_vec(),
        consumed: 0,
    };
    let mut budget = JsonBudget::start(&LINE_POLICY, None).unwrap();

    let error = read_json_line(&mut reader, 41, &mut budget).unwrap_err();
    assert_eq!(
        error.kind,
        JsonErrorKind::InputLimitExceeded {
            policy: "test.jsonl-line",
            limit: 8,
        }
    );
    assert_eq!(
        reader.consumed, 0,
        "the oversized chunk must not be retained"
    );
    assert_eq!(budget.input_used(), 0);
}

#[test]
fn jsonl_reader_preserves_lf_crlf_and_unterminated_ranges() {
    let mut reader = io::Cursor::new(b"one\ntwo\r\nthree".to_vec());
    let mut budget = JsonBudget::start(&FRAMING_POLICY, None).unwrap();

    let first = read_json_line(&mut reader, 100, &mut budget)
        .unwrap()
        .unwrap();
    assert_eq!(first.bytes, b"one");
    assert_eq!(first.source_range, 100..104);
    assert!(first.terminated_by_newline);

    let second = read_json_line(&mut reader, 104, &mut budget)
        .unwrap()
        .unwrap();
    assert_eq!(second.bytes, b"two\r");
    assert_eq!(second.source_range, 104..109);
    assert!(second.terminated_by_newline);

    let third = read_json_line(&mut reader, 109, &mut budget)
        .unwrap()
        .unwrap();
    assert_eq!(third.bytes, b"three");
    assert_eq!(third.source_range, 109..114);
    assert!(!third.terminated_by_newline);
    assert!(
        read_json_line(&mut reader, 114, &mut budget)
            .unwrap()
            .is_none()
    );
}
