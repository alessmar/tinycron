// SPDX-License-Identifier: GPL-2.0-or-later
// Script plugins: <name>.rhai files whose functions tasks call as "@name" (fn main) or "@name:job" (fn job). They run
// inside the server, on the job's thread: Rhai is memory safe, the task timeout stops a script between operations,
// and the limits below cap what a script can allocate.

use rhai::{AST, Array, Dynamic, Engine, EvalAltResult, FnAccess, Map, Scope};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub type Output = Arc<Mutex<Vec<u8>>>;

/// Exit code of a run that hit its timeout (128 + SIGKILL, as a killed process would get).
pub const TIMEOUT_CODE: i32 = 137;

fn append(out: &Output, s: &str, cap: usize) {
    let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
    let take = s.len().min(cap.saturating_sub(o.len()));
    o.extend_from_slice(&s.as_bytes()[..take]);
}

type Fallible<T> = Result<T, Box<EvalAltResult>>;

fn http(method: &str, url: &str, body: Option<&str>, headers: &Map, deadline: Instant) -> Fallible<Map> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err("timeout".into());
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false) // the script decides what a 404 means
        .timeout_global(Some(left.min(Duration::from_secs(120))))
        .user_agent("tinycron")
        .build()
        .into();
    let mut rq = ureq::http::Request::builder().method(method).uri(url);
    for (k, v) in headers {
        rq = rq.header(k.as_str(), v.to_string());
    }
    let rq = rq.body(body.unwrap_or("").to_string()).map_err(|e| format!("{method} {url}: {e}"))?;
    let mut resp = agent.run(rq).map_err(|e| format!("{method} {url}: {e}"))?;
    let mut m = Map::new();
    m.insert("status".into(), Dynamic::from(resp.status().as_u16() as i64));
    m.insert("body".into(), Dynamic::from(resp.body_mut().read_to_string().map_err(|e| format!("{method} {url}: {e}"))?));
    Ok(m)
}

/// html_select(html, css): every matching element in document order, as #{ tag, text, lines, html, attrs }. text is
/// all its text with white space collapsed; lines is one entry per text line (split at text nodes and line breaks),
/// each collapsed and non-empty; html is the inner HTML, so a script can select inside it again.
fn html_select(html: &str, selector: &str) -> Fallible<Array> {
    let sel = scraper::Selector::parse(selector).map_err(|e| format!("html_select: bad selector '{selector}': {e}"))?;
    let collapse = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let doc = scraper::Html::parse_document(html);
    Ok(doc
        .select(&sel)
        .map(|el| {
            let lines: Array = el
                .text()
                .flat_map(|t| t.split(['\r', '\n']))
                .map(collapse)
                .filter(|l| !l.is_empty())
                .map(Dynamic::from)
                .collect();
            let attrs: Map = el.value().attrs().map(|(k, v)| (k.into(), Dynamic::from(v.to_string()))).collect();
            let mut m = Map::new();
            m.insert("tag".into(), Dynamic::from(el.value().name().to_string()));
            m.insert("text".into(), Dynamic::from(collapse(&el.text().collect::<Vec<_>>().join(" "))));
            m.insert("lines".into(), Dynamic::from(lines));
            m.insert("html".into(), Dynamic::from(el.inner_html()));
            m.insert("attrs".into(), Dynamic::from(attrs));
            Dynamic::from(m)
        })
        .collect())
}

/// smtp_send(#{ host, port, user, password, from, to, subject, text, html }): see mail.rs. port defaults to 587 and
/// user to the address in from; to is a string (commas allowed) or an array of strings.
fn smtp_send(m: Map, deadline: Instant) -> Fallible<i64> {
    let get = |k: &str| m.get(k).filter(|v| !v.is_unit()).map(|v| v.to_string());
    let need = |k: &str| get(k).filter(|v| !v.is_empty()).ok_or_else(|| format!("smtp_send: {k} is required"));
    let to = match m.get("to") {
        Some(v) if v.is_array() => v.clone().into_array().unwrap_or_default().iter().map(|x| x.to_string()).collect(),
        _ => vec![need("to")?],
    };
    let mail = crate::mail::Mail {
        host: need("host")?,
        port: m.get("port").and_then(|p| p.as_int().ok()).map_or(Ok(587), u16::try_from).map_err(|_| "smtp_send: bad port")?,
        user: get("user"),
        password: need("password")?,
        from: need("from")?,
        to,
        subject: get("subject").unwrap_or_default(),
        text: get("text"),
        html: get("html"),
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err("timeout".into());
    }
    let n = crate::mail::send(&mail, left.min(Duration::from_secs(120))).map_err(|e| format!("smtp_send: {e}"))?;
    Ok(n as i64)
}

/// The engine every script runs in: print and debug go to the run log, and the host functions documented in the
/// README ("Script plugins") are registered.
fn engine(deadline: Instant, out: Output, cap: usize) -> Engine {
    let mut e = Engine::new();
    e.set_max_string_size(8 << 20).set_max_array_size(1 << 20).set_max_map_size(1 << 20);
    let o = out.clone();
    e.on_print(move |s| append(&o, &format!("{s}\n"), cap));
    e.on_debug(move |s, _, _| append(&out, &format!("{s}\n"), cap));
    e.on_progress(move |_| (Instant::now() >= deadline).then(|| Dynamic::from("timeout")));
    e.register_fn("env", |k: &str| std::env::var(k).map_or(Dynamic::UNIT, Dynamic::from));
    e.register_fn("parse_json", |s: &str| -> Fallible<Dynamic> { serde_json::from_str(s).map_err(|e| format!("parse_json: {e}").into()) });
    // Rhai's own map.to_json() escapes strings Rust-style ("\u{a0}"), which is not JSON: these exact-type versions
    // take precedence over it.
    let to_json = |v: &Dynamic| -> Fallible<String> { serde_json::to_string(v).map_err(|e| format!("to_json: {e}").into()) };
    e.register_fn("to_json", move |v: Dynamic| to_json(&v));
    e.register_fn("to_json", move |m: Map| to_json(&Dynamic::from(m)));
    e.register_fn("to_json", move |a: Array| to_json(&Dynamic::from(a)));
    e.register_fn("unix_time", || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64));
    e.register_fn("random_hex", |n: i64| -> Fallible<String> { crate::jwt::random_hex(n.clamp(0, 1024) as usize).map_err(Into::into) });
    e.register_fn("jwt_sign", |header: Map, claims: Map, key: &str| -> Fallible<String> {
        let header = serde_json::to_value(Dynamic::from_map(header)).map_err(|e| e.to_string())?;
        let claims = serde_json::to_value(Dynamic::from_map(claims)).map_err(|e| e.to_string())?;
        crate::jwt::sign(header.as_object().cloned().unwrap_or_default(), &claims, key).map_err(|e| format!("jwt_sign: {e}").into())
    });
    e.register_fn("html_select", |html: &str, selector: &str| html_select(html, selector));
    e.register_fn("url_join", |base: &str, href: &str| -> Fallible<String> {
        let base = url::Url::parse(base).map_err(|e| format!("url_join: {base}: {e}"))?;
        Ok(base.join(href).map_err(|e| format!("url_join: {href}: {e}"))?.to_string())
    });
    e.register_fn("local_time", |format: &str| crate::local_time_fmt(format));
    e.register_fn("smtp_send", move |m: Map| smtp_send(m, deadline));
    e.register_fn("http_get", move |url: &str| http("GET", url, None, &Map::new(), deadline));
    e.register_fn("http_get", move |url: &str, h: Map| http("GET", url, None, &h, deadline));
    e.register_fn("http_post", move |url: &str, body: &str| http("POST", url, Some(body), &Map::new(), deadline));
    e.register_fn("http_post", move |url: &str, body: &str, h: Map| http("POST", url, Some(body), &h, deadline));
    e
}

/// Compiles a script and checks that it defines at least one function.
pub fn compile(src: &str) -> Result<AST, String> {
    let ast = Engine::new().compile(src).map_err(|e| e.to_string())?;
    if ast.iter_functions().next().is_none() {
        return Err("the script defines no functions".into());
    }
    Ok(ast)
}

/// The functions a task can call: not private, taking no parameter or one (the arguments).
fn entry_points(ast: &AST) -> Vec<String> {
    let mut v: Vec<String> = ast
        .iter_functions()
        // closures compile to functions named anon$<hash>
        .filter(|f| f.access != FnAccess::Private && f.params.len() <= 1 && !f.name.starts_with("anon$"))
        .map(|f| f.name.to_string())
        .collect();
    v.sort();
    v.dedup();
    v
}

/// The functions a task can call in the script at path, empty when it does not compile.
pub fn functions(path: &str) -> Vec<String> {
    std::fs::read_to_string(path).ok().and_then(|s| compile(&s).ok()).map(|a| entry_points(&a)).unwrap_or_default()
}

/// Why "@name:func" cannot run from the script at path, or None.
pub fn check(path: &str, func: &str) -> Option<String> {
    let src = std::fs::read_to_string(path).map_err(|e| e.to_string());
    match src.and_then(|s| compile(&s)) {
        Err(e) => Some(format!("the plugin script does not compile: {e}")),
        Ok(ast) if !entry_points(&ast).iter().any(|f| f == func) => {
            Some(format!("the plugin script has no public function {func}(args)"))
        }
        Ok(_) => None,
    }
}

/// The innermost error: a throw or a timeout inside a function comes wrapped once per call level.
fn root(mut e: &EvalAltResult) -> &EvalAltResult {
    while let EvalAltResult::ErrorInFunctionCall(_, _, inner, _) = e {
        e = inner;
    }
    e
}

/// Runs func(args) from the script at path. Returns the exit code and whether the timeout stopped it. The return
/// value maps to the exit code: nothing or true is 0, false is 1, an integer is itself. A throw fails the run.
pub fn run(path: &str, func: &str, args: Vec<String>, deadline: Instant, out: &Output, cap: usize) -> (i32, bool) {
    let fail = |msg: String, code| {
        append(out, &format!("ERROR: {msg}\n"), cap);
        (code, false)
    };
    if let Some(why) = check(path, func) {
        return fail(why, 127);
    }
    let e = engine(deadline, out.clone(), cap);
    let Ok(ast) = std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|s| compile(&s)) else {
        return fail("the plugin script changed while starting".into(), 127);
    };
    let takes_args = ast.iter_functions().any(|f| f.name == func && f.params.len() == 1);
    let mut scope = Scope::new();
    let r = if takes_args {
        let args: Array = args.into_iter().map(Dynamic::from).collect();
        e.call_fn::<Dynamic>(&mut scope, &ast, func, (args,))
    } else {
        e.call_fn::<Dynamic>(&mut scope, &ast, func, ())
    };
    match r {
        Ok(v) if v.is_unit() => (0, false),
        Ok(v) => match (v.as_bool(), v.as_int()) {
            (Ok(b), _) => (i32::from(!b), false),
            (_, Ok(i)) => (i32::try_from(i).unwrap_or(1), false),
            _ => (0, false),
        },
        Err(err) => match root(&err) {
            EvalAltResult::ErrorTerminated(..) => (TIMEOUT_CODE, true),
            _ if Instant::now() >= deadline => (TIMEOUT_CODE, true), // an HTTP call ran into the deadline
            EvalAltResult::ErrorRuntime(v, pos) => fail(format!("{v} ({pos})"), 1),
            other => fail(other.to_string(), 1),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_points_skip_private_closures_and_multi_param() {
        let ast = compile("fn main(args) { let f = |x| x; f.call(1) } fn other() {} private fn helper() {} fn two(a, b) {}").unwrap();
        assert_eq!(entry_points(&ast), ["main", "other"]);
    }

    fn go(src: &str, func: &str, args: &[&str], secs: u64) -> (i32, bool, String) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed); // tests run in parallel
        let path = std::env::temp_dir().join(format!("tinycron-test-{}-{n}.rhai", std::process::id()));
        std::fs::write(&path, src).unwrap();
        let out: Output = Default::default();
        let deadline = Instant::now() + Duration::from_secs(secs);
        let (code, timed_out) = run(path.to_str().unwrap(), func, args.iter().map(|s| s.to_string()).collect(), deadline, &out, 1024);
        std::fs::remove_file(path).unwrap();
        let text = String::from_utf8(out.lock().unwrap().clone()).unwrap();
        (code, timed_out, text)
    }

    #[test]
    fn exit_codes_output_and_errors() {
        let src = r#"
            fn main(args) { print(`hi ${args.len()}`); }
            fn seven() { 7 }
            fn no() { false }
            fn boom() { inner() }
            fn inner() { throw "boom"; }
            fn spin() { loop {} }
            fn json() { let m = parse_json(`{"a":[1,2]}`); print(to_json(m.a)); print(to_json(#{ t: "a\u00a0b" })); print(#{ t: "a\u00a0b" }.to_json()); }
        "#;
        assert_eq!(go(src, "main", &["a", "b"], 5), (0, false, "hi 2\n".into()));
        let (code, timed_out, _) = go(src, "spin", &[], 1);
        assert!(code == TIMEOUT_CODE && timed_out);
        assert_eq!(go(src, "seven", &[], 5).0, 7);
        assert_eq!(go(src, "no", &[], 5).0, 1);
        let (code, _, text) = go(src, "boom", &[], 5);
        assert!(code == 1 && text.contains("boom"), "{text}");
        assert_eq!(go(src, "spin", &[], 1).0, TIMEOUT_CODE);
        assert_eq!(go(src, "json", &[], 5).2, "[1,2]\n{\"t\":\"a\u{a0}b\"}\n{\"t\":\"a\u{a0}b\"}\n");
        assert_eq!(go(src, "missing", &[], 5).0, 127);
        assert!(compile("not a script").is_err() && compile("let x = 1;").is_err());
    }

    #[test]
    fn html_select_and_url_join() {
        let src = r#"
            fn main() {
                for e in html_select(`<main><h2>A &amp; <em>b</em></h2><figure><a href="/x">l</a><figcaption> one<br>two &nbsp;
                    three </figcaption></figure></main>`, "h2, figcaption, a") {
                    print(e.tag + "|" + e.text + "|" + e.lines + "|" + (e.attrs.href ?? ""));
                }
                print(url_join("https://s.example/a/b/?x=1", "../c"));
                print(url_join("https://s.example/a/", "https://o.org/p?a=1&b=2"));
            }
        "#;
        let (code, _, text) = go(src, "main", &[], 5);
        assert_eq!(code, 0, "{text}");
        assert_eq!(
            text,
            "h2|A & b|[\"A &\", \"b\"]|\na|l|[\"l\"]|/x\nfigcaption|one two three|[\"one\", \"two\", \"three\"]|\n\
             https://s.example/a/c\nhttps://o.org/p?a=1&b=2\n"
        );
        let (code, _, text) = go(r#"fn main() { html_select("<p>", "p[") }"#, "main", &[], 5);
        assert!(code == 1 && text.contains("bad selector"), "{text}");
    }

    #[test]
    fn local_plugin_self_tests() {
        // Scripts kept out of the repository (local-plugins/, ignored by git) can carry a self_test function.
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/local-plugins");
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = e.path();
            let Some(src) = path.extension().is_some_and(|x| x == "rhai").then(|| std::fs::read_to_string(&path).ok()).flatten() else { continue };
            if src.contains("fn self_test(") {
                let (code, _, text) = go(&src, "self_test", &[], 10);
                assert_eq!(code, 0, "{}: {text}", path.display());
            }
        }
    }
}
