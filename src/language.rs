//! Which language a text is in, asked of macOS (NaturalLanguage), so nothing leaves the Mac.
#![allow(unsafe_code)] // One call to a class that no crate in use knows.

use std::collections::HashMap;

use objc2::msg_send;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyClass;
use objc2_foundation::{NSArray, NSString};

#[link(name = "NaturalLanguage", kind = "framework")]
unsafe extern "C" {}

/// About as many characters are looked at together. Fewer are often mistaken for a related language, and of a long
/// text only the beginning counts.
const PART: usize = 400;

/// The code of the language most of the lines are in, such as "de". `None` if there is too little text to say.
pub fn of<'a>(lines: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut votes = HashMap::<String, usize>::new();
    let mut part = String::new();
    for line in lines {
        part += line;
        part.push('\n');
        if part.len() >= PART {
            if let Some(code) = dominant(&part) {
                *votes.entry(code).or_default() += 1;
            }
            part.clear();
        }
    }
    votes.into_iter().max_by_key(|(_, n)| *n).map(|(code, _)| code)
}

/// The same for a few words such as a title, so it can be wrong.
pub fn guess(text: &str) -> Option<String> {
    dominant(text)
}

/// The first language of macOS.
pub fn mac_is_german() -> bool {
    let Some(class) = AnyClass::get(c"NSLocale") else { return false };
    autoreleasepool(|_| {
        // SAFETY: `+ (NSArray<NSString *> *)preferredLanguages`.
        let all: Option<Retained<NSArray<NSString>>> = unsafe { msg_send![class, preferredLanguages] };
        all.and_then(|all| all.firstObject()).is_some_and(|first| first.to_string().starts_with("de"))
    })
}

fn dominant(text: &str) -> Option<String> {
    let class = AnyClass::get(c"NLLanguageRecognizer")?;
    autoreleasepool(|_| {
        // SAFETY: `+ (nullable NLLanguage)dominantLanguageForString:(NSString *)string`; NLLanguage is an NSString.
        let code: Option<Retained<NSString>> =
            unsafe { msg_send![class, dominantLanguageForString: &*NSString::from_str(text)] };
        code.map(|c| c.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_language_of_most_of_the_text() {
        let german = "Wir ziehen am Montag auf den neuen Server um, danach prüfen wir die Bestellungen.";
        let english = "We move to the new server on Monday, and after that we check all of the orders.";
        let of = |de: usize, en: usize| of([german].repeat(de).into_iter().chain([english].repeat(en)));
        assert_eq!(of(10, 0).as_deref(), Some("de"));
        assert_eq!(of(20, 90).as_deref(), Some("en"));
        assert_eq!(of(90, 20).as_deref(), Some("de"));
        assert_eq!(of(0, 1), None, "too little to say");
    }
}
