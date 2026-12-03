//! The rules of the spec set (`SPEC.md` and `spec/`) that the descriptors
//! show and buf's STANDARD lint does not check.

use prost_reflect::Kind;

use crate::tree;

/// Repeated scalar fields whose items are bare names or numbers by design.
const REPEATED_SCALARS: [&str; 2] = [
    "aura.plugin.v1.HostInfo.serves",
    "aura.plugin.v1.PluginServiceNameResponse.serves",
];

/// The file options a contract file may set. Any other, such as
/// `optimize_for` or `php_namespace`, renames or breaks the code some language
/// generates. Every file sets each of them but `go_package`.
const FILE_OPTIONS: [&str; 5] = [
    "csharp_namespace",
    "go_package",
    "java_multiple_files",
    "java_outer_classname",
    "java_package",
];

/// What protoc's Java output appends to a field's name for its accessors, so
/// a field named another field's name plus one of these renames them.
const JAVA_SUFFIXES: [&str; 10] = [
    "Count",
    "List",
    "Map",
    "Value",
    "Bytes",
    "Builder",
    "BuilderList",
    "OrBuilder",
    "OrBuilderList",
    "Case",
];

/// What protoc's Java and protoc-gen-go's output put before a field's name.
const ACCESSOR_PREFIXES: [&str; 9] = [
    "Get", "Has", "Set", "Clear", "Add", "Put", "Remove", "Contains", "Merge",
];

/// The methods protoc-gen-go generates on every message.
const GO_METHODS: [&str; 5] = [
    "Reset",
    "String",
    "ProtoMessage",
    "ProtoReflect",
    "Descriptor",
];

/// The words a Duration or Timestamp field's docs use to say what unset and
/// what zero mean.
const UNSET_WORDS: [&str; 2] = ["unset", "always set"];
const ZERO_WORDS: [&str; 4] = ["zero", "positive", "at least", "never the zero"];

/// Type names that a glob import of generated code would shadow, from Rust's
/// prelude and the roots of tonic and prost.
const RUST_NAMES: [&str; 16] = [
    "Box",
    "Code",
    "Err",
    "Message",
    "Name",
    "None",
    "Ok",
    "Option",
    "Request",
    "Response",
    "Result",
    "Some",
    "Status",
    "Streaming",
    "String",
    "Vec",
];

/// Python's hard keywords, which protoc's Python output does not escape.
const PYTHON_KEYWORDS: [&str; 35] = [
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

fn assert_none(problems: &[String], rule: &str) {
    assert!(problems.is_empty(), "{rule}\n\n{}", problems.join("\n"));
}

/// The well-known types a oneof case may hold, each a named value.
const WELL_KNOWN_CASES: [&str; 3] = [
    "google.protobuf.Duration",
    "google.protobuf.Empty",
    "google.protobuf.Timestamp",
];

#[test]
fn oneof_cases_hold_named_types() {
    let pool = tree::current();
    let mut problems = Vec::new();
    for message in tree::contract_messages(&pool) {
        for field in message.fields() {
            if field
                .containing_oneof()
                .is_none_or(|oneof| oneof.is_synthetic())
            {
                continue;
            }
            if let Kind::Message(case) = field.kind()
                && case.full_name().starts_with("google.protobuf.")
                && !WELL_KNOWN_CASES.contains(&case.full_name())
            {
                problems.push(format!(
                    "{} is a case of type {}",
                    field.full_name(),
                    case.full_name()
                ));
            }
        }
    }
    assert_none(
        &problems,
        "A oneof case is a scalar, string, bytes, enum, contract message, or \
         google.protobuf's Duration, Empty or Timestamp. `Any`, `Struct`, `Value` and the \
         wrappers name no type a reader can check, and a wrapper adds nothing to a case's \
         own presence.",
    );
}

#[test]
fn repeated_fields_hold_messages() {
    let pool = tree::current();
    let mut problems = Vec::new();
    for message in tree::contract_messages(&pool) {
        for field in message.fields() {
            let item = if field.is_map() {
                match field.kind() {
                    Kind::Message(entry) => entry.map_entry_value_field().kind(),
                    kind => kind,
                }
            } else if field.is_list() {
                field.kind()
            } else {
                continue;
            };
            if !matches!(item, Kind::Message(_)) && !REPEATED_SCALARS.contains(&field.full_name()) {
                problems.push(format!(
                    "{} holds {} items",
                    field.full_name(),
                    tree::kind(&item)
                ));
            }
        }
    }
    assert_none(
        &problems,
        "A repeated field or map value is a message, so each item can gain fields later.",
    );
}

#[test]
fn files_keep_the_contract_layout() {
    let pool = tree::current();
    let mut problems = Vec::new();
    for file in tree::contract_files(&pool) {
        let package = file.package_name();
        if package == tree::V1 {
            continue;
        }
        let stem = file
            .name()
            .rsplit('/')
            .next()
            .and_then(|name| name.strip_suffix(".proto"));
        if stem != package.split('.').nth(2) {
            problems.push(format!("{} holds {package}", file.name()));
        }
    }
    assert_none(
        &problems,
        "aura.plugin.v1 is split into files by capability, and every other package is one \
         file named after it.",
    );
}

#[test]
fn rpcs_take_messages_named_for_them() {
    let pool = tree::current();
    let mut problems = Vec::new();
    for service in pool
        .services()
        .filter(|service| tree::is_contract(service.package_name()))
    {
        for method in service.methods() {
            let (input, output) = (method.input(), method.output());
            let stem = format!("{}{}", service.name(), method.name());
            if input.name() != format!("{stem}Request")
                || output.name() != format!("{stem}Response")
                || input.package_name() != service.package_name()
                || output.package_name() != service.package_name()
            {
                problems.push(format!(
                    "rpc {} does not take `{stem}Request` and return `{stem}Response` of its \
                     own package",
                    method.full_name()
                ));
            }
        }
    }
    assert_none(
        &problems,
        "An RPC takes `{Service}{Rpc}Request` and returns `{Service}{Rpc}Response` of its \
         own package, where buf's STANDARD lint also takes `{Rpc}Request`.",
    );
}

#[test]
fn names_stay_clear_of_generated_code() {
    let pool = tree::current();
    let mut problems = Vec::new();

    for message in tree::contract_messages(&pool) {
        if message.is_map_entry() {
            continue;
        }
        if RUST_NAMES.contains(&message.name()) {
            problems.push(format!("message {} is misnamed", message.full_name()));
        }
        for field in message.fields() {
            if PYTHON_KEYWORDS.contains(&field.name()) {
                problems.push(format!("field {} is misnamed", field.full_name()));
            }
        }
        for oneof in message.oneofs().filter(|oneof| !oneof.is_synthetic()) {
            if PYTHON_KEYWORDS.contains(&oneof.name())
                || RUST_NAMES.contains(&pascal(oneof.name()).as_str())
            {
                problems.push(format!(
                    "oneof {}.{} is misnamed",
                    message.full_name(),
                    oneof.name()
                ));
            }
            for case in oneof.fields() {
                if RUST_NAMES.contains(&pascal(case.name()).as_str()) {
                    problems.push(format!("oneof case {} is misnamed", case.full_name()));
                }
            }
        }
    }

    for enumeration in pool
        .all_enums()
        .filter(|enumeration| tree::is_contract(enumeration.package_name()))
    {
        if RUST_NAMES.contains(&enumeration.name()) {
            problems.push(format!("enum {} is misnamed", enumeration.full_name()));
        }
    }

    assert_none(
        &problems,
        "A type, oneof or oneof case never takes a name a glob import of Rust's prelude, \
         tonic or prost would shadow, or C# and Swift give a oneof with no case, and a field \
         or oneof never takes a Python keyword.",
    );
}

#[test]
fn generated_names_never_collide() {
    let pool = tree::current();
    let mut problems = Vec::new();

    for message in tree::contract_messages(&pool) {
        let names: Vec<String> = message
            .fields()
            .map(|field| field.name().to_owned())
            .chain(
                message
                    .oneofs()
                    .filter(|oneof| !oneof.is_synthetic())
                    .map(|oneof| oneof.name().to_owned()),
            )
            .collect();
        for name in &names {
            let own = pascal(name);
            for other in names.iter().filter(|other| *other != name) {
                let theirs = pascal(other);
                let clash = JAVA_SUFFIXES
                    .iter()
                    .any(|suffix| own == format!("{theirs}{suffix}"))
                    || ACCESSOR_PREFIXES
                        .iter()
                        .any(|prefix| own == format!("{prefix}{theirs}"));
                if clash {
                    problems.push(format!(
                        "{}.{name} renames the generated accessors of {other}",
                        message.full_name()
                    ));
                }
            }
        }
        for field in message.fields() {
            if GO_METHODS.contains(&pascal(field.name()).as_str()) {
                problems.push(format!(
                    "{} takes the name of a method Go generates",
                    field.full_name()
                ));
            }
        }
    }

    assert_none(
        &problems,
        "No field or oneof takes another's name with a suffix or prefix protoc's Java or Go \
         output adds, or a method Go generates, since protoc renames the existing accessors \
         without a warning.",
    );
}

#[test]
fn imports_keep_testing_out_of_production() {
    let pool = tree::current();
    let mut problems = Vec::new();
    for file in tree::contract_files(&pool) {
        let package = file.package_name();
        for import in file.dependencies() {
            let imported = import.package_name();
            if imported != package && imported != "google.protobuf" {
                problems.push(format!("{} imports {}", file.name(), import.name()));
            }
        }
    }
    assert_none(
        &problems,
        "A file imports only files of its own package and google.protobuf's, so no \
         production file imports aura.plugin.testing.v1 and testing imports no production \
         file.",
    );
}

#[test]
fn files_state_their_package_options() {
    let pool = tree::current();
    let mut problems = Vec::new();
    for file in tree::contract_files(&pool) {
        let package = file.package_name();
        let below: Vec<&str> = package.split('.').skip(2).collect();
        let stem = file
            .name()
            .rsplit('/')
            .next()
            .and_then(|name| name.strip_suffix(".proto"))
            .unwrap_or_default();
        let namespace: Vec<String> = below.iter().map(|part| title(part)).collect();
        let expected = [
            (
                "csharp_namespace",
                format!("{:?}", format!("Mezmo.Aura.Plugin.{}", namespace.join("."))),
            ),
            ("java_multiple_files", "true".to_owned()),
            (
                "java_outer_classname",
                format!("{:?}", format!("{}Proto", pascal(stem))),
            ),
            (
                "java_package",
                format!("{:?}", format!("com.mezmo.aura.plugin.{}", below.join("."))),
            ),
        ];
        let options = file.options();
        for (name, value) in expected {
            if tree::option(&options, name).as_deref() != Some(value.as_str()) {
                problems.push(format!("{} does not set `{name}` to {value}", file.name()));
            }
        }
        for (field, _) in options.fields() {
            if !FILE_OPTIONS.contains(&field.name()) {
                problems.push(format!("{} sets `{}`", file.name(), field.name()));
            }
        }
        if options.extensions().next().is_some() || options.unknown_fields().next().is_some() {
            problems.push(format!("{} sets a custom option", file.name()));
        }
    }
    assert_none(
        &problems,
        "Every file states its package's language options and no other file option.",
    );
}

#[test]
fn other_cases_are_strings() {
    let pool = tree::current();
    let mut problems = Vec::new();
    for message in tree::contract_messages(&pool) {
        for field in message.fields().filter(|field| field.name() == "other") {
            let in_oneof = field
                .containing_oneof()
                .is_some_and(|oneof| !oneof.is_synthetic());
            if !in_oneof || field.kind() != Kind::String {
                problems.push(format!(
                    "{} is not a oneof case of a string",
                    field.full_name()
                ));
            }
        }
    }
    assert_none(
        &problems,
        "Every `other` case is a string, a description for logs.",
    );
}

#[test]
fn files_are_proto3() {
    let pool = tree::current();
    let mut problems = Vec::new();
    for file in tree::contract_files(&pool) {
        if file.file_descriptor_proto().syntax() != "proto3" {
            problems.push(format!("{} is not proto3", file.name()));
        }
    }
    assert_none(
        &problems,
        "Every file is proto3, which protoc 3.15 or later compiles.",
    );
}

#[test]
fn durations_and_timestamps_say_what_unset_and_zero_mean() {
    let pool = tree::current();
    let mut problems = Vec::new();
    for message in tree::contract_messages(&pool) {
        for field in message.fields() {
            let Kind::Message(held) = field.kind() else {
                continue;
            };
            if !matches!(
                held.full_name(),
                "google.protobuf.Duration" | "google.protobuf.Timestamp"
            ) {
                continue;
            }
            let docs = tree::comments(&message.parent_file(), field.path()).to_lowercase();
            let says = |words: &[&str]| words.iter().any(|word| docs.contains(word));
            let case = field
                .containing_oneof()
                .is_some_and(|oneof| !oneof.is_synthetic());
            if !(case || says(&UNSET_WORDS)) || !says(&ZERO_WORDS) {
                problems.push(format!(
                    "{} does not say what unset and zero mean",
                    field.full_name()
                ));
            }
        }
    }
    assert_none(
        &problems,
        "Every Duration and Timestamp field's docs say what unset means (\"Unset\" or \
         \"Always set\") and what zero means (\"zero\", \"positive\" or \"at least\"), \
         since Go, Java and Python read an absent one as zero. A oneof case's presence is its \
         oneof's, so its docs say only what zero means.",
    );
}

/// `inbox` as `Inbox`.
fn title(part: &str) -> String {
    let mut chars = part.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_ascii_uppercase().to_string() + chars.as_str()
    })
}

/// `after_run_end` as `AfterRunEnd`, as prost names a oneof's enum.
fn pascal(name: &str) -> String {
    name.split('_')
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_ascii_uppercase().to_string() + chars.as_str()
            })
        })
        .collect()
}
