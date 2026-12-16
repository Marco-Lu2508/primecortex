//! PDF text-op and XML tag/entity scanners extracted from attachments (T50 size cap).

pub(crate) fn extract_pdf_text_ops(stream: &[u8], out: &mut Vec<String>) {
    let text = String::from_utf8_lossy(stream);
    // Extract literal strings `( ... )` and hex strings `<...>` inside `BT ... ET` blocks
    let mut rest = text.as_ref();
    while let Some(bt) = rest.find("BT") {
        // SAFETY-UTF8: `bt + 2` crosses the ASCII `BT` matched by `find`.
        #[allow(clippy::string_slice)]
        let after_bt = &rest[bt + 2..];
        let Some(et) = after_bt.find("ET") else {
            break;
        };
        // SAFETY-UTF8: `et` is the byte index of `ET` in `after_bt` per `find` on the same string.
        #[allow(clippy::string_slice)]
        let block = &after_bt[..et];
        let mut line = String::new();
        let bytes = block.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'(' {
                i += 1;
                let mut depth = 1usize;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                        match bytes[i] {
                            b'n' => line.push('\n'),
                            b'r' => line.push('\r'),
                            b't' => line.push('\t'),
                            c => line.push(c as char),
                        }
                    } else if bytes[i] == b'(' {
                        depth += 1;
                        line.push('(');
                    } else if bytes[i] == b')' {
                        depth -= 1;
                        if depth > 0 {
                            line.push(')');
                        }
                    } else if bytes[i].is_ascii_graphic() || bytes[i] == b' ' {
                        line.push(bytes[i] as char);
                    }
                    i += 1;
                }
            } else if bytes[i] == b'<' && i + 1 < bytes.len() && bytes[i + 1] != b'<' {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'>' {
                    i += 1;
                }
                let hex = {
                    // SAFETY-UTF8: `start`/`i` are ASCII-delimiter (`<`/`>`) positions inside `block`; hex runs are ASCII.
                    #[allow(clippy::string_slice)]
                    &block[start..i]
                };
                decode_pdf_hex_string(hex, &mut line);
                i += 1;
            } else {
                i += 1;
            }
        }
        let cleaned = line.trim();
        if !cleaned.is_empty() {
            out.push(cleaned.to_owned());
        }
        // SAFETY-UTF8: `et + 2` crosses the ASCII `ET` found by `find`.
        rest = {
            #[allow(clippy::string_slice)]
            {
                &after_bt[et + 2..]
            }
        };
    }
}

pub(crate) fn decode_pdf_hex_string(hex: &str, out: &mut String) {
    let clean: Vec<u8> = hex.bytes().filter(|b| b.is_ascii_hexdigit()).collect();
    if clean.len() < 2 {
        return;
    }
    let mut bytes = Vec::with_capacity(clean.len() / 2);
    for pair in clean.chunks(2) {
        let hi = hex_val(pair[0]);
        let lo = if pair.len() == 2 { hex_val(pair[1]) } else { 0 };
        bytes.push((hi << 4) | lo);
    }
    for &b in &bytes {
        if (0x20..=0x7e).contains(&b) {
            out.push(b as char);
        }
    }
}

pub(crate) fn hex_val(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => 0,
    }
}

// ============================================================================
// XML & byte helpers
// ============================================================================

pub(crate) fn extract_xml_tag_texts(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(pos) = rest.find(&open) {
        // SAFETY-UTF8: `pos + open.len()` crosses the ASCII `<tag` matched by `find` on the same string.
        #[allow(clippy::string_slice)]
        let after = &rest[pos + open.len()..];
        // Ensure exact tag boundary (`>`, whitespace, or `/`)
        let next = after.as_bytes().first().copied().unwrap_or(0);
        if next != b'>' && next != b' ' && next != b'/' && next != b'\t' && next != b'\n' {
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else {
            break;
        };
        if gt > 0 && after.as_bytes()[gt - 1] == b'/' {
            // Self-closing tag `<w:t/>`
            // SAFETY-UTF8: `gt + 1` crosses the ASCII `>` found by `find`.
            rest = {
                #[allow(clippy::string_slice)]
                {
                    &after[gt + 1..]
                }
            };
            continue;
        }
        // SAFETY-UTF8: `gt + 1` crosses the ASCII `>`.
        #[allow(clippy::string_slice)]
        let content_start = &after[gt + 1..];
        let Some(end) = content_start.find(&close) else {
            break;
        };
        // SAFETY-UTF8: `end` is the byte index of `close` in `content_start` per `find` on the same string.
        #[allow(clippy::string_slice)]
        let content = &content_start[..end];
        out.push(decode_xml_entities(content));
        // SAFETY-UTF8: `end + close.len()` crosses the ASCII close tag.
        rest = {
            #[allow(clippy::string_slice)]
            {
                &content_start[end + close.len()..]
            }
        };
    }
    out
}

pub(crate) fn decode_xml_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = s
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'");
    // Numeric character refs `&#123;` / `&#x1F;`
    while let Some(start) = out.find("&#") {
        // SAFETY-UTF8: `start + 2` crosses the ASCII `&#` matched by `find`.
        #[allow(clippy::string_slice)]
        let after = &out[start + 2..];
        let Some(semi) = after.find(';') else {
            break;
        };
        // SAFETY-UTF8: `semi` is the byte index of `;` in `after` per `find` on the same string.
        #[allow(clippy::string_slice)]
        let code_str = &after[..semi];
        let parsed = if let Some(hex) = code_str
            .strip_prefix('x')
            .or_else(|| code_str.strip_prefix('X'))
        {
            u32::from_str_radix(hex, 16).ok()
        } else {
            code_str.parse::<u32>().ok()
        };
        if let Some(ch) = parsed.and_then(char::from_u32) {
            let mut next = String::with_capacity(out.len());
            // SAFETY-UTF8: `start` is a boundary per `find` on `out`.
            #[allow(clippy::string_slice)]
            let before = &out[..start];
            // SAFETY-UTF8: `semi + 1` crosses the ASCII `;` in `after`.
            #[allow(clippy::string_slice)]
            let tail = &after[semi + 1..];
            next.push_str(before);
            next.push(ch);
            next.push_str(tail);
            out = next;
        } else {
            break;
        }
    }
    out
}

