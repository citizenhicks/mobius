use std::env;
use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rustc-check-cfg=cfg(mobius_apple_intelligence)");
    println!("cargo::rerun-if-changed=platform/AppleTitles.swift");
    for variable in ["DEVELOPER_DIR", "SDKROOT", "MACOSX_DEPLOYMENT_TARGET"] {
        println!("cargo::rerun-if-env-changed={variable}");
    }

    // Apple Intelligence (FoundationModels) is available on Apple Silicon macOS only.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos")
        || env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("aarch64")
        || env::consts::OS != "macos"
    {
        return Ok(());
    }

    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("Cargo provides OUT_DIR")?);
    let deployment_target = env::var("MACOSX_DEPLOYMENT_TARGET")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "11.0".into());
    let target = format!("arm64-apple-macos{deployment_target}");
    let sdk = sdk_path()?;
    let runtime_paths = swift_runtime_library_paths(&target, &sdk)?;

    let object = out.join("AppleTitles.o");
    let archive = out.join("libmobius_cli_titles.a");

    let status = Command::new("xcrun")
        .args([
            "swiftc",
            "-parse-as-library",
            "-O",
            "-emit-object",
            "-warnings-as-errors",
            "-module-name",
            "MobiusCliTitles",
            "-target",
            &target,
            "-sdk",
            &sdk,
            "platform/AppleTitles.swift",
            "-o",
        ])
        .arg(&object)
        .status()?;
    if !status.success() {
        return Err(format!("swiftc failed compiling AppleTitles.swift: {status}").into());
    }

    if archive.exists() {
        fs::remove_file(&archive)?;
    }
    let ar_status = Command::new("ar")
        .args(["rcs"])
        .arg(&archive)
        .arg(&object)
        .status()?;
    if !ar_status.success() {
        return Err(format!("ar failed creating libmobius_cli_titles.a: {ar_status}").into());
    }

    println!("cargo::rustc-cfg=mobius_apple_intelligence");
    println!("cargo::rustc-link-search=native={}", out.display());
    println!("cargo::rustc-link-lib=static=mobius_cli_titles");
    for path in runtime_paths {
        println!("cargo::rustc-link-search=native={path}");
    }
    println!("cargo::rustc-link-search=native={sdk}/usr/lib/swift");
    println!("cargo::rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    Ok(())
}

fn sdk_path() -> Result<String, Box<dyn Error>> {
    if let Ok(sdk) = env::var("SDKROOT")
        && !sdk.trim().is_empty()
    {
        return Ok(sdk);
    }
    let output = Command::new("xcrun")
        .args(["--sdk", "macosx", "--show-sdk-path"])
        .output()?;
    if !output.status.success() {
        return Err(format!("xcrun --show-sdk-path failed: {}", output.status).into());
    }
    let path = String::from_utf8(output.stdout)?.trim().to_owned();
    if path.is_empty() {
        return Err("xcrun returned an empty macOS SDK path".into());
    }
    Ok(path)
}

fn swift_runtime_library_paths(target: &str, sdk: &str) -> Result<Vec<String>, Box<dyn Error>> {
    let output = Command::new("xcrun")
        .args([
            "swiftc",
            "-target",
            target,
            "-sdk",
            sdk,
            "-print-target-info",
        ])
        .output()?;
    if !output.status.success() {
        return Err(format!("swiftc -print-target-info failed: {}", output.status).into());
    }
    let text = String::from_utf8(output.stdout)?;
    parse_json_string_array(&text, "runtimeLibraryPaths")
        .ok_or_else(|| "swiftc -print-target-info omitted runtimeLibraryPaths".into())
}

/// Extracts a flat JSON string array by key without pulling a build-dependency into `mobius-cli`.
fn parse_json_string_array(json: &str, key: &str) -> Option<Vec<String>> {
    let marker = format!("\"{key}\"");
    let after_key = json.split_once(&marker)?.1;
    let after_bracket = after_key.split_once('[')?.1;
    let mut chars = after_bracket.chars();
    let mut values = Vec::new();
    while let Some(ch) = chars.next() {
        match ch {
            ']' => return Some(values),
            '"' => {
                let mut item = String::new();
                while let Some(inner) = chars.next() {
                    match inner {
                        '\\' => {
                            let escaped = chars.next()?;
                            item.push(match escaped {
                                '"' | '\\' | '/' => escaped,
                                'n' => '\n',
                                'r' => '\r',
                                't' => '\t',
                                other => other,
                            });
                        }
                        '"' => break,
                        other => item.push(other),
                    }
                }
                values.push(item);
            }
            _ => {}
        }
    }
    None
}
