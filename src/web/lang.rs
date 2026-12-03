//! Translations: `lang/{locale}.json` files, the [`t`] function and
//! [`t!`](crate::t) macro, `@lang('key')` in views, and a per-request locale.
//!
//! A file maps keys to text with `{name}` placeholders. A value that is an
//! object with `one` and `other` is a plural, picked by the `count` value:
//!
//! ```json
//! {
//!   "welcome": "Hello, {name}!",
//!   "apples": { "one": "{count} apple", "other": "{count} apples" }
//! }
//! ```
//!
//! [`Lang::middleware`] picks each request's locale; [`t`] then translates in
//! it, falling back to the locale's language (`sl` for `sl-SI`), the default
//! locale, English, and finally the key itself. Validation messages
//! (`validation.*`) and the built-in error pages (`errors.*`, and
//! `errors.{status}` for a status's reason) go through it, with English
//! shipped as the default.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use super::{Next, Request, Response};

/// The session key and cookie name [`Lang::middleware`] reads a chosen locale from.
pub const LOCALE: &str = "locale";

/// The English messages the framework ships.
const ENGLISH: &str = include_str!("lang/en.json");

#[derive(Debug, Clone, PartialEq)]
enum Entry {
    Text(String),
    Plural { one: String, other: String },
}

type Messages = HashMap<String, Entry>;

/// Loaded translations and the default locale, given to
/// [`Router::middleware`](super::Router::middleware) through
/// [`middleware`](Self::middleware). Cloning is cheap.
///
/// ```
/// use rustclamp::web::{Lang, Request, Response, Router};
///
/// let lang = Lang::new("en").with("sl", r#"{"welcome": "Pozdravljen, {name}!"}"#);
/// let app = Router::new()
///     .middleware(lang.middleware())
///     .get("/", |_| Response::text(200, &rustclamp::t!("welcome", name = "Neo")));
/// let request = Request::get("/").with_header("Accept-Language", "sl-SI, en;q=0.5");
/// assert_eq!(app.handle(&request).body, "Pozdravljen, Neo!".as_bytes());
/// ```
#[derive(Debug, Clone)]
pub struct Lang(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    default: String,
    locales: HashMap<String, Messages>,
}

impl Lang {
    /// No translations beyond the shipped English, with `default` as the
    /// locale for a request that asks for none of the loaded ones.
    pub fn new(default: &str) -> Self {
        Self(Arc::new(Inner {
            default: normalize(default),
            locales: HashMap::new(),
        }))
    }

    /// Reads every `{locale}.json` in `dir` (such as `lang/en.json` and
    /// `lang/sl.json`), with `APP_LOCALE` from the configuration as the
    /// default locale (`en` when unset). A missing folder loads nothing.
    ///
    /// # Panics
    ///
    /// On a file that is not valid translation JSON, naming it: a bug in the
    /// app, found at startup rather than on a request.
    pub fn load(dir: impl AsRef<Path>) -> Self {
        let config = crate::config::Config::load();
        let mut lang = Self::new(config.get("APP_LOCALE").unwrap_or("en"));
        let Ok(entries) = std::fs::read_dir(dir) else {
            return lang;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
                && let (Some(locale), Ok(text)) = (
                    path.file_stem().and_then(|stem| stem.to_str()),
                    std::fs::read_to_string(&path),
                )
            {
                lang = lang.with(locale, &text);
            }
        }
        lang
    }

    /// Adds `json`'s messages to `locale`, over any it already has.
    ///
    /// # Panics
    ///
    /// When `json` is not an object of text and `{"one", "other"}` plurals.
    #[must_use]
    pub fn with(self, locale: &str, json: &str) -> Self {
        let messages =
            parse(json).unwrap_or_else(|problem| panic!("lang/{locale}.json: {problem}"));
        let mut inner = Arc::try_unwrap(self.0).unwrap_or_else(|shared| Inner {
            default: shared.default.clone(),
            locales: shared.locales.clone(),
        });
        inner
            .locales
            .entry(normalize(locale))
            .or_default()
            .extend(messages);
        Self(Arc::new(inner))
    }

    /// The locale for `request`: the session's [`LOCALE`] (set it from the
    /// user's profile at login, or when they pick a language), else the
    /// [`LOCALE`] cookie, else the best `Accept-Language` match, else the
    /// default. Only loaded locales are chosen.
    pub fn locale_for(&self, request: &Request) -> String {
        let chosen = request
            .session()
            .and_then(|session| session.get(LOCALE))
            .into_iter()
            .chain(request.cookie(LOCALE).map(str::to_owned));
        let accepted = accept_language(request.header("accept-language").unwrap_or_default());
        chosen
            .chain(accepted)
            .find_map(|wanted| self.available(&wanted))
            .unwrap_or_else(|| self.0.default.clone())
    }

    /// The loaded locale serving `wanted`, itself or its language.
    fn available(&self, wanted: &str) -> Option<String> {
        let wanted = normalize(wanted);
        let has = |locale: &str| locale == "en" || self.0.locales.contains_key(locale);
        [wanted.as_str(), language(&wanted)]
            .into_iter()
            .find(|locale| has(locale))
            .map(str::to_owned)
    }

    /// `key` in `locale` with `args` filled in, or `None` when no locale in
    /// the fallback chain has it.
    pub fn get(&self, locale: &str, key: &str, args: &[(&str, &str)]) -> Option<String> {
        let locale = normalize(locale);
        let entry = [locale.as_str(), language(&locale), &self.0.default, "en"]
            .into_iter()
            .find_map(|locale| self.0.locales.get(locale)?.get(key))
            .or_else(|| english().get(key))?;
        Some(fill(entry, args))
    }

    /// Middleware choosing each request's locale with
    /// [`locale_for`](Self::locale_for), so [`t`], validation and error pages
    /// use it. Add it after [`Sessions::middleware`](super::Sessions::middleware)
    /// for the session's choice to count.
    pub fn middleware(self) -> impl Fn(&Request, Next) -> Response + Send + Sync + 'static {
        move |request, next| {
            let locale = self.locale_for(request);
            let previous = CURRENT.replace(Some((self.clone(), locale)));
            struct Restore(Option<(Lang, String)>);
            impl Drop for Restore {
                fn drop(&mut self) {
                    CURRENT.set(self.0.take());
                }
            }
            let _restore = Restore(previous);
            next(request)
        }
    }
}

thread_local! {
    static CURRENT: RefCell<Option<(Lang, String)>> = const { RefCell::new(None) };
}

/// `key` translated into the current request's locale with `args` filled in,
/// or `key` itself when no translation has it. Outside [`Lang::middleware`]
/// only the shipped English is known.
pub fn t(key: &str, args: &[(&str, &str)]) -> String {
    lookup(key, args).unwrap_or_else(|| key.to_owned())
}

/// [`t`], but `None` when nothing has `key`.
pub(super) fn lookup(key: &str, args: &[(&str, &str)]) -> Option<String> {
    CURRENT.with_borrow(|current| match current {
        Some((lang, locale)) => lang.get(locale, key, args),
        None => english().get(key).map(|entry| fill(entry, args)),
    })
}

/// The current request's locale, such as `sl` (for `<html lang>`), or `en`
/// outside [`Lang::middleware`].
pub fn locale() -> String {
    CURRENT.with_borrow(|current| {
        current
            .as_ref()
            .map_or_else(|| "en".to_owned(), |c| c.1.clone())
    })
}

/// Translates a key with named values into the current locale, like [`t`]:
/// `t!("welcome", name = user.name)`, `t!("apples", count = 3)`.
#[macro_export]
macro_rules! t {
    ($key:expr $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::web::t($key, &[$((stringify!($name), &$value.to_string() as &str)),*])
    };
}

fn english() -> &'static Messages {
    static ENGLISH_MESSAGES: OnceLock<Messages> = OnceLock::new();
    ENGLISH_MESSAGES.get_or_init(|| parse(ENGLISH).expect("shipped lang/en.json parses"))
}

/// Picks the plural form by `count` and replaces each `{name}`.
fn fill(entry: &Entry, args: &[(&str, &str)]) -> String {
    let text = match entry {
        Entry::Text(text) => text,
        // shortcut: English-style one/other only; languages with more forms
        // (sl, ru, ar) need CLDR plural rules, add them when an app ships one.
        Entry::Plural { one, other } => {
            let count = args.iter().find(|(name, _)| *name == "count");
            if count.is_some_and(|(_, value)| value.trim() == "1") {
                one
            } else {
                other
            }
        }
    };
    let mut out = text.clone();
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

/// `sl_SI` and `SL-si` both become `sl-si`.
fn normalize(locale: &str) -> String {
    locale.trim().replace('_', "-").to_ascii_lowercase()
}

/// `sl` for `sl-si`.
fn language(locale: &str) -> &str {
    locale.split('-').next().unwrap_or(locale)
}

/// The locales of an `Accept-Language` header, best first: by `q` (default
/// 1), ties in the order given. `*` and `q=0` are left out.
pub(super) fn accept_language(header: &str) -> Vec<String> {
    let mut ranked: Vec<(u16, String)> = header
        .split(',')
        .filter_map(|part| {
            let mut pieces = part.split(';');
            let tag = pieces.next()?.trim();
            let q = pieces
                .find_map(|piece| piece.trim().strip_prefix("q="))
                .map_or(Some(1.0), |q| q.trim().parse::<f32>().ok())?;
            // Thousandths, so the sort is on integers.
            let q = (q.clamp(0.0, 1.0) * 1000.0).round() as u16;
            (!tag.is_empty() && tag != "*" && q > 0).then(|| (q, tag.to_owned()))
        })
        .collect();
    ranked.sort_by_key(|(q, _)| std::cmp::Reverse(*q));
    ranked.into_iter().map(|(_, tag)| tag).collect()
}

/// A translation file: one object of text values and `{"one", "other"}` plurals.
fn parse(json: &str) -> Result<Messages, String> {
    let mut parser = Parser(json.trim().chars().peekable());
    let mut messages = Messages::new();
    parser.expect('{')?;
    if parser.eat('}') {
        return parser.end().map(|()| messages);
    }
    loop {
        let key = parser.string()?;
        parser.expect(':')?;
        let entry = if parser.eat('{') {
            let mut forms = HashMap::new();
            loop {
                let form = parser.string()?;
                parser.expect(':')?;
                forms.insert(form, parser.string()?);
                if !parser.eat(',') {
                    break;
                }
            }
            parser.expect('}')?;
            match (forms.remove("one"), forms.remove("other")) {
                (Some(one), Some(other)) if forms.is_empty() => Entry::Plural { one, other },
                _ => return Err(format!("{key}: a plural has exactly \"one\" and \"other\"")),
            }
        } else {
            Entry::Text(parser.string()?)
        };
        messages.insert(key, entry);
        if !parser.eat(',') {
            break;
        }
    }
    parser.expect('}')?;
    parser.end().map(|()| messages)
}

struct Parser<'a>(std::iter::Peekable<std::str::Chars<'a>>);

impl Parser<'_> {
    fn skip_space(&mut self) {
        while self.0.next_if(|c| c.is_whitespace()).is_some() {}
    }

    fn eat(&mut self, wanted: char) -> bool {
        self.skip_space();
        self.0.next_if_eq(&wanted).is_some()
    }

    fn expect(&mut self, wanted: char) -> Result<(), String> {
        if self.eat(wanted) {
            Ok(())
        } else {
            Err(format!("expected {wanted}"))
        }
    }

    fn end(&mut self) -> Result<(), String> {
        self.skip_space();
        match self.0.next() {
            None => Ok(()),
            Some(c) => Err(format!("unexpected {c} after the object")),
        }
    }

    fn string(&mut self) -> Result<String, String> {
        self.expect('"')
            .map_err(|_| "expected a \"string\"".to_owned())?;
        let mut out = String::new();
        loop {
            match self.0.next().ok_or("unclosed string")? {
                '"' => return Ok(out),
                '\\' => out.push(match self.0.next().ok_or("unclosed string")? {
                    '"' => '"',
                    '\\' => '\\',
                    '/' => '/',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'u' => {
                        let high = self.hex()?;
                        let code = if (0xD800..0xDC00).contains(&high) {
                            if !(self.0.next() == Some('\\') && self.0.next() == Some('u')) {
                                return Err("lone surrogate in \\u escape".to_owned());
                            }
                            0x10000 + ((high - 0xD800) << 10) + (self.hex()? - 0xDC00)
                        } else {
                            high
                        };
                        char::from_u32(code).ok_or("invalid \\u escape")?
                    }
                    other => return Err(format!("unknown escape \\{other}")),
                }),
                c if c < ' ' => return Err("control character in string".to_owned()),
                c => out.push(c),
            }
        }
    }

    fn hex(&mut self) -> Result<u32, String> {
        let digits: String = (0..4).filter_map(|_| self.0.next()).collect();
        u32::from_str_radix(&digits, 16).map_err(|_| "invalid \\u escape".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::Router;

    fn lang() -> Lang {
        Lang::new("de")
            .with(
                "sl",
                r#"{"hi": "Živjo, {name}!", "apples": {"one": "{count} jabolko", "other": "{count} jabolk"},
                    "validation.required": "Polje {field} je obvezno.", "errors.404": "Ni najdeno",
                    "errors.home": "Domov"}"#,
            )
            .with("de", r#"{"hi": "Hallo, {name}!", "only_de": "nur"}"#)
            .with("en", r#"{"hi": "Hi, {name}!", "only_en": "ž \"q\"\n"}"#)
    }

    #[test]
    fn fallback_chain() {
        let lang = lang();
        let get = |locale, key| lang.get(locale, key, &[("name", "Neo")]);
        // The region falls back to its language.
        assert_eq!(get("sl-SI", "hi").as_deref(), Some("Živjo, Neo!"));
        // A key the locale lacks comes from the default, then English.
        assert_eq!(get("sl", "only_de").as_deref(), Some("nur"));
        assert_eq!(get("sl", "only_en").as_deref(), Some("ž \"q\"\n"));
        // Then the shipped English, then nothing.
        assert_eq!(
            get("sl", "validation.email").as_deref(),
            Some("The {field} field must be a valid email address.")
        );
        assert_eq!(get("sl", "missing"), None);
        assert_eq!(t("missing", &[]), "missing");
    }

    #[test]
    fn placeholders_and_plurals() {
        let lang = lang();
        let apples = |count: &str| lang.get("sl", "apples", &[("count", count)]).unwrap();
        assert_eq!(apples("1"), "1 jabolko");
        assert_eq!(apples("0"), "0 jabolk");
        assert_eq!(apples("5"), "5 jabolk");
        let app = Router::new().middleware(lang.middleware()).get("/", |_| {
            super::super::Response::text(200, &crate::t!("apples", count = 1))
        });
        let request = Request::get("/").with_header("cookie", "locale=sl");
        assert_eq!(app.handle(&request).body, "1 jabolko".as_bytes());
    }

    #[test]
    fn accept_language_by_quality() {
        assert_eq!(
            accept_language("en;q=0.5, sl-SI, de;q=0.9, *;q=0.1, fr;q=0"),
            ["sl-SI", "de", "en"]
        );
        assert_eq!(accept_language(""), Vec::<String>::new());
        let lang = lang();
        let pick =
            |header| lang.locale_for(&Request::get("/").with_header("Accept-Language", header));
        assert_eq!(pick("fr, sl-SI;q=0.8, de;q=0.5"), "sl");
        assert_eq!(pick("en-GB;q=0.9, de;q=0.2"), "en");
        // Nothing loaded matches: the default.
        assert_eq!(pick("fr"), "de");
        // The cookie wins over the header, but only for a loaded locale.
        let request = Request::get("/")
            .with_header("Accept-Language", "de")
            .with_header("cookie", "locale=sl");
        assert_eq!(lang.locale_for(&request), "sl");
        let request = Request::get("/").with_header("cookie", "locale=../x");
        assert_eq!(lang.locale_for(&request), "de");
    }

    #[test]
    fn translated_validation_message_and_error_page() {
        let app = Router::new()
            .middleware(lang().middleware())
            .post("/", |request| {
                match request.validate(&[("name", "required"), ("mail", "email")]) {
                    Ok(_) => super::super::Response::text(200, "ok"),
                    Err(invalid) => super::super::Response::text(422, &invalid.errors.join("\n")),
                }
            });
        let request = Request::post("/")
            .with_body("mail=nope")
            .with_header("Accept-Language", "sl");
        let body = String::from_utf8(app.handle(&request).body).unwrap();
        assert_eq!(
            body,
            "Polje name je obvezno.\nThe mail field must be a valid email address."
        );
        let page = Request::get("/missing").with_header("Accept-Language", "sl");
        let body = String::from_utf8(app.handle(&page).body).unwrap();
        assert!(body.contains(r#"<html lang="sl">"#), "{body}");
        assert!(
            body.contains("<h1>Ni najdeno</h1>") && body.contains(">Domov</a>"),
            "{body}"
        );
        // The status line keeps the English reason.
        assert_eq!(super::super::reason(404), "Not Found");
    }

    #[test]
    fn bad_files_are_rejected() {
        assert!(parse(r#"{"a": 1}"#).is_err());
        assert!(parse(r#"{"a": {"one": "x"}}"#).is_err());
        assert!(parse(r#"{"a": "x"} trailing"#).is_err());
        assert_eq!(parse("{}").unwrap(), Messages::new());
        assert!(parse(ENGLISH).is_ok());
    }
}
