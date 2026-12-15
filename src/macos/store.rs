//! Saved logins in the login Keychain: generic passwords with service `HikView`, account = device IP.

use crate::net::Login;
use objc2_core_foundation::{
    CFData, CFMutableDictionary, CFRetained, CFString, CFType, kCFBooleanTrue,
};
use objc2_security::{
    SecCopyErrorMessageString, SecItemAdd, SecItemCopyMatching, SecItemDelete, SecItemUpdate,
    errSecItemNotFound, errSecSuccess, kSecAttrAccount, kSecAttrLabel, kSecAttrService, kSecClass,
    kSecClassGenericPassword, kSecMatchLimit, kSecMatchLimitOne, kSecReturnData, kSecValueData,
};
use std::ptr::NonNull;

const SERVICE: &str = "HikView";

fn query(ip: &str) -> CFRetained<CFMutableDictionary<CFType, CFType>> {
    let dict = CFMutableDictionary::<CFType, CFType>::empty();
    // The login keychain, not kSecUseDataProtectionKeychain: the data-protection keychain needs an
    // entitlement that an ad-hoc signed app does not have.
    // SAFETY: Security's keys are immutable CFStrings that live for the whole process.
    unsafe {
        dict.set(kSecClass, kSecClassGenericPassword);
        dict.set(kSecAttrService, &CFString::from_str(SERVICE));
        dict.set(kSecAttrAccount, &CFString::from_str(ip));
    }
    dict
}

fn data(bytes: &[u8]) -> Option<CFRetained<CFData>> {
    // SAFETY: `bytes` points to `len` readable bytes, and CFData copies them.
    unsafe { CFData::new(None, bytes.as_ptr(), bytes.len() as isize) }
}

fn error(status: i32) -> String {
    // SAFETY: NULL is the documented value for the reserved argument; the string is ours to release.
    let text = unsafe { SecCopyErrorMessageString(status, std::ptr::null_mut()) };
    text.map(|s| s.to_string())
        .unwrap_or_else(|| format!("OSStatus {status}"))
}

/// The saved login for `ip`, if any.
pub fn load(ip: &str) -> Option<Login> {
    let dict = query(ip);
    // SAFETY: Security's keys are immutable CFStrings that live for the whole process.
    unsafe {
        dict.set(kSecReturnData, kCFBooleanTrue.unwrap());
        dict.set(kSecMatchLimit, kSecMatchLimitOne);
    }
    let mut result: *const CFType = std::ptr::null();
    // SAFETY: the query is a valid keychain query and `result` is writable.
    let status = unsafe { SecItemCopyMatching(dict.as_opaque(), &mut result) };
    if status != errSecSuccess {
        return None;
    }
    let value = NonNull::new(result as *mut CFType)?;
    // SAFETY: a successful SecItemCopyMatching returns a +1 reference.
    let value = unsafe { CFRetained::from_raw(value) };
    let data = value.downcast::<CFData>().ok()?;
    let len = data.length() as usize;
    if len == 0 {
        return None;
    }
    // SAFETY: the CFData owns `len` readable bytes for as long as it is alive.
    let bytes = unsafe { std::slice::from_raw_parts(data.byte_ptr(), len) };
    decode(bytes)
}

/// Saves the login for `ip`, or forgets it when `save` is false.
pub fn store(ip: &str, login: &Login, save: bool) -> Result<(), String> {
    let query = query(ip);
    if !save {
        // SAFETY: the query is a valid keychain query.
        let status = unsafe { SecItemDelete(query.as_opaque()) };
        return if status == errSecSuccess || status == errSecItemNotFound {
            Ok(())
        } else {
            Err(error(status))
        };
    }
    let secret = encode(login);
    let value = data(&secret).ok_or("could not encode the login")?;
    let label = CFString::from_str(&format!("{SERVICE} ({ip})"));
    let attributes = CFMutableDictionary::<CFType, CFType>::empty();
    // SAFETY: Security's keys are immutable CFStrings that live for the whole process.
    unsafe {
        attributes.set(kSecValueData, &value);
        attributes.set(kSecAttrLabel, &label);
    }
    // SAFETY: both dictionaries are valid keychain dictionaries.
    let status = unsafe { SecItemUpdate(query.as_opaque(), attributes.as_opaque()) };
    if status == errSecSuccess {
        return Ok(());
    }
    if status != errSecItemNotFound {
        return Err(error(status));
    }
    // SAFETY: Security's keys are immutable CFStrings that live for the whole process.
    unsafe {
        query.set(kSecValueData, &value);
        query.set(kSecAttrLabel, &label);
    }
    // SAFETY: the dictionary now fully describes the item to add; no result pointer is wanted.
    let status = unsafe { SecItemAdd(query.as_opaque(), std::ptr::null_mut()) };
    if status == errSecSuccess {
        Ok(())
    } else {
        Err(error(status))
    }
}

/// Length-prefixed UTF-8 fields, so any byte in any field survives and a short or trailing byte
/// makes the record malformed.
fn encode(login: &Login) -> Vec<u8> {
    let mut out = Vec::new();
    for field in [&login.user, &login.pass, &login.code] {
        out.extend_from_slice(&(field.len() as u32).to_be_bytes());
        out.extend_from_slice(field.as_bytes());
    }
    out
}

fn decode(mut bytes: &[u8]) -> Option<Login> {
    let user = field(&mut bytes)?;
    let pass = field(&mut bytes)?;
    let code = field(&mut bytes)?;
    bytes.is_empty().then_some(Login { user, pass, code })
}

fn field(bytes: &mut &[u8]) -> Option<String> {
    let (len, rest) = bytes.split_first_chunk::<4>()?;
    let len = u32::from_be_bytes(*len) as usize;
    *bytes = rest;
    let value = bytes.get(..len)?;
    *bytes = &bytes[len..];
    std::str::from_utf8(value).ok().map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_survives_every_field() {
        let login = Login {
            user: "us er\t名\n".into(),
            pass: "p\u{0}\t\\".into(),
            code: "c\r\n".into(),
        };
        let back = decode(&encode(&login)).expect("decodes");
        assert_eq!(back.user, login.user);
        assert_eq!(back.pass, login.pass);
        assert_eq!(back.code, login.code);
    }

    #[test]
    fn malformed_secret_is_rejected() {
        assert!(decode(&[]).is_none());
        assert!(decode(&[0, 0, 0, 1, b'a']).is_none()); // one field, then nothing
        assert!(decode(&[0, 0, 0, 1, 0xff, 0, 0, 0, 0, 0, 0, 0, 0]).is_none()); // invalid UTF-8
        let mut trailing = encode(&Login::default());
        trailing.push(0);
        assert!(decode(&trailing).is_none()); // trailing byte
    }

    #[test]
    fn keychain_round_trip() {
        if std::env::var_os("HIKVIEW_KEYCHAIN_TEST").is_none() {
            eprintln!("skipped: set HIKVIEW_KEYCHAIN_TEST=1 to use the real Keychain");
            return;
        }
        struct Forget(String);
        impl Drop for Forget {
            fn drop(&mut self) {
                let _ = super::store(&self.0, &Login::default(), false);
            }
        }
        let ip = format!("hikview-test-{}", std::process::id());
        let _forget = Forget(ip.clone());
        let _ = super::store(&ip, &Login::default(), false); // start clean
        let login = Login {
            user: "user".into(),
            pass: "pässword\t".into(),
            code: "code".into(),
        };
        super::store(&ip, &login, true).expect("stores the login");
        let back = super::load(&ip).expect("loads the login");
        assert_eq!(
            (&back.user, &back.pass, &back.code),
            (&login.user, &login.pass, &login.code)
        );
        super::store(&ip, &login, false).expect("forgets the login");
        assert!(super::load(&ip).is_none());
    }
}
