//! ITU Morse code lookup and input normalization.

/// Look up the dot/dash Morse sequence for a single character (case-insensitive).
pub fn morse_code(ch: char) -> Option<&'static str> {
    let c = ch.to_ascii_uppercase();
    Some(match c {
        'A' => ".-",
        'B' => "-...",
        'C' => "-.-.",
        'D' => "-..",
        'E' => ".",
        'F' => "..-.",
        'G' => "--.",
        'H' => "....",
        'I' => "..",
        'J' => ".---",
        'K' => "-.-",
        'L' => ".-..",
        'M' => "--",
        'N' => "-.",
        'O' => "---",
        'P' => ".--.",
        'Q' => "--.-",
        'R' => ".-.",
        'S' => "...",
        'T' => "-",
        'U' => "..-",
        'V' => "...-",
        'W' => ".--",
        'X' => "-..-",
        'Y' => "-.--",
        'Z' => "--..",
        '0' => "-----",
        '1' => ".----",
        '2' => "..---",
        '3' => "...--",
        '4' => "....-",
        '5' => ".....",
        '6' => "-....",
        '7' => "--...",
        '8' => "---..",
        '9' => "----.",
        '.' => ".-.-.-",
        ',' => "--..--",
        '?' => "..--..",
        '/' => "-..-.",
        '@' => ".--.-.",
        '=' => "-...-",
        '(' => "-.--.",
        ')' => "-.--.-",
        '-' => "-....-",
        '+' => ".-.-.",
        ':' => "---...",
        ';' => "-.-.-.",
        '"' => ".-..-.",
        '\'' => ".----.",
        '!' => "-.-.--",
        '&' => ".-...",
        _ => return None,
    })
}

/// Decode a dot/dash Morse sequence (e.g. `"-.-."`) back into its character (`Some('C')`).
pub fn decode_morse(code: &str) -> Option<char> {
    Some(match code {
        ".-" => 'A',
        "-..." => 'B',
        "-.-." => 'C',
        "-.." => 'D',
        "." => 'E',
        "..-." => 'F',
        "--." => 'G',
        "...." => 'H',
        ".." => 'I',
        ".---" => 'J',
        "-.-" => 'K',
        ".-.." => 'L',
        "--" => 'M',
        "-." => 'N',
        "---" => 'O',
        ".--." => 'P',
        "--.-" => 'Q',
        ".-." => 'R',
        "..." => 'S',
        "-" => 'T',
        "..-" => 'U',
        "...-" => 'V',
        ".--" => 'W',
        "-..-" => 'X',
        "-.--" => 'Y',
        "--.." => 'Z',
        "-----" => '0',
        ".----" => '1',
        "..---" => '2',
        "...--" => '3',
        "....-" => '4',
        "....." => '5',
        "-...." => '6',
        "--..." => '7',
        "---.." => '8',
        "----." => '9',
        ".-.-.-" => '.',
        "--..--" => ',',
        "..--.." => '?',
        "-..-." => '/',
        ".--.-." => '@',
        "-...-" => '=',
        "-.--." => '(',
        "-.--.-" => ')',
        "-....-" => '-',
        ".-.-." => '+',
        "---..." => ':',
        "-.-.-." => ';',
        ".-..-." => '"',
        ".----." => '\'',
        "-.-.--" => '!',
        ".-..." => '&',
        _ => return None,
    })
}

/// Normalize a single character for Morse transmission.
/// Returns `Some(' ')` for whitespace, `Some(UPPER)` for supported Morse chars, `None` otherwise.
pub fn normalize_char(ch: char) -> Option<char> {
    if ch == ' ' {
        return Some(' ');
    }
    let upper = ch.to_ascii_uppercase();
    morse_code(upper).map(|_| upper)
}

/// Returns true if `ch` is a valid Morse character or ASCII space.
pub fn is_supported_char(ch: char) -> bool {
    normalize_char(ch).is_some()
}

/// Normalize a batch message: trims outer whitespace, collapses internal whitespace runs
/// to a single `' '`, uppercases ASCII letters, and drops unsupported characters.
pub fn normalize_batch(text: &str) -> Vec<char> {
    let mut out = Vec::new();
    let mut pending_space = false;

    for word in text.split_whitespace() {
        let mut word_has_chars = false;
        for ch in word.chars() {
            let Some(norm) = normalize_char(ch) else {
                continue;
            };
            if norm == ' ' {
                continue;
            }
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(norm);
            word_has_chars = true;
        }
        if word_has_chars {
            pending_space = true;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn morse_lookup_case_insensitive() {
        assert_eq!(morse_code('a'), Some(".-"));
        assert_eq!(morse_code('A'), Some(".-"));
        assert_eq!(morse_code('7'), Some("--..."));
        assert_eq!(morse_code('/'), Some("-..-."));
        assert_eq!(morse_code('$'), None);
        assert_eq!(decode_morse("-.-."), Some('C'));
        assert_eq!(decode_morse("--.-"), Some('Q'));
        assert_eq!(decode_morse("........"), None);
    }

    #[test]
    fn normalize_batch_trims_and_collapses() {
        let chars: String = normalize_batch("  cq   de  bg1xxx/p  ").into_iter().collect();
        assert_eq!(chars, "CQ DE BG1XXX/P");

        let chars2: String = normalize_batch("  $$$  cq  $$$  ").into_iter().collect();
        assert_eq!(chars2, "CQ");

        assert!(normalize_batch("   $$$  ").is_empty());
    }
}
