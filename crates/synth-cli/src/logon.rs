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

pub fn install(home: &Path, exe: Option<PathBuf>, start: bool) -> Result<String> {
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
        .or_else(default_tray_exe)
        .ok_or_else(|| anyhow!("cannot find synth-sync-tray; pass --exe"))?;
    let exe = std::path::absolute(&exe)?;
    if !exe.exists() {
        bail!("{} does not exist; build it or pass --exe", exe.display());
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
    fn task_name_is_per_home() {
        assert_ne!(task_name(Path::new("C:/a")), task_name(Path::new("C:/b")));
        assert!(task_name(Path::new("C:/a")).starts_with(r"SynthSync\synth-sync-tray-"));
    }
}
