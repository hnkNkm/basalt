fn main() {
    // Pass the linker script by absolute path from this package instead of
    // the repository-wide .cargo/config.toml, so nested independent projects
    // (examples/hello-sdk) do not inherit a repo-relative -Tuser/link.ld.
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    println!("cargo:rerun-if-changed=link.ld");
    println!("cargo:rustc-link-arg=-T{dir}/link.ld");
}
