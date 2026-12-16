//! Parses the contract with protox (pure Rust, no `protoc`) and hands the
//! descriptor set to connectrpc-build, which runs buffa's codegen.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let proto_root = "proto";
    let file = "aura/runtime/v1/runtime.proto";
    println!("cargo:rerun-if-changed={proto_root}/{file}");

    let descriptor_set = protox::Compiler::new([proto_root])?
        .include_imports(true)
        .include_source_info(true)
        .open_files([file])?
        .encode_file_descriptor_set();
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR")?);
    let descriptor_set_path = out_dir.join("runtime.fds.bin");
    std::fs::write(&descriptor_set_path, descriptor_set)?;

    connectrpc_build::Config::new()
        .descriptor_set(&descriptor_set_path)
        .files(&[file])
        .gate_client_feature(true)
        .include_file("_connectrpc.rs")
        .compile()?;
    Ok(())
}
