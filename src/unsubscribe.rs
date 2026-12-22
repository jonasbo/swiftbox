//! Leaving mailing lists through the List-Unsubscribe headers (RFC 2369 and RFC 8058).

use crate::{
    error::{Error, Result},
    mail::Unsubscribe,
    web::CLIENT,
};

pub const HEADERS: [&str; 2] = ["List-Unsubscribe", "List-Unsubscribe-Post"];
const ONE_CLICK: &str = "List-Unsubscribe=One-Click";

/// The secure web address to leave the list, if the message has one. Lists that only accept
/// mail are left out, because swiftbox does not send any.
pub fn parse(addresses: &str, post: &str) -> Option<Unsubscribe> {
    let url = addresses
        .split('<')
        .skip(1)
        .filter_map(|part| part.split_once('>'))
        .filter_map(|(inner, _)| {
            // Folding may leave spaces inside a long address.
            url::Url::parse(&inner.split_whitespace().collect::<String>()).ok()
        })
        .find(|url| {
            // A message must not make the app call devices in the local network.
            url.scheme() == "https" && url.domain().is_some_and(|host| psl::domain_str(host).is_some())
        })?;
    Some(Unsubscribe { url: url.into(), one_click: post.trim().eq_ignore_ascii_case(ONE_CLICK) })
}

pub fn host(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(Into::into)).unwrap_or_default()
}

/// Asks the sender's server to stop. Sends no cookies and follows no redirects.
pub async fn send(url: &str) -> Result<()> {
    let request = CLIENT
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .timeout(std::time::Duration::from_secs(20))
        .body(ONE_CLICK);
    let status = request.send().await?.status();
    if status.is_success() { Ok(()) } else { Err(Error::Http(status.as_u16())) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn only_secure_public_addresses_are_offered() {
        let url = |s: &str| parse(s, "").map(|u| u.url);
        assert_eq!(
            url("<mailto:leave@example.org>, <https://news.example.org/u?a=1,2>").unwrap(),
            "https://news.example.org/u?a=1,2"
        );
        assert_eq!(url("<https://example.org/\r\n long>").unwrap(), "https://example.org/long");
        for bad in [
            "",
            "https://example.org/u",
            "<mailto:leave@example.org>",
            "<http://example.org/u>",
            "<https://192.168.1.1/u>",
            "<https://[::1]/u>",
            "<https://localhost/u>",
            "<javascript:x>",
            "<https://example.org/u",
        ] {
            assert_eq!(url(bad), None, "{bad}");
        }
        assert!(parse("<https://example.org/u>", " List-Unsubscribe=One-Click ").unwrap().one_click);
        assert!(!parse("<https://example.org/u>", "x").unwrap().one_click);
    }

    #[tokio::test]
    async fn one_click_request() {
        for (answer, expected) in
            [("200 OK", Ok(())), ("302 Found\r\nLocation: http://127.0.0.1:1/", Err(Error::Http(302)))]
        {
            let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/u?id=1", server.local_addr().unwrap());
            let serve = async {
                let mut stream = server.accept().await.unwrap().0;
                let mut request = String::new();
                while !request.ends_with(ONE_CLICK) {
                    let mut chunk = [0; 1024];
                    let count = stream.read(&mut chunk).await.unwrap();
                    assert!(count > 0, "{request}");
                    request += std::str::from_utf8(&chunk[..count]).unwrap();
                }
                let reply = format!("HTTP/1.1 {answer}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                stream.write_all(reply.as_bytes()).await.unwrap();
                request.to_lowercase()
            };
            let (result, request) = tokio::join!(send(&url), serve);
            assert_eq!(result, expected);
            assert!(request.starts_with("post /u?id=1 ") && !request.contains("cookie"));
        }
    }
}
