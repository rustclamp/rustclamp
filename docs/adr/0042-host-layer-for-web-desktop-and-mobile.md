# ADR 0042: A host layer for web, desktop and mobile

Status: Proposed, 2026-12-17.

## Context

RustClamp describes itself as the application composition layer for Rust. In
practice, much of the recent work went into a Laravel-shaped web stack in the
facade (`rustclamp::web`, ADR 0041): routing, views, sessions, auth, queue and
mail.

On 2026-12-01 the Laravel team released Laravel Rust (beta, MIT,
`laravel/rust-framework`). It is a full Laravel-style web framework on Axum and
Tokio: routing, validation, models, migrations, queues, workflows, broadcasting
and Inertia, with a large existing community behind it. It targets server web
apps only. It has no desktop, mobile or WebAssembly target.

Competing with it feature for feature is not useful. What neither it nor the
other Rust web stacks do is take an app that already works on the web and run
it, unchanged, as an installed desktop or mobile app: with its configuration,
its data on the device, its database migrations and its background workers
managed for it.

A spike (2026-12-17) checked whether that works with Laravel Rust's skeleton
app, without changing Laravel Rust:

- `Application::configure()...create()`, then `boot()` and `into_router()`,
  gives a plain `axum::Router`. A host can serve it itself.
- `replace_env(Env::from_iter(..))` hands the app its whole configuration, so
  it needs neither a `.env` file nor a particular working directory.
  `APP_BASE_PATH` points it at its views and assets.
- In a Tauri 2 window, a custom `app://` protocol passes each request to the
  router with `tower::ServiceExt::oneshot`. No TCP port is opened.
- The same binary starts itself as child processes for `migrate` (before
  boot) and `queue:work` (alongside the window). A database-backed route, a
  CSRF-protected POST and a queued job handled by the worker process all
  worked.

The spike also found the problems a host has to solve:

1. **Cookies on custom schemes.** WebKitGTK stores no cookies for `app://`, so
   sessions and CSRF failed (403). The host has to keep the cookie jar and
   mark requests from its own window as same-origin.
2. **Orphaned workers.** If the parent process is killed, the worker keeps
   running. Closing the window normally is not enough to rely on.
3. **No worker API.** Laravel Rust runs its queue worker only as a console
   command, so a host runs it as a child process. That also isolates a
   crashing job from the window.
4. **Assets and paths.** Views and built assets have to ship with the app and
   be found through the base path, not the working directory.

## Decision

**RustClamp's lead role is the host layer.** It composes an app with the
processes it needs and runs it on the web, on the desktop and on mobile. It
does not try to be another full web framework.

- **The hosted app is a router plus commands.** A hostable app gives the host
  an `axum::Router` (after boot), a way to receive its configuration, and the
  console commands the host may run as processes (migrations, workers,
  scheduler). Laravel Rust is the first target. `rustclamp-http` apps already
  produce an `axum::Router` and fit the same contract.
- **The desktop and mobile shell is Tauri 2.** One Rust core, the app's
  existing web frontend, and desktop plus iOS and Android targets. Requests go
  through a custom protocol, never a local TCP port.
- **The host owns what the app cannot know about the device:**
  - configuration, passed in as an environment map;
  - a per-install data directory, database file and application key;
  - the cookie jar and same-origin marking for its own window;
  - process supervision: migrations before boot, workers and scheduler as
    children that stop with the host (process group or parent-death signal on
    Linux, job objects on Windows), and are restarted when they crash;
  - shipping views and assets with the bundle.
- **Framework adapters are thin and separate.** Code that knows Laravel Rust
  lives in its own adapter crate. The host core depends on Axum, Tower and
  Tauri, not on any one framework, so a Laravel Rust beta API change touches
  only the adapter.
- **`rustclamp::web` stops growing.** It stays maintained and keeps working
  (ADR 0041 still applies), but new Laravel-parity features are not added.
  Open parity work, such as queue, mail and auth on Postgres
  (rustclamp/rustclamp#191), is lower priority than the host layer.

## Consequences

- RustClamp is positioned beside Laravel Rust, not against it. A Laravel Rust
  app gains desktop and mobile targets through RustClamp, and RustClamp gains
  that framework's users as its audience.
- The README and the website lead with the host layer and "one app on web,
  desktop and mobile", not with the Laravel-shaped web stack.
- The adapter follows a framework that is still in beta and will change. Its
  surface is kept to `create`, `boot`, `into_router`, `replace_env` and
  console commands, so that churn stays small.
- `rustclamp::web` is a std-only thread-pool server with no `axum::Router`, so
  it cannot be hosted through this contract without its own request entry
  point.

## Deferred

These wait for the first real use: mobile builds (Android, then iOS); Windows
and macOS, where the custom protocol URL is `http://app.localhost`; packaged
bundles (`tauri build`, AppImage, deb, MSI, dmg); durable workflows and a
journal in the host (rustclamp/rustclamp#193); hosting `rustclamp::web` apps.
