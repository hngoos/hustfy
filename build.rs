use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");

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

    // Forward slashes avoid windres escape quirks on Windows paths.
    let icon_escaped = icon_path.to_string_lossy().replace('\\', "/");
    let rc_content = format!("1 ICON \"{}\"\n", icon_escaped);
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
