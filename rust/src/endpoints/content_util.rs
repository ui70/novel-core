//! HTML cleanup shared by the content / full / manga / toutiao endpoints.

use memchr::{memchr, memchr2, memmem};
use once_cell::sync::Lazy;
use regex::Regex;

static CONTENT_STRIP_PATTERNS: Lazy<Vec<Regex>> = Lazy::new(|| {
    [
        r#"<p class="pictureDesc" group-id="\d+" idx="\d+">"#,
        r"</body>|</html>|</div>",
        r#"<p class="picture" group-id="\d+">"#,
        r#"<div data-fanqie-type="image" source="user">"#,
        r"(?s)<head>.*</h1>",
        r"(?s)<!DOCTYPE.*<html>",
        r"(?s)<\?xml.*\?>",
        r#"<p idx="\d+">"#,
        r"(?s)<header>.*</header>",
        r"<article>|</article>",
        r"<footer>|</footer>",
        r"(?s)<tt_keyword.*keyword_ad>",
        r"<p>",
    ]
    .iter()
    .map(|p| Regex::new(p).expect("strip pattern"))
    .collect()
});

static AMP_X_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"&amp;x").unwrap());
static CLOSE_P_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"</p>").unwrap());

static FULL_BR: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)<\s*br\s*/?>").unwrap());
static FULL_OPEN_P: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)<\s*p[^>]*>").unwrap());
static FULL_CLOSE_P: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)<\s*/p\s*>").unwrap());
static FULL_ANY_TAG: Lazy<Regex> = Lazy::new(|| Regex::new(r"<[^>]*>").unwrap());
static FULL_MULTI_NL: Lazy<Regex> = Lazy::new(|| Regex::new(r"\n{2,}").unwrap());

#[derive(Clone, Copy)]
pub struct FullContentProcessor {
    // A plain chapter should not force the fallback regexes to compile.
    br: &'static Lazy<Regex>,
    open_p: &'static Lazy<Regex>,
    close_p: &'static Lazy<Regex>,
    any_tag: &'static Lazy<Regex>,
    multi_nl: &'static Lazy<Regex>,
}

impl Default for FullContentProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl FullContentProcessor {
    pub fn new() -> Self {
        FullContentProcessor {
            br: &FULL_BR,
            open_p: &FULL_OPEN_P,
            close_p: &FULL_CLOSE_P,
            any_tag: &FULL_ANY_TAG,
            multi_nl: &FULL_MULTI_NL,
        }
    }

    /// Converts br/p tags to newlines, strips other tags and normalizes text.
    pub fn process(&self, content: &str) -> String {
        if let Some(text) = simple_content(content) {
            return text;
        }

        let c = self.br.replace_all(content, "\n");
        let c = self.open_p.replace_all(&c, "\n");
        let c = self.close_p.replace_all(&c, "\n");
        let c = self.any_tag.replace_all(&c, "");
        // Every shared strip pattern needs a '<' followed by a '>'. After
        // FULL_ANY_TAG even an unmatched trailing '<' cannot have one.
        let c = AMP_X_RE.replace_all(&c, "&x");
        let c = self.multi_nl.replace_all(&c, "\n");
        c.trim().to_string()
    }
}

/// Accept plain text or a sequence of complete, unnested paragraphs.
/// Any other markup leaves the original input to the regex path.
fn simple_content(content: &str) -> Option<String> {
    let mut rest = content.trim();
    if !rest.starts_with("<p") {
        if memchr(b'<', rest.as_bytes()).is_some() {
            return None;
        }
        if memchr(b'&', rest.as_bytes()).is_none()
            && memmem::find(rest.as_bytes(), b"\n\n").is_none()
        {
            return Some(rest.to_owned());
        }
        let mut out = String::with_capacity(rest.len());
        append_lines(&mut out, rest);
        return Some(out);
    }

    // Most paragraphs need only the tag boundary scan and a single copy.
    let normalize = memchr2(b'\n', b'&', rest.as_bytes()).is_some();
    let mut out = String::with_capacity(rest.len());
    while !rest.is_empty() {
        rest = if let Some(text) = rest.strip_prefix("<p>") {
            text
        } else {
            let idx = rest.strip_prefix("<p idx=\"")?;
            let digits = idx.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return None;
            }
            idx[digits..].strip_prefix("\">")?
        };
        let end = memchr(b'<', rest.as_bytes())?;
        let text = &rest[..end];
        rest = rest[end..].strip_prefix("</p>")?;
        if normalize {
            append_lines(&mut out, text);
        } else if out.is_empty() {
            out.push_str(text.trim_start());
        } else if !text.is_empty() {
            out.push('\n');
            out.push_str(text);
        }
        // Spaces between tags survive newline collapsing, even on blank lines.
        if !rest.is_empty() && !rest.starts_with('<') {
            let next = memchr(b'<', rest.as_bytes())?;
            if !rest[..next].trim().is_empty() {
                return None;
            }
            append_lines(&mut out, &rest[..next]);
            rest = &rest[next..];
        }
    }
    out.truncate(out.trim_end().len());
    Some(out)
}

/// Each tag and each LF separates lines. Skip empty lines only, preserving
/// internal whitespace and CRs exactly as the LF-only regex does.
fn append_lines(out: &mut String, text: &str) {
    for mut line in text.split('\n') {
        if out.is_empty() {
            line = line.trim_start();
        }
        if line.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        if line.contains('&') {
            while let Some((before, after)) = line.split_once("&amp;x") {
                out.push_str(before);
                out.push_str("&x");
                line = after;
            }
        }
        out.push_str(line);
    }
}

/// `processFullContent` as a free function.
pub fn process_full_content(content: &str) -> String {
    FullContentProcessor::new().process(content)
}

/// `processContentPatterns`.
pub fn process_content_patterns(content: &str) -> String {
    let mut c = content.to_string();
    for re in CONTENT_STRIP_PATTERNS.iter() {
        c = re.replace_all(&c, "").into_owned();
    }
    c = AMP_X_RE.replace_all(&c, "&x").into_owned();
    c = CLOSE_P_RE.replace_all(&c, "\n").into_owned();
    c.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn previous_full_content(content: &str) -> String {
        let c = FULL_BR.replace_all(content, "\n");
        let c = FULL_OPEN_P.replace_all(&c, "\n");
        let c = FULL_CLOSE_P.replace_all(&c, "\n");
        let mut c = FULL_ANY_TAG.replace_all(&c, "").into_owned();
        for re in CONTENT_STRIP_PATTERNS.iter() {
            c = re.replace_all(&c, "").into_owned();
        }
        c = AMP_X_RE.replace_all(&c, "&x").into_owned();
        c = FULL_MULTI_NL.replace_all(&c, "\n").into_owned();
        c.trim().to_string()
    }

    #[test]
    fn plain_text_and_paragraphs_match_previous_cleanup() {
        for input in [
            "",
            " \n\t\u{3000}",
            " 首行\n正文\n末尾 ",
            "  你好，🌍\n\n\n第二行\r\n\r\n末尾  ",
            "a&amp;x&amp;x &amp;amp;x &amp; X &amp;X",
            "<p></p><p>\n</p><p>　</p>",
            "<p>  开头 </p><p></p><p> 末尾  </p>",
            r#"<p idx="12">  甲</p> <p idx="13">乙</p><p>丙</p>"#,
            "<p>甲</p> \n\t<p>乙</p>\r\n<p>丙</p>",
            r#"<p idx="0">第一段&amp;x</p><p idx="001">β</p><p>終</p>"#,
            " \n<p>\n  \nA\n\n B\n</p><p>\n&amp;x\n</p>\t",
        ] {
            let expected = previous_full_content(input);
            assert_eq!(simple_content(input).as_ref(), Some(&expected), "{input:?}");
            assert_eq!(process_full_content(input), expected, "{input:?}");
        }
    }

    #[test]
    fn mixed_and_malformed_markup_falls_back_to_previous_cleanup() {
        for input in [
            "<p>一</p><p><b>二</b><br/>三&amp;x</p>",
            "前言<p>中间</p>结尾",
            "<p>a</p>text<p>b</p>",
            "<P> a<BR /> b</P>",
            "<p>start<p>nested</p></p>",
            "<p>missing close",
            "<p>ok</p><",
            "a < b > c < d",
            "<p idx=\"\">empty</p>",
            "<p idx=\"１２\">digits</p>",
            "<html><head>Title</head><article>正文</article></html>",
            "&am<i>p;x",
        ] {
            assert_eq!(simple_content(input), None, "{input:?}");
            assert_eq!(
                process_full_content(input),
                previous_full_content(input),
                "{input:?}"
            );
        }
    }
}
