//! A client for tests that browses a [`Router`] like a visitor, without a
//! server: it keeps the cookies it is given and sends the CSRF token of the
//! last page with every form, as Laravel's `$this->get()`/`$this->post()` do.
//!
//! ```
//! use rustclamp::web::testing::Client;
//! use rustclamp::web::{Request, Response, Router};
//!
//! let app = Router::new().get("/", |_| Response::text(200, "hello"));
//! let client = Client::new(&app);
//! let page = client.get("/");
//! assert_eq!(page.status, 200);
//! assert!(page.see("hello"));
//! ```
//!
//! Testing an app built with `App`:
//!
//! - `App::test` gives the router on a fresh in-memory
//!   database; [`Response::assert_status`] checks a response.
//! - `Client::acting_as` (with `auth`) logs a visitor in as a user,
//!   without the login form.
//! - Fakes take the place of the app's services, since a second
//!   [`Router::state`] of a type replaces the first:
//!   `routes.state(Arc::new(Mailer::fake(settings)))` with `mail`
//!   (`assert_sent`, `assert_nothing_sent`), `routes.state(Queue::fake())`
//!   with `queue` (`assert_pushed`, `assert_nothing_pushed`) and
//!   `routes.state(Storage::fake())` (a temporary folder). Keep a clone to
//!   assert on; the blog example's tests show all of it.

use std::borrow::Cow;
use std::sync::Mutex;

use super::request::encode;
use super::session::CSRF_FIELD;
use super::{Request, Response, Router};

/// A visitor with a cookie jar and the CSRF token of the last page it saw.
pub struct Client<'a> {
    routes: &'a Router,
    peer: std::net::IpAddr,
    headers: Vec<(String, String)>,
    cookies: Mutex<Vec<(String, String)>>,
    token: Mutex<Option<String>>,
    #[cfg(feature = "auth")]
    user: Option<super::auth::User>,
}

impl<'a> Client<'a> {
    /// A new visitor to `routes`, connecting from `127.0.0.1`.
    pub fn new(routes: &'a Router) -> Self {
        Self {
            routes,
            peer: [127, 0, 0, 1].into(),
            headers: Vec::new(),
            cookies: Mutex::default(),
            token: Mutex::default(),
            #[cfg(feature = "auth")]
            user: None,
        }
    }

    /// The same visitor connecting from `peer`, for per-client rate limits.
    ///
    /// # Panics
    ///
    /// When `peer` is not an IP address.
    #[must_use]
    pub fn from(mut self, peer: &str) -> Self {
        self.peer = peer.parse().expect("an IP address");
        self
    }

    /// The same visitor sending header `name` with every request, such as the
    /// `X-Forwarded-For` a proxy adds.
    #[must_use]
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// The same visitor logged in as `user`, like Laravel's `actingAs`: every
    /// request carries it as [`Request::user`], with no login and no session.
    /// [`auth::authenticate`](super::auth::authenticate) leaves it be, so the
    /// route's guards see it, even after a login through the form.
    #[cfg(feature = "auth")]
    #[must_use]
    pub fn acting_as(mut self, user: super::auth::User) -> Self {
        self.user = Some(user);
        self
    }

    /// `GET path`.
    pub fn get(&self, path: &str) -> Response {
        self.send(Request::get(path))
    }

    /// `POST path` with `fields` as a form, plus the CSRF token of the last
    /// page, as a browser submitting that page's form would.
    pub fn post(&self, path: &str, fields: &[(&str, &str)]) -> Response {
        let token = self.token.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut all: Vec<(&str, &str)> = fields.to_vec();
        if let Some(token) = &token {
            all.push((CSRF_FIELD, token));
        }
        self.post_raw(path, &all)
    }

    /// `POST path` with exactly `fields`: no CSRF token is added.
    pub fn post_raw(&self, path: &str, fields: &[(&str, &str)]) -> Response {
        let body = fields
            .iter()
            .map(|(name, value)| format!("{}={}", encode(name), encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        self.send(Request::post(path).with_body(body))
    }

    /// The value of cookie `name`, as last set by the app.
    pub fn cookie(&self, name: &str) -> Option<String> {
        let jar = self.cookies.lock().unwrap_or_else(|e| e.into_inner());
        jar.iter()
            .find(|(kept, _)| kept == name)
            .map(|(_, value)| value.clone())
    }

    fn send(&self, request: Request) -> Response {
        let jar = self
            .cookies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut request = request.with_peer(self.peer);
        #[cfg(feature = "auth")]
        if let Some(user) = &self.user {
            let current = super::auth::CurrentUser(user.clone());
            request.state =
                super::request::State(std::sync::Arc::new(vec![std::sync::Arc::new(current)]));
        }
        for (name, value) in &self.headers {
            request = request.with_header(name, value);
        }
        if !jar.is_empty() {
            let header = jar
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("; ");
            request = request.with_header("Cookie", &header);
        }
        let response = self.routes.handle(&request);
        self.remember(&response);
        response
    }

    /// Keeps the response's cookies and the CSRF token of its form.
    fn remember(&self, response: &Response) {
        let mut jar = self.cookies.lock().unwrap_or_else(|e| e.into_inner());
        for (name, value) in &response.headers {
            if !name.eq_ignore_ascii_case("set-cookie") {
                continue;
            }
            let pair = value.split(';').next().unwrap_or_default();
            if let Some((cookie, value)) = pair.split_once('=') {
                jar.retain(|(kept, _)| kept != cookie.trim());
                jar.push((cookie.trim().to_owned(), value.trim().to_owned()));
            }
        }
        let marker = format!(r#"name="{CSRF_FIELD}" value=""#);
        let page = response.body_text();
        if let Some(start) = page.find(&marker) {
            let rest = &page[start + marker.len()..];
            let token = rest.split('"').next().unwrap_or_default().to_owned();
            *self.token.lock().unwrap_or_else(|e| e.into_inner()) = Some(token);
        }
    }
}

impl Response {
    /// The body as text; invalid UTF-8 is replaced.
    pub fn body_text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }

    /// Whether the body contains `text`, like Laravel's `assertSee` (the
    /// text as written, so escaped HTML is matched as escaped).
    pub fn see(&self, text: &str) -> bool {
        self.body_text().contains(text)
    }

    /// Panics unless the status is `status`, showing the body; returns the
    /// response for more checks: `client.get("/").assert_status(200).see("hi")`.
    ///
    /// # Panics
    ///
    /// When the status differs.
    #[track_caller]
    pub fn assert_status(&self, status: u16) -> &Self {
        assert_eq!(
            self.status,
            status,
            "expected status {status}, got {}: {}",
            self.status,
            self.body_text()
        );
        self
    }

    /// Where a redirect points, the `Location` header.
    pub fn location(&self) -> Option<&str> {
        self.header("location")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{Sessions, csrf, redirect};
    use std::time::Duration;

    #[test]
    fn keeps_the_session_and_sends_the_csrf_token() {
        let app = Router::new().group(|web| {
            web.middleware(Sessions::new(Duration::from_secs(60)).middleware())
                .middleware(csrf())
                .get("/form", |request| {
                    let field = request.session().unwrap().csrf_field();
                    Response::new(200, "text/html", format!("<form>{field}</form>"))
                })
                .post("/form", |_| redirect("/done"))
        });
        let client = Client::new(&app);
        assert_eq!(client.post_raw("/form", &[("a", "1")]).status, 419);
        client.get("/form");
        let sent = client.post("/form", &[("a", "1 & 2")]);
        assert_eq!((sent.status, sent.location()), (302, Some("/done")));
        assert_eq!(
            client.post_raw("/form", &[]).status,
            419,
            "no token, refused"
        );
    }

    #[test]
    fn a_later_state_of_a_type_replaces_the_first() {
        let app = Router::new()
            .state(1_u8)
            .get("/", |request| {
                Response::text(200, &request.state::<u8>().unwrap().to_string())
            })
            .state(2_u8);
        assert!(Client::new(&app).get("/").assert_status(200).see("2"));
    }

    #[test]
    #[should_panic(expected = "expected status 200, got 404")]
    fn assert_status_shows_the_status() {
        Client::new(&Router::new())
            .get("/nowhere")
            .assert_status(200);
    }

    #[cfg(feature = "auth")]
    #[test]
    fn acting_as_passes_the_auth_guard() {
        use crate::web::auth::{self, User};
        let app = Router::new().group(|admin| {
            admin.middleware(auth::required).get("/me", |request| {
                Response::text(200, &request.user().unwrap().name)
            })
        });
        assert_eq!(Client::new(&app).get("/me").location(), Some("/login"));
        let ada = User {
            id: 1,
            public_id: "u-1".into(),
            name: "Ada".into(),
            email: "ada@example.com".into(),
            role: "admin".into(),
            verified: true,
        };
        let page = Client::new(&app).acting_as(ada).get("/me");
        assert!(page.assert_status(200).see("Ada"));
    }

    #[cfg(all(feature = "mail", feature = "queue"))]
    #[test]
    fn handlers_use_the_fakes_shared_in_place_of_the_app_ones() {
        use crate::config::Config;
        use crate::mail::{Mailer, Message, Settings};
        use crate::queue::Queue;
        use crate::storage::Storage;
        use std::sync::Arc;

        let config = Config::parse("DB_DATABASE=:memory:\nMAIL_ADMIN_ADDRESS=owner@example.com");
        let (mail, queue, storage) = (
            Arc::new(Mailer::fake(Settings::from_config(&config))),
            Queue::fake(),
            Storage::fake(),
        );
        let app = Router::new()
            .state(crate::db::Db::open(&config))
            .state(Storage::fake())
            .post("/upload", |request| {
                request.storage().put("in/a.txt", "a").unwrap();
                request.queue().dispatch("scan", "in/a.txt").unwrap();
                let owner = request.mailer().admin().unwrap();
                let message = Message::new(owner, "Uploaded", "in/a.txt");
                request.mailer().send(request.db(), message).unwrap();
                Response::text(201, "ok")
            })
            .state(mail.clone())
            .state(queue.clone())
            .state(storage.clone());
        mail.assert_nothing_sent();
        queue.assert_nothing_pushed();

        Client::new(&app)
            .post_raw("/upload", &[])
            .assert_status(201);
        mail.assert_sent(|message| {
            message.subject() == "Uploaded" && message.to().address() == "owner@example.com"
        });
        queue.assert_pushed("scan", |payload| payload == "in/a.txt");
        assert!(storage.exists("in/a.txt"));

        let root = storage.root.parent().unwrap().to_owned();
        drop((app, storage));
        assert!(!root.exists(), "the last clone removes the folder");
    }
}
