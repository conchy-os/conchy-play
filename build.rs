//! Собирает шейдер перевода кадра из YUV в RGB.
use std::{env, fs, path::Path};

fn main() {
    #[cfg(feature = "intel-vaapi")]
    vaapi_bindings();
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

/// Берём разметку структур из заголовков той же версии, что и библиотека.
#[cfg(feature = "intel-vaapi")]
fn vaapi_bindings() {
    bindgen::Builder::default()
        .header_contents("vaapi.h", "#include <libavcodec/avcodec.h>\n#include <libavutil/hwcontext.h>")
        .allowlist_function("avcodec_(find_decoder_by_name|alloc_context3|open2|free_context|flush_buffers|send_packet|receive_frame)")
        .allowlist_function("av_(frame_alloc|frame_free|frame_unref|packet_alloc|packet_free|packet_unref|new_packet|mallocz|hwdevice_ctx_create|hwframe_transfer_data)")
        .allowlist_var("LIBAVCODEC_VERSION_MAJOR|AV_INPUT_BUFFER_PADDING_SIZE|AV_PKT_FLAG_KEY")
        .dynamic_library_name("Api")
        .dynamic_link_require_all(true)
        .prepend_enum_name(false)
        .layout_tests(false)
        .generate_comments(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()
        .expect("нужны заголовки libavcodec и libavutil")
        .write_to_file(Path::new(&env::var("OUT_DIR").unwrap()).join("vaapi.rs"))
        .unwrap();
}
