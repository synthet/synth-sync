//! Desktop shortcut for the tray app (Windows), created locally by `synth-sync install`.
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

/// The current user's Desktop folder (follows OneDrive/known-folder redirection).
pub fn desktop_dir() -> Result<PathBuf> {
    let out = powershell("[Environment]::GetFolderPath('Desktop')", &[])?;
    let p = PathBuf::from(out.trim());
    if !p.is_dir() {
        bail!("Desktop folder {} not found", p.display());
    }
    Ok(p)
}

/// Create (or replace) a `.lnk` at `lnk` that runs `target args` with `icon`.
pub fn create(lnk: &Path, target: &Path, args: &str, icon: &Path, workdir: &Path) -> Result<()> {
    powershell(
        "$s = (New-Object -ComObject WScript.Shell).CreateShortcut($env:SS_LNK); \
         $s.TargetPath = $env:SS_TARGET; $s.Arguments = $env:SS_ARGS; \
         $s.IconLocation = $env:SS_ICON + ',0'; $s.WorkingDirectory = $env:SS_DIR; \
         $s.Description = 'Synth Sync'; $s.Save()",
        &[
            ("SS_LNK", lnk.as_os_str()),
            ("SS_TARGET", target.as_os_str()),
            ("SS_ARGS", std::ffi::OsStr::new(args)),
            ("SS_ICON", icon.as_os_str()),
            ("SS_DIR", workdir.as_os_str()),
        ],
    )?;
    if !lnk.exists() {
        bail!("shortcut {} was not created", lnk.display());
    }
    Ok(())
}

/// (TargetPath, Arguments, IconLocation) of an existing shortcut.
pub fn read(lnk: &Path) -> Result<(String, String, String)> {
    let out = powershell(
        "$s = (New-Object -ComObject WScript.Shell).CreateShortcut($env:SS_LNK); \
         $s.TargetPath; $s.Arguments; $s.IconLocation",
        &[("SS_LNK", lnk.as_os_str())],
    )?;
    let mut l = out.lines().map(|s| s.trim_end_matches('\r').to_string());
    Ok((
        l.next().unwrap_or_default(),
        l.next().unwrap_or_default(),
        l.next().unwrap_or_default(),
    ))
}

/// Run a short PowerShell script; values travel as environment variables, never spliced
/// into the script text, so paths with spaces or quotes cannot break or inject into it.
pub(crate) fn powershell(script: &str, env: &[(&str, &std::ffi::OsStr)]) -> Result<String> {
    let mut cmd = std::process::Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!(
            "[Console]::OutputEncoding = [Text.Encoding]::UTF8; {script}"
        ));
    for (k, v) in env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd.output()?;
    if !out.status.success() {
        bail!(
            "powershell failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn shortcut_round_trips_target_arguments_and_icon() {
        let d = tempfile::tempdir().unwrap();
        let target = d.path().join("app dir").join("synth-sync-tray.exe");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, b"").unwrap();
        let icon = d.path().join("app dir").join("synth-sync.ico");
        std::fs::write(&icon, b"").unwrap();
        let lnk = d.path().join("Synth Sync.lnk");
        let args = r#"--home "C:\some home\x""#;
        create(&lnk, &target, args, &icon, target.parent().unwrap()).unwrap();
        let (t, a, i) = read(&lnk).unwrap();
        assert_eq!(Path::new(&t), target);
        assert_eq!(a, args);
        assert!(i.starts_with(&icon.to_string_lossy().to_string()), "{i}");
        // Replacing an existing shortcut works.
        create(&lnk, &target, "--home x", &icon, target.parent().unwrap()).unwrap();
        assert_eq!(read(&lnk).unwrap().1, "--home x");
    }

    #[test]
    fn desktop_dir_exists() {
        assert!(desktop_dir().unwrap().is_dir());
    }
}
