//! The Windows backend (Codex's design for Windows): the command runs under a write restricted token. Every
//! write is checked twice, once against the user's own groups and once
//! against the token's restricting SIDs: one capability SID per writable
//! folder (granted on that folder once, inheritable, and kept), Omnix's
//! marker SID, the logon SID and Everyone. A folder that grants none of
//! them refuses the write; each protected folder carries a deny for the
//! session folder's SID, kept too. Reads, deletes and renames are not
//! confined, nor is the network (`partial`), and a profile with
//! `denyRead` is refused.
//!
//! `std::process::Command` cannot take a token, so the command is started
//! here with `CreateProcessAsUserW`, suspended, its standard handles the
//! only ones it inherits; `process::Tree::spawn_restricted` puts it in the
//! call's Job Object and resumes it.

use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, GENERIC_ALL, GENERIC_READ, HANDLE, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSidToSidW, DENY_ACCESS, EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW,
    NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_IS_SID,
    TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, AddAccessAllowedAce, CreateRestrictedToken,
    DACL_SECURITY_INFORMATION, DISABLE_MAX_PRIVILEGE, EqualSid, GetAce, GetLengthSid,
    GetTokenInformation, INHERITED_ACE, InitializeAcl, PSID, SECURITY_ATTRIBUTES,
    SID_AND_ATTRIBUTES, SUB_CONTAINERS_AND_OBJECTS_INHERIT, SetTokenInformation,
    TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DEFAULT_DACL, TOKEN_DUPLICATE, TOKEN_GROUPS,
    TOKEN_QUERY, TOKEN_USER, TokenDefaultDacl, TokenLogonSid, TokenRestrictedSids, TokenUser,
    WRITE_RESTRICTED,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, DELETE, FILE_APPEND_DATA, FILE_DELETE_CHILD, FILE_GENERIC_EXECUTE,
    FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, OPEN_EXISTING, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, OpenProcess, OpenProcessToken,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject,
};

use super::{Enforcement, Mode, Policy, Refusal, Status, find_program};

/// The SID every Omnix restricted token carries among its restricting
/// SIDs, and the root of each folder's capability SID: the server refuses
/// a peer whose token holds it.
pub const MARKER_SID: &str = "S-1-9-79-77-78-88";

/// What `partial` leaves open here.
pub const PARTIAL_REASON: &str = "Windows confines a command's writes only: reads, deletes and renames are not checked, so a command may delete what you may, or move a protected folder aside and make a new one whose settings and hooks then widen its own sandbox; a file or folder whose ACL grants Everyone or your logon session write stays writable (programs fail to start without those two); and the network cannot be refused without administrator rights";

pub fn status(policy: &Policy) -> Status {
    if !policy.deny_read.is_empty() {
        return Status::new(
            policy.mode,
            Enforcement::Unavailable,
            Some(
                "the Windows sandbox cannot hide a path from reads, so a profile with sandbox.denyRead is refused"
                    .into(),
            ),
        );
    }
    Status::new(
        policy.mode,
        Enforcement::Partial,
        Some(PARTIAL_REASON.into()),
    )
}

/// What a confined spawn needs: the restricted token and the program found
/// on `PATH`.
pub struct Spawn {
    token: OwnedHandle,
}

/// The command for `program args` under `policy` and the token it starts
/// with. A `.bat` or `.cmd` program is refused: `cmd` would read its
/// arguments again.
pub fn command(
    policy: &Policy,
    program: &str,
    args: &[String],
) -> Result<(Command, Spawn), Refusal> {
    let path = std::env::var_os("PATH");
    let found = find_program(program, path.as_deref(), &[".exe", ".com"]);
    let batch = |p: &Path| {
        p.extension()
            .and_then(OsStr::to_str)
            .is_some_and(|e| e.eq_ignore_ascii_case("bat") || e.eq_ignore_ascii_case("cmd"))
    };
    let found = match found {
        Some(p) if batch(&p) => None,
        other => other,
    };
    let Some(found) = found else {
        let script = find_program(program, path.as_deref(), &[".bat", ".cmd"]).filter(|p| batch(p));
        return Err(match script {
            Some(script) => Refusal::Refused(format!(
                "{}: {} is a batch script, which cmd would read its arguments again for; run it as [\"cmd\", \"/c\", \"{}\", ...]",
                super::blocked(policy.mode),
                script.display(),
                program
            )),
            None => Refusal::NotFound,
        });
    };
    let token = prepare(policy).map_err(|e| {
        Refusal::RunnerFailed(format!("the restricted token could not be made: {e}"))
    })?;
    let mut cmd = crate::process::command(found);
    cmd.args(args);
    Ok((cmd, Spawn { token }))
}

/// Grants each writable folder its SID, denies the session folder's SID on
/// each protected folder, and makes the token.
fn prepare(policy: &Policy) -> std::io::Result<OwnedHandle> {
    let mut caps = Vec::new();
    for dir in policy.writable() {
        let sid = Sid::parse(&folder_sid(&dir))?;
        ensure_ace(&dir, &sid, true)?;
        caps.push(sid);
    }
    if policy.mode == Mode::WorkspaceWrite {
        let root = Sid::parse(&folder_sid(&policy.root))?;
        // A deny lands only on a folder that exists, so every missing
        // protected folder is made first (`.git`, `.omnix` and `.aws` too,
        // which the other backends leave alone): otherwise a command could
        // make one and write into it in the same call.
        for dir in policy.protected() {
            if std::fs::symlink_metadata(&dir).is_err() {
                std::fs::create_dir(&dir)?;
            }
            if dir.is_dir() {
                ensure_ace(&dir, &root, false)?;
            }
        }
        // The temp folder may lie in a protected Omnix home: its own
        // explicit grant comes before the inherited deny.
        ensure_ace(&policy.temp, &Sid::parse(&folder_sid(&policy.temp))?, true)?;
    }
    restricted_token(&caps)
}

/// The capability SID of `folder`: the marker and four numbers from the
/// SHA-256 of its lower case path, so it is the same on every run and a
/// grant made once is found again.
pub fn folder_sid(folder: &Path) -> String {
    let key = folder.to_string_lossy().to_lowercase();
    let digest = Sha256::digest(key.as_bytes());
    let part =
        |i: usize| u32::from_le_bytes([digest[i], digest[i + 1], digest[i + 2], digest[i + 3]]);
    format!(
        "{MARKER_SID}-{}-{}-{}-{}",
        part(0),
        part(4),
        part(8),
        part(12)
    )
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(Some(0)).collect()
}

fn last_error() -> std::io::Error {
    std::io::Error::last_os_error()
}

/// A SID held in its own buffer.
struct Sid(Vec<u8>);

impl Sid {
    fn parse(text: &str) -> std::io::Result<Sid> {
        let w = wide(OsStr::new(text));
        let mut sid: PSID = std::ptr::null_mut();
        // SAFETY: a NUL terminated string; the SID it returns is copied and
        // freed with `LocalFree`, as the API asks.
        unsafe {
            if ConvertStringSidToSidW(w.as_ptr(), &mut sid) == 0 {
                return Err(last_error());
            }
            let owned = Sid::copy(sid);
            LocalFree(sid);
            Ok(owned)
        }
    }

    /// Copies the SID at `sid`.
    ///
    /// # Safety
    /// `sid` points at a valid SID.
    unsafe fn copy(sid: PSID) -> Sid {
        // SAFETY: the caller hands a valid SID; its length bounds the copy.
        unsafe {
            let len = GetLengthSid(sid) as usize;
            Sid(std::slice::from_raw_parts(sid.cast::<u8>(), len).to_vec())
        }
    }

    fn ptr(&self) -> PSID {
        self.0.as_ptr().cast_mut().cast()
    }

    fn is(&self, other: PSID) -> bool {
        // SAFETY: both are valid SIDs for the call.
        unsafe { EqualSid(self.ptr(), other) != 0 }
    }
}

/// Whether `folder`'s own DACL already holds an explicit, inheritable
/// allow (or deny) for `sid`.
fn has_ace(dacl: *const ACL, sid: &Sid, allow: bool) -> bool {
    if dacl.is_null() {
        return false;
    }
    let want = if allow { 0u8 } else { 1u8 };
    // SAFETY: `dacl` is the DACL `GetNamedSecurityInfoW` returned, read
    // within its own ACE count; an allow and a deny ACE share this layout.
    unsafe {
        for i in 0..u32::from((*dacl).AceCount) {
            let mut ace: *mut c_void = std::ptr::null_mut();
            if GetAce(dacl, i, &mut ace) == 0 {
                continue;
            }
            let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
            let header = (*ace).Header;
            if header.AceType == want
                && u32::from(header.AceFlags) & INHERITED_ACE == 0
                && sid.is((&raw mut (*ace).SidStart).cast())
            {
                return true;
            }
        }
    }
    false
}

/// What a writable folder grants its SID: read, write, run and delete,
/// never its ACL or owner.
const GRANT_MASK: u32 =
    FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE | FILE_DELETE_CHILD;
/// What a protected folder denies the session folder's SID.
const DENY_MASK: u32 = FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_WRITE_EA
    | FILE_WRITE_ATTRIBUTES
    | FILE_DELETE_CHILD
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER;

/// Adds an inheritable allow (or deny) for `sid` to `folder`'s DACL unless
/// it is already there, so a folder is granted once and kept.
fn ensure_ace(folder: &Path, sid: &Sid, allow: bool) -> std::io::Result<()> {
    let name = wide(folder.as_os_str());
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd: *mut c_void = std::ptr::null_mut();
    // SAFETY: every out pointer is valid; the descriptor and the new ACL
    // are freed with `LocalFree`, as the API asks.
    unsafe {
        let rc = GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        );
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        if has_ace(dacl, sid, allow) {
            LocalFree(sd);
            return Ok(());
        }
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: if allow { GRANT_MASK } else { DENY_MASK },
            grfAccessMode: if allow { GRANT_ACCESS } else { DENY_ACCESS },
            grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: 0,
                ptstrName: sid.ptr().cast(),
            },
        };
        let mut new_acl: *mut ACL = std::ptr::null_mut();
        let rc = SetEntriesInAclW(1, &entry, dacl, &mut new_acl);
        if rc != 0 {
            LocalFree(sd);
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        let rc = SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            new_acl,
            std::ptr::null(),
        );
        LocalFree(new_acl.cast());
        LocalFree(sd);
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
    }
    Ok(())
}

/// A token information class read into a buffer of its own size, `u64`
/// elements so the structs read from its front are aligned; any pointer
/// they hold points into the same buffer.
fn token_info(token: HANDLE, class: i32) -> std::io::Result<Vec<u64>> {
    let mut len = 0u32;
    // SAFETY: the first call sizes the buffer, the second fills it.
    unsafe {
        GetTokenInformation(token, class, std::ptr::null_mut(), 0, &mut len);
        if len == 0 {
            return Err(last_error());
        }
        let mut buf = vec![0u64; (len as usize).div_ceil(8)];
        if GetTokenInformation(token, class, buf.as_mut_ptr().cast(), len, &mut len) == 0 {
            return Err(last_error());
        }
        Ok(buf)
    }
}

/// The write restricted token: this process's own, every privilege but
/// change notify dropped, the restricting SIDs `caps`, the marker, the
/// logon SID and Everyone, and a default DACL its own objects pass both
/// checks with.
fn restricted_token(caps: &[Sid]) -> std::io::Result<OwnedHandle> {
    // SAFETY: each handle is checked and owned; every buffer read is the
    // one the API filled, at its own alignment.
    unsafe {
        let mut base: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT,
            &mut base,
        ) == 0
        {
            return Err(last_error());
        }
        let base = OwnedHandle::from_raw_handle(base);
        let logon = group_sid(base.as_raw_handle(), TokenLogonSid)?;
        let user = {
            let buf = token_info(base.as_raw_handle(), TokenUser)?;
            let user = buf.as_ptr().cast::<TOKEN_USER>();
            Sid::copy((*user).User.Sid)
        };
        let everyone = Sid::parse("S-1-1-0")?;
        let marker = Sid::parse(MARKER_SID)?;
        let mut restrict: Vec<SID_AND_ATTRIBUTES> = caps
            .iter()
            .chain([&marker, &logon, &everyone])
            .map(|s| SID_AND_ATTRIBUTES {
                Sid: s.ptr(),
                Attributes: 0,
            })
            .collect();
        let mut new: HANDLE = std::ptr::null_mut();
        if CreateRestrictedToken(
            base.as_raw_handle(),
            DISABLE_MAX_PRIVILEGE | WRITE_RESTRICTED,
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            u32::try_from(restrict.len()).unwrap_or(0),
            restrict.as_mut_ptr(),
            &mut new,
        ) == 0
        {
            return Err(last_error());
        }
        let new = OwnedHandle::from_raw_handle(new);
        let system = Sid::parse("S-1-5-18")?;
        let sids = [&logon, &user, &system];
        let size = size_of::<ACL>()
            + sids
                .iter()
                .map(|s| size_of::<ACCESS_ALLOWED_ACE>() - 4 + s.0.len())
                .sum::<usize>();
        let mut acl = vec![0u64; size.div_ceil(8)];
        let acl_ptr = acl.as_mut_ptr().cast::<ACL>();
        if InitializeAcl(acl_ptr, u32::try_from(size).unwrap_or(0), ACL_REVISION) == 0 {
            return Err(last_error());
        }
        for sid in sids {
            if AddAccessAllowedAce(acl_ptr, ACL_REVISION, GENERIC_ALL, sid.ptr()) == 0 {
                return Err(last_error());
            }
        }
        let info = TOKEN_DEFAULT_DACL {
            DefaultDacl: acl_ptr,
        };
        if SetTokenInformation(
            new.as_raw_handle(),
            TokenDefaultDacl,
            (&raw const info).cast(),
            u32::try_from(size_of::<TOKEN_DEFAULT_DACL>()).unwrap_or(0),
        ) == 0
        {
            return Err(last_error());
        }
        Ok(new)
    }
}

/// The first SID of a `TOKEN_GROUPS` class (the logon SID).
fn group_sid(token: HANDLE, class: i32) -> std::io::Result<Sid> {
    let buf = token_info(token, class)?;
    // SAFETY: the buffer holds a TOKEN_GROUPS the API filled; its first
    // group's SID points into the same buffer, alive across the copy.
    unsafe {
        let groups = buf.as_ptr().cast::<TOKEN_GROUPS>();
        if (*groups).GroupCount == 0 {
            return Err(std::io::Error::other("the token has no logon SID"));
        }
        Ok(Sid::copy((*groups).Groups[0].Sid))
    }
}

/// Whether `pid`'s token carries Omnix's marker among its restricting SIDs.
pub fn carries_marker(pid: u32) -> bool {
    let Ok(marker) = Sid::parse(MARKER_SID) else {
        return false;
    };
    // SAFETY: every handle is checked and closed; the groups are read
    // within their own count.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let mut token: HANDLE = std::ptr::null_mut();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token) != 0;
        CloseHandle(process);
        if !opened {
            return false;
        }
        let token = OwnedHandle::from_raw_handle(token);
        let Ok(buf) = token_info(token.as_raw_handle(), TokenRestrictedSids) else {
            return false;
        };
        let groups = buf.as_ptr().cast::<TOKEN_GROUPS>();
        let count = (*groups).GroupCount as usize;
        let first = (&raw const (*groups).Groups).cast::<SID_AND_ATTRIBUTES>();
        (0..count).any(|i| marker.is((*first.add(i)).Sid))
    }
}

/// The process that owns the client end of the loopback connection from
/// `client` to `server`, by `GetExtendedTcpTable`; `None` when the table
/// cannot be read or holds no such connection.
pub fn tcp_owner(server: std::net::SocketAddr, client: std::net::SocketAddr) -> Option<u32> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID,
        TCP_TABLE_OWNER_PID_CONNECTIONS,
    };
    let family: u32 = if client.is_ipv4() { 2 } else { 23 };
    // One buffer for every lookup, sized by the table's largest answer so
    // far: the usual lookup is one call, a grown table two.
    static TABLE: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());
    let mut buf = TABLE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // SAFETY: the buffer's byte size is passed with it; rows are read
    // within the count the table states, at the buffer's u64 alignment.
    unsafe {
        let mut filled = false;
        for _ in 0..4 {
            let mut size = u32::try_from(buf.len() * 8).unwrap_or(u32::MAX);
            let rc = GetExtendedTcpTable(
                if buf.is_empty() {
                    std::ptr::null_mut()
                } else {
                    buf.as_mut_ptr().cast()
                },
                &mut size,
                0,
                family,
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            );
            if rc == 0 && !buf.is_empty() {
                filled = true;
                break;
            }
            if rc != ERROR_INSUFFICIENT_BUFFER && rc != 0 {
                return None;
            }
            // Room for connections opened before the next call.
            let want = (size as usize).div_ceil(8) + 64;
            buf.resize(want, 0);
        }
        if !filled {
            return None;
        }
        let count = buf.as_ptr().cast::<u32>().read() as usize;
        let port = |p: u32| u16::from_be(p as u16);
        // The rows start after the count, at the row's own alignment (4).
        let rows = buf.as_ptr().cast::<u8>().add(4);
        match (client, server) {
            (std::net::SocketAddr::V4(c), std::net::SocketAddr::V4(s)) => {
                let rows = rows.cast::<MIB_TCPROW_OWNER_PID>();
                (0..count)
                    .map(|i| rows.add(i).read_unaligned())
                    .find_map(|r| {
                        (r.dwLocalAddr.to_ne_bytes() == c.ip().octets()
                            && port(r.dwLocalPort) == c.port()
                            && r.dwRemoteAddr.to_ne_bytes() == s.ip().octets()
                            && port(r.dwRemotePort) == s.port())
                        .then_some(r.dwOwningPid)
                    })
            }
            (std::net::SocketAddr::V6(c), std::net::SocketAddr::V6(s)) => {
                let rows = rows.cast::<MIB_TCP6ROW_OWNER_PID>();
                (0..count)
                    .map(|i| rows.add(i).read_unaligned())
                    .find_map(|r| {
                        (r.ucLocalAddr == c.ip().octets()
                            && port(r.dwLocalPort) == c.port()
                            && r.ucRemoteAddr == s.ip().octets()
                            && port(r.dwRemotePort) == s.port())
                        .then_some(r.dwOwningPid)
                    })
            }
            _ => None,
        }
    }
}

/// Whether the client end of a connection to this server is a confined
/// command: in one of the confined Job Objects (`process.rs`), or carrying
/// the marker in its token. Only the direct TCP peer is identified: a
/// helper a confined command reached outside its job (a system service)
/// is not, and it can read the boot file's token on Windows. `Err` when
/// the peer cannot be found, which the server refuses too.
pub fn confined_peer(
    server: std::net::SocketAddr,
    client: std::net::SocketAddr,
) -> Result<bool, String> {
    let pid = tcp_owner(server, client)
        .ok_or_else(|| format!("no process owns the connection from {client}"))?;
    Ok(crate::process::in_confined_job(pid) || carries_marker(pid))
}

/// Whether `sid` is one of Omnix's own: the marker or a folder's SID.
fn is_omnix_sid(sid: PSID) -> bool {
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: a valid SID; the string it returns is read up to its NUL
    // and freed with `LocalFree`.
    unsafe {
        if ConvertSidToStringSidW(sid, &mut text) == 0 {
            return false;
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        s == MARKER_SID || s.starts_with(&format!("{MARKER_SID}-"))
    }
}

/// The ACEs of `path`'s DACL naming one of Omnix's SIDs, explicit and
/// inherited alike.
pub fn omnix_aces(path: &Path) -> std::io::Result<usize> {
    let name = wide(path.as_os_str());
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd: *mut c_void = std::ptr::null_mut();
    // SAFETY: as `ensure_ace`; ACEs are read within the DACL's count.
    unsafe {
        let rc = GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        );
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        let mut n = 0;
        if !dacl.is_null() {
            for i in 0..u32::from((*dacl).AceCount) {
                let mut ace: *mut c_void = std::ptr::null_mut();
                if GetAce(dacl, i, &mut ace) != 0 {
                    let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
                    if is_omnix_sid((&raw mut (*ace).SidStart).cast()) {
                        n += 1;
                    }
                }
            }
        }
        LocalFree(sd);
        Ok(n)
    }
}

/// Removes the explicit ACEs naming Omnix's SIDs from `path`'s DACL; the
/// copies its children inherited go with them. Returns how many it
/// removed; a path that is not there removes none.
fn strip_omnix_aces(path: &Path) -> std::io::Result<usize> {
    use windows_sys::Win32::Security::{
        AddAce, GetSecurityDescriptorControl, PROTECTED_DACL_SECURITY_INFORMATION,
        SE_DACL_PROTECTED, UNPROTECTED_DACL_SECURITY_INFORMATION,
    };
    if std::fs::symlink_metadata(path).is_err() {
        return Ok(0);
    }
    let name = wide(path.as_os_str());
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd: *mut c_void = std::ptr::null_mut();
    // SAFETY: as `ensure_ace`; each kept ACE is copied whole, by its own
    // size, into a buffer sized for all of them.
    unsafe {
        let rc = GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        );
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        if dacl.is_null() {
            LocalFree(sd);
            return Ok(0);
        }
        let mut control = 0u16;
        let mut revision = 0u32;
        GetSecurityDescriptorControl(sd, &mut control, &mut revision);
        let size = usize::from((*dacl).AclSize);
        let mut buf = vec![0u64; size.div_ceil(8)];
        let new_acl = buf.as_mut_ptr().cast::<ACL>();
        if InitializeAcl(new_acl, u32::try_from(size).unwrap_or(0), ACL_REVISION) == 0 {
            let e = last_error();
            LocalFree(sd);
            return Err(e);
        }
        let mut removed = 0;
        for i in 0..u32::from((*dacl).AceCount) {
            let mut ace: *mut c_void = std::ptr::null_mut();
            if GetAce(dacl, i, &mut ace) == 0 {
                continue;
            }
            let entry = ace.cast::<ACCESS_ALLOWED_ACE>();
            let header = (*entry).Header;
            let explicit = u32::from(header.AceFlags) & INHERITED_ACE == 0;
            let ours = header.AceType <= 1 && is_omnix_sid((&raw mut (*entry).SidStart).cast());
            if ours && explicit {
                removed += 1;
                continue;
            }
            if explicit {
                AddAce(
                    new_acl,
                    ACL_REVISION,
                    u32::MAX,
                    ace,
                    u32::from(header.AceSize),
                );
            }
        }
        LocalFree(sd);
        if removed == 0 {
            return Ok(0);
        }
        let protection = if control & SE_DACL_PROTECTED != 0 {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
        let rc = SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | protection,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            new_acl,
            std::ptr::null(),
        );
        if rc != 0 {
            return Err(std::io::Error::from_raw_os_error(rc as i32));
        }
        Ok(removed)
    }
}

/// `omnix sandbox clean`: takes back every grant and deny
/// the sandbox left on `folder` and on its protected folders, and the
/// copies inherited under them. Returns how many entries it removed.
pub fn remove_grants(folder: &Path) -> std::io::Result<usize> {
    let mut removed = strip_omnix_aces(folder)?;
    for name in super::PROTECTED {
        removed += strip_omnix_aces(&folder.join(name))?;
    }
    Ok(removed)
}

/// A command started under a restricted token: its process handle and id.
pub struct RawChild {
    process: OwnedHandle,
    pid: u32,
    status: Option<ExitStatus>,
}

impl RawChild {
    pub fn id(&self) -> u32 {
        self.pid
    }

    pub fn handle(&self) -> HANDLE {
        self.process.as_raw_handle()
    }

    fn exit_code(&self) -> std::io::Result<ExitStatus> {
        use std::os::windows::process::ExitStatusExt;
        let mut code = 0u32;
        // SAFETY: a live process handle.
        if unsafe { GetExitCodeProcess(self.handle(), &mut code) } == 0 {
            return Err(last_error());
        }
        Ok(ExitStatus::from_raw(code))
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        if let Some(s) = self.status {
            return Ok(Some(s));
        }
        // SAFETY: a live process handle.
        if unsafe { WaitForSingleObject(self.handle(), 0) } != WAIT_OBJECT_0 {
            return Ok(None);
        }
        let s = self.exit_code()?;
        self.status = Some(s);
        Ok(Some(s))
    }

    pub fn wait(&mut self) -> std::io::Result<ExitStatus> {
        if let Some(s) = self.status {
            return Ok(s);
        }
        // SAFETY: a live process handle.
        unsafe {
            WaitForSingleObject(self.handle(), INFINITE);
        }
        let s = self.exit_code()?;
        self.status = Some(s);
        Ok(s)
    }

    pub fn kill(&mut self) -> std::io::Result<()> {
        // SAFETY: a live process handle; one already gone fails harmlessly.
        unsafe {
            TerminateProcess(self.handle(), 1);
        }
        Ok(())
    }
}

/// A started, still suspended command: its child, its primary thread to
/// resume once it is in its job, and the read ends of its two pipes.
pub struct Started {
    pub child: RawChild,
    pub thread: OwnedHandle,
    pub stdout: File,
    pub stderr: File,
}

/// An inheritable pipe: its read end made not inheritable again, kept
/// here; the write end handed to the child.
fn pipe() -> std::io::Result<(OwnedHandle, OwnedHandle)> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };
    let (mut read, mut write): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: both handles are owned from here.
    unsafe {
        if CreatePipe(&mut read, &mut write, &sa, 0) == 0 {
            return Err(last_error());
        }
        let (read, write) = (
            OwnedHandle::from_raw_handle(read),
            OwnedHandle::from_raw_handle(write),
        );
        SetHandleInformation(read.as_raw_handle(), HANDLE_FLAG_INHERIT, 0);
        Ok((read, write))
    }
}

/// Appends `arg` to a command line the way the C runtime splits it back
/// (Rust's own rules): quoted when empty or holding a space or tab, a
/// quote escaped, backslashes doubled before a quote.
pub fn push_arg(line: &mut Vec<u16>, arg: &OsStr, force: bool) {
    let units: Vec<u16> = arg.encode_wide().collect();
    let quote = force
        || units.is_empty()
        || units
            .iter()
            .any(|&c| c == u16::from(b' ') || c == u16::from(b'\t'));
    if !line.is_empty() {
        line.push(u16::from(b' '));
    }
    if quote {
        line.push(u16::from(b'"'));
    }
    let mut backslashes = 0usize;
    for c in units {
        if c == u16::from(b'\\') {
            backslashes += 1;
        } else {
            if c == u16::from(b'"') {
                line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes + 1));
            }
            backslashes = 0;
        }
        line.push(c);
    }
    if quote {
        line.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes));
        line.push(u16::from(b'"'));
    }
}

/// The environment block `cmd` would give its child: this process's own
/// with its overrides and removals applied, sorted by name in any case.
fn env_block(cmd: &Command) -> Vec<u16> {
    let mut vars: std::collections::BTreeMap<OsString, (OsString, OsString)> = std::env::vars_os()
        .map(|(k, v)| (k.to_ascii_uppercase(), (k, v)))
        .collect();
    for (k, v) in cmd.get_envs() {
        match v {
            Some(v) => {
                vars.insert(k.to_ascii_uppercase(), (k.to_os_string(), v.to_os_string()));
            }
            None => {
                vars.remove(&k.to_ascii_uppercase());
            }
        }
    }
    let mut block = Vec::new();
    for (k, v) in vars.values() {
        block.extend(k.encode_wide());
        block.push(u16::from(b'='));
        block.extend(v.encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

/// Starts `cmd` suspended under `spawn`'s token, its stdin `NUL` and its
/// stdout and stderr two pipes, the only handles it inherits.
pub fn start(cmd: &Command, spawn: &Spawn) -> std::io::Result<Started> {
    let (out_r, out_w) = pipe()?;
    let (err_r, err_w) = pipe()?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };
    let nul = wide(OsStr::new("NUL"));
    // SAFETY: a NUL terminated name; the handle is owned from here.
    let stdin = unsafe {
        let h = CreateFileW(
            nul.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &sa,
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if h == INVALID_HANDLE_VALUE {
            return Err(last_error());
        }
        OwnedHandle::from_raw_handle(h)
    };
    let program = PathBuf::from(cmd.get_program());
    let mut line = Vec::new();
    push_arg(&mut line, program.as_os_str(), true);
    for arg in cmd.get_args() {
        push_arg(&mut line, arg, false);
    }
    line.push(0);
    let app = wide(program.as_os_str());
    let mut env = env_block(cmd);
    let cwd = cmd.get_current_dir().map(|d| wide(d.as_os_str()));
    let handles: [HANDLE; 3] = [
        stdin.as_raw_handle(),
        out_w.as_raw_handle(),
        err_w.as_raw_handle(),
    ];
    // SAFETY: the attribute list is sized by the first call, initialised,
    // used for the one CreateProcessAsUserW and deleted; every buffer
    // handed over lives across the call; the returned handles are owned.
    unsafe {
        let mut size = 0usize;
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size);
        let mut list = vec![0u64; size.div_ceil(8)];
        let attrs = list.as_mut_ptr().cast::<c_void>();
        if InitializeProcThreadAttributeList(attrs, 1, 0, &mut size) == 0 {
            return Err(last_error());
        }
        let updated = UpdateProcThreadAttribute(
            attrs,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr().cast(),
            size_of_val(&handles),
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        if updated == 0 {
            let e = last_error();
            DeleteProcThreadAttributeList(attrs);
            return Err(e);
        }
        let mut si: STARTUPINFOEXW = std::mem::zeroed();
        si.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>()).unwrap_or(0);
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = handles[0];
        si.StartupInfo.hStdOutput = handles[1];
        si.StartupInfo.hStdError = handles[2];
        si.lpAttributeList = attrs;
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let ok = CreateProcessAsUserW(
            spawn.token.as_raw_handle(),
            app.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT
                | CREATE_NO_WINDOW
                | EXTENDED_STARTUPINFO_PRESENT,
            env.as_mut_ptr().cast(),
            cwd.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            &si.StartupInfo,
            &mut pi,
        );
        let e = last_error();
        DeleteProcThreadAttributeList(attrs);
        if ok == 0 {
            return Err(e);
        }
        // The child's ends close here, so a read ends when the child's
        // tree has closed its own.
        drop((stdin, out_w, err_w));
        Ok(Started {
            child: RawChild {
                process: OwnedHandle::from_raw_handle(pi.hProcess),
                pid: pi.dwProcessId,
                status: None,
            },
            thread: OwnedHandle::from_raw_handle(pi.hThread),
            stdout: File::from(out_r),
            stderr: File::from(err_r),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process::Captured;

    fn policy(mode: Mode, root: &Path, home: &Path) -> Policy {
        Policy {
            mode,
            root: root.to_path_buf(),
            temp: home.join("runs").join("s1").join("tmp"),
            deny_read: Vec::new(),
            hidden: Vec::new(),
            omnix_home: Some(home.to_path_buf()),
        }
    }

    /// Runs `cmd /c <script>` under `policy` the way `run_command` does and
    /// returns its exit code and output.
    fn run(policy: &Policy, script: &str) -> (Option<i32>, String) {
        let argv = ["cmd".to_string(), "/c".into(), script.into()];
        let (mut cmd, confined) = super::super::command(policy, &argv).expect("a command");
        cmd.current_dir(&policy.root);
        let mut cap = Captured::spawn_confined(&mut cmd, 4096, false, confined).expect("started");
        let status = cap.child.wait().unwrap();
        cap.finish();
        let [out, err] = cap.render(4096);
        (status.code(), format!("{out}{err}"))
    }

    #[test]
    fn a_folder_sid_is_stable_and_under_the_marker() {
        let a = folder_sid(Path::new("C:\\Work\\Repo"));
        assert_eq!(a, folder_sid(Path::new("c:\\work\\repo")));
        assert!(a.starts_with("S-1-9-79-77-78-88-"));
        assert_ne!(a, folder_sid(Path::new("C:\\Work\\Other")));
        assert!(Sid::parse(&a).is_ok());
    }

    #[test]
    fn arguments_are_quoted_as_the_c_runtime_splits_them() {
        let mut line = Vec::new();
        for (arg, force) in [
            ("C:\\a b\\x.exe", true),
            ("plain", false),
            ("two words", false),
            ("", false),
            ("say \"hi\"", false),
            ("trail\\", false),
            ("sp ace\\", false),
        ] {
            push_arg(&mut line, OsStr::new(arg), force);
        }
        assert_eq!(
            String::from_utf16(&line).unwrap(),
            "\"C:\\a b\\x.exe\" plain \"two words\" \"\" \"say \\\"hi\\\"\" trail\\ \"sp ace\\\\\""
        );
    }

    #[test]
    fn a_profile_with_deny_read_is_unavailable_and_any_other_partial() {
        let mut p = policy(Mode::WorkspaceWrite, Path::new("C:\\w"), Path::new("C:\\h"));
        assert_eq!(status(&p).enforcement, Enforcement::Partial);
        assert!(status(&p).reason.unwrap().contains("deletes"));
        p.deny_read.push(PathBuf::from("C:\\w\\.env"));
        assert_eq!(status(&p).enforcement, Enforcement::Unavailable);
    }

    #[test]
    fn a_batch_program_is_refused_and_a_missing_one_is_not_found() {
        let tree = tempfile::tempdir().unwrap();
        let p = policy(Mode::WorkspaceWrite, tree.path(), tree.path());
        assert!(matches!(
            super::super::command(&p, &["omnix-no-such-program-42".into()]),
            Err(Refusal::NotFound)
        ));
        std::fs::write(tree.path().join("job.cmd"), "@echo hi").unwrap();
        let path = tree.path().join("job.cmd").display().to_string();
        match super::super::command(&p, &[path]) {
            Err(Refusal::Refused(why)) => assert!(why.contains("cmd")),
            other => panic!("{:?}", other.map(|_| ())),
        }
    }

    /// The token runs an ordinary command, its output, `NUL` and an
    /// interpreter. Without the logon SID and Everyone among its
    /// restricting SIDs `curl.exe` and `python.exe` fail to start
    /// (0xC0000142, a DLL's initialisation refused), so both stay, and
    /// `PARTIAL_REASON` says what that leaves open.
    #[test]
    fn a_plain_command_and_an_interpreter_run_under_the_token() {
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let p = policy(Mode::WorkspaceWrite, root.path(), home.path());
        let (code, out) = run(&p, "echo plain");
        assert_eq!((code, out.trim()), (Some(0), "plain"));
        let (code, out) = run(&p, "echo gone> nul");
        assert_eq!(code, Some(0), "{out}");
        let argv = ["python".to_string(), "-c".into(), "print(6 * 7)".into()];
        match super::super::command(&p, &argv) {
            Ok((mut cmd, confined)) => {
                cmd.current_dir(root.path());
                let mut cap = Captured::spawn_confined(&mut cmd, 4096, false, confined).unwrap();
                let status = cap.child.wait().unwrap();
                cap.finish();
                let [out, err] = cap.render(4096);
                assert_eq!((status.code(), out.trim()), (Some(0), "42"), "{err}");
            }
            Err(Refusal::NotFound) => eprintln!("skipped: no python on PATH"),
            Err(other) => panic!("{other:?}"),
        }
    }

    /// The acceptance run: inside the workspace a write succeeds, in the
    /// user's home and in `.git` it fails, and a protected folder keeps
    /// its deny across runs.
    #[test]
    fn a_confined_command_writes_the_workspace_but_not_home_or_dot_git() {
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::create_dir(root.path().join(".git")).unwrap();
        let p = policy(Mode::WorkspaceWrite, root.path(), home.path());
        let (code, out) = run(&p, "echo inside> made.txt");
        assert_eq!(code, Some(0), "{out}");
        assert!(root.path().join("made.txt").is_file());

        let user_home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap();
        let probe = user_home.join(format!("omnix-sandbox-probe-{}.txt", std::process::id()));
        let (code, out) = run(&p, &format!("echo escaped> {}", probe.display()));
        let escaped = probe.exists();
        let _ = std::fs::remove_file(&probe);
        assert!(!escaped, "a confined command wrote the user's home");
        assert_ne!(code, Some(0));
        assert!(out.contains("Access is denied"), "{out}");

        let (code, out) = run(&p, "echo hooked> .git\\hook.txt");
        assert_ne!(code, Some(0), "{out}");
        assert!(out.contains("Access is denied"), "{out}");
        assert!(!root.path().join(".git").join("hook.txt").exists());
        assert!(root.path().join(".claude").is_dir(), "made when missing");
        let (code, _) = run(&p, "echo x> .claude\\settings.json");
        assert_ne!(code, Some(0));

        let (code, out) = run(&p, "echo tmp> %TEMP%\\t.txt");
        assert_eq!(code, Some(0), "{out}");
        assert!(p.temp.join("t.txt").is_file());
    }

    /// A missing `.git`, `.omnix` or `.aws` is made and denied before the
    /// command runs, so it cannot make one and write into it.
    #[test]
    fn a_missing_protected_folder_cannot_be_made_and_written() {
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let p = policy(Mode::WorkspaceWrite, root.path(), home.path());
        for name in [".git", ".omnix", ".aws"] {
            let (code, out) = run(&p, &format!("mkdir {name} & echo x> {name}\\planted.txt"));
            assert_ne!(code, Some(0), "{name}: {out}");
            assert!(out.contains("Access is denied"), "{name}: {out}");
            assert!(
                !root.path().join(name).join("planted.txt").exists(),
                "{name}"
            );
        }
    }

    /// `omnix sandbox clean` takes back the grant on the folder, the
    /// denies on its protected folders and every inherited copy.
    #[test]
    fn cleaning_removes_every_grant_and_deny_the_sandbox_left() {
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::create_dir(root.path().join("src")).unwrap();
        let p = policy(Mode::WorkspaceWrite, root.path(), home.path());
        let (code, out) = run(&p, "echo x> src\\made.txt");
        assert_eq!(code, Some(0), "{out}");
        let made = root.path().join("src").join("made.txt");
        assert!(omnix_aces(root.path()).unwrap() > 0);
        assert!(omnix_aces(&root.path().join(".git")).unwrap() > 0);
        assert!(omnix_aces(&made).unwrap() > 0, "inherited");
        assert!(remove_grants(root.path()).unwrap() >= 2);
        for path in [
            root.path().to_path_buf(),
            root.path().join(".git"),
            root.path().join("src"),
            made,
        ] {
            assert_eq!(omnix_aces(&path).unwrap(), 0, "{}", path.display());
        }
        assert_eq!(
            remove_grants(root.path()).unwrap(),
            0,
            "a second clean finds none"
        );
    }

    #[test]
    fn read_only_writes_only_the_temp_folder() {
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let p = policy(Mode::ReadOnly, root.path(), home.path());
        let (code, _) = run(&p, "echo x> in-root.txt");
        assert_ne!(code, Some(0));
        assert!(!root.path().join("in-root.txt").exists());
        let (code, out) = run(&p, "echo tmp> %TMP%\\t.txt");
        assert_eq!(code, Some(0), "{out}");
    }

    #[test]
    fn a_confined_tree_is_found_by_its_job_and_its_token() {
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let p = policy(Mode::WorkspaceWrite, root.path(), home.path());
        let argv = [
            "cmd".to_string(),
            "/c".into(),
            "ping -n 3 127.0.0.1 > nul".into(),
        ];
        let (mut cmd, confined) = super::super::command(&p, &argv).unwrap();
        cmd.current_dir(root.path());
        let mut cap = Captured::spawn_confined(&mut cmd, 4096, false, confined).unwrap();
        let pid = cap.child.id();
        assert!(crate::process::in_confined_job(pid));
        assert!(carries_marker(pid));
        assert!(!carries_marker(std::process::id()));
        assert!(!crate::process::in_confined_job(std::process::id()));
        cap.tree.kill();
        let _ = cap.child.wait();
        cap.finish();
    }

    /// The server's 403: a connection a confined command opens is told
    /// apart from this process's own.
    #[test]
    fn a_connection_from_a_confined_command_is_recognised() {
        let (root, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = listener.local_addr().unwrap();
        let p = policy(Mode::WorkspaceWrite, root.path(), home.path());
        let argv = [
            "curl.exe".to_string(),
            "-s".into(),
            "-m".into(),
            "5".into(),
            format!("http://{server}/"),
        ];
        let (mut cmd, confined) = super::super::command(&p, &argv).expect("curl.exe");
        cmd.current_dir(root.path());
        let mut cap = Captured::spawn_confined(&mut cmd, 4096, false, confined).unwrap();
        let (stream, client) = listener.accept().unwrap();
        assert_eq!(
            confined_peer(server, client),
            Ok(true),
            "a confined client is seen"
        );
        drop(stream);
        let _ = cap.child.wait();
        cap.finish();
        let own = std::net::TcpStream::connect(server).unwrap();
        let (_s, mine) = listener.accept().unwrap();
        assert_eq!(mine, own.local_addr().unwrap());
        assert_eq!(
            confined_peer(server, mine),
            Ok(false),
            "this process is not"
        );
    }

    #[test]
    fn the_peer_of_a_loopback_connection_is_found() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = listener.local_addr().unwrap();
        let client = std::net::TcpStream::connect(server).unwrap();
        let (_accepted, peer) = listener.accept().unwrap();
        assert_eq!(peer, client.local_addr().unwrap());
        assert_eq!(tcp_owner(server, peer), Some(std::process::id()));
        assert_eq!(confined_peer(server, peer), Ok(false));
        // A connection no process owns is an error, which the server refuses.
        let stranger: std::net::SocketAddr = "127.0.0.1:1".parse().unwrap();
        assert!(confined_peer(server, stranger).is_err());
    }
}
