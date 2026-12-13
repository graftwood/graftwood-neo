//! Git pkt-line encoder/decoder and sideband-64k framing.

use gw_core::{GwError, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PktLine<'a> {
    Flush,       // 0000
    Delim,       // 0001
    ResponseEnd, // 0002
    Data(&'a [u8]),
}

/// Encodes a data payload as a Git pkt-line (`4-hex-len + payload`).
pub fn write_pkt(out: &mut Vec<u8>, data: &[u8]) {
    let total = data.len() + 4;
    let header = format!("{total:04x}");
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(data);
}

pub fn write_flush(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0000");
}

pub fn write_delim(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0001");
}

/// Encodes `payload` into sideband-64k pkt-line chunks on `channel` (1=pack, 2=progress, 3=err).
pub fn write_sideband(out: &mut Vec<u8>, channel: u8, payload: &[u8]) {
    const MAX_CHUNK: usize = 65515;
    for chunk in payload.chunks(MAX_CHUNK) {
        let total = chunk.len() + 5;
        let header = format!("{total:04x}");
        out.extend_from_slice(header.as_bytes());
        out.push(channel);
        out.extend_from_slice(chunk);
    }
}

/// Reads a single pkt-line from `buf` starting at `*pos`, advancing `*pos`.
pub fn read_pkt<'a>(buf: &'a [u8], pos: &mut usize) -> Result<Option<PktLine<'a>>> {
    if *pos >= buf.len() {
        return Ok(None);
    }
    if *pos + 4 > buf.len() {
        return Err(GwError::Storage("truncated pkt-line length header".into()));
    }
    let len_str = std::str::from_utf8(&buf[*pos..*pos + 4])
        .map_err(|_| GwError::Storage("non-UTF8 pkt-line length".into()))?;
    let len = usize::from_str_radix(len_str, 16)
        .map_err(|_| GwError::Storage(format!("invalid pkt-line hex length: {len_str}")))?;
    *pos += 4;

    match len {
        0 => Ok(Some(PktLine::Flush)),
        1 => Ok(Some(PktLine::Delim)),
        2 => Ok(Some(PktLine::ResponseEnd)),
        3 => Err(GwError::Storage("invalid pkt-line length 0003".into())),
        n => {
            let payload_len = n - 4;
            if *pos + payload_len > buf.len() {
                return Err(GwError::Storage("truncated pkt-line payload".into()));
            }
            let data = &buf[*pos..*pos + payload_len];
            *pos += payload_len;
            Ok(Some(PktLine::Data(data)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_pktlines() {
        let mut buf = Vec::new();
        write_pkt(&mut buf, b"version 2\n");
        write_delim(&mut buf);
        write_pkt(&mut buf, b"want abc\n");
        write_flush(&mut buf);

        let mut pos = 0;
        assert_eq!(
            read_pkt(&buf, &mut pos).unwrap(),
            Some(PktLine::Data(b"version 2\n"))
        );
        assert_eq!(read_pkt(&buf, &mut pos).unwrap(), Some(PktLine::Delim));
        assert_eq!(
            read_pkt(&buf, &mut pos).unwrap(),
            Some(PktLine::Data(b"want abc\n"))
        );
        assert_eq!(read_pkt(&buf, &mut pos).unwrap(), Some(PktLine::Flush));
        assert_eq!(read_pkt(&buf, &mut pos).unwrap(), None);
    }
}
