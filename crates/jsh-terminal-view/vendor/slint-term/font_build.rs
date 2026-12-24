// Build-time metadata aliasing of the bundled OFL fonts. Glyph tables are unchanged.
pub const FAMILY: &str = "Slint Terminal Mono";
fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_be_bytes(data[at..at + 2].try_into().unwrap())
}
fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(data[at..at + 4].try_into().unwrap())
}
fn put16(data: &mut [u8], at: usize, value: usize) {
    data[at..at + 2].copy_from_slice(&u16::try_from(value).unwrap().to_be_bytes());
}
fn put32(data: &mut [u8], at: usize, value: usize) {
    data[at..at + 4].copy_from_slice(&u32::try_from(value).unwrap().to_be_bytes());
}
pub fn checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0_u32, |sum, chunk| {
        let mut word = [0; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}
pub fn alias(original: &[u8], style: &str) -> Vec<u8> {
    let mut output = original.to_vec();
    let tables = usize::from(u16_at(original, 4));
    let table = |tag: &[u8]| {
        (0..tables)
            .map(|i| 12 + 16 * i)
            .find(|at| &original[*at..*at + 4] == tag)
            .unwrap()
    };
    let name_record = table(b"name");
    let name_offset = u32_at(original, name_record + 8) as usize;
    let name_length = u32_at(original, name_record + 12) as usize;
    let name = &original[name_offset..name_offset + name_length];
    assert_eq!(
        u16_at(name, 0),
        0,
        "bundled font name format must remain version 0"
    );
    let count = usize::from(u16_at(name, 2));
    let strings = usize::from(u16_at(name, 4));
    let mut renamed = name[..6 + count * 12].to_vec();
    put16(&mut renamed, 4, 6 + count * 12);
    for i in 0..count {
        let at = 6 + i * 12;
        let id = u16_at(name, at + 6);
        let replacement = match id {
            1 | 16 | 21 => Some(FAMILY.to_owned()),
            3 => Some(format!("SlintTerminalMono-2.304-{style}")),
            4 => Some(format!("{FAMILY} {style}")),
            6 => Some(format!("SlintTerminalMono-{}", style.replace(' ', ""))),
            _ => None,
        };
        let bytes = if let Some(text) = replacement {
            if matches!(u16_at(name, at), 0 | 3) {
                text.encode_utf16()
                    .flat_map(u16::to_be_bytes)
                    .collect::<Vec<_>>()
            } else {
                text.into_bytes()
            }
        } else {
            let offset = strings + usize::from(u16_at(name, at + 10));
            name[offset..offset + usize::from(u16_at(name, at + 8))].to_vec()
        };
        let offset = renamed.len() - (6 + count * 12);
        put16(&mut renamed, at + 8, bytes.len());
        put16(&mut renamed, at + 10, offset);
        renamed.extend(bytes);
    }
    // Append the replacement table, retaining all original tables byte-for-byte except
    // head.checkSumAdjustment and the name directory entry. Unused original name bytes
    // remain in the file, so copyright and provenance are not erased.
    output.resize(output.len().next_multiple_of(4), 0);
    let offset = output.len();
    output.extend(&renamed);
    output.resize(output.len().next_multiple_of(4), 0);
    put32(&mut output, name_record + 4, checksum(&renamed) as usize);
    put32(&mut output, name_record + 8, offset);
    put32(&mut output, name_record + 12, renamed.len());
    let head_record = table(b"head");
    let head = u32_at(original, head_record + 8) as usize;
    let head_length = u32_at(original, head_record + 12) as usize;
    output[head + 8..head + 12].fill(0);
    let head_sum = checksum(&output[head..head + head_length]);
    put32(&mut output, head_record + 4, head_sum as usize);
    let adjustment = 0xb1b0afba_u32.wrapping_sub(checksum(&output));
    put32(&mut output, head + 8, adjustment as usize);
    assert_eq!(checksum(&output), 0xb1b0afba);
    output
}
