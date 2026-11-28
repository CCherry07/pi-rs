use std::time::Duration;

use pi_core::json::{
    JsonBudget, JsonDocument, JsonErrorKind, JsonKind, JsonPolicy, JsonSyntaxCode,
};

static DEEP_POLICY: JsonPolicy = JsonPolicy::new(
    "test.deep-document",
    4 * 1024 * 1024,
    4 * 1024 * 1024,
    Duration::from_secs(30),
);

static SYNTAX_POLICY: JsonPolicy = JsonPolicy::new(
    "test.syntax",
    1024 * 1024,
    1024 * 1024,
    Duration::from_secs(5),
);

fn nested_arrays(depth: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(depth * 2 + 1);
    bytes.resize(depth, b'[');
    bytes.push(b'0');
    bytes.resize(depth * 2 + 1, b']');
    bytes
}

fn nested_objects(depth: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(depth * 6 + 1);
    for _ in 0..depth {
        bytes.extend_from_slice(br#"{"k":"#);
    }
    bytes.push(b'0');
    bytes.resize(bytes.len() + depth, b'}');
    bytes
}

fn nested_alternating(depth: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(depth * 4 + 1);
    let mut closers = Vec::with_capacity(depth);
    for index in 0..depth {
        if index % 2 == 0 {
            bytes.push(b'[');
            closers.push(b']');
        } else {
            bytes.extend_from_slice(br#"{"k":"#);
            closers.push(b'}');
        }
    }
    bytes.push(b'0');
    bytes.extend(closers.into_iter().rev());
    bytes
}

fn parse(
    bytes: Vec<u8>,
    policy: &'static JsonPolicy,
) -> Result<JsonDocument, pi_core::json::JsonError> {
    let mut budget = JsonBudget::start(policy, None)?;
    JsonDocument::parse_owned(bytes, &mut budget)
}

#[test]
fn parse_accepts_one_hundred_thousand_nested_arrays_objects_and_alternating_values_on_small_stack()
{
    let arrays = nested_arrays(100_000);
    let objects = nested_objects(100_000);
    let alternating = nested_alternating(100_000);

    std::thread::Builder::new()
        .name("deep-json-parse".to_string())
        .stack_size(64 * 1024)
        .spawn(move || {
            assert_eq!(
                parse(arrays, &DEEP_POLICY).unwrap().root_kind(),
                JsonKind::Array
            );
            assert_eq!(
                parse(objects, &DEEP_POLICY).unwrap().root_kind(),
                JsonKind::Object
            );
            assert_eq!(
                parse(alternating, &DEEP_POLICY).unwrap().root_kind(),
                JsonKind::Array
            );
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn rejects_one_hundred_thousand_level_truncated_arrays_objects_and_alternating_values_on_small_stack()
 {
    let mut arrays = nested_arrays(100_000);
    let mut objects = nested_objects(100_000);
    let mut alternating = nested_alternating(100_000);
    arrays.pop();
    objects.pop();
    alternating.pop();

    std::thread::Builder::new()
        .name("deep-json-truncated".to_string())
        .stack_size(64 * 1024)
        .spawn(move || {
            for bytes in [arrays, objects, alternating] {
                let error = parse(bytes, &DEEP_POLICY).unwrap_err();
                assert_eq!(
                    error.kind,
                    JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedEof)
                );
                assert!(error.offset.is_some());
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn validation_uses_exact_reader_settings() {
    for rejected in [
        b"".as_slice(),
        b"// comment\n0".as_slice(),
        b"[0,]".as_slice(),
        b"0 1".as_slice(),
        b"0 trailing".as_slice(),
    ] {
        assert!(
            parse(rejected.to_vec(), &SYNTAX_POLICY).is_err(),
            "{rejected:?}"
        );
    }

    let duplicate = br#" {"same":1,"same":2} "#.to_vec();
    let document = parse(duplicate.clone(), &SYNTAX_POLICY).unwrap();
    assert_eq!(document.as_document_bytes(), duplicate);
    assert_eq!(document.as_value_bytes(), br#"{"same":1,"same":2}"#);

    for accepted in [
        b"1234567890123456789012345678901234567890".as_slice(),
        b"1e999999999999999999999999999999999999".as_slice(),
        br#"{"escaped\u006ename":"escaped\nvalue"}"#,
    ] {
        parse(accepted.to_vec(), &SYNTAX_POLICY).unwrap();
    }
}

#[test]
fn syntax_and_utf8_error_codes_are_backend_independent() {
    let cases: &[(&[u8], JsonErrorKind)] = &[
        (&[b'"', 0xff, b'"'], JsonErrorKind::InvalidUtf8),
        (&[b'[', 0xff, b']'], JsonErrorKind::InvalidUtf8),
        (b"true\xff", JsonErrorKind::InvalidUtf8),
        (b"[true\xff]", JsonErrorKind::InvalidUtf8),
        (b"{\"x\":null\xff}", JsonErrorKind::InvalidUtf8),
        (b"tru\xff", JsonErrorKind::InvalidUtf8),
        (b"1\xff", JsonErrorKind::InvalidUtf8),
        (&[0xc0, 0x80], JsonErrorKind::InvalidUtf8),
        (&[0xe2, 0x82], JsonErrorKind::InvalidUtf8),
        (&[0xed, 0xa0, 0x80], JsonErrorKind::InvalidUtf8),
        (&[0xf4, 0x90, 0x80, 0x80], JsonErrorKind::InvalidUtf8),
        (
            &[0xc3, 0xa9],
            JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedToken),
        ),
        (
            b"true\xc3\xa9",
            JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedToken),
        ),
        (
            br#""line
break""#,
            JsonErrorKind::Syntax(JsonSyntaxCode::InvalidString),
        ),
        (
            br#""\uD800""#,
            JsonErrorKind::Syntax(JsonSyntaxCode::InvalidString),
        ),
        (b"01", JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber)),
        (b"--", JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber)),
        (
            b"-- 1e+",
            JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber),
        ),
        (
            b"--e+",
            JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber),
        ),
        (b"01.", JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber)),
        (b"1..", JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber)),
        (
            b"1.e+",
            JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber),
        ),
        (
            b"1e++",
            JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber),
        ),
        (
            b"1e x",
            JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber),
        ),
        (
            b"1. x",
            JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber),
        ),
        (b"- x", JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber)),
        (
            b"[1e x]",
            JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber),
        ),
        (
            b"[1.]",
            JsonErrorKind::Syntax(JsonSyntaxCode::InvalidNumber),
        ),
        (b"1.", JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedEof)),
        (b"[1.", JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedEof)),
        (b"1e", JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedEof)),
        (
            b"1e \t\r\n",
            JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedEof),
        ),
        (b"1e+", JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedEof)),
        (b"-", JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedEof)),
        (
            b"[0,]",
            JsonErrorKind::Syntax(JsonSyntaxCode::UnexpectedToken),
        ),
        (b"0 1", JsonErrorKind::Syntax(JsonSyntaxCode::TrailingData)),
    ];

    for (bytes, expected) in cases {
        let error = parse(bytes.to_vec(), &SYNTAX_POLICY).unwrap_err();
        assert_eq!(&error.kind, expected, "{bytes:?}: {error:?}");
    }
}

#[test]
fn document_and_value_ranges_and_root_kind_are_exact() {
    let bytes = b" \r\n {\"answer\":42} \t".to_vec();
    let document = parse(bytes.clone(), &SYNTAX_POLICY).unwrap();

    assert_eq!(document.as_document_bytes(), bytes);
    assert_eq!(document.as_value_bytes(), br#"{"answer":42}"#);
    assert_eq!(document.byte_len(), bytes.len());
    assert_eq!(document.root_kind(), JsonKind::Object);

    let compact = parse(br#"{"answer":42}"#.to_vec(), &SYNTAX_POLICY).unwrap();
    assert!(document.wire_eq(&compact));
}
