//! Streaming JoJoDiff JPatch applier used by Project Milan.
use std::io::{Read, Seek, SeekFrom, Write};

const ESC: u8 = 0xA7;
const MOD: u8 = 0xA6;
const INS: u8 = 0xA5;
const DEL: u8 = 0xA4;
const EQL: u8 = 0xA3;
const BKT: u8 = 0xA2;

fn byte<R: Read>(r: &mut R) -> Result<Option<u8>, String> {
    let mut b = [0u8; 1];
    match r.read(&mut b).map_err(|e| e.to_string())? {
        0 => Ok(None),
        _ => Ok(Some(b[0])),
    }
}

fn required<R: Read>(r: &mut R) -> Result<u8, String> {
    byte(r)?.ok_or_else(|| "truncated JPatch stream".to_string())
}

// Matches ME3TweaksCore JPatch.getJLength. Its 64-bit 0xFF form is unsupported.
fn length<R: Read>(r: &mut R) -> Result<u64, String> {
    let first = required(r)?;
    let value = match first {
        0..=251 => u64::from(first) + 1,
        252 => u64::from(first) + u64::from(required(r)?) + 1,
        253 => u64::from(u16::from_be_bytes([required(r)?, required(r)?])),
        254 => {
            let mut b = [0u8; 4];
            for v in &mut b { *v = required(r)?; }
            u64::from(u32::from_be_bytes(b))
        }
        255 => return Err("JPatch 64-bit lengths are unsupported by the upstream implementation".into()),
    };
    if value == 0 { return Err("JPatch contains a zero-length operation".into()); }
    Ok(value)
}

fn move_source<S: Seek>(source: &mut S, pos: &mut u64, amount: u64, total: u64) -> Result<(), String> {
    let next = pos.checked_add(amount).ok_or_else(|| "JPatch source offset overflow".to_string())?;
    if next > total { return Err("JPatch operation advances beyond the source file".into()); }
    source.seek(SeekFrom::Start(next)).map_err(|e| e.to_string())?;
    *pos = next;
    Ok(())
}

fn copy_source<S: Read, W: Write>(source: &mut S, output: &mut W, mut count: u64) -> Result<(), String> {
    let mut buffer = [0u8; 64 * 1024];
    while count > 0 {
        let n = count.min(buffer.len() as u64) as usize;
        source.read_exact(&mut buffer[..n]).map_err(|e| format!("JPatch source copy failed: {e}"))?;
        output.write_all(&buffer[..n]).map_err(|e| e.to_string())?;
        count -= n as u64;
    }
    Ok(())
}

fn mod_or_insert<S: Seek, P: Read, W: Write>(
    source: &mut S, patch: &mut P, output: &mut W, pos: &mut u64, total: u64,
    modify: bool, pending: Option<(u8, Option<u8>)>,
) -> Result<Option<u8>, String> {
    if let Some((first, second)) = pending {
        output.write_all(&[first]).map_err(|e| e.to_string())?;
        if modify { move_source(source, pos, 1, total)?; }
        if first == ESC {
            if let Some(second) = second.filter(|b| *b != ESC) {
                output.write_all(&[second]).map_err(|e| e.to_string())?;
                if modify { move_source(source, pos, 1, total)?; }
            }
        }
    }

    loop {
        let Some(b) = byte(patch)? else { return Ok(None); };
        if b != ESC {
            output.write_all(&[b]).map_err(|e| e.to_string())?;
            if modify { move_source(source, pos, 1, total)?; }
            continue;
        }
        let next = required(patch)?;
        if next == ESC {
            output.write_all(&[ESC]).map_err(|e| e.to_string())?;
            if modify { move_source(source, pos, 1, total)?; }
        } else if (BKT..=MOD).contains(&next) {
            return Ok(Some(next));
        } else {
            output.write_all(&[ESC, next]).map_err(|e| e.to_string())?;
            if modify { move_source(source, pos, 2, total)?; }
        }
    }
}

/// Apply a JPatch stream without buffering the source or output file in memory.
pub fn apply_jpatch<S, P, W>(source: &mut S, patch: &mut P, output: &mut W) -> Result<(), String>
where S: Read + Seek, P: Read + Seek, W: Write {
    source.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    patch.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let total = source.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    source.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut pos = 0u64;
    let mut op = Some(0u8);

    while let Some(current) = op {
        let mut pending = None;
        let opcode = if current == 0 {
            let Some(first) = byte(patch)? else { break; };
            if first == ESC {
                let second = required(patch)?;
                if (BKT..=MOD).contains(&second) { second }
                else { pending = Some((first, Some(second))); MOD }
            } else {
                pending = Some((first, None));
                MOD
            }
        } else { current };

        match opcode {
            MOD | INS => op = mod_or_insert(source, patch, output, &mut pos, total, opcode == MOD, pending)?,
            EQL => {
                let n = length(patch)?;
                if pos.checked_add(n).filter(|end| *end <= total).is_none() {
                    return Err("JPatch EQL reads beyond the source file".into());
                }
                copy_source(source, output, n)?;
                pos += n;
                op = Some(0);
            }
            DEL => {
                let n = length(patch)?;
                move_source(source, &mut pos, n, total)?;
                op = Some(0);
            }
            BKT => {
                let n = length(patch)?;
                pos = pos.checked_sub(n).ok_or_else(|| "JPatch backtrace precedes source start".to_string())?;
                source.seek(SeekFrom::Start(pos)).map_err(|e| e.to_string())?;
                op = Some(0);
            }
            _ => return Err(format!("unsupported JPatch opcode 0x{opcode:02X}")),
        }
    }
    output.flush().map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn run(src: &[u8], delta: &[u8]) -> Result<Vec<u8>, String> {
        let mut source = Cursor::new(src.to_vec());
        let mut patch = Cursor::new(delta.to_vec());
        let mut output = Vec::new();
        apply_jpatch(&mut source, &mut patch, &mut output)?;
        Ok(output)
    }

    #[test]
    fn equal_copies_source() {
        assert_eq!(run(b"abcdef", &[ESC, EQL, 5]).unwrap(), b"abcdef");
    }

    #[test]
    fn modify_replaces_source_bytes() {
        assert_eq!(run(b"abc", &[ESC, MOD, b'x', b'y', b'z']).unwrap(), b"xyz");
    }

    #[test]
    fn insert_does_not_advance_source() {
        assert_eq!(run(b"abc", &[ESC, INS, b'X', ESC, EQL, 1]).unwrap(), b"Xab");
    }

    #[test]
    fn delete_skips_source_bytes() {
        assert_eq!(run(b"abcdef", &[ESC, DEL, 1, ESC, EQL, 3]).unwrap(), b"cdef");
    }

    #[test]
    fn backtrace_moves_the_source_cursor_without_emitting_bytes() {
        assert_eq!(
            run(b"abcdef", &[ESC, EQL, 2, ESC, BKT, 0, ESC, EQL, 2]).unwrap(),
            b"abccde"
        );
    }

    #[test]
    fn escaped_escape_is_literal() {
        assert_eq!(run(b"xx", &[ESC, ESC, ESC, ESC]).unwrap(), vec![ESC, ESC]);
    }

    #[test]
    fn supports_two_byte_length_encoding() {
        // 252 encodes 253 + following byte.
        let mut patch = vec![ESC, EQL, 252, 0];
        let source = vec![0x5Au8; 253];
        assert_eq!(run(&source, &patch).unwrap(), source);
        patch.clear();
    }

    #[test]
    fn rejects_truncated_and_unsupported_lengths() {
        assert!(run(b"abc", &[ESC, EQL]).is_err());
        assert!(run(b"abc", &[ESC, EQL, 255]).is_err());
    }
}
