use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pi_core::json::{JsonBudget, JsonBuffer, JsonDocument, JsonErrorKind, JsonPolicy};

static INPUT_POLICY: JsonPolicy = JsonPolicy::new("test.input-limit", 3, 0, Duration::from_secs(5));

static WORK_POLICY: JsonPolicy =
    JsonPolicy::new("test.work-limit", 1024, 0, Duration::from_secs(5)).with_max_work_units(3);

static DEADLINE_POLICY: JsonPolicy =
    JsonPolicy::new("test.deadline", 1024, 0, Duration::from_secs(10));

static EXACT_NULL_POLICY: JsonPolicy =
    JsonPolicy::new("test.exact-null", 4, 0, Duration::from_secs(5));

static DEADLINE_CADENCE_POLICY: JsonPolicy = JsonPolicy::new(
    "test.deadline-cadence",
    32 * 1024,
    0,
    Duration::from_secs(10),
);

static WORK_ACCOUNTING_POLICY: JsonPolicy =
    JsonPolicy::new("test.work-accounting", 1024, 0, Duration::from_secs(5));

static ERROR_SUFFIX_WORK_POLICY: JsonPolicy = JsonPolicy::new(
    "test.error-suffix-work",
    16 * 1024,
    0,
    Duration::from_secs(5),
)
.with_max_work_units(64);

const LARGE_SCALAR_BYTES: u64 = 128 * 1024;
static STREAMING_SCALAR_POLICY: JsonPolicy = JsonPolicy::new(
    "test.streaming-scalars",
    2 * LARGE_SCALAR_BYTES + 7,
    0,
    Duration::from_secs(5),
)
.with_max_work_units(2 * LARGE_SCALAR_BYTES + 64);

#[test]
fn input_limit_fails_before_copy_or_parse() {
    let mut owned_budget = JsonBudget::start(&INPUT_POLICY, None).unwrap();
    let owned_error =
        JsonDocument::parse_owned(vec![b'[', 0xff, b']', b'!'], &mut owned_budget).unwrap_err();
    assert_eq!(
        owned_error.kind,
        JsonErrorKind::InputLimitExceeded {
            policy: "test.input-limit",
            limit: 3,
        }
    );
    assert_eq!(owned_error.offset, None);
    assert_eq!(owned_budget.input_used(), 0);
    assert_eq!(owned_budget.work_used(), 0);

    let source = JsonBuffer::from_vec(vec![b'[', 0xff, b']', b'!']);
    let mut shared_budget = JsonBudget::start(&INPUT_POLICY, None).unwrap();
    let shared_error =
        JsonDocument::parse_shared_range(source, 0..4, &mut shared_budget).unwrap_err();

    assert_eq!(shared_error.kind, owned_error.kind);
    assert_eq!(shared_error.offset, None);
    assert_eq!(shared_budget.input_used(), 0);
    assert_eq!(shared_budget.work_used(), 0);
}

#[test]
fn exact_input_limit_is_accepted_for_owned_and_shared_sources() {
    let mut owned_budget = JsonBudget::start(&EXACT_NULL_POLICY, None).unwrap();
    let owned = JsonDocument::parse_owned(b"null".to_vec(), &mut owned_budget).unwrap();
    assert_eq!(owned.as_value_bytes(), b"null");
    assert_eq!(owned_budget.input_used(), 4);

    let mut shared_budget = JsonBudget::start(&EXACT_NULL_POLICY, None).unwrap();
    let source = JsonBuffer::from_vec(b"xnullz".to_vec());
    let shared = JsonDocument::parse_shared_range(source, 1..5, &mut shared_budget).unwrap();
    assert_eq!(shared.as_value_bytes(), b"null");
    assert_eq!(shared_budget.input_used(), 4);
}

#[test]
fn parser_events_scalars_and_container_transitions_are_charged() {
    let mut null_budget = JsonBudget::start(&WORK_ACCOUNTING_POLICY, None).unwrap();
    JsonDocument::parse_owned(b"null".to_vec(), &mut null_budget).unwrap();
    assert_eq!(null_budget.work_used(), 7);

    let mut scalar_budget = JsonBudget::start(&WORK_ACCOUNTING_POLICY, None).unwrap();
    JsonDocument::parse_owned(br#""x""#.to_vec(), &mut scalar_budget).unwrap();
    assert_eq!(scalar_budget.work_used(), 7);

    let mut container_budget = JsonBudget::start(&WORK_ACCOUNTING_POLICY, None).unwrap();
    JsonDocument::parse_owned(b"[]".to_vec(), &mut container_budget).unwrap();
    assert_eq!(container_budget.work_used(), 9);
}

#[test]
fn large_names_strings_and_numbers_are_validated_with_streaming_work() {
    let scalar_len = usize::try_from(LARGE_SCALAR_BYTES).unwrap();
    let mut object = Vec::with_capacity(2 * scalar_len + 7);
    object.extend_from_slice(b"{\"");
    object.resize(2 + scalar_len, b'k');
    object.extend_from_slice(b"\":\"");
    object.resize(5 + 2 * scalar_len, b'v');
    object.extend_from_slice(b"\"}");

    let mut object_budget = JsonBudget::start(&STREAMING_SCALAR_POLICY, None).unwrap();
    JsonDocument::parse_owned(object, &mut object_budget).unwrap();
    assert!(object_budget.work_used() <= 2 * LARGE_SCALAR_BYTES + 64);

    let mut number = Vec::with_capacity(scalar_len);
    number.push(b'1');
    number.resize(scalar_len, b'2');
    let mut number_budget = JsonBudget::start(&STREAMING_SCALAR_POLICY, None).unwrap();
    JsonDocument::parse_owned(number, &mut number_budget).unwrap();
    assert!(number_budget.work_used() <= LARGE_SCALAR_BYTES + 64);
}

#[test]
fn deadline_is_checked_at_most_every_four_kibibytes() {
    let now = Instant::now();
    let calls = Arc::new(AtomicUsize::new(0));
    let observed_calls = Arc::clone(&calls);
    let mut budget = JsonBudget::start_with_clock(&DEADLINE_CADENCE_POLICY, None, move || {
        let call = observed_calls.fetch_add(1, Ordering::SeqCst);
        if call < 2 {
            now
        } else {
            now + Duration::from_secs(11)
        }
    })
    .unwrap();

    let mut input = Vec::with_capacity(16 * 1024 + 2);
    input.push(b'"');
    input.resize(16 * 1024 + 1, b'x');
    input.push(b'"');

    let error = JsonDocument::parse_owned(input, &mut budget).unwrap_err();
    assert_eq!(
        error.kind,
        JsonErrorKind::DeadlineExceeded {
            policy: "test.deadline-cadence",
        }
    );
    assert!(
        budget.work_used() <= 4 * 1024 + 1,
        "deadline was not checked within 4 KiB: {} work units",
        budget.work_used()
    );
}

#[test]
fn malformed_number_suffix_classification_charges_unread_bytes() {
    let mut input = b"1e ".to_vec();
    input.resize(8 * 1024, b' ');
    input.push(b'x');

    let mut budget = JsonBudget::start(&ERROR_SUFFIX_WORK_POLICY, None).unwrap();
    let error = JsonDocument::parse_owned(input, &mut budget).unwrap_err();

    assert_eq!(
        error.kind,
        JsonErrorKind::WorkLimitExceeded {
            policy: "test.error-suffix-work",
            limit: 64,
        }
    );
    assert_eq!(
        budget.work_used(),
        64,
        "every permitted suffix-scan unit must be reserved before inspection"
    );
}

#[test]
fn work_limit_and_deadline_fail_deterministically() {
    let mut work_budget = JsonBudget::start(&WORK_POLICY, None).unwrap();
    let work_error = JsonDocument::parse_owned(b"null".to_vec(), &mut work_budget).unwrap_err();
    assert_eq!(
        work_error.kind,
        JsonErrorKind::WorkLimitExceeded {
            policy: "test.work-limit",
            limit: 3,
        }
    );

    let now = Instant::now();
    let clock = Arc::new(Mutex::new(now));
    let observed_clock = Arc::clone(&clock);
    let mut deadline_budget = JsonBudget::start_with_clock(&DEADLINE_POLICY, None, move || {
        *observed_clock.lock().unwrap()
    })
    .unwrap();
    *clock.lock().unwrap() = now + Duration::from_secs(11);

    let deadline_error =
        JsonDocument::parse_owned(b"null".to_vec(), &mut deadline_budget).unwrap_err();
    assert_eq!(
        deadline_error.kind,
        JsonErrorKind::DeadlineExceeded {
            policy: "test.deadline",
        }
    );
    // Known in-memory input is admitted before validation performs its first
    // cooperative deadline check.
    assert_eq!(deadline_budget.input_used(), 4);
    assert_eq!(deadline_budget.work_used(), 0);
}

#[test]
fn deadline_uses_the_earlier_inherited_operation_limit() {
    let now = Instant::now();
    let inherited = now + Duration::from_secs(2);
    let clock = Arc::new(Mutex::new(now));
    let observed_clock = Arc::clone(&clock);
    let mut budget = JsonBudget::start_with_clock(&DEADLINE_POLICY, Some(inherited), move || {
        *observed_clock.lock().unwrap()
    })
    .unwrap();

    assert_eq!(budget.deadline(), inherited);
    *clock.lock().unwrap() = inherited;
    let error = JsonDocument::parse_owned(b"null".to_vec(), &mut budget).unwrap_err();
    assert_eq!(
        error.kind,
        JsonErrorKind::DeadlineExceeded {
            policy: "test.deadline",
        }
    );
}

#[test]
fn default_work_ceiling_uses_checked_named_policy_arithmetic() {
    let policy = JsonPolicy::new("test.default-work", 10, 20, Duration::from_secs(1));
    assert_eq!(policy.max_work_units, 16 * (10 + 20) + 1024 * 1024);
}
