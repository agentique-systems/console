//! Compiles the protobuf schema with `protox` (pure Rust), so no system `protoc` is needed
//! on any platform (spec §11.4 "One build entry point").

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // prost-build does not emit this itself when given a descriptor set.
    println!("cargo:rerun-if-changed=proto");
    // File names are relative to the include path and use forward slashes on every OS.
    let descriptors =
        protox::compile(["console/v1/ipc.proto", "console/v1/session.proto"], ["proto"])?;
    prost_build::Config::new().compile_fds(descriptors)?;
    Ok(())
}
