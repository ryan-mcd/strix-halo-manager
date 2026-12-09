fn main() -> Result<(), Box<dyn std::error::Error>> {
    let schema = "src/driver/driver.proto";
    println!("cargo:rerun-if-changed={schema}");
    let descriptors = protox::compile([schema], ["src/driver"])?;
    tonic_prost_build::configure()
        .build_server(false)
        .compile_fds(descriptors)?;
    Ok(())
}
