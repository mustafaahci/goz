//! What gozd's index options need of Windows: whether the client of a pipe
//! is an elevated administrator (only one may change them), a file
//! everyone may read and only administrators and SYSTEM may write (where
//! gozd keeps them), and files only those two may read (what gozd saves of
//! an index).

use core::ffi::c_void;
use core::ptr;
use std::os::windows::io::{AsRawHandle, BorrowedHandle};
use std::path::Path;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, DACL_SECURITY_INFORMATION, DuplicateToken, EqualSid,
    GetTokenInformation, IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSID, RevertToSelf,
    SECURITY_ATTRIBUTES, SecurityIdentification, TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_QUERY,
    TOKEN_USER, TokenElevation, TokenUser, WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid,
    WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, DeleteFileW,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_WRITE_THROUGH,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FlushFileBuffers,
    GetFileInformationByHandle, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    OPEN_EXISTING, READ_CONTROL, WriteFile,
};
use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken,
};

use crate::error::{WinError, last_error};
use crate::util::to_wide_nul;

/// Maximum size of a SID, in bytes (`SECURITY_MAX_SID_SIZE`).
const MAX_SID_SIZE: usize = 68;

/// A handle closed on drop.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the handle was opened by this module and is owned here;
            // closed exactly once.
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// Whether the client of `pipe` connected with an elevated administrator's
/// token: elevated (`TokenElevation`) and holding the enabled
/// BUILTIN\Administrators group, as an elevated administrator or SYSTEM
/// does. The token is the one the connection carries, which the server
/// reads by impersonating the client for as long as it takes to open it;
/// not the client process's, whose ID can be freed while the connection
/// stays open and given to an elevated process. Call it after a request
/// has been read from the pipe (Windows lets no server impersonate before).
/// Fails closed: an anonymous connection, or any failure, is an error,
/// which callers treat as "not an administrator".
pub fn pipe_client_is_elevated_admin(pipe: BorrowedHandle<'_>) -> Result<bool, WinError> {
    let token = pipe_client_token(pipe)?;
    token_is_elevated_admin(token.0)
}

/// The token the connection at the other end of `pipe` carries, opened for
/// query and duplication. This thread impersonates the client only while
/// it opens the token.
fn pipe_client_token(pipe: BorrowedHandle<'_>) -> Result<Owned, WinError> {
    // SAFETY: `pipe` is a live, borrowed server end.
    if unsafe { ImpersonateNamedPipeClient(pipe.as_raw_handle()) } == 0 {
        return Err(last_error("ImpersonateNamedPipeClient"));
    }
    let revert = Revert;
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: GetCurrentThread returns a pseudo-handle that needs no close;
    // `token` is a live out param. OpenAsSelf: the token is opened with the
    // process's own rights, not the client's.
    let ok = unsafe {
        OpenThreadToken(
            GetCurrentThread(),
            TOKEN_QUERY | TOKEN_DUPLICATE,
            1,
            &mut token,
        )
    };
    // Read before RevertToSelf can change the last error.
    let failed = (ok == 0).then(|| last_error("OpenThreadToken"));
    drop(revert);
    match failed {
        Some(e) => Err(e),
        None => Ok(Owned(token)),
    }
}

/// Ends this thread's impersonation of a pipe client when dropped. A thread
/// that could not stop impersonating would go on serving other clients as
/// that one, so a failure to revert ends the process.
struct Revert;

impl Drop for Revert {
    fn drop(&mut self) {
        // SAFETY: plain FFI on this thread's own token.
        if unsafe { RevertToSelf() } == 0 {
            std::process::abort();
        }
    }
}

/// [`pipe_client_is_elevated_admin`] for the current process, the same test
/// of its own token.
pub fn current_process_is_elevated_admin() -> Result<bool, WinError> {
    let token = own_token()?;
    token_is_elevated_admin(token.0)
}

/// The current process's token, opened for query and duplication.
fn own_token() -> Result<Owned, WinError> {
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no close.
    let me = unsafe { GetCurrentProcess() };
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: `me` is a live process handle; `token` is a live out param.
    if unsafe { OpenProcessToken(me, TOKEN_QUERY | TOKEN_DUPLICATE, &mut token) } == 0 {
        return Err(last_error("OpenProcessToken"));
    }
    Ok(Owned(token))
}

/// Whether `token` (opened for query and duplication) is elevated and holds
/// the enabled BUILTIN\Administrators group.
fn token_is_elevated_admin(token: HANDLE) -> Result<bool, WinError> {
    let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    // SAFETY: `token` is live; `elevation` is a correctly sized out struct.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            ptr::from_mut(&mut elevation).cast::<c_void>(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    if ok == 0 {
        return Err(last_error("GetTokenInformation(TokenElevation)"));
    }
    if elevation.TokenIsElevated == 0 {
        return Ok(false);
    }
    token_in_group(token, WinBuiltinAdministratorsSid)
}

/// Whether `token` (opened for query and duplication) holds the well-known
/// group `group` enabled: a group the token holds deny-only does not count.
fn token_in_group(token: HANDLE, group: WELL_KNOWN_SID_TYPE) -> Result<bool, WinError> {
    // CheckTokenMembership takes an impersonation token.
    let mut imp: HANDLE = ptr::null_mut();
    // SAFETY: `token` is live and opened with TOKEN_DUPLICATE; `imp` is a
    // live out param.
    if unsafe { DuplicateToken(token, SecurityIdentification, &mut imp) } == 0 {
        return Err(last_error("DuplicateToken"));
    }
    let imp = Owned(imp);
    let mut sid = [0u8; MAX_SID_SIZE];
    let mut sid_len = MAX_SID_SIZE as u32;
    // SAFETY: `sid` is a MAX_SID_SIZE buffer and `sid_len` its capacity; the
    // BUILTIN groups need no domain SID.
    if unsafe {
        CreateWellKnownSid(
            group,
            ptr::null_mut(),
            sid.as_mut_ptr().cast(),
            &mut sid_len,
        )
    } == 0
    {
        return Err(last_error("CreateWellKnownSid"));
    }
    let mut member = 0;
    // SAFETY: `imp` is a live impersonation token and `sid` a valid SID.
    if unsafe { CheckTokenMembership(imp.0, sid.as_mut_ptr().cast(), &mut member) } == 0 {
        return Err(last_error("CheckTokenMembership"));
    }
    Ok(member != 0)
}

/// The DACL of a file everyone may read and only administrators and SYSTEM
/// may change: protected, so nothing inherited widens it.
const ADMIN_WRITE_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;WD)";

/// The DACL of a file, or a folder with all it holds, that only
/// administrators and SYSTEM may read. Its owner may too: that is one of them,
/// or whoever runs gozd by hand.
const PRIVATE_FILE_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;OW)";
const PRIVATE_FOLDER_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;OW)";

/// A security descriptor made from its text, freed on drop.
struct Descriptor(*mut c_void);

impl Descriptor {
    fn new(sddl: &str) -> Result<Self, WinError> {
        let sddl = to_wide_nul(sddl);
        let mut descriptor: *mut c_void = ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; on success `descriptor` is a
        // LocalAlloc'd self-relative descriptor, freed on drop.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(last_error(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW",
            ));
        }
        Ok(Self(descriptor))
    }

    /// Valid while `self` lives.
    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: LocalAlloc'd by Windows for this value; freed exactly once.
        unsafe { LocalFree(self.0) };
    }
}

/// Writes `bytes` to `path` as a file everyone may read and only
/// administrators and SYSTEM may write, as [`NewFile`] does.
pub fn write_admin_only(path: &Path, bytes: &[u8]) -> Result<(), WinError> {
    let mut file = NewFile::create(path, ADMIN_WRITE_SDDL)?;
    file.write(bytes)?;
    file.commit()
}

/// A file being written beside the one it is to replace. A reader sees the
/// old file or the whole new one, never part of it; dropped before
/// [`Self::commit`], the new one is deleted and the old one stays.
pub struct NewFile {
    file: Option<Owned>,
    tmp: Vec<u16>,
    path: Vec<u16>,
}

// SAFETY: the handle it owns has no thread affinity.
unsafe impl Send for NewFile {}

impl NewFile {
    /// A file only administrators and SYSTEM may read.
    pub fn private(path: &Path) -> Result<Self, WinError> {
        Self::create(path, PRIVATE_FILE_SDDL)
    }

    fn create(path: &Path, sddl: &str) -> Result<Self, WinError> {
        let tmp = to_wide_nul(&path.with_extension("new").to_string_lossy());
        let descriptor = Descriptor::new(sddl)?;
        let attributes = descriptor.attributes();
        // A file left by an interrupted write would keep its own DACL under
        // CREATE_ALWAYS; this one is made anew with the DACL above.
        // SAFETY: `tmp` is NUL-terminated.
        unsafe { DeleteFileW(tmp.as_ptr()) };
        // SAFETY: `tmp` is NUL-terminated and `attributes` points at the
        // live descriptor for the call.
        let file = unsafe {
            CreateFileW(
                tmp.as_ptr(),
                GENERIC_WRITE,
                0,
                &attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_WRITE_THROUGH,
                ptr::null_mut(),
            )
        };
        if file == INVALID_HANDLE_VALUE {
            return Err(last_error("CreateFileW (new file)"));
        }
        Ok(Self {
            file: Some(Owned(file)),
            tmp,
            path: to_wide_nul(&path.to_string_lossy()),
        })
    }

    /// Adds `bytes`, less than 4 GiB of them, to the file. They are on the
    /// disk when this returns, so [`Self::commit`] has little left to wait for.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), WinError> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        let mut written = 0u32;
        // SAFETY: `file` is a live handle opened for writing; `bytes` is
        // readable for its length.
        let ok = unsafe {
            WriteFile(
                file.0,
                bytes.as_ptr(),
                bytes.len() as u32,
                &mut written,
                ptr::null_mut(),
            )
        };
        if ok == 0 || written as usize != bytes.len() {
            return Err(last_error("WriteFile (new file)"));
        }
        Ok(())
    }

    /// Puts it in place of the old one, once it is on the disk.
    pub fn commit(mut self) -> Result<(), WinError> {
        if let Some(file) = &self.file {
            // SAFETY: `file` is live.
            if unsafe { FlushFileBuffers(file.0) } == 0 {
                return Err(last_error("FlushFileBuffers (new file)"));
            }
        }
        // Open it could not be moved.
        self.file = None;
        // SAFETY: both paths are NUL-terminated.
        if unsafe {
            MoveFileExW(
                self.tmp.as_ptr(),
                self.path.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(last_error("MoveFileExW (new file)"));
        }
        self.tmp.clear();
        Ok(())
    }
}

impl Drop for NewFile {
    fn drop(&mut self) {
        self.file = None;
        if !self.tmp.is_empty() {
            // SAFETY: `tmp` is NUL-terminated; empty once moved away.
            unsafe { DeleteFileW(self.tmp.as_ptr()) };
        }
    }
}

/// Makes sure `path` is a folder only administrators and SYSTEM may read or
/// put anything in, creating it when there is none. An error when something
/// else is there: a link, or a folder with other rights or another owner,
/// which may have been put there to be written through or read from.
pub fn private_folder(path: &Path) -> Result<(), WinError> {
    let wide = to_wide_nul(&path.to_string_lossy());
    let descriptor = Descriptor::new(PRIVATE_FOLDER_SDDL)?;
    // SAFETY: `wide` is NUL-terminated and the attributes point at the live
    // descriptor for the call.
    if unsafe { CreateDirectoryW(wide.as_ptr(), &descriptor.attributes()) } == 0 {
        let e = last_error("CreateDirectoryW (private)");
        if e.code != ERROR_ALREADY_EXISTS {
            return Err(e);
        }
    }
    let refused = |context| WinError {
        code: ERROR_ACCESS_DENIED,
        context,
    };
    // The link itself, were it one.
    // SAFETY: `wide` is NUL-terminated; optional pointers null.
    let folder = unsafe {
        CreateFileW(
            wide.as_ptr(),
            READ_CONTROL | FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if folder == INVALID_HANDLE_VALUE {
        return Err(last_error("CreateFileW (private folder)"));
    }
    let folder = Owned(folder);
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `folder` is live and `info` a live out param.
    if unsafe { GetFileInformationByHandle(folder.0, &mut info) } == 0 {
        return Err(last_error("GetFileInformationByHandle (private folder)"));
    }
    let kind = info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT);
    if kind != FILE_ATTRIBUTE_DIRECTORY {
        return Err(refused("the private folder is none, or a link"));
    }
    let (mut owner, mut sd): (PSID, *mut c_void) = (ptr::null_mut(), ptr::null_mut());
    // SAFETY: `folder` is live with READ_CONTROL; `owner` points into `sd`,
    // which is LocalAlloc'd and freed by `Descriptor`.
    let rc = unsafe {
        GetSecurityInfo(
            folder.0,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut sd,
        )
    };
    if rc != 0 {
        return Err(WinError {
            code: rc,
            context: "GetSecurityInfo (private folder)",
        });
    }
    let sd = Descriptor(sd);
    if sddl_of(&sd)? != PRIVATE_FOLDER_SDDL {
        return Err(refused("others may read the private folder"));
    }
    if !is_trusted_owner(owner)? {
        return Err(refused("the private folder is somebody else's"));
    }
    Ok(())
}

/// The DACL of `sd` as text.
fn sddl_of(sd: &Descriptor) -> Result<String, WinError> {
    let (mut text, mut len): (*mut u16, u32) = (ptr::null_mut(), 0);
    // SAFETY: `sd` holds a live descriptor; `text` is LocalAlloc'd.
    if unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd.0,
            1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            &mut len,
        )
    } == 0
    {
        return Err(last_error(
            "ConvertSecurityDescriptorToStringSecurityDescriptorW",
        ));
    }
    // SAFETY: `text` has `len` wide chars, its NUL among them, and is freed
    // exactly once.
    unsafe {
        let units = core::slice::from_raw_parts(text, len as usize);
        let sddl = crate::util::from_wide_nul(units);
        LocalFree(text.cast());
        Ok(sddl)
    }
}

/// Whether `owner` is SYSTEM, the administrators, or who this process runs as.
fn is_trusted_owner(owner: PSID) -> Result<bool, WinError> {
    for group in [WinLocalSystemSid, WinBuiltinAdministratorsSid] {
        // SAFETY: `owner` is a valid SID for the caller's descriptor's life.
        if unsafe { IsWellKnownSid(owner, group) } != 0 {
            return Ok(true);
        }
    }
    let token = own_token()?;
    // A TOKEN_USER and the SID it points at, aligned for the former.
    let mut user = [0u64; (size_of::<TOKEN_USER>() + MAX_SID_SIZE).div_ceil(8)];
    let mut len = 0;
    // SAFETY: `token` is live and open for query; `user` is writable for the
    // size given and aligned for a TOKEN_USER.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            user.as_mut_ptr().cast(),
            size_of_val(&user) as u32,
            &mut len,
        )
    } == 0
    {
        return Err(last_error("GetTokenInformation(TokenUser)"));
    }
    // SAFETY: the call filled in a TOKEN_USER whose SID lies in `user`.
    Ok(unsafe {
        let user = &*user.as_ptr().cast::<TOKEN_USER>();
        EqualSid(owner, user.User.Sid) != 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elevation::is_elevated;
    use crate::test_support::{Scratch, junction};
    use windows_sys::Win32::Foundation::{ERROR_NO_TOKEN, GENERIC_READ};
    use windows_sys::Win32::Security::Authorization::GetNamedSecurityInfoW;
    use windows_sys::Win32::Security::{
        CreateRestrictedToken, ImpersonateLoggedOnUser, SID_AND_ATTRIBUTES, TOKEN_ASSIGN_PRIMARY,
        TOKEN_IMPERSONATE, WinBuiltinUsersSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_ANONYMOUS, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT,
    };
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    /// Both ends of a pipe after the client sent one byte and the server read
    /// it: the state the daemon is in when it judges a request's sender.
    struct Connected {
        server: Owned,
        _client: Owned,
    }

    impl Connected {
        fn server(&self) -> BorrowedHandle<'_> {
            // SAFETY: `server` stays open for the borrow.
            unsafe { BorrowedHandle::borrow_raw(self.server.0) }
        }
    }

    /// A pipe everyone may open, and a client that opens it with `flags`
    /// from a thread impersonating `as_token` (when given) while it opens
    /// the pipe and writes, so the connection carries that token, not the
    /// process's.
    fn connected(tag: &str, flags: u32, as_token: Option<&Owned>) -> Connected {
        let name = format!(r"\\.\pipe\goz-admin-test-{}-{tag}", std::process::id());
        let wide = to_wide_nul(&name);
        let sddl = to_wide_nul("D:(A;;GA;;;WD)");
        let mut descriptor: *mut c_void = ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; `descriptor` is freed below.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                ptr::null_mut(),
            )
        };
        assert_ne!(ok, 0);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        // SAFETY: `wide` is NUL-terminated; `attributes` points at the live
        // descriptor for the call.
        let server = Owned(unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                &attributes,
            )
        });
        // SAFETY: LocalAlloc'd by the conversion above; freed once.
        unsafe { LocalFree(descriptor) };
        assert_ne!(server.0, INVALID_HANDLE_VALUE);
        let token = as_token.map(|t| t.0 as usize);
        let client = std::thread::spawn(move || {
            if let Some(t) = token {
                // SAFETY: `t` is a live primary token the caller keeps open.
                assert_ne!(unsafe { ImpersonateLoggedOnUser(t as HANDLE) }, 0);
            }
            // SAFETY: `wide` names the pipe made above; optional pointers null.
            let client = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    flags,
                    ptr::null_mut(),
                )
            };
            assert_ne!(client, INVALID_HANDLE_VALUE);
            let mut written = 0u32;
            // SAFETY: `client` is the live pipe end just opened.
            let ok = unsafe { WriteFile(client, b"x".as_ptr(), 1, &mut written, ptr::null_mut()) };
            assert_ne!(ok, 0);
            if token.is_some() {
                // SAFETY: plain FFI on this thread's own token.
                assert_ne!(unsafe { RevertToSelf() }, 0);
            }
            client as usize
        })
        .join()
        .expect("client thread");
        let client = Owned(client as HANDLE);
        let mut byte = [0u8; 1];
        let mut read = 0u32;
        // SAFETY: `server` is live; `byte` is writable for one byte.
        let ok = unsafe { ReadFile(server.0, byte.as_mut_ptr(), 1, &mut read, ptr::null_mut()) };
        assert!(ok != 0 && read == 1);
        Connected {
            server,
            _client: client,
        }
    }

    /// This process's token with `groups` made deny-only.
    fn restricted_token(groups: &[WELL_KNOWN_SID_TYPE]) -> Owned {
        let mut process: HANDLE = ptr::null_mut();
        // SAFETY: the pseudo-handle needs no close; `process` is a live out
        // param.
        let ok = unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_IMPERSONATE | TOKEN_ASSIGN_PRIMARY,
                &mut process,
            )
        };
        assert_ne!(ok, 0);
        let process = Owned(process);
        let mut sids = vec![[0u8; MAX_SID_SIZE]; groups.len()];
        for (sid, &group) in sids.iter_mut().zip(groups) {
            let mut len = MAX_SID_SIZE as u32;
            // SAFETY: `sid` is a MAX_SID_SIZE buffer and `len` its capacity.
            let ok = unsafe {
                CreateWellKnownSid(group, ptr::null_mut(), sid.as_mut_ptr().cast(), &mut len)
            };
            assert_ne!(ok, 0);
        }
        let disable: Vec<SID_AND_ATTRIBUTES> = sids
            .iter_mut()
            .map(|sid| SID_AND_ATTRIBUTES {
                Sid: sid.as_mut_ptr().cast(),
                Attributes: 0,
            })
            .collect();
        let mut restricted: HANDLE = ptr::null_mut();
        // SAFETY: `process` is live with TOKEN_DUPLICATE; `disable` holds
        // valid SIDs for the call; `restricted` is a live out param.
        let ok = unsafe {
            CreateRestrictedToken(
                process.0,
                0,
                disable.len() as u32,
                disable.as_ptr(),
                0,
                ptr::null(),
                0,
                ptr::null(),
                &mut restricted,
            )
        };
        assert_ne!(ok, 0);
        Owned(restricted)
    }

    /// The verdict on a pipe's client is the verdict on its token: this test
    /// process at both ends, so an unelevated run proves a non-administrator
    /// is refused, and an elevated one that an elevated administrator is
    /// accepted.
    /// Both at the default impersonation level and at identification, the
    /// level `goz --config set` opens the pipe with.
    #[test]
    fn the_pipe_clients_token_decides() {
        let me = current_process_is_elevated_admin().expect("own token");
        for (tag, flags) in [
            ("own", 0),
            (
                "identified",
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            ),
        ] {
            let pipe = connected(tag, flags, None);
            let verdict = pipe_client_is_elevated_admin(pipe.server()).expect("the client's token");
            println!(
                "admin check {tag}: elevated={} verdict={verdict}",
                is_elevated()
            );
            assert_eq!(verdict, me);
            if !is_elevated() {
                assert!(!verdict, "an unelevated client is no administrator");
            }
        }
    }

    /// W9R-1: the token the connection carries decides, not its process's,
    /// whose ID can be freed and reused by an elevated process while the
    /// connection stays open. A client connecting with BUILTIN\Users and
    /// Administrators deny-only is judged by that token, though its process
    /// holds both; and the server thread stops impersonating it.
    #[test]
    fn the_connections_token_decides_not_its_process() {
        let own = own_token().expect("own token");
        assert!(
            token_in_group(own.0, WinBuiltinUsersSid).expect("own groups"),
            r"this process holds BUILTIN\Users"
        );
        let restricted = restricted_token(&[WinBuiltinUsersSid, WinBuiltinAdministratorsSid]);
        for (tag, flags) in [
            ("restricted", 0),
            (
                "restricted-identified",
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            ),
        ] {
            let pipe = connected(tag, flags, Some(&restricted));
            let token = pipe_client_token(pipe.server()).expect("the connection's token");
            assert!(
                !token_in_group(token.0, WinBuiltinUsersSid).expect("its groups"),
                "{tag}: the connection's token, not the process's"
            );
            assert!(
                !pipe_client_is_elevated_admin(pipe.server()).expect("its verdict"),
                "{tag}: Administrators deny-only is no administrator, even when this process is one"
            );
        }
        let mut left: HANDLE = ptr::null_mut();
        // SAFETY: the pseudo-handle needs no close; `left` is a live out param.
        let ok = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut left) };
        let code = last_error("OpenThreadToken").code;
        drop(Owned(left));
        assert!(ok == 0 && code == ERROR_NO_TOKEN, "the thread reverted");
    }

    /// A client that lets the server see no token at all is no administrator:
    /// the check fails closed.
    #[test]
    fn an_anonymous_connection_is_refused() {
        let pipe = connected(
            "anonymous",
            SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
            None,
        );
        let verdict = pipe_client_is_elevated_admin(pipe.server());
        println!("anonymous: {verdict:?}");
        assert!(verdict.is_err(), "{verdict:?}");
    }

    /// The written file holds the bytes, and its DACL is exactly the
    /// protected one: SYSTEM and Administrators full, Everyone read. A
    /// second write replaces the first.
    #[test]
    fn the_config_file_is_admin_write_only() {
        let scratch = Scratch::new("admin-file");
        let path = scratch.0.join("gozd.ini");
        write_admin_only(&path, b"first\n").expect("write");
        write_admin_only(&path, b"index_attributes=1\n").expect("rewrite");
        assert_eq!(std::fs::read(&path).expect("read"), b"index_attributes=1\n");
        assert!(!path.with_extension("new").exists());
        assert_eq!(dacl_of(&path), ADMIN_WRITE_SDDL);
    }

    fn dacl_of(path: &Path) -> String {
        let wide = to_wide_nul(&path.to_string_lossy());
        let mut sd: *mut c_void = ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated; only the descriptor out param is
        // asked for, and `Descriptor` frees it.
        let rc = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut sd,
            )
        };
        assert_eq!(rc, 0);
        sddl_of(&Descriptor(sd)).expect("its text")
    }

    /// A file in a private folder replaces the one before it only when
    /// committed, and a folder that is not private is refused.
    #[test]
    fn a_private_file_is_replaced_whole_or_not_at_all() {
        let scratch = Scratch::new("private-file");
        let folder = scratch.0.join("index");
        private_folder(&folder).expect("made");
        private_folder(&folder).expect("found as it was made");
        assert_eq!(dacl_of(&folder), PRIVATE_FOLDER_SDDL);

        let path = folder.join("volume.gozx");
        let write = |parts: &[&[u8]]| {
            let mut file = NewFile::private(&path).expect("create");
            for part in parts {
                file.write(part).expect("write");
            }
            file
        };
        write(&[b"fi", b"rst"]).commit().expect("commit");
        drop(write(&[b"never done"]));
        assert_eq!(std::fs::read(&path).expect("read"), b"first");
        write(&[b"second"]).commit().expect("commit");
        assert_eq!(std::fs::read(&path).expect("read"), b"second");
        assert_eq!(dacl_of(&path), PRIVATE_FILE_SDDL);
        assert!(!path.with_extension("new").exists());

        let open = scratch.0.join("open");
        std::fs::create_dir(&open).expect("a folder with inherited rights");
        assert!(private_folder(&open).is_err());
        let link = scratch.0.join("link");
        junction(&link, &folder);
        assert!(private_folder(&link).is_err());
        let file = scratch.0.join("file");
        std::fs::write(&file, "").expect("a file");
        assert!(private_folder(&file).is_err());
    }
}
