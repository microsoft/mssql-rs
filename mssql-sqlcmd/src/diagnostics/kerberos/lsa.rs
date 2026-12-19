// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The logon session of the thread's identity, through the LSA (Windows):
//! the client the thread impersonates, else the process's. What logged it
//! on, and the Kerberos tickets Windows keeps for it, listed as `klist` lists
//! them. Neither needs a privilege, and neither asks a KDC for a ticket or
//! reads a key.

use std::ffi::c_void;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_NO_TOKEN, HANDLE, LUID};
use windows_sys::Win32::Security::Authentication::Identity::{
    KERB_QUERY_TKT_CACHE_EX2_RESPONSE, KERB_QUERY_TKT_CACHE_REQUEST, KERB_TICKET_CACHE_INFO_EX2,
    KerbQueryTicketCacheEx2Message, LSA_STRING, LSA_UNICODE_STRING, LsaCallAuthenticationPackage,
    LsaConnectUntrusted, LsaDeregisterLogonProcess, LsaFreeReturnBuffer, LsaGetLogonSessionData,
    LsaLookupAuthenticationPackage, MICROSOFT_KERBEROS_NAME_A, SECURITY_LOGON_SESSION_DATA,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_QUERY, TOKEN_STATISTICS, TokenStatistics,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken,
};

use super::credentials::{
    Credentials, Failure, Listed, Logon, State, Store, TICKET_FLAG_INVALID, Ticket, unix_now,
};

/// The logon session's credentials, and the service ticket for `spn`.
pub(super) fn read(spn: Option<String>) -> Credentials {
    let mut credentials = Credentials::new(Store::LogonSession(logon_session()), State::Unreadable);
    match tickets() {
        Ok(tickets) => credentials.read_tickets(&tickets, spn.as_deref()),
        Err(failure) => credentials.failure = Some(failure),
    }
    credentials
}

/// What logged the thread's logon session on, when Windows says.
fn logon_session() -> Option<Logon> {
    let id = logon_id()?;
    let mut data: *mut SECURITY_LOGON_SESSION_DATA = null_mut();
    // SAFETY: `id` is the thread's own logon session; the LSA allocates
    // `data`.
    let status = unsafe { LsaGetLogonSessionData(&id, &mut data) };
    if status != 0 || data.is_null() {
        return None;
    }
    // SAFETY: the LSA returned a SECURITY_LOGON_SESSION_DATA, freed below.
    let session = unsafe { &*data };
    let (domain, user) = (text(&session.LogonDomain), text(&session.UserName));
    let dns_domain = text(&session.DnsDomainName);
    let logon = Logon {
        kind: session.LogonType,
        package: text(&session.AuthenticationPackage),
        account: match (domain.is_empty(), user.is_empty()) {
            (_, true) => String::new(),
            (true, false) => user,
            (false, false) => format!(r"{domain}\{user}"),
        },
        domain: if dns_domain.is_empty() {
            text(&session.Upn)
                .rsplit_once('@')
                .map(|(_, suffix)| suffix.to_string())
                .unwrap_or_default()
        } else {
            dns_domain
        },
    };
    // SAFETY: `data` came from LsaGetLogonSessionData.
    unsafe { LsaFreeReturnBuffer(data.cast()) };
    Some(logon)
}

/// The logon session of the thread's effective token: the client it
/// impersonates, else the process. A thread token that cannot be read gives
/// none, rather than the process's.
fn logon_id() -> Option<LUID> {
    let mut token: HANDLE = null_mut();
    // SAFETY: the current thread's pseudo-handle; `token` receives a handle,
    // closed below. Opened as the process: the client impersonated may not
    // open its own token.
    if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) } == 0 {
        let not_impersonating =
            std::io::Error::last_os_error().raw_os_error() == Some(ERROR_NO_TOKEN as i32);
        // SAFETY: the current process's pseudo-handle; `token` receives a
        // handle, closed below.
        if !not_impersonating
            || unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0
        {
            return None;
        }
    }
    // SAFETY: TOKEN_STATISTICS is plain data.
    let mut statistics: TOKEN_STATISTICS = unsafe { std::mem::zeroed() };
    let mut length = 0u32;
    // SAFETY: `statistics` is as large as the size given.
    let read = unsafe {
        GetTokenInformation(
            token,
            TokenStatistics,
            (&raw mut statistics).cast(),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut length,
        )
    };
    // SAFETY: `token` came from OpenThreadToken or OpenProcessToken.
    unsafe { CloseHandle(token) };
    (read != 0).then_some(statistics.AuthenticationId)
}

/// A connection to the LSA, closed when dropped.
struct Lsa(HANDLE);

impl Drop for Lsa {
    fn drop(&mut self) {
        // SAFETY: the handle came from LsaConnectUntrusted.
        unsafe { LsaDeregisterLogonProcess(self.0) };
    }
}

/// A buffer the LSA returned, freed when dropped.
struct Returned(*mut c_void);

impl Drop for Returned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the buffer came from LsaCallAuthenticationPackage.
            unsafe { LsaFreeReturnBuffer(self.0) };
        }
    }
}

/// The Kerberos tickets cached in the process's logon session.
fn tickets() -> Result<Vec<Listed>, Failure> {
    let failed = |status: i32| Failure::Lsa { status };
    let mut handle: HANDLE = null_mut();
    // SAFETY: `handle` receives a connection, closed by `Lsa`.
    let status = unsafe { LsaConnectUntrusted(&mut handle) };
    if status != 0 {
        return Err(failed(status));
    }
    let lsa = Lsa(handle);
    let name = LSA_STRING {
        Length: 8,
        MaximumLength: 9,
        Buffer: MICROSOFT_KERBEROS_NAME_A.cast_mut(),
    };
    let mut package = 0u32;
    // SAFETY: `name` holds the package's name, which the LSA only reads.
    let status = unsafe { LsaLookupAuthenticationPackage(lsa.0, &name, &mut package) };
    if status != 0 {
        return Err(failed(status));
    }
    // A zero logon session is the caller's own.
    let request = KERB_QUERY_TKT_CACHE_REQUEST {
        MessageType: KerbQueryTicketCacheEx2Message,
        LogonId: LUID {
            LowPart: 0,
            HighPart: 0,
        },
    };
    let mut response: *mut c_void = null_mut();
    let mut length = 0u32;
    let mut protocol = 0i32;
    // SAFETY: the request is as large as the size given; the LSA allocates
    // the response, freed by `Returned`.
    let status = unsafe {
        LsaCallAuthenticationPackage(
            lsa.0,
            package,
            (&raw const request).cast(),
            size_of::<KERB_QUERY_TKT_CACHE_REQUEST>() as u32,
            &mut response,
            &mut length,
            &mut protocol,
        )
    };
    let response = Returned(response);
    if status != 0 {
        return Err(failed(status));
    }
    if protocol != 0 {
        return Err(failed(protocol));
    }
    if response.0.is_null() {
        return Ok(Vec::new());
    }
    // SAFETY: the LSA returned `length` bytes of a
    // KERB_QUERY_TKT_CACHE_EX2_RESPONSE, whose strings point into them.
    Ok(unsafe { listed(response.0.cast(), length as usize, unix_now()) })
}

/// The tickets a KERB_QUERY_TKT_CACHE_EX2_RESPONSE of `length` bytes lists,
/// as many as fit in it.
///
/// # Safety
///
/// `response` points to `length` readable bytes holding the response, and
/// its strings to readable UTF-16.
unsafe fn listed(
    response: *const KERB_QUERY_TKT_CACHE_EX2_RESPONSE,
    length: usize,
    now: i64,
) -> Vec<Listed> {
    let offset = std::mem::offset_of!(KERB_QUERY_TKT_CACHE_EX2_RESPONSE, Tickets);
    if length < offset {
        return Vec::new();
    }
    // SAFETY: the header is within `length`.
    let count = unsafe { (*response).CountOfTickets } as usize;
    let count = count.min((length - offset) / size_of::<KERB_TICKET_CACHE_INFO_EX2>());
    // SAFETY: the array starts at `offset`, within `length`.
    let first = unsafe { response.cast::<u8>().add(offset) }.cast::<KERB_TICKET_CACHE_INFO_EX2>();
    (0..count)
        .map(|index| {
            // SAFETY: `count` entries fit in `length`.
            let info = unsafe { &*first.add(index) };
            let ends = unix_seconds(info.EndTime);
            Listed {
                client: format!("{}@{}", text(&info.ClientName), text(&info.ClientRealm)),
                server: format!("{}@{}", text(&info.ServerName), text(&info.ServerRealm)),
                ticket: Ticket {
                    ends,
                    expired: ends.is_some_and(|ends| ends <= now),
                    invalid: info.TicketFlags & TICKET_FLAG_INVALID != 0,
                    encryption: Some(info.EncryptionType),
                    session_key: Some(info.SessionKeyType as i32),
                    key_version: None,
                },
            }
        })
        .collect()
}

/// A Windows time (100 ns since 1601) in seconds since the Unix epoch;
/// `None` for none, or never.
fn unix_seconds(time: i64) -> Option<i64> {
    (time > 0 && time != i64::MAX).then(|| time / 10_000_000 - 11_644_473_600)
}

/// An LSA string's text.
fn text(string: &LSA_UNICODE_STRING) -> String {
    if string.Buffer.is_null() || string.Length == 0 {
        return String::new();
    }
    // SAFETY: the LSA's string holds `Length` bytes of UTF-16.
    let units =
        unsafe { std::slice::from_raw_parts(string.Buffer, usize::from(string.Length / 2)) };
    String::from_utf16_lossy(units)
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::Security::{SECURITY_IMPERSONATION_LEVEL, TokenImpersonationLevel};

    use super::*;

    fn string(units: &mut [u16]) -> LSA_UNICODE_STRING {
        LSA_UNICODE_STRING {
            Length: (units.len() * 2) as u16,
            MaximumLength: (units.len() * 2) as u16,
            Buffer: units.as_mut_ptr(),
        }
    }

    #[test]
    fn a_ticket_cache_response_lists_what_fits_in_it() {
        let mut names: Vec<Vec<u16>> =
            ["alice", "CONTOSO.COM", "krbtgt/CONTOSO.COM", "CONTOSO.COM"]
                .iter()
                .map(|s| s.encode_utf16().collect())
                .collect();
        let [client, client_realm, server, server_realm] = &mut names[..] else {
            unreachable!()
        };
        let info = KERB_TICKET_CACHE_INFO_EX2 {
            ClientName: string(client),
            ClientRealm: string(client_realm),
            ServerName: string(server),
            ServerRealm: string(server_realm),
            StartTime: 0,
            // 2023-11-14T22:13:20Z
            EndTime: (1_700_000_000 + 11_644_473_600) * 10_000_000,
            RenewTime: 0,
            EncryptionType: 18,
            // Postdated and not yet validated.
            TicketFlags: TICKET_FLAG_INVALID,
            SessionKeyType: 17,
            BranchId: 0,
        };
        let response = KERB_QUERY_TKT_CACHE_EX2_RESPONSE {
            MessageType: KerbQueryTicketCacheEx2Message,
            CountOfTickets: 3,
            Tickets: [info],
        };
        // The response says three, but holds one.
        let length = size_of::<KERB_QUERY_TKT_CACHE_EX2_RESPONSE>();
        // SAFETY: `response` is `length` bytes, its strings live in `names`.
        let tickets = unsafe { listed(&response, length, 1_700_000_000) };
        assert_eq!(
            tickets,
            [Listed {
                client: "alice@CONTOSO.COM".to_string(),
                server: "krbtgt/CONTOSO.COM@CONTOSO.COM".to_string(),
                ticket: Ticket {
                    ends: Some(1_700_000_000),
                    expired: true,
                    invalid: true,
                    encryption: Some(18),
                    session_key: Some(17),
                    key_version: None,
                },
            }]
        );
        // SAFETY: as above.
        assert!(unsafe { listed(&response, 4, 0) }.is_empty());
    }

    #[test]
    fn windows_times_without_an_end_have_none() {
        assert_eq!(unix_seconds(116_444_736_000_000_000), Some(0));
        assert_eq!(unix_seconds(0), None);
        assert_eq!(unix_seconds(i64::MAX), None);
    }

    /// The process's own logon session and its tickets are read live. It
    /// reads this computer's credentials, so it runs only when asked for, and
    /// shows none of them when it fails.
    #[test]
    #[ignore = "Reads this computer's logon session - set KERBEROS_TEST=1 to run"]
    fn kerberos_lsa_reads_the_processs_own_logon_session() {
        if std::env::var("KERBEROS_TEST").is_err() {
            return;
        }
        let credentials = read(None);
        let Store::LogonSession(logon) = &credentials.store else {
            unreachable!("the LSA reads a logon session");
        };
        let logon = logon
            .as_ref()
            .expect("Windows describes the process's logon session");
        assert!(!logon.package.is_empty(), "no authentication package");
        // A failure holds an NTSTATUS, nothing else.
        assert_eq!(credentials.failure, None);
    }

    /// The logon session read is that of the thread's effective token: the
    /// client the thread impersonates, here the anonymous logon, whose
    /// session is not the process's. A worker thread given the caller's
    /// identity reads the caller's; one without it would read the process's.
    #[test]
    fn the_logon_session_is_the_impersonated_clients() {
        use windows_sys::Win32::Security::{ImpersonateAnonymousToken, RevertToSelf};

        use super::super::super::identity::CallerIdentity;

        // ANONYMOUS_LOGON_LUID, `winnt.h`.
        let anonymous =
            |id: Option<LUID>| id.is_some_and(|id| (id.LowPart, id.HighPart) == (0x3E6, 0));
        assert!(!anonymous(logon_id()));
        // SAFETY: the current thread's pseudo-handle; reverted below.
        assert_ne!(unsafe { ImpersonateAnonymousToken(GetCurrentThread()) }, 0);
        let impersonated = logon_id();
        let caller = CallerIdentity::capture();
        // SAFETY: no arguments; ends this thread's impersonation.
        assert_ne!(unsafe { RevertToSelf() }, 0);
        assert!(anonymous(impersonated));

        let caller = caller.expect("the caller's identity is captured");
        let on_worker = std::thread::spawn(move || caller.run(logon_id).unwrap())
            .join()
            .unwrap();
        assert!(
            anonymous(on_worker),
            "the worker read another logon session"
        );
        let as_process = std::thread::spawn(logon_id).join().unwrap();
        assert!(!anonymous(as_process));
    }

    /// The level at which this thread impersonates its token.
    fn impersonation_level() -> SECURITY_IMPERSONATION_LEVEL {
        let mut token: HANDLE = null_mut();
        // SAFETY: the current thread's pseudo-handle; `token` receives a
        // handle, closed below. Opened as the process: a thread that only
        // identifies as its token cannot open objects with it.
        let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) };
        assert_ne!(opened, 0, "{}", std::io::Error::last_os_error());
        let mut level: SECURITY_IMPERSONATION_LEVEL = 0;
        let mut length = 0u32;
        // SAFETY: `level` is as large as the size given.
        let read = unsafe {
            GetTokenInformation(
                token,
                TokenImpersonationLevel,
                (&raw mut level).cast(),
                size_of::<SECURITY_IMPERSONATION_LEVEL>() as u32,
                &mut length,
            )
        };
        let error = std::io::Error::last_os_error();
        // SAFETY: the handle OpenThreadToken gave.
        unsafe { CloseHandle(token) };
        assert_ne!(read, 0, "{error}");
        level
    }

    /// A network-only logon session (`runas /netonly`) for another domain's
    /// account, as Windows starts it: no ticket yet, and Windows reports
    /// the account that started it, not the one its credentials are, so the
    /// realm whose forest the SPN lookup would search is not known. No
    /// domain is needed: Windows checks such credentials only on use.
    /// Skipped where the test may only identify as that logon (a caller
    /// without `SeImpersonatePrivilege`, on some machines): the LSA then reads
    /// no session for it. `runas /netonly` itself starts the process with
    /// that logon, without impersonating.
    #[test]
    fn a_fresh_network_only_session_has_no_realm_to_search() {
        use windows_sys::Win32::Security::{
            ImpersonateLoggedOnUser, LOGON32_LOGON_NEW_CREDENTIALS, LOGON32_PROVIDER_WINNT50,
            LogonUserW, RevertToSelf, SecurityImpersonation,
        };

        use super::super::credentials::NEW_CREDENTIALS_LOGON;

        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (user, domain, password) = (wide("bob"), wide("FABRIKAM.COM"), wide("not-checked"));
        let mut token: HANDLE = null_mut();
        // SAFETY: NUL-terminated strings; `token` receives a handle, closed
        // below.
        let logged_on = unsafe {
            LogonUserW(
                user.as_ptr(),
                domain.as_ptr(),
                password.as_ptr(),
                LOGON32_LOGON_NEW_CREDENTIALS,
                LOGON32_PROVIDER_WINNT50,
                &mut token,
            )
        };
        assert_ne!(logged_on, 0, "{}", std::io::Error::last_os_error());
        // SAFETY: a token LogonUserW gave; this thread reverts below.
        assert_ne!(unsafe { ImpersonateLoggedOnUser(token) }, 0);
        let credentials = (impersonation_level() >= SecurityImpersonation)
            .then(|| read(Some("MSSQLSvc/sql.fabrikam.com:1433".to_string())));
        // SAFETY: this thread impersonates, and the handle is LogonUserW's.
        unsafe {
            RevertToSelf();
            CloseHandle(token);
        }
        let Some(credentials) = credentials else {
            eprintln!("skipped: impersonating the logon needs SeImpersonatePrivilege here");
            return;
        };
        let Store::LogonSession(Some(logon)) = &credentials.store else {
            panic!("{credentials:#?}");
        };
        assert_eq!(logon.kind, NEW_CREDENTIALS_LOGON);
        assert!(credentials.principal.is_none(), "{credentials:#?}");
        assert_eq!(credentials.bindable_realm(), None);
        assert!(credentials.realm_unknown());
    }
}
