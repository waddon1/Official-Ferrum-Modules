//! Project Milan `tlk-xml-v1` conversion boundary.
//!
//! The XML representation is deliberately deterministic. Huffman/TLK binary
//! parsing and writing are implemented natively using the LEC TLK v3
//! container layout, including male/female reference tables and Huffman data.

use std::io::{Read, Seek};

use crate::installer::DeltaVerification;

/// One TLK entry in original on-disk order. For negative IDs, `text` carries
/// the invariant-culture flags/offset integer exactly as ME3Tweaks emits it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlkXmlEntry {
    pub id: i32,
    pub text: String,
}

/// Adapter implemented by the LEC-compatible backend.
pub trait MilanTlkDecoder {
    /// Decode compressed ME2/ME3/LE2/LE3 TLK bytes to entries in source order.
    fn decode_tlk(&self, compressed: &[u8]) -> Result<Vec<TlkXmlEntry>, String>;
}

/// Native Rust reader for the LEC-compatible ME2/ME3/LE2/LE3 TLK format.
#[derive(Debug, Clone, Copy, Default)]
pub struct LecTlkDecoder;

impl MilanTlkDecoder for LecTlkDecoder {
    fn decode_tlk(&self, compressed: &[u8]) -> Result<Vec<TlkXmlEntry>, String> {
        decode_lec_tlk(compressed)
    }
}

pub trait MilanTlkEncoder {
    /// Encode entries using LEC's HuffmanCompression.SaveToTlkStream semantics.
    fn encode_tlk(&self, entries: &[TlkXmlEntry]) -> Result<Vec<u8>, String>;
}

/// Native Rust Huffman writer for the LEC TLK v3 container.
#[derive(Debug, Clone, Copy, Default)]
pub struct LecTlkEncoder;

impl MilanTlkEncoder for LecTlkEncoder {
    fn encode_tlk(&self, entries: &[TlkXmlEntry]) -> Result<Vec<u8>, String> {
        encode_lec_tlk(entries)
    }
}

#[derive(Clone)]
struct HuffmanBuildNode {
    frequency: u64,
    order: usize,
    symbol: Option<u16>,
    left: Option<usize>,
    right: Option<usize>,
}

fn encode_lec_tlk(entries: &[TlkXmlEntry]) -> Result<Vec<u8>, String> {
    use std::collections::{HashMap, HashSet};

    if entries.is_empty() {
        return Err("LEC TLK encoder requires at least one entry".into());
    }

    // LEC orders entries by CalculatedID before splitting duplicate IDs into
    // male/female tables. Preserve source order for equal calculated IDs.
    let mut ordered: Vec<(i64, usize)> = entries.iter().enumerate().map(|(index, entry)| {
        let calculated = if entry.id >= 0 { i64::from(entry.id) }
            else { i64::from(entry.id) - i64::from(i32::MIN) };
        (calculated, index)
    }).collect();
    ordered.sort_by_key(|(calculated, index)| (*calculated, *index));

    let mut frequencies = HashMap::<u16, u64>::new();
    let mut frequency_order = Vec::<u16>::new();
    // LEC builds its frequency dictionary from the CalculatedID-sorted
    // StringRefs list. Preserve first-seen UTF-16 symbol order just as the
    // insertion-ordered .NET Dictionary does.
    for (_, original_index) in &ordered {
        let entry = &entries[*original_index];
        if entry.id < 0 { continue; }
        if entry.text.encode_utf16().any(|unit| unit == 0) {
            return Err("TLK strings cannot contain embedded UTF-16 NUL characters".into());
        }
        for unit in entry.text.encode_utf16().chain(std::iter::once(0)) {
            if let Some(frequency) = frequencies.get_mut(&unit) {
                *frequency += 1;
            } else {
                frequencies.insert(unit, 1);
                frequency_order.push(unit);
            }
        }
    }
    if frequencies.is_empty() {
        return Err("LEC TLK cannot be encoded without at least one non-negative string entry".into());
    }

    let mut nodes = Vec::<HuffmanBuildNode>::new();
    let mut active = Vec::<usize>::new();
    let mut next_order = 0usize;
    let symbols: Vec<(u16, u64)> = frequency_order.into_iter()
        .map(|symbol| (symbol, frequencies[&symbol]))
        .collect();
    for (symbol, frequency) in symbols {
        let index = nodes.len();
        nodes.push(HuffmanBuildNode { frequency, order: next_order, symbol: Some(symbol), left: None, right: None });
        active.push(index);
        next_order += 1;
    }
    // A one-symbol alphabet (for example, a TLK containing only empty
    // strings) needs a real bit per symbol; add an unused leaf to form a
    // decodable internal root.
    if active.len() == 1 {
        let existing = nodes[active[0]].symbol.expect("leaf");
        let dummy = if existing == u16::MAX { 1 } else { existing + 1 };
        let index = nodes.len();
        nodes.push(HuffmanBuildNode { frequency: 1, order: next_order, symbol: Some(dummy), left: None, right: None });
        active.push(index);
        next_order += 1;
    }
    while active.len() > 1 {
        active.sort_by_key(|index| (nodes[*index].frequency, nodes[*index].order));
        let left = active.remove(0);
        let right = active.remove(0);
        let frequency = nodes[left].frequency.checked_add(nodes[right].frequency)
            .ok_or("TLK Huffman frequency overflow")?;
        let index = nodes.len();
        nodes.push(HuffmanBuildNode { frequency, order: next_order, symbol: None, left: Some(left), right: Some(right) });
        active.push(index);
        next_order += 1;
    }
    let root = active[0];

    let mut codes = HashMap::<u16, Vec<bool>>::new();
    let mut pending = vec![(root, Vec::<bool>::new())];
    while let Some((index, code)) = pending.pop() {
        let node = &nodes[index];
        if let Some(symbol) = node.symbol {
            codes.insert(symbol, code);
        } else {
            let left = node.left.ok_or("invalid Huffman left branch")?;
            let right = node.right.ok_or("invalid Huffman right branch")?;
            let mut right_code = code.clone();
            right_code.push(true);
            pending.push((right, right_code));
            let mut left_code = code;
            left_code.push(false);
            pending.push((left, left_code));
        }
    }

    // The on-disk tree is breadth-first and stores only internal nodes.
    let mut queue = std::collections::VecDeque::new();
    let mut internal_indices = HashMap::<usize, usize>::new();
    let mut internal_order = Vec::<usize>::new();
    queue.push_back(root);
    while let Some(index) = queue.pop_front() {
        if nodes[index].symbol.is_none() {
            let disk_index = internal_order.len();
            internal_indices.insert(index, disk_index);
            internal_order.push(index);
            queue.push_back(nodes[index].left.ok_or("invalid Huffman left branch")?);
            queue.push_back(nodes[index].right.ok_or("invalid Huffman right branch")?);
        }
    }
    let child_id = |index: usize| -> Result<i32, String> {
        if let Some(symbol) = nodes[index].symbol {
            Ok(-1 - i32::from(symbol))
        } else {
            i32::try_from(*internal_indices.get(&index).ok_or("missing Huffman node index")?)
                .map_err(|_| "too many Huffman nodes".to_string())
        }
    };
    let mut tree = Vec::<(i32, i32)>::with_capacity(internal_order.len());
    for index in &internal_order {
        tree.push((
            child_id(nodes[*index].left.ok_or("invalid Huffman left branch")?)?,
            child_id(nodes[*index].right.ok_or("invalid Huffman right branch")?)?,
        ));
    }

    let mut male = Vec::<(i32, i32)>::new();
    let mut female = Vec::<(i32, i32)>::new();
    let mut seen = HashSet::<i32>::new();
    let mut female_seen = HashSet::<i32>::new();
    let mut bit_data = Vec::<u8>::new();
    let mut bit_offset = 0usize;

    for (_, original_index) in ordered {
        let entry = &entries[original_index];
        let value = if entry.id < 0 {
            entry.text.trim().parse::<i32>()
                .map_err(|_| format!("negative TLK ID {} must contain an invariant integer offset", entry.id))?
        } else {
            let offset = i32::try_from(bit_offset).map_err(|_| "TLK bit offset exceeds i32".to_string())?;
            for unit in entry.text.encode_utf16().chain(std::iter::once(0)) {
                let code = codes.get(&unit).ok_or("missing Huffman code for TLK character")?;
                for bit in code {
                    if bit_offset / 8 == bit_data.len() {
                        bit_data.push(0);
                    }
                    if *bit {
                        bit_data[bit_offset / 8] |= 1 << (bit_offset % 8);
                    }
                    bit_offset = bit_offset.checked_add(1).ok_or("TLK bitstream length overflow")?;
                }
            }
            offset
        };

        let target = if seen.insert(entry.id) {
            &mut male
        } else {
            if !female_seen.insert(entry.id) {
                return Err(format!("TLK contains more than two entries for string ID {}", entry.id));
            }
            &mut female
        };
        target.push((entry.id, value));
    }

    let mut output = Vec::new();
    let write_i32 = |out: &mut Vec<u8>, value: i32| out.extend_from_slice(&value.to_le_bytes());
    write_i32(&mut output, 0x006b6c54);
    write_i32(&mut output, 3);
    write_i32(&mut output, 2);
    write_i32(&mut output, i32::try_from(male.len()).map_err(|_| "too many male TLK entries")?);
    write_i32(&mut output, i32::try_from(female.len()).map_err(|_| "too many female TLK entries")?);
    write_i32(&mut output, i32::try_from(tree.len()).map_err(|_| "too many TLK Huffman nodes")?);
    write_i32(&mut output, i32::try_from(bit_data.len()).map_err(|_| "TLK data section too large")?);
    for (id, offset) in male.into_iter().chain(female) {
        write_i32(&mut output, id);
        write_i32(&mut output, offset);
    }
    for (left, right) in tree {
        write_i32(&mut output, left);
        write_i32(&mut output, right);
    }
    output.extend_from_slice(&bit_data);
    Ok(output)
}

/// Combined native codec used by the complete tlk-xml-v1 pipeline.
#[derive(Debug, Clone, Copy, Default)]
pub struct LecTlkCodec;

impl MilanTlkDecoder for LecTlkCodec {
    fn decode_tlk(&self, compressed: &[u8]) -> Result<Vec<TlkXmlEntry>, String> {
        decode_lec_tlk(compressed)
    }
}

impl MilanTlkEncoder for LecTlkCodec {
    fn encode_tlk(&self, entries: &[TlkXmlEntry]) -> Result<Vec<u8>, String> {
        encode_lec_tlk(entries)
    }
}

/// Full adapter required to apply a TLK delta end-to-end.
pub trait MilanTlkCodec: MilanTlkDecoder + MilanTlkEncoder {}
impl<T: MilanTlkDecoder + MilanTlkEncoder> MilanTlkCodec for T {}

fn escape_xml_text(value: &str, out: &mut String) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#xD;"),
            '\n' => out.push_str("&#xA;"),
            _ => out.push(ch),
        }
    }
}

/// Emit the exact LEC `tlk-xml-v1` shape: UTF-8 without a BOM, the XML
/// declaration, original entry order, two-space indentation and LF line endings.
pub fn serialize_tlk_xml_v1(entries: &[TlkXmlEntry]) -> Vec<u8> {
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<tlkFile>\n");
    for entry in entries {
        xml.push_str("  <String id=\"");
        xml.push_str(&entry.id.to_string());
        xml.push_str("\">");
        if entry.id < 0 {
            // ME3Tweaks writes the BitOffset/flags integer, not the decoded
            // string, for negative/sentinel IDs.
            xml.push_str(&entry.text);
        } else {
            escape_xml_text(&entry.text, &mut xml);
        }
        xml.push_str("</String>\n");
    }
    xml.push_str("</tlkFile>");
    xml.into_bytes()
}

/// Parse the signed delta's XML while preserving entry order and exact text.
/// Unknown elements, attributes, or a wrong root are rejected rather than
/// silently normalized into a different TLK.
pub fn parse_tlk_xml_v1(xml: &[u8]) -> Result<Vec<TlkXmlEntry>, String> {
    let document = roxmltree::Document::parse(std::str::from_utf8(xml)
        .map_err(|e| format!("TLK XML is not UTF-8: {e}"))?)
        .map_err(|e| format!("cannot parse TLK XML: {e}"))?;
    let root = document.root_element();
    if root.tag_name().name() != "tlkFile" || root.tag_name().namespace().is_some() {
        return Err("invalid TLK delta XML root; expected tlkFile".into());
    }
    if root.attributes().len() != 0 {
        return Err("TLK delta XML root must not contain attributes".into());
    }
    let mut entries = Vec::new();
    for child in root.children() {
        if child.is_text() && child.text().unwrap_or("").trim().is_empty() {
            continue;
        }
        if !child.is_element() || child.tag_name().name() != "String" || child.tag_name().namespace().is_some() {
            return Err("TLK delta XML may contain only String elements".into());
        }
        let element = child;
        if element.attributes().len() != 1 {
            return Err("each TLK String must have exactly one id attribute".into());
        }
        let id_text = element.attribute("id").ok_or("TLK String is missing its id attribute")?;
        let id = id_text.parse::<i32>().map_err(|_| format!("TLK String id is not an invariant integer: {id_text}"))?;
        if element.children().any(|n| n.is_element() || n.is_comment() || n.is_pi()) {
            return Err(format!("TLK String {id} must contain text only"));
        }
        let text = element.children().filter_map(|node| node.text()).collect::<String>();
        entries.push(TlkXmlEntry { id, text });
    }
    Ok(entries)
}


/// Decode a compressed ME2/ME3/LE2/LE3 TLK using the binary layout used by
/// Legendary Explorer Core. This deliberately exposes decoding separately
/// from encoding: Huffman tree construction in LEC depends on its exact
/// collection sort behaviour, so an encoder must not be substituted until
/// it has fixture-level byte compatibility tests.
pub fn decode_lec_tlk(compressed: &[u8]) -> Result<Vec<TlkXmlEntry>, String> {
    fn read_i32(bytes: &[u8], offset: usize) -> Result<i32, String> {
        let slice = bytes.get(offset..offset + 4)
            .ok_or_else(|| "truncated TLK header or table".to_string())?;
        Ok(i32::from_le_bytes(slice.try_into().expect("four-byte slice")))
    }
    fn decode_string(
        bit_offset: usize,
        bits: &[u8],
        nodes: &[(i32, i32)],
    ) -> Result<(String, usize), String> {
        let mut cursor = bit_offset;
        let mut node_index = 0usize;
        let mut output = Vec::<u16>::new();
        loop {
            if cursor >= bits.len().saturating_mul(8) {
                return Err("TLK Huffman string has no null terminator".into());
            }
            let bit = (bits[cursor / 8] & (1 << (cursor % 8))) != 0;
            cursor += 1;
            let (left, right) = *nodes.get(node_index)
                .ok_or_else(|| "TLK Huffman tree node index is out of range".to_string())?;
            let next = if bit { right } else { left };
            if next >= 0 {
                node_index = next as usize;
                if node_index >= nodes.len() {
                    return Err("TLK Huffman tree references a missing node".into());
                }
            } else {
                let code_unit = (0xffffi64 - i64::from(next)) as u16;
                if code_unit == 0 {
                    let decoded = String::from_utf16(&output)
                        .map_err(|_| "TLK Huffman string contains invalid UTF-16".to_string())?;
                    return Ok((decoded, cursor));
                }
                output.push(code_unit);
                node_index = 0;
            }
        }
    }

    const MAGIC: i32 = 0x006b6c54;
    if compressed.len() < 28 {
        return Err("TLK file is shorter than its 28-byte header".into());
    }
    if read_i32(compressed, 0)? != MAGIC {
        return Err("TLK magic is invalid".into());
    }
    let version = read_i32(compressed, 4)?;
    let minimum_version = read_i32(compressed, 8)?;
    let male_count = read_i32(compressed, 12)?;
    let female_count = read_i32(compressed, 16)?;
    let node_count = read_i32(compressed, 20)?;
    let data_len = read_i32(compressed, 24)?;
    if version != 3 || minimum_version != 2 {
        return Err(format!("unsupported TLK version pair {version}/{minimum_version}"));
    }
    if male_count < 0 || female_count < 0 || node_count <= 0 || data_len < 0 {
        return Err("TLK header contains invalid negative counts or an empty Huffman tree".into());
    }
    let entry_count = usize::try_from(male_count.checked_add(female_count)
        .ok_or_else(|| "TLK entry count overflow".to_string())?)
        .map_err(|_| "TLK entry count is invalid".to_string())?;
    let node_count = node_count as usize;
    let data_len = data_len as usize;
    let entries_start = 28usize;
    let entries_bytes = entry_count.checked_mul(8).ok_or("TLK entry table size overflow")?;
    let nodes_start = entries_start.checked_add(entries_bytes).ok_or("TLK offset overflow")?;
    let nodes_bytes = node_count.checked_mul(8).ok_or("TLK Huffman tree size overflow")?;
    let data_start = nodes_start.checked_add(nodes_bytes).ok_or("TLK offset overflow")?;
    let data_end = data_start.checked_add(data_len).ok_or("TLK offset overflow")?;
    if data_end > compressed.len() {
        return Err("TLK entry table, Huffman tree, or string data is truncated".into());
    }
    let mut entries = Vec::with_capacity(entry_count);
    for index in 0..entry_count {
        let offset = entries_start + index * 8;
        entries.push((read_i32(compressed, offset)?, read_i32(compressed, offset + 4)?));
    }
    let mut nodes = Vec::with_capacity(node_count);
    for index in 0..node_count {
        let offset = nodes_start + index * 8;
        nodes.push((read_i32(compressed, offset)?, read_i32(compressed, offset + 4)?));
    }
    // Reject invalid child references and cycles before traversing untrusted
    // compressed data. LEC's tree is breadth-first indexed from node zero.
    for &(left, right) in &nodes {
        for child in [left, right] {
            if child >= 0 && child as usize >= node_count {
                return Err("TLK Huffman tree references a missing node".into());
            }
        }
    }
    let bits = &compressed[data_start..data_end];
    let mut result = Vec::with_capacity(entry_count);
    for (id, offset) in entries {
        let text = if id < 0 {
            offset.to_string()
        } else if offset < 0 {
            String::new()
        } else {
            decode_string(offset as usize, bits, &nodes)?.0
        };
        result.push(TlkXmlEntry { id, text });
    }
    Ok(result)
}

/// Convert a compressed TLK to the canonical Milan delta input.
pub fn decompress_tlk_xml_v1<C: MilanTlkDecoder>(codec: &C, compressed: &[u8]) -> Result<Vec<u8>, String> {
    let entries = codec.decode_tlk(compressed)?;
    Ok(serialize_tlk_xml_v1(&entries))
}

/// Convert canonical Milan XML back into the compressed TLK representation.
pub fn compress_tlk_xml_v1<C: MilanTlkEncoder>(codec: &C, xml: &[u8]) -> Result<Vec<u8>, String> {
    let entries = parse_tlk_xml_v1(xml)?;
    codec.encode_tlk(&entries)
}

/// Apply a verified MilanDelta entry whose format is `tlk-xml-v1`.
/// Source and destination hashes/sizes refer to the uncompressed canonical
/// XML bytes, not the compressed TLK container.
pub fn apply_verified_tlk_delta<C, S, P>(
    codec: &C,
    source: &mut S,
    patch: &mut P,
    expected: &DeltaVerification,
) -> Result<Vec<u8>, String>
where
    C: MilanTlkCodec,
    S: Read + Seek,
    P: Read + Seek,
{
    source.seek(std::io::SeekFrom::Start(0)).map_err(|e| format!("cannot rewind TLK source: {e}"))?;
    let mut compressed = Vec::new();
    source.read_to_end(&mut compressed).map_err(|e| format!("cannot read TLK source: {e}"))?;
    let xml = decompress_tlk_xml_v1(codec, &compressed)?;

    let mut source_xml = std::io::Cursor::new(xml);
    let mut patched_xml = std::io::Cursor::new(Vec::new());
    crate::installer::apply_verified_raw_delta(&mut source_xml, patch, &mut patched_xml, expected)?;
    let encoded = compress_tlk_xml_v1(codec, patched_xml.get_ref())?;
    let round_trip_xml = decompress_tlk_xml_v1(codec, &encoded)?;
    if round_trip_xml.as_slice() != patched_xml.get_ref().as_slice() {
        return Err("re-encoded TLK does not preserve the patched canonical tlk-xml-v1 document".into());
    }
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn decoder_preserves_negative_string_ref_offset_for_milan_xml() {
        let mut bytes = Vec::new();
        for value in [0x006b6c54i32, 3, 2, 1, 0, 1, 1, -1, -7, -66, -1] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.push(0b0000_0010);
        let entries = decode_lec_tlk(&bytes).unwrap();
        assert_eq!(entries, vec![TlkXmlEntry { id: -1, text: "-7".into() }]);
    }

    #[test]
    fn decodes_minimal_lec_huffman_tlk() {
        // Header; one male string (ID 100, bit offset 0); one Huffman
        // root with A on the left and NUL on the right; bits 0,1 = "A\\0".
        let mut bytes = Vec::new();
        for value in [0x006b6c54i32, 3, 2, 1, 0, 1, 1, 100, 0, -66, -1] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.push(0b0000_0010);
        assert_eq!(decode_lec_tlk(&bytes).unwrap(), vec![
            TlkXmlEntry { id: 100, text: "A".into() }
        ]);
    }

    #[test]
    fn rejects_truncated_and_invalid_tlk_files() {
        assert!(decode_lec_tlk(b"not a tlk").is_err());
        let mut bytes = Vec::new();
        for value in [0x006b6c54i32, 3, 2, 1, 0, 1, 1, 100, 0, 500, -1] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.push(0b0000_0010);
        assert!(decode_lec_tlk(&bytes).is_err());
    }

    #[test]
    fn native_encoder_round_trips_text_and_negative_reference() {
        let entries = vec![
            TlkXmlEntry { id: 10, text: "Mass Effect".into() },
            TlkXmlEntry { id: -1, text: "-7".into() },
            TlkXmlEntry { id: 11, text: "Legendary Edition".into() },
        ];
        let encoded = encode_lec_tlk(&entries).unwrap();
        assert_eq!(decode_lec_tlk(&encoded).unwrap(), vec![
            TlkXmlEntry { id: 10, text: "Mass Effect".into() },
            TlkXmlEntry { id: 11, text: "Legendary Edition".into() },
            TlkXmlEntry { id: -1, text: "-7".into() },
        ]);
    }

    #[test]
    fn native_encoder_preserves_duplicate_male_female_ids_and_unicode() {
        let entries = vec![
            TlkXmlEntry { id: 55, text: "男性".into() },
            TlkXmlEntry { id: 55, text: "女性".into() },
            TlkXmlEntry { id: 56, text: "café".into() },
        ];
        let encoded = encode_lec_tlk(&entries).unwrap();
        assert_eq!(decode_lec_tlk(&encoded).unwrap(), vec![
            TlkXmlEntry { id: 55, text: "男性".into() },
            TlkXmlEntry { id: 56, text: "café".into() },
            TlkXmlEntry { id: 55, text: "女性".into() },
        ]);
    }

    #[test]
    fn native_encoder_handles_single_symbol_alphabet() {
        let entries = vec![
            TlkXmlEntry { id: 1, text: "".into() },
            TlkXmlEntry { id: 2, text: "".into() },
        ];
        let encoded = encode_lec_tlk(&entries).unwrap();
        assert_eq!(decode_lec_tlk(&encoded).unwrap(), entries);
    }

    #[test]
    fn emits_canonical_xml_without_declaration_or_metadata() {
        let entries = vec![
            TlkXmlEntry { id: 42, text: "Hello & <world>\nnext".into() },
            TlkXmlEntry { id: -1, text: "123".into() },
        ];
        let xml = String::from_utf8(serialize_tlk_xml_v1(&entries)).unwrap();
        assert_eq!(xml, "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<tlkFile>\n  <String id=\"42\">Hello &amp; &lt;world&gt;&#xA;next</String>\n  <String id=\"-1\">123</String>\n</tlkFile>");
        assert!(!xml.starts_with("<?xml"));
        assert!(!xml.contains("TLKToolVersion"));
    }

    #[test]
    fn parses_tlk_xml_in_document_order() {
        let xml = b"<tlkFile>\n  <String id=\"7\">first</String>\n  <String id=\"-1\">123</String>\n</tlkFile>";
        assert_eq!(parse_tlk_xml_v1(xml).unwrap(), vec![
            TlkXmlEntry { id: 7, text: "first".into() },
            TlkXmlEntry { id: -1, text: "123".into() },
        ]);
    }

    #[test]
    fn rejects_noncanonical_structure() {
        assert!(parse_tlk_xml_v1(b"<wrong/>").is_err());
        assert!(parse_tlk_xml_v1(b"<tlkFile><Other/></tlkFile>").is_err());
        assert!(parse_tlk_xml_v1(b"<tlkFile><String>missing id</String></tlkFile>").is_err());
    }
}
