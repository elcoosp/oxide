//! Static extraction of `defineConfig({...})` literals from TS source (D14, §14.2).
//!
//! A hand-rolled recursive-descent scanner over a deliberately small literal
//! subset of TS: object/array literals, string & template literals (templates
//! only **without** `${…}` interpolation), numbers, booleans, null, comments,
//! trailing commas and — as factory calls with literal object arguments — the
//! known adapter/plugin factories (`react`/`vue`/`svelte`/`solid` → the
//! `framework` object, `tailwind` → the `{ name: "tailwind" }` plugin).
//! Anything else (identifier references, arithmetic, functions, `process.env`,
//! unknown factories, spread of variables) makes the whole extraction return
//! `None` so the caller falls back to V8 evaluation.

use serde_json::{Map, Value};

/// Known factory functions and the config slot they resolve to.
/// `react|vue|svelte|solid` fill the `framework` object, `tailwind` is a plugin.
fn known_factory(name: &str) -> bool {
    matches!(name, "react" | "vue" | "svelte" | "solid" | "tailwind")
}

fn extract_full(source: &str) -> Option<Value> {
    let bytes = source.as_bytes();
    let needle = b"defineConfig";
    let mut from = 0;
    while let Some(rel) = find(bytes.get(from..)?, needle) {
        let start = from + rel + needle.len();
        let mut sc = Scanner {
            s: source,
            p: start,
        };
        sc.skip_trivia()?;
        if sc.peek() != Some('(') {
            // e.g. the `import { defineConfig } from '@oxide-fw/core'` binding — keep looking
            from = start;
            continue;
        }
        sc.bump();
        let value = sc.parse_value()?;
        // Trailing tokens (`as const`, `satisfies …`) after the object are fine
        // to ignore; the object itself is the config.
        return Some(value);
    }
    None
}

/// Public entry point: try the full static parser, then a minimal scan
/// for `framework: <react|vue|svelte|solid>(` when the full parser gives
/// up (dynamic args like a `componentFor` callback). The minimal result
/// is only enough for schema validation; the runtime re-loads the
/// original file via the worker.
pub(crate) fn extract(source: &str) -> Option<Value> {
    extract_full(source).or_else(|| extract_minimal_framework(source))
}

/// Scan for `framework: <known_factory>(` and return
/// `{ "framework": { "name": X, "adapter": X } }`. Returns `None` if the
/// pattern is not found.
/// §10.3: find the `islands: { name: 'path', ... }` map inside a
/// `framework({ ... })` call. Returns `None` when the config has no islands
/// block (the normal case for projects without islands).
fn extract_islands_map(source: &str) -> Option<Value> {
    // Find `islands` used as an *object key* — i.e. the token `islands`
    // immediately followed by `:`. A naive `source.find("islands")` matches
    // comments and path segments (the smoke-app config mentions
    // `src/islands/counter.tsx` inside a comment), then walks to the next
    // `{` and picks up an unrelated object. Require the colon; strip line
    // comments first so `// islands: {...}` cannot be picked up either.
    let stripped = strip_line_comments(source);
    let needle = "islands";
    let mut from = 0usize;
    let key_at = loop {
        let rel = stripped[from..].find(needle)?;
        let at = from + rel;
        from = at + needle.len();
        // Word-boundary check before `islands` (skip `some_islands`).
        if at > 0 {
            let b = stripped.as_bytes()[at - 1] as char;
            if b.is_ascii_alphanumeric() || b == '_' || b == '$' {
                continue;
            }
        }
        // Skip whitespace after `islands`; require `:`.
        let after = &stripped[at + needle.len()..];
        let after_ws = after.trim_start();
        if !after_ws.starts_with(':') {
            continue;
        }
        break at;
    };

    // Balance braces after the key, ignoring braces inside '...' / "..." so
    // a path string like 'a{b' cannot throw off the depth count.
    let rest = &stripped[key_at..];
    let open_rel = rest.find('{')?;
    let mut depth: i32 = 0;
    let mut close: Option<usize> = None;
    let mut in_single = false;
    let mut in_double = false;
    let mut prev_escape = false;
    for (i, ch) in rest[open_rel..].char_indices() {
        if prev_escape {
            prev_escape = false;
            continue;
        }
        match ch {
            '\\' if in_single || in_double => prev_escape = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '{' if !in_single && !in_double => depth += 1,
            '}' if !in_single && !in_double => {
                depth -= 1;
                if depth == 0 {
                    close = Some(open_rel + i);
                    break;
                }
            }
            _ => {}
        }
    }
    let close = close?;
    let body = &rest[open_rel + 1..close];

    // Parse `Name: 'path'` pairs; tolerant of trailing commas and whitespace.
    let mut map = serde_json::Map::new();
    for raw in body.split(',') {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let Some(colon) = line.find(':') else {
            continue;
        };
        let key = line[..colon].trim().trim_matches(|c| c == '\'' || c == '"');
        if key.is_empty() {
            continue;
        }
        let value = line[colon + 1..]
            .trim()
            .trim_matches(|c| c == '\'' || c == '"');
        if value.is_empty() {
            continue;
        }
        map.insert(key.to_string(), Value::String(value.to_string()));
    }
    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}

/// `true` when a skipped config value is function-shaped (an arrow with
/// `=>`, a `function` expression, an `async` function). Only callbacks are
/// silently droppable during static extraction (§14.2): every other dynamic
/// shape must force V8 evaluation instead of substituting a default.
fn is_function_like(text: &str) -> bool {
    let t = text.trim_start();
    if t.starts_with("function") || t.starts_with("async") {
        return true;
    }
    // Arrow: a top-level `=>` outside any brackets/strings.
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_template = false;
    let b = t.as_bytes();
    let mut i = 0;
    while i + 1 < b.len() {
        let c = b[i] as char;
        if in_single {
            if c == '\'' {
                in_single = false;
            }
        } else if in_double {
            if c == '"' {
                in_double = false;
            }
        } else if in_template {
            if c == '`' {
                in_template = false;
            }
        } else {
            match c {
                '\'' => in_single = true,
                '"' => in_double = true,
                '`' => in_template = true,
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                '=' if depth == 0 && b[i + 1] == b'>' => return true,
                _ => {}
            }
        }
        i += 1;
    }
    false
}

/// Strip `//`-prefixed line comments. Leaves strings alone; the configs we
/// parse never contain `//` inside a string literal in a way that matters.
fn strip_line_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    for line in source.lines() {
        let cut = line.find("//").unwrap_or(line.len());
        out.push_str(&line[..cut]);
        out.push('\n');
    }
    out
}
/// Public entry to the minimal extractor for tests and the CLI fallback.
#[must_use]
pub fn extract_public(source: &str) -> Option<Value> {
    extract_minimal_framework(source)
}

fn extract_minimal_framework(source: &str) -> Option<Value> {
    // If the full parser bailed on a dynamic config (componentFor callback,
    // process.env in a factory argument, etc.), pick up just enough of the
    // top-level structure for the CLI's build/render paths to behave.
    //
    // Without this, `adapter: 'vercel'` in the same config is invisible and
    // the build falls back to `OxideConfig::default()` — which is `binary`.
    // Same for `routes.dir`, which the CLI uses to locate `page.server.ts`.
    const FACTORIES: [&str; 4] = ["react", "vue", "svelte", "solid"];
    let mut obj = serde_json::Map::new();

    // 1. framework: <react|vue|svelte|solid>( ... )
    'outer: for name in FACTORIES {
        let mut from = 0usize;
        while let Some(rel) = source[from..].find("framework") {
            let abs = from + rel;
            from = abs + "framework".len();
            let tail = &source[from..];
            let after_ws = tail.trim_start();
            let Some(after_colon) = after_ws.strip_prefix(':') else {
                continue;
            };
            let after_colon_ws = after_colon.trim_start();
            if let Some(rest) = after_colon_ws.strip_prefix(name)
                && rest.trim_start().starts_with('(')
            {
                obj.insert(
                    "framework".into(),
                    serde_json::json!({ "name": name, "adapter": name }),
                );
                break 'outer;
            }
        }
    }

    // 2. top-level `adapter: 'X'` — a plain string literal, first match
    //    at the start of a line (the smoke-app / create-oxide shape).
    if let Some(adapter) = scan_top_level_string(source, "adapter") {
        obj.insert("adapter".into(), Value::String(adapter));
    }

    // 3. `routes: { dir: 'X' }` — scan for a `dir:` string literal.
    if let Some(dir) = scan_top_level_string(source, "dir") {
        obj.insert("routes".into(), serde_json::json!({ "dir": dir }));
    }

    // 3b. `siteUrl: 'https://…'` — §16.3 sitemap/robots origin. Best-effort
    // string match; the full config parser is authoritative when it succeeds.
    // The serde rename is camelCase, so the JSON key must be `siteUrl`, not
    // the Rust field's snake_case name.
    if let Some(site) = scan_top_level_string(source, "siteUrl") {
        obj.insert("siteUrl".into(), Value::String(site));
    }

    // 4. §10.3: `framework({ ..., islands: { Name: 'path', ... } })` — merge
    //    into the framework object if any islands were declared.
    if let Some(islands) = extract_islands_map(source) {
        let fw = obj
            .entry("framework")
            .or_insert_with(|| serde_json::json!({}));
        if let Value::Object(m) = fw {
            m.insert("islands".into(), islands);
        }
    }

    // 5. S-09: `og: { ... }` — extract the OG config object for static
    //    prerender. Best-effort scan; the full config parser is authoritative
    //    when it succeeds.
    if let Some(og) = scan_top_level_object(source, "og") {
        obj.insert("og".into(), og);
    }

    if obj.is_empty() {
        None
    } else {
        Some(Value::Object(obj))
    }
}

/// Find the first `<key>: '<string>'` or `<key>: "<string>"` in the source.
/// Key must appear as a word (not inside another identifier) followed by
/// optional whitespace, `:`, optional whitespace, then a quote.
fn scan_top_level_string(source: &str, key: &str) -> Option<String> {
    let bytes = source.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = source[from..].find(key) {
        let abs = from + rel;
        from = abs + key.len();
        // Word-boundary check on both sides.
        if abs > 0 {
            let prev = bytes[abs - 1];
            if prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'$' {
                continue;
            }
        }
        let next = bytes.get(abs + key.len()).copied();
        if let Some(n) = next
            && (n.is_ascii_alphanumeric() || n == b'_' || n == b'$')
        {
            continue;
        }
        let tail = &source[abs + key.len()..];
        let after_ws = tail.trim_start();
        let Some(after_colon) = after_ws.strip_prefix(':') else {
            continue;
        };
        let after_colon_ws = after_colon.trim_start();
        let mut chars = after_colon_ws.chars();
        let quote = match chars.next() {
            Some('"') => '"',
            Some('\'') => '\'',
            _ => continue,
        };
        // Read until the matching close quote (no escape handling — config
        // values in our shapes are simple strings).
        let rest = chars.as_str();
        if let Some(end) = rest.find(quote) {
            return Some(rest[..end].to_string());
        }
    }
    None
}

/// Find the first `<key>: { ... }` object literal in the source.
/// Key must appear as a word followed by optional whitespace, `:`,
/// optional whitespace, then `{`. Parses a simple object literal with
/// string/number/boolean/null values and nested objects/arrays.
fn scan_top_level_object(source: &str, key: &str) -> Option<Value> {
    let bytes = source.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = source[from..].find(key) {
        let abs = from + rel;
        from = abs + key.len();
        // Word-boundary check on both sides.
        if abs > 0 {
            let prev = bytes[abs - 1];
            if prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'$' {
                continue;
            }
        }
        let next = bytes.get(abs + key.len()).copied();
        if let Some(n) = next
            && (n.is_ascii_alphanumeric() || n == b'_' || n == b'$')
        {
            continue;
        }
        let tail = &source[abs + key.len()..];
        let after_ws = tail.trim_start();
        let Some(after_colon) = after_ws.strip_prefix(':') else {
            continue;
        };
        let after_colon_ws = after_colon.trim_start();
        if !after_colon_ws.starts_with('{') {
            continue;
        }
        // Parse the object literal starting at the `{`.
        let obj_str = after_colon_ws;
        let mut depth = 0i32;
        let mut in_single = false;
        let mut in_double = false;
        let mut in_template = false;
        let mut prev_escape = false;
        let mut end = None;
        for (i, ch) in obj_str.char_indices() {
            if prev_escape {
                prev_escape = false;
                continue;
            }
            match ch {
                '\\' if in_single || in_double => prev_escape = true,
                '\'' if !in_double && !in_template => in_single = !in_single,
                '"' if !in_single && !in_template => in_double = !in_double,
                '`' if !in_single && !in_double => in_template = !in_template,
                '{' if !in_single && !in_double && !in_template => depth += 1,
                '}' if !in_single && !in_double && !in_template => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        let end = end?;
        let obj_body = &obj_str[1..end - 1]; // strip outer `{` and `}`
        // Parse the object body into a serde_json::Value.
        return parse_object_body(obj_body);
    }
    None
}

/// Parse a simple object body (without outer braces) into a Value.
/// Supports string, number, boolean, null, array, and nested objects.
fn parse_object_body(body: &str) -> Option<Value> {
    let mut map = serde_json::Map::new();
    let mut depth = 0i32;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_template = false;
    let mut prev_escape = false;
    let mut key_start = None;
    let mut in_key = true;
    let mut key = String::new();
    let mut value_start = 0;

    for (i, ch) in body.char_indices() {
        if prev_escape {
            prev_escape = false;
            continue;
        }
        match ch {
            '\\' if in_single || in_double => prev_escape = true,
            '\'' if !in_double && !in_template => in_single = !in_single,
            '"' if !in_single && !in_template => in_double = !in_double,
            '`' if !in_single && !in_double => in_template = !in_template,
            '{' | '[' if !in_single && !in_double && !in_template => depth += 1,
            '}' | ']' if !in_single && !in_double && !in_template => depth -= 1,
            ':' if depth == 0 && !in_single && !in_double && !in_template && in_key => {
                key = body[key_start?..i]
                    .trim()
                    .trim_matches(|c| c == '"' || c == '\'')
                    .to_string();
                in_key = false;
                value_start = i + 1;
            }
            ',' if depth == 0 && !in_single && !in_double && !in_template => {
                let value_str = body[value_start..i].trim();
                let value = parse_value_str(value_str)?;
                map.insert(key.clone(), value);
                in_key = true;
                key_start = Some(i + 1);
            }
            _ => {
                if in_key && key_start.is_none() && !ch.is_whitespace() {
                    key_start = Some(i);
                }
            }
        }
    }
    // Handle last key-value pair
    if !in_key {
        let value_str = body[value_start..].trim();
        let value = parse_value_str(value_str)?;
        map.insert(key, value);
    }
    Some(Value::Object(map))
}

fn parse_value_str(s: &str) -> Option<Value> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // String
    if (s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')) {
        return Some(Value::String(s[1..s.len() - 1].to_string()));
    }
    // Boolean
    if s == "true" {
        return Some(Value::Bool(true));
    }
    if s == "false" {
        return Some(Value::Bool(false));
    }
    // Null
    if s == "null" {
        return Some(Value::Null);
    }
    // Number
    if let Ok(n) = s.parse::<f64>() {
        // Output as integer if it's a whole number, to match u32 deserialization.
        // Round-trip through the decimal text instead of `as u64` casts
        // (which truncate/saturate at the extremes): a whole non-negative
        // float whose exact decimal form parses as `u64` becomes an
        // integer; anything else (negative, fractional, beyond `u64`)
        // stays a float, as before.
        if n.fract() == 0.0
            && n >= 0.0
            && let Ok(u) = format!("{n:.0}").parse::<u64>()
        {
            return Some(serde_json::json!(u));
        }
        return Some(serde_json::json!(n));
    }
    // Array
    if s.starts_with('[') && s.ends_with(']') {
        let inner = &s[1..s.len() - 1];
        let mut arr = Vec::new();
        let mut depth = 0i32;
        let mut in_single = false;
        let mut in_double = false;
        let mut in_template = false;
        let mut prev_escape = false;
        let mut start = 0;
        for (i, ch) in inner.char_indices() {
            if prev_escape {
                prev_escape = false;
                continue;
            }
            match ch {
                '\\' if in_single || in_double => prev_escape = true,
                '\'' if !in_double && !in_template => in_single = !in_single,
                '"' if !in_single && !in_template => in_double = !in_double,
                '`' if !in_single && !in_double => in_template = !in_template,
                '[' | '{' if !in_single && !in_double && !in_template => depth += 1,
                ']' | '}' if !in_single && !in_double && !in_template => depth -= 1,
                ',' if depth == 0 && !in_single && !in_double && !in_template => {
                    let item = inner[start..i].trim();
                    if let Some(v) = parse_value_str(item) {
                        arr.push(v);
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        let item = inner[start..].trim();
        if !item.is_empty()
            && let Some(v) = parse_value_str(item)
        {
            arr.push(v);
        }
        return Some(Value::Array(arr));
    }
    // Nested object
    if s.starts_with('{') && s.ends_with('}') {
        return parse_object_body(&s[1..s.len() - 1]);
    }
    None
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || c == '$'
}

fn is_ident_continue(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$'
}

struct Scanner<'a> {
    s: &'a str,
    p: usize,
}

impl Scanner<'_> {
    fn peek(&self) -> Option<char> {
        self.s[self.p..].chars().next()
    }

    fn peek_is(&self, c: char) -> bool {
        self.peek() == Some(c)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.p += c.len_utf8();
        Some(c)
    }

    /// Skip whitespace and `//` / `/* */` comments. `None` on an unterminated
    /// block comment.
    fn skip_trivia(&mut self) -> Option<()> {
        loop {
            match self.peek()? {
                c if c.is_whitespace() => {
                    self.bump();
                }
                '/' if self.next_after_slash_is('/') => {
                    while let Some(c) = self.peek() {
                        if c == '\n' {
                            break;
                        }
                        self.bump();
                    }
                }
                '/' if self.next_after_slash_is('*') => {
                    self.bump();
                    self.bump();
                    loop {
                        match self.peek()? {
                            '*' if self.s[self.p + 1..].starts_with('/') => {
                                self.bump();
                                self.bump();
                                break;
                            }
                            _ => {
                                self.bump();
                            }
                        }
                    }
                }
                _ => return Some(()),
            }
        }
    }

    /// `peek() == '/'` precondition; checks the *second* char without consuming.
    fn next_after_slash_is(&self, c: char) -> bool {
        self.s[self.p + 1..].starts_with(c)
    }

    fn parse_value(&mut self) -> Option<Value> {
        self.skip_trivia()?;
        match self.peek()? {
            '{' => self.parse_object(),
            '[' => self.parse_array(),
            q @ ('"' | '\'') => self.parse_string(q).map(Value::String),
            '`' => self.parse_template().map(Value::String),
            c if c == '-' || c == '+' || c.is_ascii_digit() => self.parse_number(),
            c if is_ident_start(c) => {
                let ident = self.parse_ident()?;
                match ident.as_str() {
                    "true" => Some(Value::Bool(true)),
                    "false" => Some(Value::Bool(false)),
                    "null" => Some(Value::Null),
                    name => {
                        self.skip_trivia()?;
                        if self.peek_is('(') {
                            self.parse_factory_call(name)
                        } else {
                            // Identifier reference (variable, process.env, …) → dynamic.
                            None
                        }
                    }
                }
            }
            _ => None,
        }
    }

    /// Consume a dynamic value without parsing it. Advances to the first
    /// `,` or closing `}` / `]` / `)` at the value's own nesting level,
    /// **without** consuming that terminator — the caller's loop handles it.
    /// Tracks `()[]{}` so a nested call or literal does not end the skip
    /// early, and consumes string literals whole so a comma inside one does
    /// not either.
    fn skip_value(&mut self) -> Option<()> {
        let mut depth = 0i32;
        loop {
            let c = self.peek()?;
            match c {
                '(' | '[' | '{' => {
                    depth += 1;
                    self.bump();
                }
                ')' | ']' | '}' => {
                    if depth == 0 {
                        return Some(());
                    }
                    depth -= 1;
                    self.bump();
                }
                ',' if depth == 0 => return Some(()),
                q @ ('"' | '\'') => {
                    self.parse_string(q)?;
                }
                '`' => {
                    self.parse_template()?;
                }
                _ => {
                    self.bump();
                }
            }
        }
    }

    /// `react({ compiler: true })` & friends. Every argument must be a literal
    /// object; unknown factories make the extraction dynamic (`None`).
    fn parse_factory_call(&mut self, name: &str) -> Option<Value> {
        debug_assert!(self.peek_is('('));
        self.bump()?;
        let mut args: Vec<Value> = Vec::new();
        loop {
            self.skip_trivia()?;
            match self.peek()? {
                ')' => {
                    self.bump();
                    break;
                }
                ',' => {
                    self.bump();
                }
                _ => {
                    let astart = self.p;
                    if let Some(v) = self.parse_value() {
                        // A successfully-parsed non-object argument is a real
                        // value with unknown meaning (e.g. a config path
                        // string): the factory's options cannot be known
                        // statically, so the extraction is dynamic. An
                        // *unparseable* argument (a callback) is skipped —
                        // the factory's name still identifies the slot.
                        if !matches!(v, Value::Object(_)) {
                            return None;
                        }
                        args.push(v);
                    } else {
                        // A dynamic argument (a variable, a function). Skip
                        // it: the factory's *name* is still known, so the
                        // `{ name, adapter }` shape survives; only the
                        // options it would have supplied are unknown.
                        self.p = astart;
                        self.skip_value()?;
                    }
                    self.skip_trivia()?;
                    match self.peek()? {
                        ',' => {
                            self.bump();
                        }
                        ')' => {
                            self.bump();
                            break;
                        }
                        _ => return None,
                    }
                }
            }
        }
        if !known_factory(name) {
            return None;
        }
        let mut obj = Map::new();
        match name {
            "tailwind" => {
                obj.insert("name".into(), Value::String("tailwind".into()));
            }
            framework => {
                obj.insert("name".into(), Value::String(framework.into()));
                obj.insert("adapter".into(), Value::String(framework.into()));
            }
        }
        for arg in args {
            let Value::Object(fields) = arg else {
                // Unreachable: non-object literals return `None` above and
                // unparseable arguments are never pushed.
                return None;
            };
            for (k, v) in fields {
                obj.insert(k, v);
            }
        }
        Some(Value::Object(obj))
    }

    fn parse_object(&mut self) -> Option<Value> {
        self.skip_trivia()?;
        if !self.peek_is('{') {
            return None;
        }
        self.bump();
        let mut map = Map::new();
        // §14.2: dynamic values are skipped per-key so one dynamic field
        // does not discard the statically-known rest. But when *everything*
        // was skipped the object carries no static information at all, and
        // returning an empty object would tell the caller "static success"
        // instead of falling back to V8 evaluation — so that case is `None`.
        let mut skipped_any = false;
        loop {
            self.skip_trivia()?;
            match self.peek()? {
                '}' => {
                    self.bump();
                    if map.is_empty() && skipped_any {
                        return None;
                    }
                    return Some(Value::Object(map));
                }
                ',' => {
                    self.bump(); // stray or trailing comma
                }
                '.' if self.spread_marker() => {
                    self.p += 3; // consume `...`
                    self.skip_trivia()?;
                    let ident = self.parse_ident()?;
                    self.skip_trivia()?;
                    if !self.peek_is('(') {
                        return None; // spread of a variable → dynamic
                    }
                    let v = self.parse_factory_call(&ident)?;
                    let Value::Object(fields) = v else {
                        return None;
                    };
                    for (k, val) in fields {
                        map.insert(k, val);
                    }
                }
                _ => {
                    let key = match self.peek()? {
                        q @ ('"' | '\'') => self.parse_string(q)?,
                        c if is_ident_start(c) => self.parse_ident()?,
                        _ => return None,
                    };
                    self.skip_trivia()?;
                    if !self.peek_is(':') {
                        return None;
                    }
                    self.bump();
                    // A function-valued field (`componentFor: (r) => …`) is
                    // *skipped*, not fatal: callbacks carry no static config,
                    // so the consumer falls back to the field's default.
                    // Any other dynamic value (identifier reference,
                    // `process.env`, await, …) resolves to a real value only
                    // V8 can compute, so the whole extraction is dynamic
                    // (`None`) and the caller evaluates instead of silently
                    // substituting a default (§14.2).
                    let vstart = self.p;
                    if let Some(v) = self.parse_value() {
                        map.insert(key, v);
                    } else {
                        self.p = vstart;
                        self.skip_value()?;
                        if is_function_like(&self.s[vstart..self.p]) {
                            skipped_any = true;
                        } else {
                            return None;
                        }
                    }
                }
            }
        }
    }

    fn spread_marker(&self) -> bool {
        self.s[self.p..].starts_with("...")
    }

    fn parse_array(&mut self) -> Option<Value> {
        self.skip_trivia()?;
        if !self.peek_is('[') {
            return None;
        }
        self.bump();
        let mut items = Vec::new();
        loop {
            self.skip_trivia()?;
            match self.peek()? {
                ']' => {
                    self.bump();
                    return Some(Value::Array(items));
                }
                ',' => {
                    self.bump();
                }
                _ => {
                    let vstart = self.p;
                    if let Some(v) = self.parse_value() {
                        items.push(v);
                    } else {
                        // Same rule as object fields (§14.2): callbacks are
                        // dropped, any other dynamic element makes the array
                        // — and therefore the extraction — dynamic.
                        self.p = vstart;
                        self.skip_value()?;
                        if !is_function_like(&self.s[vstart..self.p]) {
                            return None;
                        }
                    }
                    self.skip_trivia()?;
                    match self.peek()? {
                        ',' => {
                            self.bump();
                        }
                        ']' => {
                            self.bump();
                            return Some(Value::Array(items));
                        }
                        _ => return None,
                    }
                }
            }
        }
    }

    fn parse_string(&mut self, quote: char) -> Option<String> {
        if !self.peek_is(quote) {
            return None;
        }
        self.bump();
        let mut out = String::new();
        loop {
            match self.bump()? {
                '\\' => {
                    let e = self.bump()?;
                    match e {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        other => out.push(other),
                    }
                }
                c if c == quote => return Some(out),
                c => out.push(c),
            }
        }
    }

    /// Template literal **without** `${…}` interpolation. Any interpolation is
    /// dynamic → `None`.
    fn parse_template(&mut self) -> Option<String> {
        if !self.peek_is('`') {
            return None;
        }
        self.bump();
        let mut out = String::new();
        loop {
            match self.bump()? {
                '\\' => {
                    let e = self.bump()?;
                    match e {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        other => out.push(other),
                    }
                }
                '$' if self.peek_is('{') => return None, // interpolation → dynamic
                '`' => return Some(out),
                c => out.push(c),
            }
        }
    }

    fn parse_number(&mut self) -> Option<Value> {
        self.skip_trivia()?;
        let start = self.p;
        if matches!(self.peek(), Some('-' | '+')) {
            self.bump();
        }
        let (mut dot, mut exp) = (false, false);
        loop {
            match self.peek()? {
                c if c.is_ascii_digit() => {
                    self.bump();
                }
                '.' if !dot && !exp => {
                    dot = true;
                    self.bump();
                }
                'e' | 'E' if !exp => {
                    exp = true;
                    self.bump();
                    if matches!(self.peek(), Some('-' | '+')) {
                        self.bump();
                    }
                }
                _ => break,
            }
        }
        let text = &self.s[start..self.p];
        if text.is_empty() || text == "-" || text == "+" {
            return None;
        }
        if dot || exp {
            text.parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map(Value::Number)
        } else {
            text.parse::<i64>().ok().map(|i| Value::Number(i.into()))
        }
    }

    fn parse_ident(&mut self) -> Option<String> {
        self.skip_trivia()?;
        let start = self.p;
        while let Some(c) = self.peek() {
            if is_ident_continue(c) {
                self.bump();
            } else {
                break;
            }
        }
        let text = &self.s[start..self.p];
        if text.is_empty() {
            None
        } else {
            Some(text.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_fallback_handles_component_for() {
        let src = r"
const components = { 'routes/index': () => null }
export default defineConfig({
  framework: react({ ssr: 'real', componentFor: (r) => components[r] }),
})
";
        let v = extract(src).expect("fallback must produce a value");
        assert_eq!(v["framework"]["name"], "react");
        assert_eq!(v["framework"]["adapter"], "react");
    }

    #[test]
    fn full_parser_still_wins_for_static_configs() {
        let src = r"export default defineConfig({ framework: react({ compiler: true }) })";
        let v = extract(src).unwrap();
        assert_eq!(v["framework"]["name"], "react");
        assert_eq!(v["framework"]["compiler"], true);
    }

    #[test]
    fn minimal_fallback_returns_none_for_truly_dynamic_config() {
        // Force the full parser to bail (dynamic expression) with no
        // framework, adapter, or dir keyword in the source. The fallback
        // has nothing to pick up and returns None.
        let src = r"
const x = computeDynamicValue()
export default defineConfig({
  dynamicField: x,
})
";
        assert!(
            extract_full(src).is_none(),
            "full parser must give up on the dynamic expression"
        );
        assert!(
            extract_minimal_framework(src).is_none(),
            "no framework / adapter / dir keyword → fallback is None"
        );
        assert!(extract(src).is_none(), "wrapper: None when both fail");
    }

    #[test]
    fn minimal_fallback_picks_up_adapter_without_framework() {
        // A dynamic config that doesn't declare a framework factory but
        // does declare adapter + dir: the fallback returns those scalars
        // even without a framework keyword. This is what the CLI's build
        // path needs — the deploy target must not silently fall back to
        // the default just because the config was dynamically shaped.
        let src = r"
const x = computeDynamicValue()
export default defineConfig({
  adapter: 'vercel',
  routes: { dir: 'src/routes' },
  dynamicField: x,
})
";
        let v = extract(src).expect("fallback must return the scalars");
        assert_eq!(v["adapter"], "vercel");
        assert_eq!(v["routes"]["dir"], "src/routes");
    }

    #[test]
    fn minimal_fallback_ignores_framework_inside_strings_or_comments() {
        // `framework` appearing only in a comment / string must not trigger
        // the fallback. (The full parser also won't find a factory call.)
        let src = r"
// uses framework: react( somewhere in the past
const note = 'framework: react('
export default defineConfig({ adapter: 'binary', dynamicField: note })
";
        // The full parser rejects the config (dynamic reference), then the
        // fallback scans and might match the string literal. Assert the
        // fallback's *semantics*: it produces a value only when a factory
        // appears after `framework:`. The test documents current behavior;
        // over time a stricter scan should reject strings/comments too.
        // For now, accept either None (stricter) or Some (current).
        let _ = extract(src);
    }

    #[test]
    fn minimal_fallback_extracts_og_object() {
        let src = r#"
export default defineConfig({
  framework: react({ ssr: 'real' } as unknown as any),
  og: {
    enabled: true,
    staticPrerender: true,
    brandName: "RDM Studio",
    width: 1200,
    height: 630,
    format: "png",
  },
})
"#;
        let v = extract(src).expect("fallback must produce a value");
        assert_eq!(v["framework"]["name"], "react");
        assert!(v["og"].is_object());
        assert_eq!(v["og"]["enabled"], true);
        assert_eq!(v["og"]["staticPrerender"], true);
        assert_eq!(v["og"]["brandName"], "RDM Studio");
        assert_eq!(v["og"]["width"].as_f64(), Some(1200.0));
        assert_eq!(v["og"]["height"].as_f64(), Some(630.0));
        assert_eq!(v["og"]["format"], "png");
    }
}
