//! XML-RPC codec for the rtorrent client: an encoder for the subset
//! rtorrent needs, a decoder for the same shapes plus fault messages, and a
//! small pull parser. Hand-rolled to avoid dxr/xmlrpc and their proc-macro
//! crates.

#[derive(Debug, Clone)]
pub(super) enum XmlValue {
    String(String),
    Int(i64),
    Bool(bool),
    Array(Vec<XmlValue>),
    /// `<base64>`, for handing a whole `.torrent` to
    /// `load.raw_start_verbose` in the live smokes. Test-only.
    #[cfg(test)]
    Base64(Vec<u8>),
}

impl XmlValue {
    pub(super) fn as_string(&self) -> Option<&str> {
        match self {
            XmlValue::String(s) => Some(s),
            _ => None,
        }
    }
    pub(super) fn as_int(&self) -> Option<i64> {
        match self {
            XmlValue::Int(i) => Some(*i),
            _ => None,
        }
    }
    pub(super) fn into_array(self) -> Option<Vec<XmlValue>> {
        match self {
            XmlValue::Array(a) => Some(a),
            _ => None,
        }
    }
}

pub(super) fn encode_request(method: &str, params: &[XmlValue]) -> String {
    let mut s = String::with_capacity(256);
    s.push_str("<?xml version=\"1.0\"?><methodCall><methodName>");
    s.push_str(&xml_text_escape(method));
    s.push_str("</methodName><params>");
    for p in params {
        s.push_str("<param>");
        encode_value(p, &mut s);
        s.push_str("</param>");
    }
    s.push_str("</params></methodCall>");
    s
}

pub(super) fn encode_value(v: &XmlValue, out: &mut String) {
    out.push_str("<value>");
    match v {
        XmlValue::String(s) => {
            out.push_str("<string>");
            out.push_str(&xml_text_escape(s));
            out.push_str("</string>");
        }
        XmlValue::Int(i) => {
            out.push_str("<i8>");
            out.push_str(&i.to_string());
            out.push_str("</i8>");
        }
        XmlValue::Bool(b) => {
            out.push_str("<boolean>");
            out.push_str(if *b { "1" } else { "0" });
            out.push_str("</boolean>");
        }
        XmlValue::Array(a) => {
            out.push_str("<array><data>");
            for inner in a {
                encode_value(inner, out);
            }
            out.push_str("</data></array>");
        }
        #[cfg(test)]
        XmlValue::Base64(bytes) => {
            use base64::{Engine, engine::general_purpose};
            out.push_str("<base64>");
            out.push_str(&general_purpose::STANDARD.encode(bytes));
            out.push_str("</base64>");
        }
    }
    out.push_str("</value>");
}

pub(super) fn xml_text_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

/// Escape for a value inside an rtorrent command string such as
/// `d.custom1.set="value"`. Despite the name this is not an XML escape:
/// rtorrent's command parser re-parses the string and takes backslash
/// escapes inside double quotes.
pub(super) fn xml_attr_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(c),
        }
    }
    out
}

/// The single `<param>` value, or the fault string as `Err`.
pub(super) fn decode_response(xml: &str) -> Result<XmlValue, String> {
    let mut p = Parser::new(xml);
    p.expect_open("methodResponse")?;
    let tag = p.peek_open().ok_or("malformed XML-RPC response")?;
    match tag {
        "params" => {
            p.expect_open("params")?;
            p.expect_open("param")?;
            let v = decode_value(&mut p)?;
            p.expect_close("param")?;
            // rtorrent sends one param; skip any extras.
            while p.peek_open() == Some("param") {
                p.expect_open("param")?;
                let _ = decode_value(&mut p)?;
                p.expect_close("param")?;
            }
            p.expect_close("params")?;
            p.expect_close("methodResponse")?;
            Ok(v)
        }
        "fault" => {
            p.expect_open("fault")?;
            let v = decode_value(&mut p)?;
            p.expect_close("fault")?;
            p.expect_close("methodResponse")?;
            // The fault is a {faultCode, faultString} struct; the string
            // is read straight from the raw XML.
            let msg = fault_message(xml).unwrap_or_else(|| "(no fault message)".to_string());
            let _ = v;
            Err(format!("rtorrent fault: {msg}"))
        }
        other => Err(format!("unexpected XML-RPC response tag: {other}")),
    }
}

pub(super) fn fault_message(xml: &str) -> Option<String> {
    let needle = "<name>faultString</name>";
    let idx = xml.find(needle)?;
    let rest = &xml[idx + needle.len()..];
    let s_start = rest.find("<string>")?;
    let from = &rest[s_start + "<string>".len()..];
    let s_end = from.find("</string>")?;
    Some(xml_text_unescape(&from[..s_end]))
}

pub(super) fn xml_text_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Recursion limit for `decode_value`. Real responses nest 2-3 levels;
/// without a limit a deeply nested `<array>` overflows the stack.
pub(super) const MAX_NESTING_DEPTH: usize = 256;

pub(super) fn decode_value(p: &mut Parser) -> Result<XmlValue, String> {
    decode_value_with_depth(p, 0)
}

fn decode_value_with_depth(p: &mut Parser, depth: usize) -> Result<XmlValue, String> {
    if depth > MAX_NESTING_DEPTH {
        return Err(format!(
            "XML-RPC value nesting exceeds limit of {MAX_NESTING_DEPTH}"
        ));
    }
    p.expect_open("value")?;
    // `<value>bare text</value>` is a legal string (the `_` arm).
    let inner_tag = p.peek_open();
    let v = match inner_tag {
        Some("string") => {
            if p.open_tag_or_empty("string")? {
                XmlValue::String(String::new())
            } else {
                let s = p.read_text_until("</string>")?;
                XmlValue::String(xml_text_unescape(s))
            }
        }
        Some("i4") | Some("int") => {
            let tag = inner_tag.unwrap();
            p.consume_open_tag(tag)?;
            let s = p.read_text_until(&format!("</{tag}>"))?;
            let i = s
                .trim()
                .parse::<i64>()
                .map_err(|e| format!("XML-RPC int parse: {e}"))?;
            XmlValue::Int(i)
        }
        Some("i8") => {
            p.expect_open("i8")?;
            let s = p.read_text_until("</i8>")?;
            let i = s
                .trim()
                .parse::<i64>()
                .map_err(|e| format!("XML-RPC i8 parse: {e}"))?;
            XmlValue::Int(i)
        }
        Some("boolean") => {
            p.expect_open("boolean")?;
            let s = p.read_text_until("</boolean>")?;
            XmlValue::Bool(s.trim() != "0")
        }
        Some("array") => {
            p.expect_open("array")?;
            let mut items = Vec::new();
            // rtorrent 0.16 answers an empty list (no torrents) with
            // `<data/>`. Requiring `<data>` made an empty client read as
            // unreachable.
            if !p.open_tag_or_empty("data")? {
                while p.peek_open() == Some("value") {
                    items.push(decode_value_with_depth(p, depth + 1)?);
                }
                p.expect_close("data")?;
            }
            p.expect_close("array")?;
            XmlValue::Array(items)
        }
        Some("struct") => {
            // Structs appear only in faults, which `fault_message` reads.
            p.expect_open("struct")?;
            p.skip_to_close("struct")?;
            XmlValue::String(String::new())
        }
        _ => {
            // `read_text_until` consumes `</value>`, hence the early return.
            let s = p.read_text_until("</value>")?;
            return Ok(XmlValue::String(xml_text_unescape(s.trim())));
        }
    };
    p.expect_close("value")?;
    Ok(v)
}

/// Pull parser for well-formed XML-RPC responses only: ASCII tag names, no
/// CDATA, namespaces or processing instructions beyond the `<?xml?>`
/// prolog. rtorrent's responses fit.
pub(super) struct Parser<'a> {
    buf: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(s: &'a str) -> Self {
        let mut pos = 0;
        let trimmed = s.trim_start();
        pos += s.len() - trimmed.len();
        if trimmed.starts_with("<?xml")
            && let Some(end) = trimmed.find("?>")
        {
            pos += end + 2;
        }
        Self { buf: s, pos }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.buf.len() {
            let c = self.buf.as_bytes()[self.pos];
            if matches!(c, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek_open(&mut self) -> Option<&'a str> {
        self.skip_ws();
        let rest = self.buf.get(self.pos..)?;
        if !rest.starts_with('<') || rest.starts_with("</") {
            return None;
        }
        let end = rest.find('>')?;
        let tag_inner = &rest[1..end];
        // Tag name ends at whitespace or the `/` of a self-closing tag.
        let name_end = tag_inner
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(tag_inner.len());
        Some(&tag_inner[..name_end])
    }

    fn consume_open_tag(&mut self, tag: &str) -> Result<(), String> {
        self.skip_ws();
        let expected = format!("<{tag}>");
        if self.buf[self.pos..].starts_with(&expected) {
            self.pos += expected.len();
            Ok(())
        } else {
            Err(format!(
                "XML parse: expected <{tag}> at position {}",
                self.pos
            ))
        }
    }

    fn expect_open(&mut self, tag: &str) -> Result<(), String> {
        self.consume_open_tag(tag)
    }

    /// `<tag>`, or the empty element `<tag/>` / `<tag />`. True for
    /// the self-closing form, which has no closing tag to expect.
    fn open_tag_or_empty(&mut self, tag: &str) -> Result<bool, String> {
        self.skip_ws();
        let rest = &self.buf[self.pos..];
        for (form, empty) in [
            (format!("<{tag}>"), false),
            (format!("<{tag}/>"), true),
            (format!("<{tag} />"), true),
        ] {
            if rest.starts_with(&form) {
                self.pos += form.len();
                return Ok(empty);
            }
        }
        Err(format!(
            "XML parse: expected <{tag}> at position {}",
            self.pos
        ))
    }

    fn expect_close(&mut self, tag: &str) -> Result<(), String> {
        self.skip_ws();
        let expected = format!("</{tag}>");
        if self.buf[self.pos..].starts_with(&expected) {
            self.pos += expected.len();
            Ok(())
        } else {
            Err(format!(
                "XML parse: expected </{tag}> at position {}",
                self.pos
            ))
        }
    }

    fn read_text_until(&mut self, end_marker: &str) -> Result<&'a str, String> {
        let rest = &self.buf[self.pos..];
        let idx = rest
            .find(end_marker)
            .ok_or_else(|| format!("XML parse: no {end_marker} found"))?;
        let text = &rest[..idx];
        self.pos += idx + end_marker.len();
        Ok(text)
    }

    fn skip_to_close(&mut self, tag: &str) -> Result<(), String> {
        let close = format!("</{tag}>");
        let rest = &self.buf[self.pos..];
        let idx = rest
            .find(&close)
            .ok_or_else(|| format!("XML parse: no {close} found"))?;
        self.pos += idx + close.len();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    //! The codec's parse branches, plus a corpus of malformed inputs that
    //! must come back `Err`, never panic.
    use super::*;
    use rstest::rstest;

    // ── Empty elements ────────────────────────────────────────────────

    #[test]
    fn an_empty_list_is_the_self_closing_data_element() {
        // rtorrent 0.16's live answer to d.multicall2 with no torrents.
        let xml = r#"<?xml version="1.0"?><methodResponse><params><param><value><array><data/></array></value></param></params></methodResponse>"#;
        assert_eq!(
            decode_response(xml).unwrap().into_array().map(|a| a.len()),
            Some(0)
        );
        let spaced = r#"<methodResponse><params><param><value><array><data /></array></value></param></params></methodResponse>"#;
        assert_eq!(
            decode_response(spaced)
                .unwrap()
                .into_array()
                .map(|a| a.len()),
            Some(0)
        );
    }

    #[test]
    fn an_empty_string_may_be_self_closing() {
        let xml = r#"<methodResponse><params><param><value><array><data><value><string/></value><value><string>x</string></value></data></array></value></param></params></methodResponse>"#;
        let items = decode_response(xml).unwrap().into_array().unwrap();
        assert_eq!(items[0].as_string(), Some(""));
        assert_eq!(items[1].as_string(), Some("x"));
    }
    // ── XML escape / unescape ─────────────────────────────────────────
    // Every magnet URI carries `&`, so a regression here corrupts adds.

    #[test]
    fn xml_text_escape_handles_three_xml_text_entities() {
        // Only `&`, `<`, `>` are escaped; quotes are legal in a text node.
        assert_eq!(xml_text_escape("a&b<c>d"), "a&amp;b&lt;c&gt;d");
        assert_eq!(xml_text_escape(r#"'"#), "'");
        assert_eq!(xml_text_escape(r#"""#), "\"");
    }

    #[test]
    fn xml_text_escape_leaves_safe_chars_alone() {
        let s = "Show: 12 — résumé 漢字";
        assert_eq!(xml_text_escape(s), s);
    }

    #[test]
    fn xml_attr_escape_is_backslash_quote_escape() {
        // rtorrent's command-string convention, not an XML escape.
        assert_eq!(xml_attr_escape(r#"a"b\c"#), r#"a\"b\\c"#);
        assert_eq!(xml_attr_escape("a<b>c&d"), "a<b>c&d");
    }

    #[test]
    fn unescape_inverts_escape_on_text() {
        let original = "a&b<c>d";
        let escaped = xml_text_escape(original);
        assert_eq!(xml_text_unescape(&escaped), original);
    }

    // ── Decode primitives ─────────────────────────────────────────────

    fn wrap_methodresponse(value_xml: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?><methodResponse><params><param>{value_xml}</param></params></methodResponse>"
        )
    }

    #[test]
    fn decode_string_value() {
        let xml = wrap_methodresponse("<value><string>hello</string></value>");
        match decode_response(&xml).unwrap() {
            XmlValue::String(s) => assert_eq!(s, "hello"),
            other => panic!("expected String, got {other:?}"),
        }
    }

    #[test]
    fn decode_string_unescapes_entities() {
        let xml =
            wrap_methodresponse("<value><string>Show &amp; Tell &lt;2024&gt;</string></value>");
        match decode_response(&xml).unwrap() {
            XmlValue::String(s) => assert_eq!(s, "Show & Tell <2024>"),
            other => panic!("expected String, got {other:?}"),
        }
    }

    #[test]
    fn decode_implicit_string_without_explicit_type_tag() {
        let xml = wrap_methodresponse("<value>bare</value>");
        match decode_response(&xml).unwrap() {
            XmlValue::String(s) => assert_eq!(s, "bare"),
            other => panic!("expected String, got {other:?}"),
        }
    }

    #[rstest]
    #[case("<i4>42</i4>", 42)]
    #[case("<int>42</int>", 42)]
    #[case("<i8>9223372036854775807</i8>", i64::MAX)]
    #[case("<i4>-1</i4>", -1)]
    #[case("<i4>  17  </i4>", 17)] // trim whitespace per spec
    fn decode_integer_variants(#[case] inner: &str, #[case] expected: i64) {
        // rtorrent mixes them: i8 for sizes and rates, i4 for state codes.
        let xml = wrap_methodresponse(&format!("<value>{inner}</value>"));
        match decode_response(&xml).unwrap() {
            XmlValue::Int(i) => assert_eq!(i, expected),
            other => panic!("expected Int, got {other:?}"),
        }
    }

    #[rstest]
    #[case("0", false)]
    #[case("1", true)]
    fn decode_boolean_canonical(#[case] inner: &str, #[case] expected: bool) {
        let xml = wrap_methodresponse(&format!("<value><boolean>{inner}</boolean></value>"));
        match decode_response(&xml).unwrap() {
            XmlValue::Bool(b) => assert_eq!(b, expected),
            other => panic!("expected Bool, got {other:?}"),
        }
    }

    #[test]
    fn decode_boolean_treats_anything_nonzero_as_true() {
        // Anything but `0` reads as true.
        let xml = wrap_methodresponse("<value><boolean>true</boolean></value>");
        match decode_response(&xml).unwrap() {
            XmlValue::Bool(true) => {}
            other => panic!("expected Bool(true), got {other:?}"),
        }
    }

    #[test]
    fn decode_empty_array() {
        let xml = wrap_methodresponse("<value><array><data></data></array></value>");
        match decode_response(&xml).unwrap() {
            XmlValue::Array(items) => assert!(items.is_empty()),
            other => panic!("expected empty Array, got {other:?}"),
        }
    }

    #[test]
    fn decode_array_of_mixed_values() {
        let xml = wrap_methodresponse(
            "<value><array><data>\
             <value><string>abc</string></value>\
             <value><i8>42</i8></value>\
             <value><boolean>1</boolean></value>\
             </data></array></value>",
        );
        let v = decode_response(&xml).unwrap();
        let items = v.into_array().expect("Array");
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].as_string(), Some("abc"));
        assert_eq!(items[1].as_int(), Some(42));
        match &items[2] {
            XmlValue::Bool(true) => {}
            other => panic!("expected Bool(true), got {other:?}"),
        }
    }

    #[test]
    fn decode_nested_arrays() {
        // d.multicall2's shape. Deep nesting is covered further down.
        let xml = wrap_methodresponse(
            "<value><array><data>\
             <value><array><data>\
             <value><i4>1</i4></value>\
             <value><i4>2</i4></value>\
             </data></array></value>\
             </data></array></value>",
        );
        let outer = decode_response(&xml).unwrap().into_array().unwrap();
        assert_eq!(outer.len(), 1);
        let inner = outer.into_iter().next().unwrap().into_array().unwrap();
        assert_eq!(inner.len(), 2);
        assert_eq!(inner[0].as_int(), Some(1));
        assert_eq!(inner[1].as_int(), Some(2));
    }

    #[test]
    fn decode_struct_collapses_to_empty_string() {
        // Structs matter only in faults, read by `fault_message`.
        let xml = wrap_methodresponse(
            "<value><struct>\
             <member><name>a</name><value><string>x</string></value></member>\
             </struct></value>",
        );
        match decode_response(&xml).unwrap() {
            XmlValue::String(s) => assert_eq!(s, ""),
            other => panic!("expected empty String for struct, got {other:?}"),
        }
    }

    // ── Fault handling ────────────────────────────────────────────────

    #[test]
    fn decode_fault_returns_err_with_message() {
        // Callers match on the Err string, so a fault must never be Ok.
        let xml = r#"<?xml version="1.0"?><methodResponse><fault><value><struct>
            <member><name>faultCode</name><value><i4>-503</i4></value></member>
            <member><name>faultString</name><value><string>method not found</string></value></member>
        </struct></value></fault></methodResponse>"#;
        let err = decode_response(xml).unwrap_err();
        assert!(err.contains("rtorrent fault"), "got {err}");
        assert!(err.contains("method not found"), "got {err}");
    }

    #[test]
    fn fault_message_unescapes_entities_in_message() {
        // Fault strings can carry `<` / `>` around a method name.
        let xml = r#"<?xml version="1.0"?><methodResponse><fault><value><struct>
            <member><name>faultCode</name><value><i4>-503</i4></value></member>
            <member><name>faultString</name><value><string>bad &lt;target&gt;</string></value></member>
        </struct></value></fault></methodResponse>"#;
        assert_eq!(fault_message(xml), Some("bad <target>".to_string()));
    }

    #[test]
    fn fault_message_returns_none_when_absent() {
        let xml = "<?xml version=\"1.0\"?><methodResponse><params><param><value><i4>0</i4></value></param></params></methodResponse>";
        assert!(fault_message(xml).is_none());
    }

    // ── Encode round-trips ────────────────────────────────────────────

    #[test]
    fn encode_request_shape_is_well_formed() {
        let req = encode_request("d.multicall2", &[XmlValue::String("main".into())]);
        assert!(req.starts_with("<?xml version=\"1.0\"?><methodCall>"));
        assert!(req.contains("<methodName>d.multicall2</methodName>"));
        assert!(req.contains("<value><string>main</string></value>"));
        assert!(req.ends_with("</methodCall>"));
    }

    #[test]
    fn encode_request_escapes_unsafe_chars_in_method_name() {
        let req = encode_request("a&b", &[]);
        assert!(req.contains("<methodName>a&amp;b</methodName>"));
    }

    #[test]
    fn round_trip_string_via_methodresponse() {
        let original = "Show & Tell <Vol. \"1\">";
        let mut inner = String::new();
        encode_value(&XmlValue::String(original.into()), &mut inner);
        let xml = format!(
            "<?xml version=\"1.0\"?><methodResponse><params><param>{inner}</param></params></methodResponse>"
        );
        match decode_response(&xml).unwrap() {
            XmlValue::String(s) => assert_eq!(s, original),
            other => panic!("expected String, got {other:?}"),
        }
    }

    #[test]
    fn round_trip_int_array_via_methodresponse() {
        let mut inner = String::new();
        encode_value(
            &XmlValue::Array(vec![XmlValue::Int(1), XmlValue::Int(2), XmlValue::Int(-3)]),
            &mut inner,
        );
        let xml = format!(
            "<?xml version=\"1.0\"?><methodResponse><params><param>{inner}</param></params></methodResponse>"
        );
        let items = decode_response(&xml).unwrap().into_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].as_int(), Some(1));
        assert_eq!(items[1].as_int(), Some(2));
        assert_eq!(items[2].as_int(), Some(-3));
    }

    // ── Malformed input ───────────────────────────────────────────────
    // Each must come back `Err`, never panic. Add any input that ever
    // panicked.

    #[rstest]
    #[case("")] // empty
    #[case("<?xml version=\"1.0\"?>")] // only prolog
    #[case("<methodResponse>")] // truncated open
    #[case("<methodResponse></methodResponse>")] // empty body
    #[case("<methodResponse><params></params></methodResponse>")] // no <param>
    #[case("<methodResponse><params><param></param></params></methodResponse>")] // empty <param>
    #[case("<methodResponse><params><param><value>")] // truncated mid-value
    #[case(
        "<methodResponse><params><param><value><i4>not-a-number</i4></value></param></params></methodResponse>"
    )]
    #[case(
        "<methodResponse><params><param><value><i8>9999999999999999999999</i8></value></param></params></methodResponse>"
    )] // i64 overflow
    #[case(
        "<methodResponse><params><param><value><array></array></value></param></params></methodResponse>"
    )] // array missing <data>
    #[case(
        "<methodResponse><params><param><value><array><data><value><i4>1</i4></value></data></value></param></params></methodResponse>"
    )] // unclosed array
    #[case("<methodResponse><randomtag/></methodResponse>")] // unexpected top-level
    fn malformed_input_returns_err_not_panic(#[case] xml: &str) {
        let result = decode_response(xml);
        assert!(result.is_err(), "expected Err for {xml:?}, got {result:?}");
    }

    #[test]
    fn deeply_nested_array_returns_err_without_stack_overflow() {
        // Without `MAX_NESTING_DEPTH` this overflows the 2 MiB test
        // thread stack and aborts the process.
        let mut xml = String::from("<?xml version=\"1.0\"?><methodResponse><params><param>");
        let depth = MAX_NESTING_DEPTH * 4;
        for _ in 0..depth {
            xml.push_str("<value><array><data>");
        }
        xml.push_str("<value><i4>1</i4></value>");
        for _ in 0..depth {
            xml.push_str("</data></array></value>");
        }
        xml.push_str("</param></params></methodResponse>");

        let result = decode_response(&xml);
        assert!(result.is_err(), "expected depth-limit Err, got {result:?}");
        let err = result.unwrap_err();
        assert!(
            err.contains("nesting exceeds"),
            "expected depth-limit message, got {err}"
        );
    }
}
