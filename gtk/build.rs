// Builds the Go core (../core) as a static library and links it in.
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let core = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../core");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let status = Command::new("go")
        .args(["build", "-buildmode=c-archive", "-trimpath", "-o"])
        .arg(out.join("libmgccore.a"))
        .arg(".")
        .current_dir(&core)
        // messagix uses encoding/json/v2, which Go 1.26 builds only behind this flag
        .env("GOEXPERIMENT", "jsonv2")
        .status()
        .expect("can't run go: building Courier needs Go 1.26 or later");
    assert!(status.success(), "building the Go core failed");
    println!("cargo:rerun-if-changed=../core");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=mgccore");
    // main.rs replaces eglTerminate: only a symbol the program exports
    // comes before libEGL's when GStreamer looks the name up
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-arg-bin=courier=-Wl,--export-dynamic-symbol=eglTerminate");
    }
}
