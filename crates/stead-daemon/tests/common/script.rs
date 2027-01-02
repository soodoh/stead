//! The shell scripts that stand in for the programs Steady runs.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// Makes `script`, for `sh`, a program at `path`.
pub fn write_script(path: &Path, script: &str) {
    fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Pure POSIX `sh` snippet that appends one newline-flattened launch line (`prefix` + args) to
/// `target`, so multi-line arguments such as `--append-system-prompt` stay on a single line.
pub fn sh_log_launch(prefix: &str, target: &str) -> String {
    format!(
        r#"_nl="
"
_s="{prefix}"
for _a in "$@"; do
    while :; do
        case "$_a" in
            *"$_nl"*) _a="${{_a%%"$_nl"*}} ${{_a#*"$_nl"}}" ;;
            *) break ;;
        esac
    done
    _s="${{_s:+$_s }}$_a"
done
printf '%s\n' "$_s" >> "{target}""#
    )
}
