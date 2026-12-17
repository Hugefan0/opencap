//! Modbus RTU framing, shared by the RTU-over-TCP slave and the counting proxy. Written here from the Modbus over serial
//! line specification (V1.02), independent of tokio-modbus (the client under test): a request is `unit | PDU | CRC16`,
//! the CRC is CRC-16/MODBUS sent low byte first, and the length of a request follows from its function code.

/// CRC-16/MODBUS (polynomial 0xA001 reflected, initial value 0xFFFF).
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &b in data {
        crc ^= u16::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xA001 } else { crc >> 1 };
        }
    }
    crc
}

/// `body` with its CRC appended, low byte first.
pub fn with_crc(mut body: Vec<u8>) -> Vec<u8> {
    let crc = crc16(&body);
    body.extend_from_slice(&crc.to_le_bytes());
    body
}

/// The total length (unit, PDU and CRC) of the request that starts `buf` (at least two bytes), as far as the bytes
/// seen so far tell: a write of several coils or registers carries its data length in byte 6, so until that byte has
/// arrived the answer is the minimum, 7. A function code this module does not know takes the whole buffer as one
/// frame (it cannot be framed, and a counting proxy must still count it).
pub fn request_len(buf: &[u8]) -> usize {
    match buf[1] {
        1..=6 => 8,
        15 | 16 => {
            if buf.len() < 7 {
                7
            } else {
                9 + usize::from(buf[6])
            }
        }
        22 => 10,
        43 => 7,
        _ => buf.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_crc_of_the_specification_example() {
        // the request 01 03 00 00 00 01 has CRC 84 0A (the bytes 84 0A on the wire)
        assert_eq!(with_crc(vec![1, 3, 0, 0, 0, 1]), [1, 3, 0, 0, 0, 1, 0x84, 0x0A]);
    }

    #[test]
    fn lengths_follow_the_function_code() {
        assert_eq!(request_len(&[1, 3, 0, 0, 0, 1, 0, 0]), 8);
        assert_eq!(request_len(&[1, 5, 0, 0, 0xFF, 0]), 8);
        assert_eq!(request_len(&[1, 22, 0, 0, 0, 0]), 10);
        assert_eq!(request_len(&[1, 43, 0x0E, 1, 0]), 7);
        // FC16 with two registers: 9 + 4 bytes of data; until the byte count arrives the answer is the minimum
        assert_eq!(request_len(&[1, 16, 0, 9, 0, 2]), 7);
        assert_eq!(request_len(&[1, 16, 0, 9, 0, 2, 4, 0, 0, 0, 0, 0, 0]), 13);
        // an unknown function code takes what there is
        assert_eq!(request_len(&[1, 99, 5, 5]), 4);
    }
}
