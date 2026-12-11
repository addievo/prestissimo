//! Text folding shared by the search index, the search queries and the sort keys.
//!
//! Folding lowercases, strips diacritics ("Beyonce" with an accent becomes `beyonce`, "Motorhead"
//! with an umlaut becomes `motorhead`), joins apostrophes ("Don't" becomes `dont`) and turns every
//! other character that is not a letter or a digit into a single space. The output therefore
//! holds only lowercase ASCII letters and digits, lowercase non-ASCII letters and digits (CJK,
//! Cyrillic, Greek and so on) and single spaces between tokens, which is exactly what the FTS5
//! `ascii` tokenizer splits on: index and query tokenization can never disagree.

/// Folds `s` into a new string. See the module docs.
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    fold_into(s, &mut out);
    out
}

/// Appends the folded form of `s` to `out`, with no leading or trailing space.
pub fn fold_into(s: &str, out: &mut String) {
    let start = out.len();
    let mut pending_space = false;
    for c in s.chars() {
        if c.is_ascii() {
            if c.is_ascii_alphanumeric() {
                push_char(out, start, &mut pending_space, c.to_ascii_lowercase());
            } else if c != '\'' && c != '`' {
                pending_space = true;
            }
            continue;
        }
        if is_joiner(c) {
            continue;
        }
        if let Some(folded) = fold_non_ascii(c) {
            push_str(out, start, &mut pending_space, folded);
        } else if c.is_alphanumeric() {
            for l in c.to_lowercase() {
                if !is_joiner(l) {
                    push_char(out, start, &mut pending_space, l);
                }
            }
        } else {
            pending_space = true;
        }
    }
}

/// Folds `s` for the search index: the plain folded tokens, then extra tokens so a name can be
/// typed the way people type it:
///
/// - Every whitespace-separated word that punctuation split into several tokens, glued back
///   together: "AC/DC" is indexed as `ac dc acdc`, "R.E.M." as `r e m rem`, "Jay-Z" as
///   `jay z jayz`.
/// - The parts after an apostrophe inside a word, which the joined token hides: "O'Connor" is
///   indexed as `oconnor connor`, "D'Angelo" as `dangelo angelo`, "Rock'n'Roll" as
///   `rocknroll roll`. The part before the first apostrophe needs no token of its own (it is a
///   prefix of the joined token), and single letters and contraction endings (`'ll`, `'re`,
///   `'ve`) are skipped: they would only add noise.
pub fn fold_for_index(s: &str, out: &mut String) {
    out.clear();
    fold_into(s, out);
    let split = out.contains(' ');
    let apostrophe = s.chars().any(is_apostrophe);
    if !split && !apostrophe {
        return;
    }
    let mut extra = String::new();
    let mut part = String::new();
    for word in s.split_whitespace() {
        if split {
            let from = extra.len();
            fold_into(word, &mut extra);
            if extra[from..].contains(' ') {
                // Keep the pieces only as a glued token: drop the spaces.
                let pieces = extra.split_off(from);
                extra.extend(pieces.split(' '));
                extra.push(' ');
            } else {
                extra.truncate(from);
            }
        }
        if apostrophe && word.chars().any(is_apostrophe) {
            let mut after_text = false;
            for piece in word.split(is_apostrophe) {
                part.clear();
                fold_into(piece, &mut part);
                if !after_text {
                    // Up to the first part with letters: a prefix of the joined token.
                    after_text = !part.is_empty();
                    continue;
                }
                for token in part.split(' ') {
                    if token.chars().nth(1).is_some() && !matches!(token, "ll" | "re" | "ve") {
                        extra.push_str(token);
                        extra.push(' ');
                    }
                }
            }
        }
    }
    let extra = extra.trim_end();
    if !extra.is_empty() {
        out.push(' ');
        out.push_str(extra);
    }
}

/// Whether the folded words of `needle` appear, whole and in order, inside the folded `hay`
/// (`"queen"` is in `"queen david bowie"`, `"que"` is not). Both must be [`fold`] output.
pub(crate) fn contains_words(hay: &str, needle: &str) -> bool {
    if needle.is_empty() || needle.len() > hay.len() {
        return false;
    }
    let h = hay.as_bytes();
    let n = needle.len();
    // Word starts are at 0 and after a space, so slicing there is always on a char boundary.
    let mut start = 0;
    loop {
        if hay[start..].starts_with(needle) && (start + n == h.len() || h[start + n] == b' ') {
            return true;
        }
        match hay[start..].find(' ') {
            Some(space) if start + space + 1 + n <= h.len() => start += space + 1,
            _ => return false,
        }
    }
}

/// The apostrophes that folding joins words across.
#[inline]
fn is_apostrophe(c: char) -> bool {
    matches!(
        c,
        '\'' | '`'
            | '\u{2018}'
            | '\u{2019}'
            | '\u{201B}'
            | '\u{02BC}'
            | '\u{02B9}'
            | '\u{00B4}'
            | '\u{2032}'
            | '\u{FF07}'
    )
}

#[inline]
fn push_char(out: &mut String, start: usize, pending_space: &mut bool, c: char) {
    if *pending_space {
        if out.len() > start {
            out.push(' ');
        }
        *pending_space = false;
    }
    out.push(c);
}

#[inline]
fn push_str(out: &mut String, start: usize, pending_space: &mut bool, s: &str) {
    if *pending_space {
        if out.len() > start {
            out.push(' ');
        }
        *pending_space = false;
    }
    out.push_str(s);
}

/// Characters removed without splitting the token: apostrophes, combining marks, zero-width
/// joiners, soft hyphens and variation selectors.
#[inline]
fn is_joiner(c: char) -> bool {
    matches!(c,
        '\u{2018}' | '\u{2019}' | '\u{201B}' | '\u{02BC}' | '\u{02B9}' | '\u{00B4}' | '\u{2032}'
        | '\u{FF07}' | '\u{00AD}'
        | '\u{0300}'..='\u{036F}'
        | '\u{1AB0}'..='\u{1AFF}'
        | '\u{1DC0}'..='\u{1DFF}'
        | '\u{20D0}'..='\u{20FF}'
        | '\u{FE20}'..='\u{FE2F}'
        | '\u{200B}'..='\u{200F}'
        | '\u{2060}'..='\u{2064}'
        | '\u{FE00}'..='\u{FE0F}'
        | '\u{FEFF}')
}

/// Codes used by the tables below: a lowercase letter stands for itself, the uppercase codes for
/// the multi-letter foldings, `_` for "not a letter".
#[inline]
fn decode(code: u8) -> Option<&'static str> {
    const LETTERS: [&str; 26] = [
        "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r",
        "s", "t", "u", "v", "w", "x", "y", "z",
    ];
    match code {
        b'a'..=b'z' => Some(LETTERS[(code - b'a') as usize]),
        b'A' => Some("ae"),
        b'T' => Some("th"),
        b'S' => Some("ss"),
        b'J' => Some("ij"),
        b'O' => Some("oe"),
        _ => None,
    }
}

/// Concatenates table parts at compile time; the length check fails the build if a part is off.
const fn build<const N: usize>(parts: &[&[u8]]) -> [u8; N] {
    let mut out = [0u8; N];
    let mut n = 0;
    let mut p = 0;
    while p < parts.len() {
        let part = parts[p];
        let mut i = 0;
        while i < part.len() {
            out[n] = part[i];
            n += 1;
            i += 1;
        }
        p += 1;
    }
    assert!(n == N, "fold table length mismatch");
    out
}

/// U+00C0 to U+00FF (Latin-1 Supplement).
const LATIN1: [u8; 64] = build(&[
    b"aaaaaa", b"A", b"c", b"eeee", b"iiii", b"d", b"n", b"ooooo", b"_", b"o", b"uuuu", b"y",
    b"T", b"S", // U+00C0 to U+00DF
    b"aaaaaa", b"A", b"c", b"eeee", b"iiii", b"d", b"n", b"ooooo", b"_", b"o", b"uuuu", b"y",
    b"T", b"y", // U+00E0 to U+00FF
]);

/// U+0100 to U+017F (Latin Extended-A).
const LATIN_EXT_A: [u8; 128] = build(&[
    b"aaaaaa",       // U+0100 to U+0105
    b"cccccccc",     // U+0106 to U+010D
    b"dddd",         // U+010E to U+0111
    b"eeeeeeeeee",   // U+0112 to U+011B
    b"gggggggg",     // U+011C to U+0123
    b"hhhh",         // U+0124 to U+0127
    b"iiiiiiiiii",   // U+0128 to U+0131
    b"JJ",           // U+0132 to U+0133
    b"jj",           // U+0134 to U+0135
    b"kkk",          // U+0136 to U+0138
    b"llllllllll",   // U+0139 to U+0142
    b"nnnnnnnnn",    // U+0143 to U+014B
    b"oooooo",       // U+014C to U+0151
    b"OO",           // U+0152 to U+0153
    b"rrrrrr",       // U+0154 to U+0159
    b"ssssssss",     // U+015A to U+0161
    b"tttttt",       // U+0162 to U+0167
    b"uuuuuuuuuuuu", // U+0168 to U+0173
    b"ww",           // U+0174 to U+0175
    b"yyy",          // U+0176 to U+0178
    b"zzzzzz",       // U+0179 to U+017E
    b"s",            // U+017F
]);

/// U+1E00 to U+1EFF (Latin Extended Additional, including Vietnamese).
const LATIN_EXT_ADDITIONAL: [u8; 256] = build(&[
    b"aa", b"bbbbbb", b"cc", b"dddddddddd", b"eeeeeeeeee", b"ff", b"gg", b"hhhhhhhhhh", b"iiii",
    b"kkkkkk", b"llllllll", b"mmmmmm", b"nnnnnnnn", b"oooooooo", b"pppp", b"rrrrrrrr",
    b"ssssssssss", b"tttttttt", b"uuuuuuuuuu", b"vvvv", b"wwwwwwwwww", b"xxxx", b"yy",
    b"zzzzzz",                   // U+1E00 to U+1E95
    b"htwyasssSd",               // U+1E96 to U+1E9F
    b"aaaaaaaaaaaaaaaaaaaaaaaa", // U+1EA0 to U+1EB7
    b"eeeeeeeeeeeeeeee",         // U+1EB8 to U+1EC7
    b"iiii",                     // U+1EC8 to U+1ECB
    b"oooooooooooooooooooooooo", // U+1ECC to U+1EE3
    b"uuuuuuuuuuuuuu",           // U+1EE4 to U+1EF1
    b"yyyyyyyy",                 // U+1EF2 to U+1EF9
    b"llvvyy",                   // U+1EFA to U+1EFF
]);

/// The folded form of one non-ASCII character, when it has one.
fn fold_non_ascii(c: char) -> Option<&'static str> {
    let u = c as u32;
    match u {
        0x00C0..=0x00FF => decode(LATIN1[(u - 0xC0) as usize]),
        0x0100..=0x017F => decode(LATIN_EXT_A[(u - 0x100) as usize]),
        0x0180..=0x024F => latin_ext_b(c),
        0x1E00..=0x1EFF => decode(LATIN_EXT_ADDITIONAL[(u - 0x1E00) as usize]),
        // Fullwidth digits and letters.
        0xFF10..=0xFF19 => decode_digit((u - 0xFF10) as u8),
        0xFF21..=0xFF3A => decode(b'a' + (u - 0xFF21) as u8),
        0xFF41..=0xFF5A => decode(b'a' + (u - 0xFF41) as u8),
        _ => match c {
            // Greek tonos and dialytika, final sigma.
            'ά' | 'Ά' => Some("α"),
            'έ' | 'Έ' => Some("ε"),
            'ή' | 'Ή' => Some("η"),
            'ί' | 'Ί' | 'ϊ' | 'Ϊ' | 'ΐ' => Some("ι"),
            'ό' | 'Ό' => Some("ο"),
            'ύ' | 'Ύ' | 'ϋ' | 'Ϋ' | 'ΰ' => Some("υ"),
            'ώ' | 'Ώ' => Some("ω"),
            'ς' => Some("σ"),
            // Cyrillic yo.
            'ё' | 'Ё' => Some("е"),
            // Ligatures.
            'ﬀ' => Some("ff"),
            'ﬁ' => Some("fi"),
            'ﬂ' => Some("fl"),
            'ﬃ' => Some("ffi"),
            'ﬄ' => Some("ffl"),
            'ﬅ' | 'ﬆ' => Some("st"),
            _ => None,
        },
    }
}

fn decode_digit(d: u8) -> Option<&'static str> {
    const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
    DIGITS.get(d as usize).copied()
}

/// The letters of Latin Extended-B that carry a diacritic on a basic Latin letter.
fn latin_ext_b(c: char) -> Option<&'static str> {
    Some(match c {
        'ƀ' | 'Ɓ' | 'Ƃ' | 'ƃ' => "b",
        'Ƈ' | 'ƈ' => "c",
        'Ɖ' | 'Ɗ' => "d",
        'Ƒ' | 'ƒ' => "f",
        'Ɠ' => "g",
        'Ɨ' => "i",
        'Ƙ' | 'ƙ' => "k",
        'ƚ' => "l",
        'Ɲ' | 'ƞ' => "n",
        'Ɵ' | 'Ơ' | 'ơ' => "o",
        'Ƥ' | 'ƥ' => "p",
        'ƫ' | 'Ƭ' | 'ƭ' | 'Ʈ' => "t",
        'Ư' | 'ư' => "u",
        'Ʋ' => "v",
        'Ƴ' | 'ƴ' => "y",
        'Ƶ' | 'ƶ' => "z",
        'Ǆ' | 'ǅ' | 'ǆ' | 'Ǳ' | 'ǲ' | 'ǳ' => "dz",
        'Ǉ' | 'ǈ' | 'ǉ' => "lj",
        'Ǌ' | 'ǋ' | 'ǌ' => "nj",
        'Ǎ' | 'ǎ' | 'Ǟ' | 'ǟ' | 'Ǡ' | 'ǡ' | 'Ǻ' | 'ǻ' => "a",
        'Ǣ' | 'ǣ' | 'Ǽ' | 'ǽ' => "ae",
        'Ǐ' | 'ǐ' => "i",
        'Ǒ' | 'ǒ' | 'Ǫ' | 'ǫ' | 'Ǭ' | 'ǭ' | 'Ǿ' | 'ǿ' => "o",
        'Ǔ'..='ǜ' => "u",
        'Ǥ' | 'ǥ' | 'Ǧ' | 'ǧ' | 'Ǵ' | 'ǵ' => "g",
        'Ǩ' | 'ǩ' => "k",
        'ǰ' => "j",
        'Ǹ' | 'ǹ' => "n",
        '\u{0200}'..='\u{0203}' | 'Ȧ' | 'ȧ' => "a",
        '\u{0204}'..='\u{0207}' | 'Ȩ' | 'ȩ' => "e",
        '\u{0208}'..='\u{020B}' => "i",
        '\u{020C}'..='\u{020F}' | '\u{022A}'..='\u{0231}' => "o",
        '\u{0210}'..='\u{0213}' => "r",
        '\u{0214}'..='\u{0217}' => "u",
        'Ș' | 'ș' => "s",
        'Ț' | 'ț' => "t",
        'Ȟ' | 'ȟ' => "h",
        'Ȳ' | 'ȳ' => "y",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_case_diacritics_and_punctuation() {
        assert_eq!(fold("Beyonc\u{e9}"), "beyonce");
        assert_eq!(fold("BEYONC\u{c9}"), "beyonce");
        assert_eq!(fold("Beyonce\u{301}"), "beyonce");
        assert_eq!(fold("Mot\u{f6}rhead"), "motorhead");
        assert_eq!(fold("Sigur R\u{f3}s"), "sigur ros");
        assert_eq!(fold("Bj\u{f6}rk"), "bjork");
        assert_eq!(fold("Don't Stop"), "dont stop");
        assert_eq!(fold("Don\u{2019}t Stop"), "dont stop");
        assert_eq!(fold("  Hello,   World!  "), "hello world");
        assert_eq!(fold("AC/DC"), "ac dc");
        assert_eq!(fold("\u{141}ukasz Dvo\u{159}\u{e1}k"), "lukasz dvorak");
        assert_eq!(fold("Stra\u{df}e"), "strasse");
        assert_eq!(fold("\u{c6}on S\u{f8}ren"), "aeon soren");
        assert_eq!(fold("Ti\u{1ebf}ng Vi\u{1ec7}t"), "tieng viet");
        assert_eq!(fold("\u{6771}\u{4eac}\u{4e8b}\u{5909}"), "\u{6771}\u{4eac}\u{4e8b}\u{5909}");
        assert_eq!(fold("\u{41a}\u{438}\u{43d}\u{43e}"), "\u{43a}\u{438}\u{43d}\u{43e}");
        assert_eq!(fold("!!! ... ---"), "");
        assert_eq!(fold(""), "");
    }

    #[test]
    fn tables_are_aligned() {
        // Spot checks on each table boundary.
        assert_eq!(fold_non_ascii('\u{c0}'), Some("a"));
        assert_eq!(fold_non_ascii('\u{d7}'), None);
        assert_eq!(fold_non_ascii('\u{ff}'), Some("y"));
        assert_eq!(fold_non_ascii('\u{100}'), Some("a"));
        assert_eq!(fold_non_ascii('\u{133}'), Some("ij"));
        assert_eq!(fold_non_ascii('\u{142}'), Some("l"));
        assert_eq!(fold_non_ascii('\u{153}'), Some("oe"));
        assert_eq!(fold_non_ascii('\u{17e}'), Some("z"));
        assert_eq!(fold_non_ascii('\u{17f}'), Some("s"));
        assert_eq!(fold_non_ascii('\u{1e95}'), Some("z"));
        assert_eq!(fold_non_ascii('\u{1e9e}'), Some("ss"));
        assert_eq!(fold_non_ascii('\u{1ea0}'), Some("a"));
        assert_eq!(fold_non_ascii('\u{1eb7}'), Some("a"));
        assert_eq!(fold_non_ascii('\u{1eb8}'), Some("e"));
        assert_eq!(fold_non_ascii('\u{1ec7}'), Some("e"));
        assert_eq!(fold_non_ascii('\u{1ecb}'), Some("i"));
        assert_eq!(fold_non_ascii('\u{1ecc}'), Some("o"));
        assert_eq!(fold_non_ascii('\u{1ee3}'), Some("o"));
        assert_eq!(fold_non_ascii('\u{1ef1}'), Some("u"));
        assert_eq!(fold_non_ascii('\u{1ef9}'), Some("y"));
    }

    #[test]
    fn index_form_glues_split_words() {
        let mut out = String::new();
        fold_for_index("AC/DC", &mut out);
        assert_eq!(out, "ac dc acdc");
        fold_for_index("R.E.M.", &mut out);
        assert_eq!(out, "r e m rem");
        fold_for_index("Jay-Z & Kanye West", &mut out);
        assert_eq!(out, "jay z kanye west jayz");
        fold_for_index("Plain Words", &mut out);
        assert_eq!(out, "plain words");
    }

    #[test]
    fn index_form_adds_the_parts_after_an_apostrophe() {
        let mut out = String::new();
        fold_for_index("Sinead O'Connor", &mut out);
        assert_eq!(out, "sinead oconnor connor");
        fold_for_index("D\u{2019}Angelo", &mut out);
        assert_eq!(out, "dangelo angelo");
        fold_for_index("Rock'n'Roll Train", &mut out);
        assert_eq!(out, "rocknroll train roll");
        // Contractions, single letters and leading or trailing apostrophes add nothing.
        fold_for_index("Don't Stop Believin'", &mut out);
        assert_eq!(out, "dont stop believin");
        fold_for_index("We're I'll You've It's 'Til", &mut out);
        assert_eq!(out, "were ill youve its til");
        // Both rules on one word.
        fold_for_index("O'Brien-Smith", &mut out);
        assert_eq!(out, "obrien smith obriensmith brien smith");
    }

    #[test]
    fn contains_words_matches_whole_words_in_order() {
        assert!(contains_words("queen david bowie", "queen"));
        assert!(contains_words("queen david bowie", "david bowie"));
        assert!(contains_words("queen david bowie", "bowie"));
        assert!(contains_words("queen", "queen"));
        assert!(!contains_words("queen david bowie", "que"));
        assert!(!contains_words("queen david bowie", "bowie david"));
        assert!(!contains_words("queens", "queen"));
        assert!(!contains_words("xab ab", "b ab"));
        assert!(contains_words("xab ab ab", "ab ab"));
        assert!(!contains_words("queen", ""));
        assert!(!contains_words("", "queen"));
        assert!(contains_words("\u{6771}\u{4eac} x", "x"));
    }
}
