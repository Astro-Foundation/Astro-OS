fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg=-T{dir}/linker.ld");
    println!("cargo:rerun-if-changed=linker.ld");
    // Re-run if the project directory moves (e.g. renamed user or folder).
    println!("cargo:rerun-if-env-changed=CARGO_MANIFEST_DIR");
}
