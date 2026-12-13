//! Portable sqlite-backed config override + audit log (zremote66).
//!
//! Layout (portable): `<exe_dir>/app_data/zrdp.db`
//! Layout (installed, exe dir read-only for standard users):
//!   `<exe_dir>/app_data/zrdp.db` (admin/elevated) or machine-wide
//!   `%ProgramData%\zremote66\app_data\zrdp.db` shared by all users, else
//!   per-user `<home>/app_data/zrdp.db` as a last resort.
//!
//! Tables:
//!   zrdb_cfg(uid PK, type VARCHAR(32), cfgs TEXT, status SMALLINT DEFAULT 1)
//!   zrdp_log(uid PK, type VARCHAR(32), newtime DATETIME)
//!
//! Windows also mirrors the authorization into the *current user* registry
//! `HKCU\Software\zremote66\License` (one REG_SZ per field). Reads prefer the
//! registry (always writable for the logged-on user, independent of any file
//! ACL) and fall back to sqlite only when the registry holds no record; writes
//! update both stores so the two never drift.
//!
//! The default config row has `type='cfg0'`. Its `cfgs` is AES-256-CBC (PKCS7)
//! encrypted JSON. Key = hex(MD5("zhx@@13030882113")) (32 bytes), IV = the same
//! literal (16 bytes). If the DB is missing, unreadable, or decryption fails,
//! every accessor returns None and the caller keeps original behaviour.

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use md5::{Digest, Md5};
use rusqlite::{Connection, OptionalExtension};
use serde_derive::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DB_FILE_NAME: &str = "zrdp.db";
pub const APP_DATA_DIR: &str = "app_data";
pub const CFG0_TYPE: &str = "cfg0";

/// Key/IV seed literal provided by the operator.
const KEY_SRC: &[u8] = b"zhx@@13030882113";
const IV: &[u8] = b"zhx@@13030882113"; // exactly 16 bytes

type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

/// Runtime-overridable parameters carried by `cfg0`.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct CfgOverrides {
    pub id_server: Option<String>,
    pub relay_server: Option<String>,
    pub api_server: Option<String>,
    pub public_key: Option<String>,
    pub slogan: Option<String>,
    pub domain: Option<String>,
    pub app_name: Option<String>,
    pub permanent_password: Option<String>,
    /// 注册给谁
    pub reg_to: Option<String>,
    /// 注册日期 (YYYY-MM-DD)
    pub reg_date: Option<String>,
    /// 服务截止日期 (YYYY-MM-DD); 缺省时 = 编译日期 + 30 天
    pub sv_date: Option<String>,
}

fn aes_key() -> [u8; 32] {
    let digest = Md5::digest(KEY_SRC);
    let hex = format!("{:x}", digest);
    debug_assert_eq!(hex.len(), 32);
    let mut k = [0u8; 32];
    k.copy_from_slice(hex.as_bytes());
    k
}

fn aes_encrypt(plain: &[u8]) -> anyhow::Result<String> {
    let key = aes_key();
    let ct = Aes256CbcEnc::new(&key.into(), IV.into()).encrypt_padded_vec_mut::<Pkcs7>(plain);
    Ok(B64.encode(&ct))
}

fn aes_decrypt(b64: &str) -> anyhow::Result<Vec<u8>> {
    let data = B64.decode(b64)?;
    let key = aes_key();
    let pt = Aes256CbcDec::new(&key.into(), IV.into())
        .decrypt_padded_vec_mut::<Pkcs7>(&data)
        .map_err(|_| anyhow::anyhow!("aes decrypt/pad failed"))?;
    Ok(pt)
}

use std::fs;

/// DB path. Desktop: `<exe_dir>/app_data/zrdp.db` (portable sidecar).
/// Android: app data dir (`Config::get_home()` + `app_data/zrdp.db`) — there is
/// no writable "exe" dir on Android.
///
/// zremote66 single-file mode: the self-extracting packer runs the payload from a
/// per-version extraction dir under `%LOCALAPPDATA%`, so `current_exe()` points
/// there and the user-placed sidecar `app_data/zrdp.db` would be missed. The
/// packer therefore exports `RUSTDESK_ORIG_EXE_DIR` (the real exe directory the
/// user launched) and `RUSTDESK_APPNAME`. When those are present we read/write the
/// sidecar at `<orig>/app_data/zrdp.db` instead, so the portable config is found
/// and authorizations persist beside the actual exe. The directory is created
/// on demand by `open_conn`.
///
/// Installed-build sharing: when the exe dir is not writable for the current user
/// (e.g. installed under `C:\Program Files`, whose `app_data` is read-only for
/// `BUILTIN\Users`), the sidecar can be written only by an elevated admin — so a
/// standard user would read a different per-user `home/app_data/zrdp.db` and the
/// auth would appear "lost". To make the license machine-wide (all users see the
/// same authorization and a standard user can register too), we fall back to the
/// machine-wide shared directory `%ProgramData%\zremote66\app_data\zrdp.db`
/// (`BUILTIN\Users` can create and write subdirs there by default). Only when
/// that is unavailable do we fall back to the per-user `home/app_data/zrdp.db`.
fn db_path() -> PathBuf {
    #[cfg(target_os = "android")]
    {
        let mut d = crate::config::Config::get_home();
        if d.as_os_str().is_empty() {
            return PathBuf::new();
        }
        d.push(APP_DATA_DIR);
        d.join(DB_FILE_NAME)
    }
    #[cfg(not(target_os = "android"))]
    {
        resolve_desktop_db()
    }
}

/// Resolve the DB path on desktop (Windows / macOS / Linux), non-Android.
///
/// Priority:
///  1. Portable / single-file: real exe dir (as exported by the packer, or the
///     current exe's parent) — used only when it is writable, so a standard user
///     never tries to write the read-only Program Files sidecar.
///  2. Machine-wide shared dir (`%ProgramData%\zremote66\app_data`) — all users
///     share one authorization DB; standard users can create/write it.
///  3. Per-user `home/app_data` — last resort if ProgramData is unavailable.
#[cfg(not(target_os = "android"))]
fn resolve_desktop_db() -> PathBuf {
    // Candidate 1: portable / single-file sidecar beside the real exe.
    let mut sidecar: Option<PathBuf> = None;
    if std::env::var("RUSTDESK_APPNAME").is_ok() {
        if let Ok(orig) = std::env::var("RUSTDESK_ORIG_EXE_DIR") {
            if !orig.trim().is_empty() {
                sidecar = Some(Path::new(&orig).join(APP_DATA_DIR).join(DB_FILE_NAME));
            }
        }
    }
    if sidecar.is_none() {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                sidecar = Some(dir.join(APP_DATA_DIR).join(DB_FILE_NAME));
            }
        }
    }
    if let Some(p) = sidecar {
        if let Some(dir) = p.parent() {
            if dir_is_writable(dir) {
                return p;
            }
        }
    }
    // Candidate 2: machine-wide shared DB, one authorization for all users.
    if let Some(pd) = machine_shared_dir() {
        let d = pd.join(APP_DATA_DIR);
        if dir_is_writable(&d) {
            return d.join(DB_FILE_NAME);
        }
    }
    // Candidate 3: per-user home (last resort).
    let mut d = crate::config::Config::get_home();
    if !d.as_os_str().is_empty() {
        d.push(APP_DATA_DIR);
        return d.join(DB_FILE_NAME);
    }
    PathBuf::new()
}

/// Machine-wide shared config root. On Windows this is `%ProgramData%` (standard
/// users can create subdirectories and write there by default). On other desktop
/// OSes we return `None` and fall back to the per-user home.
#[cfg(target_os = "windows")]
fn machine_shared_dir() -> Option<PathBuf> {
    std::env::var_os("PROGRAMDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}
#[cfg(not(target_os = "windows"))]
fn machine_shared_dir() -> Option<PathBuf> {
    None
}

/// Best-effort check that `dir` can be written by the current process (a probe
/// file is created then removed). Used to decide between the exe sidecar and the
/// user-writable home fallback for the cfg DB on installed builds.
fn dir_is_writable(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".zrdp_w_{}", std::process::id()));
    let ok = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .map(|_| {
            let _ = fs::remove_file(&probe);
            true
        })
        .unwrap_or(false);
    ok
}

// ---------------------------------------------------------------------------
// Field access helpers (shared by the sqlite reader and the registry mirror)
// ---------------------------------------------------------------------------

/// Every override field, in a stable order. Adding a field only needs an entry
/// here plus a matching arm in `ov_get` / `ov_set`.
const OV_FIELDS: [&str; 11] = [
    "id_server",
    "relay_server",
    "api_server",
    "public_key",
    "slogan",
    "domain",
    "app_name",
    "permanent_password",
    "reg_to",
    "reg_date",
    "sv_date",
];

fn ov_get<'a>(o: &'a CfgOverrides, name: &str) -> Option<&'a String> {
    match name {
        "id_server" => o.id_server.as_ref(),
        "relay_server" => o.relay_server.as_ref(),
        "api_server" => o.api_server.as_ref(),
        "public_key" => o.public_key.as_ref(),
        "slogan" => o.slogan.as_ref(),
        "domain" => o.domain.as_ref(),
        "app_name" => o.app_name.as_ref(),
        "permanent_password" => o.permanent_password.as_ref(),
        "reg_to" => o.reg_to.as_ref(),
        "reg_date" => o.reg_date.as_ref(),
        "sv_date" => o.sv_date.as_ref(),
        _ => None,
    }
}

fn ov_set(o: &mut CfgOverrides, name: &str, v: Option<String>) {
    match name {
        "id_server" => o.id_server = v,
        "relay_server" => o.relay_server = v,
        "api_server" => o.api_server = v,
        "public_key" => o.public_key = v,
        "slogan" => o.slogan = v,
        "domain" => o.domain = v,
        "app_name" => o.app_name = v,
        "permanent_password" => o.permanent_password = v,
        "reg_to" => o.reg_to = v,
        "reg_date" => o.reg_date = v,
        "sv_date" => o.sv_date = v,
        _ => {}
    }
}

/// True when at least one non-empty field is present (i.e. the record carries
/// real registration data rather than an empty shell).
fn ov_has_any(o: &CfgOverrides) -> bool {
    OV_FIELDS
        .iter()
        .any(|n| ov_get(o, n).map_or(false, |s| !s.is_empty()))
}

/// Overlay `b` onto `a`: every non-empty field of `b` wins, `a` fills the rest.
fn ov_merge(a: &CfgOverrides, b: &CfgOverrides) -> CfgOverrides {
    let mut out = a.clone();
    for n in OV_FIELDS.iter() {
        if let Some(v) = ov_get(b, n).filter(|s| !s.is_empty()) {
            ov_set(&mut out, n, Some(v.clone()));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Per-user registry mirror (Windows): HKCU\Software\zremote66\License
// ---------------------------------------------------------------------------
//
// Why: an installed build under `C:\Program Files` may leave every file-based
// store read-only for a standard user, and even `%ProgramData%` can be locked
// down on managed machines. `HKCU` is always writable for the logged-on user,
// so it is the most reliable place to keep the authorization and it is
// per-user by definition. Raw advapi32 FFI keeps this dependency-free (no new
// crate, so the rustc 1.75 CI pin and the lockfile stay untouched).

#[cfg(target_os = "windows")]
mod reg {
    use super::{ov_get, ov_set, CfgOverrides, OV_FIELDS};
    use std::os::windows::ffi::OsStrExt;

    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as isize;
    const KEY_READ: u32 = 0x2_0019;
    const KEY_WRITE: u32 = 0x2_0006;
    /// Read/write the 64-bit view from any process bitness, so a 32-bit build
    /// and a 64-bit build see the same record instead of Wow6432Node.
    const KEY_WOW64_64KEY: u32 = 0x0100;
    const REG_SZ: u32 = 1;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_SUCCESS: i32 = 0;

    /// Registry key holding the authorization, relative to HKCU.
    pub const KEY_PATH: &str = r"Software\zremote66\License";

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            hkey: isize,
            sub_key: *const u16,
            reserved: u32,
            class: *const u16,
            options: u32,
            sam: u32,
            security_attributes: *const core::ffi::c_void,
            result: *mut isize,
            disposition: *mut u32,
        ) -> i32;
        fn RegOpenKeyExW(
            hkey: isize,
            sub_key: *const u16,
            options: u32,
            sam: u32,
            result: *mut isize,
        ) -> i32;
        fn RegSetValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: u32,
            ty: u32,
            data: *const u8,
            len: u32,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: isize,
            value_name: *const u16,
            reserved: *mut u32,
            ty: *mut u32,
            data: *mut u8,
            len: *mut u32,
        ) -> i32;
        fn RegDeleteValueW(hkey: isize, value_name: *const u16) -> i32;
        fn RegCloseKey(hkey: isize) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Write every field; empty fields are removed so a re-issued authorization
    /// never leaves a stale value behind.
    pub fn write(o: &CfgOverrides) -> bool {
        let sub = wide(KEY_PATH);
        let mut hkey: isize = 0;
        let mut disp: u32 = 0;
        let rc = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                sub.as_ptr(),
                0,
                std::ptr::null(),
                0,
                KEY_WRITE | KEY_WOW64_64KEY,
                std::ptr::null(),
                &mut hkey,
                &mut disp,
            )
        };
        if rc != ERROR_SUCCESS || hkey == 0 {
            log::warn!("zremote66 reg: create HKCU\\{} failed ({})", KEY_PATH, rc);
            return false;
        }
        let mut ok = true;
        for name in OV_FIELDS.iter() {
            let vname = wide(name);
            let val = ov_get(o, name).filter(|s| !s.is_empty());
            let rc = unsafe {
                match val {
                    Some(s) => {
                        let mut data: Vec<u16> = s.encode_utf16().collect();
                        data.push(0); // REG_SZ is NUL terminated
                        let bytes = data.len() * 2;
                        RegSetValueExW(
                            hkey,
                            vname.as_ptr(),
                            0,
                            REG_SZ,
                            data.as_ptr() as *const u8,
                            bytes as u32,
                        )
                    }
                    None => RegDeleteValueW(hkey, vname.as_ptr()),
                }
            };
            // Deleting a value that was never written is not an error.
            if rc != ERROR_SUCCESS && rc != ERROR_FILE_NOT_FOUND {
                log::warn!("zremote66 reg: set {} failed ({})", name, rc);
                ok = false;
            }
        }
        unsafe {
            RegCloseKey(hkey);
        }
        ok
    }

    /// Read the record; `None` when the key is absent or carries nothing.
    pub fn read() -> Option<CfgOverrides> {
        let sub = wide(KEY_PATH);
        let mut hkey: isize = 0;
        let rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                sub.as_ptr(),
                0,
                KEY_READ | KEY_WOW64_64KEY,
                &mut hkey,
            )
        };
        if rc != ERROR_SUCCESS || hkey == 0 {
            return None;
        }
        let mut ov = CfgOverrides::default();
        for name in OV_FIELDS.iter() {
            let vname = wide(name);
            let mut ty: u32 = 0;
            let mut len: u32 = 0;
            // First call: required size (bytes) for the string payload.
            let rc = unsafe {
                RegQueryValueExW(
                    hkey,
                    vname.as_ptr(),
                    std::ptr::null_mut(),
                    &mut ty,
                    std::ptr::null_mut(),
                    &mut len,
                )
            };
            if rc != ERROR_SUCCESS || len < 2 || ty != REG_SZ {
                continue;
            }
            let mut buf: Vec<u16> = vec![0u16; (len as usize) / 2 + 1];
            let mut len2 = len;
            let rc = unsafe {
                RegQueryValueExW(
                    hkey,
                    vname.as_ptr(),
                    std::ptr::null_mut(),
                    &mut ty,
                    buf.as_mut_ptr() as *mut u8,
                    &mut len2,
                )
            };
            if rc != ERROR_SUCCESS {
                continue;
            }
            let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
            let s = String::from_utf16_lossy(&buf[..end]);
            if !s.is_empty() {
                ov_set(&mut ov, name, Some(s));
            }
        }
        unsafe {
            RegCloseKey(hkey);
        }
        if super::ov_has_any(&ov) {
            Some(ov)
        } else {
            None
        }
    }
}

/// Non-Windows: no registry, callers fall through to sqlite.
#[cfg(not(target_os = "windows"))]
mod reg {
    use super::CfgOverrides;
    pub const KEY_PATH: &str = "";
    pub fn write(_o: &CfgOverrides) -> bool {
        false
    }
    pub fn read() -> Option<CfgOverrides> {
        None
    }
}

fn open_conn() -> Option<Connection> {
    let path = db_path();
    if path.as_os_str().is_empty() {
        return None;
    }
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    // zremote66: log the resolved sqlite DB path once so the operator can verify the
    // authorization persisted to the expected sidecar (e.g. beside the real exe vs
    // the single-file extraction dir) instead of guessing.
    log::info!("zremote66 cfg0 db path: {}", path.display());
    let conn = Connection::open(&path).ok()?;
    let _ = conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS zrdb_cfg (uid INTEGER PRIMARY KEY AUTOINCREMENT, type VARCHAR(32) NOT NULL, cfgs TEXT NOT NULL, status SMALLINT NOT NULL DEFAULT 1); \
         CREATE TABLE IF NOT EXISTS zrdp_log (uid INTEGER PRIMARY KEY AUTOINCREMENT, type VARCHAR(32) NOT NULL, newtime DATETIME NOT NULL);",
    );
    Some(conn)
}

/// Read + decrypt the latest enabled `cfg0` from sqlite only.
fn load_cfg0_sqlite() -> Option<CfgOverrides> {
    let conn = open_conn()?;
    let row: Option<String> = conn
        .query_row(
            "SELECT cfgs FROM zrdb_cfg WHERE type=?1 AND status=1 ORDER BY uid DESC LIMIT 1",
            [CFG0_TYPE],
            |r| r.get(0),
        )
        .optional()
        .ok()?;
    let plain = aes_decrypt(&row?).ok()?;
    serde_json::from_slice::<CfgOverrides>(&plain).ok()
}

/// Read the effective `cfg0`. On Windows the current-user registry
/// (`HKCU\Software\zremote66\License`) is authoritative: it is checked first and
/// sqlite is only used when the registry holds no record (or to fill fields the
/// registry does not carry). Returns `None` on any failure so the caller keeps
/// the original behaviour.
pub fn load_cfg0() -> Option<CfgOverrides> {
    let db = load_cfg0_sqlite();
    match reg::read() {
        Some(r) => {
            log::info!(
                "zremote66 cfg0 source: HKCU\\{} (registry)",
                reg::KEY_PATH
            );
            Some(match db {
                Some(d) => ov_merge(&d, &r),
                None => r,
            })
        }
        None => db,
    }
}

/// Append an audit event to `zrdp_log` with the current local time.
pub fn log_event(ty: &str) {
    if ty.len() > 32 {
        return;
    }
    if let Some(conn) = open_conn() {
        let _ = conn.execute(
            "INSERT INTO zrdp_log(type, newtime) VALUES(?1, datetime('now','localtime'))",
            rusqlite::params![ty],
        );
    }
}

extern "C" {
    // CRT/glibc atexit available on Windows (MSVC/MinGW), Linux, macOS and Android.
    fn atexit(callback: extern "C" fn());
}

extern "C" fn shutdown_cb() {
    // Best-effort audit write; ignore any failure (process is exiting).
    let path = db_path();
    if path.as_os_str().is_empty() {
        return;
    }
    if let Ok(conn) = Connection::open(&path) {
        let _ = conn.execute(
            "INSERT INTO zrdp_log(type, newtime) VALUES('shutdown', datetime('now','localtime'))",
            [],
        );
    }
}

/// Register a process-exit hook that records a `shutdown` audit event.
pub fn register_shutdown_hook() {
    unsafe {
        atexit(shutdown_cb);
    }
}

/// Serialize + AES-encrypt `ov`, then UPSERT into `zrdb_cfg` as `cfg0`:
/// update the latest row when present, insert when absent. Returns the sqlite
/// result only; `upsert_cfg0` below also mirrors to the registry.
fn upsert_cfg0_sqlite(ov: &CfgOverrides) -> bool {
    let Some(conn) = open_conn() else {
        return false;
    };
    let plain = match serde_json::to_vec(ov) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let enc = match aes_encrypt(&plain) {
        Ok(e) => e,
        Err(_) => return false,
    };
    let uid: Option<i64> = conn
        .query_row(
            "SELECT uid FROM zrdb_cfg WHERE type=?1 ORDER BY uid DESC LIMIT 1",
            [CFG0_TYPE],
            |r| r.get(0),
        )
        .unwrap_or(None);
    let res = match uid {
        Some(u) => conn.execute(
            "UPDATE zrdb_cfg SET cfgs=?1 WHERE uid=?2",
            rusqlite::params![enc, u],
        ),
        None => conn.execute(
            "INSERT INTO zrdb_cfg(type, cfgs, status) VALUES(?1, ?2, 1)",
            rusqlite::params![CFG0_TYPE, enc],
        ),
    };
    res.is_ok()
}

/// Persist `ov` to every available store: the sqlite cfg0 row and, on Windows,
/// the current-user registry. Success means at least one store accepted it, so
/// an installed build whose files are read-only for a standard user still
/// persists the authorization (in HKCU) instead of reporting a false failure.
pub fn upsert_cfg0(ov: &CfgOverrides) -> bool {
    let db_ok = upsert_cfg0_sqlite(ov);
    let reg_ok = reg::write(ov);
    if !db_ok {
        log::warn!(
            "zremote66: sqlite cfg0 write failed (registry write: {})",
            reg_ok
        );
    }
    db_ok || reg_ok
}

/// Decrypt an operator-issued auth code (AES-encrypted JSON), merge its fields
/// over the current cfg0, and UPSERT. Returns the merged overrides on success.
pub fn apply_auth_code(enc: &str) -> Result<CfgOverrides, String> {
    // Z远程协助: 授权码验证/覆盖规则——必须正确解密并解析为合法 JSON 才算有效授权，
    // 才能覆盖之前授权；无效输入不写入数据库(不覆盖之前正确授权)。
    // 错误提示仅"授权码错误"，不暴露 aes/加密/格式等技术细节。
    let plain = aes_decrypt(enc).map_err(|_| "授权码错误".to_owned())?;
    let auth: CfgOverrides =
        serde_json::from_slice(&plain).map_err(|_| "授权码错误".to_owned())?;
    let mut merged = load_cfg0().unwrap_or_default();
    macro_rules! merge {
        ($($f:ident),*) => {
            $( if auth.$f.is_some() { merged.$f = auth.$f; } )*
        };
    }
    merge!(
        id_server,
        relay_server,
        api_server,
        public_key,
        slogan,
        domain,
        app_name,
        permanent_password,
        reg_to,
        reg_date,
        sv_date
    );
    if !upsert_cfg0(&merged) {
        return Err("写入数据库失败".to_owned());
    }
    Ok(merged)
}

/// On first launch (no cfg0 row yet) seed a preset license: reg_to = the given
/// name, sv_date = build date + 365 days. Existing rows are left untouched so a
/// user-issued auth code is never overwritten.
pub fn ensure_preset(build_date: &str, reg_to: &str) {
    if load_cfg0().is_some() {
        return;
    }
    let bd = build_date.get(..10).unwrap_or(build_date);
    let sv = match chrono::NaiveDate::parse_from_str(bd, "%Y-%m-%d") {
        Ok(d) => d
            .checked_add_signed(chrono::Duration::days(365))
            .map(|d| d.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| bd.to_string()),
        Err(_) => bd.to_string(),
    };
    let ov = CfgOverrides {
        reg_to: Some(reg_to.to_owned()),
        reg_date: Some(bd.to_string()),
        sv_date: Some(sv),
        ..Default::default()
    };
    let _ = upsert_cfg0(&ov);
}
