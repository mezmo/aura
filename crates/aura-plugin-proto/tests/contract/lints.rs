//! The rules of the spec set (`SPEC.md` and `spec/`) that the descriptors
//! show.

use std::collections::BTreeMap;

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
fn names_follow_the_conventions() {
    let pool = tree::current();
    let mut problems = Vec::new();

    for file in tree::contract_files(&pool) {
        let package = file.package_name();
        let dir = package.replace('.', "/");
        let stem = file
            .name()
            .strip_prefix(&format!("{dir}/"))
            .and_then(|name| name.strip_suffix(".proto"))
            .filter(|stem| !stem.contains('/'));
        let named = match stem {
            Some(stem) if package == tree::V1 => is_lower_snake(stem),
            Some(stem) => package.split('.').nth(2) == Some(stem),
            None => false,
        };
        if !named {
            problems.push(format!(
                "{} holds {package}, which belongs in {dir}/",
                file.name()
            ));
        }
    }

    for message in tree::contract_messages(&pool) {
        if message.is_map_entry() {
            continue;
        }
        if !is_pascal(message.name()) || RUST_NAMES.contains(&message.name()) {
            problems.push(format!("message {} is misnamed", message.full_name()));
        }
        for field in message.fields() {
            if !is_lower_snake(field.name()) || PYTHON_KEYWORDS.contains(&field.name()) {
                problems.push(format!("field {} is misnamed", field.full_name()));
            }
        }
        for oneof in message.oneofs().filter(|oneof| !oneof.is_synthetic()) {
            if !is_lower_snake(oneof.name())
                || PYTHON_KEYWORDS.contains(&oneof.name())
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
        let prefix = format!("{}_", upper_snake(enumeration.name()));
        if !is_pascal(enumeration.name()) || RUST_NAMES.contains(&enumeration.name()) {
            problems.push(format!("enum {} is misnamed", enumeration.full_name()));
        }
        if enumeration.default_value().name() != format!("{prefix}UNSPECIFIED") {
            problems.push(format!(
                "enum {}'s zero value is not {prefix}UNSPECIFIED",
                enumeration.full_name()
            ));
        }
        for value in enumeration.values() {
            if !value.name().starts_with(&prefix) || !is_upper_snake(value.name()) {
                problems.push(format!("enum value {} is misnamed", value.full_name()));
            }
        }
    }

    let mut messages_used: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for service in pool
        .services()
        .filter(|service| tree::is_contract(service.package_name()))
    {
        if !is_pascal(service.name()) || !service.name().ends_with("Service") {
            problems.push(format!(
                "service {} does not end in `Service`",
                service.full_name()
            ));
        }
        for method in service.methods() {
            let (input, output) = (method.input(), method.output());
            let stem = format!("{}{}", service.name(), method.name());
            if !is_pascal(method.name())
                || input.name() != format!("{stem}Request")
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
            for message in [input, output] {
                messages_used
                    .entry(message.full_name().to_owned())
                    .or_default()
                    .push(method.full_name().to_owned());
            }
        }
    }
    for (message, methods) in messages_used {
        if methods.len() > 1 {
            problems.push(format!("{message} serves {}", methods.join(", ")));
        }
    }

    assert_none(
        &problems,
        "Names follow buf's STANDARD lint: a file in the directory its package names, \
         aura.plugin.v1 split into files by capability and every other package in one file \
         named after it, services ending in `Service`, an RPC's own `{Service}{Rpc}Request` \
         and `{Service}{Rpc}Response`, enum values under their enum's prefix with \
         `_UNSPECIFIED` at zero. A type, oneof or oneof case never takes a name a glob \
         import of Rust's prelude, tonic or prost would shadow, or C# and Swift give a oneof \
         with no case, and a field or oneof never takes a Python keyword.",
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
fn the_contract_is_at_revision_1() {
    assert_eq!(
        aura_plugin_proto::v1::REVISION,
        1,
        "Raising the revision means each item it adds says `Since revision N.` in its comment, \
         and the host sends that item only to a plugin whose revision names it (spec/compatibility.md, \
         Revisions). Add those gates, then update this test."
    );
}

#[test]
fn files_are_proto3_without_required_fields() {
    let pool = tree::current();
    let mut problems = Vec::new();
    for file in tree::contract_files(&pool) {
        let proto = file.file_descriptor_proto();
        if proto.syntax() != "proto3" {
            problems.push(format!("{} is not proto3", file.name()));
        }
    }
    for message in tree::contract_messages(&pool) {
        for field in message.fields() {
            if field.field_descriptor_proto().label()
                == prost_types::field_descriptor_proto::Label::Required
            {
                problems.push(format!("{} is required", field.full_name()));
            }
        }
    }
    assert_none(
        &problems,
        "Every file is proto3, which protoc 3.15 or later compiles, and no field is \
         required, since a required field fails the empty message a proto3 peer sends.",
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

fn is_pascal(name: &str) -> bool {
    name.starts_with(|first: char| first.is_ascii_uppercase())
        && name.chars().all(|char| char.is_ascii_alphanumeric())
}

fn is_lower_snake(name: &str) -> bool {
    name.starts_with(|first: char| first.is_ascii_lowercase())
        && !name.ends_with('_')
        && !name.contains("__")
        && name
            .chars()
            .all(|char| char.is_ascii_lowercase() || char.is_ascii_digit() || char == '_')
}

fn is_upper_snake(name: &str) -> bool {
    name.starts_with(|first: char| first.is_ascii_uppercase())
        && !name.ends_with('_')
        && !name.contains("__")
        && name
            .chars()
            .all(|char| char.is_ascii_uppercase() || char.is_ascii_digit() || char == '_')
}

/// `HttpHeader` as `HTTP_HEADER`.
fn upper_snake(name: &str) -> String {
    let mut out = String::new();
    for (i, char) in name.chars().enumerate() {
        if char.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(char.to_ascii_uppercase());
    }
    out
}

/// `kv` as `Kv`.
fn title(part: &str) -> String {
    let mut chars = part.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_ascii_uppercase().to_string() + chars.as_str()
    })
}

/// `last_checkpoint` as `LastCheckpoint`, as prost names a oneof's enum.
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
