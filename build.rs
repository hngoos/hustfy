use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon_path = manifest_dir.join("assets").join("icon.ico");
    if !icon_path.is_file() {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc_path = out_dir.join("hustfy.rc");
    let obj_path = out_dir.join("hustfy_res.o");

    let ver_str = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let mut parts = ver_str.split(['.', '-', '+']);
    let maj: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let min: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let pat: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let ver_comma = format!("{},{},{},0", maj, min, pat);
    let ver_dot = format!("{}.{}.{}.0", maj, min, pat);

    // Forward slashes avoid windres escape quirks on Windows paths.
    let icon_escaped = icon_path.to_string_lossy().replace('\\', "/");
    let rc_content = format!(
        r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {ver_comma}
PRODUCTVERSION {ver_comma}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "Hustfy\0"
      VALUE "FileDescription", "Hustfy Desktop Toolkit\0"
      VALUE "FileVersion", "{ver_dot}\0"
      VALUE "InternalName", "hustfy\0"
      VALUE "OriginalFilename", "hustfy.exe\0"
      VALUE "ProductName", "Hustfy\0"
      VALUE "ProductVersion", "{ver_str}\0"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        icon = icon_escaped,
        ver_comma = ver_comma,
        ver_dot = ver_dot,
        ver_str = ver_str,
    );
    fs::write(&rc_path, rc_content).expect("failed to write hustfy.rc");

    let windres = ["windres", r"D:\Tools\MinGW\bin\windres.exe"]
        .into_iter()
        .find(|cand| {
            Command::new(cand)
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        });

    let Some(windres) = windres else {
        println!("cargo:warning=windres not found; hustfy.exe built without embedded icon");
        return;
    };

    let status = Command::new(windres)
        .args(["-O", "coff", "-i"])
        .arg(&rc_path)
        .arg("-o")
        .arg(&obj_path)
        .status()
        .expect("failed to execute windres");

    if status.success() {
        println!("cargo:rustc-link-arg={}", obj_path.display());
    } else {
        println!("cargo:warning=windres exited with {}", status);
    }
}
