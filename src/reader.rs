//! Turns a message into a page that cannot run scripts or load anything unasked.

use crate::mail::Preview;
use ammonia::Builder;
use std::{borrow::Cow, collections::HashMap};

const STYLE: &str = include_str!("../ui/reader.css");

/// The policy the reader page is served with. The sandbox gives it an origin of its own
/// and no scripts. Links open as popups, which the app intercepts and asks about.
pub fn policy(images: bool) -> String {
    format!(
        "sandbox allow-popups; default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'{}",
        if images { "; img-src https: data:" } else { "" }
    )
}

/// `images` allows remote images and maps content IDs to embedded data URLs.
pub fn render(preview: &Preview, images: Option<&HashMap<String, String>>) -> String {
    let body = if preview.html {
        sanitize(&preview.text, images)
    } else {
        format!("<pre>{}</pre>", html_escape::encode_text(&preview.text))
    };
    format!(
        "<!doctype html><meta charset=utf-8><meta name=referrer content=no-referrer><style>{STYLE}</style>{body}"
    )
}

fn sanitize(html: &str, images: Option<&HashMap<String, String>>) -> String {
    let mut clean = Builder::default();
    clean
        .add_tags(["font", "center", "big"])
        .add_tag_attributes("font", ["color", "face", "size"])
        .add_tag_attributes("a", ["target"])
        .add_tag_attributes("table", ["border", "cellpadding", "cellspacing", "width", "bgcolor"])
        .add_tag_attributes("td", ["width", "height", "valign", "bgcolor"])
        .add_tag_attributes("th", ["width", "height", "valign", "bgcolor"])
        .add_tag_attributes("tr", ["valign", "bgcolor"])
        .add_generic_attributes(["align", "dir"])
        .rm_tags(["map", "area"])
        .add_clean_content_tags([
            "title", "noscript", "template", "iframe", "object", "svg", "math", "select", "textarea",
        ])
        .set_tag_attribute_value("a", "target", "_blank")
        .link_rel(Some("noopener noreferrer"))
        .url_relative(ammonia::UrlRelative::Deny)
        .url_schemes(["https", "http", "mailto"].into());
    match images {
        None => {
            clean.rm_tags(["img"]);
        }
        Some(inline) => {
            let inline = inline.clone();
            clean.add_url_schemes(["cid"]);
            clean.attribute_filter(move |tag, name, value| match (tag, name) {
                ("img", "src") => match value.get(..4) {
                    Some(scheme) if scheme.eq_ignore_ascii_case("cid:") => {
                        inline.get(&value[4..].to_lowercase()).map(|data| Cow::Owned(data.clone()))
                    }
                    Some(_) if value.to_lowercase().starts_with("https:") => Some(value.into()),
                    _ => None,
                },
                _ => Some(value.into()),
            });
        }
    }
    clean.clean(html).to_string()
}

/// The text of a rendered page, for systems without a web view.
#[cfg(not(windows))]
pub fn plain(html: &str) -> String {
    let mut clean = Builder::empty();
    clean.clean_content_tags(["style"].into());
    let text = clean.clean(html).to_string();
    html_escape::decode_html_entities(&text).trim().into()
}

/// Whether the message shows the embedded file with this content ID.
pub fn uses_cid(preview: &Preview, cid: &str) -> bool {
    !cid.is_empty() && preview.text.to_lowercase().contains(&format!("cid:{}", cid.to_lowercase()))
}

pub fn has_images(preview: &Preview) -> bool {
    preview.html && preview.text.to_lowercase().contains("<img")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn html(text: &str, images: Option<&HashMap<String, String>>) -> String {
        let preview = Preview { text: text.into(), html: true, ..Default::default() };
        render(&preview, images).split_once("</style>").unwrap().1.into()
    }

    #[test]
    fn active_content_is_removed() {
        let out = html(
            "<title>T</title><style>p{}</style><script>alert(1)</script><base href='https://x'>\
             <meta http-equiv=refresh content='0;url=https://x'><form action='https://x'><b>Hi</b><input></form>\
             <p style='background:url(https://x)' onclick='x()'>a</p><a href='javascript:x()'>j</a>\
             <iframe src='https://x'></iframe><svg><image href='https://x'/></svg>\
             <table background='https://x' bgcolor=red><tr><td>c</table><img src='https://x/a.png'>",
            None,
        );
        for bad in ["alert", "https://x", "javascript", "onclick", "style", "<form", "<img", "<meta", "T<"] {
            assert!(!out.contains(bad), "{bad} in {out}");
        }
        assert!(out.contains("<b>Hi</b>") && out.contains("bgcolor=\"red\""));
    }

    #[test]
    fn links_always_open_through_the_app() {
        let out = html("<a href='https://example.org/?a=1&b=2' target='_self'>x</a>", None);
        assert!(out.contains("target=\"_blank\"") && out.contains("https://example.org/?a=1&amp;b=2"));
        assert!(!out.contains("_self"));
    }

    #[test]
    fn images_only_from_https_or_the_message() {
        let inline = HashMap::from([("logo@x".to_string(), "data:image/png;base64,AA==".to_string())]);
        let out = html(
            "<img src='CID:Logo@X'><img src='cid:other'><img src='http://t/1'><img src='https://t/2' srcset='http://t/3'>\
             <img src='data:image/svg+xml,x'>",
            Some(&inline),
        );
        assert!(out.contains("data:image/png;base64,AA==") && out.contains("https://t/2"));
        for bad in ["t/1", "t/3", "svg", "other"] {
            assert!(!out.contains(bad), "{bad} in {out}");
        }
        assert!(!policy(false).contains("img-src") && !policy(true).contains("allow-scripts"));
    }

    #[test]
    fn plain_text_is_escaped() {
        let preview = Preview { text: "<b> & </pre><script>".into(), ..Default::default() };
        assert!(render(&preview, None).ends_with("<pre>&lt;b&gt; &amp; &lt;/pre&gt;&lt;script&gt;</pre>"));
    }
}
