use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-env-changed=WINFSP_SDK");
    println!("cargo:rerun-if-changed=src/volume/winfsp.c");
    let sdk = env::var_os("WINFSP_SDK")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("ProgramFiles(x86)").expect("Windows x64 is required"))
                .join("WinFsp")
        });
    cc::Build::new()
        .file("src/volume/winfsp.c")
        .include(sdk.join("inc"))
        .flag_if_supported("/utf-8")
        .compile("yadvolume");
    println!(
        "cargo:rustc-link-search=native={}",
        sdk.join("lib").display()
    );
    println!("cargo:rustc-link-lib=winfsp-x64");
    println!("cargo:rustc-link-lib=delayimp");
    println!("cargo:rustc-link-arg=/DELAYLOAD:winfsp-x64.dll");
    println!("cargo:rerun-if-changed=assets/yadclient.ico");
    println!("cargo:rerun-if-changed=src/gui/window.rc");
    println!("cargo:rerun-if-changed=src/gui/window.manifest");
    println!("cargo:rerun-if-env-changed=WindowsSdkDir");
    println!("cargo:rerun-if-env-changed=YADCLIENT_CLIENT_ID");
    if env::var_os("YADCLIENT_CLIENT_ID").is_none() {
        println!("cargo:rustc-env=YADCLIENT_CLIENT_ID=bee59786a7fc49ea9e234c195ea96fc1");
    }
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("window.res");
    let sdk = env::var_os("WindowsSdkDir").map(PathBuf::from).or_else(|| {
        env::var_os("ProgramFiles(x86)").map(|path| PathBuf::from(path).join("Windows Kits/10"))
    });
    let arch = match env::consts::ARCH {
        "aarch64" => "arm64",
        "x86" => "x86",
        _ => "x64",
    };
    let mut compilers = Vec::new();
    if let Some(sdk) = sdk
        && let Ok(versions) = fs::read_dir(sdk.join("Include"))
    {
        for version in versions.flatten() {
            let compiler = sdk
                .join("bin")
                .join(version.file_name())
                .join(arch)
                .join("rc.exe");
            let include = version.path();
            if compiler.is_file() && include.join("um/windows.h").is_file() {
                compilers.push((compiler, include));
            }
        }
    }
    compilers.sort();
    let mut command = match compilers.pop() {
        Some((compiler, include)) => {
            let mut command = Command::new(compiler);
            command
                .arg("/i")
                .arg(include.join("um"))
                .arg("/i")
                .arg(include.join("shared"));
            command
        }
        None => Command::new("rc.exe"),
    };
    let status = command
        .arg("/nologo")
        .arg("/fo")
        .arg(&output)
        .arg("src/gui/window.rc")
        .status()
        .expect("Windows SDK resource compiler is required");
    assert!(status.success(), "Windows SDK resource compilation failed");
    println!("cargo:rustc-link-arg-bins={}", output.display());
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bin=yadclient-gui=/MANIFEST:EMBED");
        let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap())
            .join("src/gui/window.manifest");
        println!(
            "cargo:rustc-link-arg-bin=yadclient-gui=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }
}
