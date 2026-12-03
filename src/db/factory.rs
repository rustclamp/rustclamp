//! Model factories (#198): how a valid row of a [`Model`] is built, for
//! seeders and tests, like a Laravel factory.

use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{Db, Error, Model, Param, Result, Value};

/// Counts rows made by every factory, so `definition` can make unique values.
static SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// A row's columns and values, in insert order. [`set`](Self::set) replaces a
/// column that is already there.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Attributes(Vec<(String, Value)>);

impl Attributes {
    /// No columns yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// `column` set to `value`, replacing any earlier value.
    #[must_use]
    pub fn set(mut self, column: &str, value: impl Param) -> Self {
        let value = value.to_value();
        match self.0.iter_mut().find(|(name, _)| name == column) {
            Some((_, old)) => *old = value,
            None => self.0.push((column.to_owned(), value)),
        }
        self
    }

    /// The value of `column`, if set.
    pub fn get(&self, column: &str) -> Option<&Value> {
        self.0
            .iter()
            .find_map(|(name, value)| (name == column).then_some(value))
    }
}

/// How a valid row of a model is built. Implement
/// [`definition`](Self::definition); [`factory`](Self::factory) then makes
/// rows with overrides, states and child rows.
///
/// ```
/// use rustclamp::config::Config;
/// use rustclamp::db::{Attributes, Db, Factory, Model, Schema};
///
/// #[derive(Model)]
/// #[model(table = "users")]
/// struct User { id: i64, email: String, role: String }
///
/// #[derive(Model)]
/// #[model(table = "posts")]
/// struct Post { id: i64, user_id: i64, title: String }
///
/// impl Factory for User {
///     fn definition(n: u64) -> Attributes {
///         Attributes::new()
///             .set("email", format!("user{n}@example.com"))
///             .set("role", "member")
///     }
/// }
///
/// impl Factory for Post {
///     fn definition(n: u64) -> Attributes {
///         // `user_id` comes from `has`, or an override.
///         Attributes::new().set("title", format!("Post {n}"))
///     }
/// }
///
/// /// A state: any `Fn(Attributes) -> Attributes`.
/// fn admin(row: Attributes) -> Attributes {
///     row.set("role", "admin")
/// }
///
/// let db = Db::open(&Config::parse("DB_DATABASE=:memory:"));
/// # for sql in [
/// #     Schema::create("users", |t| { t.id(); t.string("email"); t.string("role"); }),
/// #     Schema::create("posts", |t| { t.id(); t.foreign_id("user_id"); t.string("title"); }),
/// # ] { db.with(|c| c.execute_batch(sql.render(db.dialect()))).unwrap(); }
/// let users = User::factory().count(2).create(&db).unwrap();
/// assert_eq!(users.len(), 2);
///
/// let admin = User::factory()
///     .state(admin)
///     .has(Post::factory().count(3), "user_id")
///     .create_one(&db)
///     .unwrap();
/// assert_eq!(admin.role, "admin");
/// assert_eq!(Post::query(&db).where_eq("user_id", &admin.id).count().unwrap(), 3);
///
/// let named = Post::factory().set("user_id", admin.id).set("title", "Hello").create_one(&db).unwrap();
/// assert_eq!(named.title, "Hello");
/// ```
pub trait Factory: Model + 'static {
    /// The columns of one valid row. `n` counts up across every factory in
    /// the process, for unique values such as `user{n}@example.com`.
    fn definition(n: u64) -> Attributes;

    /// Makes one row; chain [`count`](FactoryBuilder::count),
    /// [`set`](FactoryBuilder::set), [`state`](FactoryBuilder::state) and
    /// [`has`](FactoryBuilder::has), then [`create`](FactoryBuilder::create).
    fn factory() -> FactoryBuilder<Self> {
        FactoryBuilder {
            count: 1,
            states: Vec::new(),
            has: Vec::new(),
            model: PhantomData,
        }
    }
}

type State = Rc<dyn Fn(Attributes) -> Attributes>;
type Child = Rc<dyn Fn(&Db, i64) -> Result<()>>;

/// The rows a [`Factory`] will make; see [`Factory::factory`].
pub struct FactoryBuilder<M> {
    count: usize,
    states: Vec<State>,
    has: Vec<Child>,
    model: PhantomData<fn() -> M>,
}

impl<M> Clone for FactoryBuilder<M> {
    fn clone(&self) -> Self {
        Self {
            count: self.count,
            states: self.states.clone(),
            has: self.has.clone(),
            model: PhantomData,
        }
    }
}

impl<M: Factory> FactoryBuilder<M> {
    /// Makes `count` rows instead of one.
    #[must_use]
    pub fn count(mut self, count: usize) -> Self {
        self.count = count;
        self
    }

    /// Overrides `column` with `value` on every row.
    #[must_use]
    pub fn set(self, column: &str, value: impl Param) -> Self {
        let (column, value) = (column.to_owned(), value.to_value());
        self.state(move |row| row.set(&column, value.clone()))
    }

    /// Applies `state` to every row after the definition, in the order given.
    #[must_use]
    pub fn state(mut self, state: impl Fn(Attributes) -> Attributes + 'static) -> Self {
        self.states.push(Rc::new(state));
        self
    }

    /// After each row is inserted, makes `children` with `foreign_key` set to
    /// its `id`: a has-many relation.
    #[must_use]
    pub fn has<C: Factory>(mut self, children: FactoryBuilder<C>, foreign_key: &str) -> Self {
        let foreign_key = foreign_key.to_owned();
        self.has.push(Rc::new(move |db, id| {
            children.clone().set(&foreign_key, id).create(db).map(drop)
        }));
        self
    }

    /// The attributes of each row, without inserting anything.
    pub fn raw(&self) -> Vec<Attributes> {
        (0..self.count)
            .map(|_| {
                let n = SEQUENCE.fetch_add(1, Ordering::Relaxed);
                self.states
                    .iter()
                    .fold(M::definition(n), |row, state| state(row))
            })
            .collect()
    }

    /// Inserts the rows, then their children, and reads each back as `M`.
    ///
    /// # Errors
    ///
    /// When an insert fails; rows already inserted stay, unless the caller
    /// runs this in a transaction (as [`Db::seed`] does).
    pub fn create(&self, db: &Db) -> Result<Vec<M>> {
        self.raw()
            .into_iter()
            .map(|Attributes(row)| {
                let columns: Vec<&str> = row.iter().map(|(column, _)| column.as_str()).collect();
                let values: Vec<&dyn Param> = row.iter().map(|(_, value)| value as _).collect();
                let id = db.table(M::TABLE).insert(&columns, &values)?;
                for child in &self.has {
                    child(db, id)?;
                }
                M::find(db, id)?.ok_or_else(|| Error::new(format!("{} {id} vanished", M::TABLE)))
            })
            .collect()
    }

    /// [`create`](Self::create) for one row.
    ///
    /// # Errors
    ///
    /// As `create`.
    pub fn create_one(self, db: &Db) -> Result<M> {
        let mut rows = self.count(1).create(db)?;
        Ok(rows.remove(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Schema;
    use crate::db::testing::each_engine;

    struct User {
        id: i64,
        email: String,
        admin: bool,
    }

    impl Model for User {
        const TABLE: &'static str = "users";
        fn from_row(row: &crate::db::Row) -> Result<Self> {
            Ok(Self {
                id: row.get("id")?,
                email: row.get("email")?,
                admin: row.get("admin")?,
            })
        }
    }

    impl Factory for User {
        fn definition(n: u64) -> Attributes {
            Attributes::new()
                .set("email", format!("user{n}@example.com"))
                .set("admin", false)
        }
    }

    struct Post {
        user_id: i64,
    }

    impl Model for Post {
        const TABLE: &'static str = "posts";
        fn from_row(row: &crate::db::Row) -> Result<Self> {
            Ok(Self {
                user_id: row.get("user_id")?,
            })
        }
    }

    impl Factory for Post {
        fn definition(n: u64) -> Attributes {
            Attributes::new().set("title", format!("Post {n}"))
        }
    }

    fn admin(row: Attributes) -> Attributes {
        row.set("admin", true)
    }

    fn tables(db: &Db) {
        for sql in [
            Schema::create("users", |table| {
                table.id();
                table.string("email").unique();
                table.boolean("admin");
            }),
            Schema::create("posts", |table| {
                table.id();
                table.foreign_id("user_id").references("users");
                table.string("title");
            }),
        ] {
            db.with(|connection| connection.execute_batch(sql.render(db.dialect())))
                .unwrap();
        }
    }

    #[test]
    fn set_replaces_and_states_apply_in_order() {
        let row = Attributes::new().set("a", 1).set("b", "x").set("a", 2);
        assert_eq!(row.get("a"), Some(&Value::Integer(2)));
        assert_eq!(row, Attributes::new().set("a", 2).set("b", "x"));
        let rows = User::factory()
            .count(2)
            .state(admin)
            .set("admin", false)
            .raw();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get("admin"), Some(&Value::Bool(false)), "last wins");
        assert_ne!(rows[0].get("email"), rows[1].get("email"), "unique per row");
    }

    #[test]
    fn creates_rows_with_states_and_children_on_each_engine() {
        each_engine(|db| {
            tables(db);
            let users = User::factory().count(3).create(db).unwrap();
            assert_eq!(users.len(), 3);
            assert!(users.iter().all(|user| !user.admin));
            let boss = User::factory()
                .state(admin)
                .set("email", "boss@example.com")
                .has(Post::factory().count(2), "user_id")
                .create_one(db)
                .unwrap();
            assert!(boss.admin);
            assert_eq!(boss.email, "boss@example.com");
            let posts = Post::query(db)
                .where_eq("user_id", &boss.id)
                .get(Post::from_row)
                .unwrap();
            assert_eq!(posts.len(), 2);
            assert!(posts.iter().all(|post| post.user_id == boss.id));
            let error = User::factory().set("email", "boss@example.com").create(db);
            assert!(error.is_err(), "a failed insert is an error");
        });
    }
}
