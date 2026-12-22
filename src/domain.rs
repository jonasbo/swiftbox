//! Sender domains, as automatic cleanup and the inbox overview group them.

/// Mail services whose addresses belong to unrelated people. Ends in a dot when the service
/// uses the name in many countries.
const SHARED: [&str; 64] = [
    "126.com",
    "163.com",
    "aol.",
    "bigpond.com",
    "bluewin.ch",
    "btinternet.com",
    "comcast.net",
    "cox.net",
    "duck.com",
    "fastmail.com",
    "fastmail.fm",
    "free.fr",
    "freenet.de",
    "gmail.com",
    "gmx.",
    "googlemail.com",
    "hey.com",
    "hotmail.",
    "hushmail.com",
    "icloud.com",
    "inbox.lv",
    "kpnmail.nl",
    "laposte.net",
    "libero.it",
    "live.",
    "mac.com",
    "mail.com",
    "mail.ru",
    "mailbox.org",
    "mailfence.com",
    "me.com",
    "mozmail.com",
    "msn.com",
    "naver.com",
    "o2.pl",
    "orange.fr",
    "outlook.",
    "pm.me",
    "posteo.de",
    "privaterelay.appleid.com",
    "proton.me",
    "protonmail.",
    "proximus.be",
    "purelymail.com",
    "qq.com",
    "rediffmail.com",
    "rocketmail.com",
    "sbcglobal.net",
    "seznam.cz",
    "sfr.fr",
    "skynet.be",
    "t-online.de",
    "telenet.be",
    "tuta.com",
    "tutanota.com",
    "verizon.net",
    "virgilio.it",
    "wanadoo.fr",
    "web.de",
    "wp.pl",
    "yahoo.",
    "yandex.",
    "ziggo.nl",
    "zoho.com",
];

/// The registered domain of an address: `news.shop.example.co.uk` belongs to `example.co.uk`.
/// Empty for an address without a domain.
pub fn of(address: &str) -> &str {
    let host = address.rsplit_once('@').map_or("", |(_, host)| host);
    // Relay addresses share a host below a company's own domain.
    if is_shared(host) { host } else { psl::domain_str(host).unwrap_or(host) }
}

/// Whether unrelated people have addresses at this domain.
pub fn is_shared(domain: &str) -> bool {
    SHARED.iter().any(|name| match name.strip_suffix('.') {
        // Only country endings such as `.com` or `.co.uk`, so not `live.example.org`.
        Some(brand) => domain
            .strip_prefix(brand)
            .and_then(|rest| rest.strip_prefix('.'))
            .is_some_and(|_| psl::domain_str(domain) == Some(domain)),
        None => domain == *name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subdomains_belong_to_the_registered_domain() {
        for (address, domain) in [
            ("a@example.org", "example.org"),
            ("a@news.mail.example.org", "example.org"),
            ("a@news.example.co.uk", "example.co.uk"),
            ("a@co.uk", "co.uk"),
            ("a@notexample.org", "notexample.org"),
            ("a@example.org.invalid", "org.invalid"),
            ("a@localhost", "localhost"),
            ("a@privaterelay.appleid.com", "privaterelay.appleid.com"),
            ("a@id.appleid.com", "appleid.com"),
            ("", ""),
        ] {
            assert_eq!(of(address), domain, "{address}");
        }
    }

    #[test]
    fn mail_services_are_shared() {
        for shared in ["gmail.com", "hotmail.co.uk", "outlook.com", "yahoo.fr", "live.nl"] {
            assert!(is_shared(shared), "{shared}");
        }
        for own in ["example.org", "live.example.org", "outlook", "mygmail.com", ""] {
            assert!(!is_shared(own), "{own}");
        }
    }
}
