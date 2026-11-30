//! Bindings to libx264, made at build time from the headers of the library this build links
//! (found with pkg-config): x264's parameter structure changes between its builds, so its
//! layout is never written by hand.

use std::path::PathBuf;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let lib = match pkg_config::Config::new().probe("x264") {
        Ok(l) => l,
        Err(e) => {
            println!("cargo::error=libx264 not found by pkg-config: {e}");
            return;
        }
    };
    let header = r#"
#include <stdint.h>
#include <stdarg.h>
#include <stdio.h>
#include <x264.h>
"#;
    let mut b = bindgen::Builder::default()
        .header_contents("wrapper.h", header)
        .allowlist_function("x264_.*")
        .allowlist_function("vsnprintf")
        .allowlist_type("x264_.*")
        .allowlist_type("nal_unit_type_e")
        .allowlist_type("pic_struct_e")
        .allowlist_var("X264_.*")
        .derive_debug(false)
        .layout_tests(true)
        .generate_comments(false);
    for p in &lib.include_paths {
        b = b.clang_arg(format!("-I{}", p.display()));
    }
    let bindings = match b.generate() {
        Ok(b) => b.to_string(),
        Err(e) => {
            println!("cargo::error=bindgen on x264.h: {e}");
            return;
        }
    };
    // `x264_encoder_open` is a macro that names a symbol with the library's build number in
    // it (a guard against linking another build): the bindings have that symbol.
    let open = bindings
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .find(|w| {
            w.strip_prefix("x264_encoder_open_")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()))
        })
        .map(str::to_owned);
    let Some(open) = open else {
        println!("cargo::error=x264.h declares no x264_encoder_open_<build>");
        return;
    };
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default());
    let text = format!("{bindings}\npub use self::{open} as x264_encoder_open;\n");
    if let Err(e) = std::fs::write(out.join("x264.rs"), text) {
        println!("cargo::error=writing the bindings: {e}");
    }
}
