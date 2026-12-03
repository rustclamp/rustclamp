//! Signed URLs, like Laravel's `URL::signedRoute`: links nobody can change,
//! optionally valid only until a time, for email verification, unsubscribe
//! or private downloads. Enabled by `web` with `crypto`.
//!
//! The signature is an HMAC-SHA-256 under the app's [`Key`] (`APP_KEY`; a
//! missing one stops the app at startup, see [`Key::from_config`]) over the
//! path and the query, with its parameters decoded, sorted and re-encoded.
//! So the order of parameters does not matter, but changing, adding or
//! removing one, or using the signature on another path, does. The host is
//! not signed: prefix `APP_URL` when the link leaves the app, such as in mail.
//!
//! ```
//! use std::time::{Duration, SystemTime};
//! use rustclamp::crypto::Key;
//! use rustclamp::web::{Request, Response, Router, signed};
//!
//! let key = Key::generate();
//! let app = Router::new().reveal_forbidden().group(|group| {
//!     group
//!         .middleware(signed::middleware(key.clone()))
//!         .get("/unsubscribe", |_| Response::text(200, "bye"))
//! });
//!
//! let expires = SystemTime::now() + Duration::from_secs(3600);
//! let link = signed::url(&key, "/unsubscribe", &[("user", "7")], Some(expires));
//! assert_eq!(app.handle(&Request::get(&link)).status, 200);
//! let changed = link.replace("user=7", "user=8");
//! assert_eq!(app.handle(&Request::get(&changed)).status, 403);
//! ```

use std::time::{SystemTime, UNIX_EPOCH};

use super::request::{decode, encode};
use super::{Next, Request, Response, error};
use crate::crypto::{Key, hmac_sha256, hmac_verify};

/// The query parameter holding the signature.
const SIGNATURE: &str = "signature";
/// The query parameter holding the expiry, in Unix seconds.
const EXPIRES: &str = "expires";

/// Why [`check`] refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    /// No signature, more than one, or one that does not match: `403`.
    Invalid,
    /// Signed, but past its expiry: `410`.
    Expired,
}

/// `path` with `params` and, when given, `expires`, plus a `signature`
/// parameter, such as `/download?file=a.pdf&expires=…&signature=…`. `path`
/// is used as given, so it should already be URL-safe; parameters are
/// percent-encoded here.
pub fn url(key: &Key, path: &str, params: &[(&str, &str)], expires: Option<SystemTime>) -> String {
    let mut pairs: Vec<(String, String)> = params
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    if let Some(expires) = expires {
        let seconds = expires
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        pairs.push((EXPIRES.to_owned(), seconds.to_string()));
    }
    let query = canonical(&mut pairs);
    let signature = hmac_sha256(key.bytes(), signed_data(path, &query).as_bytes());
    let separator = if query.is_empty() { "" } else { "&" };
    format!("{path}?{query}{separator}{SIGNATURE}={signature}")
}

/// Whether `request`'s path and query carry a valid signature under `key`
/// and have not expired. The signature is compared in constant time and is
/// checked before the expiry, so a forged link never learns it has expired.
///
/// # Errors
///
/// [`Rejected::Invalid`] or [`Rejected::Expired`].
pub fn check(key: &Key, request: &Request) -> Result<(), Rejected> {
    let mut pairs: Vec<(String, String)> = request
        .query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(name), decode(value))
        })
        .collect();
    let mut signatures = pairs.iter().filter(|(name, _)| name == SIGNATURE);
    let (Some((_, signature)), None) = (signatures.next(), signatures.next()) else {
        return Err(Rejected::Invalid);
    };
    let signature = signature.clone();
    pairs.retain(|(name, _)| name != SIGNATURE);
    let expires: Vec<&str> = pairs
        .iter()
        .filter(|(name, _)| name == EXPIRES)
        .map(|(_, value)| value.as_str())
        .collect();
    let expires = match expires[..] {
        [] => None,
        [one] => Some(one.parse::<u64>().map_err(|_| Rejected::Invalid)?),
        _ => return Err(Rejected::Invalid),
    };
    let query = canonical(&mut pairs);
    if !hmac_verify(
        key.bytes(),
        signed_data(&request.path, &query).as_bytes(),
        &signature,
    ) {
        return Err(Rejected::Invalid);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    match expires {
        Some(expires) if expires <= now => Err(Rejected::Expired),
        _ => Ok(()),
    }
}

/// Route middleware answering `403` to a request without a valid signature
/// and `410` to an expired one; see [`check`]. Unless the router has
/// [`reveal_forbidden`](super::Router::reveal_forbidden), the router answers
/// that `403` as its `404` page, as it does every `403`.
pub fn middleware(key: Key) -> impl Fn(&Request, Next) -> Response + Send + Sync + 'static {
    move |request, next| match check(&key, request) {
        Ok(()) => next(request),
        Err(Rejected::Invalid) => error(403),
        Err(Rejected::Expired) => error(410),
    }
}

/// The query as signed: pairs sorted, each part percent-encoded, so `&` and
/// `=` inside a value cannot pose as separators.
fn canonical(pairs: &mut [(String, String)]) -> String {
    pairs.sort();
    pairs
        .iter()
        .map(|(name, value)| format!("{}={}", encode(name), encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// What the HMAC covers, prefixed so it cannot match any other use of the key.
fn signed_data(path: &str, query: &str) -> String {
    format!("rustclamp.signed-url|{path}?{query}")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::web::Router;

    fn key() -> Key {
        Key::parse("base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap()
    }

    fn checked(link: &str) -> Result<(), Rejected> {
        check(&key(), &Request::get(link))
    }

    fn later() -> Option<SystemTime> {
        Some(SystemTime::now() + Duration::from_secs(60))
    }

    #[test]
    fn a_signed_url_checks_and_survives_reordering() {
        let link = url(&key(), "/files", &[("b", "2"), ("a", "x&y=z")], later());
        assert_eq!(checked(&link), Ok(()));
        let (path, query) = link.split_once('?').unwrap();
        let mut parts: Vec<&str> = query.split('&').collect();
        parts.reverse();
        assert_eq!(checked(&format!("{path}?{}", parts.join("&"))), Ok(()));
        assert_eq!(checked(&url(&key(), "/plain", &[], None)), Ok(()));
    }

    #[test]
    fn tampering_is_refused() {
        let link = url(&key(), "/files", &[("file", "a.pdf")], later());
        for forged in [
            link.replace("a.pdf", "b.pdf"),
            format!("{link}&admin=1"),
            link.replacen("file=a.pdf&", "", 1),
            link.replace("/files", "/other"),
            link.replace("signature=", "signature=0"),
            format!("{link}&signature=00"),
            link.split("&signature").next().unwrap().to_owned(),
            // `&` smuggled inside a value must not split it into two params.
            link.replace("file=a.pdf", "file=a.pdf%26admin%3D1"),
        ] {
            assert_eq!(checked(&forged), Err(Rejected::Invalid), "{forged}");
        }
        let other = Key::generate();
        assert_eq!(check(&other, &Request::get(&link)), Err(Rejected::Invalid));
    }

    #[test]
    fn expiry_is_signed_and_enforced() {
        let past = SystemTime::now() - Duration::from_secs(1);
        let link = url(&key(), "/files", &[], Some(past));
        assert_eq!(checked(&link), Err(Rejected::Expired));
        // Pushing the expiry forward breaks the signature.
        let expires = link
            .split("expires=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap();
        let pushed = link.replace(expires, "99999999999");
        assert_eq!(checked(&pushed), Err(Rejected::Invalid));
        // So does dropping it, or adding a second one.
        let fresh = url(&key(), "/files", &[], later());
        let dropped = fresh.split("expires=").next().unwrap().to_owned() + "signature=x";
        assert_eq!(checked(&dropped), Err(Rejected::Invalid));
        assert_eq!(
            checked(&format!("{fresh}&expires=99999999999")),
            Err(Rejected::Invalid)
        );
    }

    #[test]
    fn the_middleware_answers_403_and_410() {
        let app = Router::new().reveal_forbidden().group(|group| {
            group
                .middleware(middleware(key()))
                .get("/files", |_| Response::text(200, "ok"))
        });
        let status = |link: &str| app.handle(&Request::get(link)).status;
        assert_eq!(status(&url(&key(), "/files", &[], later())), 200);
        assert_eq!(status("/files"), 403);
        let past = SystemTime::now() - Duration::from_secs(1);
        assert_eq!(status(&url(&key(), "/files", &[], Some(past))), 410);
    }
}
