//! Listeners built through a frozen process projection, as `clamp inspect` sees them.
#![cfg(feature = "events")]

use std::sync::{Arc, Mutex};

use rustclamp::events::{Event, Events, EventsTarget, ListenerDeclaration};
use rustclamp_core::{
    ApplicationId, Contribution, ContributionTarget, ExecutionId, ModuleId, ProcessId, Qualifier,
    QualifierId,
};
use rustclamp_kernel::{ApplicationBlueprint, FrozenProcess};

const APP: ApplicationId = ApplicationId::new("test.shop");
const WEB: ProcessId = ProcessId::new("test.shop.web");
const WORKER: ProcessId = ProcessId::new("test.shop.worker");
const WEB_ROOT: ModuleId = ModuleId::new("test.shop.web-root");
const WORKER_ROOT: ModuleId = ModuleId::new("test.shop.worker-root");
const USERS: ModuleId = ModuleId::new("test.shop.users");

struct Listeners;

impl Qualifier for Listeners {
    const ID: QualifierId = QualifierId::new("test.shop.listeners");
}

struct UserRegistered(i64);
impl Event for UserRegistered {}

type Target = EventsTarget<Listeners>;
type Seen = Arc<Mutex<Vec<i64>>>;

/// The web root consumes the listeners; the worker root does not.
fn process(process: ProcessId) -> FrozenProcess {
    let listener = <ListenerDeclaration<Listeners> as Contribution>::ID;
    let mut app = ApplicationBlueprint::new(APP);
    app.add_root(WEB, ExecutionId::new("test.shop.web"), WEB_ROOT)
        .add_root(WORKER, ExecutionId::new("test.shop.worker"), WORKER_ROOT)
        .add_module(USERS)
        .consume_target(WEB_ROOT, Target::ID, Listeners::ID)
        .add_contribution(USERS, Target::ID, Listeners::ID, listener);
    app.freeze(process).unwrap()
}

fn events(process: &FrozenProcess, seen: &Seen) -> Events {
    let seen = seen.clone();
    let welcome = ListenerDeclaration::new("welcome", move |event: &UserRegistered| {
        seen.lock().unwrap().push(event.0);
        Ok(())
    });
    process
        .compose::<Target, Listeners>(&Target::new(), vec![(USERS, welcome)])
        .unwrap()
}

#[test]
fn listeners_are_contributions_the_projection_lists_and_selects() {
    let web = process(WEB);
    let listed = web.inspection().contributions();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].contributor(), USERS);
    assert_eq!(listed[0].target(), Target::ID);
    assert_eq!(
        listed[0].contribution().as_str(),
        "rustclamp.events.listener"
    );

    let seen = Seen::default();
    events(&web, &seen).dispatch(UserRegistered(7));
    assert_eq!(*seen.lock().unwrap(), [7]);

    let worker = events(&process(WORKER), &seen);
    assert_eq!(worker.listeners().count(), 0);
}
