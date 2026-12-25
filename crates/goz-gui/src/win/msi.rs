//! Windows Installer: the products installed under an upgrade code.

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::ApplicationInstallationAndServicing::MsiEnumRelatedProductsW;

use super::wz;

/// A product code, `{8-4-4-4-12}`, and its NUL.
const CODE_LEN: usize = 39;

/// The product codes of what is installed under `upgrade_code`, for this
/// user or for every user; empty when there is none, or `upgrade_code` is
/// not one.
pub fn related_products(upgrade_code: &str) -> Vec<String> {
    let code = wz(upgrade_code);
    let mut found = Vec::new();
    // One package per upgrade code is the rule; the bound is for a store
    // that breaks it.
    for index in 0..64 {
        let mut product = [0u16; CODE_LEN];
        // SAFETY: a NUL-terminated string and a buffer of the 39 units the
        // function documents it writes.
        let rc = unsafe { MsiEnumRelatedProductsW(code.as_ptr(), 0, index, product.as_mut_ptr()) };
        if rc != ERROR_SUCCESS {
            break;
        }
        found.push(String::from_utf16_lossy(&product[..CODE_LEN - 1]));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::related_products;

    #[test]
    fn an_unknown_or_malformed_code_has_no_products() {
        assert!(related_products("{00000000-0000-0000-0000-000000000001}").is_empty());
        assert!(related_products("not a code").is_empty());
        assert!(related_products("").is_empty());
    }
}
