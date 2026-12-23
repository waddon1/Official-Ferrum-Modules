//! Project Milan `tlk-xml-v1` conversion boundary.
//!
//! The XML representation is deliberately deterministic. Huffman/TLK binary
//! parsing and writing are delegated to an LEC-compatible codec, because a
//! generic TLK reader/writer would risk changing ME3's string ordering,
//! duplicate male/female references, or Huffman encoding semantics.

use std::io::{Read, Seek};

use crate::{installer::DeltaVerification, jpatch};

/// One TLK entry in original on-disk order. For negative IDs, `text` carries
/// the invariant-culture flags/offset integer exactly as ME3Tweaks emits it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlkXmlEntry {
    pub id: i32,
    pub text: String,
}

/// Adapter implemented by the LEC-compatible backend.
pub trait MilanTlkCodec {
    /// Decode compressed ME2/ME3/LE2/LE3 TLK bytes to entries in source order.
    fn decode_tlk(&self, compressed: &[u8]) -> Result<Vec<TlkXmlEntry>, String>;
    /// Encode entries using LEC's HuffmanCompression.SaveToTlkStream semantics.
    fn encode_tlk(&self, entries: &[TlkXmlEntry]) -> Result<Vec<u8>, String>;
}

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

/// Emit the exact tlk-xml-v1 shape: no XML declaration, no BOM, no metadata,
/// original entry order, two-space indentation and LF line endings.
pub fn serialize_tlk_xml_v1(entries: &[TlkXmlEntry]) -> Vec<u8> {
    let mut xml = String::from("<tlkFile>\n");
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

/// Convert a compressed TLK to the canonical Milan delta input.
pub fn decompress_tlk_xml_v1<C: MilanTlkCodec>(codec: &C, compressed: &[u8]) -> Result<Vec<u8>, String> {
    let entries = codec.decode_tlk(compressed)?;
    Ok(serialize_tlk_xml_v1(&entries))
}

/// Convert canonical Milan XML back into the compressed TLK representation.
pub fn compress_tlk_xml_v1<C: MilanTlkCodec>(codec: &C, xml: &[u8]) -> Result<Vec<u8>, String> {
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
    compress_tlk_xml_v1(codec, patched_xml.get_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_canonical_xml_without_declaration_or_metadata() {
        let entries = vec![
            TlkXmlEntry { id: 42, text: "Hello & <world>\nnext".into() },
            TlkXmlEntry { id: -1, text: "123".into() },
        ];
        let xml = String::from_utf8(serialize_tlk_xml_v1(&entries)).unwrap();
        assert_eq!(xml, "<tlkFile>\n  <String id=\"42\">Hello &amp; &lt;world&gt;&#xA;next</String>\n  <String id=\"-1\">123</String>\n</tlkFile>");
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
