use std::{env, fs, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-changed=resources/app.manifest");
    println!("cargo:rerun-if-changed=resources/app.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let sdk = PathBuf::from(env::var_os("ProgramFiles(x86)").expect("ProgramFiles(x86)"))
        .join("Windows Kits/10/bin");
    let mut versions: Vec<_> = fs::read_dir(sdk)
        .expect("Windows SDK is required")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    versions.sort();
    let rc = versions
        .into_iter()
        .rev()
        .map(|p| p.join("x64/rc.exe"))
        .find(|p| p.is_file())
        .expect("Windows SDK rc.exe is required");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let escape = |p: PathBuf| {
        p.canonicalize()
            .unwrap()
            .to_string_lossy()
            .trim_start_matches("\\\\?\\")
            .replace('\\', "\\\\")
    };
    let version = env!("CARGO_PKG_VERSION");
    let numeric = version.replace('.', ",");
    let source=format!("1 ICON \"{}\"\n1 24 \"{}\"\n1 VERSIONINFO\nFILEVERSION {numeric},0\nPRODUCTVERSION {numeric},0\nFILEOS 0x40004\nFILETYPE 0x1\nBEGIN\nBLOCK \"StringFileInfo\" BEGIN BLOCK \"040904B0\" BEGIN VALUE \"FileDescription\", \"GlobalUndo - Pure Rust Native\" VALUE \"FileVersion\", \"{version}\" VALUE \"ProductName\", \"GlobalUndo\" END END\nBLOCK \"VarFileInfo\" BEGIN VALUE \"Translation\", 0x409, 1200 END\nEND\n",escape(root.join("resources/app.ico")),escape(root.join("resources/app.manifest")));
    let file = out.join("app.rc");
    let encoded: Vec<u8> = std::iter::once(0xfeffu16)
        .chain(source.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    fs::write(&file, encoded).unwrap();
    let res = out.join("app.res");
    let status = Command::new(rc)
        .args(["/nologo", "/fo"])
        .arg(&res)
        .arg(&file)
        .status()
        .expect("Run resource compiler");
    assert!(status.success(), "Windows resource compilation failed");
    println!("cargo:rustc-link-arg-bin=global-undo={}", res.display());
}
