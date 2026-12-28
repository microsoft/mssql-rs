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
//! anything else in it is flagged for review rather than trusted. A login
//! failure's name is read between the message's quotes (`'x'`, `"x"`, `‘x’`,
//! `“x”`) in any language. A quote closes it at the end of the text, before
//! punctuation, before a space and a word that does not start with a capital,
//! or before a character of a language written without spaces, which joins a
//! particle to the name (Korean `'x'에`, Japanese `'x'は`, Chinese `'x'的`,
//! full-width `'x'。`); a quote inside a name (`O'Brien`, `O'-Brien`) closes
//! nothing, and neither does the apostrophe of a word (`l'utilisateur`). Where
//! no quote closes by these rules, a localized login failure, which names one
//! login, ends it at its last quote. With local detail requested, they are
//! shown as they are too.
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
    known: Vec<Known>,
}

/// A value free text can name, with its label.
#[derive(Debug)]
struct Known {
    value: String,
    label: String,
    /// An ordinary word of a message (an account named `user` or `admin`),
    /// labelled only where it stands as a name: see [`stands_as_name`].
    in_context: bool,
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
        self.label(category, value, false)
    }

    /// The label of the user's own account when its name is a bare word, which
    /// is also an ordinary word of a message (`user`, `admin`): in free text
    /// it is replaced only inside quotes or next to a `\` or an `@`. A name
    /// the run already labelled keeps replacing everywhere.
    pub fn account_name(&mut self, value: &str) -> String {
        self.label(Category::User, value, true)
    }

    fn label(&mut self, category: Category, value: &str, in_context: bool) -> String {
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
            self.known.push(Known {
                value: value.to_string(),
                label: label.clone(),
                in_context,
            });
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
        let mut known: Vec<&Known> = self.known.iter().collect();
        known.sort_by_key(|k| std::cmp::Reverse(fold(&k.value).chars().count()));
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        let mut previous: Option<char> = None;
        while let Some(next) = text[at..].chars().next() {
            let rest = &text[at..];
            if previous.is_none_or(|c| !is_word(c))
                && let Some((len, label)) = known.iter().find_map(|k| {
                    word_at_start(rest, &k.value)
                        .filter(|len| !k.in_context || stands_as_name(text, at, at + len))
                        .map(|len| (len, &k.label))
                })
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
    mention(text, value, false)
}

/// Whether `text` names `value` where it stands as a name: whether
/// [`Redactor::text`] would replace a value given to
/// [`Redactor::account_name`].
pub fn mentions_as_name(text: &str, value: &str) -> bool {
    mention(text, value, true)
}

fn mention(text: &str, value: &str, in_context: bool) -> bool {
    let mut previous: Option<char> = None;
    for (at, c) in text.char_indices() {
        if previous.is_none_or(|p| !is_word(p))
            && word_at_start(&text[at..], value)
                .is_some_and(|len| !in_context || stands_as_name(text, at, at + len))
        {
            return true;
        }
        previous = Some(c);
    }
    false
}

/// Whether the word at `text[start..end]` stands as a name of its own: inside
/// quotes, or next to a `\` or an `@`, as an account is written
/// (`'user'`, `DOMAIN\user`, `user@DOMAIN`).
fn stands_as_name(text: &str, start: usize, end: usize) -> bool {
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();
    let quoted = before.is_some_and(|c| matches!(c, '\'' | '"' | '\u{2018}' | '\u{201C}'))
        && after.is_some_and(|c| matches!(c, '\'' | '"' | '\u{2019}' | '\u{201D}'));
    quoted || matches!(before, Some('\\' | '@')) || matches!(after, Some('\\' | '@'))
}

/// The names a SQL Server login failure quotes: `Login failed for user 'x'.`,
/// `Logon failed for login 'x' due to trigger execution.`. Found by the
/// English words around them; [`quoted_names`] reads a message of a
/// localized server, when its error number says it is a login failure.
pub fn logins_in(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for marker in ["for user", "for login"] {
        let mut from = 0;
        while let Some(found) = find_ignoring_case(text, marker, from) {
            from = found + marker.len();
            let rest = text[from..].trim_start();
            if let Some((name, end)) = read_quoted(rest, false) {
                from = text.len() - rest.len() + end;
                names.push(name);
            }
        }
    }
    names
}

/// Every quoted name in `text`, the message of a login failure of a localized
/// server (`'x'`, `"x"`, `‘x’`, `“x”`). An opening quote has no letter or
/// digit before it: the apostrophe of `l'utilisateur` opens nothing. A name
/// is read as [`logins_in`] reads one, and where that finds no closing quote
/// the message is a login failure, which names one login: the name then ends
/// at the last quote of the quoted text, for a language that joins a word to
/// the closing quote with a letter this cannot tell from the rest of a name
/// (Turkish `'x'in`).
pub fn quoted_names(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut from = 0;
    for (at, c) in text.char_indices() {
        if at < from || closing_quote(c).is_none() {
            continue;
        }
        let in_word = text[..at]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        if in_word {
            continue;
        }
        if let Some((name, end)) = read_quoted(&text[at..], true) {
            names.push(name);
            from = at + end;
        }
    }
    names
}

fn closing_quote(open: char) -> Option<char> {
    match open {
        '\'' => Some('\''),
        '"' => Some('"'),
        '\u{2018}' => Some('\u{2019}'),
        '\u{201C}' => Some('\u{201D}'),
        _ => None,
    }
}

/// The name quoted at the start of `text` and where the quote closes. A name
/// can hold quotes of its own (`O'Brien`, `O'-Brien`), so a closing quote is
/// read from what follows it, in the way a message ends a quoted name: the end
/// of the text; sentence punctuation that ends there or is followed by a space
/// (`'.`, `',`, `')`); a space and then a word that does not start with a
/// capital (`'sa' due to ...`), where a capital would be the rest of a name
/// (`O' Brien`); or a character that joins a word to the quote without being
/// part of a Latin-script name (Korean `'x'에`, Japanese `'x'は`, Chinese
/// `'x'的`, and full-width punctuation `'x'。`). With `last_quote`, a text no
/// quote of which closes by these rules ends at its last quote.
fn read_quoted(text: &str, last_quote: bool) -> Option<(String, usize)> {
    let open = text.chars().next()?;
    let close = closing_quote(open)?;
    let start = open.len_utf8();
    let mut closings = text[start..]
        .char_indices()
        .filter(|(_, c)| *c == close)
        .map(|(at, c)| (start + at, start + at + c.len_utf8()));
    let (name_end, end) = closings
        .clone()
        .find(|&(_, end)| ends_a_quoted_name(&text[end..]))
        .or_else(|| last_quote.then(|| closings.next_back()).flatten())?;
    let name = &text[start..name_end];
    (!name.trim().is_empty()).then(|| (name.to_string(), end))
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
        // A particle or punctuation of a language written without spaces:
        // neither a Latin letter or digit, nor a cased letter, which could
        // continue the name.
        Some(c) => !c.is_ascii() && !c.is_uppercase() && !c.is_lowercase() && !c.is_numeric(),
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
            quoted_names("Fehler bei der Anmeldung für Benutzer 'CONTOSO\\alice'."),
            ["CONTOSO\\alice"]
        );
        assert!(quoted_names("no quotes here").is_empty());
    }

    /// A particle joined to the closing quote with no space (Korean's
    /// published 18456 text is `사용자 '%.*ls'에 ...`) does not hide the name.
    #[test]
    fn a_particle_joined_to_the_closing_quote_does_not_hide_the_name() {
        for (message, names) in [
            (
                "사용자 'CONTOSO\\alice'에 대한 로그인이 실패했습니다.",
                vec!["CONTOSO\\alice"],
            ),
            (
                "사용자 'CONTOSO\\alice' 에 대한 로그인이 실패했습니다.",
                vec!["CONTOSO\\alice"],
            ),
            ("사용자 'O'Brien'에 로그인하지 못했습니다.", vec!["O'Brien"]),
            (
                "ユーザー 'CONTOSO\\alice'のログインに失敗しました。",
                vec!["CONTOSO\\alice"],
            ),
            (
                "ユーザー 'CONTOSO\\alice' は ログインに失敗しました。",
                vec!["CONTOSO\\alice"],
            ),
            ("ユーザー 'CONTOSO\\alice'。", vec!["CONTOSO\\alice"]),
            ("用户 'CONTOSO\\alice'的登录失败。", vec!["CONTOSO\\alice"]),
            (
                "사용자 'alice'에 대한 로그인이 실패했습니다. 이유: 데이터베이스 'sales'를 열지 못했습니다.",
                vec!["alice", "sales"],
            ),
        ] {
            assert_eq!(quoted_names(message), names, "{message}");
        }
        let message = "사용자 'CONTOSO\\alice'에 대한 로그인이 실패했습니다.";
        let mut r = Redactor::new(false);
        for name in quoted_names(message) {
            r.name(Category::User, &name);
        }
        assert_eq!(
            r.text(message),
            "사용자 'user-1'에 대한 로그인이 실패했습니다."
        );
    }

    /// A login failure names one login: where a Latin letter follows its
    /// closing quote, which the rest of a name could be, the name ends at the
    /// last quote. An English message read by its own words is not given that
    /// latitude.
    #[test]
    fn a_login_failure_with_no_closing_by_the_rules_ends_at_its_last_quote() {
        assert_eq!(quoted_names("Login failed for user 'alice'in."), ["alice"]);
        assert!(logins_in("Login failed for user 'alice'in.").is_empty());
    }

    #[test]
    fn double_and_curly_quotes_open_a_name_too() {
        for (message, name) in [
            (
                "Login failed for user \"CONTOSO\\alice\".",
                "CONTOSO\\alice",
            ),
            ("Login failed for user ‘CONTOSO\\alice’.", "CONTOSO\\alice"),
            ("Login failed for user “CONTOSO\\alice”.", "CONTOSO\\alice"),
            ("Login failed for user \"al-ice\" (Reason: x).", "al-ice"),
            ("Logon failed for login “sa” due to a trigger.", "sa"),
            (
                "Ошибка входа пользователя \"CONTOSO\\alice\".",
                "CONTOSO\\alice",
            ),
            (
                "사용자 “CONTOSO\\alice”에 로그인하지 못했습니다.",
                "CONTOSO\\alice",
            ),
        ] {
            assert_eq!(quoted_names(message), [name], "{message}");
            if message.contains("for ") {
                assert_eq!(logins_in(message), [name], "{message}");
            }
        }
        // A curly apostrophe in a word opens nothing.
        assert!(quoted_names("Impossible d’ouvrir la base").is_empty());
        assert!(logins_in("Login failed for user \"\".").is_empty());
    }

    /// An apostrophe inside a word opens no quote, whatever the language.
    #[test]
    fn an_apostrophe_in_a_word_is_not_an_opening_quote() {
        assert_eq!(
            quoted_names("Échec de l'ouverture de session de l'utilisateur 'CONTOSO\\alice'."),
            ["CONTOSO\\alice"]
        );
        assert_eq!(
            quoted_names("Impossible d'ouvrir la base de données 'ventes' demandée."),
            ["ventes"]
        );
        let mut r = Redactor::new(false);
        for name in
            quoted_names("Échec de l'ouverture de session de l'utilisateur 'CONTOSO\\alice'.")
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
            assert_eq!(quoted_names(message), [name], "{message}");
        }
        let mut r = Redactor::new(false);
        for name in quoted_names("Login failed for user 'CONTOSO\\O'-Brien'.") {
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
