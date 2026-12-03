//! Files on named disks, like Laravel's `Storage`.
//!
//! Enabled by the `storage` feature (the `web` feature includes it). A disk
//! is a folder; paths on it are relative and can never leave it. An app
//! lists its disks in `app/config/filesystems.rs`: `local`
//! (`storage/app/private`) for the app's own files and `public`
//! (`storage/app/public`), served at `/storage` through the `public/storage`
//! link that [`Storage::link`] makes.
//!
//! ```
//! use std::collections::HashMap;
//! use rustclamp::storage::{Disk, Settings, Storage};
//!
//! let root = std::env::temp_dir().join("rustclamp-storage-doc");
//! let storage = Storage::new(Settings {
//!     default: "local".into(),
//!     disks: HashMap::from([("local".into(), Disk::new(&root))]),
//!     links: Vec::new(),
//! });
//! storage.put("notes/hello.txt", "Hello").unwrap();
//! assert_eq!(storage.get("notes/hello.txt").unwrap(), b"Hello");
//! assert!(storage.put("../escape.txt", "no").is_err());
//! storage.delete("notes/hello.txt").unwrap();
//! assert!(!storage.exists("notes/hello.txt"));
//! ```

use std::collections::HashMap;
use std::fs;
use std::io;
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};

/// A folder files are kept in.
#[derive(Debug, Clone)]
pub struct Disk {
    /// The folder, created on the first write.
    pub root: PathBuf,
    /// Where the web serves the disk from, such as `/storage`; `None` when it
    /// is not public.
    pub url: Option<String>,
}

impl Disk {
    /// A private disk at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            url: None,
        }
    }

    /// The same disk, served at `url`.
    pub fn with_url(self, url: impl Into<String>) -> Self {
        Self {
            url: Some(url.into()),
            ..self
        }
    }

    /// Where `path` lives on this disk.
    ///
    /// # Errors
    ///
    /// `InvalidInput` when `path` is empty or absolute or has `..`: it could
    /// leave the disk, so it is refused rather than cleaned up.
    pub fn path(&self, path: &str) -> io::Result<PathBuf> {
        let relative = Path::new(path);
        let safe = !path.is_empty()
            && relative
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
        if !safe {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("storage path {path:?} is not a relative path inside the disk"),
            ));
        }
        Ok(self.root.join(relative))
    }

    /// Writes `contents` to `path`, creating its folders and replacing any
    /// file there.
    pub fn put(&self, path: &str, contents: impl AsRef<[u8]>) -> io::Result<()> {
        let file = self.path(path)?;
        if let Some(folder) = file.parent() {
            fs::create_dir_all(folder)?;
        }
        // ponytail: a crash mid-write leaves a partial file; write to a temp
        // file and rename when an app stores something it cannot re-create
        fs::write(file, contents)
    }

    /// The contents of `path`.
    pub fn get(&self, path: &str) -> io::Result<Vec<u8>> {
        fs::read(self.path(path)?)
    }

    /// Whether `path` is a file on this disk.
    pub fn exists(&self, path: &str) -> bool {
        self.path(path).is_ok_and(|file| file.is_file())
    }

    /// Removes `path`. A file that is already gone is not an error.
    pub fn delete(&self, path: &str) -> io::Result<()> {
        match fs::remove_file(self.path(path)?) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            done => done,
        }
    }

    /// The URL `path` is served at, when the disk is public.
    pub fn url(&self, path: &str) -> Option<String> {
        let base = self.url.as_deref()?;
        Some(format!(
            "{}/{}",
            base.trim_end_matches('/'),
            path.trim_start_matches('/')
        ))
    }
}

/// The app's disks. An app builds it in `app/config/filesystems.rs`.
#[derive(Debug, Clone)]
pub struct Settings {
    /// The disk [`Storage`]'s own methods use.
    pub default: String,
    /// Disks by name.
    pub disks: HashMap<String, Disk>,
    /// Links [`Storage::link`] makes, as `(link, target)`, such as
    /// `("public/storage", "storage/app/public")`.
    pub links: Vec<(PathBuf, PathBuf)>,
}

/// The app's disks. It derefs to the default disk, so `storage.put(...)`
/// writes there and `storage.disk("public").put(...)` writes elsewhere.
#[derive(Debug, Clone)]
pub struct Storage {
    settings: Settings,
    /// A [`fake`](Storage::fake)'s folder, removed with the last clone.
    _temp: Option<std::sync::Arc<TempRoot>>,
}

#[derive(Debug)]
struct TempRoot(PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Storage {
    /// The disks in `settings`.
    ///
    /// # Panics
    ///
    /// When the default disk is not one of them, naming it: the app should
    /// stop at startup rather than lose writes.
    pub fn new(settings: Settings) -> Self {
        assert!(
            settings.disks.contains_key(&settings.default),
            "config key FILESYSTEM_DISK is {}, which is not a disk",
            settings.default
        );
        Self {
            settings,
            _temp: None,
        }
    }

    /// For tests: the `local` (default) and `public` (served at `/storage`)
    /// disks in a new temporary folder, removed when the last clone is
    /// dropped, like Laravel's `Storage::fake()`. Share it as router state in
    /// place of the app's, then check files with [`Disk::exists`].
    ///
    /// ```
    /// use rustclamp::storage::Storage;
    ///
    /// let storage = Storage::fake();
    /// // In a test, `router.state(storage.clone())` after `App::test`.
    /// storage.disk("public").put("avatars/1.png", b"png").unwrap();
    /// assert!(storage.disk("public").exists("avatars/1.png"));
    /// assert!(!storage.exists("avatars/1.png"), "local is another disk");
    /// ```
    ///
    /// # Panics
    ///
    /// When the folder cannot be made.
    // shortcut: only the scaffold's two disks; take names when an app needs others.
    pub fn fake() -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("rustclamp-fake-{}-{n}", std::process::id()));
        fs::create_dir_all(&root).expect("a temporary folder for Storage::fake");
        let disks = HashMap::from([
            ("local".to_owned(), Disk::new(root.join("private"))),
            (
                "public".to_owned(),
                Disk::new(root.join("public")).with_url("/storage"),
            ),
        ]);
        Self {
            _temp: Some(std::sync::Arc::new(TempRoot(root))),
            ..Self::new(Settings {
                default: "local".into(),
                disks,
                links: Vec::new(),
            })
        }
    }

    /// The disk called `name`.
    ///
    /// # Panics
    ///
    /// When there is no such disk: a typo in the app, not a runtime state.
    pub fn disk(&self, name: &str) -> &Disk {
        self.settings.disks.get(name).unwrap_or_else(|| {
            panic!("no storage disk {name}; add it in app/config/filesystems.rs")
        })
    }

    /// Makes each link, like `php artisan storage:link`, so the web serves
    /// the public disk. An existing link to another place is replaced, so
    /// moving the app is enough; anything else in the way is an error.
    pub fn link(&self) -> io::Result<()> {
        for (link, target) in &self.settings.links {
            let target = std::path::absolute(target)?;
            fs::create_dir_all(&target)?;
            if let Ok(meta) = fs::symlink_metadata(link) {
                if !meta.is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("{} exists and is not a link", link.display()),
                    ));
                }
                if fs::read_link(link)? == target {
                    continue;
                }
                fs::remove_file(link)?;
            }
            if let Some(folder) = link.parent() {
                fs::create_dir_all(folder)?;
            }
            symlink(&target, link)?;
        }
        Ok(())
    }
}

impl Deref for Storage {
    type Target = Disk;

    fn deref(&self) -> &Disk {
        self.disk(&self.settings.default)
    }
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_dir(target, link)
}

#[cfg(not(any(unix, windows)))]
fn symlink(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(feature = "web")]
impl crate::web::Request {
    /// The app's disks, added with `Router::state(storage)`.
    ///
    /// # Panics
    ///
    /// When the router has no [`Storage`] state: that is a wiring bug in the app.
    pub fn storage(&self) -> &Storage {
        self.state::<Storage>()
            .expect("no storage: add .state(storage) to the router")
    }
}

/// Where [`Storage::temporary_url`] links point; route it to [`temporary_files`].
#[cfg(all(feature = "web", feature = "crypto"))]
pub const TEMPORARY: &str = "/storage/temporary";

#[cfg(all(feature = "web", feature = "crypto"))]
impl Storage {
    /// A [signed](crate::web::signed) link to `path` on the default disk,
    /// valid for `ttl`, such as a private download, served by
    /// [`temporary_files`] at [`TEMPORARY`].
    ///
    /// # Errors
    ///
    /// `InvalidInput` when `path` could leave the disk, as in [`Disk::path`].
    pub fn temporary_url(
        &self,
        key: &crate::crypto::Key,
        path: &str,
        ttl: std::time::Duration,
    ) -> io::Result<String> {
        self.path(path)?;
        let expires = std::time::SystemTime::now() + ttl;
        Ok(crate::web::signed::url(
            key,
            TEMPORARY,
            &[("path", path)],
            Some(expires),
        ))
    }
}

/// The handler for [`TEMPORARY`]: checks the link's signature itself
/// (`403`, or `410` once expired), then serves the file from the default
/// disk, sandboxed so an uploaded page or SVG cannot run scripts.
///
/// ```
/// use rustclamp::crypto::Key;
/// use rustclamp::storage::{TEMPORARY, temporary_files};
/// use rustclamp::web::Router;
///
/// let key = Key::generate();
/// let app = Router::new().get(TEMPORARY, temporary_files(key));
/// ```
#[cfg(all(feature = "web", feature = "crypto"))]
pub fn temporary_files(
    key: crate::crypto::Key,
) -> impl Fn(&crate::web::Request) -> crate::web::Response + Send + Sync + 'static {
    use crate::web::{error, signed};
    move |request| {
        match signed::check(&key, request) {
            Ok(()) => {}
            Err(signed::Rejected::Invalid) => return error(403),
            Err(signed::Rejected::Expired) => return error(410),
        }
        let storage = request.storage();
        let Some(file) = request
            .query("path")
            .and_then(|path| storage.path(&path).ok())
        else {
            return error(404);
        };
        match fs::read(&file) {
            Ok(body) => crate::web::Response::new(200, crate::web::content_type(&file), body)
                .with_header("Content-Security-Policy", "sandbox"),
            Err(_) => error(404),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rustclamp-storage-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn refuses_paths_that_leave_the_disk() {
        let disk = Disk::new("root");
        for path in ["", "/etc/passwd", "../x", "a/../../x", "a/.."] {
            assert!(disk.path(path).is_err(), "{path} was accepted");
        }
        assert_eq!(disk.path("./a/b.txt").unwrap(), Path::new("root/a/b.txt"));
    }

    #[test]
    fn urls_only_for_public_disks() {
        assert_eq!(Disk::new("x").url("a.png"), None);
        let public = Disk::new("x").with_url("/storage/");
        assert_eq!(public.url("/a.png").as_deref(), Some("/storage/a.png"));
    }

    #[cfg(all(feature = "web", feature = "crypto"))]
    #[test]
    fn temporary_urls_serve_private_files_until_they_expire() {
        use crate::crypto::Key;
        use crate::web::{Request, Router};
        use std::time::Duration;

        let storage = Storage::new(Settings {
            default: "local".into(),
            disks: HashMap::from([("local".into(), Disk::new(temp("temporary")))]),
            links: Vec::new(),
        });
        storage.put("a/report.pdf", "secret").unwrap();
        storage.put("other.txt", "other").unwrap();
        let key = Key::generate();
        let link = storage
            .temporary_url(&key, "a/report.pdf", Duration::from_secs(60))
            .unwrap();
        assert!(storage.temporary_url(&key, "../x", Duration::ZERO).is_err());

        let app = Router::new()
            .reveal_forbidden()
            .state(storage.clone())
            .get(TEMPORARY, temporary_files(key.clone()));
        let response = app.handle(&Request::get(&link));
        assert_eq!(
            (response.status, response.body.as_slice()),
            (200, &b"secret"[..])
        );
        assert_eq!(response.content_type, "application/pdf");
        assert_eq!(response.header("content-security-policy"), Some("sandbox"));

        let status = |link: &str| app.handle(&Request::get(link)).status;
        assert_eq!(status(&link.replace("a%2Freport.pdf", "other.txt")), 403);
        assert_eq!(status(&format!("{TEMPORARY}?path=other.txt")), 403);
        let expired = storage
            .temporary_url(&key, "other.txt", Duration::ZERO)
            .unwrap();
        assert_eq!(status(&expired), 410);
        let missing = storage
            .temporary_url(&key, "gone.txt", Duration::from_secs(60))
            .unwrap();
        assert_eq!(status(&missing), 404);
    }

    #[test]
    #[should_panic(expected = "FILESYSTEM_DISK is s3")]
    fn unknown_default_disk_stops_startup() {
        Storage::new(Settings {
            default: "s3".into(),
            disks: HashMap::new(),
            links: Vec::new(),
        });
    }

    #[cfg(unix)]
    #[test]
    fn link_serves_the_public_disk_and_follows_a_move() {
        let dir = temp("link");
        let (link, old, new) = (dir.join("public/storage"), dir.join("old"), dir.join("new"));
        let storage = |target: &Path| {
            Storage::new(Settings {
                default: "public".into(),
                disks: HashMap::from([("public".into(), Disk::new(target))]),
                links: vec![(link.clone(), target.to_owned())],
            })
        };
        storage(&old).link().unwrap();
        storage(&old).link().unwrap();
        storage(&old).put("a.txt", "one").unwrap();
        assert_eq!(fs::read(link.join("a.txt")).unwrap(), b"one");
        storage(&new).link().unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), new);

        let blocked = dir.join("blocked");
        fs::create_dir_all(&blocked).unwrap();
        let in_the_way = Storage::new(Settings {
            default: "public".into(),
            disks: HashMap::from([("public".into(), Disk::new(&old))]),
            links: vec![(blocked, old.clone())],
        });
        assert!(in_the_way.link().is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
