//! Minimal MessagePack decoder used by the Qianniu memory collector.

/// Decoded MessagePack value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Nil,
    Bool(bool),
    Int(i64),
    Str(String),
    Bin(Vec<u8>),
    Array(Vec<Value>),
    Map(Vec<(Value, Value)>),
}

/// MessagePack decoding failure.
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    #[error("unexpected end of MessagePack input")]
    UnexpectedEnd,
    #[error("unsupported MessagePack code: 0x{0:02X}")]
    UnsupportedCode(u8),
    #[error("MessagePack nesting is too deep")]
    DepthLimit,
}

impl Value {
    /// Map lookup for integer or string keys.
    pub fn get(&self, key: &Value) -> Option<&Value> {
        match self {
            Value::Map(entries) => entries
                .iter()
                .find(|(candidate, _)| candidate == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    /// String value, if any.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(value) => Some(value),
            _ => None,
        }
    }

    /// Integer value, if any.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(value) => Some(*value),
            _ => None,
        }
    }
}

const MAX_DEPTH: usize = 64;

/// Decode one value and return the number of bytes consumed.
pub fn decode(buffer: &[u8], offset: usize) -> Result<(Value, usize), DecodeError> {
    decode_at(buffer, offset, 0)
}

fn decode_at(buffer: &[u8], offset: usize, depth: usize) -> Result<(Value, usize), DecodeError> {
    if depth > MAX_DEPTH {
        return Err(DecodeError::DepthLimit);
    }
    let mut cursor = offset;
    let code = next_byte(buffer, &mut cursor)?;
    let value = match code {
        0x00..=0x7f => Value::Int(code as i64),
        0xe0..=0xff => Value::Int(code as i8 as i64),
        0x80..=0x8f => decode_map(buffer, &mut cursor, (code & 0x0f) as usize, depth + 1)?,
        0x90..=0x9f => decode_array(buffer, &mut cursor, (code & 0x0f) as usize, depth + 1)?,
        0xa0..=0xbf => Value::Str(decode_string(buffer, &mut cursor, (code & 0x1f) as usize)?),
        0xc0 => Value::Nil,
        0xc2 => Value::Bool(false),
        0xc3 => Value::Bool(true),
        0xc4 => {
            let length = next_byte(buffer, &mut cursor)? as usize;
            Value::Bin(decode_bytes(buffer, &mut cursor, length)?)
        }
        0xc5 => {
            let length = be_u16(buffer, &mut cursor)?;
            Value::Bin(decode_bytes(buffer, &mut cursor, length as usize)?)
        }
        0xc6 => {
            let length = be_u32(buffer, &mut cursor)?;
            Value::Bin(decode_bytes(buffer, &mut cursor, length as usize)?)
        }
        0xcc => Value::Int(next_byte(buffer, &mut cursor)? as i64),
        0xcd => Value::Int(be_u16(buffer, &mut cursor)? as i64),
        0xce => Value::Int(be_u32(buffer, &mut cursor)? as i64),
        0xcf => Value::Int(be_u64(buffer, &mut cursor)? as i64),
        0xd0 => Value::Int(next_byte(buffer, &mut cursor)? as i8 as i64),
        0xd1 => Value::Int(be_u16(buffer, &mut cursor)? as i16 as i64),
        0xd2 => Value::Int(be_u32(buffer, &mut cursor)? as i32 as i64),
        0xd3 => Value::Int(be_u64(buffer, &mut cursor)? as i64),
        0xd9 => {
            let length = next_byte(buffer, &mut cursor)? as usize;
            Value::Str(decode_string(buffer, &mut cursor, length)?)
        }
        0xda => {
            let length = be_u16(buffer, &mut cursor)? as usize;
            Value::Str(decode_string(buffer, &mut cursor, length)?)
        }
        0xdb => {
            let length = be_u32(buffer, &mut cursor)? as usize;
            Value::Str(decode_string(buffer, &mut cursor, length)?)
        }
        0xdc => {
            let length = be_u16(buffer, &mut cursor)? as usize;
            decode_array(buffer, &mut cursor, length, depth + 1)?
        }
        0xdd => {
            let length = be_u32(buffer, &mut cursor)? as usize;
            decode_array(buffer, &mut cursor, length, depth + 1)?
        }
        0xde => {
            let length = be_u16(buffer, &mut cursor)? as usize;
            decode_map(buffer, &mut cursor, length, depth + 1)?
        }
        0xdf => {
            let length = be_u32(buffer, &mut cursor)? as usize;
            decode_map(buffer, &mut cursor, length, depth + 1)?
        }
        _ => return Err(DecodeError::UnsupportedCode(code)),
    };
    Ok((value, cursor - offset))
}

fn decode_map(
    buffer: &[u8],
    cursor: &mut usize,
    length: usize,
    depth: usize,
) -> Result<Value, DecodeError> {
    let mut entries = Vec::with_capacity(length.min(64));
    for _ in 0..length {
        let (key, consumed) = decode_at(buffer, *cursor, depth)?;
        *cursor += consumed;
        let (value, consumed) = decode_at(buffer, *cursor, depth)?;
        *cursor += consumed;
        entries.push((key, value));
    }
    Ok(Value::Map(entries))
}

fn decode_array(
    buffer: &[u8],
    cursor: &mut usize,
    length: usize,
    depth: usize,
) -> Result<Value, DecodeError> {
    let mut items = Vec::with_capacity(length.min(64));
    for _ in 0..length {
        let (item, consumed) = decode_at(buffer, *cursor, depth)?;
        *cursor += consumed;
        items.push(item);
    }
    Ok(Value::Array(items))
}

fn decode_string(buffer: &[u8], cursor: &mut usize, length: usize) -> Result<String, DecodeError> {
    let bytes = decode_bytes(buffer, cursor, length)?;
    String::from_utf8(bytes).map_err(|_| DecodeError::UnsupportedCode(0))
}

fn decode_bytes(buffer: &[u8], cursor: &mut usize, length: usize) -> Result<Vec<u8>, DecodeError> {
    let end = cursor
        .checked_add(length)
        .ok_or(DecodeError::UnexpectedEnd)?;
    if end > buffer.len() {
        return Err(DecodeError::UnexpectedEnd);
    }
    let bytes = buffer[*cursor..*cursor + length].to_vec();
    *cursor += length;
    Ok(bytes)
}

fn next_byte(buffer: &[u8], cursor: &mut usize) -> Result<u8, DecodeError> {
    let byte = *buffer.get(*cursor).ok_or(DecodeError::UnexpectedEnd)?;
    *cursor += 1;
    Ok(byte)
}

fn be_u16(buffer: &[u8], cursor: &mut usize) -> Result<u16, DecodeError> {
    let high = next_byte(buffer, cursor)? as u16;
    let low = next_byte(buffer, cursor)? as u16;
    Ok((high << 8) | low)
}

fn be_u32(buffer: &[u8], cursor: &mut usize) -> Result<u32, DecodeError> {
    Ok(((be_u16(buffer, cursor)? as u32) << 16) | be_u16(buffer, cursor)? as u32)
}

fn be_u64(buffer: &[u8], cursor: &mut usize) -> Result<u64, DecodeError> {
    Ok(((be_u32(buffer, cursor)? as u64) << 32) | be_u32(buffer, cursor)? as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_small_map_with_string_and_integer() {
        let buffer = [0x82, 0x01, 0x0b, 0xa3, 0x61, 0x62, 0x63, 0x05];
        let (value, consumed) = decode(&buffer, 0).expect("decode");

        assert_eq!(consumed, buffer.len());
        assert_eq!(value.get(&Value::Int(1)).and_then(Value::as_i64), Some(11));
        assert_eq!(
            value.get(&Value::Str("abc".into())).and_then(Value::as_i64),
            Some(5)
        );
    }

    #[test]
    fn rejects_excessive_nesting() {
        let buffer = vec![0x91u8; 100];
        assert!(matches!(decode(&buffer, 0), Err(DecodeError::DepthLimit)));
    }
}
