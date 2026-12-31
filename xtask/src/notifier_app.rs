//! `cargo xtask notifier-app`: builds, assembles and ad-hoc signs `Stead Notifier.app` in Rust
//! under `libexec/stead/` (or a chosen output directory).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Bundle directory name installed under `libexec/stead/`.
pub const APP_BUNDLE_NAME: &str = "Stead Notifier.app";

/// Executable file name inside `Contents/MacOS/`.
pub const EXECUTABLE_NAME: &str = "stead-notifier";

/// Relative path to the `Info.plist` template inside the workspace.
const INFO_PLIST_TEMPLATE: &str = "crates/stead-notifier/Info.plist";

/// Placeholder in `Info.plist` replaced with the workspace version.
const VERSION_PLACEHOLDER: &str = "__VERSION__";

const USAGE: &str = "usage: cargo xtask notifier-app [--release] [--target <triple>] [--binary <path>] [--output <dir>] [--skip-codesign]";

/// Parsed options for `cargo xtask notifier-app`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Build `stead-notifier` with `--release` (ignored when `--binary` is set).
    pub release: bool,
    /// Optional Cargo `--target` triple.
    pub target: Option<String>,
    /// Pre-built `stead-notifier` binary to package instead of running `cargo build`.
    pub binary: Option<PathBuf>,
    /// Directory that receives `Stead Notifier.app` (defaults to `<target-dir>/<profile>/libexec/stead`).
    pub output_dir: Option<PathBuf>,
    /// Skip `codesign --force --sign -` (useful for assembling outside macOS).
    pub skip_codesign: bool,
}

/// Parses CLI arguments after `notifier-app`.
pub fn parse_options(args: &[&str]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut iter = args.iter().copied();
    while let Some(arg) = iter.next() {
        match arg {
            "--release" => options.release = true,
            "--skip-codesign" => options.skip_codesign = true,
            "--target" => {
                let value = iter
                    .next()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("--target requires a value\n{USAGE}"))?;
                options.target = Some(value.to_owned());
            }
            "--binary" => {
                let value = iter
                    .next()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("--binary requires a path\n{USAGE}"))?;
                options.binary = Some(PathBuf::from(value));
            }
            "--output" => {
                let value = iter
                    .next()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| format!("--output requires a directory\n{USAGE}"))?;
                options.output_dir = Some(PathBuf::from(value));
            }
            other => return Err(format!("unknown option `{other}`\n{USAGE}")),
        }
    }
    Ok(options)
}

/// Runs `cargo xtask notifier-app`.
pub fn run(root: &Path, args: &[&str]) -> Result<(), String> {
    let options = parse_options(args)?;
    let profile = if options.release { "release" } else { "debug" };
    let target_dir = target_dir(root, std::env::var_os("CARGO_TARGET_DIR").as_deref());
    let target_root = match &options.target {
        Some(triple) => target_dir.join(triple).join(profile),
        None => target_dir.join(profile),
    };

    let binary = match &options.binary {
        Some(path) => path.clone(),
        None => {
            build_binary(root, options.release, options.target.as_deref())?;
            target_root.join(EXECUTABLE_NAME)
        }
    };

    let output_dir = options
        .output_dir
        .unwrap_or_else(|| target_root.join("libexec").join("stead"));
    let template_path = root.join(INFO_PLIST_TEMPLATE);
    let template = fs::read_to_string(&template_path)
        .map_err(|err| format!("cannot read {}: {err}", template_path.display()))?;
    let bundle = assemble_bundle(&binary, &template, env!("CARGO_PKG_VERSION"), &output_dir)?;

    if !options.skip_codesign {
        if !cfg!(target_os = "macos") {
            return Err(
                "ad-hoc signing Stead Notifier.app requires macOS `codesign`; pass --skip-codesign to assemble without signing"
                    .to_owned(),
            );
        }
        ad_hoc_sign(&bundle)?;
    }

    println!("{}", bundle.display());
    Ok(())
}

fn target_dir(root: &Path, cargo_target_dir: Option<&std::ffi::OsStr>) -> PathBuf {
    match cargo_target_dir.filter(|value| !value.is_empty()) {
        Some(dir) => {
            let path = PathBuf::from(dir);
            if path.is_absolute() {
                path
            } else {
                root.join(path)
            }
        }
        None => root.join("target"),
    }
}

/// Builds the `stead-notifier` binary with Cargo (no Swift toolchain).
fn build_binary(root: &Path, release: bool, target: Option<&str>) -> Result<(), String> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned());
    let mut command = Command::new(cargo);
    command.current_dir(root).args([
        "build",
        "-p",
        "stead-notifier",
        "--bin",
        EXECUTABLE_NAME,
        "--locked",
    ]);
    if release {
        command.arg("--release");
    }
    if let Some(triple) = target {
        command.args(["--target", triple]);
    }
    let status = command
        .status()
        .map_err(|err| format!("cannot run cargo build: {err}"))?;
    if !status.success() {
        return Err(format!("cargo build stead-notifier failed: {status}"));
    }
    Ok(())
}

/// Stamps `version` into the `Info.plist` template.
pub fn render_info_plist(template: &str, version: &str) -> Result<String, String> {
    if !template.contains(VERSION_PLACEHOLDER) {
        return Err(format!(
            "Info.plist template is missing `{VERSION_PLACEHOLDER}` placeholder"
        ));
    }
    Ok(template.replace(VERSION_PLACEHOLDER, version))
}

/// Assembles `<output_dir>/Stead Notifier.app` containing `Contents/Info.plist` and
/// `Contents/MacOS/stead-notifier` (mode `0755`), replacing any prior copy cleanly.
pub fn assemble_bundle(
    binary: &Path,
    info_plist_template: &str,
    version: &str,
    output_dir: &Path,
) -> Result<PathBuf, String> {
    if !binary.is_file() {
        return Err(format!(
            "stead-notifier binary not found at {}",
            binary.display()
        ));
    }
    let plist = render_info_plist(info_plist_template, version)?;

    fs::create_dir_all(output_dir)
        .map_err(|err| format!("cannot create {}: {err}", output_dir.display()))?;

    let staging = output_dir.join(format!(".{APP_BUNDLE_NAME}.staging-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);

    let contents = staging.join("Contents");
    let macos_dir = contents.join("MacOS");
    fs::create_dir_all(&macos_dir)
        .map_err(|err| format!("cannot create {}: {err}", macos_dir.display()))?;

    let plist_dest = contents.join("Info.plist");
    fs::write(&plist_dest, plist)
        .map_err(|err| format!("cannot write {}: {err}", plist_dest.display()))?;

    let bin_dest = macos_dir.join(EXECUTABLE_NAME);
    fs::copy(binary, &bin_dest).map_err(|err| {
        format!(
            "cannot copy {} to {}: {err}",
            binary.display(),
            bin_dest.display()
        )
    })?;
    fs::set_permissions(&bin_dest, fs::Permissions::from_mode(0o755))
        .map_err(|err| format!("cannot chmod {}: {err}", bin_dest.display()))?;

    let bundle_path = output_dir.join(APP_BUNDLE_NAME);
    if bundle_path.exists() {
        fs::remove_dir_all(&bundle_path)
            .map_err(|err| format!("cannot remove previous {}: {err}", bundle_path.display()))?;
    }
    fs::rename(&staging, &bundle_path).map_err(|err| {
        format!(
            "cannot move {} into {}: {err}",
            staging.display(),
            bundle_path.display()
        )
    })?;

    Ok(bundle_path)
}

/// Ad-hoc signs `bundle` with macOS `codesign` and verifies the resulting signature.
pub fn ad_hoc_sign(bundle: &Path) -> Result<(), String> {
    let sign = Command::new("codesign")
        .args(["--force", "--sign", "-"])
        .arg(bundle)
        .output()
        .map_err(|err| format!("cannot run codesign: {err}"))?;
    if !sign.status.success() {
        return Err(format!(
            "codesign failed ({}): {}",
            sign.status,
            String::from_utf8_lossy(&sign.stderr).trim()
        ));
    }
    let verify = Command::new("codesign")
        .args(["--verify", "--strict"])
        .arg(bundle)
        .output()
        .map_err(|err| format!("cannot run codesign --verify: {err}"))?;
    if !verify.status.success() {
        return Err(format!(
            "codesign verification failed ({}): {}",
            verify.status,
            String::from_utf8_lossy(&verify.stderr).trim()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("xtask-notifier-app-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_options_reads_flags_and_rejects_unknown_ones() {
        assert_eq!(parse_options(&[]).unwrap(), Options::default());
        assert_eq!(
            parse_options(&[
                "--release",
                "--target",
                "aarch64-apple-darwin",
                "--binary",
                "/tmp/bin",
                "--output",
                "/tmp/out/libexec/stead",
                "--skip-codesign",
            ])
            .unwrap(),
            Options {
                release: true,
                target: Some("aarch64-apple-darwin".to_owned()),
                binary: Some(PathBuf::from("/tmp/bin")),
                output_dir: Some(PathBuf::from("/tmp/out/libexec/stead")),
                skip_codesign: true,
            }
        );
        assert!(parse_options(&["--target"]).is_err());
        assert!(parse_options(&["--unknown"]).is_err());

        let root = Path::new("/repo");
        assert_eq!(target_dir(root, None), PathBuf::from("/repo/target"));
        assert_eq!(
            target_dir(root, Some(std::ffi::OsStr::new("custom-target"))),
            PathBuf::from("/repo/custom-target")
        );
        assert_eq!(
            target_dir(root, Some(std::ffi::OsStr::new("/abs/target"))),
            PathBuf::from("/abs/target")
        );
    }

    #[test]
    fn render_info_plist_stamps_version_and_preserves_required_keys() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let template = fs::read_to_string(root.join(INFO_PLIST_TEMPLATE)).unwrap();
        let rendered = render_info_plist(&template, "1.2.3").unwrap();
        assert!(!rendered.contains(VERSION_PLACEHOLDER));
        assert!(rendered.contains("<string>1.2.3</string>"));
        assert!(rendered.contains("<string>stead-notifier</string>"));
        assert!(rendered.contains("<string>dev.stead.notifier</string>"));
        assert!(rendered.contains("<key>LSUIElement</key>\n\t<true/>"));

        assert!(render_info_plist("<plist></plist>", "1.2.3").is_err());
    }

    #[test]
    fn assemble_bundle_creates_installable_libexec_layout_and_replaces_stale_bundle() {
        let dir = scratch("assemble");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let template = fs::read_to_string(root.join(INFO_PLIST_TEMPLATE)).unwrap();

        let fake_bin = dir.join("stead-notifier-bin");
        fs::write(&fake_bin, b"#!/bin/sh\nexit 0\n").unwrap();

        let libexec = dir.join("libexec").join("stead");
        let stale = libexec
            .join(APP_BUNDLE_NAME)
            .join("Contents")
            .join("stale.txt");
        fs::create_dir_all(stale.parent().unwrap()).unwrap();
        fs::write(&stale, b"old").unwrap();

        let bundle = assemble_bundle(&fake_bin, &template, "0.4.0", &libexec).unwrap();
        assert_eq!(bundle, libexec.join(APP_BUNDLE_NAME));
        assert!(!stale.exists(), "previous bundle contents must be replaced");

        let plist = fs::read_to_string(bundle.join("Contents/Info.plist")).unwrap();
        assert!(plist.contains("<string>0.4.0</string>"));

        let exe = bundle.join("Contents/MacOS").join(EXECUTABLE_NAME);
        assert_eq!(fs::read(&exe).unwrap(), b"#!/bin/sh\nexit 0\n");
        assert_eq!(
            fs::metadata(&exe).unwrap().permissions().mode() & 0o777,
            0o755
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn ad_hoc_sign_signs_and_verifies_a_bundle_on_macos() {
        let dir = scratch("codesign");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let template = fs::read_to_string(root.join(INFO_PLIST_TEMPLATE)).unwrap();
        let current_exe = std::env::current_exe().unwrap();
        let libexec = dir.join("libexec").join("stead");
        let bundle = assemble_bundle(&current_exe, &template, "0.0.0", &libexec).unwrap();
        ad_hoc_sign(&bundle).unwrap();
        assert!(
            bundle
                .join("Contents/_CodeSignature/CodeResources")
                .is_file()
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
