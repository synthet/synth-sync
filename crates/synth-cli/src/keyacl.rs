//! Keep `secret.key` readable by its owner only (plan P1.3).
//!
//! Windows: a protected DACL granting full access to the current user, SYSTEM and
//! Administrators, nothing inherited. The check reads the DACL back as SIDs, because `icacls`
//! output is localized. Unix: mode 0600.
#[cfg(unix)]
use anyhow::{Result, bail};
#[cfg(unix)]
use std::path::Path;

const FIX: &str = "run `synth-sync key protect` to restrict it";

#[cfg(unix)]
pub fn restrict(key: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(key, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(unix)]
pub fn verify(key: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(key)?.permissions().mode();
    if mode & 0o077 != 0 {
        bail!(
            "{} is readable by other users (mode {:o}); {FIX}",
            key.display(),
            mode & 0o777
        );
    }
    Ok(())
}

#[cfg(all(windows, test))]
pub use win::{allowed_sids, current_user_sid};
#[cfg(windows)]
pub use win::{restrict, verify};

#[cfg(windows)]
mod win {
    use super::FIX;
    use anyhow::{Result, anyhow, bail};
    use std::ffi::c_void;
    use std::path::Path;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        ACL, ACL_SIZE_INFORMATION, AclSizeInformation, DACL_SECURITY_INFORMATION, GetAce,
        GetAclInformation, GetSecurityDescriptorDacl, GetTokenInformation,
        PROTECTED_DACL_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const SYSTEM: &str = "S-1-5-18";
    const ADMINISTRATORS: &str = "S-1-5-32-544";
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

    #[repr(C)]
    struct AceHeader {
        ace_type: u8,
        flags: u8,
        size: u16,
    }

    fn wide(p: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        p.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    unsafe fn sid_string(sid: *mut c_void) -> Result<String> {
        let mut out: *mut u16 = std::ptr::null_mut();
        if unsafe { ConvertSidToStringSidW(sid, &mut out) } == 0 {
            bail!(
                "ConvertSidToStringSidW failed: {}",
                std::io::Error::last_os_error()
            );
        }
        let len = (0..).take_while(|&i| unsafe { *out.add(i) } != 0).count();
        let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(out, len) });
        unsafe { LocalFree(out as *mut c_void) };
        Ok(s)
    }

    pub fn current_user_sid() -> Result<String> {
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                bail!("OpenProcessToken: {}", std::io::Error::last_os_error());
            }
            let mut len = 0u32;
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len);
            let mut buf = vec![0u8; len as usize];
            let ok = GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr() as *mut c_void,
                len,
                &mut len,
            );
            CloseHandle(token);
            if ok == 0 {
                bail!("GetTokenInformation: {}", std::io::Error::last_os_error());
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            sid_string(user.User.Sid)
        }
    }

    pub fn restrict(key: &Path) -> Result<()> {
        let sddl = format!(
            "D:P(A;;FA;;;{})(A;;FA;;;SY)(A;;FA;;;BA)",
            current_user_sid()?
        );
        let sddl_w: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let mut sd: *mut c_void = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_w.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            ) == 0
            {
                bail!(
                    "bad security descriptor: {}",
                    std::io::Error::last_os_error()
                );
            }
            let (mut present, mut defaulted) = (0, 0);
            let mut dacl: *mut ACL = std::ptr::null_mut();
            GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted);
            let path = wide(key);
            let rc = SetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null(),
            );
            LocalFree(sd);
            if rc != ERROR_SUCCESS {
                bail!(
                    "set ACL on {}: {}",
                    key.display(),
                    std::io::Error::from_raw_os_error(rc as i32)
                );
            }
        }
        Ok(())
    }

    /// SIDs that an allow entry of the file's DACL grants any access to.
    pub fn allowed_sids(key: &Path) -> Result<Vec<String>> {
        let path = wide(key);
        let mut out = Vec::new();
        unsafe {
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut sd: *mut c_void = std::ptr::null_mut();
            let rc = GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut sd,
            );
            if rc != ERROR_SUCCESS {
                bail!(
                    "read ACL of {}: {}",
                    key.display(),
                    std::io::Error::from_raw_os_error(rc as i32)
                );
            }
            let result = (|| {
                if dacl.is_null() {
                    bail!(
                        "{} has no DACL, so everyone can read it; {FIX}",
                        key.display()
                    );
                }
                let mut info: ACL_SIZE_INFORMATION = std::mem::zeroed();
                if GetAclInformation(
                    dacl,
                    &mut info as *mut _ as *mut c_void,
                    std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                ) == 0
                {
                    bail!("GetAclInformation: {}", std::io::Error::last_os_error());
                }
                for i in 0..info.AceCount {
                    let mut ace: *mut c_void = std::ptr::null_mut();
                    if GetAce(dacl, i, &mut ace) == 0 {
                        return Err(anyhow!("GetAce: {}", std::io::Error::last_os_error()));
                    }
                    let header = &*(ace as *const AceHeader);
                    if header.ace_type == ACCESS_ALLOWED_ACE_TYPE {
                        // ACCESS_ALLOWED_ACE: header (4 bytes), mask (4 bytes), then the SID.
                        out.push(sid_string((ace as *mut u8).add(8) as *mut c_void)?);
                    }
                }
                Ok(())
            })();
            LocalFree(sd);
            result?;
        }
        Ok(out)
    }

    pub fn verify(key: &Path) -> Result<()> {
        let me = current_user_sid()?;
        let others: Vec<String> = allowed_sids(key)?
            .into_iter()
            .filter(|s| *s != me && s != SYSTEM && s != ADMINISTRATORS)
            .collect();
        if !others.is_empty() {
            bail!(
                "{} is readable by {}; {FIX}",
                key.display(),
                others.join(", ")
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // P1.3 / AC-5: after restrict, only the owner (plus SYSTEM and Administrators on Windows)
    // can read the key, and verify accepts it.
    #[test]
    fn restricted_key_passes_verify() {
        let d = tempfile::tempdir().unwrap();
        let k = d.path().join("secret.key");
        std::fs::write(&k, b"00").unwrap();
        restrict(&k).unwrap();
        verify(&k).unwrap();
        #[cfg(windows)]
        {
            let mut sids = allowed_sids(&k).unwrap();
            sids.sort();
            let mut want = vec![
                current_user_sid().unwrap(),
                "S-1-5-18".into(),
                "S-1-5-32-544".into(),
            ];
            want.sort();
            assert_eq!(sids, want);
        }
    }

    // P1.3 / AC-5: a key that someone else can read is refused.
    #[test]
    fn readable_key_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let k = d.path().join("secret.key");
        std::fs::write(&k, b"00").unwrap();
        restrict(&k).unwrap();
        #[cfg(windows)]
        {
            // Everyone: read.
            let out = std::process::Command::new("icacls")
                .arg(&k)
                .args(["/grant", "*S-1-1-0:(R)"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&k, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let err = verify(&k).unwrap_err().to_string();
        assert!(err.contains("key protect"), "{err}");
    }

    // A fresh file inherits the folder's permissions, which on Windows include other users'
    // groups; verify must not accept that.
    #[test]
    fn unrestricted_key_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let k = d.path().join("secret.key");
        std::fs::write(&k, b"00").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&k, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert!(verify(&k).is_err());
    }
}
