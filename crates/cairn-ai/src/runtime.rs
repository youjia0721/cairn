//! The Python runtime that ships with Cairn.
//!
//! The AI component is usable as soon as it is activated: `runtime/python`
//! next to the executable contains CPython 3.12 plus `deepseek-harness-sdk`.
//! There is no first-run download and no dependency on the machine's Python.
//!
//! `CAIRN_PYTHON` remains an explicit override for development; it is checked
//! first, but the default path is always the bundled interpreter.

use std::path::{Path, PathBuf};

pub const SDK_VERSION: &str = "0.2.2rc2";

pub fn ai_root() -> PathBuf {
    // Per-user application data, never the install directory: the AI session
    // state and the provider overlay must survive an upgrade.
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Library").join("Application Support"));
    #[cfg(not(any(windows, target_os = "macos")))]
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")));
    base.unwrap_or_else(std::env::temp_dir).join("Cairn").join("ai")
}

#[derive(Clone, Debug)]
pub struct Runtime {
    pub python: PathBuf,
    pub version: String,
    pub sdk: String,
    pub label: String,
}

pub fn bundled_python() -> Option<PathBuf> {
    let relative = if cfg!(windows) {
        Path::new("runtime").join("python").join("python.exe")
    } else {
        Path::new("runtime").join("python").join("bin").join("python")
    };
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            roots.push(parent.to_path_buf());
            // A macOS bundle keeps the payload in Contents/Resources, next to
            // (not inside) Contents/MacOS where the executable lives.
            if let Some(contents) = parent.parent() {
                roots.push(contents.join("Resources"));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd.clone());
        // A development checkout keeps the packaged runtime under `dist/`.
        roots.push(cwd.join("dist"));
    }
    roots
        .into_iter()
        .map(|root| root.join(&relative))
        .find(|path| path.is_file())
}

pub fn find_ready() -> Option<Runtime> {
    if let Ok(path) = std::env::var("CAIRN_PYTHON") {
        let path = PathBuf::from(path);
        if let Some(runtime) = probe(&path, "external Python") {
            return Some(runtime);
        }
    }
    let python = bundled_python()?;
    probe(&python, "Cairn bundled Python")
}

fn probe(python: &Path, label: &str) -> Option<Runtime> {
    let mut command = std::process::Command::new(python);
    command.args([
        "-c",
        "import sys; print(sys.version.split()[0]); import deepseek_harness; print(getattr(deepseek_harness, '__version__', 'installed'))",
    ]);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines();
    let version = lines.next()?.trim().to_string();
    let sdk = lines.next()?.trim().to_string();
    if version.is_empty() || sdk.is_empty() {
        return None;
    }
    Some(Runtime {
        python: python.to_path_buf(),
        label: format!("{label} · Python {version} · SDK {sdk}"),
        version,
        sdk,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_runtime_is_found_in_a_packaged_tree() {
        // The unit test runs from the workspace; `dist/runtime` may or may not
        // exist. When it does, it must be the one the app would use.
        if let Some(python) = bundled_python() {
            assert!(python.is_file());
            assert!(python.ends_with("python.exe") || python.ends_with("python"));
        }
    }
}
