//! Собирает шейдер перевода кадра из YUV в RGB.
use std::{env, fs, path::Path};

fn main() {
    let source = "src/engine/convert.wgsl";
    println!("cargo::rerun-if-changed={source}");
    let text = fs::read_to_string(source).expect(source);
    let module = naga::front::wgsl::parse_str(&text).unwrap_or_else(|e| {
        panic!("{}", e.emit_to_string(&text));
    });
    let info = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    )
    .validate(&module)
    .expect("convert.wgsl");
    let words = naga::back::spv::write_vec(
        &module,
        &info,
        &naga::back::spv::Options {
            lang_version: (1, 3),
            ..Default::default()
        },
        None,
    )
    .expect("convert.wgsl");
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let out = env::var("OUT_DIR").unwrap();
    fs::write(Path::new(&out).join("convert.spv"), bytes).unwrap();
}
