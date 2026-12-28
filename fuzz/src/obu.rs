//! Writers of OBUs, the reference the AV1 targets hold the readers against.

/// `leb128()` of AV1 4.10.5 in as few bytes as it takes.
pub fn put_leb128(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// An OBU header, `layers` the temporal and spatial id of an extension byte.
#[derive(Clone, Copy, Debug)]
pub struct Header {
    pub obu_type: u8,
    pub forbidden: bool,
    pub layers: Option<(u8, u8)>,
}

/// One OBU with a size field.
pub fn put_obu(out: &mut Vec<u8>, header: Header, payload: &[u8]) {
    let extension = u8::from(header.layers.is_some()) << 2;
    out.push(u8::from(header.forbidden) << 7 | header.obu_type << 3 | extension | 0x02);
    out.extend(header.layers.map(|(temporal, spatial)| temporal << 5 | spatial << 3));
    put_leb128(out, payload.len() as u64);
    out.extend_from_slice(payload);
}
