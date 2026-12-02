//! Update check and download.
//!
//! `update_url` (in Anything.ini) points to a small JSON file describing the newest
//! release, which `scripts\release.ps1` writes next to the setup it builds:
//!
//! ```json
//! {"version":"0.2.0","url":"https://example.com/Anything-Setup-0.2.0.exe",
//!  "sha256":"<64 hex digits>","notes":"What changed"}
//! ```
//!
//! An update is installed only if
//! * both files came over HTTPS (plain HTTP only from this computer itself, for testing),
//! * the download's SHA-256 matches the description, and
//! * when this program is signed: the download carries a valid signature from the same
//!   publisher. (A broken signature is always refused.)

use crate::util::wide;
use std::path::Path;
use windows_sys::Win32::Networking::WinHttp::*;

#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    pub version: String,
    pub url: String,
    pub sha256: String,
    pub notes: String,
}

/// Largest update description and setup accepted.
const MAX_MANIFEST: usize = 64 << 10;
const MAX_DOWNLOAD: u64 = 256 << 20;

/// Is `remote` a newer version than `local`? Dotted numbers (missing parts count as 0), then
/// semver pre-releases: 1.0.0-rc.1 < 1.0.0-rc.2 < 1.0.0. Build metadata (+…) is ignored.
pub fn is_newer(remote: &str, local: &str) -> bool {
    use std::cmp::Ordering::*;
    fn split(s: &str) -> (Vec<u64>, Option<&str>) {
        let s = s.trim().trim_start_matches(['v', 'V']);
        let s = s.split('+').next().unwrap_or("");
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        (core.split('.').map_while(|p| p.parse().ok()).collect(), pre)
    }
    let ((a, pa), (b, pb)) = (split(remote), split(local));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    let (pa, pb) = match (pa, pb) {
        (Some(x), Some(y)) => (x, y),
        // A release is newer than its pre-releases.
        (x, y) => return x.is_none() && y.is_some(),
    };
    let (mut xs, mut ys) = (pa.split('.'), pb.split('.'));
    loop {
        let o = match (xs.next(), ys.next()) {
            (None, None) => return false,
            (x, None) => return x.is_some(),
            (None, Some(_)) => return false,
            // Numeric identifiers by value and before alphanumeric ones, which compare as text.
            (Some(x), Some(y)) => match (x.parse::<u64>(), y.parse::<u64>()) {
                (Ok(m), Ok(n)) => m.cmp(&n),
                (Ok(_), Err(_)) => Less,
                (Err(_), Ok(_)) => Greater,
                _ => x.cmp(y),
            },
        };
        if o != Equal {
            return o == Greater;
        }
    }
}

/// Only https://, or http:// to this computer (tests). Judged on the parts WinHTTP itself
/// connects to (a hand-made parse took the user name in `http://localhost:80@evil.com/` for
/// the host).
fn allowed_url(url: &str) -> bool {
    let Some(t) = crack(url) else { return false };
    if t.secure {
        return true;
    }
    let host = String::from_utf16_lossy(&t.host[..t.host.len() - 1]).to_ascii_lowercase();
    matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// The parts of an http(s) URL that a request needs (host and path NUL terminated).
struct Target {
    secure: bool,
    host: Vec<u16>,
    port: u16,
    path: Vec<u16>,
}

fn crack(url: &str) -> Option<Target> {
    let wurl = wide(url);
    let mut host = vec![0u16; 256];
    let mut path = vec![0u16; 4096];
    let mut extra = vec![0u16; 4096];
    unsafe {
        let mut uc: URL_COMPONENTS = std::mem::zeroed();
        uc.dwStructSize = std::mem::size_of::<URL_COMPONENTS>() as u32;
        uc.lpszHostName = host.as_mut_ptr();
        uc.dwHostNameLength = host.len() as u32;
        uc.lpszUrlPath = path.as_mut_ptr();
        uc.dwUrlPathLength = path.len() as u32;
        uc.lpszExtraInfo = extra.as_mut_ptr();
        uc.dwExtraInfoLength = extra.len() as u32;
        if WinHttpCrackUrl(wurl.as_ptr(), 0, 0, &mut uc) == 0 || uc.dwHostNameLength == 0 {
            return None;
        }
        let secure = match uc.nScheme {
            WINHTTP_INTERNET_SCHEME_HTTPS => true,
            WINHTTP_INTERNET_SCHEME_HTTP => false,
            _ => return None,
        };
        host.truncate(uc.dwHostNameLength as usize);
        host.push(0);
        let mut target = path[..uc.dwUrlPathLength as usize].to_vec();
        target.extend_from_slice(&extra[..uc.dwExtraInfoLength as usize]);
        target.push(0);
        Some(Target { secure, host, port: uc.nPort, path: target })
    }
}

pub fn parse_manifest(text: &str) -> Result<Manifest, String> {
    let field = |k: &str| json_string(text, k).unwrap_or_default();
    let m = Manifest { version: field("version"), url: field("url"), sha256: field("sha256").to_ascii_lowercase(), notes: field("notes") };
    if m.version.is_empty() || m.url.is_empty() {
        return Err("the update description has no version or download address".into());
    }
    if m.sha256.len() != 64 || !m.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("the update description has no valid SHA-256".into());
    }
    if !allowed_url(&m.url) {
        return Err(format!("the download address isn't HTTPS: {}", m.url));
    }
    Ok(m)
}

/// Fetch and check the update description.
pub fn fetch_manifest(url: &str) -> Result<Manifest, String> {
    if !allowed_url(url) {
        return Err(format!("the update address must start with https:// ({url})"));
    }
    let mut body = Vec::new();
    get(url, &mut |chunk, _| {
        if body.len() + chunk.len() > MAX_MANIFEST {
            return Err("the update description is too large".into());
        }
        body.extend_from_slice(chunk);
        Ok(())
    })?;
    parse_manifest(&String::from_utf8_lossy(&body))
}

/// Download `m.url` to `dest`, checking size and SHA-256. `progress(done, total)`.
pub fn download(m: &Manifest, dest: &Path, progress: &dyn Fn(u64, u64)) -> Result<(), String> {
    use std::io::Write;
    let mut f = std::fs::File::create(dest).map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
    let mut h = Sha256::new();
    let mut done = 0u64;
    let r = get(&m.url, &mut |chunk, total| {
        done += chunk.len() as u64;
        if done > MAX_DOWNLOAD {
            return Err("the download is larger than any setup should be".into());
        }
        h.update(chunk);
        f.write_all(chunk).map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
        progress(done, total);
        Ok(())
    });
    drop(f);
    let ok = r.and_then(|_| {
        let got = hex(&h.finish());
        if got == m.sha256 {
            Ok(())
        } else {
            Err(format!("the download is damaged or not the published file (SHA-256 {got}, expected {})", m.sha256))
        }
    });
    if ok.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    ok
}

/// May the downloaded setup at `path` be run, given how this program is signed?
///
/// The publisher is compared by the certificate's whole subject (name, organization, place,
/// country; not just the name, which anyone can get a certificate for from some authority),
/// and the update's certificate chain is checked for revocation.
pub fn check_signature(path: &Path) -> Result<(), String> {
    // This copy was checked when it was installed; offline checks are enough for it.
    let mine = signer(&crate::util::exe_path(), false);
    let theirs = signer(path, true);
    decide(mine, theirs)
}

fn decide(mine: Result<Option<String>, String>, theirs: Result<Option<String>, String>) -> Result<(), String> {
    match (mine, theirs) {
        // Signed, but the signature no longer verifies (say, the file was changed): there is
        // no publisher to compare with, so nothing can be trusted.
        (Err(e), _) => Err(format!("this copy's own signature doesn't verify ({e}); download the update from the publisher's website instead")),
        (_, Err(e)) => Err(format!("the update's signature is not valid: {e}")),
        (Ok(Some(a)), Ok(Some(b))) if a == b => Ok(()),
        (Ok(Some(a)), Ok(Some(b))) => Err(format!("the update is signed by \"{b}\", not by \"{a}\"")),
        (Ok(Some(a)), Ok(None)) => Err(format!("the update isn't signed (this copy is signed by \"{a}\")")),
        // This copy isn't signed (a build of your own): the SHA-256 from the HTTPS description
        // is the check.
        (Ok(None), Ok(_)) => Ok(()),
    }
}

/// What a WinVerifyTrust error means.
fn trust_error(code: i32) -> String {
    let what = match code as u32 {
        0x800B010E => "its certificate's revocation status could not be checked (no connection to the certificate authority?)",
        0x80092010 => "its certificate has been revoked",
        0x800B0101 => "its certificate has expired",
        0x800B0109 => "its certificate isn't from an authority this computer trusts",
        0x800B0111 => "its certificate is explicitly distrusted on this computer",
        0x80096010 => "the file was changed after it was signed",
        0x800B0110 => "its certificate isn't for signing programs",
        _ => "",
    };
    if what.is_empty() {
        format!("error {:#x}", code as u32)
    } else {
        format!("{what} ({:#x})", code as u32)
    }
}

/// The signer of a file: Ok(None) = not signed, Ok(Some(subject)) = a valid signature by the
/// certificate with that whole subject ("CN=…, O=…, L=…, C=…"), Err = a signature that
/// doesn't verify. `revocation`: also check that no certificate in the chain was revoked
/// (needs a connection to the certificate authority).
pub fn signer(path: &Path, revocation: bool) -> Result<Option<String>, String> {
    use windows_sys::Win32::Security::Cryptography::{CertGetNameStringW, CERT_NAME_RDN_TYPE, CERT_X500_NAME_STR};
    use windows_sys::Win32::Security::WinTrust::*;
    const TRUST_E_NOSIGNATURE: i32 = 0x800B0100u32 as i32;
    const TRUST_E_SUBJECT_FORM_UNKNOWN: i32 = 0x800B0003u32 as i32;
    const TRUST_E_PROVIDER_UNKNOWN: i32 = 0x800B0001u32 as i32;
    let p = wide(&path.display().to_string());
    unsafe {
        let mut file: WINTRUST_FILE_INFO = std::mem::zeroed();
        file.cbStruct = std::mem::size_of::<WINTRUST_FILE_INFO>() as u32;
        file.pcwszFilePath = p.as_ptr();
        let mut data: WINTRUST_DATA = std::mem::zeroed();
        data.cbStruct = std::mem::size_of::<WINTRUST_DATA>() as u32;
        data.dwUIChoice = WTD_UI_NONE;
        if revocation {
            data.fdwRevocationChecks = WTD_REVOKE_WHOLECHAIN;
            data.dwProvFlags = WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT;
        } else {
            data.fdwRevocationChecks = WTD_REVOKE_NONE;
        }
        data.dwUnionChoice = WTD_CHOICE_FILE;
        data.Anonymous.pFile = &mut file;
        data.dwStateAction = WTD_STATEACTION_VERIFY;
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        let r = WinVerifyTrust(std::ptr::null_mut(), &mut action, &mut data as *mut _ as *mut _);
        let out = if r == 0 {
            let mut name = None;
            let prov = WTHelperProvDataFromStateData(data.hWVTStateData);
            if !prov.is_null() {
                let sgnr = WTHelperGetProvSignerFromChain(prov, 0, 0, 0);
                if !sgnr.is_null() && (*sgnr).csCertChain > 0 && !(*sgnr).pasCertChain.is_null() {
                    let cert = (*(*sgnr).pasCertChain).pCert;
                    let kind: u32 = CERT_X500_NAME_STR;
                    let mut buf = [0u16; 2048];
                    let n = CertGetNameStringW(cert, CERT_NAME_RDN_TYPE, 0, &kind as *const u32 as *const _, buf.as_mut_ptr(), buf.len() as u32);
                    if n > 1 {
                        name = Some(String::from_utf16_lossy(&buf[..n as usize - 1]));
                    }
                }
            }
            // Without a subject there is nothing to compare: never let two unreadable names
            // count as the same publisher.
            name.map(Some).ok_or_else(|| "the signer's certificate could not be read".to_string())
        } else if matches!(r, TRUST_E_NOSIGNATURE | TRUST_E_SUBJECT_FORM_UNKNOWN | TRUST_E_PROVIDER_UNKNOWN) {
            Ok(None)
        } else {
            Err(trust_error(r))
        };
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(std::ptr::null_mut(), &mut action, &mut data as *mut _ as *mut _);
        out
    }
}

struct Inet(*mut core::ffi::c_void);
impl Drop for Inet {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

fn last_error(what: &str) -> String {
    format!("{what} failed: {}", std::io::Error::last_os_error())
}

/// HTTP(S) GET, streaming the body to `sink(chunk, content_length)`. Redirects are followed
/// (never from HTTPS to HTTP); the system's proxy settings apply.
/// Receives downloaded data: (chunk, content length or 0); an error stops the download.
type Sink<'a> = dyn FnMut(&[u8], u64) -> Result<(), String> + 'a;

fn get(url: &str, sink: &mut Sink) -> Result<(), String> {
    let Some(Target { secure, host, port, path: target }) = crack(url) else {
        return Err(format!("bad address: {url}"));
    };
    unsafe {
        let agent = wide(&format!("Anything/{}", env!("CARGO_PKG_VERSION")));
        let mut session = Inet(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, std::ptr::null(), std::ptr::null(), 0));
        if session.0.is_null() {
            session = Inet(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_DEFAULT_PROXY, std::ptr::null(), std::ptr::null(), 0));
        }
        if session.0.is_null() {
            return Err(last_error("WinHttpOpen"));
        }
        WinHttpSetTimeouts(session.0, 10_000, 15_000, 30_000, 60_000);
        let conn = Inet(WinHttpConnect(session.0, host.as_ptr(), port, 0));
        if conn.0.is_null() {
            return Err(last_error("connecting"));
        }
        let verb = wide("GET");
        let req = Inet(WinHttpOpenRequest(conn.0, verb.as_ptr(), target.as_ptr(), std::ptr::null(), std::ptr::null(), std::ptr::null(), if secure { WINHTTP_FLAG_SECURE } else { 0 }));
        if req.0.is_null() {
            return Err(last_error("WinHttpOpenRequest"));
        }
        if WinHttpSendRequest(req.0, std::ptr::null(), 0, std::ptr::null(), 0, 0, 0) == 0 || WinHttpReceiveResponse(req.0, std::ptr::null_mut()) == 0 {
            return Err(last_error("downloading"));
        }
        // WinHTTP follows redirects by itself and only refuses HTTPS -> HTTP: a plain-HTTP
        // request (to this computer) could still end up at plain HTTP anywhere.
        let mut fin = vec![0u16; 8192];
        let mut fin_len = (fin.len() * 2) as u32;
        if WinHttpQueryOption(req.0, WINHTTP_OPTION_URL, fin.as_mut_ptr() as *mut _, &mut fin_len) == 0 {
            return Err(last_error("downloading"));
        }
        let fin = crate::util::from_wide(&fin);
        if !allowed_url(&fin) {
            return Err(format!("{url} redirects to an address that isn't HTTPS: {fin}"));
        }
        let mut status = 0u32;
        let mut len = 4u32;
        WinHttpQueryHeaders(req.0, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, std::ptr::null(), &mut status as *mut u32 as *mut _, &mut len, std::ptr::null_mut());
        if status != 200 {
            return Err(format!("the server answered {status} for {url}"));
        }
        let mut total = 0u32;
        let mut len = 4u32;
        if WinHttpQueryHeaders(req.0, WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER, std::ptr::null(), &mut total as *mut u32 as *mut _, &mut len, std::ptr::null_mut()) == 0 {
            total = 0;
        }
        let mut buf = vec![0u8; 64 << 10];
        loop {
            let mut got = 0u32;
            if WinHttpReadData(req.0, buf.as_mut_ptr() as *mut _, buf.len() as u32, &mut got) == 0 {
                return Err(last_error("downloading"));
            }
            if got == 0 {
                return Ok(());
            }
            sink(&buf[..got as usize], total as u64)?;
        }
    }
}

/// The string value of `"key"` in a flat JSON object (whitespace around ':' allowed).
fn json_string(text: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let mut rest = &text[text.find(&pat)? + pat.len()..];
    rest = rest.trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
    let mut out = String::new();
    let mut it = rest.chars();
    while let Some(c) = it.next() {
        match c {
            '"' => return Some(out),
            '\\' => match it.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'u' => {
                    let h: String = it.by_ref().take(4).collect();
                    out.push(char::from_u32(u32::from_str_radix(&h, 16).ok()?).unwrap_or('\u{FFFD}'));
                }
                o => out.push(o),
            },
            c => out.push(c),
        }
    }
    None
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// SHA-256 (FIPS 180-4).
pub struct Sha256 {
    h: [u32; 8],
    buf: Vec<u8>,
    len: u64,
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Sha256 {
        Sha256 { h: [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19], buf: Vec::with_capacity(64), len: 0 }
    }

    fn block(&mut self, b: &[u8]) {
        let mut w = [0u32; 64];
        for (i, c) in b.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*c);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b_, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b_) ^ (a & c) ^ (b_ & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b_;
            b_ = a;
            a = t1.wrapping_add(t2);
        }
        for (x, v) in self.h.iter_mut().zip([a, b_, c, d, e, f, g, h]) {
            *x = x.wrapping_add(v);
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.len += data.len() as u64;
        if !self.buf.is_empty() {
            let need = 64 - self.buf.len();
            let take = need.min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == 64 {
                let b = std::mem::take(&mut self.buf);
                self.block(&b);
                self.buf = b;
                self.buf.clear();
            }
        }
        let (blocks, rest) = data.as_chunks::<64>();
        for c in blocks {
            self.block(c);
        }
        self.buf.extend_from_slice(rest);
    }

    pub fn finish(mut self) -> [u8; 32] {
        let bits = self.len.wrapping_mul(8);
        let mut pad = vec![0x80u8];
        while (self.buf.len() + pad.len()) % 64 != 56 {
            pad.push(0);
        }
        pad.extend_from_slice(&bits.to_be_bytes());
        let len = self.len;
        self.update(&pad);
        self.len = len;
        let mut out = [0u8; 32];
        for (i, v) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_vectors() {
        let h = |s: &[u8]| {
            let mut x = Sha256::new();
            x.update(s);
            hex(&x.finish())
        };
        assert_eq!(h(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(h(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(h(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
        // Fed in odd pieces: the same as all at once.
        let data: Vec<u8> = (0..10_000u32).map(|i| (i * 31 % 251) as u8).collect();
        let mut x = Sha256::new();
        for c in data.chunks(37) {
            x.update(c);
        }
        assert_eq!(hex(&x.finish()), h(&data));
        // Lengths around the padding and block boundaries (from Python's hashlib), whole and
        // fed in two pieces split at every position.
        for (n, want) in [
            (55, "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318"),
            (56, "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a"),
            (57, "f13b2d724659eb3bf47f2dd6af1accc87b81f09f59f2b75e5c0bed6589dfe8c6"),
            (63, "7d3e74a05d7db15bce4ad9ec0658ea98e3f06eeecf16b4c6fff2da457ddc2f34"),
            (64, "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"),
            (65, "635361c48bb9eab14198e76ea8ab7f1a41685d6ad62aa9146d301d4f17eb0ae0"),
            (119, "31eba51c313a5c08226adf18d4a359cfdfd8d2e816b13f4af952f7ea6584dcfb"),
            (120, "2f3d335432c70b580af0e8e1b3674a7c020d683aa5f73aaaedfdc55af904c21c"),
            (121, "e9615320128cc7a3d6078e9af05603188e5ccbf0d07d8b735d3df5e8e0c1281f"),
            (127, "c57e9278af78fa3cab38667bef4ce29d783787a2f731d4e12200270f0c32320a"),
            (128, "6836cf13bac400e9105071cd6af47084dfacad4e5e302c94bfed24e013afb73e"),
            (129, "c12cb024a2e5551cca0e08fce8f1c5e314555cc3fef6329ee994a3db752166ae"),
            (1000, "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"),
        ] {
            let a = vec![b'a'; n];
            assert_eq!(h(&a), want, "length {n}");
            for cut in 0..=n.min(130) {
                let mut x = Sha256::new();
                x.update(&a[..cut]);
                x.update(&a[cut..]);
                assert_eq!(hex(&x.finish()), want, "length {n} split at {cut}");
            }
        }
        // Every length 0..=256 of the bytes 0, 1, 2, …: SHA-256 over all their digests.
        let bytes: Vec<u8> = (0..=255u8).collect();
        let mut all = Sha256::new();
        for n in 0..=256 {
            let mut x = Sha256::new();
            x.update(&bytes[..n]);
            all.update(&x.finish());
        }
        assert_eq!(hex(&all.finish()), "35970715cb0d62a006d72921e886dd4ea67151affe64b55164397fe5bb5c1730");
    }

    #[test]
    fn versions_and_addresses() {
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(is_newer("0.10.0", "0.9.0"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
        // Pre-releases (semver): before their release, ordered among themselves.
        assert!(is_newer("0.3.0", "0.3.0-rc.1"));
        assert!(!is_newer("0.3.0-rc.1", "0.3.0"));
        assert!(is_newer("0.3.0-rc.2", "0.3.0-rc.1"));
        assert!(is_newer("1.0.0-rc.10", "1.0.0-rc.9"));
        assert!(is_newer("1.0.0-beta", "1.0.0-alpha.7"));
        assert!(is_newer("1.0.0-alpha.1", "1.0.0-alpha"));
        assert!(is_newer("0.3.0-rc.1", "0.2.9"));
        assert!(!is_newer("1.0.0+build.5", "1.0.0"));
        assert!(is_newer("v1.2.0", "1.1.0"));
        assert!(allowed_url("https://example.com/x.json"));
        assert!(allowed_url("http://127.0.0.1:8000/x.json"));
        assert!(!allowed_url("http://example.com/x.json"));
        assert!(!allowed_url("http://127.0.0.1.evil.com/x.json"));
        assert!(!allowed_url("file:///C:/x.json"));
        // "localhost:80" is the user name here; the host is evil.com.
        assert!(!allowed_url("http://localhost:80@evil.com/x.json"));
        assert!(!allowed_url("http://127.0.0.1:1@evil.com:80/x.json"));
        assert!(allowed_url("http://localhost/x.json"));
        assert!(allowed_url("http://[::1]:8000/x.json"));
        let ok = parse_manifest(r#"{"version":"0.2.0","url":"https://e.com/s.exe","sha256":"E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855","notes":"n"}"#).unwrap();
        assert_eq!(ok.sha256, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert!(parse_manifest(r#"{"version":"0.2.0","url":"http://e.com/s.exe","sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}"#).is_err());
        assert!(parse_manifest(r#"{"version":"0.2.0","url":"https://e.com/s.exe","sha256":"abc"}"#).is_err());
    }

    /// A loopback HTTP server answering one connection per canned reply. Returns its port.
    fn http_server(ip: &str, replies: Vec<Vec<u8>>) -> u16 {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind((ip, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for r in replies {
                let Ok((mut s, _)) = l.accept() else { return };
                let mut req = Vec::new();
                let mut b = [0u8; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut b) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&b[..n]),
                    }
                }
                let _ = s.write_all(&r);
            }
        });
        port
    }

    #[test]
    fn http_responses() {
        let json = r#"{"version":"9.0.0","url":"https://e.com/s.exe","sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"}"#;
        // Chunked, no Content-Length.
        let mut chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        for part in json.as_bytes().chunks(7) {
            chunked.extend(format!("{:x}\r\n", part.len()).bytes());
            chunked.extend(part);
            chunked.extend(b"\r\n");
        }
        chunked.extend(b"0\r\n\r\n");
        // Neither: the body ends when the server closes the connection.
        let close = format!("HTTP/1.0 200 OK\r\n\r\n{json}").into_bytes();
        let port = http_server("127.0.0.1", vec![chunked, close]);
        for _ in 0..2 {
            assert_eq!(fetch_manifest(&format!("http://127.0.0.1:{port}/latest.json")).unwrap().version, "9.0.0");
        }
        // Plain HTTP only from this computer, also after a redirect (127.0.0.2 stands for any
        // other host).
        let far = http_server("127.0.0.2", vec![format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{json}", json.len()).into_bytes()]);
        let port = http_server("127.0.0.1", vec![format!("HTTP/1.1 302 Found\r\nLocation: http://127.0.0.2:{far}/latest.json\r\nContent-Length: 0\r\n\r\n").into_bytes()]);
        let e = fetch_manifest(&format!("http://127.0.0.1:{port}/latest.json")).expect_err("followed a redirect to plain HTTP elsewhere");
        assert!(e.contains("redirects"), "{e}");
        // Error statuses are errors.
        let port = http_server("127.0.0.1", vec![b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec()]);
        assert!(fetch_manifest(&format!("http://127.0.0.1:{port}/latest.json")).unwrap_err().contains("404"));
    }

    #[test]
    fn signatures() {
        // A file without a signature.
        let tmp = std::env::temp_dir().join(format!("any_unsigned_{}.exe", std::process::id()));
        std::fs::copy(crate::util::exe_path(), &tmp).unwrap();
        assert_eq!(signer(&tmp, false), Ok(None));
        let _ = std::fs::remove_file(&tmp);
        // A signed file, if one with an embedded signature is around: the whole subject.
        let candidates = [r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe", r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"];
        if let Some(p) = candidates.iter().map(Path::new).find(|p| p.exists()) {
            let s = signer(p, false).expect("valid signature").expect("signed");
            assert!(s.contains("CN=Microsoft") && s.contains("O=Microsoft") && s.contains("C=US"), "{s}");
        }
    }

    #[test]
    fn publisher_decisions() {
        let a = || Ok(Some("CN=A, O=A, C=US".to_string()));
        assert!(decide(a(), a()).is_ok());
        // Same name, different organization or country: another publisher.
        assert!(decide(a(), Ok(Some("CN=A, O=Other, C=US".into()))).is_err());
        assert!(decide(a(), Ok(None)).is_err());
        assert!(decide(a(), Err("revoked".into())).is_err());
        // This copy's own signature is broken: nothing to compare with.
        assert!(decide(Err("x".into()), a()).is_err());
        assert!(decide(Err("x".into()), Ok(None)).is_err());
        // An unsigned build of your own: the hash is the check, but a broken signature isn't.
        assert!(decide(Ok(None), Ok(None)).is_ok());
        assert!(decide(Ok(None), a()).is_ok());
        assert!(decide(Ok(None), Err("x".into())).is_err());
    }
}
