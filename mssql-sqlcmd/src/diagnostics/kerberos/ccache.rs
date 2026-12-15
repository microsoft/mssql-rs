// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The caller's Kerberos credentials cache (Linux): the one its Kerberos
//! library uses, `KRB5CCNAME` or else the configured default.
//!
//! MIT krb5's own library (`libkrb5.so.3`, loaded at run time) gives the
//! cache's type, name and principal and lists its tickets, without asking a
//! KDC for anything. A ticket entry is MIT's `krb5_creds`, read as MIT lays
//! it out on Linux; its session key is never read. Elsewhere (macOS, whose
//! Kerberos library is another implementation) the cache is not read:
//! GSSAPI, the interface the two share, finds the default credentials only
//! by acquiring them, which can get tickets with a keytab.

use super::credentials::{Credentials, State, Store};

/// The caller's credentials, and the service ticket for `spn`.
pub(super) fn read(spn: Option<String>) -> Credentials {
    let named = std::env::var("KRB5CCNAME")
        .ok()
        .filter(|name| !name.is_empty());
    #[cfg(target_os = "linux")]
    if let Some(credentials) = mit::read(spn.as_deref(), named.as_deref()) {
        return credentials;
    }
    let _ = spn;
    let state = if cfg!(target_os = "linux") {
        State::Unavailable
    } else {
        State::NotRead
    };
    Credentials::new(named_store(named.as_deref()), state)
}

/// The cache `KRB5CCNAME` names, as its name alone shows it, or the
/// configured default, whose type and file the library has to tell.
fn named_store(named: Option<&str>) -> Store {
    named.map_or(
        Store::Cache {
            kind: None,
            path: None,
            named: false,
        },
        |name| name_store(name, true),
    )
}

/// The cache `name` names, as its name alone shows it: its type, and the
/// file of a `FILE` or `DIR` cache; `named`, by `KRB5CCNAME`.
fn name_store(name: &str, named: bool) -> Store {
    let (kind, residual) = split_name(name);
    let path = cache_path(&kind, residual);
    Store::Cache {
        kind: Some(kind),
        path,
        named,
    }
}

/// A cache name's type and residual: `TYPE:residual`, or a path, which is a
/// `FILE` cache.
fn split_name(name: &str) -> (String, &str) {
    match name.split_once(':') {
        Some((kind, residual)) if !name.starts_with('/') => (kind.to_ascii_uppercase(), residual),
        _ => ("FILE".to_string(), name),
    }
}

/// The file a `FILE` or `DIR` cache's residual names, absolute or relative
/// to the working directory, as MIT krb5 resolves it: a `FILE` cache's
/// residual is its file as it is, even one starting with `:`; a `DIR`
/// cache's is its subsidiary file after a `:`, else its directory.
fn cache_path(kind: &str, residual: &str) -> Option<String> {
    let path = match kind {
        "DIR" => residual.strip_prefix(':').unwrap_or(residual),
        _ => residual,
    };
    (matches!(kind, "FILE" | "DIR") && !path.is_empty()).then(|| path.to_string())
}

#[cfg(target_os = "linux")]
mod mit {
    use std::ffi::{CStr, c_char, c_uint, c_void};
    use std::ptr::null_mut;
    use std::sync::OnceLock;

    use super::super::KRB5_CC_FORMAT;
    use super::super::credentials::{
        Credentials, Failure, Listed, State, Store, TICKET_FLAG_INVALID, Ticket, no_cache,
        ticket_encryption,
    };
    use super::{cache_path, name_store, named_store};

    type Code = i32;
    type Context = *mut c_void;
    type Ccache = *mut c_void;
    type Principal = *mut c_void;
    type Cursor = *mut c_void;
    type CollectionCursor = *mut c_void;

    /// `KRB5_CC_END`: the cache has no more entries.
    const KRB5_CC_END: Code = -1_765_328_242;

    // MIT krb5's `krb5_creds` and the structures it holds (`krb5.h`).
    #[repr(C)]
    struct Keyblock {
        magic: i32,
        enctype: i32,
        length: c_uint,
        contents: *mut u8,
    }

    #[repr(C)]
    struct Times {
        authtime: i32,
        starttime: i32,
        endtime: i32,
        renew_till: i32,
    }

    #[repr(C)]
    struct Data {
        magic: i32,
        length: c_uint,
        data: *mut c_char,
    }

    #[repr(C)]
    struct Creds {
        magic: i32,
        client: Principal,
        server: Principal,
        keyblock: Keyblock,
        times: Times,
        is_skey: c_uint,
        ticket_flags: i32,
        addresses: *mut *mut c_void,
        ticket: Data,
        second_ticket: Data,
        authdata: *mut *mut c_void,
    }

    #[cfg(target_pointer_width = "64")]
    const _: () = assert!(std::mem::size_of::<Creds>() == 120);

    /// MIT krb5's functions, resolved from `libkrb5.so.3`.
    macro_rules! library {
        ($($(#[$attribute:meta])* $field:ident: $symbol:literal => fn($($argument:ty),*) $(-> $result:ty)?;)*) => {
            struct Library {
                $($(#[$attribute])* $field: unsafe extern "C" fn($($argument),*) $(-> $result)?,)*
            }

            impl Library {
                fn load(handle: *mut c_void) -> Option<Self> {
                    Some(Self {
                        $($(#[$attribute])* $field: {
                            // SAFETY: `handle` is an open library and the name
                            // a C string.
                            let address = unsafe { libc::dlsym(handle, $symbol.as_ptr()) };
                            if address.is_null() {
                                return None;
                            }
                            // SAFETY: the symbol is MIT krb5's function of
                            // this signature.
                            unsafe {
                                std::mem::transmute::<
                                    *mut c_void,
                                    unsafe extern "C" fn($($argument),*) $(-> $result)?,
                                >(address)
                            }
                        },)*
                    })
                }
            }
        };
    }

    library! {
        init_context: c"krb5_init_context" => fn(*mut Context) -> Code;
        free_context: c"krb5_free_context" => fn(Context);
        get_error_message: c"krb5_get_error_message" => fn(Context, Code) -> *const c_char;
        free_error_message: c"krb5_free_error_message" => fn(Context, *const c_char);
        cc_default: c"krb5_cc_default" => fn(Context, *mut Ccache) -> Code;
        cc_default_name: c"krb5_cc_default_name" => fn(Context) -> *const c_char;
        cc_set_default_name: c"krb5_cc_set_default_name" => fn(Context, *const c_char) -> Code;
        #[cfg(test)]
        cc_resolve: c"krb5_cc_resolve" => fn(Context, *const c_char, *mut Ccache) -> Code;
        cc_close: c"krb5_cc_close" => fn(Context, Ccache) -> Code;
        cc_get_type: c"krb5_cc_get_type" => fn(Context, Ccache) -> *const c_char;
        cc_get_name: c"krb5_cc_get_name" => fn(Context, Ccache) -> *const c_char;
        cc_get_principal: c"krb5_cc_get_principal" => fn(Context, Ccache, *mut Principal) -> Code;
        cc_start_seq_get: c"krb5_cc_start_seq_get" => fn(Context, Ccache, *mut Cursor) -> Code;
        cc_next_cred: c"krb5_cc_next_cred" => fn(Context, Ccache, *mut Cursor, *mut Creds) -> Code;
        cc_end_seq_get: c"krb5_cc_end_seq_get" => fn(Context, Ccache, *mut Cursor) -> Code;
        free_cred_contents: c"krb5_free_cred_contents" => fn(Context, *mut Creds);
        free_principal: c"krb5_free_principal" => fn(Context, Principal);
        unparse_name: c"krb5_unparse_name" => fn(Context, Principal, *mut *mut c_char) -> Code;
        free_unparsed_name: c"krb5_free_unparsed_name" => fn(Context, *mut c_char);
        cccol_cursor_new: c"krb5_cccol_cursor_new" => fn(Context, *mut CollectionCursor) -> Code;
        cccol_cursor_next: c"krb5_cccol_cursor_next" => fn(Context, CollectionCursor, *mut Ccache) -> Code;
        cccol_cursor_free: c"krb5_cccol_cursor_free" => fn(Context, *mut CollectionCursor) -> Code;
        timeofday: c"krb5_timeofday" => fn(Context, *mut i32) -> Code;
        is_config_principal: c"krb5_is_config_principal" => fn(Context, Principal) -> c_uint;
    }

    static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();

    /// MIT krb5's library, loaded once, or `None` where it is not installed.
    fn library() -> Option<&'static Library> {
        LIBRARY
            .get_or_init(|| {
                // SAFETY: a constant library name; the handle stays open for
                // the process's life.
                let handle = unsafe {
                    libc::dlopen(c"libkrb5.so.3".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL)
                };
                if handle.is_null() {
                    return None;
                }
                let library = Library::load(handle);
                if library.is_none() {
                    // SAFETY: `handle` was opened above and nothing from it
                    // is kept.
                    unsafe { libc::dlclose(handle) };
                }
                library
            })
            .as_ref()
    }

    /// The default cache's credentials, or `None` where MIT krb5's library
    /// is not installed; `named`, the cache `KRB5CCNAME` names.
    pub(super) fn read(spn: Option<&str>, named: Option<&str>) -> Option<Credentials> {
        let library = library()?;
        Some(read_cache(library, spn, named, Opening::Default(None)))
    }

    /// The credentials of the cache `name` (`TYPE:residual`).
    #[cfg(test)]
    pub(super) fn read_named(spn: Option<&str>, name: &CStr) -> Option<Credentials> {
        Some(read_named_with(library()?, spn, name))
    }

    /// The credentials of the cache `name`, read with a library that cannot
    /// give the name `testuser@EXAMPLE.LOCAL`, as one out of memory cannot.
    #[cfg(test)]
    pub(super) fn read_named_unable_to_name(spn: Option<&str>, name: &CStr) -> Option<Credentials> {
        /// `krb5_unparse_name`, out of memory for `testuser@EXAMPLE.LOCAL`.
        ///
        /// # Safety
        ///
        /// As for `krb5_unparse_name`.
        unsafe extern "C" fn unparse_name(
            context: Context,
            principal: Principal,
            name: *mut *mut c_char,
        ) -> Code {
            let Some(library) = library() else {
                return libc::ENOMEM;
            };
            // SAFETY: the caller's arguments are krb5_unparse_name's.
            let code = unsafe { (library.unparse_name)(context, principal, name) };
            // SAFETY: on success, `*name` is the C string krb5 returned.
            if code == 0 && unsafe { CStr::from_ptr(*name) } == c"testuser@EXAMPLE.LOCAL" {
                // SAFETY: `*name` came from krb5_unparse_name; the caller
                // gets none.
                unsafe {
                    (library.free_unparsed_name)(context, *name);
                    *name = null_mut();
                }
                return libc::ENOMEM;
            }
            code
        }
        static UNABLE: OnceLock<Library> = OnceLock::new();
        let library = library()?;
        let unable = UNABLE.get_or_init(|| Library {
            unparse_name,
            ..*library
        });
        Some(read_named_with(unable, spn, name))
    }

    /// The credentials of the cache `name`, read with a library that cannot
    /// list the cache's collection: it is not allowed to.
    #[cfg(test)]
    pub(super) fn read_named_unable_to_list(spn: Option<&str>, name: &CStr) -> Option<Credentials> {
        /// `krb5_cccol_cursor_new`, refused.
        extern "C" fn cccol_cursor_new(_context: Context, _cursor: *mut CollectionCursor) -> Code {
            libc::EACCES
        }
        static UNABLE: OnceLock<Library> = OnceLock::new();
        let library = library()?;
        let unable = UNABLE.get_or_init(|| Library {
            cccol_cursor_new,
            ..*library
        });
        Some(read_named_with(unable, spn, name))
    }

    /// The credentials of the cache `name`, read with `library`.
    #[cfg(test)]
    fn read_named_with(library: &'static Library, spn: Option<&str>, name: &CStr) -> Credentials {
        read_cache(library, spn, None, Opening::Named(name))
    }

    /// The credentials of the default cache where the default cache name is
    /// `collection`, as `KRB5CCNAME=DIR:directory` makes it.
    #[cfg(test)]
    pub(super) fn read_in_collection(spn: Option<&str>, collection: &CStr) -> Option<Credentials> {
        Some(read_cache(
            library()?,
            spn,
            None,
            Opening::Default(Some(collection)),
        ))
    }

    /// The cache a read opens.
    #[derive(Clone, Copy)]
    enum Opening<'a> {
        /// The default cache: the one `KRB5CCNAME` names, else the
        /// configured one, or, in a test, the one a default cache name of
        /// its own makes it.
        Default(Option<&'a CStr>),
        /// The cache `name` (`TYPE:residual`).
        #[cfg(test)]
        Named(&'a CStr),
    }

    /// Whether the cache `name` is a thread keyring, as MIT krb5 resolves
    /// the name: `KEYRING:thread:collection`.
    fn thread_keyring(name: &str) -> bool {
        name.strip_prefix("KEYRING:")
            .and_then(|residual| residual.split_once(':'))
            .is_some_and(|(anchor, _)| anchor == "thread")
    }

    /// The credentials of the cache `opening` names, read with `library`.
    fn read_cache(
        library: &'static Library,
        spn: Option<&str>,
        named: Option<&str>,
        opening: Opening,
    ) -> Credentials {
        // Until the library resolves the cache, its name says what it is.
        let mut credentials = Credentials::new(named_store(named), State::Unreadable);
        let krb5 = match Krb5::new(library) {
            Ok(krb5) => krb5,
            Err(code) => {
                credentials.failure = Some(Failure::Krb5 {
                    code,
                    message: None,
                });
                return credentials;
            }
        };
        let context = krb5.context;
        let name = match opening {
            Opening::Default(default) => {
                if let Some(default) = default {
                    // SAFETY: a live context and a C string, which the
                    // library copies.
                    let code = unsafe { (library.cc_set_default_name)(context, default.as_ptr()) };
                    if code != 0 {
                        credentials.failure = Some(krb5.failure(code));
                        return credentials;
                    }
                }
                krb5.default_name()
            }
            #[cfg(test)]
            Opening::Named(name) => name.to_str().ok().map(str::to_string),
        };
        // A thread keyring is its thread's own. This thread reads for the
        // one the login ran on, and its own keyring is not that one's: what
        // it would find there is not the login's, so it is not opened.
        if let Some(name) = name.as_deref()
            && thread_keyring(name)
        {
            credentials.store = name_store(name, named.is_some());
            credentials.state = State::ThreadKeyring;
            return credentials;
        }
        let mut raw: Ccache = null_mut();
        let code = match opening {
            // SAFETY: a live context; `raw` receives the default cache.
            Opening::Default(_) => unsafe { (library.cc_default)(context, &mut raw) },
            // SAFETY: a live context and a C string; `raw` receives the cache.
            #[cfg(test)]
            Opening::Named(name) => unsafe {
                (library.cc_resolve)(context, name.as_ptr(), &mut raw)
            },
        };
        if code != 0 {
            // A default cache that does not open is still the configured
            // one, as its name shows it: its file is then labeled wherever
            // the library's words name it, as a `DIR` collection's do.
            if named.is_none()
                && let Some(default) = krb5.default_name()
            {
                credentials.store = name_store(&default, false);
            }
            // A DIR collection whose directory does not exist fails here.
            if no_cache(code) {
                credentials.state = State::NoCache;
            } else {
                credentials.failure = Some(krb5.failure(code));
            }
            return credentials;
        }
        let cache = Cache { krb5: &krb5, raw };
        let kind = cache.text(library.cc_get_type);
        let path = kind
            .as_deref()
            .zip(cache.text(library.cc_get_name))
            .and_then(|(kind, residual)| cache_path(kind, &residual));
        credentials.store = Store::Cache {
            kind,
            path,
            named: named.is_some(),
        };
        // This context reads this cache alone (`other_caches` lists the
        // collection in one of its own): the KDC time offset the library
        // takes from a `FILE` cache's header, by which its tickets are judged
        // ended or not, and the words of a failure, are this cache's.
        let mut principal: Principal = null_mut();
        // SAFETY: a live context and cache; `principal` receives a new one.
        let code = unsafe { (library.cc_get_principal)(context, raw, &mut principal) };
        match krb5.other_caches(&cache) {
            Ok(others) => credentials.other_caches = others,
            // The library's words can name another cache of the collection,
            // or its directory, which no field labels: a report would show
            // that path as it is. The code alone is kept.
            Err(code) => {
                credentials.collection_failure = Some(Failure::Krb5 {
                    code,
                    message: None,
                })
            }
        }
        if code != 0 {
            if no_cache(code) {
                credentials.state = State::NoCache;
            } else {
                credentials.failure = Some(krb5.failure(code));
            }
            return credentials;
        }
        let name = krb5.name(principal);
        // SAFETY: `principal` came from krb5_cc_get_principal.
        unsafe { (library.free_principal)(context, principal) };
        // A principal the library cannot name is a read that failed, as an
        // entry is: without its name, another client's tickets in the cache
        // would pass for its own.
        match name {
            Ok(name) => credentials.principal = Some(name),
            Err(code) => {
                credentials.failure = Some(krb5.failure(code));
                return credentials;
            }
        }
        match cache.tickets() {
            Ok(tickets) => credentials.read_tickets(&tickets, spn),
            Err(code) => credentials.failure = Some(krb5.failure(code)),
        }
        credentials
    }

    /// A krb5 context, freed when dropped.
    struct Krb5 {
        library: &'static Library,
        context: Context,
    }

    impl Krb5 {
        /// A new context, or the code the library could not make one with.
        fn new(library: &'static Library) -> Result<Self, Code> {
            let mut context: Context = null_mut();
            // SAFETY: `context` receives a new context or stays null.
            let code = unsafe { (library.init_context)(&mut context) };
            if code != 0 {
                return Err(code);
            }
            Ok(Self { library, context })
        }

        /// The context's default cache name: `KRB5CCNAME`'s, else the
        /// configured one.
        fn default_name(&self) -> Option<String> {
            // SAFETY: a live context; the name is the context's own.
            let name = unsafe { (self.library.cc_default_name)(self.context) };
            // SAFETY: krb5 returns a C string it owns.
            (!name.is_null()).then(|| {
                unsafe { CStr::from_ptr(name) }
                    .to_string_lossy()
                    .into_owned()
            })
        }

        fn failure(&self, code: Code) -> Failure {
            // SAFETY: a live context; the message is freed below.
            let text = unsafe { (self.library.get_error_message)(self.context, code) };
            let message = (!text.is_null()).then(|| {
                // SAFETY: krb5 returns a C string.
                let message = unsafe { CStr::from_ptr(text) }
                    .to_string_lossy()
                    .into_owned();
                // SAFETY: `text` came from krb5_get_error_message.
                unsafe { (self.library.free_error_message)(self.context, text) };
                message
            });
            Failure::Krb5 { code, message }
        }

        /// A principal's name, `name@REALM`, or the code the library could
        /// not give it with.
        fn name(&self, principal: Principal) -> Result<String, Code> {
            let mut name: *mut c_char = null_mut();
            // SAFETY: a live context and principal; `name` receives a new
            // string.
            let code = unsafe { (self.library.unparse_name)(self.context, principal, &mut name) };
            if code != 0 {
                return Err(code);
            }
            if name.is_null() {
                return Err(libc::ENOMEM);
            }
            // SAFETY: krb5 returns a C string.
            let text = unsafe { CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned();
            // SAFETY: `name` came from krb5_unparse_name.
            unsafe { (self.library.free_unparsed_name)(self.context, name) };
            Ok(text)
        }

        /// How many caches besides `primary`, the default cache, have a
        /// principal in the collection the library's cache selection chooses
        /// from for a server: the default cache's own (a `DIR`, `KCM` or
        /// `KEYRING` collection), or that cache alone. The code that kept
        /// the collection from being listed whole: any cache left out may be
        /// the one the library chose.
        ///
        /// The collection is listed in a context of its own, given this
        /// one's default cache name, so it is the same collection: read in
        /// this context, another cache's header could give it that cache's
        /// KDC time offset, and another cache's failure would replace the
        /// words of the default cache's own.
        fn other_caches(&self, primary: &Cache) -> Result<usize, Code> {
            let library = self.library;
            let name = |cache: &Cache| {
                (
                    cache.text(library.cc_get_type),
                    cache.text(library.cc_get_name),
                )
            };
            let primary = name(primary);
            let scan = Self::new(library)?;
            // SAFETY: a live context; the name is the context's own. The
            // library gives none only when it cannot make it, and the new
            // context then makes its own from the same configuration.
            let default = unsafe { (library.cc_default_name)(self.context) };
            if !default.is_null() {
                // SAFETY: a live context and a C string, which the library
                // copies.
                let code = unsafe { (library.cc_set_default_name)(scan.context, default) };
                if code != 0 {
                    return Err(code);
                }
            }
            let mut cursor: CollectionCursor = null_mut();
            // SAFETY: a live context; `cursor` receives a new cursor.
            let code = unsafe { (library.cccol_cursor_new)(scan.context, &mut cursor) };
            if code != 0 {
                return Err(code);
            }
            let mut count = 0;
            let others = loop {
                let mut raw: Ccache = null_mut();
                // SAFETY: a live cursor; `raw` receives the next cache, or
                // stays null after the last.
                let code = unsafe { (library.cccol_cursor_next)(scan.context, cursor, &mut raw) };
                if code != 0 {
                    break Err(code);
                }
                if raw.is_null() {
                    break Ok(count);
                }
                let cache = Cache { krb5: &scan, raw };
                if name(&cache) != primary {
                    match cache.has_principal() {
                        Ok(true) => count += 1,
                        Ok(false) => {}
                        Err(code) => break Err(code),
                    }
                }
            };
            // SAFETY: the cursor came from krb5_cccol_cursor_new.
            unsafe { (library.cccol_cursor_free)(scan.context, &mut cursor) };
            others
        }
    }

    impl Drop for Krb5 {
        fn drop(&mut self) {
            // SAFETY: the context came from krb5_init_context.
            unsafe { (self.library.free_context)(self.context) };
        }
    }

    /// A credentials cache, closed when dropped.
    struct Cache<'a> {
        krb5: &'a Krb5,
        raw: Ccache,
    }

    impl Cache<'_> {
        /// A string the library keeps for the cache: its type or name.
        fn text(
            &self,
            get: unsafe extern "C" fn(Context, Ccache) -> *const c_char,
        ) -> Option<String> {
            // SAFETY: a live context and cache; the string is the library's.
            let text = unsafe { get(self.krb5.context, self.raw) };
            // SAFETY: krb5 returns a C string it owns.
            (!text.is_null()).then(|| {
                unsafe { CStr::from_ptr(text) }
                    .to_string_lossy()
                    .into_owned()
            })
        }

        /// Whether the cache has a principal: it was initialized, and the
        /// library's cache selection can choose it. A cache that does not
        /// exist, or is not one the library can read the format of, has
        /// none; another code is the library's failure to tell.
        fn has_principal(&self) -> Result<bool, Code> {
            let Krb5 { library, context } = *self.krb5;
            let mut principal: Principal = null_mut();
            // SAFETY: a live context and cache; `principal` receives a new
            // one.
            let code = unsafe { (library.cc_get_principal)(context, self.raw, &mut principal) };
            if code == 0 && !principal.is_null() {
                // SAFETY: `principal` came from krb5_cc_get_principal.
                unsafe { (library.free_principal)(context, principal) };
            }
            match code {
                0 => Ok(true),
                code if no_cache(code) || code == KRB5_CC_FORMAT => Ok(false),
                code => Err(code),
            }
        }

        /// The tickets in the cache, without its configuration entries, or
        /// the code that stopped the listing. Whether a ticket has ended is
        /// by the library's clock: this computer's, with the KDC's offset
        /// from it that a `FILE` cache can hold (`kdc_timesync`), which the
        /// library takes on reading the cache's header.
        fn tickets(&self) -> Result<Vec<Listed>, Code> {
            let Krb5 { library, context } = *self.krb5;
            let mut cursor: Cursor = null_mut();
            // SAFETY: a live context and cache; `cursor` receives a new one.
            let code = unsafe { (library.cc_start_seq_get)(context, self.raw, &mut cursor) };
            if code != 0 {
                return Err(code);
            }
            let mut now = 0;
            // SAFETY: a live context; `now` receives the time.
            let code = unsafe { (library.timeofday)(context, &mut now) };
            let now = i64::from(now as u32);
            let mut tickets = Vec::new();
            let ended = if code != 0 {
                Err(code)
            } else {
                loop {
                    // SAFETY: every field of `krb5_creds` may be zero.
                    let mut creds: Creds = unsafe { std::mem::zeroed() };
                    // SAFETY: a live cursor; krb5 fills `creds`.
                    let code = unsafe {
                        (library.cc_next_cred)(context, self.raw, &mut cursor, &mut creds)
                    };
                    if code == KRB5_CC_END {
                        break Ok(());
                    }
                    if code != 0 {
                        break Err(code);
                    }
                    let listed = self.listed(&creds, now);
                    // SAFETY: `creds` was filled by krb5_cc_next_cred.
                    unsafe { (library.free_cred_contents)(context, &mut creds) };
                    match listed {
                        Ok(Some(listed)) => tickets.push(listed),
                        Ok(None) => {}
                        Err(code) => break Err(code),
                    }
                }
            };
            // SAFETY: the cursor came from krb5_cc_start_seq_get.
            unsafe { (library.cc_end_seq_get)(context, self.raw, &mut cursor) };
            ended.map(|()| tickets)
        }

        /// The ticket an entry holds, `None` for a configuration entry, or
        /// the code of a name the library could not give: a ticket left out
        /// would read as one missing.
        fn listed(&self, creds: &Creds, now: i64) -> Result<Option<Listed>, Code> {
            let Krb5 { library, context } = *self.krb5;
            // A configuration entry the library keeps in the cache (its realm
            // is `X-CACHECONF:`), not a ticket.
            // SAFETY: a live context; `creds.server` was filled by
            // krb5_cc_next_cred.
            if unsafe { (library.is_config_principal)(context, creds.server) } != 0 {
                return Ok(None);
            }
            let server = self.krb5.name(creds.server)?;
            let client = self.krb5.name(creds.client)?;
            // MIT reads timestamps as unsigned, past 2038, so an end of zero
            // is the earliest time: the ticket has ended, and the library
            // will not present it. It shows no end time.
            let end = i64::from(creds.times.endtime as u32);
            let ends = (end != 0).then_some(end);
            let encoded = (!creds.ticket.data.is_null() && creds.ticket.length > 0).then(|| {
                // SAFETY: krb5 holds `length` bytes of the encoded ticket.
                unsafe {
                    std::slice::from_raw_parts(
                        creds.ticket.data.cast::<u8>(),
                        creds.ticket.length as usize,
                    )
                }
            });
            let (encryption, key_version) = encoded
                .and_then(ticket_encryption)
                .map_or((None, None), |(etype, kvno)| (Some(etype), kvno));
            Ok(Some(Listed {
                client,
                server,
                ticket: Ticket {
                    ends,
                    // Ended as the library judges it when it presents a
                    // ticket: after its end, with none of the clock skew a
                    // server allows.
                    expired: end < now,
                    // MIT's flags are the RFC's, as a signed integer.
                    invalid: creds.ticket_flags as u32 & TICKET_FLAG_INVALID != 0,
                    encryption,
                    session_key: Some(creds.keyblock.enctype),
                    key_version,
                },
            }))
        }
    }

    impl Drop for Cache<'_> {
        fn drop(&mut self) {
            // SAFETY: the cache came from krb5_cc_default.
            unsafe { (self.krb5.library.cc_close)(self.krb5.context, self.raw) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cache_name_gives_its_type_and_file() {
        assert_eq!(
            split_name("FILE:/tmp/krb5cc_0"),
            ("FILE".to_string(), "/tmp/krb5cc_0")
        );
        assert_eq!(
            split_name("/tmp/krb5cc_0"),
            ("FILE".to_string(), "/tmp/krb5cc_0")
        );
        assert_eq!(split_name("kcm:1000"), ("KCM".to_string(), "1000"));
        assert_eq!(
            cache_path("FILE", "/tmp/krb5cc_0").as_deref(),
            Some("/tmp/krb5cc_0")
        );
        assert_eq!(
            cache_path("DIR", ":/run/user/1000/krb5cc/tkt1").as_deref(),
            Some("/run/user/1000/krb5cc/tkt1")
        );
        assert_eq!(cache_path("KCM", "1000"), None);
        assert_eq!(cache_path("KEYRING", "persistent:1000"), None);
        // A relative file is one too, which its label stands for wherever a
        // message quotes it.
        assert_eq!(
            cache_path("FILE", "krb5cc_alice").as_deref(),
            Some("krb5cc_alice")
        );
        assert_eq!(cache_path("DIR", "krb5cc").as_deref(), Some("krb5cc"));
        assert_eq!(cache_path("FILE", ""), None);
        // Only a DIR cache's residual marks a subsidiary file with a `:`:
        // `FILE::cache` is the file `:cache`.
        assert_eq!(split_name("FILE::cache"), ("FILE".to_string(), ":cache"));
        assert_eq!(cache_path("FILE", ":cache").as_deref(), Some(":cache"));
    }

    /// A version 4 `FILE` cache, as MIT krb5 writes it, of `principal`, its
    /// header holding the KDC's `offset` from this computer's clock, if it
    /// has one, with entries `(client, server, ends)`: a configuration entry,
    /// whose realm is `X-CACHECONF:`, has no times.
    #[cfg(target_os = "linux")]
    fn file_cache(offset: Option<i32>, principal: &str, entries: &[(&str, &str, u32)]) -> Vec<u8> {
        fn data(out: &mut Vec<u8>, bytes: &[u8]) {
            out.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_be_bytes());
            out.extend_from_slice(bytes);
        }
        /// A name's parts as MIT krb5 writes the name: split at each `/`
        /// that no `\` escapes, without the escapes.
        fn parts(name: &str) -> Vec<String> {
            let mut parts = vec![String::new()];
            let mut chars = name.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => parts.last_mut().unwrap().extend(chars.next()),
                    '/' => parts.push(String::new()),
                    c => parts.last_mut().unwrap().push(c),
                }
            }
            parts
        }
        fn name(out: &mut Vec<u8>, principal: &str) {
            let (components, realm) = principal.rsplit_once('@').unwrap();
            let components = parts(components);
            out.extend_from_slice(&1_u32.to_be_bytes());
            out.extend_from_slice(&u32::try_from(components.len()).unwrap().to_be_bytes());
            data(out, parts(realm).join("/").as_bytes());
            for component in components {
                data(out, component.as_bytes());
            }
        }
        let mut out = vec![0x05, 0x04];
        // The header: its length, then any KDC time offset's tag, length,
        // seconds and microseconds.
        match offset {
            Some(offset) => {
                for field in [12_u16, 1, 8] {
                    out.extend_from_slice(&field.to_be_bytes());
                }
                out.extend_from_slice(&offset.to_be_bytes());
                out.extend_from_slice(&0_i32.to_be_bytes());
            }
            None => out.extend_from_slice(&0_u16.to_be_bytes()),
        }
        name(&mut out, principal);
        for (client, server, ends) in entries {
            name(&mut out, client);
            name(&mut out, server);
            out.extend_from_slice(&18_u16.to_be_bytes());
            data(&mut out, &[0; 32]);
            let start = ends.saturating_sub(36_000);
            for time in [start, start, *ends, 0] {
                out.extend_from_slice(&time.to_be_bytes());
            }
            // Not a session-key ticket; no flags, addresses or authorization
            // data; the ticket and second ticket left empty.
            out.push(0);
            for count in [0_u32; 3] {
                out.extend_from_slice(&count.to_be_bytes());
            }
            data(&mut out, &[]);
            data(&mut out, &[]);
        }
        out
    }

    /// MIT krb5's library reads a `FILE` cache by its own clock, which the
    /// KDC's offset in the cache's header moves: a ticket that ended by this
    /// computer's clock, two hours ahead of the KDC's, is still valid. A
    /// ticket of another client than the cache's principal is not its own,
    /// and the library's configuration entries are not tickets: with no SPN
    /// known, one does not pass for a usable service ticket. Where the
    /// library is not installed, nothing is read.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_cache_is_read_by_the_librarys_clock_and_for_its_principal() {
        let now = u32::try_from(super::super::credentials::unix_now()).unwrap();
        let read = |offset: i32, entries: &[(&str, &str, u32)]| {
            let path = std::env::temp_dir().join(format!(
                "sqlcmd-diagnose-ccache-{}-{offset}-{}",
                std::process::id(),
                entries.len()
            ));
            std::fs::write(
                &path,
                file_cache(Some(offset), "testuser@EXAMPLE.LOCAL", entries),
            )
            .unwrap();
            let name = std::ffi::CString::new(format!("FILE:{}", path.display())).unwrap();
            let credentials = mit::read_named(None, &name);
            std::fs::remove_file(&path).unwrap();
            credentials
        };
        let tgt = "krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL";
        let ended = ("testuser@EXAMPLE.LOCAL", tgt, now - 3600);
        let Some(by_this_clock) = read(0, &[ended]) else {
            return;
        };
        assert_eq!(
            by_this_clock.principal.as_deref(),
            Some("testuser@EXAMPLE.LOCAL")
        );
        assert_eq!(by_this_clock.state, State::Expired, "{by_this_clock:#?}");
        let by_the_kdcs = read(-7200, &[ended]).unwrap();
        assert_eq!(by_the_kdcs.state, State::Valid, "{by_the_kdcs:#?}");

        let bobs = read(0, &[("bob@EXAMPLE.LOCAL", tgt, now + 3600), ended]).unwrap();
        assert_eq!(bobs.state, State::Expired, "{bobs:#?}");

        let configuration = (
            "testuser@EXAMPLE.LOCAL",
            "krb5_ccache_conf_data/start_realm@X-CACHECONF:",
            0,
        );
        let configured = read(0, &[ended, configuration]).unwrap();
        assert_eq!(configured.state, State::Expired, "{configured:#?}");
        assert!(
            !configured.usable_service_ticket_spn_unknown,
            "{configured:#?}"
        );
    }

    /// MIT krb5 compares times unsigned, so a ticket whose end is zero ended
    /// at the earliest time: the library will not present it, and it is not
    /// a valid ticket-granting ticket. It shows no end time. Where the
    /// library is not installed, nothing is read.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_ticket_that_ends_at_zero_has_ended() {
        let path = std::env::temp_dir().join(format!(
            "sqlcmd-diagnose-ccache-zero-{}",
            std::process::id()
        ));
        let tgt = (
            "testuser@EXAMPLE.LOCAL",
            "krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL",
            0,
        );
        std::fs::write(&path, file_cache(None, "testuser@EXAMPLE.LOCAL", &[tgt])).unwrap();
        let name = std::ffi::CString::new(format!("FILE:{}", path.display())).unwrap();
        let credentials = mit::read_named(None, &name);
        std::fs::remove_file(&path).unwrap();
        let Some(credentials) = credentials else {
            return;
        };
        assert_eq!(credentials.state, State::Expired, "{credentials:#?}");
        assert_eq!(
            credentials.tgt.and_then(|t| t.ends),
            None,
            "{credentials:#?}"
        );
    }

    /// A `FILE` cache named with a leading `:` is that file, as MIT krb5
    /// names it back: the report shows, and labels in the library's words,
    /// the file the login read. One that is not there is no cache. Where the
    /// library is not installed, nothing is read.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_cache_keeps_a_leading_colon() {
        let file = format!(":sqlcmd-diagnose-ccache-colon-{}", std::process::id());
        let name = std::ffi::CString::new(format!("FILE:{file}")).unwrap();
        let Some(credentials) = mit::read_named(None, &name) else {
            return;
        };
        assert_eq!(credentials.state, State::NoCache, "{credentials:#?}");
        assert_eq!(
            credentials.store,
            Store::Cache {
                kind: Some("FILE".to_string()),
                path: Some(file),
                named: false,
            }
        );
    }

    /// RFC 4120 names the ticket-granting service with two components,
    /// `krbtgt` and a realm, and MIT krb5 takes a principal of three for
    /// another service (`IS_TGS_PRINC`): with no other ticket, the cache has
    /// no ticket-granting ticket. A realm with a `/` in its name, which the
    /// library escapes when it writes the principal's name, is still one
    /// component. Where the library is not installed, nothing is read.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_ticket_granting_ticket_has_two_components() {
        let now = u32::try_from(super::super::credentials::unix_now()).unwrap();
        let read = |principal: &str, server: &str| {
            let path = std::env::temp_dir().join(format!(
                "sqlcmd-diagnose-ccache-tgs-{}-{}",
                std::process::id(),
                server.len()
            ));
            let entries = [(principal, server, now + 3600)];
            std::fs::write(&path, file_cache(None, principal, &entries)).unwrap();
            let name = std::ffi::CString::new(format!("FILE:{}", path.display())).unwrap();
            let credentials = mit::read_named(None, &name);
            std::fs::remove_file(&path).unwrap();
            credentials
        };
        let Some(three) = read(
            "testuser@EXAMPLE.LOCAL",
            "krbtgt/OTHER.LOCAL/extra@EXAMPLE.LOCAL",
        ) else {
            return;
        };
        assert_eq!(three.state, State::NoTicket, "{three:#?}");

        let x500 = read(r"testuser@C=US\/O=OSF", r"krbtgt/C=US\/O=OSF@C=US\/O=OSF").unwrap();
        assert_eq!(x500.principal.as_deref(), Some(r"testuser@C=US\/O=OSF"));
        assert_eq!(x500.state, State::Valid, "{x500:#?}");
    }

    /// A thread keyring is the keyring of the thread that reads it, and the
    /// credentials are read on a thread of their own: it is not opened,
    /// whether it is named or the default cache. A keyring of another anchor
    /// is opened. Where the library is not installed, nothing is read.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_keyring_is_not_read_on_another_thread() {
        let Some(named) = mit::read_named(None, c"KEYRING:thread:sqlcmd-diagnose") else {
            return;
        };
        assert_eq!(named.state, State::ThreadKeyring, "{named:#?}");
        assert_eq!(
            named.store,
            Store::Cache {
                kind: Some("KEYRING".to_string()),
                path: None,
                named: false,
            }
        );
        assert!(named.failure.is_none(), "{named:#?}");
        let default = mit::read_in_collection(None, c"KEYRING:thread:sqlcmd-diagnose").unwrap();
        assert_eq!(default.state, State::ThreadKeyring, "{default:#?}");
        let process = mit::read_named(None, c"KEYRING:process:sqlcmd-diagnose").unwrap();
        assert_ne!(process.state, State::ThreadKeyring, "{process:#?}");
    }

    /// A cache whose principal the library cannot name is a read that
    /// failed, with the library's code, as one whose entry it cannot name is:
    /// without the name, another client's valid ticket-granting ticket would
    /// pass for the principal's, which has none. Where the library is not
    /// installed, nothing is read.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_principal_the_library_cannot_name_fails_the_read() {
        use super::super::credentials::Failure;

        let now = u32::try_from(super::super::credentials::unix_now()).unwrap();
        let bobs = (
            "bob@EXAMPLE.LOCAL",
            "krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL",
            now + 3600,
        );
        let path = std::env::temp_dir().join(format!(
            "sqlcmd-diagnose-ccache-{}-unnamed",
            std::process::id()
        ));
        std::fs::write(
            &path,
            file_cache(Some(0), "testuser@EXAMPLE.LOCAL", &[bobs]),
        )
        .unwrap();
        let name = std::ffi::CString::new(format!("FILE:{}", path.display())).unwrap();
        let read = mit::read_named_unable_to_name(None, &name);
        std::fs::remove_file(&path).unwrap();
        let Some(read) = read else {
            return;
        };
        assert_eq!(read.state, State::Unreadable, "{read:#?}");
        assert_eq!(read.principal, None, "{read:#?}");
        assert!(read.tgt.is_none(), "{read:#?}");
        assert!(
            matches!(
                read.failure,
                Some(Failure::Krb5 {
                    code: libc::ENOMEM,
                    ..
                })
            ),
            "{read:#?}"
        );
        assert!(read.missing_ticket_finding().is_none(), "{read:#?}");
    }

    /// A collection whose other caches cannot all be listed keeps the code
    /// that stopped the listing, without the library's words: they can name
    /// another cache of the collection, which no field labels, so a report
    /// would show its path as it is. Where the library is not installed,
    /// nothing is read.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_collection_that_cannot_be_listed_keeps_only_its_code() {
        use super::super::credentials::Failure;

        let now = u32::try_from(super::super::credentials::unix_now()).unwrap();
        let own = (
            "testuser@EXAMPLE.LOCAL",
            "krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL",
            now + 3600,
        );
        let path = std::env::temp_dir().join(format!(
            "sqlcmd-diagnose-ccache-{}-unlisted",
            std::process::id()
        ));
        std::fs::write(&path, file_cache(Some(0), "testuser@EXAMPLE.LOCAL", &[own])).unwrap();
        let name = std::ffi::CString::new(format!("FILE:{}", path.display())).unwrap();
        let read = mit::read_named_unable_to_list(None, &name);
        std::fs::remove_file(&path).unwrap();
        let Some(read) = read else {
            return;
        };
        assert_eq!(read.state, State::Valid, "{read:#?}");
        assert!(
            matches!(
                read.collection_failure,
                Some(Failure::Krb5 {
                    code: libc::EACCES,
                    message: None
                })
            ),
            "{read:#?}"
        );
    }

    /// A `DIR` collection in a new directory named for `test`, of the
    /// caches `(file, contents)`, the first its primary: the default cache
    /// name that makes it the default collection, and the directory.
    #[cfg(target_os = "linux")]
    fn collection(
        test: &str,
        caches: &[(&str, Vec<u8>)],
    ) -> (std::ffi::CString, std::path::PathBuf) {
        let directory = std::env::temp_dir().join(format!(
            "sqlcmd-diagnose-ccache-{}-{test}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir(&directory).unwrap();
        for (file, contents) in caches {
            std::fs::write(directory.join(file), contents).unwrap();
        }
        std::fs::write(directory.join("primary"), format!("{}\n", caches[0].0)).unwrap();
        let name = std::ffi::CString::new(format!("DIR:{}", directory.display())).unwrap();
        (name, directory)
    }

    /// The default cache's tickets are judged ended or not by its own clock:
    /// without a KDC time offset in its header, another cache's in the
    /// collection does not move it. Where the library is not installed,
    /// nothing is read.
    #[cfg(target_os = "linux")]
    #[test]
    fn another_caches_kdc_time_offset_does_not_move_the_default_caches_clock() {
        let now = u32::try_from(super::super::credentials::unix_now()).unwrap();
        let tgt = "krbtgt/EXAMPLE.LOCAL@EXAMPLE.LOCAL";
        let (name, directory) = collection(
            "offset",
            &[
                (
                    "tktdefault",
                    file_cache(
                        None,
                        "testuser@EXAMPLE.LOCAL",
                        &[("testuser@EXAMPLE.LOCAL", tgt, now - 3600)],
                    ),
                ),
                (
                    "tktahead",
                    file_cache(
                        Some(-7200),
                        "alice@EXAMPLE.LOCAL",
                        &[("alice@EXAMPLE.LOCAL", tgt, now + 3600)],
                    ),
                ),
                ("tktbob", file_cache(None, "bob@EXAMPLE.LOCAL", &[])),
            ],
        );
        let read = mit::read_in_collection(None, &name);
        std::fs::remove_dir_all(&directory).unwrap();
        let Some(read) = read else {
            return;
        };
        assert_eq!(
            read.principal.as_deref(),
            Some("testuser@EXAMPLE.LOCAL"),
            "{read:#?}"
        );
        assert_eq!(read.other_caches, 2, "{read:#?}");
        assert_eq!(read.state, State::Expired, "{read:#?}");
    }

    /// The library's words for a failure to read the default cache are its
    /// own, naming its file, which a field labels: not another cache's of
    /// the collection, which fails the same way after it. Where the library
    /// is not installed, nothing is read.
    #[cfg(target_os = "linux")]
    #[test]
    fn another_caches_failure_does_not_reword_the_default_caches() {
        use super::super::credentials::Failure;

        // A format version no library reads.
        let unreadable = vec![0x05, 0x09];
        let (name, directory) = collection(
            "unreadable",
            &[("tktdefault", unreadable.clone()), ("tktother", unreadable)],
        );
        let read = mit::read_in_collection(None, &name);
        std::fs::remove_dir_all(&directory).unwrap();
        let Some(read) = read else {
            return;
        };
        assert_eq!(read.state, State::Unreadable, "{read:#?}");
        let Some(Failure::Krb5 {
            message: Some(message),
            ..
        }) = &read.failure
        else {
            panic!("{read:#?}");
        };
        assert!(
            message.contains("tktdefault") && !message.contains("tktother"),
            "{message}"
        );
    }

    /// A default cache the library cannot open, with no `KRB5CCNAME`, is the
    /// configured one: its type and directory, which a report labels
    /// wherever the library's words name it, as they name a `DIR`
    /// collection's malformed `primary` file. Where the library is not
    /// installed, nothing is read.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_default_cache_that_does_not_open_keeps_its_configured_path() {
        use super::super::credentials::Failure;

        let (name, directory) = collection(
            "malformed",
            &[(
                "tktdefault",
                file_cache(None, "testuser@EXAMPLE.LOCAL", &[]),
            )],
        );
        std::fs::write(directory.join("primary"), "not a cache\n").unwrap();
        let read = mit::read_in_collection(None, &name);
        std::fs::remove_dir_all(&directory).unwrap();
        let Some(read) = read else {
            return;
        };
        let directory = directory.display().to_string();
        assert_eq!(read.state, State::Unreadable, "{read:#?}");
        assert_eq!(
            read.store,
            Store::Cache {
                kind: Some("DIR".to_string()),
                path: Some(directory.clone()),
                named: false,
            }
        );
        let Some(Failure::Krb5 {
            message: Some(message),
            ..
        }) = &read.failure
        else {
            panic!("{read:#?}");
        };
        assert!(message.contains(&directory), "{message}");
    }
}
