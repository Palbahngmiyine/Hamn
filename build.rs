use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

// The kit's form is shared with the release builder, which tests it.
#[path = "tools/hamn-dev/src/release/boot_kit.rs"]
mod boot_kit;
#[path = "control/service/helper_kit.rs"]
#[allow(dead_code)] // It parses more than a build asks.
mod helper_kit;

fn main() {
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    println!("cargo:rustc-check-cfg=cfg(helper_kit)");
    if env::var("CARGO_CFG_TARGET_OS").unwrap() != "macos" {
        // The C core, Apple frameworks and Apple's compiler runtime are
        // macOS-only; other targets take the version as a Rust constant
        // (control/platform reads HAMN_VERSION_STR). The part of the C code
        // that they share, the policy of services, comes from policy-sys.
        let version = release_version(&root);
        assert!(!version.is_empty(), "HAMN_VERSION or version.txt must name a version");
        println!("cargo:rustc-env=HAMN_VERSION_STR={version}");
        println!("cargo:rerun-if-changed=version.txt");
        println!("cargo:rerun-if-env-changed=HAMN_VERSION");
        embed_helper_kit();
        // The first thread runs whole commands. Windows gives it 1 MiB unless
        // the program asks for more; macOS and Linux give it 8.
        if env::var("CARGO_CFG_TARGET_OS").unwrap() == "windows" {
            let is_msvc = env::var("CARGO_CFG_TARGET_ENV").is_ok_and(|name| name == "msvc");
            println!("cargo:rustc-link-arg-bins={}", if is_msvc { "/STACK:8388608" } else { "-Wl,--stack,8388608" });
        }
        return;
    }
    // Nix toolchain wrappers can replace SDKROOT after the CI shell selects it.
    // The separately preserved selection must govern both native and Rust links.
    let sdk = env::var_os("HAMN_SYSTEM_SDKROOT")
        .filter(|value| !value.is_empty())
        .or_else(|| env::var_os("SDKROOT").filter(|value| !value.is_empty()))
        .map(PathBuf::from);
    if let Some(sdk) = &sdk {
        assert!(sdk.is_absolute() && sdk.is_dir(), "SDKROOT must name an absolute SDK directory");
        // The native make invocation uses -isysroot, but that flag does not
        // propagate to Rust's final cc invocation (notably inside Nix shells).
        println!("cargo:rustc-link-arg=-isysroot");
        println!("cargo:rustc-link-arg={}", sdk.display());
    }
    embed_boot_kit();
    let version = release_version(&root);
    let native = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("core");
    let mut make = Command::new("make");
    // Cargo's job budget; the C core has ~55 independent translation units.
    if let Ok(jobs) = env::var("NUM_JOBS") {
        make.arg(format!("-j{jobs}"));
    }
    make.current_dir(&root).args([
            format!("{}/libhamn_core.a", native.display()),
            format!("BUILD={}", native.display()),
            format!("VERSION={version}"),
        ]);
    if let Some(sdk) = sdk {
        make.arg(format!("SDKROOT={}", sdk.display()));
    }
    let status = make
        .status()
        .expect("make is required to build the C virtualization core");
    assert!(status.success(), "C core build failed");
    println!("cargo:rustc-link-search=native={}", native.display());
    println!("cargo:rustc-link-lib=static=hamn_core");
    for framework in ["Virtualization", "Foundation", "CoreServices", "IOKit"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
    println!("cargo:rustc-link-lib=z");
    // Objective-C @available uses Apple's compiler-rt availability helpers.
    let runtime = Command::new("clang")
        .arg("--print-file-name=libclang_rt.osx.a")
        .output()
        .expect("cannot locate Apple compiler runtime");
    assert!(runtime.status.success());
    let runtime = PathBuf::from(String::from_utf8(runtime.stdout).unwrap().trim());
    assert!(runtime.is_file(), "Apple compiler runtime is missing");
    println!(
        "cargo:rustc-link-search=native={}",
        runtime.parent().unwrap().display()
    );
    println!("cargo:rustc-link-lib=static=clang_rt.osx");
    // The version reaches Rust only through the C core (hamn_version), so a
    // version change rebuilds the C core and relinks; Rust code is unchanged.
    for path in [
        "host",
        "vendor",
        "Makefile",
        "version.txt",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    for key in ["HAMN_VERSION", "SDKROOT", "HAMN_SYSTEM_SDKROOT", "MACOSX_DEPLOYMENT_TARGET"] {
        println!("cargo:rerun-if-env-changed={key}");
    }
}

/// Links the boot kit in the directory `HAMN_BOOT_KIT_DIR` into the hamn
/// executable, as the sections host/service/bootkit.h describes. Unset or
/// empty, the build succeeds and the executable refuses to start service VMs.
/// Any other value must be an absolute path to a well-formed kit
/// (tools/hamn-dev/src/release/boot_kit.rs), or the build fails.
fn embed_boot_kit() {
    println!("cargo:rerun-if-env-changed=HAMN_BOOT_KIT_DIR");
    let Some(kit) = env::var_os("HAMN_BOOT_KIT_DIR").filter(|value| !value.is_empty()).map(PathBuf::from) else {
        return;
    };
    assert!(kit.is_absolute(), "HAMN_BOOT_KIT_DIR must be an absolute path");
    for name in ["manifest", "kernel", "initrd"] {
        println!("cargo:rerun-if-changed={}", kit.join(name).display());
    }
    let valid = |kit: &Path| boot_kit::validate(kit, &sha256).map(drop);
    let out = checked_copy(&kit, "boot-kit", &["manifest", "kernel", "initrd"], &valid)
        .unwrap_or_else(|error| panic!("HAMN_BOOT_KIT_DIR: {error}"));
    // -n leaves out the name and time, so equal kits give equal executables.
    let packed = fs::File::create(out.join("kernel.gz")).expect("cannot create the compressed kernel");
    let input = fs::File::open(out.join("kernel")).expect("cannot open the boot kit kernel");
    let status = Command::new("/usr/bin/gzip")
        .args(["-n", "-9", "-c"])
        .stdin(input)
        .stdout(Stdio::from(packed))
        .status()
        .expect("/usr/bin/gzip is required to embed the boot kit");
    assert!(status.success(), "cannot compress the boot kit kernel");
    let sections = [
        (boot_kit::MANIFEST_SECTION, "manifest"),
        (boot_kit::KERNEL_SECTION, "kernel.gz"),
        (boot_kit::INITRD_SECTION, "initrd"),
    ];
    let size: u64 = sections.iter().map(|(_, file)| fs::metadata(out.join(file)).unwrap().len()).sum();
    assert!(size <= boot_kit::EMBEDDED_LIMIT, "the compressed boot kit is {size} bytes, over the limit");
    let mut arguments = Vec::new();
    for (section, file) in sections {
        let path = out.join(file).into_os_string().into_string().expect("OUT_DIR must be UTF-8");
        arguments.extend(["-sectcreate".into(), boot_kit::SEGMENT.into(), section.to_owned(), path]);
    }
    // Data only: never writable or executable.
    arguments.extend(["-segprot", boot_kit::SEGMENT, "r", "r"].map(str::to_owned));
    for argument in arguments {
        println!("cargo:rustc-link-arg-bins=-Xlinker");
        println!("cargo:rustc-link-arg-bins={argument}");
    }
}

/// Puts the helper kit in the directory `HAMN_HELPER_KIT_DIR` where
/// control/service/helper_image.rs includes it, and sets `cfg(helper_kit)`.
/// Unset or empty, the build succeeds and the executable refuses to run
/// services in an engine. Any other value must be an absolute path to a
/// well-formed kit (control/service/helper_kit.rs), or the build fails.
fn embed_helper_kit() {
    println!("cargo:rerun-if-env-changed=HAMN_HELPER_KIT_DIR");
    let Some(kit) = env::var_os("HAMN_HELPER_KIT_DIR").filter(|value| !value.is_empty()).map(PathBuf::from) else {
        return;
    };
    assert!(kit.is_absolute(), "HAMN_HELPER_KIT_DIR must be an absolute path");
    let files = ["manifest", "amd64", "arm64"];
    for name in &files {
        println!("cargo:rerun-if-changed={}", kit.join(name).display());
    }
    checked_copy(&kit, "helper-kit", &files, &|kit| helper_kit::validate(kit, &sha256))
        .unwrap_or_else(|error| panic!("HAMN_HELPER_KIT_DIR: {error}"));
    println!("cargo:rustc-cfg=helper_kit");
}

/// Copies the files of a kit to `OUT_DIR/<name>`, where the build takes them
/// from. The copy is checked as well: another build can write the kit again
/// after the first look, which refuses links and what is too large to copy.
fn checked_copy(
    kit: &Path,
    name: &str,
    files: &[&str],
    valid: &dyn Fn(&Path) -> Result<(), String>,
) -> Result<PathBuf, String> {
    valid(kit)?;
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join(name);
    let _ = fs::remove_dir_all(&out);
    fs::create_dir(&out).map_err(|error| format!("{}: {error}", out.display()))?;
    for file in files {
        fs::copy(kit.join(file), out.join(file)).map_err(|error| format!("cannot copy {file}: {error}"))?;
    }
    valid(&out).map_err(|error| format!("it changed while it was copied: {error}"))?;
    Ok(out)
}

/// Lowercase hex SHA-256 of a file, by the building system's own tool: the
/// build script has no dependencies.
fn sha256(path: &Path) -> Result<String, String> {
    let (tool, arguments): (&str, &[&str]) = if cfg!(windows) {
        ("certutil.exe", &["-hashfile"])
    } else if cfg!(target_os = "macos") {
        ("/usr/bin/shasum", &["-a", "256", "-b"])
    } else {
        ("sha256sum", &["-b"])
    };
    let output = Command::new(tool)
        .args(arguments)
        .arg(path)
        .args(if cfg!(windows) { &["SHA256"][..] } else { &[] })
        .output()
        .map_err(|error| format!("{tool}: {error}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    // certutil writes a line about the file first. The others start theirs
    // with a backslash when they escape the file name.
    let line = text.lines().nth(usize::from(cfg!(windows))).unwrap_or_default();
    let digest = line.split(' ').next().unwrap_or_default();
    let digest = digest.strip_prefix('\\').unwrap_or(digest);
    if output.status.success() && digest.len() == 64 {
        Ok(digest.to_owned())
    } else {
        Err(format!("cannot hash {}: {}", path.display(), String::from_utf8_lossy(&output.stderr)))
    }
}

/// `HAMN_VERSION` when set, else the checked-in `version.txt`.
fn release_version(root: &std::path::Path) -> String {
    env::var("HAMN_VERSION").unwrap_or_else(|_| {
        std::fs::read_to_string(root.join("version.txt"))
            .expect("release version.txt is missing")
            .trim()
            .to_owned()
    })
}
