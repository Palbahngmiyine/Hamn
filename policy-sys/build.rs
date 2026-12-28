use std::path::Path;

/// What a definition may be and how a service behaves, without the parts of
/// Hamn that need macOS. A list and no wildcard: a file belongs here only when
/// it needs nothing but C11.
const SOURCES: [&str; 12] = [
    "host/core/admission_decide.c",
    "host/core/yaml_scan.c",
    "host/service/definition_parse.c",
    "host/service/machine.c",
    "host/service/policy.c",
    "host/service/schema.c",
    "vendor/cjson/cJSON.c",
    "vendor/libyaml/src/api.c",
    "vendor/libyaml/src/loader.c",
    "vendor/libyaml/src/parser.c",
    "vendor/libyaml/src/reader.c",
    "vendor/libyaml/src/scanner.c",
];

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("a folder of the repository");
    let mut build = cc::Build::new();
    build
        .files(SOURCES.map(|source| root.join(source)))
        .includes(["host", "vendor", "vendor/libyaml/include"].map(|folder| root.join(folder)))
        .define("HAVE_CONFIG_H", None)
        // The Makefile compiles the same files with every warning.
        .warnings(false);
    if build.get_compiler().is_like_msvc() {
        build
            .std("c11")
            .flag("/we4013") // a call of a function that is not declared
            // Without these the vendored headers import and export a DLL.
            .define("YAML_DECLARE_STATIC", None)
            .define("CJSON_HIDE_SYMBOLS", None)
            // libyaml calls strdup by its POSIX name.
            .define("_CRT_DECLARE_NONSTDC_NAMES", "1")
            .define("_CRT_NONSTDC_NO_WARNINGS", None)
            .define("_CRT_SECURE_NO_WARNINGS", None);
    } else {
        // gnu11 and not c11, for the strdup of libyaml in glibc.
        build.std("gnu11").flag("-Werror=implicit-function-declaration");
    }
    build.compile("hamn_policy");
    // Also the headers, which the list does not name.
    for folder in ["host", "vendor"] {
        println!("cargo:rerun-if-changed={}", root.join(folder).display());
    }
}
