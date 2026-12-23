// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! What a report may show: diagnose output is for review before sharing; it
//! is never share-safe.
//!
//! Server, instance and host names, IP addresses, named pipe paths and
//! Kerberos SPNs identify the endpoint and are shown as they are; every report
//! begins with a warning that it may hold them. Database and user names, and
//! file paths (a Kerberos credentials cache's), are pseudonymized by default:
//! they become opaque labels such as `database-1`. A label stands for one
//! value throughout one run, so equal values stay visibly equal, but labels
//! mean nothing across runs. Free text (error messages) gets the same labels
//! wherever a known database or user name or path appears as a whole word;
//! the known user names are the one `-U` gave, the login a SQL Server
//! login-failure message names (`Login failed for user 'DOMAIN\user'`) and the
//! account of the person running sqlcmd, when a message quotes it;
//! anything else in it is flagged for review rather than trusted. With local
//! detail requested, they are shown as they are too.
//!
//! Certificate subject or SAN names and connection-option file paths are
//! pseudonymized the same way (`certificate-1`, `file-1`). (`-F`, the host
//! name the server certificate must carry,
//! names the endpoint and is shown as it is.)

use std::collections::HashMap;

/// The kind of identifier a value is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Category {
    // Endpoint identifiers, shown as they are.
    Server,
    Host,
    Instance,
    Address,
    /// A Kerberos service principal name, which holds a host name.
    Spn,
    /// A named pipe path, which holds a host name.
    Pipe,
    // Pseudonymized unless local detail is requested.
    Database,
    User,
    /// A file path: shown only with local detail.
    File,
    /// A name read from the server's certificate (its subject or alternative
    /// names): shown only with local detail.
    CertificateName,
    /// A file path.
    Path,
}

impl Category {
    /// The label's prefix, for a category that is pseudonymized.
    fn label(self) -> Option<&'static str> {
        match self {
            Category::Server
            | Category::Host
            | Category::Instance
            | Category::Address
            | Category::Spn
            | Category::Pipe => None,
            Category::Database => Some("database"),
            Category::User => Some("user"),
            Category::File => Some("file"),
            Category::CertificateName => Some("certificate"),
            Category::Path => Some("path"),
        }
    }
}

/// Maps the identifiers of one run to their labels.
#[derive(Debug, Default)]
pub struct Redactor {
    reveal: bool,
    /// Whether a database or user name was given, labelled or not.
    names_shown: bool,
    /// (category, case-folded value) to label.
    labels: HashMap<(Category, String), String>,
    counts: HashMap<Category, usize>,
    /// Every value seen that free text can name, with its label, for
    /// redacting free text.
    known: Vec<(String, String)>,
}

impl Redactor {
    /// `reveal`: show database and user names as they are (local detail).
    pub fn new(reveal: bool) -> Self {
        Self {
            reveal,
            ..Self::default()
        }
    }

    pub fn reveals(&self) -> bool {
        self.reveal
    }

    /// Whether the run has a database or user name that is shown as a label,
    /// or as it is with local detail.
    pub fn has_names(&self) -> bool {
        self.names_shown
    }

    /// The value as it may be shown: an endpoint identifier as it is; a
    /// database or user name as its label, or as it is with local detail. An
    /// empty value is returned as is.
    pub fn name(&mut self, category: Category, value: &str) -> String {
        let Some(prefix) = category.label() else {
            return value.to_string();
        };
        if value.is_empty() {
            return String::new();
        }
        if matches!(category, Category::Database | Category::User) {
            self.names_shown = true;
        }
        if self.reveal {
            return value.to_string();
        }
        let key = (category, fold(value));
        if let Some(label) = self.labels.get(&key) {
            return label.clone();
        }
        let count = self.counts.entry(category).or_insert(0);
        *count += 1;
        let label = format!("{prefix}-{count}");
        self.labels.insert(key, label.clone());
        if named_in_text(category, value) {
            self.known.push((value.to_string(), label.clone()));
        }
        label
    }

    /// Free text with every known database or user name, as a whole word,
    /// replaced by its label. One pass over the original text, so a label
    /// already put in is never matched again (a user `1` does not turn
    /// `database-1` into `database-user-1`). Where values overlap, the longest
    /// wins: `sales_eu` over `sales`. Endpoint identifiers are left as they are.
    pub fn text(&self, text: &str) -> String {
        if self.reveal {
            return text.to_string();
        }
        let mut known: Vec<&(String, String)> = self.known.iter().collect();
        known.sort_by_key(|(value, _)| std::cmp::Reverse(fold(value).chars().count()));
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        let mut previous: Option<char> = None;
        while let Some(next) = text[at..].chars().next() {
            let rest = &text[at..];
            if previous.is_none_or(|c| !is_word(c))
                && let Some((len, label)) = known
                    .iter()
                    .find_map(|(value, label)| word_at_start(rest, value).map(|len| (len, label)))
            {
                out.push_str(label);
                previous = rest[..len].chars().next_back();
                at += len;
                continue;
            }
            out.push(next);
            previous = Some(next);
            at += next.len_utf8();
        }
        out
    }
}

/// Whether `text` names `value` as a whole word, ignoring case: whether
/// [`Redactor::text`] would replace it.
pub fn mentions(text: &str, value: &str) -> bool {
    let mut previous: Option<char> = None;
    for (at, c) in text.char_indices() {
        if previous.is_none_or(|p| !is_word(p)) && word_at_start(&text[at..], value).is_some() {
            return true;
        }
        previous = Some(c);
    }
    false
}

/// The names a SQL Server login failure quotes: `Login failed for user 'x'.`,
/// `Logon failed for login 'x' due to trigger execution.`. Found by the
/// English words around them; [`single_quoted`] reads a message of a
/// localized server, when its error number says it is a login failure.
pub fn logins_in(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for marker in ["for user", "for login"] {
        let mut from = 0;
        while let Some(found) = find_ignoring_case(text, marker, from) {
            from = found + marker.len();
            let rest = text[from..].trim_start();
            if let Some((name, end)) = quoted_at_start(rest) {
                from = text.len() - rest.len() + end;
                names.push(name);
            }
        }
    }
    names
}

/// Every name in single quotes in `text`. An opening quote has no letter or
/// digit before it: the apostrophe of `l'utilisateur` opens nothing.
pub fn single_quoted(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut from = 0;
    while let Some(open) = text[from..].find('\'') {
        let at = from + open;
        let rest = &text[at..];
        let in_word = text[..at]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        match quoted_at_start(rest).filter(|_| !in_word) {
            Some((name, end)) => {
                names.push(name);
                from = at + end;
            }
            None => from = at + 1,
        }
    }
    names
}

/// The name quoted at the start of `text` and where the quote closes. A name
/// can hold quotes of its own (`O'Brien`, `O'-Brien`), so a closing quote is
/// read from what follows it, in the way a message ends a quoted name: the end
/// of the text; sentence punctuation that ends there or is followed by a space
/// (`'.`, `',`, `')`); or a space and then a word that does not start with a
/// capital (`'sa' due to ...`), where a capital would be the rest of a name
/// (`O' Brien`).
fn quoted_at_start(text: &str) -> Option<(String, usize)> {
    let mut chars = text.char_indices();
    let (_, open) = chars.next()?;
    let close = match open {
        '\'' => '\'',
        '"' => '"',
        '\u{2018}' => '\u{2019}',
        '\u{201C}' => '\u{201D}',
        _ => return None,
    };
    let start = open.len_utf8();
    for (at, c) in chars {
        if c == close && ends_a_quoted_name(&text[at + c.len_utf8()..]) {
            let name = &text[start..at];
            return (!name.trim().is_empty()).then(|| (name.to_string(), at + c.len_utf8()));
        }
    }
    None
}

/// Whether `after`, what follows a quote, shows that the quote closed a name.
fn ends_a_quoted_name(after: &str) -> bool {
    let mut chars = after.chars();
    match chars.next() {
        None => true,
        Some(c) if c.is_whitespace() => !after
            .trim_start()
            .chars()
            .next()
            .is_some_and(char::is_uppercase),
        Some('.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}') => {
            chars.next().is_none_or(|n| !n.is_alphanumeric())
        }
        Some(_) => false,
    }
}

fn find_ignoring_case(text: &str, marker: &str, from: usize) -> Option<usize> {
    text.char_indices()
        .map(|(at, _)| at)
        .filter(|at| *at >= from)
        .find(|&at| {
            text.get(at..at + marker.len())
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(marker))
        })
}

/// Whether free text can name `value`, so that [`Redactor::text`] replaces it;
/// its structured fields get their label either way. A name needs a letter or
/// digit: `-S .` would match every period. So does a path, or else a separator
/// and a character other than a dot or separator: the Kerberos library's words
/// quote a file such as `/---` as it is, but `.`, `..`, `-` or `/` alone
/// (`KRB5CCNAME=FILE:.`) could be any message's own punctuation, and none of
/// them identifies anything.
fn named_in_text(category: Category, value: &str) -> bool {
    value.chars().any(char::is_alphanumeric)
        || (category == Category::Path
            && value.chars().any(std::path::is_separator)
            && value
                .chars()
                .any(|c| c != '.' && !std::path::is_separator(c)))
}

/// A word boundary is any character that is not alphanumeric or `_`, so `sa`
/// is a word in `user 'sa'` but not in `usage`, and `10.0.0.1` is not one in
/// `10.0.0.12`.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// A character case-folded for matching names: lower-cased, with the final
/// sigma `ς` taken as `σ`, so every case form of a name compares equal even
/// where they differ in length (`ẞ` is 3 bytes, `ß` 2).
fn folded(c: char) -> impl Iterator<Item = char> {
    c.to_lowercase().map(|l| if l == 'ς' { 'σ' } else { l })
}

fn fold(value: &str) -> String {
    value.chars().flat_map(folded).collect()
}

/// The length in bytes of the start of `text` that is `value`,
/// case-insensitively, when a word boundary follows it. It is measured in
/// `text`, as a case form of `value` may differ from it in length. A value
/// ending with a path separator, as a directory given with one does
/// (`DIR:/home/alice/cache/`), is matched before a name in it too, as the
/// Kerberos library quotes a file there (`/home/alice/cache/primary`): the
/// length is then the directory's alone, so that its label is followed by
/// the separator and the name.
fn word_at_start(text: &str, value: &str) -> Option<usize> {
    let target: Vec<char> = value.chars().flat_map(folded).collect();
    if target.is_empty() {
        return None;
    }
    let mut matched = 0;
    for (at, c) in text.char_indices() {
        for l in folded(c) {
            if target.get(matched) != Some(&l) {
                return None;
            }
            matched += 1;
        }
        if matched == target.len() {
            let end = at + c.len_utf8();
            if text[end..].chars().next().is_none_or(|n| !is_word(n)) {
                return Some(end);
            }
            let directory = text[..end].trim_end_matches(std::path::is_separator);
            return (directory.len() < end && !directory.is_empty()).then_some(directory.len());
        }
    }
    None
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_and_user_names_get_labels_stable_within_the_run() {
        let mut r = Redactor::new(false);
        assert_eq!(r.name(Category::Database, "Sales"), "database-1");
        assert_eq!(
            r.name(Category::Database, "SALES"),
            "database-1",
            "case-insensitive"
        );
        assert_eq!(r.name(Category::Database, "hr"), "database-2");
        assert_eq!(r.name(Category::User, "sa"), "user-1");
        assert_eq!(r.name(Category::Database, ""), "");
    }

    #[test]
    fn endpoint_identifiers_are_shown_as_they_are() {
        for reveal in [false, true] {
            let mut r = Redactor::new(reveal);
            for (category, value) in [
                (Category::Server, "tcp:db01.contoso.com,1433"),
                (Category::Host, "db01.contoso.com"),
                (Category::Instance, "SQLEXPRESS"),
                (Category::Address, "10.0.0.1"),
                (Category::Address, "fe80::1"),
                (Category::Pipe, r"\\db01\pipe\sql\query"),
                (Category::Spn, "MSSQLSvc/db01.contoso.com:1433"),
            ] {
                assert_eq!(r.name(category, value), value);
            }
            assert_eq!(
                r.text("TCP to db01.contoso.com (10.0.0.1) failed."),
                "TCP to db01.contoso.com (10.0.0.1) failed."
            );
        }
    }

    #[test]
    fn local_detail_shows_database_and_user_names() {
        let mut r = Redactor::new(true);
        assert_eq!(r.name(Category::Database, "Sales"), "Sales");
        assert_eq!(r.name(Category::User, "sa"), "sa");
        assert_eq!(
            r.text("Login failed for user 'sa'."),
            "Login failed for user 'sa'."
        );
    }

    #[test]
    fn known_names_are_replaced_in_text_as_whole_words() {
        let mut r = Redactor::new(false);
        r.name(Category::User, "sa");
        r.name(Category::Database, "sales");
        r.name(Category::Database, "sales_eu");
        r.name(Category::Host, "db01");
        assert_eq!(
            r.text("Login failed for user 'SA'. Usage of sales_eu and sales on db01 (salesman)"),
            "Login failed for user 'user-1'. Usage of database-2 and database-1 on db01 (salesman)"
        );
    }

    /// A Kerberos library names a cache file in its own words, after a type
    /// prefix or a space; both get the path's label.
    #[test]
    fn paths_get_their_label_wherever_a_message_quotes_them() {
        let mut r = Redactor::new(false);
        assert_eq!(r.name(Category::Path, "/tmp/krb5cc_1000"), "path-1");
        assert_eq!(
            r.text(
                "No credentials (default cache: FILE:/tmp/krb5cc_1000) (filename: /tmp/krb5cc_1000)"
            ),
            "No credentials (default cache: FILE:path-1) (filename: path-1)"
        );
        assert_eq!(
            r.text("/tmp/krb5cc_10000"),
            "/tmp/krb5cc_10000",
            "another file"
        );
    }

    #[test]
    fn redacting_preserves_unrelated_unicode() {
        let mut r = Redactor::new(false);
        r.name(Category::Database, "Straße");
        assert_eq!(r.text("database \"Straße\" é"), "database \"database-1\" é");
    }

    /// Case forms that differ in length (`ẞ` is 3 bytes, `ß` 2; the Greek
    /// final sigma) get the same label and are replaced in text either way.
    #[test]
    fn case_forms_of_a_different_length_are_the_same_name() {
        let mut r = Redactor::new(false);
        assert_eq!(r.name(Category::User, "ẞ"), "user-1");
        assert_eq!(r.name(Category::User, "ß"), "user-1");
        assert_eq!(
            r.text("Login failed for user 'ß'."),
            "Login failed for user 'user-1'."
        );

        let mut r = Redactor::new(false);
        assert_eq!(r.name(Category::User, "ß"), "user-1");
        assert_eq!(
            r.text("Login failed for user 'ẞ'. ẞx stays."),
            "Login failed for user 'user-1'. ẞx stays."
        );

        let mut r = Redactor::new(false);
        assert_eq!(r.name(Category::Database, "ΟΔΟΣ"), "database-1");
        assert_eq!(r.name(Category::Database, "οδος"), "database-1");
        assert_eq!(r.text("οδος and ΟΔΟΣ"), "database-1 and database-1");
    }

    #[test]
    fn logins_are_read_from_login_failure_messages() {
        assert_eq!(
            logins_in("Login failed for user 'CONTOSO\\alice'."),
            ["CONTOSO\\alice"]
        );
        assert_eq!(
            logins_in("Logon failed for login 'sa' due to trigger execution."),
            ["sa"]
        );
        assert_eq!(
            logins_in("LOGIN FAILED FOR USER 'alice@contoso.com'. Reason: Password did not match."),
            ["alice@contoso.com"]
        );
        // A quote inside a name does not end it.
        assert_eq!(
            logins_in("Login failed for user 'O'Brien'. Reason: unknown."),
            ["O'Brien"]
        );
        assert!(logins_in("Login failed for user ''.").is_empty());
        assert!(logins_in("Cannot open database \"x\" requested by the login.").is_empty());
    }

    #[test]
    fn a_localized_message_gives_its_quoted_names() {
        assert_eq!(
            single_quoted("Fehler bei der Anmeldung für Benutzer 'CONTOSO\\alice'."),
            ["CONTOSO\\alice"]
        );
        assert!(single_quoted("no quotes here").is_empty());
    }

    /// An apostrophe inside a word opens no quote, whatever the language.
    #[test]
    fn an_apostrophe_in_a_word_is_not_an_opening_quote() {
        assert_eq!(
            single_quoted("Échec de l'ouverture de session de l'utilisateur 'CONTOSO\\alice'."),
            ["CONTOSO\\alice"]
        );
        assert_eq!(
            single_quoted("Impossible d'ouvrir la base de données 'ventes' demandée."),
            ["ventes"]
        );
        let mut r = Redactor::new(false);
        for name in
            single_quoted("Échec de l'ouverture de session de l'utilisateur 'CONTOSO\\alice'.")
        {
            r.name(Category::User, &name);
        }
        assert_eq!(
            r.text("Échec de l'ouverture de session de l'utilisateur 'CONTOSO\\alice'."),
            "Échec de l'ouverture de session de l'utilisateur 'user-1'."
        );
    }

    /// The closing quote is the one a message ends the name with, so a quote
    /// in a name followed by punctuation does not end it, and the name is
    /// read whole from either path.
    #[test]
    fn a_quote_inside_a_name_does_not_end_it() {
        for (message, name) in [
            (
                "Login failed for user 'CONTOSO\\O'-Brien'.",
                "CONTOSO\\O'-Brien",
            ),
            ("Login failed for user 'O'_x'. Reason: unknown.", "O'_x"),
            ("Login failed for user 'O'.x'. Reason: unknown.", "O'.x"),
            (
                "Login failed for user 'O' Brien'. Reason: unknown.",
                "O' Brien",
            ),
            ("Login failed for user 'O'Brien'.", "O'Brien"),
            ("Login failed for user 'al-ice' (Reason: x).", "al-ice"),
            (
                "Logon failed for login 'sa' due to trigger execution.",
                "sa",
            ),
        ] {
            assert_eq!(logins_in(message), [name], "{message}");
            assert_eq!(single_quoted(message), [name], "{message}");
        }
        let mut r = Redactor::new(false);
        for name in single_quoted("Login failed for user 'CONTOSO\\O'-Brien'.") {
            r.name(Category::User, &name);
        }
        assert_eq!(
            r.text("Login failed for user 'CONTOSO\\O'-Brien'."),
            "Login failed for user 'user-1'."
        );
    }

    #[test]
    fn mentions_finds_a_whole_word_in_any_case() {
        assert!(mentions(
            "Login failed for user 'CONTOSO\\Alice'.",
            "contoso\\alice"
        ));
        assert!(mentions("alice@CONTOSO.COM refused", "alice@contoso.com"));
        assert!(!mentions("a malicious user", "alice"));
        assert!(!mentions("alicewonder", "alice"));
    }

    #[test]
    fn a_login_named_by_a_message_is_labelled_in_text() {
        let mut r = Redactor::new(false);
        for name in logins_in("Login failed for user 'CONTOSO\\alice'.") {
            r.name(Category::User, &name);
        }
        assert_eq!(
            r.text("Sqlcmd: Error: Login failed for user 'CONTOSO\\alice'."),
            "Sqlcmd: Error: Login failed for user 'user-1'."
        );
    }

    #[test]
    fn a_label_already_put_in_is_not_matched_again() {
        let mut r = Redactor::new(false);
        assert_eq!(r.name(Category::Database, "db01"), "database-1");
        assert_eq!(r.name(Category::User, "1"), "user-1");
        assert_eq!(
            r.text("login to db01 failed for 1"),
            "login to database-1 failed for user-1"
        );
    }
    /// A database named `.` gets its label in structured fields, but names
    /// nothing in free text: the periods of a message stay periods.
    #[test]
    fn a_value_without_letters_or_digits_is_not_matched_in_text() {
        let mut r = Redactor::new(false);
        assert_eq!(r.name(Category::Database, "."), "database-1");
        assert_eq!(r.name(Category::User, "dba"), "user-1");
        // A period after `)` or a space is at a word boundary on both sides.
        assert_eq!(
            r.text("Login failed (error 18456). dba refused . (os error 10061)."),
            "Login failed (error 18456). user-1 refused . (os error 10061)."
        );
    }

    /// A path with no letter or digit is still replaced wherever a message
    /// quotes it, as the Kerberos library's words quote a cache's file.
    #[test]
    fn a_path_without_letters_or_digits_is_matched_in_text() {
        let mut r = Redactor::new(false);
        assert_eq!(r.name(Category::Path, "/---"), "path-1");
        assert_eq!(
            r.text("Credentials cache permissions incorrect (filename: /---)"),
            "Credentials cache permissions incorrect (filename: path-1)"
        );
    }

    /// A directory given with a trailing separator (`DIR:/home/alice/cache/`)
    /// is quoted with a file name right after it, as MIT krb5 quotes a
    /// collection's primary file: the directory gets its label, and the
    /// separator and the name follow it. The directory's name alone, without
    /// its separator, is a word of the message's own and stays.
    #[test]
    fn a_directory_with_a_trailing_separator_is_matched_before_a_file_in_it() {
        let mut r = Redactor::new(false);
        assert_eq!(r.name(Category::Path, "/home/alice/cache/"), "path-1");
        assert_eq!(
            r.text("/home/alice/cache/primary contains invalid filename"),
            "path-1/primary contains invalid filename"
        );
        assert_eq!(
            r.text("Credential cache directory /home/alice/cache/ does not exist"),
            "Credential cache directory path-1 does not exist"
        );
        assert_eq!(
            r.text("/home/alice/cachet/primary"),
            "/home/alice/cachet/primary"
        );

        let mut r = Redactor::new(false);
        assert_eq!(r.name(Category::Path, "cache/"), "path-1");
        assert_eq!(
            r.text("No credentials cache found (filename: cache/primary)"),
            "No credentials cache found (filename: path-1/primary)"
        );
    }

    /// A path of punctuation that could be a message's own (`FILE:.`) gets its
    /// label in fields, but the message's punctuation stays as it is; a name
    /// without a letter or digit names nothing in text, separator or not.
    #[test]
    fn a_path_that_could_be_punctuation_is_not_matched_in_text() {
        for path in [".", "..", "-", "/"] {
            let mut r = Redactor::new(false);
            assert_eq!(r.name(Category::Path, path), "path-1");
            for text in [
                "The client's Kerberos credential cache could not be read (KRB5_CC_IO).",
                "Login failed for user ''. Retry - or see https://aka.ms/sqlcmd ...",
            ] {
                assert_eq!(r.text(text), text, "{path:?}");
            }
        }
        let mut r = Redactor::new(false);
        assert_eq!(r.name(Category::User, "/---"), "user-1");
        assert_eq!(r.text("user /---"), "user /---");
    }
}
