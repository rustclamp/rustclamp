//! Authorization: what a logged-in user may do, after [`authenticate`]
//! says who they are.
//!
//! A [`Policy`] per model answers abilities such as `update` for one user
//! and one model; a gate answers a named check not tied to a model, such as
//! `admin`. Both live in one [`Gate`], shared as router state. Every check
//! goes through the before rule ([`allows`]): `blocked` is refused and
//! `super-admin` passes. A model without a policy, or a gate never defined,
//! is denied to everyone, `super-admin` included, and logged as a warning.
//!
//! ```
//! use rustclamp::web::auth::{Gate, Policy, User};
//! use rustclamp::web::{Request, Result, Router, Response};
//!
//! struct Post {
//!     author: i64,
//! }
//!
//! struct PostPolicy;
//!
//! impl Policy<Post> for PostPolicy {
//!     fn update(&self, user: &User, post: &Post) -> bool {
//!         user.id == post.author
//!     }
//! }
//!
//! fn update(request: &Request) -> Result {
//!     let post = Post { author: 1 };
//!     request.authorize("update", &post)?; // 403 unless allowed
//!     Ok(Response::text(200, "saved"))
//! }
//!
//! let routes = Router::new()
//!     .state(
//!         Gate::new()
//!             .policy(PostPolicy)
//!             .define("admin", |user| user.role == "admin"),
//!     )
//!     .post("/posts/1", update);
//! ```
//!
//! [`authenticate`]: super::authenticate

use std::any::{Any, TypeId};
use std::collections::HashMap;

use super::{LOGIN, User, allows};
use crate::log::Log;
use crate::web::{Forbidden, Next, Request, Response, error, redirect};

/// What a user may do with one model `M`. Each ability is denied unless the
/// policy says otherwise; [`ability`](Self::ability) answers the rest by name.
pub trait Policy<M>: Send + Sync + 'static {
    /// `view`: may `user` see `model`?
    fn view(&self, _user: &User, _model: &M) -> bool {
        false
    }

    /// `update`: may `user` change `model`?
    fn update(&self, _user: &User, _model: &M) -> bool {
        false
    }

    /// `delete`: may `user` remove `model`?
    fn delete(&self, _user: &User, _model: &M) -> bool {
        false
    }

    /// Any other ability, by name, such as `publish`.
    fn ability(&self, _ability: &str, _user: &User, _model: &M) -> bool {
        false
    }
}

type Check = Box<dyn Fn(&User) -> bool + Send + Sync>;

/// The app's policies and gates. Share it with `.state(Gate::new()...)` on
/// the outer router; without it every check is denied.
#[derive(Default)]
pub struct Gate {
    /// A `Box<dyn Policy<M>>` per model type.
    policies: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
    gates: HashMap<&'static str, Check>,
}

impl Gate {
    /// No policies and no gates: everything is denied.
    pub fn new() -> Self {
        Self::default()
    }

    /// Answers abilities on `M` with `policy`; one policy per model.
    #[must_use]
    pub fn policy<M: 'static>(mut self, policy: impl Policy<M>) -> Self {
        let policy: Box<dyn Policy<M>> = Box::new(policy);
        self.policies.insert(TypeId::of::<M>(), Box::new(policy));
        self
    }

    /// Defines the gate `name`, such as `admin`, decided by `check`.
    #[must_use]
    pub fn define(
        mut self,
        name: &'static str,
        check: impl Fn(&User) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.gates.insert(name, Box::new(check));
        self
    }

    /// Whether `user` may do `ability` with `model`.
    pub fn allows<M: 'static>(&self, user: &User, ability: &str, model: &M) -> bool {
        let Some(policy) = self
            .policies
            .get(&TypeId::of::<M>())
            .and_then(|policy| policy.downcast_ref::<Box<dyn Policy<M>>>())
        else {
            Log::warning(format_args!(
                "authorization: no policy for {}, so {ability} is denied",
                std::any::type_name::<M>()
            ));
            return false;
        };
        allows(user, |user| match ability {
            "view" => policy.view(user, model),
            "update" => policy.update(user, model),
            "delete" => policy.delete(user, model),
            other => policy.ability(other, user, model),
        })
    }

    /// Whether `user` passes the gate `name`.
    pub fn passes(&self, user: &User, name: &str) -> bool {
        let Some(check) = self.gates.get(name) else {
            Log::warning(format_args!(
                "authorization: no gate {name}, so it is denied"
            ));
            return false;
        };
        allows(user, check)
    }
}

impl Request {
    /// Whether the logged-in user may do `ability` with `model`; guests may not.
    pub fn can<M: 'static>(&self, ability: &str, model: &M) -> bool {
        self.decide(|gate, user| gate.allows(user, ability, model))
    }

    /// [`can`](Self::can) as a result for `?`: a [`Forbidden`] error, which
    /// a handler answers `403` (JSON in [`json_errors`] routes, else the error
    /// page; the router shows it as `404` unless [`reveal_forbidden`]).
    ///
    /// [`json_errors`]: crate::web::Router::json_errors
    /// [`reveal_forbidden`]: crate::web::Router::reveal_forbidden
    ///
    /// # Errors
    ///
    /// [`Forbidden`] for guests and users the policy refuses.
    pub fn authorize<M: 'static>(&self, ability: &str, model: &M) -> Result<(), Forbidden> {
        if self.can(ability, model) {
            Ok(())
        } else {
            Err(Forbidden)
        }
    }

    /// Whether the logged-in user passes the gate `name`; guests do not.
    pub fn can_gate(&self, name: &str) -> bool {
        self.decide(|gate, user| gate.passes(user, name))
    }

    /// [`can_gate`](Self::can_gate) as a result for `?`, like
    /// [`authorize`](Self::authorize).
    ///
    /// # Errors
    ///
    /// [`Forbidden`] for guests and users the gate refuses.
    pub fn authorize_gate(&self, name: &str) -> Result<(), Forbidden> {
        if self.can_gate(name) {
            Ok(())
        } else {
            Err(Forbidden)
        }
    }

    fn decide(&self, check: impl FnOnce(&Gate, &User) -> bool) -> bool {
        let Some(user) = self.user() else {
            return false;
        };
        let Some(gate) = self.state::<Gate>() else {
            Log::warning("authorization: no Gate in the router state, so it is denied");
            return false;
        };
        check(gate, user)
    }
}

/// Guard: the gate `name` ([`Request::can_gate`]). Guests are redirected to
/// `/login`; anyone else refused is answered `403`.
pub fn can(name: &'static str) -> impl Fn(&Request, Next) -> Response + Send + Sync + 'static {
    move |request, next| match request.user() {
        None => redirect(LOGIN),
        Some(_) if request.can_gate(name) => next(request),
        Some(_) => error(403),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::web::Router;
    use crate::web::request::State;

    struct Post {
        author: i64,
    }

    struct Comment;

    struct PostPolicy;

    impl Policy<Post> for PostPolicy {
        fn update(&self, user: &User, post: &Post) -> bool {
            user.id == post.author
        }

        fn ability(&self, ability: &str, user: &User, _: &Post) -> bool {
            ability == "publish" && user.role == "admin"
        }
    }

    fn user(id: i64, role: &str) -> User {
        User {
            id,
            public_id: String::new(),
            name: String::new(),
            email: String::new(),
            role: role.into(),
            verified: true,
        }
    }

    fn gate() -> Gate {
        Gate::new()
            .policy(PostPolicy)
            .define("admin", |user| user.role == "admin")
    }

    #[test]
    fn policies_allow_deny_and_apply_the_before_rule() {
        let gate = gate();
        let post = Post { author: 1 };
        assert!(gate.allows(&user(1, "user"), "update", &post));
        assert!(!gate.allows(&user(2, "user"), "update", &post));
        assert!(!gate.allows(&user(1, "user"), "delete", &post), "default");
        assert!(gate.allows(&user(2, "admin"), "publish", &post));
        assert!(!gate.allows(&user(2, "user"), "publish", &post));
        assert!(gate.allows(&user(9, "super-admin"), "delete", &post));
        assert!(!gate.allows(&user(1, "blocked"), "update", &post));
        assert!(gate.passes(&user(1, "admin"), "admin"));
        assert!(!gate.passes(&user(1, "user"), "admin"));
    }

    #[test]
    fn a_missing_policy_or_gate_is_denied_even_to_super_admin() {
        let gate = gate();
        let root = user(1, "super-admin");
        assert!(!gate.allows(&root, "view", &Comment));
        assert!(!gate.passes(&root, "billing"));
    }

    /// Routes behind a middleware that logs in `who`, if anyone.
    fn routes(who: Option<User>, outer: impl FnOnce(Router) -> Router) -> Router {
        let login = move |request: &Request, next: Next| {
            let mut request = request.clone();
            if let Some(user) = &who {
                let mut values = (*request.state.0).clone();
                values.push(Arc::new(super::super::CurrentUser(user.clone())));
                request.state = State(Arc::new(values));
            }
            next(&request)
        };
        let update = |request: &Request| -> crate::web::Result {
            request.authorize("update", &Post { author: 1 })?;
            Ok(Response::text(200, "saved"))
        };
        outer(Router::new())
            .state(gate())
            .middleware(login)
            .post("/posts/1", update)
            .group(|api| api.json_errors().post("/api/posts/1", update))
            .group(|admin| {
                admin
                    .middleware(can("admin"))
                    .get("/admin", |_| Response::text(200, "admin"))
            })
    }

    #[test]
    fn authorize_answers_403_as_html_or_json() {
        let revealed = |who| routes(who, Router::reveal_forbidden);
        let author = revealed(Some(user(1, "user")));
        assert_eq!(author.handle(&Request::post("/posts/1")).status, 200);
        assert_eq!(author.handle(&Request::post("/api/posts/1")).status, 200);

        for who in [Some(user(2, "user")), None] {
            let other = revealed(who);
            let html = other.handle(&Request::post("/posts/1"));
            assert_eq!(html.status, 403);
            assert!(html.content_type.starts_with("text/html"));
            let api = other.handle(&Request::post("/api/posts/1"));
            assert_eq!(api.status, 403);
            assert_eq!(api.content_type, "application/problem+json");
        }
    }

    #[test]
    fn forbidden_is_hidden_as_404_in_the_same_format() {
        let other = routes(Some(user(2, "user")), |router| router);
        let html = other.handle(&Request::post("/posts/1"));
        assert_eq!(html.status, 404);
        assert!(html.content_type.starts_with("text/html"));
        let api = other.handle(&Request::post("/api/posts/1"));
        assert_eq!(api.status, 404);
        assert_eq!(api.content_type, "application/problem+json");
    }

    #[test]
    fn no_gate_state_denies() {
        let routes = Router::new()
            .middleware(|request: &Request, next: Next| {
                let mut request = request.clone();
                let mut values = (*request.state.0).clone();
                values.push(Arc::new(super::super::CurrentUser(user(1, "super-admin"))));
                request.state = State(Arc::new(values));
                next(&request)
            })
            .reveal_forbidden()
            .get("/", |request: &Request| -> crate::web::Result {
                request.authorize("update", &Post { author: 1 })?;
                Ok(Response::text(200, "ok"))
            });
        assert_eq!(routes.handle(&Request::get("/")).status, 403);
    }

    #[test]
    fn the_gate_middleware_redirects_guests_and_refuses_others() {
        let revealed = |who| routes(who, Router::reveal_forbidden);
        let guest = revealed(None).handle(&Request::get("/admin"));
        assert_eq!(guest.header("location"), Some("/login"));
        assert_eq!(
            revealed(Some(user(1, "user")))
                .handle(&Request::get("/admin"))
                .status,
            403
        );
        assert_eq!(
            revealed(Some(user(1, "admin")))
                .handle(&Request::get("/admin"))
                .body,
            b"admin"
        );
    }
}
