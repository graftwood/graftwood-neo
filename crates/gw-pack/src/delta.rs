//! Git packfile delta application (`OFS_DELTA` and `REF_DELTA`).

use gw_core::{GwError, Result};

/// Applies a Git binary delta (`delta`) onto `base`, returning the reconstructed object bytes.
pub fn apply_git_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
    let mut pos = 0;
    let base_size = read_delta_varint(delta, &mut pos)?;
    if base_size != base.len() {
        return Err(GwError::Storage(format!(
            "delta base size mismatch: expected {base_size}, got {}",
            base.len()
        )));
    }
    let result_size = read_delta_varint(delta, &mut pos)?;
    let mut out = Vec::with_capacity(result_size);

    while pos < delta.len() {
        let cmd = delta[pos];
        pos += 1;

        if (cmd & 0x80) != 0 {
            // Copy from base
            let mut cp_off: usize = 0;
            let mut cp_size: usize = 0;
            if (cmd & 0x01) != 0 {
                cp_off |= next_byte(delta, &mut pos)? as usize;
            }
            if (cmd & 0x02) != 0 {
                cp_off |= (next_byte(delta, &mut pos)? as usize) << 8;
            }
            if (cmd & 0x04) != 0 {
                cp_off |= (next_byte(delta, &mut pos)? as usize) << 16;
            }
            if (cmd & 0x08) != 0 {
                cp_off |= (next_byte(delta, &mut pos)? as usize) << 24;
            }
            if (cmd & 0x10) != 0 {
                cp_size |= next_byte(delta, &mut pos)? as usize;
            }
            if (cmd & 0x20) != 0 {
                cp_size |= (next_byte(delta, &mut pos)? as usize) << 8;
            }
            if (cmd & 0x40) != 0 {
                cp_size |= (next_byte(delta, &mut pos)? as usize) << 16;
            }
            if cp_size == 0 {
                cp_size = 0x10000;
            }
            let end = cp_off
                .checked_add(cp_size)
                .ok_or_else(|| GwError::Storage("delta copy overflow".into()))?;
            if end > base.len() {
                return Err(GwError::Storage("delta copy out of bounds".into()));
            }
            out.extend_from_slice(&base[cp_off..end]);
        } else if cmd != 0 {
            // Insert literal bytes
            let len = cmd as usize;
            let end = pos
                .checked_add(len)
                .ok_or_else(|| GwError::Storage("delta insert overflow".into()))?;
            if end > delta.len() {
                return Err(GwError::Storage("delta insert out of bounds".into()));
            }
            out.extend_from_slice(&delta[pos..end]);
            pos = end;
        } else {
            return Err(GwError::Storage("reserved delta opcode 0x00".into()));
        }
    }

    if out.len() != result_size {
        return Err(GwError::Storage(format!(
            "delta result size mismatch: expected {result_size}, got {}",
            out.len()
        )));
    }
    Ok(out)
}

fn next_byte(buf: &[u8], pos: &mut usize) -> Result<u8> {
    if *pos >= buf.len() {
        return Err(GwError::Storage("unexpected EOF in delta stream".into()));
    }
    let b = buf[*pos];
    *pos += 1;
    Ok(b)
}

fn read_delta_varint(buf: &[u8], pos: &mut usize) -> Result<usize> {
    let mut val: usize = 0;
    let mut shift = 0;
    loop {
        let b = next_byte(buf, pos)?;
        val |= ((b & 0x7f) as usize) << shift;
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        shift += 7;
        if shift >= 64 {
            return Err(GwError::Storage("delta varint overflow".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_copy_and_insert_delta_instructions() {
        let base = b"hello world";
        // Delta encoding: base_size=11, result_size=15, copy(off=0, size=6 "hello "), insert("graftwood")
        let mut delta = vec![11u8, 15u8];
        // Copy opcode: 0x80 | 0x10 (size byte 0 present, off=0 omitted)
        delta.push(0x90);
        delta.push(6);
        // Insert 9 literal bytes
        delta.push(9);
        delta.extend_from_slice(b"graftwood");

        let reconstructed = apply_git_delta(base, &delta).unwrap();
        assert_eq!(reconstructed, b"hello graftwood");
    }

    #[test]
    fn rejects_mismatched_base_size() {
        let delta = vec![99u8, 5u8];
        assert!(apply_git_delta(b"short", &delta).is_err());
    }
}
