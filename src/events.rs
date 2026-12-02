//! Typed events and their listeners, with the `events` feature.
//!
//! An event is a plain type implementing [`Event`]. Modules contribute
//! [`ListenerDeclaration`]s; [`EventsTarget`] is the [`ContributionTarget`]
//! that compiles them into [`Events`], so each listener is a contribution
//! the kernel resolves per process and `clamp inspect` lists. The app then
//! calls [`Events::dispatch`].
//!
//! A listener runs on the dispatching thread by default. A queued one
//! (`ListenerDeclaration::queued`, with the `queue` feature) instead
//! turns the event into a payload and dispatches the job of the same name on
//! the `Queue`, whose handler the app registers as
//! usual.
//!
//! Dispatched inside a `Db` transaction (with a `db`
//! feature), the event is delivered once the transaction commits and dropped
//! if it rolls back, through `db::after_commit`.
//!
//! A listener that returns `Err` or panics is logged as an error and does
//! not stop the other listeners, nor reach the dispatcher.
//!
//! ```
//! use std::sync::{Arc, Mutex};
//! use rustclamp::events::{Event, EventsTarget, ListenerDeclaration};
//! use rustclamp_core::{ContributionTarget, ModuleId, Qualifier, QualifierId};
//!
//! struct Listeners;
//! impl Qualifier for Listeners {
//!     const ID: QualifierId = QualifierId::new("app.listeners");
//! }
//!
//! struct UserRegistered {
//!     id: i64,
//! }
//! impl Event for UserRegistered {}
//!
//! let welcomed = Arc::new(Mutex::new(Vec::new()));
//! let seen = welcomed.clone();
//! let welcome = ListenerDeclaration::<Listeners>::new("welcome", move |event: &UserRegistered| {
//!     seen.lock().unwrap().push(event.id);
//!     Ok(())
//! });
//! let events = EventsTarget::new()
//!     .build(&[(ModuleId::new("app.users"), welcome)])
//!     .unwrap();
//! events.dispatch(UserRegistered { id: 7 });
//! assert_eq!(*welcomed.lock().unwrap(), [7]);
//! ```

use std::any::{Any, TypeId, type_name};
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;

use rustclamp_core::{
    Contribution, ContributionId, ContributionTarget, ContributionTargetId, ModuleId, Qualifier,
};

use crate::log::Log;

/// Something that happened, which listeners react to.
pub trait Event: 'static {
    /// What a broadcasting layer should publish for this event, or `None`
    /// (the default) to keep it in-process. Only an [`Events::broadcaster`]
    /// reads it.
    fn broadcast(&self) -> Option<Broadcast> {
        None
    }
}

/// An event to publish beyond this process, as [`Event::broadcast`]
/// describes it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Broadcast {
    /// Where to publish it, such as `users.7`.
    pub channel: String,
    /// What to publish, in the app's format (usually JSON).
    pub payload: String,
}

type Run = Arc<dyn Fn(&dyn Any) -> Result<(), String> + Send + Sync>;
#[cfg(feature = "queue")]
type Payload = Arc<dyn Fn(&dyn Any) -> String + Send + Sync>;
type Sink = Arc<dyn Fn(&Broadcast) -> Result<(), String> + Send + Sync>;

#[derive(Clone)]
enum Action {
    Now(Run),
    #[cfg(feature = "queue")]
    Queued(Payload),
}

/// One listener a module contributes under qualifier `Q`.
pub struct ListenerDeclaration<Q> {
    name: &'static str,
    event: TypeId,
    event_name: &'static str,
    action: Action,
    qualifier: PhantomData<fn() -> Q>,
}

impl<Q> ListenerDeclaration<Q> {
    /// A listener `name` that runs `listen` on the dispatching thread for
    /// each `E`: `Ok` when done, `Err` (or a panic) is logged.
    pub fn new<E: Event>(
        name: &'static str,
        listen: impl Fn(&E) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        Self::with(
            name,
            TypeId::of::<E>(),
            type_name::<E>(),
            Action::Now(Arc::new(move |event| listen(downcast(event)))),
        )
    }

    /// A listener that dispatches the job `name` with `payload(event)` on
    /// the [`Queue`](crate::queue::Queue) given to [`Events::queue`]. The
    /// app registers the job handler under the same name.
    #[cfg(feature = "queue")]
    pub fn queued<E: Event>(
        name: &'static str,
        payload: impl Fn(&E) -> String + Send + Sync + 'static,
    ) -> Self {
        Self::with(
            name,
            TypeId::of::<E>(),
            type_name::<E>(),
            Action::Queued(Arc::new(move |event| payload(downcast(event)))),
        )
    }

    fn with(name: &'static str, event: TypeId, event_name: &'static str, action: Action) -> Self {
        Self {
            name,
            event,
            event_name,
            action,
            qualifier: PhantomData,
        }
    }

    /// The listener name.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The event's type name.
    pub fn event(&self) -> &'static str {
        self.event_name
    }
}

fn downcast<E: Event>(event: &dyn Any) -> &E {
    event
        .downcast_ref()
        .expect("listeners are only called with their own event type")
}

impl<Q> fmt::Debug for ListenerDeclaration<Q> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListenerDeclaration")
            .field("name", &self.name)
            .field("event", &self.event_name)
            .finish_non_exhaustive()
    }
}

impl<Q: Qualifier> Contribution for ListenerDeclaration<Q> {
    const ID: ContributionId = ContributionId::new("rustclamp.events.listener");
}

/// Compiles the listener declarations for qualifier `Q` into [`Events`].
pub struct EventsTarget<Q> {
    qualifier: PhantomData<fn() -> Q>,
}

impl<Q> EventsTarget<Q> {
    /// The target.
    pub const fn new() -> Self {
        Self {
            qualifier: PhantomData,
        }
    }
}

impl<Q> Default for EventsTarget<Q> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Q: Qualifier> ContributionTarget for EventsTarget<Q> {
    type Contribution = ListenerDeclaration<Q>;
    type Runtime = Events;
    type Error = EventsBuildError;

    const ID: ContributionTargetId = ContributionTargetId::new("rustclamp.events.listeners");

    /// Orders the listeners by name and fails on a name two declarations
    /// share. An empty set builds events with no listeners.
    fn build(
        &self,
        contributions: &[(ModuleId, Self::Contribution)],
    ) -> Result<Events, EventsBuildError> {
        let mut sorted = contributions.iter().collect::<Vec<_>>();
        sorted
            .sort_by(|(a_module, a), (b_module, b)| (a.name, *a_module).cmp(&(b.name, *b_module)));
        for pair in sorted.windows(2) {
            if pair[0].1.name == pair[1].1.name {
                return Err(EventsBuildError {
                    target: Self::ID,
                    listener: pair[0].1.name,
                    first_contributor: pair[0].0,
                    second_contributor: pair[1].0,
                });
            }
        }
        let listeners = sorted
            .into_iter()
            .map(|(_, d)| Listener {
                name: d.name,
                event: d.event,
                event_name: d.event_name,
                action: d.action.clone(),
            })
            .collect();
        Ok(Events {
            listeners: Arc::new(listeners),
            #[cfg(feature = "queue")]
            queue: None,
            broadcaster: None,
        })
    }
}

struct Listener {
    name: &'static str,
    event: TypeId,
    event_name: &'static str,
    action: Action,
}

/// The built listeners, which [`dispatch`](Self::dispatch) runs. Clones
/// share them.
#[derive(Clone)]
pub struct Events {
    listeners: Arc<Vec<Listener>>,
    #[cfg(feature = "queue")]
    queue: Option<crate::queue::Queue>,
    broadcaster: Option<Sink>,
}

impl Events {
    /// These events, with queued listeners pushing onto `queue`.
    #[cfg(feature = "queue")]
    pub fn queue(mut self, queue: crate::queue::Queue) -> Self {
        self.queue = Some(queue);
        self
    }

    /// These events, with every event whose [`Event::broadcast`] is `Some`
    /// handed to `sink` after the listeners ran. Isolated like a listener.
    pub fn broadcaster(
        mut self,
        sink: impl Fn(&Broadcast) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.broadcaster = Some(Arc::new(sink));
        self
    }

    /// `(event type, listener name, queued)` for each listener, in name order.
    pub fn listeners(&self) -> impl Iterator<Item = (&'static str, &'static str, bool)> + '_ {
        self.listeners.iter().map(|listener| {
            let queued = !matches!(listener.action, Action::Now(_));
            (listener.event_name, listener.name, queued)
        })
    }

    /// Delivers `event` to its listeners: now, or, inside a database
    /// transaction on this thread, once it commits (never, if it rolls back).
    pub fn dispatch<E: Event>(&self, event: E) {
        #[cfg(feature = "db-core")]
        {
            let events = self.clone();
            crate::db::after_commit(move || events.deliver(&event));
        }
        #[cfg(not(feature = "db-core"))]
        self.deliver(&event);
    }

    fn deliver<E: Event>(&self, event: &E) {
        let id = TypeId::of::<E>();
        for listener in self.listeners.iter().filter(|l| l.event == id) {
            if let Err(problem) = self.run(listener, event) {
                Log::error(format_args!(
                    "events: listener {} for {} failed: {problem}",
                    listener.name, listener.event_name
                ));
            }
        }
        if let Some(sink) = &self.broadcaster {
            let outcome = crate::error::catch_panic(|| match event.broadcast() {
                Some(broadcast) => sink(&broadcast),
                None => Ok(()),
            });
            if let Err(problem) = outcome {
                Log::error(format_args!(
                    "events: broadcasting {} failed: {problem}",
                    type_name::<E>()
                ));
            }
        }
    }

    fn run(&self, listener: &Listener, event: &dyn Any) -> Result<(), String> {
        match &listener.action {
            Action::Now(run) => crate::error::catch_panic(|| run(event)),
            #[cfg(feature = "queue")]
            Action::Queued(payload) => {
                let queue = self
                    .queue
                    .as_ref()
                    .ok_or("queued, but Events has no queue: call .queue(..)")?;
                let mut body = String::new();
                crate::error::catch_panic(|| {
                    body = payload(event);
                    Ok(())
                })?;
                queue
                    .dispatch(listener.name, &body)
                    .map_err(|error| error.to_string())
            }
        }
    }
}

impl fmt::Debug for Events {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.listeners()).finish()
    }
}

/// Two modules declared the same listener name for one target.
#[derive(Debug, Eq, PartialEq)]
pub struct EventsBuildError {
    /// The target that rejected the declarations.
    pub target: ContributionTargetId,
    /// The duplicated listener name.
    pub listener: &'static str,
    /// The first module declaring it, in module order.
    pub first_contributor: ModuleId,
    /// The second module declaring it.
    pub second_contributor: ModuleId,
}

impl fmt::Display for EventsBuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: listener {:?} is declared by both {} and {}",
            self.target.as_str(),
            self.listener,
            self.first_contributor.as_str(),
            self.second_contributor.as_str()
        )
    }
}

impl std::error::Error for EventsBuildError {}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use rustclamp_core::QualifierId;

    use super::*;

    struct Listeners;
    impl Qualifier for Listeners {
        const ID: QualifierId = QualifierId::new("test.listeners");
    }

    #[derive(Debug)]
    struct Registered(i64);
    impl Event for Registered {
        fn broadcast(&self) -> Option<Broadcast> {
            Some(Broadcast {
                channel: format!("users.{}", self.0),
                payload: "registered".into(),
            })
        }
    }

    struct Other;
    impl Event for Other {}

    const USERS: ModuleId = ModuleId::new("test.users");
    type Seen = Arc<Mutex<Vec<String>>>;

    /// A listener that records `"{name}:{id}"`.
    fn recorder(name: &'static str, seen: &Seen) -> ListenerDeclaration<Listeners> {
        let seen = seen.clone();
        ListenerDeclaration::new(name, move |event: &Registered| {
            seen.lock().unwrap().push(format!("{name}:{}", event.0));
            Ok(())
        })
    }

    fn build(listeners: Vec<ListenerDeclaration<Listeners>>) -> Events {
        let contributions = listeners
            .into_iter()
            .map(|l| (USERS, l))
            .collect::<Vec<_>>();
        EventsTarget::new().build(&contributions).unwrap()
    }

    #[test]
    fn sync_listeners_run_now_in_name_order_for_their_event_only() {
        let seen = Seen::default();
        let events = build(vec![recorder("b", &seen), recorder("a", &seen)]);
        events.dispatch(Other);
        assert!(seen.lock().unwrap().is_empty());
        events.dispatch(Registered(7));
        assert_eq!(*seen.lock().unwrap(), ["a:7", "b:7"]);
        let names = events
            .listeners()
            .map(|(_, name, _)| name)
            .collect::<Vec<_>>();
        assert_eq!(names, ["a", "b"]);
    }

    #[test]
    fn a_failing_or_panicking_listener_does_not_stop_the_others() {
        let seen = Seen::default();
        let events = build(vec![
            recorder("a", &seen),
            ListenerDeclaration::new("b", |_: &Registered| Err("nope".into())),
            ListenerDeclaration::new("c", |_: &Registered| panic!("boom")),
            recorder("d", &seen),
        ]);
        events.dispatch(Registered(1));
        assert_eq!(*seen.lock().unwrap(), ["a:1", "d:1"]);
    }

    #[test]
    fn duplicate_names_name_both_contributors() {
        let seen = Seen::default();
        let other = ModuleId::new("test.other");
        let error = EventsTarget::<Listeners>::new()
            .build(&[(USERS, recorder("a", &seen)), (other, recorder("a", &seen))])
            .unwrap_err();
        assert_eq!(error.listener, "a");
        assert_eq!(
            (error.first_contributor, error.second_contributor),
            (other, USERS)
        );
    }

    #[test]
    fn broadcasts_go_to_the_sink_after_the_listeners() {
        let seen = Seen::default();
        let sink = seen.clone();
        let events = build(vec![recorder("a", &seen)]).broadcaster(move |b| {
            sink.lock()
                .unwrap()
                .push(format!("{} {}", b.channel, b.payload));
            Ok(())
        });
        events.dispatch(Registered(3));
        events.dispatch(Other);
        assert_eq!(*seen.lock().unwrap(), ["a:3", "users.3 registered"]);
    }

    #[cfg(feature = "db-core")]
    mod transactions {
        use super::*;
        use crate::config::Config;
        use crate::db::{self, Db};

        fn db() -> Db {
            Db::open(&Config::parse("DB_DATABASE=:memory:"))
        }

        #[test]
        fn inside_a_transaction_listeners_run_after_commit() {
            let (db, seen) = (db(), Seen::default());
            let events = build(vec![recorder("a", &seen)]);
            let result: db::Result<()> = db.transaction(|_| {
                events.dispatch(Registered(1));
                assert!(seen.lock().unwrap().is_empty(), "not before the commit");
                Ok(())
            });
            result.unwrap();
            assert_eq!(*seen.lock().unwrap(), ["a:1"]);
        }

        #[test]
        fn a_rollback_drops_the_event() {
            let (db, seen) = (db(), Seen::default());
            let events = build(vec![recorder("a", &seen)]);
            let result: db::Result<()> = db.transaction(|_| {
                events.dispatch(Registered(1));
                Err(db::Error::new("rolled back"))
            });
            assert!(result.is_err());
            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _: db::Result<()> = db.transaction(|_| {
                    events.dispatch(Registered(2));
                    panic!("boom")
                });
            }));
            assert!(panicked.is_err());
            assert!(seen.lock().unwrap().is_empty());
            events.dispatch(Registered(3));
            assert_eq!(
                *seen.lock().unwrap(),
                ["a:3"],
                "no transaction is left open"
            );
        }

        #[test]
        fn a_nested_transaction_waits_for_the_outer_commit() {
            // A second database: a nested `transaction` on the same SQLite `Db`
            // would wait for the lock its outer one holds.
            let (db, other, seen) = (db(), db(), Seen::default());
            let events = build(vec![recorder("a", &seen)]);
            let result: db::Result<()> = db.transaction(|_| {
                let inner: db::Result<()> = other.transaction(|_| {
                    events.dispatch(Registered(1));
                    Ok(())
                });
                inner?;
                let rolled_back: db::Result<()> = other.transaction(|_| {
                    events.dispatch(Registered(2));
                    Err(db::Error::new("only the inner one"))
                });
                assert!(rolled_back.is_err());
                assert!(seen.lock().unwrap().is_empty());
                Ok(())
            });
            result.unwrap();
            assert_eq!(*seen.lock().unwrap(), ["a:1"]);
        }

        #[test]
        fn listeners_may_use_the_database_after_commit() {
            let db = db();
            db.with(|sql| sql.execute_batch("CREATE TABLE audit (id INTEGER)"))
                .unwrap();
            let writer = db.clone();
            let events = build(vec![ListenerDeclaration::new(
                "audit",
                move |event: &Registered| {
                    writer
                        .table("audit")
                        .insert(&["id"], &[&event.0])
                        .map(drop)
                        .map_err(|error| error.to_string())
                },
            )]);
            let result: db::Result<()> = db.transaction(|_| {
                events.dispatch(Registered(9));
                Ok(())
            });
            result.unwrap();
            assert_eq!(db.table("audit").count().unwrap(), 1);
        }
    }

    #[cfg(feature = "queue")]
    mod queued {
        use std::time::SystemTime;

        use super::*;
        use crate::config::Config;
        use crate::db::{self, Db};
        use crate::queue::{Job, Queue};

        fn record(job: &Job<'_>) -> Result<(), String> {
            job.db
                .with(|sql| {
                    sql.execute_batch("CREATE TABLE IF NOT EXISTS done (payload TEXT)")?;
                    sql.execute("INSERT INTO done VALUES (?1)", db::params![job.payload])
                })
                .map(drop)
                .map_err(|error| error.to_string())
        }

        #[test]
        fn a_queued_listener_dispatches_its_job_after_commit() {
            let config = Config::parse("DB_DATABASE=:memory:");
            let db = Db::open(&config);
            let queue = Queue::new(&config, db.clone(), vec![("welcome", record)]).unwrap();
            let events = build(vec![ListenerDeclaration::queued(
                "welcome",
                |event: &Registered| event.0.to_string(),
            )])
            .queue(queue.clone());
            assert_eq!(
                events.listeners().next(),
                Some((type_name::<Registered>(), "welcome", true))
            );

            let result: db::Result<()> = db.transaction(|_| {
                events.dispatch(Registered(5));
                Ok(())
            });
            result.unwrap();
            let rolled_back: db::Result<()> = db.transaction(|_| {
                events.dispatch(Registered(6));
                Err(db::Error::new("rolled back"))
            });
            assert!(rolled_back.is_err());
            assert_eq!(queue.waiting().unwrap(), 1);
            assert!(queue.work_once(SystemTime::now()).unwrap());
            let payload: String = db
                .with(|c| c.query_row("SELECT payload FROM done", &[], |r| r.get(0)))
                .unwrap();
            assert_eq!(payload, "5");
        }

        #[test]
        fn a_queued_listener_without_a_queue_is_logged_not_fatal() {
            let seen = Seen::default();
            let events = build(vec![
                ListenerDeclaration::queued("welcome", |event: &Registered| event.0.to_string()),
                recorder("z", &seen),
            ]);
            events.dispatch(Registered(1));
            assert_eq!(*seen.lock().unwrap(), ["z:1"]);
        }
    }
}
