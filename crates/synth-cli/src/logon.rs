//! `synth-sync autostart install|uninstall|status`: start the tray at logon (plan P2.1).
//!
//! `schtasks /SC ONLOGON` needs admin rights because it fires for any user. A task defined in
//! XML with a logon trigger for the current user, run as that user at least privilege, does
//! not, so this writes that XML and registers it with `schtasks /Create /XML`. The task runs as
//! the owner of the share folders, never as SYSTEM.
use crate::instance::home_key;
use anyhow::{Result, anyhow, bail};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn task_name(home: &Path) -> String {
    format!(r"SynthSync\synth-sync-tray-{}", home_key(home))
}

/// The executables `synth-sync install` copies.
pub const PROGRAMS: &[&str] = if cfg!(windows) {
    &["synth-sync.exe", "synth-sync-tray.exe"]
} else {
    &["synth-sync", "synth-sync-tray"]
};

/// Per-user install folder: `%LOCALAPPDATA%\Programs\synth-sync`, the usual place for
/// per-user apps (and where the owner's other tray tools live).
pub fn install_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Programs").join("synth-sync"))
}

/// Is `exe` inside `dir`? Start at logon only registers installed copies, never a build or
/// download folder.
pub fn is_inside(exe: &Path, dir: &Path) -> bool {
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('\\', "/").to_lowercase();
        s.trim_end_matches('/').to_string()
    };
    norm(exe).starts_with(&format!("{}/", norm(dir)))
}

/// Copy [`PROGRAMS`] from `src` into `dest`. A copy that is running (and so locked) is renamed
/// aside first; leftovers from earlier installs are removed when no longer locked.
pub fn install_files(src: &Path, dest: &Path) -> Result<Vec<PathBuf>> {
    for p in PROGRAMS {
        if !src.join(p).is_file() {
            bail!(
                "{} is missing; build both binaries first",
                src.join(p).display()
            );
        }
    }
    std::fs::create_dir_all(dest)?;
    // Copies renamed aside by an earlier install, now that they may no longer be running.
    for ent in std::fs::read_dir(dest)?.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.contains(".old-") || name.contains(".new-") {
            let _ = std::fs::remove_file(ent.path());
        }
    }
    let tag = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let mut out = Vec::new();
    for p in PROGRAMS {
        let (from, to) = (src.join(p), dest.join(p));
        if to.exists() && std::fs::canonicalize(&from)? == std::fs::canonicalize(&to)? {
            out.push(to);
            continue;
        }
        let new = dest.join(format!("{p}.new-{tag}"));
        std::fs::copy(&from, &new)?;
        if to.exists() && std::fs::remove_file(&to).is_err() {
            // A running executable cannot be deleted on Windows, but it can be renamed.
            std::fs::rename(&to, dest.join(format!("{p}.old-{tag}")))?;
        }
        std::fs::rename(&new, &to)?;
        out.push(to);
    }
    Ok(out)
}

/// `synth-sync-tray` next to the running executable.
pub fn default_tray_exe() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "synth-sync-tray.exe"
    } else {
        "synth-sync-tray"
    };
    std::env::current_exe().ok()?.parent().map(|d| d.join(name))
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn quoted(p: &Path) -> Result<String> {
    let s = p.to_string_lossy();
    if s.contains('"') {
        bail!("path contains a quote: {s}");
    }
    Ok(format!("\"{s}\""))
}

/// `DOMAIN\user` of the person running this.
pub fn current_user() -> Result<String> {
    let user = std::env::var("USERNAME").map_err(|_| anyhow!("USERNAME is not set"))?;
    Ok(match std::env::var("USERDOMAIN") {
        Ok(d) if !d.is_empty() => format!("{d}\\{user}"),
        _ => user,
    })
}

/// Task Scheduler XML: logon trigger for `user`, run as `user` at least privilege, no time or
/// battery limits, restarted up to three times a minute apart if it fails.
pub fn task_xml(user: &str, exe: &Path, arguments: &str, description: &str) -> String {
    let (user, exe, arguments, description) = (
        xml_escape(user),
        xml_escape(&exe.to_string_lossy()),
        xml_escape(arguments),
        xml_escape(description),
    );
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>{description}</Description></RegistrationInfo>
  <Triggers>
    <LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <RestartOnFailure><Interval>PT1M</Interval><Count>3</Count></RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec><Command>{exe}</Command><Arguments>{arguments}</Arguments></Exec>
  </Actions>
</Task>
"#
    )
}

fn schtasks(args: &[&str]) -> Result<String> {
    let out = Command::new("schtasks")
        .args(args)
        .output()
        .map_err(|e| anyhow!("schtasks: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned()
        + String::from_utf8_lossy(&out.stderr).trim();
    if out.status.success() {
        Ok(text)
    } else {
        Err(anyhow!("schtasks {}: {text}", args.first().unwrap_or(&"")))
    }
}

/// Register start at logon for `home`. Without an explicit `exe`, only an installed copy (in
/// [`install_dir`]) is accepted. Always runs locally: registering tasks on another PC through
/// remote PowerShell is exactly what security software treats as an attack.
pub fn install(home: &Path, exe: Option<PathBuf>, start: bool) -> Result<String> {
    let explicit_exe = exe.is_some();
    if !cfg!(windows) {
        bail!("autostart is Windows-only; use a systemd user unit or a launchd agent");
    }
    let home = std::path::absolute(home)?;
    if !home.join("config.json").exists() {
        bail!(
            "{} has no config.json; run `synth-sync init` first",
            home.display()
        );
    }
    let exe = exe
        .or_else(|| install_dir().map(|d| d.join(PROGRAMS[1])))
        .or_else(default_tray_exe)
        .ok_or_else(|| anyhow!("cannot find synth-sync-tray; pass --exe"))?;
    let exe = std::path::absolute(&exe)?;
    if !exe.exists() {
        if explicit_exe {
            bail!("{} does not exist", exe.display());
        }
        bail!(
            "synth-sync is not installed ({} is missing); run `synth-sync install` first",
            exe.display()
        );
    }
    if !explicit_exe && !install_dir().is_some_and(|d| is_inside(&exe, &d)) {
        bail!(
            "{} is not an installed copy; run `synth-sync install` (it copies the app to the \
             per-user Programs folder and registers start at logon from there)",
            exe.display()
        );
    }
    let name = task_name(&home);
    let xml = task_xml(
        &current_user()?,
        &exe,
        &format!("--home {}", quoted(&home)?),
        &format!("Synth Sync tray for {}", home.display()),
    );
    let file = std::env::temp_dir().join(format!("synth-sync-task-{}.xml", std::process::id()));
    // Task Scheduler reads UTF-16 with a byte-order mark.
    let bytes: Vec<u8> = std::iter::once(0xFEFFu16)
        .chain(xml.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    std::fs::write(&file, bytes)?;
    let created = schtasks(&[
        "/Create",
        "/TN",
        &name,
        "/XML",
        &file.to_string_lossy(),
        "/F",
    ]);
    let _ = std::fs::remove_file(&file);
    created?;
    if start {
        schtasks(&["/Run", "/TN", &name])?;
    }
    Ok(name)
}

pub fn uninstall(home: &Path) -> Result<String> {
    let name = task_name(home);
    schtasks(&["/Delete", "/TN", &name, "/F"])?;
    Ok(name)
}

pub fn is_installed(home: &Path) -> bool {
    cfg!(windows) && schtasks(&["/Query", "/TN", &task_name(home)]).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_xml_runs_as_user_at_logon_and_escapes() {
        let x = task_xml(
            "PC\\me",
            Path::new(r"C:\Apps\synth-sync-tray.exe"),
            r#"--home "C:\a&b""#,
            "Synth Sync tray",
        );
        assert!(x.contains("<LogonTrigger><Enabled>true</Enabled><UserId>PC\\me</UserId>"));
        assert!(x.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(x.contains("<Arguments>--home &quot;C:\\a&amp;b&quot;</Arguments>"));
        assert!(!x.contains("SYSTEM"));
    }

    #[test]
    fn install_copies_and_replaces_a_running_copy() {
        let src = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let d = dest.path().join("Programs").join("synth-sync");
        for p in PROGRAMS {
            std::fs::write(src.path().join(p), b"v1").unwrap();
        }
        let out = install_files(src.path(), &d).unwrap();
        assert_eq!(out.len(), PROGRAMS.len());
        for p in PROGRAMS {
            assert_eq!(std::fs::read(d.join(p)).unwrap(), b"v1");
        }
        // Hold one installed copy open, as a running tray would, then upgrade.
        let held = std::fs::File::open(d.join(PROGRAMS[1])).unwrap();
        for p in PROGRAMS {
            std::fs::write(src.path().join(p), b"v2").unwrap();
        }
        install_files(src.path(), &d).unwrap();
        for p in PROGRAMS {
            assert_eq!(std::fs::read(d.join(p)).unwrap(), b"v2");
        }
        drop(held);
        // The next install cleans up the renamed-aside copy.
        install_files(src.path(), &d).unwrap();
        let names: Vec<String> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names.len(), PROGRAMS.len(), "{names:?}");
        // Missing source binary is an error, not a partial install.
        let empty = tempfile::tempdir().unwrap();
        assert!(install_files(empty.path(), &d).is_err());
    }

    #[test]
    fn only_installed_copies_qualify_for_logon() {
        let dir = Path::new(r"C:\Profiles\u\Programs\synth-sync");
        assert!(is_inside(&dir.join("synth-sync-tray.exe"), dir));
        assert!(is_inside(
            Path::new(r"c:\profiles\U\programs\SYNTH-SYNC\synth-sync-tray.exe"),
            dir
        ));
        assert!(!is_inside(
            Path::new(r"D:\src\target\release\synth-sync-tray.exe"),
            dir
        ));
        assert!(!is_inside(
            Path::new(r"C:\Profiles\u\Programs\synth-sync-old\x.exe"),
            dir
        ));
    }

    #[test]
    fn task_name_is_per_home() {
        assert_ne!(task_name(Path::new("C:/a")), task_name(Path::new("C:/b")));
        assert!(task_name(Path::new("C:/a")).starts_with(r"SynthSync\synth-sync-tray-"));
    }
}
