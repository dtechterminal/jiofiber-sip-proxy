use std::{env, path::PathBuf};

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
}
