use napi::bindgen_prelude::{Buffer, Uint8Array};
use pi_core::json::JsonDocument;

fn frame_to_buffer(frame: &JsonDocument) -> Buffer {
    frame.as_document_bytes().to_vec().into()
}

fn frame_to_uint8_array(frame: &JsonDocument) -> Uint8Array {
    frame.as_document_bytes().to_vec().into()
}

fn buffer_bytes(buffer: &Buffer) -> Vec<u8> {
    buffer.as_ref().to_vec()
}

fn uint8_array_bytes(array: &Uint8Array) -> Vec<u8> {
    array.as_ref().to_vec()
}

/// Fixture-only stand-in for the future byte dispatch. The public NAPI host
/// remains string-based until the Task 11 cutover.
fn dispatch_fixture(
    frame: &JsonDocument,
    callback: impl FnOnce(Uint8Array) -> Option<Buffer>,
) -> Vec<u8> {
    match callback(frame_to_uint8_array(frame)) {
        None => b"{}".to_vec(),
        Some(buffer) => {
            let value = buffer_bytes(&buffer);
            let mut envelope = Vec::with_capacity(value.len().saturating_add(10));
            envelope.extend_from_slice(br#"{"value":"#);
            envelope.extend_from_slice(&value);
            envelope.push(b'}');
            envelope
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use pi_core::json::{JsonBudget, JsonPolicy};

    use super::*;

    static POLICY: JsonPolicy = JsonPolicy::new(
        "napi.raw-protocol.fixture",
        1024 * 1024,
        0,
        Duration::from_secs(5),
    );

    fn document(bytes: &[u8]) -> JsonDocument {
        let mut budget = JsonBudget::start(&POLICY, None).unwrap();
        JsonDocument::parse_owned(bytes.to_vec(), &mut budget).unwrap()
    }

    #[test]
    fn raw_protocol_buffer_and_uint8array_helpers_preserve_exact_bytes() {
        let frame = document(br#" {"duplicate":1e+02,"duplicate":2,"escaped":"x\\ty"} "#);
        assert_eq!(
            buffer_bytes(&frame_to_buffer(&frame)),
            frame.as_document_bytes()
        );
        assert_eq!(
            uint8_array_bytes(&frame_to_uint8_array(&frame)),
            frame.as_document_bytes()
        );
    }

    #[test]
    fn raw_protocol_fixture_dispatch_distinguishes_absence_from_present_null() {
        let frame = document(
            br#"{"type":"invoke","invocation":{"invocationId":"i","generationId":"g","callbackId":"c","kind":"tool","payload":{"n":1e+02}}}"#,
        );
        let mut observed = Vec::new();
        let absent = dispatch_fixture(&frame, |bytes| {
            observed = uint8_array_bytes(&bytes);
            None
        });
        assert_eq!(observed, frame.as_document_bytes());
        assert_eq!(absent.as_slice(), b"{}");

        let present_null = dispatch_fixture(&frame, |_| Some(Buffer::from(b"null".to_vec())));
        assert_eq!(present_null.as_slice(), br#"{"value":null}"#);
    }
}
