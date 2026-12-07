use std::{env, fs, path::PathBuf};

fn main() {
    // AMR-NB encode/decode (OpenCORE), AMR-WB decode (OpenCORE) and AMR-WB encode (VisualOn).
    let libraries = [
        ("opencore-amrnb", "OpenCORE AMR-NB"),
        ("opencore-amrwb", "OpenCORE AMR-WB"),
        ("vo-amrwbenc", "VisualOn AMR-WB encoder"),
    ];
    let mut include_paths = Vec::new();
    for (name, label) in libraries {
        let library = pkg_config::probe_library(name)
            .unwrap_or_else(|error| panic!("install the {label} development package: {error}"));
        include_paths.extend(library.include_paths);
    }
    let bindings = bindgen::Builder::default()
        .header_contents(
            "amr.h",
            concat!(
                "#include <opencore-amrnb/interf_enc.h>\n",
                "#include <opencore-amrnb/interf_dec.h>\n",
                "#include <opencore-amrwb/dec_if.h>\n",
                "#include <vo-amrwbenc/enc_if.h>\n",
            ),
        )
        .clang_args(
            include_paths
                .iter()
                .map(|path| format!("-I{}", path.display())),
        )
        .allowlist_function("(Encoder|Decoder)_Interface_.*|[DE]_IF_.*")
        .generate_comments(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()
        .expect("generate AMR codec bindings");
    bindings
        .write_to_file(PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("amr.rs"))
        .expect("write AMR codec bindings");
    build_opus();
    build_evs();
}

/// Links libopus (the phone leg's wideband codec) and generates its bindings.
fn build_opus() {
    let library = pkg_config::probe_library("opus")
        .unwrap_or_else(|error| panic!("install the Opus development package: {error}"));
    let bindings = bindgen::Builder::default()
        .header_contents("opus_wrapper.h", "#include <opus.h>\n")
        .clang_args(
            library
                .include_paths
                .iter()
                .map(|path| format!("-I{}", path.display())),
        )
        .allowlist_function("opus_(encoder|decoder)_(create|destroy|ctl)|opus_encode|opus_decode")
        .allowlist_var("OPUS_.*")
        .generate_comments(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()
        .expect("generate Opus bindings");
    bindings
        .write_to_file(PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("opus.rs"))
        .expect("write Opus bindings");
}

/// Compiles the 3GPP EVS floating-point reference code (TS 26.443) with `evs/shim.c`.
/// `scripts/fetch-evs.sh` downloads it to `third_party/evs/c-code`; `EVS_SOURCE_DIR`
/// can point elsewhere.
fn build_evs() {
    println!("cargo:rerun-if-env-changed=EVS_SOURCE_DIR");
    println!("cargo:rerun-if-changed=evs/shim.c");
    println!("cargo:rerun-if-changed=evs/shim.h");
    let source = env::var_os("EVS_SOURCE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("third_party/evs/c-code"));
    assert!(
        source.join("lib_com").is_dir(),
        "EVS reference code not found in {}: run scripts/fetch-evs.sh (or set EVS_SOURCE_DIR)",
        source.display()
    );
    println!("cargo:rerun-if-changed={}", source.display());
    let mut build = cc::Build::new();
    for directory in ["lib_com", "lib_enc", "lib_dec"] {
        let directory = source.join(directory);
        build.include(&directory);
        let mut files = fs::read_dir(&directory)
            .expect("read EVS source directory")
            .map(|entry| entry.expect("read EVS source entry").path())
            // encoder.c and decoder.c are the reference command-line programs.
            .filter(|path| {
                path.extension().is_some_and(|extension| extension == "c")
                    && !path.ends_with("encoder.c")
                    && !path.ends_with("decoder.c")
            })
            .collect::<Vec<_>>();
        files.sort();
        build.files(files);
    }
    build
        .include("evs")
        .file("evs/shim.c")
        .opt_level(2)
        .warnings(false)
        .extra_warnings(false)
        .flag_if_supported("-w")
        // Keep the reference code's many generic symbol names (Syn_filt, Log2, …) out of
        // the dynamic symbol table, so they never interpose on the AMR libraries' own.
        .flag_if_supported("-fvisibility=hidden")
        .compile("evs");
}
