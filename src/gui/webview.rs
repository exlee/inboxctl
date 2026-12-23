//! Native HTML rendering for message bodies. On macOS a WKWebView sits as
//! an NSView subview over the Body pane's html area; the canvas keeps
//! drawing the pane frame and headers underneath it. The webview scrolls
//! itself (native subviews get the wheel events over their frame), page
//! scripts are disabled, and images can be blocked until the reader
//! explicitly loads them with the pane-header button; images the markup
//! sizes one pixel square lose their source whatever the reader pressed. A click focuses the
//! webview the way any native view does, so the next key press hands focus
//! back to the window (see `install_key_monitor`), and a click on a
//! link leaves the pane entirely — the system browser or mail client opens
//! it (see `NavigationDelegate`). Other platforms get a stub that never
//! constructs.
//!
//! WebKit renders in its own process, so a page handed to `load` is not on
//! screen when the call returns; until then the view still holds the
//! previous document — which it then replaces in a single frame, so a view
//! left visible across a `load` never blanks. `showing` reports which page
//! WebKit has actually committed, so a caller that has nothing on screen
//! yet can wait for the page instead of revealing the one before it.

#![cfg_attr(not(target_os = "macos"), expect(dead_code))]

use std::borrow::Cow;
use std::ops::Range;

/// The page is white paper with black ink, so it says so: a document that
/// declares no scheme is rendered under the system's, and mail written for
/// a dark reader then paints its text near-white — `color:#e8eaed
/// !important` on a background this style has already forced to white.
/// Naming the scheme makes `prefers-color-scheme: dark` stop matching, so
/// those rules never apply.
const PAGE_STYLE: &str = ":root{color-scheme:light only}\
    body{margin:12px;background:#fff;color:#000;\
    font-family:-apple-system,sans-serif}\
    blockquote{margin:0;border-left:3px solid #c0c4cc;padding-left:10px;\
    color:#444}";

/// What a rendered page holds back. This is part of the key a page is
/// loaded under, so turning either one off re-renders the message that is
/// already on screen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Blocking {
    /// Every image the message carries, until the reader presses the
    /// pane-header button (or a `safe` display rule speaks for it).
    pub images: bool,
    /// Images the markup sizes one pixel square, whatever the reader
    /// pressed. These carry no picture: the request for one is how a
    /// sender learns the message was opened.
    pub pixels: bool,
}

impl Blocking {
    /// A page rendered as written, which is what the composer previews its
    /// own draft as.
    pub const NONE: Self = Self { images: false, pixels: false };
}

/// A picture of the page as it stood when it was asked for: RGBA in
/// physical pixels, the size of the view it was taken from.
///
/// The webview is a native view floating above the canvas, so it has to
/// come off the screen for anything drawn on the canvas — a picker, a
/// prompt — to be seen at all. Hiding it took the message with it; a still
/// stands in its place for as long as the modal is up, which also leaves
/// every click outside the modal reaching the window rather than the page.
pub struct Still {
    pub width: usize,
    pub height: usize,
    /// `width * height` pixels, row-major, alpha forced opaque.
    pub rgba: Vec<u8>,
}

/// The Content-Security-Policy of a page whose network requests are held back.
/// Everything a page can fetch is refused, so that a remote server can't see 
/// whether an Email was opened.
const BLOCKED_CSP: &str = "default-src 'none'; img-src data:; font-src data:; \
    media-src data:; style-src 'unsafe-inline' data:";

/// Wraps an email's HTML in the application styling. Blocking images uses
/// a CSP, so it also covers CSS backgrounds and SVG images without parsing
/// or rewriting untrusted markup. A `data:` image stays: its picture is in
/// the message, so showing it asks nothing of the network and tells the
/// sender nothing. That includes every `cid:` picture, which
/// `email::extract_bodies` has already inlined. Blocking only the tracking
/// pixels cannot use a CSP: it knows the source of a request, not the size
/// of the tag making it, and hiding the tag with CSS still fetches it.
/// Those tags lose their source instead.
pub(super) fn html_page(html: &str, blocking: Blocking) -> String {
    let csp = if blocking.images {
        format!("<meta http-equiv=\"Content-Security-Policy\" content=\"{BLOCKED_CSP}\">")
    } else {
        String::new()
    };
    // With every image already held back there is nothing for the tracking
    // pixels to be picked out of.
    let body = if blocking.pixels && !blocking.images {
        Cow::Owned(strip_tracking_pixels(html))
    } else {
        Cow::Borrowed(html)
    };
    format!("<meta charset=\"utf-8\"><style>{PAGE_STYLE}</style>{csp}{body}")
}

/// The largest a dimension can be and still be a tracking pixel rather
/// than a picture. Zero counts too: a sender who wants the tag invisible
/// has both spellings available.
const PIXEL_LIMIT: f64 = 1.0;

/// The attributes whose value would fetch the image.
const SOURCE_ATTRIBUTES: [&str; 2] = ["src", "srcset"];

/// One attribute of a start tag.
struct Attribute<'a> {
    /// Lowercased, so a tag can spell it however it likes.
    name: String,
    /// Unquoted; empty for an attribute written without a value.
    value: &'a str,
    /// Byte range of the whole `name="value"` inside the scanned text.
    span: Range<usize>,
}

/// Reads the attribute list of a start tag. `tag` is the text after the
/// tag name and up to (not including) the closing `>`. Values may be
/// quoted with either quote or left bare, since mail arrives written both
/// by people and by template engines.
fn attributes(tag: &str) -> Vec<Attribute<'_>> {
    let bytes = tag.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if i == start {
            // Nothing a name could be read out of; step past it so the
            // scan cannot stand still.
            i += 1;
            continue;
        }
        let name = tag[start..i].to_ascii_lowercase();
        let mut end = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            // An attribute written without a value; the whitespace that
            // ended it belongs to whatever comes next.
            out.push(Attribute { name, value: "", span: start..end });
            i = end;
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
            let quote = bytes[i];
            i += 1;
            let value_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let value = &tag[value_start..i];
            // A value whose closing quote never came ends at the tag.
            i = (i + 1).min(bytes.len());
            value
        } else {
            let value_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            &tag[value_start..i]
        };
        end = i;
        out.push(Attribute { name, value, span: start..end });
    }
    out
}

/// Reads a length as a pixel count: a bare number, or one with a `px`
/// unit. `None` for a percentage, an `auto`, or anything else that leaves
/// the pixel size to the image or the layout.
fn pixels(value: &str) -> Option<f64> {
    let value = value.trim();
    let bytes = value.as_bytes();
    // The unit is two ASCII bytes, so dropping it lands on a boundary.
    let number = if bytes.len() >= 2 && bytes[bytes.len() - 2..].eq_ignore_ascii_case(b"px") {
        value[..value.len() - 2].trim_end()
    } else {
        value
    };
    let number: f64 = number.parse().ok()?;
    number.is_finite().then_some(number)
}

/// Reads one declaration out of an inline `style`. Property names are
/// compared whole, so `max-width` is not read as a `width`.
fn style_property(style: &str, property: &str) -> Option<f64> {
    style.split(';').rev().find_map(|declaration| {
        let (name, value) = declaration.split_once(':')?;
        name.trim().eq_ignore_ascii_case(property).then(|| pixels(value))?
    })
}

/// The size an `<img>` tag settles for itself: its `width` and `height`
/// attributes, or what its inline style says when an attribute is absent.
/// A dimension the tag leaves to the image reads as `None`.
fn declared_size(attributes: &[Attribute<'_>]) -> (Option<f64>, Option<f64>) {
    let named = |wanted: &str| {
        attributes
            .iter()
            .rev()
            .find(|attribute| attribute.name == wanted)
            .and_then(|attribute| pixels(attribute.value))
    };
    let styled = |wanted: &str| {
        attributes
            .iter()
            .rev()
            .find(|attribute| attribute.name == "style")
            .and_then(|attribute| style_property(attribute.value, wanted))
    };
    (
        named("width").or_else(|| styled("width")),
        named("height").or_else(|| styled("height")),
    )
}

/// True when the tag sizes itself a pixel square or smaller in both
/// directions. A tag that settles only one of them is a picture: the other
/// dimension comes from the image, which is what has to be fetched to
/// know it.
fn is_tracking_pixel(attributes: &[Attribute<'_>]) -> bool {
    matches!(
        declared_size(attributes),
        (Some(width), Some(height)) if width <= PIXEL_LIMIT && height <= PIXEL_LIMIT
    )
}

/// Offset of the next `name` start tag in `html`, or `None` when there is
/// no other one. The tag name is matched case-insensitively and has to end
/// where a tag name ends, so `<images>` is not an `img`.
fn find_tag(html: &str, name: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = 0;
    while let Some(offset) = bytes[i..].iter().position(|byte| *byte == b'<') {
        let at = i + offset;
        let span = at + 1..at + 1 + name.len();
        if span.end < bytes.len()
            && html.is_char_boundary(span.end)
            && html[span.clone()].eq_ignore_ascii_case(name)
            && (bytes[span.end].is_ascii_whitespace()
                || bytes[span.end] == b'/'
                || bytes[span.end] == b'>')
        {
            return Some(at);
        }
        i = at + 1;
    }
    None
}

/// Byte length of the attribute list that starts `tag`, up to (not
/// including) the `>` that closes it. Quoted values may hold a `>` of
/// their own, so the scan tracks the quotes. `None` for a tag the document
/// never closes.
fn attribute_list_length(tag: &str) -> Option<usize> {
    let bytes = tag.as_bytes();
    let mut quote = None;
    for (i, byte) in bytes.iter().enumerate() {
        match quote {
            Some(open) if *byte == open => quote = None,
            Some(_) => {}
            None if *byte == b'"' || *byte == b'\'' => quote = Some(*byte),
            None if *byte == b'>' => return Some(i),
            None => {}
        }
    }
    None
}

/// Drops the source off every `<img>` tag that sizes itself one pixel
/// square, so the request that would tell the sender the message was
/// opened is never made. The tag itself stays, and so does every other
/// attribute, byte for byte: a message laid out around the pixel keeps its
/// layout, and nothing in the untrusted markup is re-spelled on the way
/// through.
fn strip_tracking_pixels(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = find_tag(rest, "img") {
        let after_name = &rest[start + "<img".len()..];
        let Some(length) = attribute_list_length(after_name) else { break };
        let list = &after_name[..length];
        out.push_str(&rest[..start]);
        out.push_str("<img");
        let attributes = attributes(list);
        if is_tracking_pixel(&attributes) {
            let mut copied = 0;
            for attribute in attributes
                .iter()
                .filter(|attribute| SOURCE_ATTRIBUTES.contains(&attribute.name.as_str()))
            {
                out.push_str(&list[copied..attribute.span.start]);
                copied = attribute.span.end;
            }
            out.push_str(&list[copied..]);
        } else {
            out.push_str(list);
        }
        // The `>` opens the next round's leading text.
        rest = &after_name[length..];
    }
    out.push_str(rest);
    out
}

/// Every link an HTML body carries: the `href` of each `<a>` tag paired
/// with the text between it and its closing tag, in the order the markup
/// writes them. Markup inside the text is dropped and its whitespace
/// collapsed, so a link laid out over several elements reads as the one
/// phrase it looks like on screen. A tag with no text of its own (a
/// picture, most often) comes back with an empty label; what to show for
/// it is the caller's to decide.
pub fn anchor_links(html: &str) -> Vec<(String, String)> {
    let mut links = Vec::new();
    let mut rest = html;
    while let Some(start) = find_tag(rest, "a") {
        let after_name = &rest[start + "<a".len()..];
        let Some(length) = attribute_list_length(after_name) else { break };
        let href = attributes(&after_name[..length])
            .iter()
            .rev()
            .find(|attribute| attribute.name == "href")
            .map(|attribute| decode_entities(attribute.value.trim()));
        // Past the `>` that closed the start tag: the label begins there.
        let body = &after_name[(length + 1).min(after_name.len())..];
        let label = find_end_tag(body, "a").map_or(body, |end| &body[..end]);
        if let Some(href) = href.filter(|href| !href.is_empty()) {
            links.push((href, anchor_text(label)));
        }
        rest = body;
    }
    links
}

/// Offset of the next `name` end tag in `html`, or `None` when the
/// document never closes it. As with [`find_tag`], the name is matched
/// case-insensitively, so the label of an `<A>` ends where its `</A>`
/// does and not at some later anchor's.
fn find_end_tag(html: &str, name: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = 0;
    while let Some(offset) = bytes[i..].iter().position(|byte| *byte == b'<') {
        let at = i + offset;
        let span = at + 2..at + 2 + name.len();
        if bytes.get(at + 1) == Some(&b'/')
            && span.end <= bytes.len()
            && html.is_char_boundary(span.end)
            && html[span].eq_ignore_ascii_case(name)
        {
            return Some(at);
        }
        i = at + 1;
    }
    None
}

/// The words of an anchor's markup: tags removed, entities resolved, runs
/// of whitespace turned into single spaces.
fn anchor_text(markup: &str) -> String {
    let mut plain = String::with_capacity(markup.len());
    let mut rest = markup;
    while let Some(open) = rest.find('<') {
        plain.push_str(&rest[..open]);
        plain.push(' ');
        match rest[open..].find('>') {
            Some(close) => rest = &rest[open + close + 1..],
            None => {
                rest = "";
                break;
            }
        }
    }
    plain.push_str(rest);
    decode_entities(&plain).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The five entities HTML defines by name, plus the space mail templates
/// reach for, and numeric references. Anything else is left as written:
/// an unresolved entity in a label is legible, and one in a URL is what
/// the sender wrote.
fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let after = &rest[at..];
        let end = after.find(';').filter(|end| *end <= 10);
        let Some(end) = end else {
            out.push('&');
            rest = &after[1..];
            continue;
        };
        let name = &after[1..end];
        let resolved = match name {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            _ => numeric_entity(name),
        };
        match resolved {
            Some(character) => {
                out.push(character);
                rest = &after[end + 1..];
            }
            None => {
                out.push('&');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The character a `&#65;` or `&#x41;` reference names.
fn numeric_entity(name: &str) -> Option<char> {
    let digits = name.strip_prefix('#')?;
    let code = match digits.strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => digits.parse().ok()?,
    };
    char::from_u32(code)
}

/// Serializes the selected range as HTML, so a reply can quote what the
/// reader pointed at with its formatting intact. Empty string when nothing
/// is selected. This runs in the default client world, which stays enabled
/// while page scripts are off — the same door `scroll_by` uses.
pub(super) const SELECTION_SCRIPT: &str = "(function(){\
    var s=window.getSelection();\
    if(!s||!s.rangeCount||s.isCollapsed){return '';}\
    var d=document.createElement('div');\
    d.appendChild(s.getRangeAt(0).cloneContents());\
    return d.innerHTML;})()";

/// Brings the compose preview's marker for `line` into view, scrolling as
/// little as it takes — a line already on screen moves nothing, so the
/// reader's own scrolling stands until the line they are typing on leaves
/// the page.
///
/// The marker is an empty anchor at the head of its line, so it has no
/// height of its own: scrolled to the page's edge it would be in view
/// with the text under it cut off. The script keeps a margin of
/// [`FOLLOW_MARGIN`] above and below it instead, read in the page's own
/// line height so the whole line and some of its neighbors show.
///
/// The anchor itself has no box worth measuring: an empty inline gets a
/// zero-sized one, or none at all when it stands between blocks. What is
/// measured is a range from the marker to the end of its parent, whose
/// first box with any height is the line the marker heads — the rest of
/// a paragraph's line, or the block that follows the marker, cut down to
/// one line of it.
///
/// Not every line carries a marker (see [`markdown::to_html_traced`]), so
/// the walk goes back up the body until it finds one.
///
/// The whole of it runs inside a function. At the page's top level a
/// `var top` is `window.top`, which takes no assignment, and a comparison
/// against the window is never true.
pub(super) fn follow_script(line: usize) -> String {
    let prefix = crate::content::markdown::LINE_ID_PREFIX;
    format!(
        "(function(){{for(var i={line};i>=0;i--){{\
         var e=document.getElementById('{prefix}'+i);\
         if(!e)continue;\
         var g=document.createRange();\
         g.setStartBefore(e);g.setEndAfter(e.parentNode.lastChild);\
         var rs=g.getClientRects(),r=null;\
         for(var j=0;j<rs.length;j++)if(rs[j].height>0){{r=rs[j];break;}}\
         if(!r)break;\
         var lh=parseFloat(getComputedStyle(e.parentNode).lineHeight)||20;\
         var m=lh*{FOLLOW_MARGIN};\
         var top=r.top,bottom=Math.min(r.bottom,top+lh);\
         if(bottom>innerHeight-m)scrollBy(0,bottom-innerHeight+m);\
         else if(top<m)scrollBy(0,top-m);\
         break;}}}})();"
    )
}

/// How far from the page's edge the followed line is kept, in lines.
const FOLLOW_MARGIN: u32 = 2;

/// Puts a new version of the preview's document on screen without a
/// load: the page keeps its scroll position and nothing is drawn blank in
/// between. `body` is the document as [`html_page`] would wrap it; the
/// wrapper's own style stands from the first load.
pub(super) fn replace_script(body: &str) -> String {
    let literal = serde_json::to_string(body).expect("a string serializes");
    format!("document.body.innerHTML={literal};")
}

/// The page `load` puts in the webview is a bare HTML string, which WebKit
/// gives the `about:blank` URL; that is the only navigation the pane renders
/// itself.
pub(super) fn is_loaded_page(scheme: &str) -> bool {
    scheme.eq_ignore_ascii_case("about")
}

/// The Content-ID a clicked `cid:` link names: a link to one of the
/// message's own parts, which the pane saves rather than opens. `None`
/// for any other address. Percent escapes are read back, so a part named
/// with a space is found under the name its header spells.
pub(super) fn linked_part(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("cid") {
        return None;
    }
    let cid = percent_decode(rest);
    (!cid.is_empty()).then_some(cid)
}

pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = (bytes[i] == b'%' && i + 2 < bytes.len())
            .then(|| std::str::from_utf8(&bytes[i + 1..i + 3]).ok())
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Schemes a clicked link is worth handing to the system. Anything else an
/// email can carry — `file:`, `javascript:`, an application's own scheme —
/// is dropped rather than passed to whatever registered for it.
pub(super) fn opens_externally(scheme: &str) -> bool {
    ["http", "https", "mailto"]
        .iter()
        .any(|known| scheme.eq_ignore_ascii_case(known))
}

/// Whether the press is one of the chords that copy everywhere else in
/// the app: Cmd-C and Ctrl-C, which are one accelerator here, and the
/// Emacs M-w beside them. `character` is the key with the modifiers taken
/// off, so it is the letter as printed. Shift belongs to none of them, and
/// neither does a modifier the chord doesn't name.
pub(super) fn is_copy_chord(character: &str, cmd: bool, ctrl: bool, alt: bool, shift: bool) -> bool {
    if shift {
        return false;
    }
    if alt {
        return !cmd && !ctrl && character.eq_ignore_ascii_case("w");
    }
    (cmd || ctrl) && character.eq_ignore_ascii_case("c")
}

pub use crate::gui::platform::webview::HtmlView;

#[cfg(test)]
mod tests {
    use super::{
        Blocking, anchor_links, decode_entities, follow_script, html_page, is_copy_chord,
        is_loaded_page, linked_part, opens_externally, replace_script, strip_tracking_pixels,
    };

    /// A `cid:` link names a part of the message; every other address
    /// names nothing the pane saves.
    #[test]
    fn a_cid_link_names_the_part_it_points_at() {
        assert_eq!(linked_part("cid:notes.md").as_deref(), Some("notes.md"));
        assert_eq!(linked_part("CID:logo@x").as_deref(), Some("logo@x"));
        assert_eq!(linked_part("cid:Screen%20Shot.png").as_deref(), Some("Screen Shot.png"));
        assert_eq!(linked_part("cid:100%25.txt").as_deref(), Some("100%.txt"));
        assert_eq!(linked_part("cid:").as_deref(), None);
        assert_eq!(linked_part("https://example.test/cid:1"), None);
        assert_eq!(linked_part("data:text/plain;base64,aGk="), None);
        assert_eq!(linked_part("notes.md"), None);
    }

    #[test]
    fn following_a_line_asks_for_it_and_for_every_line_above_it() {
        let script = follow_script(12);
        assert!(script.contains(crate::content::markdown::LINE_ID_PREFIX));
        assert!(script.contains("12"));
        // The walk goes up, since the line itself may carry no marker.
        assert!(script.contains("i--"));
        // The page is moved by what the line overshoots, never to it
        // outright, so a line already in view is left where it is.
        assert!(script.contains("scrollBy"));
        // A marker with no box of its own is measured by what it heads.
        assert!(script.contains("createRange"));
        // Its variables are its own, not the window's: `top` is taken there.
        assert!(script.starts_with("(function(){"));
        assert!(!script.contains("scrollIntoView"));
        assert!(!script.contains("scrollTo("));
    }

    #[test]
    fn replacing_the_document_writes_it_as_one_javascript_string() {
        let script = replace_script("<p>it's \"quoted\"</p>\n<script>");
        assert!(script.starts_with("document.body.innerHTML="));
        assert!(script.contains(r#"\"quoted\""#));
        assert!(script.contains(r"\n"));
        assert!(!script.contains("\n"));
    }

    /// Mail written for a dark reader carries `prefers-color-scheme: dark`
    /// rules — Google's calendar invitations put `color:#e8eaed
    /// !important` on their body text — and the page they land on is
    /// white. It says which scheme it is, so those rules never match.
    #[test]
    fn the_page_names_the_scheme_it_is_written_for() {
        let message = "<p class=\"primary-text\">Hi</p>";
        let page = html_page(message, Blocking::NONE);
        let at = page.find("color-scheme").expect("the page names a color scheme");
        assert!(page[at..].starts_with("color-scheme:light"), "{}", &page[at..]);
        assert!(at < page.find(message).expect("the message is on the page"));
    }

    /// What a message renders under once the reader has loaded its images.
    const PIXELS: Blocking = Blocking { images: false, pixels: true };

    /// `cmd`, `ctrl`, `alt`, `shift`.
    fn chord(character: &str, cmd: bool, ctrl: bool, alt: bool, shift: bool) -> bool {
        is_copy_chord(character, cmd, ctrl, alt, shift)
    }

    #[test]
    fn every_anchor_is_read_with_the_text_it_carries() {
        let html = "<p>Read <A HREF='https://a.example/one'>the <b>notes</b>\n  today</A>,                     or <a class=\"x\" href=\"https://b.example\">this</a>.</p>";
        assert_eq!(
            anchor_links(html),
            [
                ("https://a.example/one".to_string(), "the notes today".to_string()),
                ("https://b.example".to_string(), "this".to_string()),
            ]
        );
    }

    /// An `<abbr>` is not an `<a>`, and an anchor written as a target for
    /// something else to jump to carries no address of its own.
    #[test]
    fn a_tag_that_only_starts_like_an_anchor_is_not_one() {
        assert!(anchor_links("<abbr title=\"x\">ABC</abbr><a name=\"top\"></a>").is_empty());
    }

    #[test]
    fn an_address_written_with_entities_comes_back_as_the_address() {
        assert_eq!(
            anchor_links("<a href=\"https://a.example/?x=1&amp;y=2\">both</a>"),
            [("https://a.example/?x=1&y=2".to_string(), "both".to_string())]
        );
    }

    #[test]
    fn the_named_and_numbered_entities_resolve_and_the_rest_stand() {
        assert_eq!(decode_entities("a &lt;b&gt; &quot;c&quot; &#65;&#x42; &nope; d"), "a <b> \"c\" AB &nope; d");
        // Nothing to resolve leaves the text as it was written.
        assert_eq!(decode_entities("plain text"), "plain text");
    }

    #[test]
    fn both_accelerators_and_the_emacs_chord_copy() {
        assert!(chord("c", true, false, false, false));
        assert!(chord("c", false, true, false, false));
        assert!(chord("C", true, false, false, false));
        assert!(chord("w", false, false, true, false));
    }

    #[test]
    fn a_chord_the_binding_does_not_name_is_something_else() {
        assert!(!chord("c", false, false, false, false));
        assert!(!chord("c", true, false, false, true));
        assert!(!chord("c", true, false, true, false));
        assert!(!chord("w", false, true, true, false));
        assert!(!chord("w", false, false, true, true));
        assert!(!chord("v", true, false, false, false));
        assert!(!chord("w", true, false, false, false));
    }

    #[test]
    fn web_and_mail_links_leave_for_the_system() {
        assert!(opens_externally("http"));
        assert!(opens_externally("https"));
        assert!(opens_externally("HTTPS"));
        assert!(opens_externally("mailto"));
    }

    #[test]
    fn other_schemes_are_dropped_rather_than_handed_on() {
        assert!(!opens_externally("file"));
        assert!(!opens_externally("javascript"));
        assert!(!opens_externally("x-some-app"));
        assert!(!opens_externally(""));
    }

    #[test]
    fn only_the_message_page_itself_renders_in_the_pane() {
        assert!(is_loaded_page("about"));
        assert!(!is_loaded_page("https"));
        assert!(!opens_externally("about"));
    }


    /// The image sources the page's CSP allows, or `None` without one.
    fn allowed_image_sources(page: &str) -> Option<Vec<String>> {
        let policy = page.split("img-src").nth(1)?;
        let policy = &policy[..policy.find([';', '"'])?];
        Some(policy.split_whitespace().map(str::to_string).collect())
    }

    #[test]
    fn a_blocked_page_shows_only_the_pictures_the_message_carries() {
        let page = html_page(
            "<img src=\"https://example.test/tracker.png\"><img src=\"data:image/png;base64,abc\">",
            Blocking { images: true, pixels: true },
        );
        assert_eq!(allowed_image_sources(&page), Some(vec!["data:".to_string()]));
    }

    #[test]
    fn a_blocked_page_fetches_nothing_else_either() {
        let page = html_page("<p>hi</p>", Blocking { images: true, pixels: true });
        // Stylesheets, fonts and media report an open as well as a picture
        // does; the inline styles mail is laid out with still apply.
        assert!(page.contains("content=\"default-src 'none';"), "{page}");
        assert!(page.contains("style-src 'unsafe-inline'"), "{page}");
        assert!(!page.contains("http:") && !page.contains("https:"), "{page}");
    }

    #[test]
    fn unblocked_page_keeps_images_without_the_csp() {
        let html = "<img src=\"data:image/png;base64,abc\">";
        let page = html_page(html, Blocking::NONE);
        assert!(page.contains(html));
        assert_eq!(allowed_image_sources(&page), None);
    }

    #[test]
    fn a_page_that_loaded_its_images_still_drops_the_tracking_pixel() {
        let page = html_page(
            "<p>hi</p><img src=\"https://example.test/open\" width=\"1\" height=\"1\">",
            PIXELS,
        );
        assert!(page.contains("<p>hi</p>"));
        assert!(!page.contains("https://example.test/open"));
        assert_eq!(allowed_image_sources(&page), None);
    }

    #[test]
    fn leaving_the_option_off_loads_the_tracking_pixel_with_the_rest() {
        let html = "<img src=\"https://example.test/open\" width=\"1\" height=\"1\">";
        assert!(html_page(html, Blocking::NONE).contains(html));
    }

    #[test]
    fn a_pixel_loses_its_source_and_keeps_everything_else() {
        let stripped = strip_tracking_pixels(
            "<img alt=\"\" src=\"http://t/x?id=1&amp;b=2\" width=1 height=1>",
        );
        assert!(!stripped.contains("http://t/x"));
        assert!(stripped.contains("alt=\"\""));
        assert!(stripped.contains("width=1"));
        assert!(stripped.contains("height=1"));
        assert!(stripped.starts_with("<img") && stripped.ends_with('>'));
    }

    #[test]
    fn a_picture_keeps_its_source() {
        for html in [
            "<img src=\"http://t/x\" width=\"600\" height=\"200\">",
            // A tag that sizes one side leaves the other to the image,
            // which has to be fetched for its size to be known.
            "<img src=\"http://t/x\" width=\"1\">",
            "<img src=\"http://t/x\" height=\"1\">",
            "<img src=\"http://t/x\">",
            // A percentage says nothing about the pixel count.
            "<img src=\"http://t/x\" width=\"1%\" height=\"1%\">",
            "<img src=\"http://t/x\" width=\"auto\" height=\"auto\">",
        ] {
            assert_eq!(strip_tracking_pixels(html), html, "{html}");
        }
    }

    #[test]
    fn the_size_is_read_however_the_tag_spells_it() {
        for html in [
            "<IMG SRC='http://t/x' WIDTH='1' HEIGHT='1'>",
            "<img src=http://t/x width=1px height=1px>",
            "<img src=\"http://t/x\" width=\"0\" height=\"0\">",
            "<img src=\"http://t/x\" style=\"width:1px;height:1px\">",
            "<img src=\"http://t/x\" style=\"max-width:600px;width:1px;height:1px;\">",
            "<img src=\"http://t/x\" width=\"1\" style=\"height: 1px\">",
            "<img src=\"http://t/x\" width=\"1\" height=\"1\" />",
        ] {
            assert!(!strip_tracking_pixels(html).contains("http://t/x"), "{html}");
        }
    }

    #[test]
    fn a_pixel_offered_as_a_set_of_sources_loses_those_too() {
        let stripped = strip_tracking_pixels(
            "<img srcset=\"http://t/1x 1x, http://t/2x 2x\" src=\"http://t/x\" width=1 height=1>",
        );
        assert!(!stripped.contains("http://t/"));
    }

    #[test]
    fn the_document_around_the_pixel_survives_it() {
        let stripped = strip_tracking_pixels(
            "<p>before</p>\
             <img src=\"http://t/beacon\" width=1 height=1>\
             <a title=\"a > b\"><img src=\"http://t/photo\" width=600></a>\
             <p>after</p>",
        );
        assert!(stripped.contains("<p>before</p>"));
        assert!(stripped.contains("<p>after</p>"));
        assert!(stripped.contains("title=\"a > b\""));
        assert!(stripped.contains("http://t/photo"));
        assert!(!stripped.contains("http://t/beacon"));
    }

    #[test]
    fn a_tag_whose_name_only_starts_with_img_is_left_alone() {
        for html in [
            "<images width=1 height=1 src=\"http://t/x\">",
            "<imgx width=1 height=1 src=\"http://t/x\">",
            "no tags at all, and a < that opens nothing",
        ] {
            assert_eq!(strip_tracking_pixels(html), html, "{html}");
        }
    }

    #[test]
    fn markup_the_document_never_closes_is_passed_through_as_it_stands() {
        let html = "<p>text</p><img src=\"http://t/x\" width=1 height=1";
        assert_eq!(strip_tracking_pixels(html), html);
    }}
