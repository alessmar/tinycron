// SPDX-License-Identifier: GPL-2.0-or-later
// Script plugins: <name>.js files, JavaScript modules whose exported functions tasks call as "@name" (main) or
// "@name:job" (job). Each run gets its own QuickJS runtime on the job's thread: no file, process or network access
// except the host functions below, a memory cap, and the task timeout stops a script between two operations.

use rquickjs::{CatchResultExt, CaughtError, Context, Ctx, Exception, Function, Module, Object, Runtime, Value};
use serde_json::{Map, Value as Json, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub type Output = Arc<Mutex<Vec<u8>>>;

/// Exit code of a run that hit its timeout (128 + SIGKILL, as a killed process would get).
pub const TIMEOUT_CODE: i32 = 137;
const MEMORY_LIMIT: usize = 64 << 20;

fn append(out: &Output, s: &str, cap: usize) {
    let mut o = out.lock().unwrap_or_else(|e| e.into_inner());
    let take = s.len().min(cap.saturating_sub(o.len()));
    o.extend_from_slice(&s.as_bytes()[..take]);
}

fn left(deadline: Instant) -> Result<Duration, String> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() { Err("timeout".into()) } else { Ok(left.min(Duration::from_secs(120))) }
}

fn text(v: &Json) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_string)
}

/// The request half of fetch(url, { method, headers, body }): see the prelude for the Response built from this.
fn fetch(url: &str, init: &Map<String, Json>, deadline: Instant) -> Result<Json, String> {
    let method = init.get("method").and_then(Json::as_str).unwrap_or("GET");
    let err = |e: &dyn std::fmt::Display| format!("fetch {method} {url}: {e}");
    let body = match init.get("body") {
        None | Some(Json::Null) => "",
        Some(Json::String(b)) => b,
        _ => return Err(err(&"body must be a string (JSON.stringify an object first)")),
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false) // like fetch, any status is a response: the script decides what a 404 means
        .timeout_global(Some(left(deadline)?))
        .user_agent("tinycron")
        .build()
        .into();
    let mut rq = ureq::http::Request::builder().method(method).uri(url);
    match init.get("headers") {
        None | Some(Json::Null) => {}
        Some(Json::Object(h)) => {
            for (k, v) in h {
                rq = rq.header(k.as_str(), text(v));
            }
        }
        _ => return Err(err(&"headers must be a plain object")),
    }
    let rq = rq.body(body.to_string()).map_err(|e| err(&e))?;
    let mut resp = agent.run(rq).map_err(|e| err(&e))?;
    let final_url = ureq::ResponseExt::get_uri(&resp).to_string();
    let mut headers = Map::new();
    for (k, v) in resp.headers() {
        let v = String::from_utf8_lossy(v.as_bytes()).into_owned();
        match headers.get_mut(k.as_str()) {
            Some(Json::String(old)) => *old = format!("{old}, {v}"), // repeated headers are joined, as in fetch
            _ => {
                headers.insert(k.as_str().to_string(), v.into());
            }
        }
    }
    let status = resp.status();
    let bytes = resp.body_mut().with_config().limit(16 << 20).read_to_vec().map_err(|e| err(&e))?;
    Ok(json!({
        "status": status.as_u16(),
        "statusText": status.canonical_reason().unwrap_or(""),
        "url": final_url,
        "headers": headers,
        "body": String::from_utf8_lossy(&bytes),
    }))
}

/// html_select(html, css): every matching element in document order, as { tag, text, lines, html, attrs }. text is
/// all its text with white space collapsed; lines is one entry per text line (split at text nodes and line breaks),
/// each collapsed and non-empty; html is the inner HTML, so a script can select inside it again.
fn html_select(html: &str, selector: &str) -> Result<Json, String> {
    let sel = scraper::Selector::parse(selector).map_err(|e| format!("html_select: bad selector '{selector}': {e}"))?;
    let collapse = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let doc = scraper::Html::parse_document(html);
    Ok(doc
        .select(&sel)
        .map(|el| {
            let lines: Vec<String> = el.text().flat_map(|t| t.split(['\r', '\n'])).map(collapse).filter(|l| !l.is_empty()).collect();
            let attrs: Map<String, Json> = el.value().attrs().map(|(k, v)| (k.to_string(), v.into())).collect();
            json!({
                "tag": el.value().name(),
                "text": collapse(&el.text().collect::<Vec<_>>().join(" ")),
                "lines": lines,
                "html": el.inner_html(),
                "attrs": attrs,
            })
        })
        .collect())
}

/// smtp_send({ host, port, user, password, from, to, subject, text, html }): see mail.rs. port defaults to 587 and
/// user to the address in from; to is a string (commas allowed) or an array of strings.
fn smtp_send(m: &Map<String, Json>, deadline: Instant) -> Result<Json, String> {
    let get = |k: &str| m.get(k).filter(|v| !v.is_null()).map(text);
    let need = |k: &str| get(k).filter(|v| !v.is_empty()).ok_or_else(|| format!("smtp_send: {k} is required"));
    let to = match m.get("to") {
        Some(Json::Array(a)) => a.iter().map(text).collect(),
        _ => vec![need("to")?],
    };
    let port = match m.get("port") {
        None | Some(Json::Null) => 587,
        Some(p) => p.as_u64().and_then(|p| u16::try_from(p).ok()).ok_or("smtp_send: bad port")?,
    };
    let mail = crate::mail::Mail {
        host: need("host")?,
        port,
        user: get("user"),
        password: need("password")?,
        from: need("from")?,
        to,
        subject: get("subject").unwrap_or_default(),
        text: get("text"),
        html: get("html"),
    };
    crate::mail::send(&mail, left(deadline)?).map(Json::from).map_err(|e| format!("smtp_send: {e}"))
}

/// The host functions documented in the README ("Plugins"), called with their arguments as JSON values.
fn host(name: &str, a: &[Json], deadline: Instant) -> Result<Json, String> {
    let s = |i: usize| a.get(i).and_then(Json::as_str).ok_or_else(|| format!("{name}: argument {} must be a string", i + 1));
    let obj = |i: usize| match a.get(i) {
        None | Some(Json::Null) => Ok(Map::new()),
        Some(Json::Object(m)) => Ok(m.clone()),
        _ => Err(format!("{name}: argument {} must be an object", i + 1)),
    };
    match name {
        "env" => Ok(std::env::var(s(0)?).map_or(Json::Null, Json::from)),
        "random_hex" => crate::jwt::random_hex(a.first().and_then(Json::as_u64).unwrap_or(0).min(1024) as usize).map(Json::from),
        "jwt_sign" => crate::jwt::sign(obj(0)?, &Json::Object(obj(1)?), s(2)?).map(Json::from).map_err(|e| format!("jwt_sign: {e}")),
        "html_select" => html_select(s(0)?, s(1)?),
        "url_join" => {
            let (base, href) = (s(0)?, s(1)?);
            let base = url::Url::parse(base).map_err(|e| format!("url_join: {base}: {e}"))?;
            Ok(base.join(href).map_err(|e| format!("url_join: {href}: {e}"))?.to_string().into())
        }
        "smtp_send" => smtp_send(&obj(0)?, deadline),
        "fetch" => fetch(s(0)?, &obj(1)?, deadline),
        _ => Err(format!("{name}: no such function")),
    }
}

// Every host function goes through __host(name, json_args), which returns its result as JSON.
const PRELUDE: &str = r#"(() => {
    const host = globalThis.__host, out = globalThis.__print;
    delete globalThis.__host; delete globalThis.__print;
    const show = (x) => (typeof x === "object" && x !== null ? JSON.stringify(x) : String(x));
    globalThis.print = (...a) => out(a.map(show).join(" "));
    globalThis.console = { log: print, info: print, warn: print, error: print, debug: print };
    const call = (n, ...a) => JSON.parse(host(n, JSON.stringify(a)));
    for (const n of ["env", "random_hex", "jwt_sign", "html_select", "url_join", "smtp_send"]) {
        globalThis[n] = (...a) => call(n, ...a);
    }
    // A subset of the standard fetch: the request itself runs synchronously on the run's thread.
    globalThis.fetch = async (url, init = {}) => {
        const r = call("fetch", String(url), { method: String(init.method ?? "GET").toUpperCase(),
                                               headers: init.headers ?? null, body: init.body ?? null });
        const h = r.headers, used = { body: false };
        const read = () => {
            if (used.body) throw new TypeError("body already read");
            used.body = true;
            return r.body;
        };
        return {
            ok: r.status >= 200 && r.status < 300, status: r.status, statusText: r.statusText, url: r.url,
            headers: { get: (n) => h[String(n).toLowerCase()] ?? null, has: (n) => String(n).toLowerCase() in h,
                       forEach: (f) => Object.entries(h).forEach(([k, v]) => f(v, k)) },
            get bodyUsed() { return used.body; },
            text: async () => read(),
            json: async () => JSON.parse(read()),
        };
    };
})();"#;

type Live = (Instant, Output, usize);

/// What a script threw, for the run log: the message and where it came from.
fn describe(e: CaughtError) -> String {
    match e {
        CaughtError::Exception(x) => {
            let msg = x.message().unwrap_or_default();
            match x.stack().filter(|s| !s.trim().is_empty()) {
                Some(stack) => format!("{msg}\n{}", stack.trim_end()),
                None => msg,
            }
        }
        // QuickJS throws null when it cannot allocate the error itself
        CaughtError::Value(v) if v.is_null() => format!("out of memory (a script may use {} MB), or the script threw null", MEMORY_LIMIT >> 20),
        CaughtError::Value(v) => v.as_string().and_then(|s| s.to_string().ok()).unwrap_or_else(|| format!("the script threw {v:?}")),
        CaughtError::Error(e) => e.to_string(),
    }
}

/// Loads the script at path as a module. Host functions only work when live: listing a script's functions runs its
/// top level too, and that must not send mail.
fn load<'js>(ctx: &Ctx<'js>, path: &str, src: &str, live: Option<Live>) -> Result<Object<'js>, String> {
    let made = match live {
        Some((deadline, out, cap)) => Function::new(ctx.clone(), move |s: String| append(&out, &format!("{s}\n"), cap)).and_then(|p| {
            let call = Function::new(ctx.clone(), move |ctx: Ctx<'_>, name: String, a: String| -> rquickjs::Result<String> {
                let a: Vec<Json> = serde_json::from_str(&a).unwrap_or_default();
                host(&name, &a, deadline).map(|v| v.to_string()).map_err(|e| Exception::throw_message(&ctx, &e))
            })?;
            Ok((p, call))
        }),
        None => Function::new(ctx.clone(), |_: String| ()).and_then(|p| {
            let call = Function::new(ctx.clone(), |ctx: Ctx<'_>, name: String, _: String| -> rquickjs::Result<String> {
                Err(Exception::throw_message(&ctx, &format!("{name}() cannot run at the top level of a script, only inside a function")))
            })?;
            Ok((p, call))
        }),
    };
    let (print, call) = made.map_err(|e| e.to_string())?;
    let g = ctx.globals();
    g.set("__print", print).and_then(|_| g.set("__host", call)).map_err(|e| e.to_string())?;
    ctx.eval::<(), _>(PRELUDE).catch(ctx).map_err(describe)?;
    let (m, done) = Module::declare(ctx.clone(), path, src).and_then(|m| m.eval()).catch(ctx).map_err(describe)?;
    done.finish::<()>().catch(ctx).map_err(describe)?;
    m.namespace().catch(ctx).map_err(describe)
}

/// The functions a task can call: exported, taking no parameter or one (the arguments).
fn entry_points(ns: &Object) -> Vec<String> {
    let mut v: Vec<String> = ns
        .keys::<String>()
        .flatten()
        .filter(|k| ns.get::<_, Function>(k.as_str()).is_ok_and(|f| f.get::<_, u32>("length").is_ok_and(|n| n <= 1)))
        .collect();
    v.sort();
    v
}

/// A runtime for one script: capped memory and stack, interrupted at the deadline.
fn runtime(deadline: Instant) -> Result<(Runtime, Context), String> {
    let rt = Runtime::new().map_err(|e| e.to_string())?;
    rt.set_memory_limit(MEMORY_LIMIT);
    rt.set_max_stack_size(1 << 20);
    rt.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    let ctx = Context::full(&rt).map_err(|e| e.to_string())?;
    Ok((rt, ctx))
}

/// Loads a script without its host functions and returns the functions a task can call: an error when it does not
/// load or exports none.
pub fn compile(src: &str) -> Result<Vec<String>, String> {
    let (_rt, ctx) = runtime(Instant::now() + Duration::from_secs(2))?;
    let fns = ctx.with(|ctx| load(&ctx, "plugin.js", src, None).map(|ns| entry_points(&ns)))?;
    if fns.is_empty() {
        return Err("the script exports no function (write export function main(args) { ... })".into());
    }
    Ok(fns)
}

/// The functions a task can call in the script at path, empty when it does not load.
pub fn functions(path: &str) -> Vec<String> {
    std::fs::read_to_string(path).ok().and_then(|s| compile(&s).ok()).unwrap_or_default()
}

/// Why "@name:func" cannot run from the script at path, or None.
pub fn check(path: &str, func: &str) -> Option<String> {
    match std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|s| compile(&s)) {
        Err(e) => Some(format!("the plugin script does not load: {e}")),
        Ok(fns) if !fns.iter().any(|f| f == func) => Some(format!("the plugin script exports no function {func}(args)")),
        Ok(_) => None,
    }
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
    let Ok(src) = std::fs::read_to_string(path) else { return fail("the plugin script changed while starting".into(), 127) };
    let (_rt, ctx) = match runtime(deadline) {
        Ok(r) => r,
        Err(e) => return fail(e, 1),
    };
    let r = ctx.with(|ctx| -> Result<i32, String> {
        let ns = load(&ctx, path, &src, Some((deadline, out.clone(), cap)))?;
        let f: Function = ns.get(func).map_err(|e| e.to_string())?;
        let mut v: Value = f.call((args,)).catch(&ctx).map_err(describe)?;
        if let Some(p) = v.as_promise() {
            v = p.finish::<Value>().catch(&ctx).map_err(describe)?; // an async function
        }
        Ok(match (v.as_bool(), v.as_int(), v.as_float()) {
            (Some(b), _, _) => i32::from(!b),
            (_, Some(i), _) => i,
            (_, _, Some(f)) if f.fract() == 0.0 => f as i32,
            _ => 0,
        })
    });
    match r {
        Ok(code) => (code, false),
        Err(_) if Instant::now() >= deadline => (TIMEOUT_CODE, true), // interrupted, or an HTTP call ran into it
        Err(e) => fail(e, 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exported_functions_with_at_most_one_parameter_are_entry_points() {
        let src = "export function main(args) {} export const other = () => 1; function helper() {} export function two(a, b) {} export const n = 3;";
        assert_eq!(compile(src).unwrap(), ["main", "other"]);
        assert!(compile("function main() {}").unwrap_err().contains("exports no function"));
        assert!(compile("export function main( {").is_err());
        assert!(compile("print(env('X')); export function main() {}").unwrap_err().contains("top level"));
    }

    fn go(src: &str, func: &str, args: &[&str], secs: u64) -> (i32, bool, String) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed); // tests run in parallel
        let path = std::env::temp_dir().join(format!("tinycron-test-{}-{n}.js", std::process::id()));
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
            export function main(args) { print(`hi ${args.length}`, { a: [1] }); console.log("x", null); }
            export function seven() { return 7; }
            export function no() { return false; }
            export function boom() { inner(); }
            function inner() { throw new Error("boom"); }
            export function spin() { for (;;) {} }
            export function hog() { const a = []; for (;;) a.push("x".repeat(1000) + a.length); }
            export async function later() { return 3; }
            export function unset() { return env("TINYCRON_SURELY_NOT_SET") === null; }
        "#;
        assert_eq!(go(src, "main", &["a", "b"], 5), (0, false, "hi 2 {\"a\":[1]}\nx null\n".into()));
        let (code, timed_out, _) = go(src, "spin", &[], 1);
        assert!(code == TIMEOUT_CODE && timed_out);
        assert_eq!(go(src, "seven", &[], 5).0, 7);
        assert_eq!(go(src, "no", &[], 5).0, 1);
        assert_eq!(go(src, "later", &[], 5).0, 3);
        assert_eq!(go(src, "unset", &[], 5).0, 0);
        let (code, _, text) = go(src, "boom", &[], 5);
        assert!(code == 1 && text.contains("boom"), "{text}");
        let (code, _, text) = go(src, "hog", &[], 20);
        assert!(code == 1 && text.contains("memory"), "{text}");
        assert_eq!(go(src, "missing", &[], 5).0, 127);
    }

    #[test]
    fn no_file_or_process_access() {
        let src = r#"export function main() { print(typeof require, typeof process, typeof std, typeof os, typeof fetch); }"#;
        assert_eq!(go(src, "main", &[], 5).2, "undefined undefined undefined undefined function\n");
        let (code, _, text) = go("import * as os from 'os'; export function main() {}", "main", &[], 5);
        assert!(code == 127 && text.contains("does not load"), "{text}");
    }

    /// Serves n requests: /echo answers 201 with the method, the X-Echo header and the body as JSON, anything else 404.
    fn serve(n: usize) -> u16 {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in l.incoming().take(n) {
                let mut c = c.unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let (head, body) = loop {
                    let k = c.read(&mut buf).unwrap();
                    req.extend_from_slice(&buf[..k]);
                    let t = String::from_utf8_lossy(&req).to_string();
                    if let Some((head, body)) = t.split_once("\r\n\r\n") {
                        let len = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length: ").map(|v| v.parse().unwrap())).unwrap_or(0);
                        if body.len() >= len || k == 0 {
                            break (head.to_string(), body.to_string());
                        }
                    }
                };
                let echo = head.lines().find_map(|l| l.strip_prefix("x-echo: ").or(l.strip_prefix("X-Echo: "))).unwrap_or("");
                let method = head.split(' ').next().unwrap_or("");
                let (status, out) = if head.contains(" /echo ") {
                    ("201 Created", json!({ "method": method, "echo": echo, "body": body }).to_string())
                } else {
                    ("404 Not Found", "{}".into())
                };
                write!(c, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nX-A: 1\r\nX-A: 2\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len()).unwrap();
            }
        });
        port
    }

    #[test]
    fn fetch_subset() {
        let port = serve(2);
        let src = r#"
            export async function main() {
                const base = "http://127.0.0.1:PORT";
                const r = await fetch(base + "/echo", { method: "post", headers: { "X-Echo": "hi" }, body: JSON.stringify({ a: 1 }) });
                print(r.ok, r.status, r.statusText, r.headers.get("X-A"), r.headers.get("content-type"), r.headers.get("nope"), r.url);
                const j = await r.json();
                print(j.method, j.echo, j.body, r.bodyUsed);
                try { await r.text(); } catch (e) { print(e.message); }
                const n = await fetch(base + "/missing");
                print(n.ok, n.status, n.statusText);
                try { await fetch(base, { body: {} }); } catch (e) { print(e.message.includes("body must be a string")); }
            }
        "#
        .replace("PORT", &port.to_string());
        let (code, _, text) = go(&src, "main", &[], 10);
        assert_eq!(code, 0, "{text}");
        assert_eq!(
            text,
            format!(
                "true 201 Created 1, 2 application/json null http://127.0.0.1:{port}/echo\nPOST hi {{\"a\":1}} true\n\
                 body already read\nfalse 404 Not Found\ntrue\n"
            )
        );
    }

    #[test]
    fn html_select_and_url_join() {
        let src = r#"
            export function main() {
                for (const e of html_select(`<main><h2>A &amp; <em>b</em></h2><figure><a href="/x">l</a><figcaption> one<br>two &nbsp;
                    three </figcaption></figure></main>`, "h2, figcaption, a")) {
                    print(e.tag + "|" + e.text + "|" + JSON.stringify(e.lines) + "|" + (e.attrs.href ?? ""));
                }
                print(url_join("https://s.example/a/b/?x=1", "../c"));
                print(url_join("https://s.example/a/", "https://o.org/p?a=1&b=2"));
            }
        "#;
        let (code, _, text) = go(src, "main", &[], 5);
        assert_eq!(code, 0, "{text}");
        assert_eq!(
            text,
            "h2|A & b|[\"A &\",\"b\"]|\na|l|[\"l\"]|/x\nfigcaption|one two three|[\"one\",\"two\",\"three\"]|\n\
             https://s.example/a/c\nhttps://o.org/p?a=1&b=2\n"
        );
        let (code, _, text) = go(r#"export function main() { html_select("<p>", "p[") }"#, "main", &[], 5);
        assert!(code == 1 && text.contains("bad selector"), "{text}");
    }

    #[test]
    fn local_plugin_self_tests() {
        // Scripts kept out of the repository (local-plugins/, ignored by git) can export a self_test function.
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/local-plugins");
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = e.path();
            let Some(src) = path.extension().is_some_and(|x| x == "js").then(|| std::fs::read_to_string(&path).ok()).flatten() else { continue };
            if src.contains("function self_test(") {
                let (code, _, text) = go(&src, "self_test", &[], 10);
                assert_eq!(code, 0, "{}: {text}", path.display());
            }
        }
    }
}
