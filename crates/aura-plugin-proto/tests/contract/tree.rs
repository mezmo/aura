//! The contract's descriptors, as protox compiles them, and what their
//! comments say.

use std::path::{Path, PathBuf};

use prost_reflect::{
    DescriptorPool, DynamicMessage, FileDescriptor, Kind, MessageDescriptor, ReflectMessage, Value,
};

pub const ROOT: &str = env!("CARGO_MANIFEST_DIR");

pub const V1: &str = "aura.plugin.v1";

pub fn proto_dir() -> PathBuf {
    Path::new(ROOT).join("proto")
}

/// Every proto under `proto/`, relative to it.
pub fn proto_files() -> Vec<String> {
    fn walk(dir: &Path, root: &Path, files: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).expect("the proto dir reads") {
            let path = entry.expect("the proto dir reads").path();
            if path.is_dir() {
                walk(&path, root, files);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "proto")
            {
                let name = path.strip_prefix(root).expect("under the root");
                files.push(name.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let root = proto_dir();
    let mut files = Vec::new();
    walk(&root, &root, &mut files);
    files.sort();
    files
}

/// The contract as it stands, with its comments.
pub fn current() -> DescriptorPool {
    let mut compiler = protox::Compiler::new([proto_dir()]).expect("the proto dir exists");
    compiler.include_imports(true).include_source_info(true);
    compiler
        .open_files(proto_files())
        .unwrap_or_else(|error| panic!("the protos compile: {error:?}"));
    compiler.descriptor_pool()
}

pub fn is_contract(package: &str) -> bool {
    package.starts_with("aura.plugin.")
}

pub fn contract_files(pool: &DescriptorPool) -> impl Iterator<Item = FileDescriptor> + '_ {
    pool.files().filter(|file| is_contract(file.package_name()))
}

pub fn contract_messages(pool: &DescriptorPool) -> impl Iterator<Item = MessageDescriptor> + '_ {
    pool.all_messages()
        .filter(|message| is_contract(message.package_name()))
}

/// A standard option set on a descriptor, as text.
pub fn option(options: &DynamicMessage, name: &str) -> Option<String> {
    if !options.has_field_by_name(name) {
        return None;
    }
    let field = options.descriptor().get_field_by_name(name)?;
    options
        .get_field_by_name(name)
        .map(|value| match (&*value, field.kind()) {
            (Value::String(text), _) => format!("{text:?}"),
            (Value::Bool(flag), _) => flag.to_string(),
            (&Value::EnumNumber(number), Kind::Enum(enumeration)) => enumeration
                .get_value(number)
                .map_or_else(|| number.to_string(), |value| value.name().to_owned()),
            (other, _) => format!("{other:?}"),
        })
}

/// The comments on the element at `path` of `file`, leading and detached, as
/// one line of words with single spaces between them.
pub fn comments(file: &FileDescriptor, path: &[i32]) -> String {
    let mut words = Vec::new();
    let Some(info) = &file.file_descriptor_proto().source_code_info else {
        return String::new();
    };
    for location in info
        .location
        .iter()
        .filter(|location| location.path == path)
    {
        for comment in location
            .leading_detached_comments
            .iter()
            .chain(&location.leading_comments)
            .chain(&location.trailing_comments)
        {
            words.extend(comment.split_whitespace());
        }
    }
    words.join(" ")
}

/// A field's kind as its proto spells it.
pub fn kind(kind: &Kind) -> String {
    match kind {
        Kind::Message(message) => message.full_name().to_owned(),
        Kind::Enum(enumeration) => enumeration.full_name().to_owned(),
        scalar => format!("{scalar:?}").to_lowercase(),
    }
}
