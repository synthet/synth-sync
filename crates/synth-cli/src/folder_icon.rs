//! Folder icon for the share roots (Windows): the standard folder with a Synth Sync badge, set by
//! `synth-sync install` through each root's `desktop.ini`, which is never synced ([S-IG-1]).
//!
//! The icon is composed on the PC itself, from its own Windows folder image and the app icon, so
//! it matches that Windows version and no Microsoft artwork ships with this project.
use anyhow::{Context, Result, anyhow, bail};
use std::path::Path;

/// File name of the composed icon, next to the installed programs.
pub const ICON_FILE: &str = "synth-sync-folder.ico";

const SECTION: &str = "[.ShellClassInfo]";

/// `desktop.ini` content with the folder icon set to `icon`; every other line of `existing` is kept.
pub fn merge_ini(existing: &str, icon: &str) -> String {
    let resource = format!("IconResource={icon},0");
    let mut out: Vec<String> = Vec::new();
    let (mut in_section, mut done) = (false, false);
    for line in existing.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_section = t.eq_ignore_ascii_case(SECTION);
            out.push(line.to_owned());
            if in_section && !done {
                out.push(resource.clone());
                done = true;
            }
            continue;
        }
        let key = t.split('=').next().unwrap_or_default().trim();
        if in_section && key.eq_ignore_ascii_case("IconResource") {
            continue;
        }
        out.push(line.to_owned());
    }
    if !done {
        out.push(SECTION.to_owned());
        out.push(resource);
    }
    out.join("\r\n") + "\r\n"
}

/// Text of a `desktop.ini`: UTF-16LE with a byte-order mark, or UTF-8. Anything else is an error,
/// so a file in a legacy code page is left alone rather than garbled.
fn decode(bytes: &[u8]) -> Result<String> {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        return Ok(String::from_utf16(&units)?);
    }
    let rest = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    Ok(std::str::from_utf8(rest)?.to_owned())
}

/// Compose the folder icon at `out` from this PC's folder image and the app icon `badge`.
pub fn compose(badge: &Path, out: &Path) -> Result<()> {
    crate::shortcut::powershell(
        COMPOSE,
        &[("SS_BADGE", badge.as_os_str()), ("SS_OUT", out.as_os_str())],
    )?;
    Ok(())
}

/// Windows PowerShell: folder image (imageres.dll, resource 3) plus the badge in the lower-left
/// corner, saved as a multi-size .ico. The badge is never scaled, because that blurs it: from 24 px
/// up it is a size that the app icon holds, and below that the 11 px drawing in `$tiny`.
const COMPOSE: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices;
public static class SynthIcon {
  [DllImport("user32.dll", CharSet = CharSet.Unicode)]
  public static extern uint PrivateExtractIcons(string file, int index, int cx, int cy, IntPtr[] icons, uint[] ids, uint count, uint flags);
}
'@
function Get-IconBitmap($file, $index, $size) {
  $h = New-Object IntPtr[] 1; $ids = New-Object uint32[] 1
  $n = [SynthIcon]::PrivateExtractIcons($file, $index, $size, $size, $h, $ids, 1, 0)
  if ($n -ne 1 -or $h[0] -eq [IntPtr]::Zero) { throw "no icon $index at $size px in $file" }
  [Drawing.Icon]::FromHandle($h[0]).ToBitmap()
}
$sizes = 16, 20, 24, 32, 40, 48, 64, 96, 128, 256
$badgeSize = @{ 24 = 16; 32 = 16; 40 = 24; 48 = 24; 64 = 32; 96 = 48; 128 = 64; 256 = 128 }
# The S of two arrows on its dark plate: '#' plate, 'o' glyph, '.' the folder shows through.
$tiny = '.#########.',
        '###########',
        '#######o###',
        '##ooooooo##',
        '##o########',
        '##ooooooo##',
        '########o##',
        '##ooooooo##',
        '###o#######',
        '###########',
        '.#########.'
$ink = @{ [char]'#' = [Drawing.Color]::FromArgb(0x10, 0x10, 0x14); [char]'o' = [Drawing.Color]::FromArgb(0xA9, 0xB7, 0xC6) }
$images = New-Object Collections.Generic.List[byte[]]
foreach ($s in $sizes) {
  $canvas = New-Object Drawing.Bitmap $s, $s, ([Drawing.Imaging.PixelFormat]::Format32bppArgb)
  $g = [Drawing.Graphics]::FromImage($canvas)
  $g.InterpolationMode = 'HighQualityBicubic'; $g.PixelOffsetMode = 'HighQuality'
  $g.DrawImage((Get-IconBitmap "$env:SystemRoot\System32\imageres.dll" -3 $s), 0, 0, $s, $s)
  $b = $badgeSize[$s]
  if ($b) { $g.DrawImageUnscaled((Get-IconBitmap $env:SS_BADGE 0 $b), 0, $s - $b) }
  $g.Dispose()
  if (-not $b) {
    for ($y = 0; $y -lt $tiny.Count; $y++) {
      for ($x = 0; $x -lt $tiny[$y].Length; $x++) {
        $c = $ink[$tiny[$y][$x]]
        if ($c) { $canvas.SetPixel($x, $s - $tiny.Count + $y, $c) }
      }
    }
  }
  $m = New-Object IO.MemoryStream
  $canvas.Save($m, [Drawing.Imaging.ImageFormat]::Png)
  $images.Add($m.ToArray())
}
$ms = New-Object IO.MemoryStream; $w = New-Object IO.BinaryWriter $ms
$w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]$sizes.Count)
$offset = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
  $d = [byte]($sizes[$i] -band 255)
  $w.Write($d); $w.Write($d); $w.Write([byte]0); $w.Write([byte]0)
  $w.Write([uint16]1); $w.Write([uint16]32)
  $w.Write([uint32]$images[$i].Length); $w.Write([uint32]$offset)
  $offset += $images[$i].Length
}
foreach ($png in $images) { $w.Write($png) }
$w.Flush()
[IO.File]::WriteAllBytes($env:SS_OUT, $ms.ToArray())
"#;

/// Point the folder `root` at `icon` through its `desktop.ini` and tell Explorer.
pub fn apply(root: &Path, icon: &Path) -> Result<()> {
    if !root.is_dir() {
        bail!("folder not found");
    }
    let icon = icon
        .to_str()
        .ok_or_else(|| anyhow!("icon path is not valid Unicode"))?;
    let ini = root.join("desktop.ini");
    let existing = match std::fs::read(&ini) {
        Ok(b) => decode(&b).with_context(|| format!("{} left unchanged", ini.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", ini.display())),
    };
    // UTF-16 with a byte-order mark: the only encoding Explorer reads beyond the ANSI code page.
    let bytes: Vec<u8> = std::iter::once(0xFEFFu16)
        .chain(merge_ini(&existing, icon).encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    if ini.exists() {
        // Windows refuses to overwrite a hidden or system file.
        attrib(&["-r", "-h", "-s"], &ini)?;
    }
    let written = std::fs::write(&ini, bytes);
    if ini.exists() {
        attrib(&["+h", "+s"], &ini)?;
    }
    written.with_context(|| format!("write {}", ini.display()))?;
    // Explorer only reads desktop.ini in folders marked read-only (or system); the mark does not
    // stop anyone writing in the folder.
    attrib(&["+r"], root)?;
    notify(root);
    Ok(())
}

fn attrib(flags: &[&str], path: &Path) -> Result<()> {
    let out = std::process::Command::new("attrib")
        .args(flags)
        .arg(path)
        .output()
        .context("attrib")?;
    // attrib exits 0 even when it fails, and then prints why.
    let text = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() || !text.trim().is_empty() {
        bail!("attrib {}: {}", path.display(), text.trim());
    }
    Ok(())
}

#[cfg(windows)]
fn notify(root: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{SHCNE_UPDATEITEM, SHCNF_PATHW, SHChangeNotify};
    let wide: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: `wide` is a NUL-terminated path that outlives the call.
    unsafe {
        SHChangeNotify(
            SHCNE_UPDATEITEM as i32,
            SHCNF_PATHW,
            wide.as_ptr().cast(),
            std::ptr::null(),
        )
    };
}

#[cfg(not(windows))]
fn notify(_root: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    const ICON: &str = r"C:\Apps\synth-sync-folder.ico";

    #[test]
    fn merge_creates_a_section() {
        let want = "[.ShellClassInfo]\r\nIconResource=C:\\Apps\\synth-sync-folder.ico,0\r\n";
        assert_eq!(merge_ini("", ICON), want);
        assert_eq!(merge_ini(want, ICON), want, "a second run changes nothing");
    }

    #[test]
    fn merge_replaces_only_the_icon() {
        let before = "[.shellclassinfo]\r\nInfoTip=mine\r\niconresource = old.ico,0\r\n\
                      [ViewState]\r\nMode=\r\nFolderType=Generic\r\n";
        assert_eq!(
            merge_ini(before, ICON),
            "[.shellclassinfo]\r\nIconResource=C:\\Apps\\synth-sync-folder.ico,0\r\nInfoTip=mine\r\n\
             [ViewState]\r\nMode=\r\nFolderType=Generic\r\n"
        );
    }

    #[test]
    fn merge_appends_to_a_file_without_the_section() {
        assert_eq!(
            merge_ini("[ViewState]\nMode=", ICON),
            "[ViewState]\r\nMode=\r\n[.ShellClassInfo]\r\n\
             IconResource=C:\\Apps\\synth-sync-folder.ico,0\r\n"
        );
    }

    #[test]
    fn decode_reads_utf16_and_utf8_and_refuses_the_rest() {
        assert_eq!(decode(b"\xFF\xFEa\0b\0").unwrap(), "ab");
        assert_eq!(decode(b"\xEF\xBB\xBFab").unwrap(), "ab");
        assert!(decode(b"InfoTip=\xCF\xE0").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn composes_an_icon_and_sets_it_on_a_folder() {
        use std::os::windows::fs::MetadataExt;
        const READONLY: u32 = 1;
        const HIDDEN_SYSTEM: u32 = 2 | 4;
        let d = tempfile::tempdir().unwrap();
        let badge = d.path().join("app.ico");
        std::fs::write(&badge, crate::tray_state::APP_ICO).unwrap();
        let icon = d.path().join(ICON_FILE);
        let root = d.path().join("my share");
        std::fs::create_dir(&root).unwrap();
        let ini = root.join("desktop.ini");
        std::fs::write(&ini, "[ViewState]\r\nMode=\r\n").unwrap();
        // Twice: the second run meets an existing icon and a hidden desktop.ini.
        for _ in 0..2 {
            compose(&badge, &icon).unwrap();
            apply(&root, &icon).unwrap();
        }
        let ico = std::fs::read(&icon).unwrap();
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 10, 0], "an .ico with ten sizes");
        let text = decode(&std::fs::read(&ini).unwrap()).unwrap();
        assert_eq!(text.matches("IconResource=").count(), 1, "{text}");
        assert!(text.contains(icon.to_str().unwrap()), "{text}");
        assert!(text.contains("[ViewState]\r\nMode="), "{text}");
        let attrs = |p: &Path| std::fs::metadata(p).unwrap().file_attributes();
        assert_eq!(attrs(&ini) & HIDDEN_SYSTEM, HIDDEN_SYSTEM);
        assert_eq!(attrs(&root) & READONLY, READONLY);
        std::fs::write(root.join("still writable.txt"), b"x").unwrap();
        // So the temporary folder can be removed.
        attrib(&["-r"], &root).unwrap();
        attrib(&["-h", "-s"], &ini).unwrap();
        assert!(apply(&d.path().join("missing"), &icon).is_err());
    }
}
