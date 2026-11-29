//! Stack-safe JSON decoding and encoding for explicitly deep wire boundaries.
//!
//! Most product JSON continues to use serde_json's default recursion guard. Callers that
//! intentionally accept deeper values must opt into these helpers with a finite structural depth.

use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Parses one validated number lexeme using the exact legacy `serde_json::Number` domain.
///
/// Semantic raw-JSON equality uses this compatibility seam to retain serde's private
/// positive-integer, negative-integer, and finite-float classes without exposing them publicly.
pub(crate) fn parse_legacy_number<R>(reader: R) -> Result<serde_json::Number, serde_json::Error>
where
    R: std::io::Read,
{
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    let number = serde_json::Number::deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(number)
}

/// Decodes JSON after rejecting documents whose object/array nesting exceeds `max_depth`.
///
/// The explicit structural bound is checked before serde's recursion guard is disabled. The
/// stacker adapter then moves recursive deserialization frames off the caller's finite native
/// stack. A root object or array has depth one; a scalar has depth zero.
pub fn from_slice_with_max_depth<'de, T>(
    input: &'de [u8],
    max_depth: usize,
) -> Result<T, serde_json::Error>
where
    T: Deserialize<'de>,
{
    check_depth(input, max_depth)?;
    let mut deserializer = serde_json::Deserializer::from_slice(input);
    deserializer.disable_recursion_limit();
    let value = T::deserialize(serde_stacker::Deserializer::new(&mut deserializer))?;
    deserializer.end()?;
    Ok(value)
}

/// String variant of [`from_slice_with_max_depth`].
pub fn from_str_with_max_depth<'de, T>(
    input: &'de str,
    max_depth: usize,
) -> Result<T, serde_json::Error>
where
    T: Deserialize<'de>,
{
    from_slice_with_max_depth(input.as_bytes(), max_depth)
}

/// Encodes JSON through a stack-growing serializer and rejects output beyond `max_depth`.
///
/// Encoding precedes the structural check because serde values do not expose a common tree API.
/// Recursive serializer frames are stack-safe during that pass, and callers still receive no
/// over-limit document.
pub fn to_vec_with_max_depth<T>(value: &T, max_depth: usize) -> Result<Vec<u8>, serde_json::Error>
where
    T: ?Sized + Serialize,
{
    let mut encoded = Vec::new();
    let mut serializer = serde_json::Serializer::new(&mut encoded);
    value.serialize(serde_stacker::Serializer::new(&mut serializer))?;
    check_depth(&encoded, max_depth)?;
    Ok(encoded)
}

/// String variant of [`to_vec_with_max_depth`].
pub fn to_string_with_max_depth<T>(value: &T, max_depth: usize) -> Result<String, serde_json::Error>
where
    T: ?Sized + Serialize,
{
    // serde_json emits UTF-8 by construction.
    Ok(String::from_utf8(to_vec_with_max_depth(value, max_depth)?).expect("JSON is UTF-8"))
}

/// Converts a serializable value through the same bounded, stack-safe JSON seam.
pub fn to_value_with_max_depth<T>(
    value: &T,
    max_depth: usize,
) -> Result<serde_json::Value, serde_json::Error>
where
    T: ?Sized + Serialize,
{
    let encoded = to_vec_with_max_depth(value, max_depth)?;
    from_slice_with_max_depth(&encoded, max_depth)
}

/// Copies a serializable value through the bounded, stack-safe JSON seam.
pub fn clone_with_max_depth<T>(value: &T, max_depth: usize) -> Result<T, serde_json::Error>
where
    T: Serialize + DeserializeOwned,
{
    let encoded = to_vec_with_max_depth(value, max_depth)?;
    from_slice_with_max_depth(&encoded, max_depth)
}

/// Compares serializable values by their bounded JSON projections.
pub fn semantically_equal_with_max_depth<L, R>(
    left: &L,
    right: &R,
    max_depth: usize,
) -> Result<bool, serde_json::Error>
where
    L: ?Sized + Serialize,
    R: ?Sized + Serialize,
{
    let left = to_value_with_max_depth(left, max_depth)?;
    let right = to_value_with_max_depth(right, max_depth)?;
    let mut pairs = vec![(&left, &right)];

    while let Some((left, right)) = pairs.pop() {
        match (left, right) {
            (serde_json::Value::Null, serde_json::Value::Null) => {}
            (serde_json::Value::Bool(left), serde_json::Value::Bool(right)) if left == right => {}
            (serde_json::Value::Number(left), serde_json::Value::Number(right))
                if left == right => {}
            (serde_json::Value::String(left), serde_json::Value::String(right))
                if left == right => {}
            (serde_json::Value::Array(left), serde_json::Value::Array(right)) => {
                if left.len() != right.len() {
                    return Ok(false);
                }
                pairs.extend(left.iter().zip(right));
            }
            (serde_json::Value::Object(left), serde_json::Value::Object(right)) => {
                if left.len() != right.len() {
                    return Ok(false);
                }
                for (key, left) in left {
                    let Some(right) = right.get(key) else {
                        return Ok(false);
                    };
                    pairs.push((left, right));
                }
            }
            _ => return Ok(false),
        }
    }

    Ok(true)
}

fn check_depth(input: &[u8], max_depth: usize) -> Result<(), serde_json::Error> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for &byte in input {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth = depth.saturating_add(1);
                if depth > max_depth {
                    return Err(<serde_json::Error as serde::de::Error>::custom(format!(
                        "JSON nesting depth exceeds the limit of {max_depth}"
                    )));
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn nested_json(depth: usize) -> String {
        format!("{}0{}", "[".repeat(depth), "]".repeat(depth))
    }

    #[test]
    fn accepts_the_exact_bound_and_rejects_the_next_container() {
        let accepted = nested_json(512);
        let value: Value = from_str_with_max_depth(&accepted, 512).unwrap();
        assert_eq!(to_string_with_max_depth(&value, 512).unwrap(), accepted);

        let error = from_str_with_max_depth::<Value>(&nested_json(513), 512).unwrap_err();
        assert!(error.to_string().contains("limit of 512"));
        assert!(to_string_with_max_depth(&value, 511).is_err());
    }

    #[test]
    fn strings_and_malformed_prefixes_cannot_confuse_the_depth_scan() {
        let value: Value = from_str_with_max_depth(r#"{"text":"[[[{{{\"}"}"#, 1).unwrap();
        assert_eq!(value, json!({"text": "[[[{{{\"}"}));
        let scalar: Value = from_str_with_max_depth(r#""[{}]""#, 0).unwrap();
        assert_eq!(scalar, "[{}]");

        // An unmatched closer never wraps around the unsigned depth counter. The document is
        // still rejected even when followed by an otherwise deeply nested value.
        let malformed = format!("]{}", nested_json(600));
        assert!(from_str_with_max_depth::<Value>(&malformed, 512).is_err());
    }

    #[test]
    fn bounded_clone_copies_the_exact_depth_without_recursive_clone() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let value: Value = from_str_with_max_depth(&nested_json(512), 512).unwrap();
                let copied = clone_with_max_depth(&value, 512).unwrap();
                assert_eq!(copied, value);

                let over_limit: Value = from_str_with_max_depth(&nested_json(513), 513).unwrap();
                assert!(clone_with_max_depth(&over_limit, 512).is_err());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn semantic_equality_ignores_nested_object_insertion_order() {
        let left: Value =
            serde_json::from_str(r#"{"outer":{"first":1,"second":{"left":2,"right":3}},"tail":4}"#)
                .unwrap();
        let right: Value =
            serde_json::from_str(r#"{"tail":4,"outer":{"second":{"right":3,"left":2},"first":1}}"#)
                .unwrap();
        assert!(semantically_equal_with_max_depth(&left, &right, 8).unwrap());

        assert!(!semantically_equal_with_max_depth(&json!([1, 2]), &json!([2, 1]), 1).unwrap());
    }

    #[test]
    fn semantic_equality_propagates_projection_errors() {
        let over_limit: Value = from_str_with_max_depth(&nested_json(513), 513).unwrap();
        assert!(semantically_equal_with_max_depth(&over_limit, &Value::Null, 512).is_err());
    }
}
