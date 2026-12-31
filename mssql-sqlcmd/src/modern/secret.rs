// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Passwords: generating them for new containers, and encoding them so they
//! can be kept in the sqlconfig file.

use std::fmt;
use std::str::FromStr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rand::Rng;
use rand::seq::SliceRandom;

const LOWER: &str = "abcdefghijklmnopqrstuvwxyz";
const UPPER: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const DIGITS: &str = "0123456789";

/// The longest password SQL Server accepts.
pub const MAX_PASSWORD_LENGTH: usize = 128;

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("{name:?} is not a password encryption method ({methods})")]
    UnknownMethod { name: String, methods: String },

    #[error("a password must not be empty")]
    Empty,

    #[error("the stored password is not valid base64: {0}")]
    Encoding(#[from] base64::DecodeError),

    #[error("the stored password is not valid text")]
    NotText,

    #[error("a special character is required but the special character set is empty")]
    NoSpecialCharacters,

    #[error(
        "the password policy asks for more than the {MAX_PASSWORD_LENGTH} characters SQL Server allows"
    )]
    TooLong,

    #[cfg(windows)]
    #[error("Windows could not protect or unprotect the password (error {0})")]
    Dpapi(i32),
}

/// How a password is protected in the sqlconfig file. The result is base64
/// text in every case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordEncryption {
    /// Only base64 encoded.
    None,
    /// Protected with the Windows data protection API for the current user.
    #[cfg(windows)]
    Dpapi,
}

impl PasswordEncryption {
    /// The methods of this operating system, as help text lists them.
    pub fn names_for_usage() -> String {
        Self::ALL.map(Self::name).join(", ")
    }

    #[cfg(windows)]
    const ALL: [Self; 2] = [Self::None, Self::Dpapi];
    #[cfg(not(windows))]
    const ALL: [Self; 1] = [Self::None];

    fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            #[cfg(windows)]
            Self::Dpapi => "dpapi",
        }
    }

    /// The text to keep in the file for `password`.
    pub fn encode(self, password: &str) -> Result<String, SecretError> {
        if password.is_empty() {
            return Err(SecretError::Empty);
        }
        match self {
            Self::None => Ok(STANDARD.encode(password)),
            #[cfg(windows)]
            Self::Dpapi => {
                let protected = dpapi::protect(password.as_bytes())?;
                // The protected blob is base64 encoded once by the protection
                // step go-sqlcmd uses, and again with every other method.
                Ok(STANDARD.encode(STANDARD.encode(protected)))
            }
        }
    }

    /// The password `stored` holds. An empty method is `none`, which the
    /// first sqlconfig files had.
    pub fn decode(self, stored: &str) -> Result<String, SecretError> {
        if stored.is_empty() {
            return Err(SecretError::Empty);
        }
        let bytes = STANDARD.decode(stored)?;
        match self {
            Self::None => String::from_utf8(bytes).map_err(|_| SecretError::NotText),
            #[cfg(windows)]
            Self::Dpapi => {
                let inner = STANDARD.decode(bytes)?;
                let plain = dpapi::unprotect(&inner)?;
                String::from_utf8(plain).map_err(|_| SecretError::NotText)
            }
        }
    }
}

impl FromStr for PasswordEncryption {
    type Err = SecretError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        if name.is_empty() {
            return Ok(Self::None);
        }
        Self::ALL
            .into_iter()
            .find(|method| method.name() == name)
            .ok_or_else(|| SecretError::UnknownMethod {
                name: name.to_string(),
                methods: Self::names_for_usage(),
            })
    }
}

impl fmt::Display for PasswordEncryption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What a generated password must contain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasswordPolicy {
    pub length: usize,
    pub min_special: usize,
    pub min_digits: usize,
    pub min_upper: usize,
    pub special_characters: String,
}

/// A random password with at least the number of special characters, digits
/// and upper case letters the policy asks for, and `length` characters when
/// those minimums leave room for them. A policy that needs more characters
/// than SQL Server allows is refused before anything is allocated.
pub fn generate_password(policy: &PasswordPolicy) -> Result<String, SecretError> {
    let minimum = [policy.min_special, policy.min_digits, policy.min_upper]
        .into_iter()
        .try_fold(0usize, usize::checked_add)
        .ok_or(SecretError::TooLong)?;
    if minimum.max(policy.length) > MAX_PASSWORD_LENGTH {
        return Err(SecretError::TooLong);
    }
    let special: Vec<char> = policy.special_characters.chars().collect();
    if policy.min_special > 0 && special.is_empty() {
        return Err(SecretError::NoSpecialCharacters);
    }
    let any: Vec<char> = LOWER
        .chars()
        .chain(UPPER.chars())
        .chain(special.iter().copied())
        .chain(DIGITS.chars())
        .collect();
    let digits: Vec<char> = DIGITS.chars().collect();
    let upper: Vec<char> = UPPER.chars().collect();

    let mut rng = rand::rng();
    let mut pick = |set: &[char], count: usize| -> Vec<char> {
        (0..count)
            .map(|_| set[rng.random_range(0..set.len())])
            .collect()
    };
    let mut password: Vec<char> = pick(&special, policy.min_special);
    password.extend(pick(&digits, policy.min_digits));
    password.extend(pick(&upper, policy.min_upper));
    password.extend(pick(&any, policy.length.saturating_sub(minimum)));
    password.shuffle(&mut rng);
    Ok(password.into_iter().collect())
}

#[cfg(windows)]
mod dpapi {
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    use super::SecretError;

    pub(super) fn protect(plain: &[u8]) -> Result<Vec<u8>, SecretError> {
        transform(plain, |input, output| {
            // SAFETY: `input` points at `plain`, which outlives the call, and
            // `output` is a blob the call fills in.
            unsafe {
                CryptProtectData(
                    input,
                    null(),
                    null(),
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    output,
                )
            }
        })
    }

    pub(super) fn unprotect(protected: &[u8]) -> Result<Vec<u8>, SecretError> {
        transform(protected, |input, output| {
            // SAFETY: as in `protect`; the description the call may return is
            // not asked for.
            unsafe {
                CryptUnprotectData(
                    input,
                    null_mut(),
                    null(),
                    null(),
                    null(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    output,
                )
            }
        })
    }

    /// Runs one of the two data protection calls on `data` and copies its
    /// result out of the buffer Windows allocated.
    fn transform(
        data: &[u8],
        call: impl FnOnce(*const CRYPT_INTEGER_BLOB, *mut CRYPT_INTEGER_BLOB) -> i32,
    ) -> Result<Vec<u8>, SecretError> {
        let input = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(data.len()).map_err(|_| SecretError::Dpapi(0))?,
            pbData: data.as_ptr().cast_mut(),
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: null_mut(),
        };
        if call(&input, &mut output) == 0 {
            // SAFETY: no arguments; reads the calling thread's last error.
            return Err(SecretError::Dpapi(unsafe { GetLastError() } as i32));
        }
        // SAFETY: on success `pbData` points at `cbData` bytes Windows
        // allocated for the caller.
        let result =
            unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize) }.to_vec();
        // SAFETY: the buffer came from the call above and is not used again.
        unsafe { LocalFree(output.pbData.cast()) };
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> PasswordPolicy {
        PasswordPolicy {
            length: 50,
            min_special: 10,
            min_digits: 10,
            min_upper: 10,
            special_characters: "!@#$%&*".into(),
        }
    }

    #[test]
    fn none_encodes_as_base64_and_decodes_back() {
        let stored = PasswordEncryption::None.encode("p@ss w0rd").unwrap();
        assert_eq!(stored, "cEBzcyB3MHJk");
        assert_eq!(
            PasswordEncryption::None.decode(&stored).unwrap(),
            "p@ss w0rd"
        );
    }

    #[test]
    fn empty_passwords_and_stored_values_are_refused() {
        assert!(matches!(
            PasswordEncryption::None.encode(""),
            Err(SecretError::Empty)
        ));
        assert!(matches!(
            PasswordEncryption::None.decode(""),
            Err(SecretError::Empty)
        ));
    }

    #[test]
    fn a_stored_value_that_is_not_base64_is_refused() {
        assert!(matches!(
            PasswordEncryption::None.decode("not base64!"),
            Err(SecretError::Encoding(_))
        ));
    }

    #[test]
    fn methods_parse_by_name_and_the_empty_name_is_none() {
        assert_eq!(
            "none".parse::<PasswordEncryption>().unwrap(),
            PasswordEncryption::None
        );
        assert_eq!(
            "".parse::<PasswordEncryption>().unwrap(),
            PasswordEncryption::None
        );
        let error = "rot13".parse::<PasswordEncryption>().unwrap_err();
        assert!(error.to_string().contains("rot13"), "{error}");
        assert!(error.to_string().contains("none"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_protects_the_password_and_the_reader_undoes_it() {
        let stored = PasswordEncryption::Dpapi.encode("p@ss w0rd").unwrap();

        // The file holds base64 of the base64 of Windows' protected blob, which
        // Windows alone can open, without going through `decode`.
        let inner = STANDARD.decode(&stored).unwrap();
        let blob = STANDARD.decode(inner).unwrap();
        assert_eq!(dpapi::unprotect(&blob).unwrap(), b"p@ss w0rd");
        assert!(!blob.windows(4).any(|window| window == b"p@ss"));

        assert_eq!(
            PasswordEncryption::Dpapi.decode(&stored).unwrap(),
            "p@ss w0rd"
        );
    }

    #[test]
    fn a_generated_password_meets_the_policy() {
        let password = generate_password(&policy()).unwrap();
        assert_eq!(password.chars().count(), 50);
        let count = |keep: fn(&char) -> bool| password.chars().filter(keep).count();
        assert!(count(|c| "!@#$%&*".contains(*c)) >= 10);
        assert!(count(char::is_ascii_digit) >= 10);
        assert!(count(char::is_ascii_uppercase) >= 10);
    }

    #[test]
    fn minimums_longer_than_the_length_win() {
        let mut policy = policy();
        policy.length = 5;
        assert_eq!(generate_password(&policy).unwrap().chars().count(), 30);
    }

    #[test]
    fn a_policy_needs_no_more_than_sql_server_allows() {
        let mut policy = policy();
        policy.length = MAX_PASSWORD_LENGTH;
        assert_eq!(
            generate_password(&policy).unwrap().chars().count(),
            MAX_PASSWORD_LENGTH
        );

        policy.length = MAX_PASSWORD_LENGTH + 1;
        assert!(matches!(
            generate_password(&policy),
            Err(SecretError::TooLong)
        ));

        policy.length = 50;
        policy.min_upper = MAX_PASSWORD_LENGTH;
        assert!(matches!(
            generate_password(&policy),
            Err(SecretError::TooLong)
        ));
    }

    #[test]
    fn minimums_that_overflow_are_refused() {
        let mut policy = policy();
        policy.min_special = usize::MAX;
        policy.min_digits = 1;
        assert!(matches!(
            generate_password(&policy),
            Err(SecretError::TooLong)
        ));
        policy.length = usize::MAX;
        policy.min_special = 0;
        assert!(matches!(
            generate_password(&policy),
            Err(SecretError::TooLong)
        ));
    }

    #[test]
    fn generated_passwords_differ() {
        let one = generate_password(&policy()).unwrap();
        let other = generate_password(&policy()).unwrap();
        assert_ne!(one, other);
    }

    #[test]
    fn special_characters_are_needed_when_the_policy_asks_for_them() {
        let mut policy = policy();
        policy.special_characters.clear();
        assert!(matches!(
            generate_password(&policy),
            Err(SecretError::NoSpecialCharacters)
        ));
        policy.min_special = 0;
        assert!(generate_password(&policy).is_ok());
    }
}
