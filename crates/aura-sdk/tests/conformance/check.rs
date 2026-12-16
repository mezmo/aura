//! Comparing what the SDK did with what the case expects.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;

use crate::case::ExpectedCall;
use crate::server::RecordedCall;

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).expect("JSON writes")
}

/// Whether something was printed, and every printed form holds each
/// `contains` text and no `lacks` text.
fn printed_as_expected(expected: &Value, printed: &[Value]) -> bool {
    let texts = |key: &str| -> Vec<&str> {
        expected[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    };
    let forms: Vec<&str> = printed.iter().filter_map(Value::as_str).collect();
    !forms.is_empty()
        && forms.iter().all(|form| {
            texts("contains").iter().all(|text| form.contains(text))
                && !texts("lacks").iter().any(|text| form.contains(text))
        })
}

/// Whether the actual value matches the expected one, at any depth. An
/// error that keeps AURA's words renders them under `printed`: where the
/// case gives `contains` and `lacks` there, they are checked over every
/// printed form, and where it leaves `printed` out, the words are not
/// checked and the rest is compared.
fn value_matches(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => {
            let printed_matches = match (
                expected.get("printed"),
                actual.get("printed").and_then(Value::as_array),
            ) {
                (Some(predicate), Some(printed)) if predicate.is_object() => {
                    printed_as_expected(predicate, printed)
                }
                (Some(expected), _) => actual.get("printed") == Some(expected),
                (None, _) => true,
            };
            let keys = |object: &serde_json::Map<String, Value>| -> Vec<String> {
                object
                    .keys()
                    .filter(|key| *key != "printed")
                    .cloned()
                    .collect()
            };
            printed_matches
                && keys(expected) == keys(actual)
                && expected
                    .iter()
                    .filter(|(key, _)| *key != "printed")
                    .all(|(key, value)| value_matches(value, &actual[key]))
        }
        (Value::Array(expected), Value::Array(actual)) => {
            expected.len() == actual.len()
                && expected
                    .iter()
                    .zip(actual)
                    .all(|(expected, actual)| value_matches(expected, actual))
        }
        _ => expected == actual,
    }
}

fn result_matches(expected: &Value, actual: &Value) -> bool {
    if let (Some(predicate), Some(printed)) = (
        expected.get("ok").filter(|ok| ok.get("contains").is_some()),
        actual.get("printed").and_then(Value::as_array),
    ) {
        return printed_as_expected(predicate, printed);
    }
    value_matches(expected, actual)
}

pub fn results(case: &str, expected: &Value, actual: &Value) {
    let matches = match (expected, actual) {
        (Value::Array(expected), Value::Array(actual)) if expected.len() == actual.len() => {
            expected
                .iter()
                .zip(actual)
                .all(|(expected, actual)| result_matches(expected, actual))
        }
        _ => result_matches(expected, actual),
    };
    assert!(
        matches,
        "case {case}: the result differs\nexpected:\n{}\nactual:\n{}",
        pretty(expected),
        pretty(actual)
    );
}

fn header_values(call: &RecordedCall, name: &str) -> Vec<String> {
    call.headers
        .get_all(name)
        .iter()
        .map(|value| value.to_str().expect("a header holds text").to_owned())
        .collect()
}

/// Whether the text is an idempotency key: 1 to 255 visible ASCII
/// characters.
fn is_idempotency_key(text: &str) -> bool {
    (1..=255).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Checks a header whose value the case binds to a name: it comes once, as
/// a key, with the value every header bound to that name has, and with a
/// value no header bound to another name has.
fn check_bound_header(
    case: &str,
    values_by_binding: &mut BTreeMap<String, String>,
    binding: &str,
    sent: &[String],
    what: &str,
) {
    let [value] = sent else {
        panic!(
            "case {case}: {what} comes {} times, not once: {sent:?}",
            sent.len()
        );
    };
    assert!(
        is_idempotency_key(value),
        "case {case}: {what} is not a key: {value:?}"
    );
    match values_by_binding.get(binding) {
        Some(bound) => assert_eq!(
            bound, value,
            "case {case}: {what} differs from the value bound to `{binding}`"
        ),
        None => {
            let other_binding = values_by_binding
                .iter()
                .find(|(_, bound)| *bound == value)
                .map(|(name, _)| name.clone());
            assert!(
                other_binding.is_none(),
                "case {case}: {what} is the value bound to `{}`, not a value of its own",
                other_binding.unwrap_or_default()
            );
            values_by_binding.insert(binding.to_owned(), value.clone());
        }
    }
}

pub fn calls(case: &str, expected: &[ExpectedCall], actual: &[RecordedCall]) {
    let mut values_by_binding = BTreeMap::new();
    let sent: Vec<String> = actual
        .iter()
        .map(|call| format!("{} {}", call.call, call.request))
        .collect();
    assert_eq!(
        expected.len(),
        actual.len(),
        "case {case}: expected {} calls, the SDK made these:\n{}",
        expected.len(),
        sent.join("\n")
    );
    for (number, (expected, actual)) in expected.iter().zip(actual).enumerate() {
        assert_eq!(expected.call, actual.call, "case {case}: call {number}");
        assert_eq!(
            expected.request, actual.request,
            "case {case}: the request of call {number} ({})",
            actual.call
        );
        for (name, value) in &expected.headers {
            if let Some(binding) = value.get("bind").and_then(Value::as_str) {
                let what = format!("header {name} on call {number} ({})", actual.call);
                let sent = header_values(actual, name);
                check_bound_header(case, &mut values_by_binding, binding, &sent, &what);
                for unwanted in value
                    .get("not")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let unwanted = unwanted.as_str().expect("a `not` value is text");
                    assert!(
                        sent.iter().all(|value| value != unwanted),
                        "case {case}: {what} is {unwanted:?}, which the case says it is not"
                    );
                }
                continue;
            }
            let want: Vec<String> = match value {
                Value::Null => Vec::new(),
                Value::String(text) => vec![text.clone()],
                Value::Array(items) => items
                    .iter()
                    .map(|item| item.as_str().expect("a header value is text").to_owned())
                    .collect(),
                other => panic!("case {case}: not a header value: {other}"),
            };
            assert_eq!(
                want,
                header_values(actual, name),
                "case {case}: header {name} on call {number} ({})",
                actual.call
            );
        }
        if let Some(http_version) = &expected.http_version {
            assert_eq!(
                http_version,
                &format!("{:?}", actual.http_version),
                "case {case}: the HTTP version of call {number} ({})",
                actual.call
            );
        }
        if let Some(at_ms) = expected.at_ms {
            let earliest = Duration::from_millis(at_ms);
            assert!(
                (earliest..earliest + LATENESS_ALLOWED).contains(&actual.at),
                "case {case}: call {number} ({}) reached the server at {}ms, \
                 not at {at_ms}ms or within {}ms after",
                actual.call,
                actual.at.as_millis(),
                LATENESS_ALLOWED.as_millis()
            );
        }
    }
}

/// How long after its `at_ms` a call may reach the server. The runner moves
/// the paused clock on in steps and lets loopback I/O land at each one, and
/// on a busy machine a call can still be in flight over a step or two.
const LATENESS_ALLOWED: Duration = Duration::from_millis(250);
