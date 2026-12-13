use std::{env, path::PathBuf};
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=vendor/flac/CMakeLists.txt");
    let source=PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("vendor/flac");
    assert!(source.join("CMakeLists.txt").is_file(),"Fetch the pinned libFLAC source into vendor/flac (see README)");
    let target=env::var("TARGET").unwrap();
    let mut config=cmake::Config::new(source);
    for option in ["BUILD_CXXLIBS","BUILD_PROGRAMS","BUILD_EXAMPLES","BUILD_TESTING","BUILD_DOCS","INSTALL_MANPAGES","INSTALL_PKGCONFIG_MODULES","INSTALL_CMAKE_CONFIG_MODULE","WITH_OGG","BUILD_SHARED_LIBS"] {
        config.define(option,"OFF");
    }
    config.define("ENABLE_MULTITHREADING","ON");
    if target.contains("msvc") {
        config.static_crt(true)
            .define("CMAKE_C_STANDARD","11")
            .define("CMAKE_C_STANDARD_REQUIRED","ON")
            .define("CMAKE_MSVC_RUNTIME_LIBRARY","MultiThreaded");
    }
    let profile=config.get_profile().to_owned();
    let dst=config.build_target("FLAC").build();
    let mut lib=dst.join("build/src/libFLAC");
    if target.contains("msvc") { lib.push(profile); }
    println!("cargo:rustc-link-search=native={}",lib.display());
    println!("cargo:rustc-link-lib=static=FLAC");
    if target.contains("linux") { println!("cargo:rustc-link-lib=pthread"); println!("cargo:rustc-link-lib=m"); }
}
