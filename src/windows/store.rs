//! Saved logins in %APPDATA%\HikView\logins.txt, password and code protected with Windows
//! DPAPI (only the same Windows user can decrypt them).
//! Line format: ip \t user \t hex(dpapi(password)) \t hex(dpapi(code))

use crate::net::Login;
use std::path::PathBuf;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

fn path() -> Option<PathBuf> {
    Some(crate::settings::dir()?.join("logins.txt"))
}

fn dpapi(data: &[u8], protect: bool) -> Option<Vec<u8>> {
    if data.is_empty() {
        return Some(vec![]);
    }
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        let r = if protect {
            CryptProtectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        r.ok()?;
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        Some(v)
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok())
        .collect()
}

fn lines() -> Vec<String> {
    let Some(p) = path() else {
        return vec![];
    };
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// The saved login for `ip`, if any.
pub fn load(ip: &str) -> Option<Login> {
    lines().iter().find_map(|l| {
        let f: Vec<&str> = l.split('\t').collect();
        if f.len() != 4 || f[0] != ip {
            return None;
        }
        Some(Login {
            user: f[1].to_string(),
            pass: String::from_utf8(dpapi(&unhex(f[2]), false)?).ok()?,
            code: String::from_utf8(dpapi(&unhex(f[3]), false)?).ok()?,
        })
    })
}

/// Saves the login for `ip`, or forgets it when `save` is false.
pub fn store(ip: &str, l: &Login, save: bool) -> Result<(), String> {
    let mut all: Vec<String> = lines()
        .into_iter()
        .filter(|x| x.split('\t').next() != Some(ip))
        .collect();
    if save {
        let p = dpapi(l.pass.as_bytes(), true).ok_or("could not encrypt the password")?;
        let c = dpapi(l.code.as_bytes(), true).ok_or("could not encrypt the code")?;
        all.push(format!(
            "{ip}\t{}\t{}\t{}",
            l.user.replace('\t', " "),
            hex(&p),
            hex(&c)
        ));
    }
    let p = path().ok_or("cannot find the HikView data folder")?;
    std::fs::create_dir_all(p.parent().unwrap()).map_err(|e| e.to_string())?;
    std::fs::write(&p, all.join("\n")).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn dpapi_round_trip() {
        let enc = super::dpapi(b"s3cret", true).unwrap();
        assert!(!enc.windows(6).any(|w| w == b"s3cret"));
        assert_eq!(super::dpapi(&enc, false).unwrap(), b"s3cret");
    }
}
