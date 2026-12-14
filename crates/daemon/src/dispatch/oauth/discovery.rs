use super::*;

pub(super) fn http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| format!("could not build the OAuth HTTP client: {error}"))
}

/// `Url::host_str` keeps the brackets on IPv6 literals; IP parsing
/// and socket-address lookup want the bare address. (Windows
/// tolerates the bracketed form in lookups, Linux does not — the
/// bare form is correct everywhere.)
fn bare_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|stripped| stripped.strip_suffix(']'))
        .unwrap_or(host)
}

pub(super) fn host_is_loopback_literal(host: Option<&str>) -> bool {
    match host {
        None => false,
        Some(host) => {
            host.eq_ignore_ascii_case("localhost")
                || bare_host(host)
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
    }
}

pub(super) fn ip_is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_unspecified()
                || v4.is_broadcast())
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            !(v6.is_loopback()
                || v6.is_multicast()
                || v6.is_unspecified()
                || segments[0] & 0xffc0 == 0xfe80
                || segments[0] & 0xfe00 == 0xfc00
                || (segments[0] == 0x2001 && segments[1] == 0x0db8))
        }
    }
}

/// The SSRF guard every URL the daemon fetches on this flow passes:
/// HTTPS, or HTTP only against a literal loopback host when the MCP
/// server itself is loopback (local development). The resolved
/// address must be public unless that same loopback exception holds,
/// so a metadata document cannot bounce the daemon at `169.254.*` or
/// a LAN host. Redirects are never followed (the client is built
/// with `Policy::none()`), so a 3xx is an answer, not a ride.
pub(super) fn validate_fetch_url(raw: &str, server: &Url) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| format!("{raw} is not a valid URL"))?;
    let host = url.host_str().unwrap_or("").to_owned();
    let server_loopback = host_is_loopback_literal(server.host_str());
    match url.scheme() {
        "https" => {}
        "http" if server_loopback && host_is_loopback_literal(Some(&host)) => {}
        _ => {
            return Err(format!(
                "{raw} must use HTTPS (HTTP is only accepted for a loopback authorization server)"
            ));
        }
    }
    if host.is_empty() {
        return Err(format!("{raw} carries no host to fetch"));
    }
    let refusal = format!("{raw} resolves to a non-public address; refusing to fetch it");
    if let Ok(ip) = bare_host(&host).parse::<IpAddr>() {
        if server_loopback && ip.is_loopback() {
            return Ok(url);
        }
        if !ip_is_public(ip) {
            return Err(refusal);
        }
        return Ok(url);
    }
    if host.eq_ignore_ascii_case("localhost") {
        if server_loopback {
            return Ok(url);
        }
        return Err(refusal);
    }
    use std::net::ToSocketAddrs as _;
    let port = url.port_or_known_default().unwrap_or(443);
    let addresses: Vec<IpAddr> = match (bare_host(&host), port).to_socket_addrs() {
        Ok(socket) => socket.map(|address| address.ip()).collect(),
        Err(error) => return Err(format!("{raw} does not resolve: {error}")),
    };
    if addresses.is_empty() {
        return Err(format!("{raw} does not resolve to any address"));
    }
    if addresses
        .iter()
        .any(|ip| !ip_is_public(*ip) && !(server_loopback && ip.is_loopback()))
    {
        return Err(refusal);
    }
    Ok(url)
}

/// The `.well-known` candidates for one metadata name, in spec order:
/// the name inserted before the base path first, the bare origin
/// discovery URL second.
pub(super) fn well_known_candidates(base: &Url, name: &str) -> Vec<String> {
    let origin = base.origin().ascii_serialization();
    let path = base.path();
    let inserted = if path.is_empty() || path == "/" {
        format!("{origin}/.well-known/{name}")
    } else {
        format!("{origin}/.well-known/{name}{path}")
    };
    let bare = format!("{origin}/.well-known/{name}");
    if inserted == bare {
        vec![inserted]
    } else {
        vec![inserted, bare]
    }
}

pub(super) fn fetch_json(
    client: &reqwest::blocking::Client,
    raw: &str,
    server: &Url,
) -> Result<Value, String> {
    let url = validate_fetch_url(raw, server)?;
    let response = client
        .get(url.clone())
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .map_err(|error| format!("GET {url} failed: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("GET {url} answered HTTP {}", status.as_u16()));
    }
    response
        .json::<Value>()
        .map_err(|error| format!("GET {url} did not answer JSON: {error}"))
}

pub(super) fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

pub(super) fn string_array_field(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}
