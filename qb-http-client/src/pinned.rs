//! SSRF-hardened DNS-pinned HTTPS GET client for untrusted client metadata URLs (CIMD).
//!
//! Security invariants:
//! - Accepts ONLY globally routable public IP addresses (blocks RFC 1918, loopback, link-local /
//!   cloud metadata, CGNAT, documentation, multicast, reserved, NAT64, IPv4-mapped IPv6, ULA).
//! - Pins TCP connection to the pre-verified public IP while preserving `Host` header, TLS SNI,
//!   and native-roots certificate verification for the original HTTPS hostname.
//! - Disables HTTP proxies, HTTP redirects (3xx fails closed), and automatic retries.
//! - Enforces `Accept-Encoding: identity`, rejects compressed responses, requires `200 OK` + JSON
//!   `Content-Type`, and bounds raw response bytes + shared [`Deadline`] across the entire transfer.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use qb_types::time::Deadline;
use reqwest::header;

/// Classification of SSRF-hardened pinned HTTPS fetch failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinnedHttpsError {
    InvalidUrl,
    NonPublicIp,
    Redirect,
    Status(u16),
    Encoded,
    NonJson,
    TooLarge,
    Tls,
    Deadline,
    Transport,
}

/// Verified raw JSON document response returned by [`fetch_pinned_https_json`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedHttpsResponse {
    pub body: Vec<u8>,
}

/// Returns `true` iff `ip` is a globally routable public IPv4 or IPv6 address.
#[must_use]
pub fn ip_is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_is_public(v4),
        IpAddr::V6(v6) => ipv6_is_public(v6),
    }
}

fn ipv4_is_public(v4: Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    let blocked = a == 0
        || a == 10
        || (a == 100 && (b & 0xc0) == 64)
        || a == 127
        || (a == 169 && b == 254)
        || (a == 172 && (b & 0xf0) == 16)
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 168)
        || (a == 198 && (b & 0xfe) == 18)
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224;
    !blocked
}

fn ipv6_is_public(v6: Ipv6Addr) -> bool {
    let [s0, s1, s2, _, _, _, _, _] = v6.segments();
    // Only RFC 4291 Global Unicast (`2000::/3`) may be globally routable; this automatically
    // rejects ::, ::1, ::ffff:0:0/96 (IPv4-mapped), 64:ff9b::/96 (NAT64), fc00::/7 (ULA),
    // fe80::/10 (link-local), fec0::/10 (site-local), and ff00::/8 (multicast).
    if (s0 & 0xe000) != 0x2000 {
        return false;
    }
    let special_global = (s0 == 0x2001 && s1 == 0x0000)
        || (s0 == 0x2001 && s1 == 0x0002 && s2 == 0x0000)
        || (s0 == 0x2001 && (s1 & 0xfff0) == 0x0010)
        || (s0 == 0x2001 && (s1 & 0xfff0) == 0x0020)
        || (s0 == 0x2001 && s1 == 0x0db8)
        || s0 == 0x2002
        || (s0 == 0x3fff && (s1 & 0xf000) == 0x0000);
    !special_global
}

fn validate_https_url_host(url: &str, expected_host: &str) -> Result<(), PinnedHttpsError> {
    let parsed = reqwest::Url::parse(url).map_err(|_| PinnedHttpsError::InvalidUrl)?;
    if parsed.scheme() != "https" {
        return Err(PinnedHttpsError::InvalidUrl);
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return Err(PinnedHttpsError::InvalidUrl);
    }
    if !matches!(parsed.port(), None | Some(443)) {
        return Err(PinnedHttpsError::InvalidUrl);
    }
    let host = parsed
        .host_str()
        .ok_or(PinnedHttpsError::InvalidUrl)?
        .trim_end_matches('.');
    if !host.eq_ignore_ascii_case(expected_host.trim_end_matches('.')) {
        return Err(PinnedHttpsError::InvalidUrl);
    }
    Ok(())
}

fn is_tls_error(err: &reqwest::Error) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(node) = current {
        let msg = node.to_string().to_ascii_lowercase();
        if msg.contains("certificate")
            || msg.contains("invalidpeer")
            || msg.contains("unknownissuer")
            || msg.contains("notvalidforname")
            || msg.contains("expired")
            || msg.contains("tls handshake")
            || msg.contains("invalid peer certificate")
        {
            return true;
        }
        current = node.source();
    }
    false
}

fn validate_response_headers(
    response: &reqwest::Response,
    max_bytes: usize,
) -> Result<(), PinnedHttpsError> {
    let status = response.status().as_u16();
    if (300..400).contains(&status) {
        return Err(PinnedHttpsError::Redirect);
    }
    if status != 200 {
        return Err(PinnedHttpsError::Status(status));
    }
    if let Some(enc) = response.headers().get(header::CONTENT_ENCODING) {
        let value = enc.to_str().map_err(|_| PinnedHttpsError::Encoded)?;
        let trimmed = value.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("identity") {
            return Err(PinnedHttpsError::Encoded);
        }
    }
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if media_type != "application/json" && !media_type.ends_with("+json") {
        return Err(PinnedHttpsError::NonJson);
    }
    if let Some(declared) = response.headers().get(header::CONTENT_LENGTH) {
        let raw = declared.to_str().map_err(|_| PinnedHttpsError::TooLarge)?;
        if let Ok(len) = raw.trim().parse::<usize>() {
            if len > max_bytes {
                return Err(PinnedHttpsError::TooLarge);
            }
        }
    }
    Ok(())
}

/// Performs a single DNS-pinned HTTPS `GET` to `url` at pre-verified public `pinned_ip:443`.
pub async fn fetch_pinned_https_json(
    url: &str,
    host: &str,
    pinned_ip: IpAddr,
    user_agent: &str,
    deadline: Deadline,
    max_bytes: usize,
) -> Result<PinnedHttpsResponse, PinnedHttpsError> {
    if !ip_is_public(pinned_ip) {
        return Err(PinnedHttpsError::NonPublicIp);
    }
    validate_https_url_host(url, host)?;
    let remaining = deadline.remaining().ok_or(PinnedHttpsError::Deadline)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(remaining)
        .resolve(host, SocketAddr::new(pinned_ip, 443))
        .build()
        .map_err(|_| PinnedHttpsError::InvalidUrl)?;

    let mut response = client
        .get(url)
        .header(header::USER_AGENT, user_agent)
        .header(header::ACCEPT, "application/json")
        .header(header::ACCEPT_ENCODING, "identity")
        .timeout(deadline.remaining().ok_or(PinnedHttpsError::Deadline)?)
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                PinnedHttpsError::Deadline
            } else if is_tls_error(&err) {
                PinnedHttpsError::Tls
            } else {
                PinnedHttpsError::Transport
            }
        })?;

    validate_response_headers(&response, max_bytes)?;

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| {
        if err.is_timeout() {
            PinnedHttpsError::Deadline
        } else {
            PinnedHttpsError::Transport
        }
    })? {
        if deadline.remaining().is_none() {
            return Err(PinnedHttpsError::Deadline);
        }
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(PinnedHttpsError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(PinnedHttpsResponse { body })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_is_public_blocks_private_metadata_cgnat_loopback_and_ipv6_specials() {
        let blocked: &[IpAddr] = &[
            IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(100, 127, 255, 254)),
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(172, 31, 255, 254)),
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
            IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(255, 255, 255, 255)),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
            IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 1)),
            IpAddr::V6(Ipv6Addr::new(0xfd12, 0x3456, 0, 0, 0, 0, 0, 1)),
            IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x7f00, 0x0001)),
            IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0xa9fe, 0xa9fe)),
            IpAddr::V6(Ipv6Addr::new(0x0064, 0xff9b, 0, 0, 0, 0, 0x0a00, 0x0001)),
            IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1)),
            IpAddr::V6(Ipv6Addr::new(0x2002, 0x7f00, 0x0001, 0, 0, 0, 0, 1)),
            IpAddr::V6(Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 1)),
        ];
        for ip in blocked {
            assert!(!ip_is_public(*ip), "expected blocked IP {ip}");
        }
        let allowed: &[IpAddr] = &[
            IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
            IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            IpAddr::V4(Ipv4Addr::new(172, 32, 0, 1)),
            IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)),
        ];
        for ip in allowed {
            assert!(ip_is_public(*ip), "expected public IP {ip}");
        }
    }

    #[test]
    fn fetch_pinned_rejects_non_public_ip_and_non_https_before_network(
    ) -> Result<(), std::io::Error> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(reject_before_network());
        Ok(())
    }

    async fn reject_before_network() {
        let Some(deadline) = Deadline::after(std::time::Duration::from_secs(2)) else {
            return;
        };
        let err = fetch_pinned_https_json(
            "https://client.example/oauth-client.json",
            "client.example",
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            "example-client/1.0",
            deadline,
            8192,
        )
        .await;
        assert_eq!(err, Err(PinnedHttpsError::NonPublicIp));

        let err_http = fetch_pinned_https_json(
            "http://client.example/oauth-client.json",
            "client.example",
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            "example-client/1.0",
            deadline,
            8192,
        )
        .await;
        assert_eq!(err_http, Err(PinnedHttpsError::InvalidUrl));
    }
}
