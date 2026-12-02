//! An OpenAPI 3.1 document read from the [`Router`]'s own routes (#199):
//! methods, paths, typed path parameters, the validation rules a route
//! declares with [`Router::rules`] and problem JSON errors. It is a view of
//! the route list, never a second list to keep in step.

use std::fmt::Write;

use super::{Request, Route, Router};
use crate::error::json_escape;

impl Router {
    /// Declares the [`Request::validate`] rules of the route added last, for
    /// the OpenAPI document only: the handler still validates. Share one
    /// `const` between the two so they cannot drift.
    ///
    /// ```
    /// use rustclamp::web::{Request, Response, Router};
    ///
    /// const CONTACT: &[(&str, &str)] = &[("email", "required|email")];
    ///
    /// let app = Router::new()
    ///     .post("/contact", |request: &Request| match request.validate(CONTACT) {
    ///         Ok(_) => Response::text(200, "sent"),
    ///         Err(invalid) => Response::text(422, &invalid.errors.join("\n")),
    ///     })
    ///     .rules(CONTACT);
    /// assert!(app.openapi_json("Site", "1.0.0").contains(r#""format":"email""#));
    /// ```
    ///
    /// # Panics
    ///
    /// When no route was added yet.
    #[must_use]
    pub fn rules(mut self, rules: &'static [(&'static str, &'static str)]) -> Self {
        self.routes
            .last_mut()
            .expect("rules() follows the route it describes")
            .rules = rules;
        self
    }

    /// Answers `GET path` with [`openapi_json`](Self::openapi_json) for the
    /// routes declared before it, so add it last.
    ///
    /// ```
    /// use rustclamp::web::{Request, Response, Router};
    ///
    /// let app = Router::new()
    ///     .get("/users/{id:u64}", |_| Response::text(200, "neo"))
    ///     .openapi("/openapi.json", "Site", "1.0.0");
    /// let response = app.handle(&Request::get("/openapi.json"));
    /// assert_eq!(response.content_type, "application/json");
    /// assert!(String::from_utf8(response.body).unwrap().contains(r#""/users/{id}""#));
    /// ```
    #[must_use]
    pub fn openapi(self, path: &str, title: &str, version: &str) -> Self {
        let document = self.openapi_json(title, version);
        self.get(path, move |_: &Request| super::json(&document))
    }

    /// The OpenAPI 3.1 document of these routes, as JSON. A route whose
    /// method and path an earlier route already answers is left out, since
    /// the earlier one wins.
    pub fn openapi_json(&self, title: &str, version: &str) -> String {
        // Paths in the order first declared, each with its operations.
        let mut paths: Vec<(String, Vec<String>)> = Vec::new();
        for (at, route) in self.routes.iter().enumerate() {
            let shadowed = self.routes[..at]
                .iter()
                .any(|earlier| earlier.method == route.method && earlier.pattern == route.pattern);
            if shadowed {
                continue;
            }
            let path = route
                .pattern
                .split('/')
                .map(|segment| match parameter(segment) {
                    Some((name, _)) => format!("{{{name}}}"),
                    None => segment.to_owned(),
                })
                .collect::<Vec<_>>()
                .join("/");
            let operation = operation(route, route.json || self.json_errors);
            match paths.iter_mut().find(|(known, _)| *known == path) {
                Some((_, operations)) => operations.push(operation),
                None => paths.push((path, vec![operation])),
            }
        }
        let paths: Vec<String> = paths
            .into_iter()
            .map(|(path, operations)| {
                format!(r#""{}":{{{}}}"#, json_escape(&path), operations.join(","))
            })
            .collect();
        format!(
            r#"{{"openapi":"3.1.0","info":{{"title":"{}","version":"{}"}},"paths":{{{}}},"components":{{"schemas":{{"Problem":{PROBLEM}}}}}}}"#,
            json_escape(title),
            json_escape(version),
            paths.join(",")
        )
    }
}

/// RFC 9457 problem JSON, the shape [`problem`](super::problem) sends.
const PROBLEM: &str = r#"{"type":"object","required":["type","title","status"],"properties":{"type":{"type":"string"},"title":{"type":"string"},"status":{"type":"integer"},"detail":{"type":"string"}}}"#;

/// `"get":{...}` for `route`; `json` when its errors are problem JSON.
fn operation(route: &Route, json: bool) -> String {
    let mut out = format!(r#""{}":{{"#, route.method.to_ascii_lowercase());
    let parameters: Vec<String> = route
        .pattern
        .split('/')
        .filter_map(parameter)
        .map(|(name, kind)| {
            format!(
                r#"{{"name":"{}","in":"path","required":true,"schema":{}}}"#,
                json_escape(name),
                match kind {
                    "u32" =>
                        r#"{"type":"integer","format":"int64","minimum":0,"maximum":4294967295}"#,
                    "u64" => r#"{"type":"integer","format":"int64","minimum":0}"#,
                    "i32" => r#"{"type":"integer","format":"int32"}"#,
                    "i64" => r#"{"type":"integer","format":"int64"}"#,
                    _ => r#"{"type":"string"}"#,
                }
            )
        })
        .collect();
    if !parameters.is_empty() {
        let _ = write!(out, r#""parameters":[{}],"#, parameters.join(","));
    }
    if !route.rules.is_empty() {
        let _ = write!(out, r#""requestBody":{},"#, request_body(route.rules));
    }
    out += r#""responses":{"200":{"description":"OK"}"#;
    if !route.rules.is_empty() {
        out += r#","422":{"description":"The input failed validation"}"#;
    }
    if json {
        out += r##","default":{"description":"An error","content":{"application/problem+json":{"schema":{"$ref":"#/components/schemas/Problem"}}}}"##;
    }
    out + "}}"
}

/// `("id", "u64")` for `{id:u64}`, `("slug", "")` for `{slug}`.
fn parameter(segment: &str) -> Option<(&str, &str)> {
    let name = segment.strip_prefix('{')?.strip_suffix('}')?;
    Some(name.split_once(':').unwrap_or((name, "")))
}

/// The form body `rules` accept, as a required request body schema.
fn request_body(rules: &[(&str, &str)]) -> String {
    let (mut properties, mut required, mut upload) = (Vec::new(), Vec::new(), false);
    for (name, field) in rules {
        let rules: Vec<&str> = field.split('|').collect();
        let file = rules
            .iter()
            .any(|rule| matches!(*rule, "file" | "image") || rule.starts_with("mimes:"));
        upload |= file;
        let mut schema = String::from(match () {
            () if file => r#""type":"string","format":"binary""#,
            () if rules.contains(&"integer") => r#""type":"integer""#,
            () if rules.contains(&"numeric") => r#""type":"number""#,
            () => r#""type":"string""#,
        });
        let text = !file && !rules.contains(&"integer") && !rules.contains(&"numeric");
        for rule in &rules {
            let (rule, argument) = rule.split_once(':').unwrap_or((rule, ""));
            match rule {
                "email" => schema += r#","format":"email""#,
                "url" => schema += r#","format":"uri""#,
                "date" => schema += r#","format":"date""#,
                // `min`/`max` count characters, or kilobytes for an upload.
                "min" if text => schema += &format!(r#","minLength":{}"#, number(argument)),
                "max" if text => schema += &format!(r#","maxLength":{}"#, number(argument)),
                "in" => {
                    let values: Vec<String> = argument
                        .split(',')
                        .map(|value| format!(r#""{}""#, json_escape(value)))
                        .collect();
                    schema += &format!(r#","enum":[{}]"#, values.join(","));
                }
                _ => {}
            }
        }
        let is_required = rules.contains(&"required");
        properties.push(format!(r#""{}":{{{schema}}}"#, json_escape(name)));
        if is_required {
            required.push(format!(r#""{}""#, json_escape(name)));
        }
        if rules.contains(&"confirmed") {
            let twin = format!("{name}_confirmation");
            properties.push(format!(r#""{}":{{"type":"string"}}"#, json_escape(&twin)));
            if is_required {
                required.push(format!(r#""{}""#, json_escape(&twin)));
            }
        }
    }
    let media = if upload {
        "multipart/form-data"
    } else {
        "application/x-www-form-urlencoded"
    };
    format!(
        r#"{{"required":true,"content":{{"{media}":{{"schema":{{"type":"object","properties":{{{}}},"required":[{}]}}}}}}}}"#,
        properties.join(","),
        required.join(",")
    )
}

/// `argument` as a JSON number; a rule with a bad number panics in
/// `validate`, so `0` here only shows in an app that never runs that route.
fn number(argument: &str) -> u64 {
    argument.parse().unwrap_or(0)
}

/// `openapi` prints the document of `router`, for `clamp inspect --openapi`.
#[cfg(feature = "db-core")]
pub(super) fn command(router: &Router, config: &crate::config::Config) -> i32 {
    println!(
        "{}",
        router.openapi_json(
            config.get("APP_NAME").unwrap_or("RustClamp"),
            config.get("APP_VERSION").unwrap_or("0.1.0"),
        )
    );
    0
}

#[cfg(test)]
mod tests {
    use super::super::{Response, Router};
    use std::ops::Index;

    /// Just enough JSON to check the document's structure: a strict parser
    /// (no trailing text, no duplicate keys) so a malformed document fails.
    #[derive(Debug, PartialEq)]
    enum Value {
        Null,
        Bool(bool),
        Number(f64),
        Text(String),
        List(Vec<Value>),
        Object(Vec<(String, Value)>),
    }

    impl Value {
        fn parse(text: &str) -> Value {
            let mut chars = text.chars().peekable();
            let value = Self::read(&mut chars);
            skip(&mut chars);
            assert!(chars.next().is_none(), "trailing text after the document");
            value
        }

        fn read(chars: &mut std::iter::Peekable<std::str::Chars>) -> Value {
            skip(chars);
            match chars.next().expect("a value") {
                '{' => {
                    let mut fields: Vec<(String, Value)> = Vec::new();
                    skip(chars);
                    if chars.peek() == Some(&'}') {
                        chars.next();
                        return Value::Object(fields);
                    }
                    loop {
                        let Value::Text(key) = Self::read(chars) else {
                            panic!("object key is not a string")
                        };
                        skip(chars);
                        assert_eq!(chars.next(), Some(':'));
                        assert!(
                            fields.iter().all(|(known, _)| *known != key),
                            "duplicate key {key}"
                        );
                        fields.push((key, Self::read(chars)));
                        skip(chars);
                        match chars.next() {
                            Some(',') => {}
                            Some('}') => return Value::Object(fields),
                            other => panic!("expected , or }} in an object, got {other:?}"),
                        }
                    }
                }
                '[' => {
                    let mut items = Vec::new();
                    skip(chars);
                    if chars.peek() == Some(&']') {
                        chars.next();
                        return Value::List(items);
                    }
                    loop {
                        items.push(Self::read(chars));
                        skip(chars);
                        match chars.next() {
                            Some(',') => {}
                            Some(']') => return Value::List(items),
                            other => panic!("expected , or ] in a list, got {other:?}"),
                        }
                    }
                }
                '"' => {
                    let mut text = String::new();
                    loop {
                        match chars.next().expect("closed string") {
                            '"' => return Value::Text(text),
                            '\\' => match chars.next() {
                                Some('u') => {
                                    let hex: String = chars.by_ref().take(4).collect();
                                    text.push(
                                        char::from_u32(u32::from_str_radix(&hex, 16).unwrap())
                                            .unwrap(),
                                    );
                                }
                                Some(c @ ('"' | '\\' | '/')) => text.push(c),
                                Some('n') => text.push('\n'),
                                other => panic!("unknown escape {other:?}"),
                            },
                            c => {
                                assert!(c >= ' ', "raw control character in a string");
                                text.push(c);
                            }
                        }
                    }
                }
                c => {
                    let mut word = String::from(c);
                    while let Some(&next) = chars
                        .peek()
                        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '+'))
                    {
                        word.push(next);
                        chars.next();
                    }
                    match word.as_str() {
                        "null" => Value::Null,
                        "true" => Value::Bool(true),
                        "false" => Value::Bool(false),
                        number => Value::Number(number.parse().expect("a JSON value")),
                    }
                }
            }
        }

        fn fields(&self) -> &[(String, Value)] {
            match self {
                Value::Object(fields) => fields,
                other => panic!("not an object: {other:?}"),
            }
        }

        fn keys(&self) -> Vec<&str> {
            self.fields().iter().map(|(key, _)| key.as_str()).collect()
        }

        fn texts(&self) -> Vec<&str> {
            match self {
                Value::List(items) => items
                    .iter()
                    .map(|item| match item {
                        Value::Text(text) => text.as_str(),
                        other => panic!("not a string: {other:?}"),
                    })
                    .collect(),
                other => panic!("not a list: {other:?}"),
            }
        }
    }

    fn skip(chars: &mut std::iter::Peekable<std::str::Chars>) {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
    }

    impl Index<&str> for Value {
        type Output = Value;
        fn index(&self, key: &str) -> &Value {
            match self {
                Value::Object(fields) => fields
                    .iter()
                    .find(|(known, _)| known == key)
                    .map_or(&Value::Null, |(_, value)| value),
                _ => &Value::Null,
            }
        }
    }

    impl Index<usize> for Value {
        type Output = Value;
        fn index(&self, at: usize) -> &Value {
            match self {
                Value::List(items) => items.get(at).unwrap_or(&Value::Null),
                _ => &Value::Null,
            }
        }
    }

    impl PartialEq<&str> for Value {
        fn eq(&self, other: &&str) -> bool {
            matches!(self, Value::Text(text) if text == other)
        }
    }

    impl PartialEq<f64> for Value {
        fn eq(&self, other: &f64) -> bool {
            matches!(self, Value::Number(number) if number == other)
        }
    }

    impl PartialEq<bool> for Value {
        fn eq(&self, other: &bool) -> bool {
            *self == Value::Bool(*other)
        }
    }

    const SIGNUP: &[(&str, &str)] = &[
        ("email", "required|email|max:255"),
        ("password", "required|min:8|confirmed"),
        ("plan", "in:free,pro"),
        ("age", "integer"),
        ("avatar", "image|max:512"),
    ];

    fn document(router: &Router) -> Value {
        Value::parse(&router.openapi_json("Shop \"API\"", "2.0.0"))
    }

    #[test]
    fn document_has_the_openapi_shape() {
        let router = Router::new()
            .get("/", |_| Response::text(200, "home"))
            .get("/users/{id:u64}", |_| Response::text(200, "user"))
            .route("DELETE", "/users/{id:u64}", |_| Response::text(204, ""))
            .post("/signup", |_| Response::text(200, "ok"))
            .rules(SIGNUP)
            .get("/", |_| Response::text(200, "shadowed"));
        let doc = document(&router);
        assert_eq!(doc["openapi"], "3.1.0");
        assert_eq!(doc["info"]["title"], "Shop \"API\"");
        assert_eq!(doc["info"]["version"], "2.0.0");
        let paths = &doc["paths"];
        // In the order first declared.
        assert_eq!(paths.keys(), ["/", "/users/{id}", "/signup"]);
        for (_, operations) in paths.fields() {
            for (method, operation) in operations.fields() {
                assert!(["get", "post", "delete"].contains(&method.as_str()));
                assert_eq!(operation["responses"]["200"]["description"], "OK");
            }
        }
        // The shadowed second `GET /` is not a second operation.
        assert_eq!(paths["/"].keys(), ["get"]);

        let user = &paths["/users/{id}"];
        assert_eq!(user.keys(), ["get", "delete"]);
        let id = &user["delete"]["parameters"][0];
        assert_eq!(id["name"], "id");
        assert_eq!(id["in"], "path");
        assert_eq!(id["required"], true);
        assert_eq!(id["schema"]["type"], "integer");
        assert_eq!(id["schema"]["minimum"], 0.0);
    }

    #[test]
    fn rules_become_the_request_body_schema() {
        let doc = document(
            &Router::new()
                .post("/signup", |_| Response::text(200, "ok"))
                .rules(SIGNUP),
        );
        let post = &doc["paths"]["/signup"]["post"];
        assert!(!post["responses"]["422"].keys().is_empty());
        let schema = &post["requestBody"]["content"]["multipart/form-data"]["schema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(
            schema["required"].texts(),
            ["email", "password", "password_confirmation"]
        );
        let field = |name: &str| &schema["properties"][name];
        assert_eq!(field("email")["format"], "email");
        assert_eq!(field("email")["maxLength"], 255.0);
        assert_eq!(field("password")["minLength"], 8.0);
        assert_eq!(field("password_confirmation")["type"], "string");
        assert_eq!(field("plan")["enum"].texts(), ["free", "pro"]);
        assert_eq!(field("age")["type"], "integer");
        assert_eq!(field("avatar")["format"], "binary");
        // An upload's `max` is kilobytes, not a string length.
        assert_eq!(field("avatar")["maxLength"], Value::Null);
    }

    #[test]
    fn untyped_params_are_strings_and_json_groups_document_problems() {
        let router = Router::new()
            .get("/blog/{slug}", |_| Response::text(200, "post"))
            .group(|api| {
                api.json_errors()
                    .get("/api/items/{id:i32}", |_| Response::text(200, "item"))
            });
        let doc = document(&router);
        let blog = &doc["paths"]["/blog/{slug}"]["get"];
        assert_eq!(blog["parameters"][0]["schema"]["type"], "string");
        assert_eq!(blog["responses"]["default"], Value::Null);
        let item = &doc["paths"]["/api/items/{id}"]["get"];
        assert_eq!(item["parameters"][0]["schema"]["format"], "int32");
        let problem = &item["responses"]["default"]["content"]["application/problem+json"];
        assert_eq!(problem["schema"]["$ref"], "#/components/schemas/Problem");
        assert_eq!(
            doc["components"]["schemas"]["Problem"]["properties"]["status"]["type"],
            "integer"
        );
        // A router answering all errors as JSON documents them on every route.
        let doc = document(&router.json_errors());
        assert!(
            !doc["paths"]["/blog/{slug}"]["get"]["responses"]["default"]
                .keys()
                .is_empty()
        );
    }
}
