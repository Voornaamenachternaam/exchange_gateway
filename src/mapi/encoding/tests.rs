use super::{read_u16, read_u32, read_utf16_string, write_u16, write_u32, write_utf16_string};

#[test]
fn roundtrip_u16() {
    let mut off = 0usize;
    let mut buf = Vec::new();
    write_u16(&mut buf, 0xABCD);
    let val = read_u16(&buf, &mut off).unwrap();
    assert_eq!(val, 0xABCD);
    assert_eq!(off, 2);
}

#[test]
fn roundtrip_u32() {
    let mut off = 0usize;
    let mut buf = Vec::new();
    write_u32(&mut buf, 0x1234_5678);
    let val = read_u32(&buf, &mut off).unwrap();
    assert_eq!(val, 0x1234_5678);
    assert_eq!(off, 4);
}

#[test]
fn utf16_string_encode_decode() {
    let mut off = 0usize;
    let mut buf = Vec::new();
    let original = "Hello 🌍";
    write_utf16_string(&mut buf, original);
    let decoded = read_utf16_string(&buf, &mut off).unwrap();
    assert_eq!(original, decoded);
}
