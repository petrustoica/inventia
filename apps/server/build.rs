//! Linux: the binaries, tests and examples look for the OpenCASCADE shared libraries next to themselves (`$ORIGIN`),
//! where `crates/kernel/build.rs` stages them (`target/<profile>`) and the release packages put
//! them.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN");
    }
}
