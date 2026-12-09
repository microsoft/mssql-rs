// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Generate connection options with a known first MARS value, not arbitrary connection targets.

#![cfg_attr(not(test), no_main)]

use mssqlodbc::fuzz_support::mars::parse_mars_keyword;

fn exercise(data: &[u8]) {
    let mut input = String::from("Server=fixture");
    let mut first = None;
    let mut warning = false;
    for &op in data.iter().take(16) {
        input.push_str(if op & 64 == 0 { ";" } else { ";;  " });
        let value = match op & 7 {
            0 => ("yEs", Ok(true)),
            1 => ("NO", Ok(false)),
            2 => ("true", Err("true")),
            3 => ("1", Err("1")),
            4 => (" yes", Err(" yes")),
            5 => ("Yes ", Err("Yes ")),
            6 => {
                input.push_str("APP={a;MARS_Connection=Yes}");
                continue;
            }
            _ => {
                input.push_str("MARS_ConnectionX=Yes");
                warning = true;
                continue;
            }
        };
        first.get_or_insert(value.1);
        input.push_str(
            [
                "MARS_Connection=",
                "mars_connection=",
                "mArS_cOnNeCtIoN=",
                "MARS_CONNECTION=",
            ][usize::from((op >> 3) & 3)],
        );
        if op & 32 != 0 {
            input.push('{');
        }
        input.push_str(value.0);
        if op & 32 != 0 {
            input.push('}');
        }
    }

    let result = parse_mars_keyword(&input);
    match first.transpose() {
        Ok(expected) => {
            let (actual, warned, canonical) = result.unwrap();
            assert_eq!((actual, warned), (expected, warning), "{input}");
            let (rendered, warned, _) = parse_mars_keyword(&canonical).unwrap();
            assert_eq!((rendered, warned), (expected, false), "{canonical}");
        }
        Err(value) => assert_eq!(
            result.unwrap_err(),
            ("mars_connection".into(), value.into())
        ),
    }
}

#[cfg(not(test))]
libfuzzer_sys::fuzz_target!(|data: &[u8]| exercise(data));

#[cfg(test)]
#[test]
fn retained_options() {
    exercise(include_bytes!(
        "../seeds/fuzz_mars_keyword/quoted-first-yes"
    ));
    exercise(include_bytes!("../seeds/fuzz_mars_keyword/quoted-first-no"));
    exercise(include_bytes!(
        "../seeds/fuzz_mars_keyword/invalid-before-valid"
    ));
    exercise(include_bytes!("../seeds/fuzz_mars_keyword/decoys-only"));
}

#[cfg(test)]
#[test]
fn generated_duplicates() {
    for op in 0..=u8::MAX {
        exercise(&[op, op ^ 1, op ^ 32]);
    }
}
