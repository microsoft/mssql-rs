// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The SPN looked up in the global catalog of the client's forest through
//! Windows' own LDAP library (`wldap32.dll`, loaded at run time from
//! System32): a bind to a global catalog Windows' domain controller locator
//! finds, as Windows' tools do, with the logon session's own credentials
//! (Negotiate), signed and sealed. The forest is the client's realm's
//! (`netapi32.dll`'s locator, loaded the same way, names it), else this
//! computer's domain's.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::time::Instant;

use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};

use super::spn_lookup::{
    Account, AccountKind, Failure, Lookup, Query, Scope, filter_value, refusal,
};

type Ldap = *mut c_void;
type Message = *mut c_void;

/// `struct l_timeval`.
#[repr(C)]
struct Timeval {
    seconds: i32,
    microseconds: i32,
}

/// `SEC_WINNT_AUTH_IDENTITY_W`: explicit credentials, which only a test
/// binds with.
#[repr(C)]
#[cfg_attr(not(test), allow(dead_code))]
struct AuthIdentity {
    user: *const u16,
    user_length: u32,
    domain: *const u16,
    domain_length: u32,
    password: *const u16,
    password_length: u32,
    flags: u32,
}

// winldap.h
const LDAP_GC_PORT: u32 = 3268;
const LDAP_SCOPE_SUBTREE: u32 = 2;
const LDAP_AUTH_NEGOTIATE: u32 = 0x0486;
const LDAP_OPT_TIMELIMIT: i32 = 0x04;
const LDAP_OPT_REFERRALS: i32 = 0x08;
const LDAP_OPT_PROTOCOL_VERSION: i32 = 0x11;
const LDAP_OPT_SERVER_ERROR: i32 = 0x33;
const LDAP_OPT_SIGN: i32 = 0x95;
const LDAP_OPT_ENCRYPT: i32 = 0x96;
const LDAP_OPT_AREC_EXCLUSIVE: i32 = 0x98;
/// winldap.h's `((void *) 1)`: a flag the option takes in place of a pointer.
const LDAP_OPT_ON: *const c_void = std::ptr::without_provenance(1);
const LDAP_OPT_OFF: *const c_void = null();
const LDAP_SIZELIMIT_EXCEEDED: u32 = 0x04;
const LDAP_NOT_SUPPORTED: u32 = 0x5C;

// dsgetdc.h and winerror.h
const DS_DIRECTORY_SERVICE_REQUIRED: u32 = 0x0000_0010;
const DS_IS_DNS_NAME: u32 = 0x0002_0000;
const DS_RETURN_DNS_NAME: u32 = 0x4000_0000;
const ERROR_MOD_NOT_FOUND: i32 = 126;
const ERROR_NO_SUCH_DOMAIN: i32 = 1355;
const ERROR_TIMEOUT: i32 = 1460;

#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

/// `DOMAIN_CONTROLLER_INFOW`.
#[repr(C)]
struct DomainControllerInfo {
    domain_controller_name: *const u16,
    domain_controller_address: *const u16,
    domain_controller_address_type: u32,
    domain_guid: Guid,
    domain_name: *const u16,
    dns_forest_name: *const u16,
    flags: u32,
    dc_site_name: *const u16,
    client_site_name: *const u16,
}

/// `netapi32.dll`'s domain controller locator: `DsGetDcNameW`, and
/// `NetApiBufferFree` for what it returns.
struct Locator {
    get_dc_name: unsafe extern "system" fn(
        *const u16,
        *const u16,
        *const Guid,
        *const u16,
        u32,
        *mut *mut DomainControllerInfo,
    ) -> u32,
    buffer_free: unsafe extern "system" fn(*const c_void) -> u32,
}

impl Locator {
    fn load() -> Option<Self> {
        let module = system_module("netapi32.dll")?;
        // SAFETY: a loaded module and NUL-terminated names; the exports are
        // netapi32's functions of these signatures.
        unsafe {
            let get_dc_name = GetProcAddress(module, c"DsGetDcNameW".as_ptr().cast())?;
            let buffer_free = GetProcAddress(module, c"NetApiBufferFree".as_ptr().cast())?;
            Some(Self {
                get_dc_name: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn(
                        *const u16,
                        *const u16,
                        *const Guid,
                        *const u16,
                        u32,
                        *mut *mut DomainControllerInfo,
                    ) -> u32,
                >(get_dc_name),
                buffer_free: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn(*const c_void) -> u32,
                >(buffer_free),
            })
        }
    }
}

/// A DLL from System32 only, which stays loaded for the process's life.
fn system_module(name: &str) -> Option<windows_sys::Win32::Foundation::HMODULE> {
    let name = wide(name);
    // SAFETY: a NUL-terminated name.
    let module = unsafe { LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
    (!module.is_null()).then_some(module)
}

/// The attributes read from an account.
const ATTRIBUTES: [&str; 3] = [
    "sAMAccountName",
    "objectClass",
    "msDS-SupportedEncryptionTypes",
];

/// `wldap32.dll`'s functions.
macro_rules! library {
    ($($field:ident: $symbol:literal => fn($($argument:ty),*) -> $result:ty;)*) => {
        struct Library {
            $($field: unsafe extern "C" fn($($argument),*) -> $result,)*
        }

        impl Library {
            fn load() -> Option<Self> {
                let module = system_module("wldap32.dll")?;
                Some(Self {
                    $($field: {
                        // SAFETY: a loaded module and a NUL-terminated name.
                        let address =
                            unsafe { GetProcAddress(module, $symbol.as_ptr().cast()) }?;
                        // SAFETY: the export is wldap32's function of this
                        // signature.
                        unsafe {
                            std::mem::transmute::<
                                unsafe extern "system" fn() -> isize,
                                unsafe extern "C" fn($($argument),*) -> $result,
                            >(address)
                        }
                    },)*
                })
            }
        }
    };
}

library! {
    init: c"ldap_initW" => fn(*const u16, u32) -> Ldap;
    set_option: c"ldap_set_optionW" => fn(Ldap, i32, *const c_void) -> u32;
    get_option: c"ldap_get_optionW" => fn(Ldap, i32, *mut c_void) -> u32;
    connect: c"ldap_connect" => fn(Ldap, *mut Timeval) -> u32;
    bind: c"ldap_bind_sW" => fn(Ldap, *const u16, *const c_void, u32) -> u32;
    search: c"ldap_search_ext_sW" => fn(
        Ldap,
        *const u16,
        u32,
        *const u16,
        *const *const u16,
        u32,
        *mut c_void,
        *mut c_void,
        *mut Timeval,
        u32,
        *mut Message
    ) -> u32;
    first_entry: c"ldap_first_entry" => fn(Ldap, Message) -> Message;
    next_entry: c"ldap_next_entry" => fn(Ldap, Message) -> Message;
    get_values: c"ldap_get_valuesW" => fn(Ldap, Message, *const u16) -> *mut *mut u16;
    value_free: c"ldap_value_freeW" => fn(*mut *mut u16) -> u32;
    message_free: c"ldap_msgfree" => fn(Message) -> u32;
    unbind: c"ldap_unbind" => fn(Ldap) -> u32;
    memory_free: c"ldap_memfreeW" => fn(*mut u16) -> ();
    last_error: c"LdapGetLastError" => fn() -> u32;
    error_text: c"ldap_err2stringW" => fn(u32) -> *const u16;
}

fn library() -> Option<&'static Library> {
    static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
    LIBRARY.get_or_init(Library::load).as_ref()
}

/// Looks the SPN up in the global catalog of the client's forest.
pub(super) fn lookup(query: Query) -> Lookup {
    let Some(library) = library() else {
        return Lookup::Failed(Failure::Ldap {
            code: LDAP_NOT_SUPPORTED,
            message: Some("wldap32.dll could not be loaded".to_string()),
        });
    };
    lookup_in(library, forest_of, &query)
}

/// Looks the SPN up with `library` in the global catalog of the forest of
/// `query.realm`, the client's own realm, which `forest_of` names; without
/// a realm, of this computer's domain's forest, as Windows finds it.
fn lookup_in(
    library: &'static Library,
    forest_of: fn(&str) -> Result<String, i32>,
    query: &Query,
) -> Lookup {
    let target = match query
        .realm
        .as_deref()
        .map(|realm| locate(forest_of, realm, query.deadline))
    {
        Some(Ok(forest)) => Target::Forest(forest),
        Some(Err(code)) => {
            return Lookup::NoDirectory(Some(Failure::Os {
                code: Some(code),
                message: std::io::Error::from_raw_os_error(code).to_string(),
            }));
        }
        None => Target::ComputersForest,
    };
    search(library, &target, None, &query.spn, query.deadline)
}

/// `forest_of(realm)`, waited for until `deadline`, else `ERROR_TIMEOUT`.
/// The locator takes no time limit, so it runs on a thread of its own. It
/// needs no identity but the process's, which a new thread has: one that
/// does not answer is left behind without the client's the caller
/// impersonates, and the lookup goes no further.
fn locate(
    forest_of: fn(&str) -> Result<String, i32>,
    realm: &str,
    deadline: Instant,
) -> Result<String, i32> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let realm = realm.to_string();
    std::thread::spawn(move || {
        let _ = sender.send(forest_of(&realm));
    });
    receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap_or(Err(ERROR_TIMEOUT))
}

/// The DNS name of the forest of the domain `realm` names, as Windows'
/// domain controller locator finds a domain controller of it, or the
/// system error it could not with (`ERROR_NO_SUCH_DOMAIN` when none
/// answered). A global catalog of the forest is found by the forest's name:
/// the domain's own finds none in a domain that is not the forest's root.
fn forest_of(realm: &str) -> Result<String, i32> {
    static LOCATOR: OnceLock<Option<Locator>> = OnceLock::new();
    let Some(locator) = LOCATOR.get_or_init(Locator::load).as_ref() else {
        return Err(ERROR_MOD_NOT_FOUND);
    };
    let domain = wide(realm);
    let mut info: *mut DomainControllerInfo = null_mut();
    // SAFETY: a NUL-terminated domain name; `info` receives a buffer the
    // locator allocates, freed below.
    let code = unsafe {
        (locator.get_dc_name)(
            null(),
            domain.as_ptr(),
            null(),
            null(),
            DS_IS_DNS_NAME | DS_RETURN_DNS_NAME | DS_DIRECTORY_SERVICE_REQUIRED,
            &mut info,
        )
    };
    if code != 0 {
        return Err(i32::try_from(code).unwrap_or(i32::MAX));
    }
    if info.is_null() {
        return Err(ERROR_NO_SUCH_DOMAIN);
    }
    // SAFETY: the locator's answer, whose strings are NUL-terminated or
    // null.
    let forest = unsafe {
        let forest = (*info).dns_forest_name;
        (!forest.is_null()).then(|| text(forest))
    };
    // SAFETY: the buffer came from DsGetDcNameW.
    unsafe { (locator.buffer_free)(info.cast()) };
    forest
        .map(|forest| forest.trim_end_matches('.').to_string())
        .filter(|forest| !forest.is_empty())
        .ok_or(ERROR_NO_SUCH_DOMAIN)
}

/// Where a search binds.
enum Target<'a> {
    /// A global catalog of this computer's domain's forest.
    ComputersForest,
    /// A global catalog of the forest of this DNS name.
    Forest(String),
    /// A host and port (a test's), looked up as a host name.
    #[cfg_attr(not(test), allow(dead_code))]
    Host(&'a str, u32),
}

/// Looks `spn` up with `library` on `target`, bound as `identity` or the
/// logon session.
fn search(
    library: &'static Library,
    target: &Target<'_>,
    identity: Option<&AuthIdentity>,
    spn: &str,
    deadline: Instant,
) -> Lookup {
    let (host, port) = match target {
        Target::ComputersForest => (None, LDAP_GC_PORT),
        Target::Forest(forest) => (Some(wide(forest)), LDAP_GC_PORT),
        Target::Host(host, port) => (Some(wide(host)), *port),
    };
    // SAFETY: a NUL-terminated host or domain name, or none to locate a
    // global catalog of this computer's domain's forest.
    let ld = unsafe { (library.init)(host.as_ref().map_or(null(), |h| h.as_ptr()), port) };
    if ld.is_null() {
        // SAFETY: no preconditions.
        let code = unsafe { (library.last_error)() };
        return Lookup::NoDirectory(Some(failure(library, None, code)));
    }
    let session = Session { library, ld };
    let version: u32 = 3;
    // Signing and sealing take effect at the bind: a session that cannot
    // have them, or any other option the lookup relies on, is not bound.
    let mut options = vec![
        (LDAP_OPT_PROTOCOL_VERSION, (&raw const version).cast()),
        (LDAP_OPT_SIGN, LDAP_OPT_ON),
        (LDAP_OPT_ENCRYPT, LDAP_OPT_ON),
        (LDAP_OPT_REFERRALS, LDAP_OPT_OFF),
    ];
    if matches!(target, Target::Host(..)) {
        options.push((LDAP_OPT_AREC_EXCLUSIVE, LDAP_OPT_ON));
    }
    for (option, value) in options {
        if let Err(code) = session.set(option, value) {
            return Lookup::Failed(failure(library, Some(ld), code));
        }
    }
    let mut timeout = timeval(deadline);
    // SAFETY: a live session.
    let code = unsafe { (library.connect)(ld, &mut timeout) };
    if code != 0 {
        return Lookup::NoDirectory(Some(failure(library, Some(ld), code)));
    }
    // The bind waits for each of its round trips up to the session's time
    // limit, two minutes unless set: what is left of the lookup's.
    let seconds = timeval(deadline).seconds.unsigned_abs();
    if let Err(code) = session.set(LDAP_OPT_TIMELIMIT, (&raw const seconds).cast()) {
        return Lookup::Failed(failure(library, Some(ld), code));
    }
    let credentials = identity.map_or(null(), |identity| (identity as *const AuthIdentity).cast());
    // SAFETY: a live session; no DN, and the logon session's credentials
    // or a test's.
    let code = unsafe { (library.bind)(ld, null(), credentials, LDAP_AUTH_NEGOTIATE) };
    if code != 0 {
        return refused_or_failed(failure(library, Some(ld), code), code);
    }
    let base = wide("");
    let filter = wide(&format!("(servicePrincipalName={})", filter_value(spn)));
    let names: Vec<Vec<u16>> = ATTRIBUTES.iter().map(|name| wide(name)).collect();
    let mut attributes: Vec<*const u16> = names.iter().map(|name| name.as_ptr()).collect();
    attributes.push(null());
    let mut timeout = timeval(deadline);
    let mut result: Message = null_mut();
    // SAFETY: a live, bound session; NUL-terminated strings and a
    // NULL-terminated list that outlive the call; `result` receives the
    // answer, freed by `Answer`.
    let code = unsafe {
        (library.search)(
            ld,
            base.as_ptr(),
            LDAP_SCOPE_SUBTREE,
            filter.as_ptr(),
            attributes.as_ptr(),
            0,
            null_mut(),
            null_mut(),
            &mut timeout,
            2, // more than one is all that matters
            &mut result,
        )
    };
    let answer = Answer { library, result };
    let accounts = answer.accounts(ld);
    match code {
        0 => Lookup::Searched {
            scope: Scope::Forest,
            accounts,
        },
        LDAP_SIZELIMIT_EXCEEDED if accounts.len() >= 2 => Lookup::Searched {
            scope: Scope::Forest,
            accounts,
        },
        code => refused_or_failed(failure(library, Some(ld), code), code),
    }
}

/// A session, unbound when dropped.
struct Session {
    library: &'static Library,
    ld: Ldap,
}

impl Session {
    /// Sets a session option, or says the code it could not be set with.
    fn set(&self, option: i32, value: *const c_void) -> Result<(), u32> {
        // SAFETY: a live session; `value` is what the option takes.
        match unsafe { (self.library.set_option)(self.ld, option, value) } {
            0 => Ok(()),
            code => Err(code),
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: the session came from ldap_initW.
        unsafe { (self.library.unbind)(self.ld) };
    }
}

/// A search's answer, freed when dropped.
struct Answer {
    library: &'static Library,
    result: Message,
}

impl Answer {
    fn accounts(&self, ld: Ldap) -> Vec<Account> {
        let mut accounts = Vec::new();
        if self.result.is_null() {
            return accounts;
        }
        // SAFETY: an answer of this session.
        let mut entry = unsafe { (self.library.first_entry)(ld, self.result) };
        while !entry.is_null() && accounts.len() < 2 {
            let values = |name: &str| self.values(ld, entry, name);
            let encryption_types = values("msDS-SupportedEncryptionTypes")
                .first()
                .and_then(|value| value.trim().parse::<i64>().ok())
                .map(|value| value as u32);
            accounts.push(Account {
                name: values("sAMAccountName")
                    .into_iter()
                    .next()
                    .unwrap_or_default(),
                kind: AccountKind::of(&values("objectClass")),
                encryption_types,
            });
            // SAFETY: an entry of this answer.
            entry = unsafe { (self.library.next_entry)(ld, entry) };
        }
        accounts
    }

    fn values(&self, ld: Ldap, entry: Message, attribute: &str) -> Vec<String> {
        let name = wide(attribute);
        // SAFETY: an entry of this answer and a NUL-terminated name.
        let values = unsafe { (self.library.get_values)(ld, entry, name.as_ptr()) };
        let mut read = Vec::new();
        if values.is_null() {
            return read;
        }
        for at in 0..1024 {
            // SAFETY: a NULL-terminated list of NUL-terminated strings.
            let value = unsafe { *values.add(at) };
            if value.is_null() {
                break;
            }
            // SAFETY: as above.
            read.push(unsafe { text(value) });
        }
        // SAFETY: the list came from ldap_get_valuesW.
        unsafe { (self.library.value_free)(values) };
        read
    }
}

impl Drop for Answer {
    fn drop(&mut self) {
        if !self.result.is_null() {
            // SAFETY: the answer came from ldap_search_ext_sW.
            unsafe { (self.library.message_free)(self.result) };
        }
    }
}

/// An LDAP error with the server's words, else the library's.
fn failure(library: &Library, ld: Option<Ldap>, code: u32) -> Failure {
    let server = ld.and_then(|ld| {
        let mut words: *mut u16 = null_mut();
        // SAFETY: a live session; `words` receives a string the library
        // allocates, freed below.
        let read =
            unsafe { (library.get_option)(ld, LDAP_OPT_SERVER_ERROR, (&raw mut words).cast()) };
        if read != 0 || words.is_null() {
            return None;
        }
        // SAFETY: a NUL-terminated string from the library.
        let text = unsafe { text(words) };
        // SAFETY: as above.
        unsafe { (library.memory_free)(words) };
        Some(text).filter(|text| !text.trim().is_empty())
    });
    let message = server.or_else(|| {
        // SAFETY: a static string the library keeps, or null.
        let words = unsafe { (library.error_text)(code) };
        // SAFETY: as above.
        (!words.is_null()).then(|| unsafe { text(words) })
    });
    Failure::Ldap { code, message }
}

fn refused_or_failed(failure: Failure, code: u32) -> Lookup {
    if refusal(code) {
        Lookup::Refused(failure)
    } else {
        Lookup::Failed(failure)
    }
}

/// The time left before `deadline`, in whole seconds, one at least.
fn timeval(deadline: Instant) -> Timeval {
    let left = deadline.saturating_duration_since(Instant::now()).as_secs();
    Timeval {
        seconds: i32::try_from(left).unwrap_or(i32::MAX).max(1),
        microseconds: 0,
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A NUL-terminated wide string's text, up to 64 KiB of it.
///
/// # Safety
///
/// `words` points to a NUL-terminated wide string.
unsafe fn text(words: *const u16) -> String {
    let mut length = 0;
    // SAFETY: up to the terminator.
    while length < 32_768 && unsafe { *words.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: `length` units before the terminator.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(words, length) })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    /// A session handle the fakes hand out, never dereferenced.
    const FAKE_SESSION: Ldap = std::ptr::without_provenance_mut(0x1000);

    extern "C" fn fake_session(_: *const u16, _: u32) -> Ldap {
        FAKE_SESSION
    }

    extern "C" fn no_server_error(_: Ldap, _: i32, _: *mut c_void) -> u32 {
        0x52 // LDAP_LOCAL_ERROR
    }

    extern "C" fn fake_unbind(_: Ldap) -> u32 {
        0
    }

    /// wldap32's own functions but those `make` replaces, kept in `slot`.
    fn faked(
        slot: &'static OnceLock<Library>,
        make: impl FnOnce(&Library) -> Library,
    ) -> &'static Library {
        slot.get_or_init(|| make(library().expect("wldap32.dll")))
    }

    fn deadline(seconds: u64) -> Instant {
        Instant::now() + Duration::from_secs(seconds)
    }

    /// Explicit credentials, which only a test binds with.
    fn identity(user: &[u16], domain: &[u16], password: &[u16]) -> AuthIdentity {
        AuthIdentity {
            user: user.as_ptr(),
            user_length: user.len() as u32,
            domain: domain.as_ptr(),
            domain_length: domain.len() as u32,
            password: password.as_ptr(),
            password_length: password.len() as u32,
            flags: 2, // SEC_WINNT_AUTH_IDENTITY_UNICODE
        }
    }

    /// Signing and sealing take effect at the bind: a session the library
    /// cannot set them on, or any other option the lookup relies on, is
    /// never connected, bound or searched.
    #[test]
    fn a_session_that_cannot_be_sealed_is_never_bound() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn set_option(_: Ldap, option: i32, _: *const c_void) -> u32 {
            if option == LDAP_OPT_ENCRYPT { 0x52 } else { 0 }
        }
        extern "C" fn connect(_: Ldap, _: *mut Timeval) -> u32 {
            CALLS.fetch_add(1, Ordering::SeqCst);
            0
        }
        extern "C" fn bind(_: Ldap, _: *const u16, _: *const c_void, _: u32) -> u32 {
            CALLS.fetch_add(1, Ordering::SeqCst);
            0
        }
        #[allow(clippy::too_many_arguments)]
        extern "C" fn fake_search(
            _: Ldap,
            _: *const u16,
            _: u32,
            _: *const u16,
            _: *const *const u16,
            _: u32,
            _: *mut c_void,
            _: *mut c_void,
            _: *mut Timeval,
            _: u32,
            _: *mut Message,
        ) -> u32 {
            CALLS.fetch_add(1, Ordering::SeqCst);
            0
        }
        static FAKE: OnceLock<Library> = OnceLock::new();
        let library = faked(&FAKE, |real| Library {
            init: fake_session,
            set_option,
            get_option: no_server_error,
            connect,
            bind,
            search: fake_search,
            unbind: fake_unbind,
            ..*real
        });
        let looked_up = search(
            library,
            &Target::ComputersForest,
            None,
            "MSSQLSvc/sql.example.local:1433",
            deadline(5),
        );
        assert!(
            matches!(looked_up, Lookup::Failed(Failure::Ldap { code: 0x52, .. })),
            "{looked_up:?}"
        );
        assert_eq!(CALLS.load(Ordering::SeqCst), 0);
    }

    /// The bind waits for each of its round trips no longer than what is
    /// left of the lookup's time limit (two minutes unless set), set once
    /// the connection is made; a session it cannot be set on is not bound.
    #[test]
    fn the_bind_waits_no_longer_than_the_lookup_may() {
        static EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
        static REFUSE_LIMIT: AtomicBool = AtomicBool::new(false);
        extern "C" fn set_option(_: Ldap, option: i32, value: *const c_void) -> u32 {
            if option != LDAP_OPT_TIMELIMIT {
                return 0;
            }
            // SAFETY: the time limit is a ULONG the caller points to.
            let seconds = unsafe { *value.cast::<u32>() };
            EVENTS.lock().unwrap().push(format!("limit {seconds}"));
            if REFUSE_LIMIT.load(Ordering::SeqCst) {
                0x52
            } else {
                0
            }
        }
        extern "C" fn connect(_: Ldap, _: *mut Timeval) -> u32 {
            EVENTS.lock().unwrap().push("connect".to_string());
            0
        }
        extern "C" fn bind(_: Ldap, _: *const u16, _: *const c_void, _: u32) -> u32 {
            EVENTS.lock().unwrap().push("bind".to_string());
            0x31 // invalidCredentials
        }
        static FAKE: OnceLock<Library> = OnceLock::new();
        let library = faked(&FAKE, |real| Library {
            init: fake_session,
            set_option,
            get_option: no_server_error,
            connect,
            bind,
            unbind: fake_unbind,
            ..*real
        });
        let spn = "MSSQLSvc/sql.example.local:1433";
        let looked_up = search(library, &Target::ComputersForest, None, spn, deadline(30));
        assert!(
            matches!(looked_up, Lookup::Refused(Failure::Ldap { code: 0x31, .. })),
            "{looked_up:?}"
        );
        let events = std::mem::take(&mut *EVENTS.lock().unwrap());
        assert!(
            matches!(
                events.as_slice(),
                [connect, limit, bind] if connect == "connect"
                    && limit.strip_prefix("limit ").and_then(|s| s.parse::<u32>().ok())
                        .is_some_and(|seconds| (28..=30).contains(&seconds))
                    && bind == "bind"
            ),
            "{events:?}"
        );

        REFUSE_LIMIT.store(true, Ordering::SeqCst);
        let looked_up = search(library, &Target::ComputersForest, None, spn, deadline(30));
        assert!(
            matches!(looked_up, Lookup::Failed(Failure::Ldap { code: 0x52, .. })),
            "{looked_up:?}"
        );
        let events = std::mem::take(&mut *EVENTS.lock().unwrap());
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0], "connect");
    }

    /// The global catalog searched is one of the forest of the client's
    /// realm, located by the forest's name, which the locator gives for the
    /// realm: another forest's than this computer's, say. Without a realm,
    /// it is one of this computer's domain's forest. A realm no domain
    /// controller of which is found is no directory, and none is bound to.
    #[test]
    fn the_global_catalog_searched_is_of_the_client_realms_forest() {
        static INIT: Mutex<Vec<(Option<String>, u32)>> = Mutex::new(Vec::new());
        extern "C" fn init(host: *const u16, port: u32) -> Ldap {
            // SAFETY: a NUL-terminated name, or none.
            let host = (!host.is_null()).then(|| unsafe { text(host) });
            INIT.lock().unwrap().push((host, port));
            null_mut()
        }
        extern "C" fn last_error() -> u32 {
            0x51 // LDAP_SERVER_DOWN
        }
        fn fabrikam(realm: &str) -> Result<String, i32> {
            assert_eq!(realm, "CHILD.FABRIKAM.COM");
            Ok("fabrikam.com".to_string())
        }
        fn unknown(_: &str) -> Result<String, i32> {
            Err(ERROR_NO_SUCH_DOMAIN)
        }
        static FAKE: OnceLock<Library> = OnceLock::new();
        let library = faked(&FAKE, |real| Library {
            init,
            last_error,
            ..*real
        });
        let query = |realm: Option<&str>| Query {
            spn: "MSSQLSvc/sql.fabrikam.com:1433".to_string(),
            realm: realm.map(str::to_string),
            credentials_unread: false,
            deadline: deadline(5),
        };
        for realm in [Some("CHILD.FABRIKAM.COM"), None] {
            let looked_up = lookup_in(library, fabrikam, &query(realm));
            assert!(
                matches!(
                    looked_up,
                    Lookup::NoDirectory(Some(Failure::Ldap { code: 0x51, .. }))
                ),
                "{looked_up:?}"
            );
        }
        match lookup_in(library, unknown, &query(Some("NOWHERE.EXAMPLE"))) {
            Lookup::NoDirectory(Some(Failure::Os {
                code: Some(ERROR_NO_SUCH_DOMAIN),
                ..
            })) => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(
            *INIT.lock().unwrap(),
            [
                (Some("fabrikam.com".to_string()), LDAP_GC_PORT),
                (None, LDAP_GC_PORT)
            ]
        );
    }

    /// The domain controller locator takes no time limit: it is waited for
    /// until the lookup's deadline, on a thread of its own, which runs as
    /// the process. One that does not answer is left behind without the
    /// identity of the client the caller impersonates, and nothing is bound.
    #[test]
    fn a_locator_that_does_not_answer_is_left_behind_at_the_deadline() {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::Security::{ImpersonateAnonymousToken, RevertToSelf, TOKEN_QUERY};
        use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

        /// Whether the locator ran as the client the caller impersonates.
        static AS_CALLER: Mutex<Option<bool>> = Mutex::new(None);
        static BOUND: AtomicBool = AtomicBool::new(false);
        extern "C" fn init(_: *const u16, _: u32) -> Ldap {
            BOUND.store(true, Ordering::SeqCst);
            null_mut()
        }
        fn stalled(_: &str) -> Result<String, i32> {
            let mut token: HANDLE = null_mut();
            // SAFETY: the current thread's pseudo-handle; `token` receives a
            // handle, closed below.
            let impersonating =
                unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) } != 0;
            if impersonating {
                // SAFETY: the handle OpenThreadToken gave.
                unsafe { CloseHandle(token) };
            }
            *AS_CALLER.lock().unwrap() = Some(impersonating);
            std::thread::sleep(Duration::from_secs(5));
            Ok("fabrikam.com".to_string())
        }
        static FAKE: OnceLock<Library> = OnceLock::new();
        let library = faked(&FAKE, |real| Library { init, ..*real });
        let query = Query {
            spn: "MSSQLSvc/sql.fabrikam.com:1433".to_string(),
            realm: Some("FABRIKAM.COM".to_string()),
            credentials_unread: false,
            deadline: Instant::now() + Duration::from_millis(300),
        };
        // SAFETY: this thread impersonates the anonymous logon until it
        // reverts below.
        assert_ne!(unsafe { ImpersonateAnonymousToken(GetCurrentThread()) }, 0);
        let started = Instant::now();
        let looked_up = lookup_in(library, stalled, &query);
        let elapsed = started.elapsed();
        // SAFETY: this thread impersonates.
        assert_ne!(unsafe { RevertToSelf() }, 0);
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        match looked_up {
            Lookup::NoDirectory(Some(Failure::Os {
                code: Some(ERROR_TIMEOUT),
                ..
            })) => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(*AS_CALLER.lock().unwrap(), Some(false));
        assert!(!BOUND.load(Ordering::SeqCst));
    }

    /// A server that accepts the connection but never answers the bind
    /// holds the lookup no longer than its time limit, not the two minutes
    /// Windows LDAP waits for a bind's answer by default. With explicit
    /// credentials, as this computer may be in no domain.
    #[test]
    fn a_bind_the_server_never_answers_ends_by_the_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming().flatten() {
                held.push(stream);
            }
        });
        let [user, domain, password] = ["nobody", "EXAMPLE", "not-a-password"]
            .map(|value| value.encode_utf16().collect::<Vec<u16>>());
        let identity = identity(&user, &domain, &password);
        let started = Instant::now();
        let looked_up = search(
            library().unwrap(),
            &Target::Host("127.0.0.1", u32::from(port)),
            Some(&identity),
            "MSSQLSvc/sql.example.local:1433",
            started + Duration::from_secs(2),
        );
        let took = started.elapsed();
        assert!(took < Duration::from_secs(10), "{took:?}: {looked_up:?}");
        assert!(
            matches!(looked_up, Lookup::Failed(_) | Lookup::Refused(_)),
            "{looked_up:?}"
        );
    }

    /// The SPN looked up live in the Kerberos test environment's global
    /// catalog, through its published port with a test user's explicit
    /// credentials, as this computer is in no domain:
    /// `KERBEROS_TEST_LDAP_SERVER=127.0.0.1:13268`,
    /// `KERBEROS_TEST_LDAP_USER=EXAMPLE\testuser` and
    /// `KERBEROS_TEST_USER_PASSWORD`.
    #[test]
    #[ignore = "Requires Kerberos environment - set KERBEROS_TEST=1 to run"]
    fn kerberos_spn_lookup_searches_the_global_catalog_through_wldap32() {
        if std::env::var("KERBEROS_TEST").is_err() {
            return;
        }
        let variable = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name}"));
        let server = variable("KERBEROS_TEST_LDAP_SERVER");
        let (host, port) = server.rsplit_once(':').expect("host:port");
        let user = variable("KERBEROS_TEST_LDAP_USER");
        let (domain, user) = user.split_once('\\').expect("DOMAIN\\user");
        let password = variable("KERBEROS_TEST_USER_PASSWORD");
        let [user, domain, password] = [user, domain, password.as_str()]
            .map(|value| value.encode_utf16().collect::<Vec<u16>>());
        let identity = identity(&user, &domain, &password);
        let target = Target::Host(host, port.parse().unwrap());
        let library = library().unwrap();
        match search(
            library,
            &target,
            Some(&identity),
            "MSSQLSvc/sql.example.local:1433",
            deadline(10),
        ) {
            Lookup::Searched { scope, accounts } => {
                assert_eq!(scope, Scope::Forest);
                assert_eq!(accounts.len(), 1, "{accounts:?}");
                assert_eq!(accounts[0].name, "SQL$");
                assert_eq!(accounts[0].kind, AccountKind::Computer);
            }
            other => panic!("{other:?}"),
        }
        match search(
            library,
            &target,
            Some(&identity),
            "MSSQLSvc/nobody.example.local:1433",
            deadline(10),
        ) {
            Lookup::Searched { accounts, .. } => assert!(accounts.is_empty()),
            other => panic!("{other:?}"),
        }
    }

    /// Outside a domain, no global catalog is found to search.
    #[test]
    #[ignore = "Requires a computer in no domain - set KERBEROS_TEST=1 to run"]
    fn kerberos_spn_lookup_outside_a_domain_finds_no_directory() {
        if std::env::var("KERBEROS_TEST").is_err() {
            return;
        }
        let looked_up = lookup(Query {
            spn: "MSSQLSvc/sql.example.local:1433".to_string(),
            realm: None,
            credentials_unread: false,
            deadline: deadline(10),
        });
        assert!(matches!(looked_up, Lookup::NoDirectory(_)), "{looked_up:?}");
    }
}
