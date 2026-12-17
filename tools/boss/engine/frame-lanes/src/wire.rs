//! The framing itself.
//!
//! Every unit is one newline-terminated line, so a reader that splits on
//! newlines still works; the first byte says what the line is. JSON text never
//! contains a raw newline, so a frame can be cut at any byte.
//!
//! | first byte | unit                                                     |
//! |------------|----------------------------------------------------------|
//! | `{`        | a whole ordered frame, exactly as without interleaving   |
//! | `+`        | a fragment of the one ordered frame in progress          |
//! | `=`        | the last fragment of that frame                          |
//! | `!`        | a whole frame that overtakes the ordered lane            |
//!
//! In the other direction the app may send [`BulkFlow`] control lines, which
//! are not requests and get no reply.

/// Capability id the app registers when it can read interleaved units.
pub const CAPABILITY: &str = "interleaved_frames_v1";

/// Payload bytes in one fragment, and so the most ordered data an overtaking
/// frame waits behind in the writer.
pub const MAX_FRAGMENT_BYTES: usize = 64 * 1024;

const OVERTAKING: u8 = b'!';
const FRAGMENT: u8 = b'+';
const LAST_FRAGMENT: u8 = b'=';

/// The app's request to stop or restart the ordered lane. The app sends
/// [`BulkFlow::Hold`] when its undecoded backlog reaches its bound. It cannot
/// simply stop reading the socket as it did before interleaving, because that
/// would also stop the overtaking frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkFlow {
    Hold,
    Release,
}

impl BulkFlow {
    /// Recognise a control line. `None` means the line is an ordinary request.
    pub fn parse(line: &str) -> Option<Self> {
        match line {
            "~hold" => Some(Self::Hold),
            "~release" => Some(Self::Release),
            _ => None,
        }
    }
}

/// Encode a whole overtaking frame into `unit`, replacing its contents.
pub fn encode_overtaking(json: &str, unit: &mut Vec<u8>) {
    encode(Some(OVERTAKING), json.as_bytes(), unit);
}

fn encode(marker: Option<u8>, bytes: &[u8], unit: &mut Vec<u8>) {
    unit.clear();
    unit.extend(marker);
    unit.extend_from_slice(bytes);
    unit.push(b'\n');
}

/// Cuts one ordered frame into the units to write.
pub struct Fragments<'a> {
    rest: &'a [u8],
    max_bytes: usize,
    whole: bool,
}

impl<'a> Fragments<'a> {
    pub fn new(json: &'a str, max_bytes: usize) -> Self {
        assert!(max_bytes > 0, "a fragment must carry at least one byte");
        Self {
            rest: json.as_bytes(),
            max_bytes,
            whole: json.len() <= max_bytes,
        }
    }

    /// Encode the next unit into `unit`, replacing its contents. Returns
    /// `false` once the frame is complete.
    pub fn next_unit(&mut self, unit: &mut Vec<u8>) -> bool {
        if self.rest.is_empty() {
            return false;
        }
        let (bytes, rest) = self.rest.split_at(self.rest.len().min(self.max_bytes));
        let marker = match (self.whole, rest.is_empty()) {
            (true, _) => None,
            (false, true) => Some(LAST_FRAGMENT),
            (false, false) => Some(FRAGMENT),
        };
        encode(marker, bytes, unit);
        self.rest = rest;
        true
    }
}

/// The lane a reassembled frame arrived on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    Ordered,
    Overtaking,
}

/// Reads units back into frames. The app has its own implementation in Swift;
/// this one lets engine tests read what the engine writes.
#[derive(Default)]
pub struct Reassembler {
    partial: Vec<u8>,
}

impl Reassembler {
    /// Feed one line without its newline. Returns the frame it completes.
    pub fn push(&mut self, unit: &[u8]) -> Option<(Lane, Vec<u8>)> {
        match unit.split_first()? {
            (&OVERTAKING, json) => Some((Lane::Overtaking, json.to_vec())),
            (&FRAGMENT, bytes) => {
                self.partial.extend_from_slice(bytes);
                None
            }
            (&LAST_FRAGMENT, bytes) => {
                self.partial.extend_from_slice(bytes);
                Some((Lane::Ordered, std::mem::take(&mut self.partial)))
            }
            _ => Some((Lane::Ordered, unit.to_vec())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(json: &str, max_bytes: usize) -> Vec<Vec<u8>> {
        let mut fragments = Fragments::new(json, max_bytes);
        let mut unit = Vec::new();
        std::iter::from_fn(|| fragments.next_unit(&mut unit).then(|| unit.clone())).collect()
    }

    fn line(unit: &[u8]) -> &[u8] {
        let (newline, rest) = unit.split_last().expect("unit");
        assert_eq!(*newline, b'\n');
        assert!(!rest.contains(&b'\n'));
        rest
    }

    #[test]
    fn a_frame_survives_any_cut_even_inside_a_character() {
        let json = r#"{"name":"caf\u00e9 – 長い名前","n":[1,2,3]}"#;
        for max_bytes in 1..=json.len() + 1 {
            let units = units(json, max_bytes);
            assert_eq!(units.len(), json.len().div_ceil(max_bytes));
            let mut reader = Reassembler::default();
            let frames: Vec<_> = units.iter().filter_map(|unit| reader.push(line(unit))).collect();
            assert_eq!(
                frames,
                [(Lane::Ordered, json.as_bytes().to_vec())],
                "cut at {max_bytes}"
            );
        }
    }

    #[test]
    fn a_frame_that_fits_is_written_as_before() {
        assert_eq!(units("{}", 2), [b"{}\n".to_vec()]);
    }

    #[test]
    fn an_overtaking_frame_between_fragments_leaves_both_intact() {
        let mut overtaking = Vec::new();
        encode_overtaking(r#"{"small":1}"#, &mut overtaking);
        let mut lines = units(r#"{"big":"0123456789"}"#, 8);
        lines.insert(1, overtaking);

        let mut reader = Reassembler::default();
        let frames: Vec<_> = lines.iter().filter_map(|unit| reader.push(line(unit))).collect();
        assert_eq!(
            frames,
            [
                (Lane::Overtaking, br#"{"small":1}"#.to_vec()),
                (Lane::Ordered, br#"{"big":"0123456789"}"#.to_vec()),
            ]
        );
    }

    #[test]
    fn only_exact_control_lines_are_flow_control() {
        assert_eq!(BulkFlow::parse("~hold"), Some(BulkFlow::Hold));
        assert_eq!(BulkFlow::parse("~release"), Some(BulkFlow::Release));
        assert_eq!(BulkFlow::parse(r#"{"request_id":"1"}"#), None);
        assert_eq!(BulkFlow::parse("~holding"), None);
    }
}
