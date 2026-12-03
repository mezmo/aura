//! Compiles the contract with protoc and every generator built into it, which
//! the toolchains of other languages run, since the build itself compiles with
//! protox alone.

use std::path::Path;
use std::process::Command;

use prost::Message;
use prost_types::FileDescriptorSet;

use crate::tree;

const GENERATORS: [&str; 9] = [
    "cpp", "csharp", "java", "kotlin", "objc", "php", "pyi", "python", "ruby",
];

#[test]
fn protoc_compiles_the_contract_as_protox_does() {
    let protoc = protoc_bin_vendored::protoc_bin_path().expect("the vendored protoc runs here");
    let include = protoc_bin_vendored::include_path().expect("the vendored protoc has includes");
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join("protoc");
    let _ = std::fs::remove_dir_all(&out);
    let set = out.join("aura.plugin.binpb");

    let mut command = Command::new(&protoc);
    command
        .arg("--fatal_warnings")
        .arg("--include_imports")
        .arg(format!("--proto_path={}", tree::proto_dir().display()))
        .arg(format!("--proto_path={}", include.display()))
        .arg(format!("--descriptor_set_out={}", set.display()));
    for generator in GENERATORS {
        let dir = out.join(generator);
        std::fs::create_dir_all(&dir).expect("the target dir is writable");
        command.arg(format!("--{generator}_out={}", dir.display()));
    }
    command.args(tree::proto_files());
    let output = command.output().expect("protoc runs");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stderr.trim().is_empty(),
        "protoc refuses or warns about the contract, so a plugin in another language cannot \
         build on it:\n{stderr}"
    );

    let bytes = std::fs::read(&set).expect("protoc wrote its descriptors");
    let compiled =
        FileDescriptorSet::decode(bytes.as_slice()).expect("protoc's descriptors decode");
    let current = tree::current();
    let mut differ = Vec::new();
    for file in tree::contract_files(&current) {
        let mut ours = file.file_descriptor_proto().clone();
        ours.source_code_info = None;
        let theirs = compiled
            .file
            .iter()
            .find(|theirs| theirs.name() == file.name());
        if theirs != Some(&ours) {
            differ.push(file.name().to_owned());
        }
    }
    assert!(
        differ.is_empty(),
        "protoc and protox read {differ:?} differently, so the Rust host and plugins in other \
         languages would not agree on them"
    );
}
