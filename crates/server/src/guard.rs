use crate::api::ApiError;
use axum::extract::{Request, State};
use axum::http::header::{HeaderMap, HeaderName, HOST, ORIGIN};
use axum::http::StatusCode;
use axum::middleware::{from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;

const HTTP_PORT: u16 = 80;
const HTTPS_PORT: u16 = 443;
const SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");

#[derive(Clone, Debug, PartialEq, Eq)]
enum Host {
    Ip(IpAddr),
    Name(String),
}

/// A `HOST[:PORT]` that `anvil serve` answers to besides its own address; without a port, the bound port, 80 and 443.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowedHost {
    host: Host,
    port: Option<u16>,
}

impl AllowedHost {
    fn parse(text: &str) -> Option<Self> {
        let (host, port) = match text.strip_prefix('[') {
            Some(rest) => {
                let (ip, tail) = rest.split_once(']')?;
                let port = (!tail.is_empty()).then(|| tail.strip_prefix(':').unwrap_or_default());
                (Host::Ip(IpAddr::V6(ip.parse().ok()?)), port)
            }
            None => match text.split_once(':') {
                Some((name, port)) => (Host::parse_name(name)?, Some(port)),
                None => (Host::parse_name(text)?, None),
            },
        };
        let port = port.map(str::parse).transpose().ok()?;
        Some(Self { host, port })
    }
}

impl Host {
    fn parse_name(name: &str) -> Option<Self> {
        if let Ok(ip) = name.parse::<Ipv4Addr>() {
            return Some(Self::Ip(ip.into()));
        }
        let valid = |c: char| c.is_ascii_alphanumeric() || "-._".contains(c);
        (!name.is_empty() && name.chars().all(valid)).then(|| Self::Name(name.to_ascii_lowercase()))
    }
}

impl FromStr for AllowedHost {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text).ok_or_else(|| {
            anyhow::anyhow!("expected `HOST` or `HOST:PORT` without a scheme, path or wildcard (IPv6 in brackets)")
        })
    }
}

impl fmt::Display for AllowedHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.host {
            Host::Ip(IpAddr::V6(ip)) => write!(f, "[{ip}]")?,
            Host::Ip(ip) => write!(f, "{ip}")?,
            Host::Name(name) => f.write_str(name)?,
        }
        self.port.map_or(Ok(()), |port| write!(f, ":{port}"))
    }
}

pub(crate) struct Policy(Vec<(Host, u16)>);

impl Policy {
    pub(crate) fn new(bound: SocketAddr, extra: &[AllowedHost]) -> Self {
        let own = [
            Host::Ip(bound.ip()),
            Host::Ip(Ipv4Addr::LOCALHOST.into()),
            Host::Ip(Ipv6Addr::LOCALHOST.into()),
            Host::Name("localhost".into()),
        ];
        let mut allowed: Vec<_> = own.into_iter().map(|host| (host, bound.port())).collect();
        for AllowedHost { host, port } in extra {
            let ports = port.map_or_else(|| vec![bound.port(), HTTP_PORT, HTTPS_PORT], |p| vec![p]);
            allowed.extend(ports.into_iter().map(|p| (host.clone(), p)));
        }
        Self(allowed)
    }

    fn allows(&self, authority: &str, default_ports: &[u16]) -> bool {
        AllowedHost::parse(authority).is_some_and(|asked| {
            self.0.iter().any(|(host, port)| {
                *host == asked.host && asked.port.map_or_else(|| default_ports.contains(port), |p| p == *port)
            })
        })
    }

    fn allows_origin(&self, origin: &str) -> bool {
        let (authority, port) = match origin.strip_prefix("https://") {
            Some(rest) => (rest, HTTPS_PORT),
            None => (origin.strip_prefix("http://").unwrap_or_default(), HTTP_PORT),
        };
        self.allows(authority, &[port])
    }

    fn check(&self, req: &Request) -> Result<(), ApiError> {
        let mut hosts = values(req.headers(), &HOST);
        hosts.extend(req.uri().authority().map(axum::http::uri::Authority::as_str));
        if hosts.is_empty() || !hosts.iter().all(|h| self.allows(h, &[HTTP_PORT, HTTPS_PORT])) {
            return Err(forbidden(
                "Host header is not an address of this server; `anvil serve --allowed-host` adds one",
            ));
        }
        if req.method().is_safe() {
            return Ok(());
        }
        let origins = values(req.headers(), &ORIGIN);
        let own_page = if origins.is_empty() {
            values(req.headers(), &SEC_FETCH_SITE)
                .iter()
                .all(|site| ["same-origin", "none"].contains(site))
        } else {
            origins.iter().all(|origin| self.allows_origin(origin))
        };
        own_page.then_some(()).ok_or_else(|| {
            forbidden("cross-site write refused: Origin is not this server or an `anvil serve --allowed-host`")
        })
    }
}

fn values<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Vec<&'a str> {
    let text = |v: &'a axum::http::HeaderValue| v.to_str().unwrap_or_default();
    headers.get_all(name).iter().map(text).collect()
}

fn forbidden(message: &str) -> ApiError {
    ApiError(StatusCode::FORBIDDEN, message.into())
}

async fn enforce(State(policy): State<Arc<Policy>>, req: Request, next: Next) -> Response {
    if req.uri().path() != "/mcp" {
        if let Err(refused) = policy.check(&req) {
            return refused.into_response();
        }
    }
    next.run(req).await
}

pub(crate) fn attach(router: Router, policy: Policy) -> Router {
    router.layer(from_fn_with_state(Arc::new(policy), enforce))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_82_no_edit_of_an_own_address_is_answered_as_host_or_origin() -> anyhow::Result<()> {
        let extra = ["forge.example".parse()?, "dev.example:5173".parse()?];
        let policy = Policy::new("127.0.0.1:7781".parse()?, &extra);
        let own = [
            "127.0.0.1:7781",
            "localhost:7781",
            "[::1]:7781",
            "forge.example",
            "forge.example:7781",
            "dev.example:5173",
        ];
        let edits = [
            "a",
            "9",
            ".",
            "-",
            "_",
            "@",
            "/",
            "#",
            "?",
            " ",
            "\t",
            "%",
            "a.",
            ".evil.example",
            "evil@",
            "\u{e9}",
        ];
        for name in own {
            assert!(policy.allows(name, &[HTTP_PORT, HTTPS_PORT]), "{name}");
            assert!(policy.allows(&name.to_uppercase(), &[HTTP_PORT, HTTPS_PORT]), "{name}");
            let mut foreign = Vec::new();
            for (at, _) in name.char_indices().chain([(name.len(), ' ')]) {
                let (head, tail) = name.split_at(at);
                foreign.extend(edits.map(|edit| format!("{head}{edit}{tail}")));
                foreign.extend(tail.get(1..).map(|rest| format!("{head}{rest}")));
            }
            for text in foreign {
                assert!(!policy.allows(&text, &[HTTP_PORT, HTTPS_PORT]), "{text:?} as Host");
                for scheme in ["http", "https"] {
                    let origin = format!("{scheme}://{text}");
                    assert!(!policy.allows_origin(&origin), "{origin:?} as Origin");
                }
            }
            for scheme in ["", "null", "ws://", "file://", "HTTP://", "http:/", "//"] {
                let origin = format!("{scheme}{name}");
                assert!(!policy.allows_origin(&origin), "{origin:?} as Origin");
            }
        }
        Ok(())
    }
}
