use std::{ffi::c_void, io};
use windows::{
    core::{PCWSTR, PWSTR},
    Win32::{
        Foundation::{CloseHandle, LocalFree, HLOCAL},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION,
            },
            GetTokenInformation, TokenLogonSid, PSECURITY_DESCRIPTOR, PSID, TOKEN_GROUPS,
            TOKEN_QUERY,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

pub struct OwnedSecurityDescriptor(PSECURITY_DESCRIPTOR);

unsafe impl Send for OwnedSecurityDescriptor {}
unsafe impl Sync for OwnedSecurityDescriptor {}

impl OwnedSecurityDescriptor {
    pub fn as_ptr(&self) -> *mut c_void {
        self.0 .0
    }
}

impl Drop for OwnedSecurityDescriptor {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(HLOCAL(self.as_ptr()));
        }
    }
}

pub fn pipe_security_descriptor(sddl: &str) -> io::Result<OwnedSecurityDescriptor> {
    let sddl_wide = sddl.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let mut security_descriptor = PSECURITY_DESCRIPTOR::default();

    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION,
            &mut security_descriptor,
            None,
        )
        .map_err(|error| {
            io::Error::other(format!(
                "failed to create named-pipe security descriptor: {error}"
            ))
        })?;
    }

    Ok(OwnedSecurityDescriptor(security_descriptor))
}

pub fn current_logon_sid_string() -> io::Result<String> {
    unsafe {
        let mut token = Default::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(|error| {
            io::Error::other(format!("failed to open current process token: {error}"))
        })?;

        let result = logon_sid_string_from_token(token);
        let _ = CloseHandle(token);
        result
    }
}

pub(crate) fn logon_sid_string_from_token(
    token: windows::Win32::Foundation::HANDLE,
) -> io::Result<String> {
    unsafe {
        let mut token_info_length = 0;
        let _ = GetTokenInformation(token, TokenLogonSid, None, 0, &mut token_info_length);
        if token_info_length < size_of::<TOKEN_GROUPS>() as u32 {
            return Err(io::Error::other(
                "failed to get current logon SID buffer size",
            ));
        }

        let word_count = (token_info_length as usize).div_ceil(size_of::<usize>());
        let mut token_info = vec![0usize; word_count];
        GetTokenInformation(
            token,
            TokenLogonSid,
            Some(token_info.as_mut_ptr().cast()),
            token_info_length,
            &mut token_info_length,
        )
        .map_err(|error| io::Error::other(format!("failed to get current logon SID: {error}")))?;

        let token_groups = &*(token_info.as_ptr() as *const TOKEN_GROUPS);
        if token_groups.GroupCount != 1 {
            return Err(io::Error::other(format!(
                "expected one logon SID, got {}",
                token_groups.GroupCount
            )));
        }

        sid_string(token_groups.Groups[0].Sid)
    }
}

pub(crate) fn sid_string(sid: PSID) -> io::Result<String> {
    unsafe {
        let mut value = PWSTR::null();
        ConvertSidToStringSidW(sid, &mut value)
            .map_err(|error| io::Error::other(format!("failed to convert SID: {error}")))?;
        let result = value
            .to_string()
            .map_err(|error| io::Error::other(format!("failed to decode SID: {error}")));
        let _ = LocalFree(HLOCAL(value.as_ptr().cast()));
        result
    }
}
