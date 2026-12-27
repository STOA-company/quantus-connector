//! Outbound HTTP with an explicit shared time budget.
pub mod pinned;

use qb_types::time::Deadline;
pub use reqwest::{header, Body, Method, StatusCode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Deadline,
    Transport,
    Client,
}

/// Local plaintext is only for a process on this machine. Accept a typed
/// address, never a hostname, URL with credentials, or external interface.
pub fn loopback_origin(address: std::net::SocketAddr) -> Result<String, Error> {
    if !address.ip().is_loopback() || address.port() == 0 {
        return Err(Error::Client);
    }
    let uri = hyper::Uri::builder()
        .scheme(hyper::http::uri::Scheme::HTTP)
        .authority(address.to_string())
        .path_and_query("/")
        .build()
        .map_err(|_| Error::Client)?;
    Ok(uri.to_string().trim_end_matches('/').to_owned())
}

#[cfg(test)]
#[test]
fn local_origins_are_numeric_and_nonzero() {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    for (ip, expected) in [
        (Ipv4Addr::LOCALHOST.into(), "http://127.0.0.1:8181"),
        (Ipv6Addr::LOCALHOST.into(), "http://[::1]:8181"),
    ] {
        assert_eq!(
            loopback_origin(SocketAddr::new(ip, 8181)).as_deref(),
            Ok(expected)
        );
        assert!(loopback_origin(SocketAddr::new(ip, 0)).is_err());
    }
    assert!(loopback_origin((Ipv4Addr::UNSPECIFIED, 8181).into()).is_err());
    assert!(loopback_origin(([192, 0, 2, 1], 8181).into()).is_err());
}

fn classify(error: &reqwest::Error) -> Error {
    if error.is_timeout() {
        Error::Deadline
    } else {
        Error::Transport
    }
}

fn client() -> Result<reqwest::Client, Error> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| Error::Client)
}

pub struct Response {
    inner: reqwest::Response,
    deadline: Deadline,
}
impl Response {
    pub fn into_raw(self) -> reqwest::Response {
        self.inner
    }
    pub fn status(&self) -> StatusCode {
        self.inner.status()
    }
    pub fn headers(&self) -> &header::HeaderMap {
        self.inner.headers()
    }
    /// Reads at most one available chunk; callers need not buffer the whole body.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, Error> {
        self.deadline.remaining().ok_or(Error::Deadline)?;
        self.inner
            .chunk()
            .await
            .map(|chunk| chunk.map(|bytes| bytes.to_vec()))
            .map_err(|e| classify(&e))
    }
}

pub struct NoRetry(reqwest::Client);
impl NoRetry {
    pub fn new() -> Result<Self, Error> {
        client().map(Self)
    }
    /// Check the URL parser preserves the exact request target before sending it.
    pub fn preserves_target(origin: &str, target: &str) -> bool {
        let Ok(base) = reqwest::Url::parse(origin) else {
            return false;
        };
        if !matches!(base.scheme(), "http" | "https")
            || base.host().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.path() != "/"
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return false;
        }
        let Ok(url) = reqwest::Url::parse(&format!("{origin}{target}")) else {
            return false;
        };
        let actual = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        };
        actual == target
    }

    pub async fn send(
        &self,
        deadline: Deadline,
        method: Method,
        url: &str,
        headers: header::HeaderMap,
        body: Vec<u8>,
    ) -> Result<Response, Error> {
        self.send_stream(deadline, method, url, headers, body.into())
            .await
    }
    pub async fn send_stream(
        &self,
        deadline: Deadline,
        method: Method,
        url: &str,
        headers: header::HeaderMap,
        body: Body,
    ) -> Result<Response, Error> {
        let response = self
            .0
            .request(method, url)
            .headers(headers)
            .body(body)
            .timeout(deadline.remaining().ok_or(Error::Deadline)?)
            .send()
            .await
            .map_err(|e| classify(&e))?;
        Ok(Response {
            inner: response,
            deadline,
        })
    }
}

/// Only safe read methods are accepted.
///
/// ```compile_fail
/// let _ = qb_http_client::ReadMethod::Post;
/// ```
#[derive(Clone, Copy)]
pub enum ReadMethod {
    Get,
    Head,
}
impl ReadMethod {
    fn method(self) -> Method {
        match self {
            Self::Get => Method::GET,
            Self::Head => Method::HEAD,
        }
    }
}
pub struct ReadRetry(reqwest::Client);
impl ReadRetry {
    pub fn new() -> Result<Self, Error> {
        client().map(Self)
    }
    pub async fn send(
        &self,
        deadline: Deadline,
        method: ReadMethod,
        url: &str,
        headers: header::HeaderMap,
    ) -> Result<Response, Error> {
        for attempt in 0..2 {
            let result = self
                .0
                .request(method.method(), url)
                .headers(headers.clone())
                .timeout(deadline.remaining().ok_or(Error::Deadline)?)
                .send()
                .await;
            match result {
                Ok(response)
                    if attempt == 0
                        && matches!(response.status().as_u16(), 429 | 502 | 503 | 504)
                        && deadline.remaining().is_some() =>
                {
                    continue
                }
                Ok(response) => {
                    return Ok(Response {
                        inner: response,
                        deadline,
                    })
                }
                Err(error)
                    if attempt == 0
                        && (error.is_connect() || error.is_request())
                        && !error.is_timeout()
                        && deadline.remaining().is_some() =>
                {
                    continue
                }
                Err(error) => return Err(classify(&error)),
            }
        }
        Err(Error::Transport)
    }
}

/// Validate an explicit upstream `Host` header value: hostname or IPv4 with optional `:port`,
/// length 1..=253, no whitespace, control characters, `/`, `@`, `\`, or `,`.
pub fn valid_origin_host(value: &str) -> bool {
    if value.is_empty() || value.len() > 253 {
        return false;
    }
    if value
        .bytes()
        .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'/' | b'@' | b'\\' | b','))
    {
        return false;
    }
    let (host, port) = match value.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (value, None),
    };
    if let Some(port) = port {
        let nonzero_start = port
            .as_bytes()
            .first()
            .is_some_and(|b| matches!(b, b'1'..=b'9'));
        if !nonzero_start
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return false;
        }
    }
    if host.is_empty() {
        return false;
    }
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    let mut last_all_digits = false;
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        let bytes = label.as_bytes();
        let first_ok = bytes.first().is_some_and(u8::is_ascii_alphanumeric);
        let last_ok = bytes.last().is_some_and(u8::is_ascii_alphanumeric);
        if !first_ok
            || !last_ok
            || !bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        {
            return false;
        }
        last_all_digits = bytes.iter().all(u8::is_ascii_digit);
    }
    !last_all_digits
}

/// Pooled fixed-origin transport that preserves the incoming request target.
pub struct OriginClient {
    scheme: hyper::http::uri::Scheme,
    authority: hyper::http::uri::Authority,
    host: Option<header::HeaderValue>,
    client: hyper_util::client::legacy::Client<
        hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
        Body,
    >,
}
impl OriginClient {
    pub fn new(origin: &str) -> Result<Self, Error> {
        Self::build(origin, None)
    }
    pub fn with_host(origin: &str, host: &str) -> Result<Self, Error> {
        Self::build(origin, Some(host))
    }
    fn build(origin: &str, host: Option<&str>) -> Result<Self, Error> {
        let uri: hyper::Uri = origin.parse().map_err(|_| Error::Client)?;
        let scheme = uri.scheme().cloned().ok_or(Error::Client)?;
        let authority = uri.authority().cloned().ok_or(Error::Client)?;
        if !matches!(scheme.as_str(), "http" | "https")
            || authority.as_str().contains('@')
            || !matches!(uri.path_and_query().map(|p| p.as_str()), None | Some("/"))
        {
            return Err(Error::Client);
        }
        let host = match host {
            Some(value) => {
                if !valid_origin_host(value) {
                    return Err(Error::Client);
                }
                Some(header::HeaderValue::from_str(value).map_err(|_| Error::Client)?)
            }
            None => None,
        };
        let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
        http.enforce_http(false);
        http.set_nodelay(true);
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_native_roots()
            .map_err(|_| Error::Client)?
            .https_or_http()
            .enable_http1()
            .wrap_connector(http);
        let mut builder =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new());
        builder.retry_canceled_requests(false);
        Ok(Self {
            scheme,
            authority,
            host,
            client: builder.build(connector),
        })
    }
    pub async fn send(
        &self,
        deadline: Deadline,
        method: Method,
        target: &hyper::http::uri::PathAndQuery,
        headers: header::HeaderMap,
        body: Body,
    ) -> Result<hyper::Response<hyper::body::Incoming>, Error> {
        if deadline.remaining().is_none() {
            return Err(Error::Deadline);
        }
        if !target.as_str().starts_with('/') {
            return Err(Error::Client);
        }
        let uri = hyper::Uri::builder()
            .scheme(self.scheme.clone())
            .authority(self.authority.clone())
            .path_and_query(target.clone())
            .build()
            .map_err(|_| Error::Client)?;
        let mut request = hyper::Request::new(body);
        *request.method_mut() = method;
        *request.uri_mut() = uri;
        *request.headers_mut() = headers;
        request.headers_mut().remove(header::HOST);
        if let Some(host) = &self.host {
            request.headers_mut().insert(header::HOST, host.clone());
        }
        self.client
            .request(request)
            .await
            .map_err(|_| Error::Transport)
    }
}
