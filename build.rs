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

    let is_release = env::var("PROFILE").as_deref() == Ok("release");
    let obj_rc_path = out_dir.join("hustfy_res.res");

    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env != "msvc" {
        let try_windres = |cand: &str| -> bool {
            Command::new(cand)
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        let windres = ["windres", r"D:\Tools\MinGW\bin\windres.exe"]
            .into_iter()
            .find(|cand| try_windres(cand));

        if let Some(windres) = windres {
            let status = Command::new(windres)
                .args(["-O", "coff", "-i"])
                .arg(&rc_path)
                .arg("-o")
                .arg(&obj_path)
                .status()
                .expect("failed to execute windres");
            if status.success() {
                println!("cargo:rustc-link-arg-bin=hustfy={}", obj_path.display());
                return;
            }
            if is_release {
                panic!("windres failed with {}", status);
            }
            println!("cargo:warning=windres exited with {}", status);
            return;
        }
    }

    if target_env == "msvc" {
        let alt_rc = ["llvm-rc", "rc.exe"]
            .into_iter()
            .find(|cand| {
                Command::new(cand)
                    .arg("/?")
                    .output()
                    .map(|o| o.status.success() || !o.stdout.is_empty() || !o.stderr.is_empty())
                    .unwrap_or(false)
            });
        if let Some(rc_bin) = alt_rc {
            let status = Command::new(rc_bin)
                .args(["/nologo", "/fo"])
                .arg(&obj_rc_path)
                .arg(&rc_path)
                .status()
                .expect("failed to execute rc tool");
            if status.success() {
                println!("cargo:rustc-link-arg-bin=hustfy={}", obj_rc_path.display());
                return;
            }
            if is_release {
                panic!("{} failed with {}", rc_bin, status);
            }
            println!("cargo:warning={} exited with {}", rc_bin, status);
            return;
        }
    } else if Command::new("llvm-windres")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
    {
        let status = Command::new("llvm-windres")
            .args(["-i"])
            .arg(&rc_path)
            .args(["-o"])
            .arg(&obj_path)
            .args(["-O", "coff"])
            .status()
            .expect("failed to execute llvm-windres");
        if status.success() {
            println!("cargo:rustc-link-arg-bin=hustfy={}", obj_path.display());
            return;
        }
        if is_release {
            panic!("llvm-windres failed with {}", status);
        }
        println!("cargo:warning=llvm-windres exited with {}", status);
        return;
    }

    if is_release {
        panic!("No Windows resource compiler (windres, llvm-rc, or rc.exe) found; refusing to build release hustfy.exe without embedded icon");
    }
    println!("cargo:warning=windres/llvm-rc/rc.exe not found; hustfy.exe built without embedded icon");
}
