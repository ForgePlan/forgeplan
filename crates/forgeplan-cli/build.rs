fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        // Debug CLI startup can exceed the MSVC main-thread default of 1 MiB.
        // Reserve address space for this executable, without raising the commit size.
        println!("cargo::rustc-link-arg-bin=forgeplan=/STACK:8388608");
    }
}
