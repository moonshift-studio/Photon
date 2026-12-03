use std::{env, fs, path::PathBuf};

const SHADER_PATH: &str = "src/renderer/shaders/present.wgsl";

fn main() {
    println!("cargo:rerun-if-changed={SHADER_PATH}");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var_os("CARGO_FEATURE_VULKAN").is_none() {
        return;
    }

    let source = fs::read_to_string(SHADER_PATH).expect("read present.wgsl");
    let module = naga::front::wgsl::parse_str(&source).expect("parse present.wgsl");

    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::PUSH_CONSTANT,
    );
    let info = validator
        .validate(&module)
        .expect("validate present.wgsl");

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let options = naga::back::spv::Options {
        lang_version: (1, 1),
        ..Default::default()
    };

    let targets = [
        ("present_vert.spv", naga::ShaderStage::Vertex, "vs_main"),
        ("present_frag.spv", naga::ShaderStage::Fragment, "fs_main"),
    ];

    for (file_name, shader_stage, entry_point) in targets {
        let pipeline = naga::back::spv::PipelineOptions {
            shader_stage,
            entry_point: entry_point.to_string(),
        };
        let words = naga::back::spv::write_vec(&module, &info, &options, Some(&pipeline))
            .expect("write SPIR-V");
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        fs::write(out_dir.join(file_name), bytes).expect("write SPIR-V file");
    }
}
