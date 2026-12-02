//! Zero-dependency XML parser tailored to RFC 4287 Atom feeds and IGN `gpf_dl` extensions.
//!
//! Handles XML declarations, comments, CDATA sections, self-closing tags, namespace-prefixed
//! tag and attribute names (`gpf_dl:pagecount`, `gpf_dl:length`, etc.), and standard XML/HTML
//! numeric and named entities.

use anyhow::{anyhow, Result};

/// Minimal XML element node preserving local tag names, attributes, child elements, and text.
#[derive(Debug, Clone)]
pub struct XmlNode {
    /// Raw tag name (possibly namespace-prefixed, e.g. `gpf_dl:zone`).
    pub tag: String,
    /// `(attr_name, decoded_value)` pairs.
    pub attrs: Vec<(String, String)>,
    /// Ordered child elements.
    pub children: Vec<XmlNode>,
    /// Concatenated decoded character data inside this element.
    pub text: String,
}

impl XmlNode {
    /// Return the local tag name without any XML namespace prefix (e.g. `gpf_dl:zone` -> `zone`).
    pub fn local_name(&self) -> &str {
        self.tag
            .rsplit_once(':')
            .map(|(_, l)| l)
            .unwrap_or(&self.tag)
    }

    /// Look up an attribute by exact name or by local name (ignoring any namespace prefix).
    pub fn attr(&self, local: &str) -> Option<&str> {
        for (k, v) in &self.attrs {
            if k == local || k.rsplit_once(':').is_some_and(|(_, l)| l == local) {
                return Some(v.as_str());
            }
        }
        None
    }

    /// Return trimmed text content if non-empty.
    pub fn text_trimmed(&self) -> Option<&str> {
        let t = self.text.trim();
        if t.is_empty() {
            None
        } else {
            Some(t)
        }
    }
}

/// Decode standard XML/HTML character references (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`,
/// `&#123;`, `&#x1F;`, and common French HTML entities like `&eacute;`, `&nbsp;`).
pub fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(rel_end) = input[i + 1..].find(';') {
                if rel_end <= 16 {
                    let ent = &input[i + 1..i + 1 + rel_end];
                    if let Some(decoded) = decode_one_entity(ent) {
                        out.push_str(&decoded);
                        i += rel_end + 2;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_one_entity(ent: &str) -> Option<String> {
    if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
        return u32::from_str_radix(hex, 16)
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string());
    }
    if let Some(dec) = ent.strip_prefix('#') {
        return dec
            .parse::<u32>()
            .ok()
            .and_then(char::from_u32)
            .map(|c| c.to_string());
    }
    let s = match ent {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => " ",
        "eacute" => "é",
        "egrave" => "è",
        "ecirc" => "ê",
        "agrave" => "à",
        "acirc" => "â",
        "ccedil" => "ç",
        "ocirc" => "ô",
        "ugrave" => "ù",
        "ucirc" => "û",
        "icirc" => "î",
        "iuml" => "ï",
        "Eacute" => "É",
        "Agrave" => "À",
        "laquo" => "«",
        "raquo" => "»",
        "rsquo" => "’",
        "reg" => "®",
        _ => return None,
    };
    Some(s.to_string())
}

/// Parse an XML document string into its root [`XmlNode`].
pub fn parse_xml(input: &str) -> Result<XmlNode> {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;

    // Strip optional UTF-8 BOM
    if input.starts_with('\u{feff}') {
        pos = 3;
    }

    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            if input[pos..].starts_with("<!--") {
                if let Some(end) = input[pos + 4..].find("-->") {
                    pos += 4 + end + 3;
                    continue;
                }
                return Err(anyhow!("Unterminated XML comment"));
            }
            if input[pos..].starts_with("<![CDATA[") {
                if let Some(end) = input[pos + 9..].find("]]>") {
                    let cdata = &input[pos + 9..pos + 9 + end];
                    if let Some(top) = stack.last_mut() {
                        top.text.push_str(cdata);
                    }
                    pos += 9 + end + 3;
                    continue;
                }
                return Err(anyhow!("Unterminated CDATA section"));
            }
            if input[pos..].starts_with("<?") {
                if let Some(end) = input[pos + 2..].find("?>") {
                    pos += 2 + end + 2;
                    continue;
                }
                return Err(anyhow!("Unterminated XML processing instruction"));
            }
            if input[pos..].starts_with("<!") {
                if let Some(end) = input[pos + 2..].find('>') {
                    pos += 2 + end + 1;
                    continue;
                }
                return Err(anyhow!("Unterminated XML declaration"));
            }
            if input[pos..].starts_with("</") {
                let end = input[pos + 2..]
                    .find('>')
                    .ok_or_else(|| anyhow!("Unterminated closing XML tag"))?;
                pos += 2 + end + 1;
                if let Some(finished) = stack.pop() {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(finished);
                    } else {
                        root = Some(finished);
                    }
                }
                continue;
            }

            // Opening or self-closing tag
            let (node, self_closing, next_pos) = parse_open_tag(input, pos)?;
            pos = next_pos;
            if self_closing {
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            } else {
                stack.push(node);
            }
        } else {
            let next_lt = input[pos..]
                .find('<')
                .map(|rel| pos + rel)
                .unwrap_or(bytes.len());
            if let Some(top) = stack.last_mut() {
                top.text.push_str(&decode_entities(&input[pos..next_lt]));
            }
            pos = next_lt;
        }
    }

    root.ok_or_else(|| anyhow!("Empty or invalid XML document"))
}

fn parse_open_tag(input: &str, start: usize) -> Result<(XmlNode, bool, usize)> {
    let bytes = input.as_bytes();
    let mut i = start + 1; // skip '<'
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let name_start = i;
    while i < bytes.len()
        && !bytes[i].is_ascii_whitespace()
        && bytes[i] != b'>'
        && bytes[i] != b'/'
    {
        i += 1;
    }
    let tag = input[name_start..i].to_string();
    if tag.is_empty() {
        return Err(anyhow!("Empty XML tag name at byte {start}"));
    }

    let mut attrs = Vec::new();
    let mut self_closing = false;

    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(anyhow!("Unexpected EOF inside XML tag <{tag}>"));
        }
        if bytes[i] == b'>' {
            i += 1;
            break;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
            self_closing = true;
            i += 2;
            break;
        }

        // Attribute name
        let ak_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let attr_name = input[ak_start..i].to_string();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let av_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err(anyhow!("Unterminated attribute value in <{tag}>"));
                }
                let val = decode_entities(&input[av_start..i]);
                i += 1;
                attrs.push((attr_name, val));
            } else {
                let av_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                let val = decode_entities(&input[av_start..i]);
                attrs.push((attr_name, val));
            }
        } else if !attr_name.is_empty() {
            attrs.push((attr_name, String::new()));
        }
    }

    Ok((
        XmlNode {
            tag,
            attrs,
            children: Vec::new(),
            text: String::new(),
        },
        self_closing,
        i,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ign_atom_feed_with_gpf_dl_namespaces() {
        let sample = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom"
      xmlns:gpf_dl="https://data.geopf.fr/annexes/ressources/xsd/gpf_dl.xsd"
      gpf_dl:pagecount="4" gpf_dl:totalentries="192">
  <title>BD ORTHO&reg; &amp; MNT</title>
  <entry>
    <title>BDORTHO_2-0_RVB-0M50_JP2-E080_LAMB93_D005_2023-01-01</title>
    <link href="https://data.geopf.fr/telechargement/download/BDORTHO/foo/bar.7z.001"
          gpf_dl:length="1073741824" type="application/x-7z-compressed"/>
    <gpf_dl:zone term="D005" label="Hautes-Alpes"/>
  </entry>
</feed>"#;

        let root = parse_xml(sample).unwrap();
        assert_eq!(root.local_name(), "feed");
        assert_eq!(root.attr("pagecount"), Some("4"));
        assert_eq!(root.attr("totalentries"), Some("192"));
        assert_eq!(
            root.children[0].text_trimmed(),
            Some("BD ORTHO® & MNT")
        );
        let entry = &root.children[1];
        assert_eq!(entry.local_name(), "entry");
        let link = entry
            .children
            .iter()
            .find(|c| c.local_name() == "link")
            .unwrap();
        assert_eq!(link.attr("length"), Some("1073741824"));
        let zone = entry
            .children
            .iter()
            .find(|c| c.local_name() == "zone")
            .unwrap();
        assert_eq!(zone.attr("term"), Some("D005"));
        assert_eq!(zone.attr("label"), Some("Hautes-Alpes"));
    }
}
