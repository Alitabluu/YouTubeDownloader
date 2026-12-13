use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn parse_version_quad(version: &str) -> (u16, u16, u16, u16) {
    let core = version
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()
        .unwrap_or("0.0.0");
    let mut parts = core.split('.').map(|p| p.parse::<u16>().unwrap_or(0));
    let major = parts.next().unwrap_or(0);
    let minor = parts.next().unwrap_or(0);
    let patch = parts.next().unwrap_or(0);
    let build = parts.next().unwrap_or(0);
    (major, minor, patch, build)
}

fn find_rc_exe() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }

    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86") => "x86",
        Ok("aarch64") => "arm64",
        _ => "x64",
    };

    let program_files_x86 =
        env::var_os("ProgramFiles(x86)").unwrap_or_else(|| "C:\\Program Files (x86)".into());
    let kits_bin = Path::new(&program_files_x86)
        .join("Windows Kits")
        .join("10")
        .join("bin");

    let mut candidates: Vec<(Vec<u32>, PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir(&kits_bin) {
        for entry in entries.flatten() {
            let path = entry.path().join(arch).join("rc.exe");
            if path.is_file() {
                let ver_nums: Vec<u32> = entry
                    .file_name()
                    .to_string_lossy()
                    .split('.')
                    .map(|s| s.parse::<u32>().unwrap_or(0))
                    .collect();
                candidates.push((ver_nums, path));
            }
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    candidates.pop().map(|(_, p)| p)
}

fn escape_rc_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\"\"")
}

fn main() {
    println!("cargo:rerun-if-env-changed=APP_VERSION");
    println!("cargo:rerun-if-changed=build.rs");

    let raw_version = env::var("APP_VERSION")
        .ok()
        .map(|v| v.trim().trim_start_matches(['v', 'V']).to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string()));

    println!("cargo:rustc-env=APP_VERSION={raw_version}");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=Windows SDK rc.exe not found; skipping VERSIONINFO embedding.");
        return;
    };

    let (maj, min, pat, bld) = parse_version_quad(&raw_version);
    let ver_str = escape_rc_string(&raw_version);
    let rc_content = format!(
        r#"1 VERSIONINFO
FILEVERSION {maj},{min},{pat},{bld}
PRODUCTVERSION {maj},{min},{pat},{bld}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "FileDescription", "YouTube & Media Downloader\0"
      VALUE "FileVersion", "{ver_str}\0"
      VALUE "InternalName", "yt-downloader.exe\0"
      VALUE "OriginalFilename", "yt-downloader.exe\0"
      VALUE "ProductName", "YouTube & Media Downloader\0"
      VALUE "ProductVersion", "{ver_str}\0"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0409, 1200
  END
END
"#
    );

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let rc_path = out_dir.join("version.rc");
    let res_path = out_dir.join("version.res");

    fs::write(&rc_path, rc_content).expect("failed to write version.rc");

    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .status()
        .expect("failed to run rc.exe");

    if !status.success() {
        panic!("rc.exe failed to compile version.rc with status: {status}");
    }

    println!("cargo:rustc-link-arg-bin=yt-downloader={}", res_path.display());
}
