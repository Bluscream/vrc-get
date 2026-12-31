/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

//! HTTP client for urls we got from others, like the catalog feeds.
//!
//! It connects to public servers with https only, so that nobody can make ALCOM send requests to
//! devices in the network of the user.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::LazyLock;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use url::{Host, Url};

const MAX_REDIRECTS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotPublic {
    BadUrl,
    NotHttps,
    PrivateHost,
}

impl fmt::Display for NotPublic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BadUrl => "the url is invalid",
            Self::NotHttps => "the url is not https",
            Self::PrivateHost => "the server is in a local or private network",
        })
    }
}

impl std::error::Error for NotPublic {}

pub(crate) fn parse_url(url: &str) -> Result<Url, NotPublic> {
    let url = url.parse().map_err(|_| NotPublic::BadUrl)?;
    check_url(&url)?;
    Ok(url)
}

pub(crate) fn client() -> &'static reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        crate::state::http_client_builder()
            .https_only(true)
            .dns_resolver(PublicResolver)
            .redirect(Policy::custom(|attempt| {
                if attempt.previous().len() > MAX_REDIRECTS {
                    return attempt.error("too many redirects");
                }
                match check_url(attempt.url()) {
                    Ok(()) => attempt.follow(),
                    Err(e) => attempt.error(e),
                }
            }))
            .build()
            .expect("building client")
    });
    &CLIENT
}

// Names are checked again by PublicResolver, but addresses in urls are not resolved.
fn check_url(url: &Url) -> Result<(), NotPublic> {
    if url.scheme() != "https" {
        return Err(NotPublic::NotHttps);
    }
    let public = match url.host().ok_or(NotPublic::BadUrl)? {
        Host::Domain(name) => {
            let name = name.trim_end_matches('.');
            name != "localhost" && !name.ends_with(".localhost")
        }
        Host::Ipv4(ip) => is_public_v4(ip),
        Host::Ipv6(ip) => is_public_v6(ip),
    };
    if public {
        Ok(())
    } else {
        Err(NotPublic::PrivateHost)
    }
}

struct PublicResolver;

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addresses = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|address| is_public(address.ip()))
                .collect::<Vec<SocketAddr>>();
            if addresses.is_empty() {
                return Err(NotPublic::PrivateHost.into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

// https://www.iana.org/assignments/iana-ipv4-special-registry
fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || a == 0
        || a == 100 && (64..128).contains(&b) // carrier-grade NAT, also used by VPNs
        || (a, b, c) == (192, 0, 0)
        || a == 198 && (b == 18 || b == 19) // benchmarking
        || a >= 224) // multicast, reserved, and broadcast
}

// https://www.iana.org/assignments/iana-ipv6-special-registry
fn is_public_v6(ip: Ipv6Addr) -> bool {
    match ip.segments() {
        // NAT64, for networks without IPv4
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] => {
            is_public_v4(Ipv4Addr::from((u32::from(high) << 16) | u32::from(low)))
        }
        // protocol assignments including Teredo, documentation, and 6to4
        [0x2001, 0..=0x1ff, ..] | [0x2001, 0xdb8, ..] | [0x2002, ..] => false,
        // Only this range is assigned to public servers.
        [first, ..] => first & 0xe000 == 0x2000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_public_https_urls() {
        for url in [
            "https://vpm.example.com/index.json",
            "https://1.1.1.1/",
            "https://[2606:4700:4700::1111]/",
            "https://[64:ff9b::101:101]/",
        ] {
            assert!(parse_url(url).is_ok(), "{url}");
        }
    }

    #[test]
    fn rejects_other_schemes() {
        for url in [
            "http://vpm.example.com/",
            "file:///etc/passwd",
            "ftp://a.b/",
        ] {
            assert_eq!(parse_url(url), Err(NotPublic::NotHttps), "{url}");
        }
        assert_eq!(parse_url("index.json"), Err(NotPublic::BadUrl));
    }

    #[test]
    fn rejects_local_and_private_hosts() {
        for host in [
            "localhost",
            "LOCALHOST.",
            "a.localhost",
            "127.0.0.1",
            "2130706433", // 127.0.0.1 as a number
            "0x7f.1",
            "0.0.0.0",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.2.11",
            "169.254.169.254",
            "100.100.1.52",
            "224.0.0.1",
            "255.255.255.255",
            "[::]",
            "[::1]",
            "[::ffff:192.168.0.1]",
            "[64:ff9b::c0a8:1]",
            "[fc00::1]",
            "[fd7a:115c:a1e0::1]",
            "[fe80::1]",
            "[ff02::1]",
            "[2002:c0a8:1::]",
        ] {
            let url = format!("https://{host}/index.json");
            assert_eq!(parse_url(&url), Err(NotPublic::PrivateHost), "{url}");
        }
    }

    #[tokio::test]
    async fn rejects_names_resolved_to_private_addresses() {
        let result = PublicResolver.resolve("localhost".parse().unwrap()).await;
        let error = result.err().expect("localhost must be rejected");
        assert_eq!(
            error.downcast_ref::<NotPublic>(),
            Some(&NotPublic::PrivateHost)
        );
    }
}
