pub const LANGID_JA_JP: u16 = 0x0411;
pub const SERVICE_NAME: &str = "Azookey";

// ffdefe79-2fc2-11ef-b16b-94e70b2c378c
pub const GUID_TEXT_SERVICE_U128: u128 = 0xffdefe79_2fc2_11ef_b16b_94e70b2c378c;
// ffdefe7a-2fc2-11ef-b16b-94e70b2c378c
pub const GUID_PROFILE_U128: u128 = 0xffdefe7a_2fc2_11ef_b16b_94e70b2c378c;

pub fn format_guid_braced_upper(value: u128) -> String {
    let data1 = (value >> 96) as u32;
    let data2 = (value >> 80) as u16;
    let data3 = (value >> 64) as u16;
    let data4 = (value as u64).to_be_bytes();
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        data1,
        data2,
        data3,
        data4[0],
        data4[1],
        data4[2],
        data4[3],
        data4[4],
        data4[5],
        data4[6],
        data4[7],
    )
}

pub fn format_input_dll_tip(langid: u16, clsid: u128, profile: u128) -> String {
    format!(
        "0x{:04X}:{}{}",
        langid,
        format_guid_braced_upper(clsid),
        format_guid_braced_upper(profile)
    )
}

pub fn format_override_tip(langid: u16, clsid: u128, profile: u128) -> String {
    format!(
        "{:04X}:{}{}",
        langid,
        format_guid_braced_upper(clsid),
        format_guid_braced_upper(profile)
    )
}

pub fn azookey_input_dll_tip() -> String {
    format_input_dll_tip(LANGID_JA_JP, GUID_TEXT_SERVICE_U128, GUID_PROFILE_U128)
}

pub fn azookey_override_tip() -> String {
    format_override_tip(LANGID_JA_JP, GUID_TEXT_SERVICE_U128, GUID_PROFILE_U128)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_azookey_tip_strings_for_input_dll_and_override() {
        assert_eq!(
            azookey_input_dll_tip(),
            "0x0411:{FFDEFE79-2FC2-11EF-B16B-94E70B2C378C}{FFDEFE7A-2FC2-11EF-B16B-94E70B2C378C}"
        );
        assert_eq!(
            azookey_override_tip(),
            "0411:{FFDEFE79-2FC2-11EF-B16B-94E70B2C378C}{FFDEFE7A-2FC2-11EF-B16B-94E70B2C378C}"
        );
    }
}
