// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The identity a worker thread takes on for the thread that runs the
//! diagnosis. On Windows a new thread runs as the process, not as the client
//! its creator impersonates, and what diagnose reads there for a login (the
//! logon session and its Kerberos tickets) must be that client's, as the
//! login's own were. mssql-tds's blocking calls carry the caller's identity
//! the same way (`off_runtime_thread`).

/// The caller's identity, captured on its thread to run work as on another.
#[cfg(windows)]
pub(super) struct CallerIdentity(Option<windows::Token>);

#[cfg(windows)]
impl CallerIdentity {
    /// The current thread's identity: its impersonation token, when it
    /// impersonates. A failure to read it is its system error's code, never
    /// the process's identity instead.
    pub(super) fn capture() -> Result<Self, i32> {
        windows::Token::of_current_thread().map(Self)
    }

    /// Runs `work` as this identity on the current thread and reverts before
    /// returning, even if `work` panics; the system error's code when the
    /// thread could not take it on.
    pub(super) fn run<T>(self, work: impl FnOnce() -> T) -> Result<T, i32> {
        let Some(token) = self.0 else {
            return Ok(work());
        };
        let _impersonating = token.impersonate()?;
        Ok(work())
    }
}

#[cfg(not(windows))]
pub(super) struct CallerIdentity;

#[cfg(not(windows))]
impl CallerIdentity {
    pub(super) fn capture() -> Result<Self, i32> {
        Ok(Self)
    }

    pub(super) fn run<T>(self, work: impl FnOnce() -> T) -> Result<T, i32> {
        Ok(work())
    }
}

/// The names the operating system knows the current user by, which an error
/// message can quote: `DOMAIN\user`, `user@DOMAIN` and, when `with_upn`, the
/// user principal name on Windows, the account name elsewhere. Asking the
/// system can wait on a domain controller or a name service, so a caller that
/// has a time limit runs this on its own thread. The user name alone is left
/// out on Windows, where it is an ordinary word of a path or a message, and a
/// message quotes the domain form.
pub(super) fn account_names(with_upn: bool) -> Vec<String> {
    let mut names = platform_account_names(with_upn);
    names.retain(|name| !name.trim().is_empty());
    names
}

/// The names the environment gives (`USERDOMAIN` and `USERNAME` on Windows,
/// `USER` and `LOGNAME` elsewhere), without asking the operating system: what
/// is left when [`account_names`] cannot finish in time.
pub(super) fn environment_account_names() -> Vec<String> {
    let mut names = Vec::new();
    if cfg!(windows) {
        if let (Ok(user), Ok(domain)) = (std::env::var("USERNAME"), std::env::var("USERDOMAIN")) {
            names.push(format!("{domain}\\{user}"));
            names.push(format!("{user}@{domain}"));
        }
    } else {
        names.extend(std::env::var("USER").ok());
        names.extend(std::env::var("LOGNAME").ok());
    }
    names.retain(|name| !name.trim().is_empty());
    names
}

#[cfg(windows)]
fn platform_account_names(with_upn: bool) -> Vec<String> {
    use windows_sys::Win32::Security::Authentication::Identity::{
        EXTENDED_NAME_FORMAT, GetUserNameExW, NameSamCompatible, NameUserPrincipal,
    };

    fn read(format: EXTENDED_NAME_FORMAT) -> Option<String> {
        let mut buffer = [0u16; 512];
        let mut len = buffer.len() as u32;
        // SAFETY: `buffer` has `len` writable units; on success the function
        // stores the name's length in units, without the terminator, in `len`.
        let read = unsafe { GetUserNameExW(format, buffer.as_mut_ptr(), &mut len) };
        if read == 0 {
            return None;
        }
        String::from_utf16(buffer.get(..len as usize)?).ok()
    }

    let mut names = Vec::new();
    let sam = read(NameSamCompatible).or_else(|| {
        let user = std::env::var("USERNAME").ok()?;
        let domain = std::env::var("USERDOMAIN").ok()?;
        Some(format!("{domain}\\{user}"))
    });
    if let Some((domain, user)) = sam.as_deref().and_then(|sam| sam.split_once('\\')) {
        names.push(format!("{user}@{domain}"));
    }
    names.extend(sam);
    if with_upn {
        names.extend(read(NameUserPrincipal));
    }
    names
}

#[cfg(unix)]
fn platform_account_names(_with_upn: bool) -> Vec<String> {
    let mut names = Vec::new();
    // SAFETY: `passwd` is plain data, so zeroed is a valid empty value;
    // `getpwuid_r` fills it from `buffer`, which outlives the borrow of
    // `pw_name` below, and sets `found` to it or to null.
    unsafe {
        let mut entry: libc::passwd = std::mem::zeroed();
        let mut buffer = vec![0 as libc::c_char; 4096];
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        let status = libc::getpwuid_r(
            libc::getuid(),
            &mut entry,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        );
        if status == 0 && !found.is_null() && !entry.pw_name.is_null() {
            names.push(
                std::ffi::CStr::from_ptr(entry.pw_name)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    names.extend(std::env::var("USER").ok());
    names.extend(std::env::var("LOGNAME").ok());
    names
}

#[cfg(not(any(windows, unix)))]
fn platform_account_names(_with_upn: bool) -> Vec<String> {
    Vec::new()
}

#[cfg(windows)]
mod windows {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_NO_TOKEN, HANDLE};
    use windows_sys::Win32::Security::{RevertToSelf, TOKEN_IMPERSONATE, TOKEN_QUERY};
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, OpenThreadToken, SetThreadToken,
    };

    /// An open thread token handle, closed when dropped.
    pub(super) struct Token(HANDLE);

    // SAFETY: a token handle is a kernel object handle, usable from any thread.
    unsafe impl Send for Token {}

    impl Drop for Token {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a handle this owns, opened by `OpenThreadToken`.
            unsafe { CloseHandle(self.0) };
        }
    }

    fn last_error() -> i32 {
        std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or_default()
    }

    impl Token {
        /// The current thread's impersonation token, or `None` when the
        /// thread does not impersonate.
        pub(super) fn of_current_thread() -> Result<Option<Self>, i32> {
            let mut token: HANDLE = std::ptr::null_mut();
            // SAFETY: `GetCurrentThread` returns a pseudo-handle valid on this
            // thread; `token` receives an owned handle on success. Opened as
            // the process: the client impersonated may not open its own token.
            let opened = unsafe {
                OpenThreadToken(
                    GetCurrentThread(),
                    TOKEN_IMPERSONATE | TOKEN_QUERY,
                    1,
                    &mut token,
                )
            };
            if opened != 0 {
                return Ok(Some(Self(token)));
            }
            match last_error() {
                code if code == ERROR_NO_TOKEN as i32 => Ok(None),
                code => Err(code),
            }
        }

        /// Makes the current thread impersonate this token until the returned
        /// guard is dropped.
        pub(super) fn impersonate(&self) -> Result<Reverting, i32> {
            // SAFETY: a null thread pointer means the current thread; `self.0`
            // is an open token handle with TOKEN_IMPERSONATE access.
            if unsafe { SetThreadToken(std::ptr::null(), self.0) } == 0 {
                return Err(last_error());
            }
            Ok(Reverting)
        }
    }

    /// Reverts the current thread to its own identity when dropped, also
    /// while unwinding.
    pub(super) struct Reverting;

    impl Drop for Reverting {
        fn drop(&mut self) {
            // SAFETY: no arguments; ends this thread's impersonation.
            if unsafe { RevertToSelf() } == 0 {
                // A thread left impersonating would run later work as the
                // caller's client; that must never happen.
                std::process::abort();
            }
        }
    }
}

#[cfg(all(test, windows))]
pub(super) mod tests {
    use windows_sys::Win32::Security::{ImpersonateSelf, RevertToSelf, SecurityImpersonation};

    use super::*;

    /// Whether the current thread impersonates.
    pub(in super::super) fn current_thread_impersonates() -> bool {
        windows::Token::of_current_thread().unwrap().is_some()
    }

    /// Makes the current thread impersonate its own process identity until
    /// dropped.
    pub(in super::super) struct Impersonating;

    impl Impersonating {
        pub(in super::super) fn start() -> Self {
            // SAFETY: no pointers; makes this thread impersonate.
            assert_ne!(unsafe { ImpersonateSelf(SecurityImpersonation) }, 0);
            assert!(current_thread_impersonates());
            Self
        }
    }

    impl Drop for Impersonating {
        fn drop(&mut self) {
            // SAFETY: no arguments; ends this thread's impersonation.
            unsafe { RevertToSelf() };
        }
    }

    /// Work runs, on another thread, as the client the caller impersonated
    /// when its identity was captured, and that thread reverts after it; a
    /// caller that does not impersonate runs it as the process.
    #[test]
    fn work_runs_as_the_identity_captured() {
        let caller = {
            let _impersonating = Impersonating::start();
            CallerIdentity::capture().unwrap()
        };
        assert!(!current_thread_impersonates());
        let (during, after) = std::thread::spawn(move || {
            let during = caller.run(current_thread_impersonates).unwrap();
            (during, current_thread_impersonates())
        })
        .join()
        .unwrap();
        assert!(during, "the work did not run as the caller's client");
        assert!(!after, "the thread was left impersonating");

        let caller = CallerIdentity::capture().unwrap();
        let during = std::thread::spawn(move || caller.run(current_thread_impersonates).unwrap())
            .join()
            .unwrap();
        assert!(!during);
    }
}
