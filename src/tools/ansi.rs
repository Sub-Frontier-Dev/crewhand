//! Removes the control sequences of terminals from the output of commands: colours, cursor moves,
//! titles and links. A model reads them as noise, and a pattern that it searches for does not
//! match a word with a colour code inside. One `Strip` sees all writes of a command, so a sequence
//! that two writes split is still removed.

/// The most bytes of one string sequence (a title, a link) before the filter gives up on its end.
/// A lone escape byte then cannot swallow the rest of the output.
const MOST_STRING: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Text,
    Escape,
    /// After the bytes of an escape that pick a character set or a mode, before its last byte.
    Intermediate,
    /// In a control sequence: `ESC [`, its parameters and its last byte.
    Control,
    /// In a string sequence such as `ESC ]`, which ends with a bell or with `ESC \`.
    Str,
    StrEscape,
}

pub(super) struct Strip {
    state: State,
    string_bytes: usize,
}

impl Default for Strip {
    fn default() -> Strip {
        Strip { state: State::Text, string_bytes: 0 }
    }
}

const ESC: u8 = 0x1b;
const BELL: u8 = 0x07;

impl Strip {
    pub(super) fn filter(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len());
        for &byte in data {
            self.state = match self.state {
                State::Text if byte == ESC => State::Escape,
                State::Text => {
                    out.push(byte);
                    State::Text
                }
                State::Escape => match byte {
                    b'[' => State::Control,
                    b']' | b'P' | b'X' | b'^' | b'_' => {
                        self.string_bytes = 0;
                        State::Str
                    }
                    0x20..=0x2f => State::Intermediate,
                    _ => State::Text,
                },
                State::Intermediate if (0x20..=0x2f).contains(&byte) => State::Intermediate,
                State::Intermediate => State::Text,
                State::Control if (0x40..=0x7e).contains(&byte) => State::Text,
                State::Control => State::Control,
                State::Str | State::StrEscape if byte == BELL => State::Text,
                State::StrEscape if byte == b'\\' => State::Text,
                State::Str | State::StrEscape if byte == ESC => State::StrEscape,
                State::Str | State::StrEscape => {
                    self.string_bytes += 1;
                    if self.string_bytes > MOST_STRING { State::Text } else { State::Str }
                }
            };
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stripped(parts: &[&str]) -> String {
        let mut strip = Strip::default();
        let bytes: Vec<u8> = parts.iter().flat_map(|p| strip.filter(p.as_bytes())).collect();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn control_sequences_go_and_text_stays() {
        assert_eq!(stripped(&["\x1b[1;31mred\x1b[0m plain"]), "red plain");
        assert_eq!(stripped(&["a\x1b[2Kb\x1b[10;5Hc"]), "abc", "cursor and line moves");
        assert_eq!(stripped(&["\x1b]0;title\x07x \x1b]8;;http://a\x1b\\link\x1b]8;;\x1b\\"]), "x link", "a title and a link");
        assert_eq!(stripped(&["\x1b(Bset\x1b=keys\x1b>"]), "setkeys", "a character set and keypad modes");
        assert_eq!(stripped(&["\x1b[3", "2mgreen\x1b", "[0m"]), "green", "a sequence split over writes");
        assert_eq!(stripped(&["ü ✓ tab\tline\n"]), "ü ✓ tab\tline\n", "text and its other control bytes stay");
        let endless = format!("\x1b]{}after", "x".repeat(MOST_STRING + 10));
        assert!(stripped(&[&endless]).ends_with("after"), "an unfinished string sequence ends at a bound");
    }
}
