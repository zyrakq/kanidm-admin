// app/src/customization/sanitize.rs
//
// Parser-based allow-list SVG sanitizer for uploaded customization images
// (KA-02 / KA-19 remediation).
//
// The old implementation was a deny-list over raw tag/attribute text: it
// compared tag names without stripping namespace prefixes, never decoded
// XML character references before checking `href` schemes, ignored SMIL
// elements (<set>/<animate> rewriting `attributeName="href"`), passed
// `<style>` blocks and `<!DOCTYPE ... [<!ENTITY ...>]>` through, and was
// quadratic in the input length.
//
// This module parses the document with `roxmltree` (DTD parsing disabled)
// and re-serializes it from the parsed tree, so the output is built from
// *decoded* names and values only:
//
//   * Documents that are not well-formed XML are rejected.
//   * A DOCTYPE / DTD (and therefore any custom ENTITY) is rejected
//     before anything else (ParsingOptions { allow_dtd: false }).
//   * The root element must be `svg` in the SVG namespace.
//   * Every element must be in the SVG namespace and its local name must
//     be on a strict allow-list; anything else (including `<script>` in
//     any namespace, `<style>`, `<foreignObject>`, `<a>`, SMIL
//     `<animate>/<set>/<animateTransform>/<animateMotion>`, `<iframe>`,
//     `<object>`, `<embed>`, `<audio>`, `<video>`, `<handler>`,
//     `<listener>`, unknown elements) rejects the document. Element
//     names are matched case-insensitively against canonical SVG
//     spellings because XML resolves `<s:script>` / `<SCRIPT>`-style
//     tricks before we ever see the name.
//   * Attributes are allow-listed by canonical name; anything unknown
//     (`xml:base`, `attributeName`, `to`, `from`, `by`, `begin`, `dur`,
//     every `on*` handler) is dropped. `href` / `xlink:href` are only
//     kept for fragment references (`#id`) and, on `<image>`, for
//     `data:image/(png|jpeg|gif|webp);base64,...` payloads — the value is
//     read *after* XML entity decoding (so `&#106;avascript:` is
//     rejected). URL references inside presentation attributes
//     (`fill="url(...)"`) must be fragment-only. `style` is kept only
//     when it contains none of `url(`, `@import`, `expression`,
//     `javascript:`, `behavior`, `-moz-binding`.
//   * Comments and processing instructions (e.g. `<?xml-stylesheet?>`,
//     which could pull in an external stylesheet) are dropped; CDATA is
//     treated as text and re-escaped.
//   * Output is canonical and deterministic: `xmlns="http://www.w3.org/2000/svg"`
//     on the root, `xmlns:xlink` only when an xlink attribute is
//     emitted, canonical camelCase element/attribute names, XML-escaped
//     text and attribute values, self-closing empty elements.
//
// Residual risk: CSS in a `style` attribute is filtered by substring
// (no `url(`, `@import`, ...), which is more conservative than parsing
// it; a stylesheet cannot be smuggled in as an element because `<style>`
// is rejected. Uploads are only accepted over the authenticated
// management API (see handlers.rs).

use std::fmt;

use roxmltree::{Document, Node, ParsingOptions};

/// The SVG namespace URI.
pub const SVG_NS: &str = "http://www.w3.org/2000/svg";
/// The XLink namespace URI (for `xlink:href`).
const XLINK_NS: &str = "http://www.w3.org/1999/xlink";

/// Hard cap on the number of parsed XML nodes. The upload size limit
/// already bounds the input (512 KiB by default); this bounds the tree
/// built from a pathological document of minimal elements.
const MAX_NODES: u32 = 100_000;

/// Elements allowed in the output, in canonical SVG spelling. Matched
/// case-insensitively against the local name, emitted in canonical form.
/// Everything else rejects the document.
const ALLOWED_ELEMENTS: &[&str] = &[
    // Structure / paint servers
    "svg",
    "g",
    "defs",
    "symbol",
    "use",
    "title",
    "desc",
    "pattern",
    "marker",
    "mask",
    "clipPath",
    "linearGradient",
    "radialGradient",
    "stop",
    "filter",
    // Shapes and text
    "path",
    "rect",
    "circle",
    "ellipse",
    "line",
    "polyline",
    "polygon",
    "text",
    "tspan",
    "textPath",
    "image",
    // Filter primitives (feImage excluded: it can reference external
    // content through `href`, which we do not need to support).
    "feGaussianBlur",
    "feOffset",
    "feBlend",
    "feColorMatrix",
    "feComposite",
    "feFlood",
    "feMerge",
    "feMergeNode",
    "feMorphology",
    "feDropShadow",
    "feTurbulence",
    "feDisplacementMap",
    "feConvolveMatrix",
    "feComponentTransfer",
    "feFuncA",
    "feFuncB",
    "feFuncG",
    "feFuncR",
    "feTile",
    "feDiffuseLighting",
    "feSpecularLighting",
    "feDistantLight",
    "fePointLight",
    "feSpotLight",
];

/// Attributes allowed in the output, in canonical SVG spelling. Matched
/// case-insensitively against the local name, emitted in canonical form.
/// Names not on this list are dropped (this is what removes `on*`
/// handlers, `xml:base`, SMIL `attributeName`/`to`/`from`/`by`/`begin`/
/// `dur`, `requiredExtensions`, ...). `href`, `xlink:href` and `style`
/// are handled separately (value-checked) before this table is consulted.
const ALLOWED_ATTRS: &[&str] = &[
    // Identity / geometry
    "id",
    "class",
    "d",
    "cx",
    "cy",
    "r",
    "rx",
    "ry",
    "x",
    "y",
    "x1",
    "x2",
    "y1",
    "y2",
    "width",
    "height",
    "points",
    "viewBox",
    "preserveAspectRatio",
    "transform",
    "textLength",
    "lengthAdjust",
    "startOffset",
    "method",
    "spacing",
    "side",
    // Paint / presentation
    "fill",
    "fill-opacity",
    "fill-rule",
    "stroke",
    "stroke-width",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-dasharray",
    "stroke-dashoffset",
    "stroke-opacity",
    "stroke-miterlimit",
    "opacity",
    "color",
    "display",
    "visibility",
    "overflow",
    "vector-effect",
    "shape-rendering",
    "clip-path",
    "clip-rule",
    "mask",
    "filter",
    "stop-color",
    "stop-opacity",
    "offset",
    "marker-start",
    "marker-mid",
    "marker-end",
    "markerWidth",
    "markerHeight",
    "refX",
    "refY",
    "orient",
    // Gradients / patterns / clip / mask / filter units
    "gradientUnits",
    "gradientTransform",
    "fx",
    "fy",
    "fr",
    "spreadMethod",
    "patternUnits",
    "patternContentUnits",
    "patternTransform",
    "clipPathUnits",
    "maskUnits",
    "maskContentUnits",
    "filterUnits",
    "primitiveUnits",
    // Filter primitives
    "stdDeviation",
    "in",
    "in2",
    "result",
    "mode",
    "type",
    "values",
    "k1",
    "k2",
    "k3",
    "k4",
    "operator",
    "radius",
    "baseFrequency",
    "numOctaves",
    "seed",
    "stitchTiles",
    "color-interpolation-filters",
    // Text
    "font-family",
    "font-size",
    "font-weight",
    "font-style",
    "text-anchor",
    "dominant-baseline",
    "alignment-baseline",
    "letter-spacing",
    "writing-mode",
    "direction",
    "unicode-bidi",
    // Accessibility (inert; `aria-*` is accepted generically below)
    "role",
    "focusable",
];

/// Substrings that must not appear in a `style` attribute value
/// (case-insensitive): external loads, IE expressions and script URLs.
const STYLE_FORBIDDEN: [&str; 6] = [
    "url(",
    "@import",
    "expression",
    "javascript:",
    "behavior",
    "-moz-binding",
];

/// Reason an upload was rejected by the sanitizer. `Display` yields the
/// client-facing message (surfaced as a 400 by the upload handler).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizeError {
    message: String,
}

impl SanitizeError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for SanitizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SanitizeError {}

/// Sanitize an SVG document against the allow-list policy above.
///
/// Returns the canonical re-serialization, or an error explaining why the
/// document was rejected (never a partially sanitized document).
pub fn sanitize_svg(input: &str) -> Result<String, SanitizeError> {
    let options = ParsingOptions {
        // A DOCTYPE (and any ENTITY declaration) is rejected outright.
        allow_dtd: false,
        nodes_limit: MAX_NODES,
        entity_resolver: None,
    };
    let doc = Document::parse_with_options(input, options).map_err(|err| match err {
        roxmltree::Error::DtdDetected => SanitizeError::new(
            "SVG must not contain a DOCTYPE / DTD declaration.",
        ),
        roxmltree::Error::NodesLimitReached => {
            SanitizeError::new("SVG has too many XML nodes.")
        }
        other => SanitizeError::new(format!("SVG is not well-formed XML: {other}")),
    })?;

    let mut roots = doc.root().children().filter(|n| n.is_element());
    let root = roots
        .next()
        .ok_or_else(|| SanitizeError::new("SVG document has no root element."))?;
    if roots.next().is_some() {
        return Err(SanitizeError::new(
            "SVG document must have exactly one root element.",
        ));
    }
    let root_name = validate_element(root)?;
    if root_name != "svg" {
        return Err(SanitizeError::new(format!(
            "Root element must be <svg>, found <{root_name}>."
        )));
    }

    // Serialize the root's attributes and children first so we know
    // whether an `xmlns:xlink` declaration has to go on the root.
    let mut xlink_used = false;
    let mut root_attrs = String::new();
    emit_attributes(root, &mut root_attrs, &mut xlink_used)?;
    let mut body = String::with_capacity(input.len());
    emit_children(root, &mut body, &mut xlink_used)?;

    let mut out = String::with_capacity(body.len() + root_attrs.len() + 96);
    out.push_str("<svg xmlns=\"");
    out.push_str(SVG_NS);
    out.push('"');
    if xlink_used {
        out.push_str(" xmlns:xlink=\"");
        out.push_str(XLINK_NS);
        out.push('"');
    }
    out.push_str(&root_attrs);
    if body.is_empty() {
        out.push_str("/>");
    } else {
        out.push('>');
        out.push_str(&body);
        out.push_str("</svg>");
    }
    Ok(out)
}

/// Validate an element's namespace and local name; returns the canonical
/// local name to emit.
fn validate_element(node: Node<'_, '_>) -> Result<&'static str, SanitizeError> {
    let tag = node.tag_name();
    let local = tag.name();
    let ns = tag.namespace();
    if ns != Some(SVG_NS) {
        return Err(SanitizeError::new(format!(
            "Element <{local}> is not in the SVG namespace (found {}).",
            ns.unwrap_or("no namespace")
        )));
    }
    ALLOWED_ELEMENTS
        .iter()
        .copied()
        .find(|name| name.eq_ignore_ascii_case(local))
        .ok_or_else(|| {
            SanitizeError::new(format!(
                "Element <{local}> is not allowed in uploaded SVG."
            ))
        })
}

/// Emit all allowed attributes of `node` (attribute values escaped).
fn emit_attributes(
    node: Node<'_, '_>,
    out: &mut String,
    xlink_used: &mut bool,
) -> Result<(), SanitizeError> {
    let is_image = node.tag_name().name().eq_ignore_ascii_case("image");
    for attr in node.attributes() {
        let Some((name, value)) = filter_attribute(attr, is_image) else {
            continue;
        };
        if name == "xlink:href" {
            *xlink_used = true;
        }
        out.push(' ');
        out.push_str(&name);
        out.push_str("=\"");
        escape_attr(&value, out);
        out.push('"');
    }
    Ok(())
}

/// Decide whether an attribute survives, and how it is emitted.
/// Returns `(emitted_name, value)` or `None` when the attribute is
/// dropped.
fn filter_attribute(attr: roxmltree::Attribute<'_, '_>, is_image: bool) -> Option<(String, String)> {
    let local = attr.name();
    let lower = local.to_ascii_lowercase();
    let namespace = attr.namespace();
    let raw_value = attr.value();

    // `on*` event handlers are never emitted (checked on the decoded
    // local name, so namespace/case tricks are irrelevant).
    if lower.starts_with("on") {
        return None;
    }

    // `javascript:` must not appear in any attribute value.
    let value_lower = raw_value.to_ascii_lowercase();

    match namespace {
        // `xlink:href` only.
        Some(ns) if ns == XLINK_NS => {
            if lower != "href" {
                return None;
            }
            let value = check_href(raw_value, is_image)?;
            Some(("xlink:href".to_string(), value))
        }
        // Attributes in any other namespace (`xml:base`, `xml:lang`, an
        // SVG-namespaced `svg:d`, ...) are dropped.
        Some(_) => None,
        None => {
            if lower == "href" {
                let value = check_href(raw_value, is_image)?;
                return Some(("href".to_string(), value));
            }
            if lower == "style" {
                if value_lower.contains("javascript:") || !style_is_safe(&value_lower) {
                    return None;
                }
                return Some(("style".to_string(), raw_value.to_string()));
            }
            if value_lower.contains("javascript:") {
                return None;
            }
            // `aria-*` (inert accessibility attributes) pass through with
            // their lowercased name.
            if let Some(rest) = lower.strip_prefix("aria-") {
                if !rest.is_empty()
                    && rest
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                {
                    return Some((lower, raw_value.to_string()));
                }
                return None;
            }
            let canonical = ALLOWED_ATTRS
                .iter()
                .copied()
                .find(|name| name.eq_ignore_ascii_case(&lower))?;
            // Presentation attributes can carry `url(...)` references; only
            // fragment references (`url(#id)`) are allowed.
            if value_lower.contains("url(") && !url_refs_are_fragment_only(&value_lower) {
                return None;
            }
            Some((canonical.to_string(), raw_value.to_string()))
        }
    }
}

/// `href` / `xlink:href` validation (value already XML-decoded).
/// Allowed: fragment references (`#id`) on any element, and
/// `data:image/(png|jpeg|gif|webp);base64,<base64>` on `<image>`.
fn check_href(value: &str, is_image: bool) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        // No whitespace or control characters inside a URL reference
        // (`java\tscript:` and friends cannot slip through).
        return None;
    }
    if let Some(fragment) = trimmed.strip_prefix('#') {
        if fragment.is_empty() {
            return None;
        }
        return Some(trimmed.to_string());
    }
    if is_image {
        let lower = trimmed.to_ascii_lowercase();
        for mime in ["png", "jpeg", "gif", "webp"] {
            let prefix = format!("data:image/{mime};base64,");
            if lower.starts_with(&prefix) {
                // The prefix is ASCII, so byte offsets match in the
                // original string.
                let payload = &trimmed[prefix.len()..];
                if !payload.is_empty()
                    && payload
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
                {
                    return Some(trimmed.to_string());
                }
                return None;
            }
        }
    }
    None
}

/// `style` attribute substring policy (value lowercased by the caller).
fn style_is_safe(value_lower: &str) -> bool {
    !STYLE_FORBIDDEN.iter().any(|needle| value_lower.contains(needle))
}

/// True when every `url(...)` in `value_lower` is a fragment reference
/// `url(#id)`. Returns false when a `url(` has no closing paren.
fn url_refs_are_fragment_only(value_lower: &str) -> bool {
    let mut rest = value_lower;
    while let Some(start) = rest.find("url(") {
        let after = &rest[start + 4..];
        let Some(end) = after.find(')') else {
            return false;
        };
        let inner = after[..end]
            .trim()
            .trim_matches(|c| c == '\'' || c == '"')
            .trim();
        let Some(id) = inner.strip_prefix('#') else {
            return false;
        };
        if id.is_empty()
            || inner
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return false;
        }
        rest = &after[end + 1..];
    }
    true
}

/// Emit the child nodes of `node` (elements recursively, text escaped,
/// comments and processing instructions dropped).
fn emit_children(
    node: Node<'_, '_>,
    out: &mut String,
    xlink_used: &mut bool,
) -> Result<(), SanitizeError> {
    for child in node.children() {
        match child.node_type() {
            roxmltree::NodeType::Element => emit_element(child, out, xlink_used)?,
            // Text nodes include CDATA sections (roxmltree folds them
            // into text); re-escaping them yields plain XML text.
            roxmltree::NodeType::Text => {
                if let Some(text) = child.text() {
                    escape_text(text, out);
                }
            }
            // Comments and processing instructions (incl.
            // `<?xml-stylesheet ...?>`) are dropped.
            roxmltree::NodeType::Comment | roxmltree::NodeType::PI | roxmltree::NodeType::Root => {}
        }
    }
    Ok(())
}

/// Emit one validated element with its attributes and children.
fn emit_element(
    node: Node<'_, '_>,
    out: &mut String,
    xlink_used: &mut bool,
) -> Result<(), SanitizeError> {
    let name = validate_element(node)?;
    out.push('<');
    out.push_str(name);
    emit_attributes(node, out, xlink_used)?;
    let mut body = String::new();
    emit_children(node, &mut body, xlink_used)?;
    if body.is_empty() {
        out.push_str("/>");
    } else {
        out.push('>');
        out.push_str(&body);
        out.push_str("</");
        out.push_str(name);
        out.push('>');
    }
    Ok(())
}

/// Escape text content (`&`, `<`, `>`).
fn escape_text(text: &str, out: &mut String) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

/// Escape an attribute value. Control characters that XML would
/// normalize away are emitted as character references so the value
/// round-trips exactly.
fn escape_attr(value: &str, out: &mut String) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '\t' => out.push_str("&#9;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_svg;

    const SVG_OPEN: &str = r#"<svg xmlns="http://www.w3.org/2000/svg""#;

    fn ok(input: &str) -> String {
        sanitize_svg(input).unwrap_or_else(|e| panic!("expected accept, got error: {e}"))
    }

    fn err(input: &str) -> String {
        match sanitize_svg(input) {
            Ok(out) => panic!("expected rejection, got: {out}"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn plain_svg_is_reserialized_canonically() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M0 0h24v24H0z" fill="currentColor"/></svg>"##;
        assert_eq!(sanitize_svg(svg).expect("accept"), svg);
        // Deterministic: same input, same output.
        assert_eq!(sanitize_svg(svg).expect("accept"), ok(svg));
    }

    #[test]
    fn svg_without_namespace_is_rejected() {
        let msg = err("<svg><path d=\"M0 0\"/></svg>");
        assert!(msg.contains("SVG namespace"), "message: {msg}");
    }

    #[test]
    fn root_must_be_svg() {
        let msg = err(r#"<div xmlns="http://www.w3.org/2000/svg"><path d="M0 0"/></div>"#);
        assert!(msg.contains("not allowed"), "message: {msg}");
        let msg = err(r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:x="urn:x"><x:g/></svg>"#);
        assert!(msg.contains("SVG namespace"), "message: {msg}");
    }

    #[test]
    fn script_element_is_rejected_in_any_spelling() {
        for payload in [
            r#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><SCRIPT>alert(1)</SCRIPT></svg>"#,
            // KA-02 audit payload: namespace-prefixed script.
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:s="http://www.w3.org/2000/svg"><s:script>alert(1)</s:script></svg>"#,
            // A prefixed element in another namespace is rejected too.
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:s="urn:evil"><s:script>alert(1)</s:script></svg>"#,
        ] {
            let msg = err(payload).to_lowercase();
            assert!(msg.contains("script"), "payload {payload}: {msg}");
        }
    }

    #[test]
    fn active_and_unknown_elements_are_rejected() {
        for (tag, body) in [
            ("foreignObject", "<body xmlns=\"http://www.w3.org/1999/xhtml\"><p>x</p></body>"),
            ("iframe", ""),
            ("object", ""),
            ("embed", ""),
            ("style", "@import url(https://evil.example/x.css);"),
            ("a", "<text>x</text>"),
            ("set", ""),
            ("animate", ""),
            ("animateTransform", ""),
            ("animateMotion", ""),
            ("handler", ""),
            ("listener", ""),
            ("audio", ""),
            ("video", ""),
            ("switch", ""),
            ("metadata", ""),
        ] {
            let payload = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg"><{tag}>{body}</{tag}><path d="M0 0"/></svg>"#
            );
            let msg = err(&payload);
            assert!(
                msg.to_lowercase().contains(&tag.to_lowercase()),
                "payload {payload}: {msg}"
            );
        }
    }

    #[test]
    fn event_handler_attributes_are_dropped() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" onload="alert(1)"><path OnClick="alert(1)" d="M0 0" ONMOUSEOVER="x"/></svg>"#;
        let out = ok(svg);
        assert_eq!(out, format!("{SVG_OPEN}><path d=\"M0 0\"/></svg>"));
        assert!(!out.contains("alert"));
        assert!(!out.to_lowercase().contains("onload"));
    }

    #[test]
    fn unknown_and_smil_attributes_are_dropped() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0" attributeName="href" to="javascript:alert(1)" from="x" by="y" begin="0s" dur="1s" xml:base="http://evil.example/" data-x="1" requiredExtensions="x"/></svg>"#;
        let out = ok(svg);
        assert_eq!(out, format!("{SVG_OPEN}><path d=\"M0 0\"/></svg>"));
        assert!(!out.contains("xml:base"));
        assert!(!out.contains("javascript"));
        assert!(!out.contains("attributeName"));
    }

    #[test]
    fn href_with_script_scheme_is_dropped() {
        // (a) is no longer an allowed element, so script hrefs are checked on
        // the elements that can still carry one: <use> and <image>.
        for payload in [
            r#"<svg xmlns="http://www.w3.org/2000/svg"><use href="javascript:alert(1)"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink"><use xlink:href="javascript:alert(1)"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><use href="JavaScript:alert(2)"/></svg>"#,
            // Entity-encoded `javascript:` (decodes to javascript:).
            r#"<svg xmlns="http://www.w3.org/2000/svg"><use href="&#106;avascript:alert(document.domain)"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><use href="&#x6a;avascript:alert(1)"/></svg>"#,
            // Control whitespace inside the scheme.
            r#"<svg xmlns="http://www.w3.org/2000/svg"><use href="java&#9;script:alert(1)"/></svg>"#,
            // External references.
            r#"<svg xmlns="http://www.w3.org/2000/svg"><use href="https://evil.example/x.svg#a"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><use href="//evil.example/x.svg#a"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><use href="data:text/html;base64,AAAA"/></svg>"#,
        ] {
            let out = ok(payload);
            assert!(!out.contains("href"), "payload {payload} -> {out}");
            assert!(!out.to_lowercase().contains("javascript"), "payload {payload} -> {out}");
        }
    }

    #[test]
    fn fragment_and_image_data_hrefs_survive() {
        let out = ok(r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink"><use href="#icon"/><use xlink:href="#icon2"/><image href="data:image/png;base64,AAAA"/><image xlink:href="data:image/webp;base64,AAAA"/></svg>"##);
        assert!(out.contains(r##"<use href="#icon"/>"##), "{out}");
        assert!(out.contains(r##"<use xlink:href="#icon2"/>"##), "{out}");
        assert!(out.contains(r##"<image href="data:image/png;base64,AAAA"/>"##), "{out}");
        // xlink namespace declaration is emitted on the root when used.
        assert!(
            out.starts_with(r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink""##),
            "{out}"
        );
        // Without xlink attributes the declaration is not invented.
        let plain = ok(r##"<svg xmlns="http://www.w3.org/2000/svg"><use href="#icon"/></svg>"##);
        assert!(!plain.contains("xmlns:xlink"), "{plain}");
    }

    #[test]
    fn image_rejects_non_image_data_and_external_hrefs() {
        for href in [
            "data:text/html;base64,AAAA",
            "data:image/svg+xml;base64,AAAA",
            "https://evil.example/logo.png",
            "http://evil.example/logo.png",
            "javascript:alert(1)",
            "data:image/png;base64,AAA A",
            "data:image/png;base64,",
        ] {
            let payload = format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="{href}"/></svg>"#
            );
            let out = ok(&payload);
            assert!(!out.contains("href"), "href {href} -> {out}");
        }
    }

    #[test]
    fn url_refs_in_presentation_attributes_must_be_fragments() {
        let out = ok(r##"<svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0" fill="url(#grad)" filter="url(#f)"/></svg>"##);
        assert!(out.contains(r##"fill="url(#grad)""##), "{out}");
        assert!(out.contains(r##"filter="url(#f)""##), "{out}");

        for bad in [
            r#"fill="url(https://evil.example/g.svg#g)""#,
            r#"fill="url(http://evil.example/g)""#,
            r#"stroke="url('https://evil.example/x')""#,
            r#"fill="url(data:image/png;base64,AA)""#,
        ] {
            let payload =
                format!(r##"<svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0" {bad}/></svg>"##);
            let out = ok(&payload);
            assert_eq!(out, format!("{SVG_OPEN}><path d=\"M0 0\"/></svg>"), "{bad} -> {out}");
        }
    }

    #[test]
    fn style_attribute_is_dropped_when_it_can_load_or_script() {
        let ok_style = r#"<svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0" style="fill: red; stroke-width: 2"/></svg>"#;
        let out = ok(ok_style);
        assert!(out.contains(r#"style="fill: red; stroke-width: 2""#), "{out}");

        for bad in [
            r##"style="fill: url(https://evil.example/x)""##,
            r#"style="@import 'x.css';""#,
            r#"style="width: expression(alert(1))""#,
            r#"style="background: javascript:alert(1)""#,
            r#"style="behavior: url(x.htc)""#,
            r#"style="-moz-binding: url(x.xml)""#,
        ] {
            let payload = format!(r#"<svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0" {bad}/></svg>"#);
            let out = ok(&payload);
            assert_eq!(out, format!("{SVG_OPEN}><path d=\"M0 0\"/></svg>"), "{bad} -> {out}");
        }
    }

    #[test]
    fn doctype_and_entities_are_rejected() {
        let msg = err(r#"<!DOCTYPE svg [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><svg xmlns="http://www.w3.org/2000/svg"><text>&xxe;</text></svg>"#);
        assert!(msg.contains("DOCTYPE"), "message: {msg}");
        let msg = err(r#"<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd"><svg xmlns="http://www.w3.org/2000/svg"/>"#);
        assert!(msg.contains("DOCTYPE"), "message: {msg}");
        // An entity reference without a DTD is not well-formed either.
        let msg = err(r#"<svg xmlns="http://www.w3.org/2000/svg"><text>&xxe;</text></svg>"#);
        assert!(msg.contains("not well-formed"), "message: {msg}");
    }

    #[test]
    fn processing_instructions_and_comments_are_dropped() {
        let payload = r#"<?xml-stylesheet type="text/css" href="https://evil.example/x.css"?><svg xmlns="http://www.w3.org/2000/svg"><!-- note --><path d="M0 0"/><?php echo 1 ?></svg>"#;
        let out = ok(payload);
        assert_eq!(out, format!("{SVG_OPEN}><path d=\"M0 0\"/></svg>"));
        assert!(!out.contains("xml-stylesheet"));
        assert!(!out.contains("evil.example"));
        assert!(!out.contains("note"));
    }

    #[test]
    fn cdata_is_treated_as_text_and_escaped() {
        let payload = r#"<svg xmlns="http://www.w3.org/2000/svg"><text><![CDATA[<script>alert(1)</script>]]></text></svg>"#;
        let out = ok(payload);
        assert_eq!(
            out,
            format!("{SVG_OPEN}><text>&lt;script&gt;alert(1)&lt;/script&gt;</text></svg>")
        );
        assert!(!out.contains("<script"));
    }

    #[test]
    fn text_and_attribute_values_are_escaped() {
        let payload = r#"<svg xmlns="http://www.w3.org/2000/svg"><text x="1">a &amp; b &lt; c</text><path d="M0 0" id="q&quot;uote"/></svg>"#;
        let out = ok(payload);
        assert!(out.contains("<text x=\"1\">a &amp; b &lt; c</text>"), "{out}");
        assert!(out.contains("id=\"q&quot;uote\""), "{out}");
        // The output is itself parseable XML.
        assert!(sanitize_svg(&out).is_ok(), "re-sanitizing must succeed: {out}");
    }

    #[test]
    fn gradients_text_and_use_fragments_are_preserved() {
        let payload = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1" gradientUnits="userSpaceOnUse"><stop offset="0" stop-color="#fff" stop-opacity="0.5"/><stop offset="1" stop-color="#000"/></linearGradient><clipPath id="c"><circle cx="5" cy="5" r="4"/></clipPath><symbol id="s" viewBox="0 0 1 1"><path d="M0 0h1v1z"/></symbol></defs><g clip-path="url(#c)" fill="url(#g)"><use href="#s" x="1" y="1" width="2" height="2"/><text x="2" y="8" font-size="3" text-anchor="middle">Hi</text><tspan>there</tspan></g><filter id="f"><feGaussianBlur stdDeviation="0.5"/><feOffset dx="1" dy="1" result="o"/><feMerge><feMergeNode in="o"/></feMerge></filter></svg>"##;
        let out = ok(payload);
        for needle in [
            r##"<linearGradient id="g" x1="0" y1="0" x2="1" y2="1" gradientUnits="userSpaceOnUse">"##,
            r##"<stop offset="0" stop-color="#fff" stop-opacity="0.5"/>"##,
            r##"<clipPath id="c"><circle cx="5" cy="5" r="4"/></clipPath>"##,
            r##"<use href="#s" x="1" y="1" width="2" height="2"/>"##,
            r##"<text x="2" y="8" font-size="3" text-anchor="middle">Hi</text>"##,
            r##"<feGaussianBlur stdDeviation="0.5"/>"##,
            r##"<feMergeNode in="o"/>"##,
        ] {
            assert!(out.contains(needle), "missing {needle} in {out}");
        }
        assert!(out.starts_with(SVG_OPEN), "{out}");
    }

    #[test]
    fn canonical_case_is_emitted_for_tricky_names() {
        // XML is case-sensitive; canonical SVG spellings are normalized.
        let out = ok(r#"<svg xmlns="http://www.w3.org/2000/svg"><clippath id="c"><path d="M0 0"/></clippath><lineargradient id="g"/><textpath startoffset="1"/></svg>"#);
        assert!(out.contains(r#"<clipPath id="c">"#), "{out}");
        assert!(out.contains(r#"<linearGradient id="g"/>"#), "{out}");
        assert!(out.contains(r#"<textPath startOffset="1"/>"#), "{out}");
    }

    /// The payloads recorded in SECURITY_AUDIT.md (KA-02 / KA-19),
    /// replayed against the parser-based sanitizer: each one must either
    /// be rejected outright or come out with the active construct gone.
    #[test]
    fn audit_payloads_cannot_survive() {
        fn rejected_or_clean(payload: &str, forbidden: &[&str]) {
            match sanitize_svg(payload) {
                Ok(out) => {
                    let lower = out.to_lowercase();
                    for needle in forbidden {
                        assert!(
                            !lower.contains(&needle.to_lowercase()),
                            "payload {payload} kept {needle}: {out}"
                        );
                    }
                }
                // A rejected document is never served, so rejection is
                // the safe outcome for any of these constructs.
                Err(e) => assert!(!e.to_string().is_empty()),
            }
        }

        // <s:script> in the SVG namespace: rejected (element not on the
        // allow-list, whatever the prefix/case).
        for payload in [
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:s="http://www.w3.org/2000/svg"><s:script>alert(1)</s:script></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><SCRIPT>alert(1)</SCRIPT></svg>"#,
        ] {
            let msg = err(payload).to_lowercase();
            assert!(msg.contains("script"), "payload {payload}: {msg}");
            rejected_or_clean(payload, &["<script", "<s:script"]);
        }

        // Entity-encoded javascript: href inside <a> (the element is
        // rejected outright; on the elements that remain, the href value
        // is decoded and scheme-checked).
        for payload in [
            r#"<svg xmlns="http://www.w3.org/2000/svg"><a href="&#106;avascript:alert(document.domain)"><text>x</text></a></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><use href="&#106;avascript:alert(document.domain)"/></svg>"#,
        ] {
            rejected_or_clean(payload, &["javascript", "<a ", "href"]);
        }

        // SMIL <set attributeName="href"> / <animate attributeName="href">:
        // both the element and the attribute are rejected/dropped.
        for payload in [
            r#"<svg xmlns="http://www.w3.org/2000/svg"><a id="a"><text>x</text><set attributeName="href" to="javascript:alert(1)"/></a></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><a id="a"><text>x</text><animate attributeName="href" values="javascript:alert(1)" begin="0s"/></a></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><g><text>x</text><set attributeName="href" to="javascript:alert(1)"/></g></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><g><text>x</text><animate attributeName="href" values="javascript:alert(1)" begin="0s"/></g></svg>"#,
        ] {
            rejected_or_clean(
                payload,
                &["javascript", "<set", "<animate", "attributename", "begin="],
            );
        }

        // <style> with @import: rejected as an element.
        let style_payload = r#"<svg xmlns="http://www.w3.org/2000/svg"><style>@import url(https://evil.example/x.css);</style><path d="M0 0"/></svg>"#;
        let msg = err(style_payload).to_lowercase();
        assert!(msg.contains("style"), "{msg}");
        rejected_or_clean(style_payload, &["@import", "<style", "evil.example"]);

        // DOCTYPE / ENTITY declaration: rejected before any entity is
        // resolved.
        for payload in [
            r#"<!DOCTYPE svg [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><svg xmlns="http://www.w3.org/2000/svg"><text>&xxe;</text></svg>"#,
            r#"<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd"><svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0"/></svg>"#,
        ] {
            let msg = err(payload);
            assert!(msg.contains("DOCTYPE"), "payload {payload}: {msg}");
        }

        // xml-stylesheet processing instruction: dropped.
        let out = ok(r#"<?xml-stylesheet type="text/css" href="https://evil.example/x.css"?><svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0"/></svg>"#);
        assert!(!out.contains("xml-stylesheet"), "{out}");
        assert!(!out.contains("evil.example"), "{out}");

        // External <image href="https://...">: the href is dropped.
        let out = ok(r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="https://evil.example/logo.png"/></svg>"#);
        assert!(!out.contains("href"), "{out}");
        assert!(!out.contains("evil.example"), "{out}");
    }

    #[test]
    fn malformed_xml_is_rejected() {
        assert!(sanitize_svg("<svg").is_err());
        assert!(sanitize_svg("").is_err());
        assert!(sanitize_svg("not xml at all").is_err());
        // Unbound namespace prefix.
        assert!(sanitize_svg(r#"<svg xmlns="http://www.w3.org/2000/svg"><s:script/></svg>"#).is_err());
    }

    #[test]
    fn aria_attributes_are_kept_and_unknown_dropped() {
        let out = ok(r#"<svg xmlns="http://www.w3.org/2000/svg" role="img" aria-label="Logo" focusable="false" data-custom="x"><title>Logo</title></svg>"#);
        assert!(out.contains(r#"role="img""#), "{out}");
        assert!(out.contains(r#"aria-label="Logo""#), "{out}");
        assert!(out.contains(r#"focusable="false""#), "{out}");
        assert!(!out.contains("data-custom"), "{out}");
    }
}
