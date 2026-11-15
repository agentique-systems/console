//! Compiles the protobuf schemas with `protox` (pure Rust), so no system `protoc` is needed
//! on any platform (spec §13.5 "One entry point").

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // prost-build does not emit this itself when given a descriptor set.
    println!("cargo:rerun-if-changed=proto");
    // File names are relative to the include path and use forward slashes on every OS.
    let descriptors = protox::compile(
        [
            "console/v1/ipc.proto",
            "console/v1/session.proto",
            "console/common/v1/common.proto",
            "console/client/v1/client.proto",
            "console/host/v1/host.proto",
        ],
        ["proto"],
    )?;
    prost_build::Config::new().compile_fds(descriptors)?;
    Ok(())
}
