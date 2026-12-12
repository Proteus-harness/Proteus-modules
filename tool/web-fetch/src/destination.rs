//! Only ordinary public HTTP(S) destinations. Validate the values handed to
//! the connector itself, without a second, unchecked system lookup.
use anyhow::{Result, ensure};
use ipnet::IpNet;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::LazyLock,
};
use url::{Host, Url};

pub const MAX_URL_BYTES: usize = 2048;

// Conservative exclusions from the IANA IPv4/IPv6 special-purpose registries.
// Limit IPv6 to the allocated global-unicast space, excluding transition,
// documentation and protocol ranges. Never reinterpret an embedded IPv4.
static SPECIAL: LazyLock<Vec<IpNet>> = LazyLock::new(|| {
    [
        "0.0.0.0/8",
        "10.0.0.0/8",
        "100.64.0.0/10",
        "127.0.0.0/8",
        "168.63.129.16/32",
        "169.254.0.0/16",
        "172.16.0.0/12",
        "192.0.0.0/24",
        "192.0.2.0/24",
        "192.31.196.0/24",
        "192.52.193.0/24",
        "192.88.99.0/24",
        "192.168.0.0/16",
        "192.175.48.0/24",
        "198.18.0.0/15",
        "198.51.100.0/24",
        "203.0.113.0/24",
        "224.0.0.0/3",
        "2001::/23",
        "2001:db8::/32",
        "2002::/16",
        "2620:4f:8000::/48",
        "3fff::/20",
    ]
    .into_iter()
    .map(|s| s.parse().expect("valid network prefix"))
    .collect()
});

pub fn public(ip: IpAddr) -> bool {
    if let IpAddr::V6(v6) = ip
        && v6.segments()[0] & 0xe000 != 0x2000
    {
        return false;
    }
    !SPECIAL.iter().any(|net| net.contains(&ip))
}

fn public_name(name: &str) -> bool {
    let name = name.strip_suffix('.').unwrap_or(name);
    name.len() <= 253
        && name.contains('.')
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
        && ![
            "localhost",
            "local",
            "localdomain",
            "internal",
            "lan",
            "home",
            "arpa",
            "onion",
            "test",
            "invalid",
            "example",
        ]
        .contains(&name.rsplit('.').next().unwrap_or_default())
}

pub fn parse(input: &str, base: Option<&Url>) -> Result<Url> {
    ensure!(
        input.len() <= MAX_URL_BYTES
            && !input.contains('\\')
            && !input.chars().any(char::is_control)
            && input.trim() == input
            && !input.is_empty(),
        "invalid or overly long documentation URL"
    );
    if base.is_none() {
        ensure!(
            input.split_once("://").is_some_and(|(scheme, _)| {
                scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")
            }),
            "expected an absolute HTTP(S) URL"
        );
    }
    let mut url = match base {
        Some(base) => base.join(input),
        None => Url::parse(input),
    }
    .map_err(|_| anyhow::anyhow!("expected an absolute HTTP(S) URL"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.as_str().len() <= MAX_URL_BYTES,
        "use a public HTTP(S) URL on its standard port without credentials"
    );
    ensure!(
        !url.query_pairs().any(|(key, _)| matches!(
            key.to_ascii_lowercase().as_str(),
            "access_token"
                | "api_key"
                | "apikey"
                | "token"
                | "authorization"
                | "password"
                | "signature"
                | "x-amz-signature"
                | "x-goog-signature"
        )),
        "authenticated or signed URLs are not supported"
    );
    ensure!(
        !base.is_some_and(|previous| previous.scheme() == "https" && url.scheme() != "https"),
        "HTTPS downgrade refused"
    );
    let allowed = match url.host() {
        Some(Host::Ipv4(ip)) => public(ip.into()),
        Some(Host::Ipv6(ip)) => public(ip.into()),
        Some(Host::Domain(name)) => public_name(name),
        None => false,
    };
    ensure!(allowed, "only public documentation hosts are allowed");
    url.set_fragment(None);
    Ok(url)
}

fn checked(addrs: impl Iterator<Item = SocketAddr>) -> io::Result<Addrs> {
    let mut approved = Vec::new();
    for address in addrs {
        if !public(address.ip()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "non-public address",
            ));
        }
        approved.push(address);
    }
    if approved.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "no public address"));
    }
    Ok(Box::new(approved.into_iter()))
}

pub struct PublicDns;

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            if !public_name(name.as_str()) {
                return Err("not a public DNS name".into());
            }
            let addresses = tokio::net::lookup_host((name.as_str(), 0)).await?;
            Ok(checked(addresses)?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_and_special_destinations_are_not_documents() {
        for url in [
            "file:///tmp/fixture",
            "https:example.org",
            "https://example.org/?api_key=fixture",
            "http://localhost/",
            "https://x.local./",
            "http://printer/",
            "http://127.0.0.1/",
            "https://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "https://192.168.1.1/",
            "https://169.254.1.1/",
            "https://[fd00::1]/",
            "https://[2001:db8::1]/",
            "https://docs.example.org:1234/",
            "https://reader:private@example.org/",
            "https://user@example.org/",
        ] {
            assert!(parse(url, None).is_err());
        }
        assert_eq!(
            parse("https://EXAMPLE.ORG/docs/#one", None)
                .unwrap()
                .as_str(),
            "https://example.org/docs/"
        );
    }

    #[test]
    fn one_nonpublic_dns_answer_rejects_the_entire_set() {
        let one: SocketAddr = "93.184.216.34:0".parse().unwrap();
        let two: SocketAddr = "[2606:2800:220:1:248:1893:25c8:1946]:0".parse().unwrap();
        let local: SocketAddr = "10.0.0.1:0".parse().unwrap();
        assert!(checked([one, local, two].into_iter()).is_err());
        assert!(checked(std::iter::empty()).is_err());
        assert_eq!(
            checked([one, two].into_iter()).unwrap().collect::<Vec<_>>(),
            [one, two]
        );
    }
}
