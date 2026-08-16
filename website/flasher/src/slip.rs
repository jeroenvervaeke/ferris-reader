use crate::FlashResult;

const FRAME_END: u8 = 0xc0;
const FRAME_ESCAPE: u8 = 0xdb;
const ESCAPED_END: u8 = 0xdc;
const ESCAPED_ESCAPE: u8 = 0xdd;

pub(crate) fn encode_frame(bytes: &[u8]) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(bytes.len() + 2);
    encoded.push(FRAME_END);
    for byte in bytes {
        match *byte {
            FRAME_END => encoded.extend([FRAME_ESCAPE, ESCAPED_END]),
            FRAME_ESCAPE => encoded.extend([FRAME_ESCAPE, ESCAPED_ESCAPE]),
            value => encoded.push(value),
        }
    }
    encoded.push(FRAME_END);
    encoded
}

pub(crate) fn take_frame(stream: &mut Vec<u8>) -> FlashResult<Option<Vec<u8>>> {
    loop {
        let Some(start) = stream.iter().position(|byte| *byte == FRAME_END) else {
            stream.clear();
            return Ok(None);
        };
        if start > 0 {
            stream.drain(..start);
        }
        let Some(relative_end) = stream[1..].iter().position(|byte| *byte == FRAME_END) else {
            return Ok(None);
        };
        let end = relative_end + 1;
        let escaped = stream[1..end].to_vec();
        stream.drain(..=end);
        if escaped.is_empty() {
            continue;
        }

        let mut decoded = Vec::with_capacity(escaped.len());
        let mut index = 0;
        while index < escaped.len() {
            if escaped[index] != FRAME_ESCAPE {
                decoded.push(escaped[index]);
                index += 1;
                continue;
            }
            if index + 1 >= escaped.len() {
                return Err("The reader returned a truncated serial frame.".into());
            }
            decoded.push(match escaped[index + 1] {
                ESCAPED_END => FRAME_END,
                ESCAPED_ESCAPE => FRAME_ESCAPE,
                _ => return Err("The reader returned an invalid serial frame.".into()),
            });
            index += 2;
        }
        return Ok(Some(decoded));
    }
}
