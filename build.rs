fn main() {
    println!("cargo:rerun-if-changed=native/sec_hardening.c");

    let mut build = cc::Build::new();
    build.file("native/sec_hardening.c").warnings(true);

    if !build.get_compiler().is_like_msvc() {
        build.flag("-std=c11").flag("-Wall").flag("-Wextra");
    }

    build.compile("original_sec_hardening");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-lib=crypt32");
        println!("cargo:rustc-link-lib=advapi32");
        println!("cargo:rustc-link-lib=bcrypt");
    }
}
