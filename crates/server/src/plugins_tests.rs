//! `/api/v1/plugins` over a real socket: install, list, off, remove, and every refusal with
//! its status and our error shape.

use std::io::Write;

use reqwest::StatusCode;
use serde_json::{Value, json};

use super::*;

const FX: &str = "fn effect(uv: vec2<f32>) -> vec4<f32> { let c = pic(uv); return vec4<f32>(1.0 - c.rgb, c.a); }";

struct Running {
    base: String,
    token: String,
    client: reqwest::Client,
    _engine: Engine,
    _dir: tempfile::TempDir,
}

impl Running {
    fn url(&self, path: &str) -> String {
        format!("{}/api/v1{path}", self.base)
    }
    async fn get(&self, path: &str) -> reqwest::Response {
        self.client.get(self.url(path)).bearer_auth(&self.token).send().await.unwrap()
    }
    async fn put(&self, path: &str, body: Value) -> reqwest::Response {
        self.client.put(self.url(path)).bearer_auth(&self.token).json(&body).send().await.unwrap()
    }
    async fn delete(&self, path: &str) -> reqwest::Response {
        self.client.delete(self.url(path)).bearer_auth(&self.token).send().await.unwrap()
    }
    async fn upload(&self, bytes: Vec<u8>) -> reqwest::Response {
        let form = reqwest::multipart::Form::new()
            .part("file", reqwest::multipart::Part::bytes(bytes).file_name("plugin.zip"));
        self.client.post(self.url("/plugins")).bearer_auth(&self.token).multipart(form).send().await.unwrap()
    }
}

async fn start() -> Running {
    let dir = tempfile::tempdir().unwrap();
    let engine =
        Engine::start_with_secrets(dir.path(), std::sync::Arc::new(ferrocast_secrets::MemorySecrets::default()))
            .await
            .unwrap();
    let server = serve(engine.clone(), ServeOptions { port: 0, lan: false, dev_origins: vec![] }).await.unwrap();
    Running {
        base: server.base_url(),
        token: server.sessions.desktop_token().to_string(),
        client: reqwest::Client::new(),
        _engine: engine,
        _dir: dir,
    }
}

fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        for (name, data) in entries {
            zip.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }
    buf.into_inner()
}

fn plugin(id: &str, effect: &str) -> Vec<u8> {
    let m = json!({ "id": id, "name": "Invert", "version": "1.0.0", "author": "Ana", "kind": "effect", "effect": "effect.wgsl" });
    zip_of(&[("plugin.json", m.to_string().as_bytes()), ("effect.wgsl", effect.as_bytes())])
}

async fn code(res: reqwest::Response) -> (StatusCode, String) {
    let status = res.status();
    let v: Value = res.json().await.unwrap_or(Value::Null);
    assert!(v["error"]["message"].is_string(), "{status}: not our error shape: {v}");
    assert!(v["error"]["hint"].is_string() || v["error"]["hint"].is_null());
    (status, v["error"]["code"].as_str().unwrap_or("").to_string())
}

#[tokio::test]
async fn a_plugin_installs_lists_turns_off_and_goes() {
    let s = start().await;
    assert_eq!(s.get("/plugins").await.json::<Value>().await.unwrap(), json!([]));
    let res = s.upload(plugin("com.ana.invert", FX)).await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let p: Value = res.json().await.unwrap();
    assert_eq!(
        (p["id"].as_str(), p["on"].as_bool(), p["problem"].is_null()),
        (Some("com.ana.invert"), Some(true), true)
    );
    let list: Value = s.get("/plugins").await.json().await.unwrap();
    assert_eq!(list.as_array().map(Vec::len), Some(1));
    let off: Value = s.put("/plugins/com.ana.invert", json!({ "on": false })).await.json().await.unwrap();
    assert_eq!(off["on"], json!(false));
    assert_eq!(s.delete("/plugins/com.ana.invert").await.status(), StatusCode::NO_CONTENT);
    assert_eq!(s.get("/plugins").await.json::<Value>().await.unwrap(), json!([]));
}

#[tokio::test]
async fn every_refusal_has_its_status_and_says_why() {
    let s = start().await;
    // Not a form at all.
    let res = s.client.post(s.url("/plugins")).bearer_auth(&s.token).json(&json!({})).send().await.unwrap();
    assert_eq!(code(res).await.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    // Empty, too big, not a zip, a broken effect.
    assert_eq!(code(s.upload(Vec::new()).await).await.0, StatusCode::BAD_REQUEST);
    let big = vec![0u8; ferrocast_engine::plugins::MAX_ZIP as usize + 1];
    assert_eq!(code(s.upload(big).await).await, (StatusCode::PAYLOAD_TOO_LARGE, "plugin_too_big".into()));
    assert_eq!(
        code(s.upload(b"hello".to_vec()).await).await,
        (StatusCode::UNSUPPORTED_MEDIA_TYPE, "plugin_not_a_plugin".into())
    );
    let broken = plugin("com.ana.broken", "fn effect(uv: vec2<f32>) -> vec4<f32> { return nope; }");
    assert_eq!(code(s.upload(broken).await).await, (StatusCode::UNPROCESSABLE_ENTITY, "plugin_effect_broken".into()));
    // A program inside is refused by its type.
    let m = json!({ "id": "com.ana.x", "name": "X", "version": "1", "kind": "effect", "effect": "effect.wgsl" });
    let evil = zip_of(&[("plugin.json", m.to_string().as_bytes()), ("effect.wgsl", FX.as_bytes()), ("run.exe", b"MZ")]);
    assert_eq!(code(s.upload(evil).await).await, (StatusCode::UNSUPPORTED_MEDIA_TYPE, "plugin_file_type".into()));
    // Unknown plugins, and a body that isn't { on }.
    assert_eq!(code(s.put("/plugins/nope.nope", json!({ "on": true })).await).await.0, StatusCode::NOT_FOUND);
    assert_eq!(code(s.delete("/plugins/nope.nope").await).await.0, StatusCode::NOT_FOUND);
    assert_eq!(s.put("/plugins/nope.nope", json!({ "on": "yes" })).await.status(), StatusCode::BAD_REQUEST);
    // Nothing got in.
    assert_eq!(s.get("/plugins").await.json::<Value>().await.unwrap(), json!([]));
}

/// A panel's page on its own (not the frame's srcdoc, which the dashboard's policy kept from
/// running scripts): its inline code may run, nothing else loads, only the dashboard frames it.
#[tokio::test]
async fn a_panel_is_a_page_of_its_own() {
    let s = start().await;
    let m = json!({ "id": "com.ana.panel", "name": "Buttons", "version": "1.0.0", "kind": "panel", "panel": "panel.html", "actions": ["scene"] });
    let html = b"<button onclick=\"parent.postMessage({type:'act',step:{type:'scene',name:'A'}},'*')\">A</button><script>1</script>";
    let z = zip_of(&[("plugin.json", m.to_string().as_bytes()), ("panel.html", html)]);
    assert_eq!(s.upload(z).await.status(), StatusCode::CREATED);
    let page = s.client.get(format!("{}/plugin-panel/com.ana.panel", s.base)).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let csp = page.headers().get("content-security-policy").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    for want in ["script-src 'unsafe-inline'", "default-src 'none'", "frame-ancestors 'self'", "sandbox allow-scripts"]
    {
        assert!(csp.contains(want), "{want} in {csp}");
    }
    assert!(page.headers()["content-type"].to_str().unwrap().starts_with("text/html"));
    assert!(page.text().await.unwrap().contains("<button onclick="));
    // Off, or not a panel: no page.
    s.put("/plugins/com.ana.panel", json!({ "on": false })).await;
    let off = s.client.get(format!("{}/plugin-panel/com.ana.panel", s.base)).send().await.unwrap();
    assert!(off.status().is_client_error());
    let none = s.client.get(format!("{}/plugin-panel/nope.nope", s.base)).send().await.unwrap();
    assert_eq!(none.status(), StatusCode::NOT_FOUND);
}

/// Custom alert sandbox page sets strict CSP (no connect-src, sandbox allow-scripts, no allow-same-origin).
#[tokio::test]
async fn alert_sandbox_page_enforces_strict_csp() {
    let s = start().await;
    let page = s.client.get(format!("{}/alert-sandbox", s.base)).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let csp = page.headers().get("content-security-policy").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    for want in [
        "default-src 'none'",
        "connect-src 'none'",
        "form-action 'none'",
        "base-uri 'none'",
        "frame-ancestors 'self'",
        "sandbox allow-scripts",
    ] {
        assert!(csp.contains(want), "{want} in {csp}");
    }
    assert!(!csp.contains("allow-same-origin"), "must never allow-same-origin: {csp}");
    assert!(!csp.contains("img-src *"), "must restrict asset hosts: {csp}");
    assert_eq!(page.headers().get("x-content-type-options").and_then(|v| v.to_str().ok()), Some("nosniff"));
    assert_eq!(page.headers().get("referrer-policy").and_then(|v| v.to_str().ok()), Some("no-referrer"));
}

/// Only the bootstrap may run in the custom alert frame: a per-response nonce, never
/// 'unsafe-inline' for scripts, so an inline handler in a saved template is inert.
#[tokio::test]
async fn alert_sandbox_only_runs_its_own_bootstrap() {
    let s = start().await;
    let get = || async {
        let page = s.client.get(format!("{}/alert-sandbox?origin=http://127.0.0.1:1", s.base)).send().await.unwrap();
        let csp = page.headers().get("content-security-policy").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        (csp, page.text().await.unwrap())
    };
    let (csp, html) = get().await;
    let script_src = csp.split(';').map(str::trim).find(|d| d.starts_with("script-src")).unwrap_or("");
    assert!(!script_src.contains("unsafe-inline"), "scripts: {script_src}");
    assert!(!csp.contains("media-src"), "no sound from the frame: {csp}");
    let nonce = script_src.split("'nonce-").nth(1).and_then(|r| r.split('\'').next()).unwrap_or("");
    assert!(nonce.len() >= 16, "a nonce: {script_src}");
    assert!(html.contains(&format!("<script nonce=\"{nonce}\">")), "the script carries it");
    assert_eq!(html.matches("<script").count(), 1, "one script only");
    for defence in ["BANNED_TAGS", "DOMParser", "PARENT"] {
        assert!(html.contains(defence), "the sanitising bootstrap is served: {defence}");
    }
    assert!(!html.contains("createContextualFragment"));
    let (csp2, _) = get().await;
    assert_ne!(csp, csp2, "a fresh nonce for every load");
}

/// The catalog before the owner's key is in the app: closed, said plainly (503 with a hint), and
/// nothing can be installed from it.
#[tokio::test]
async fn the_catalog_is_closed_without_its_key() {
    // A build without the catalog key (nothing is fetched: the key is checked first).
    ferrocast_engine::plugin_catalog::set_source(ferrocast_engine::plugin_catalog::Source {
        url: "http://127.0.0.1:9/catalog.json".into(),
        keys: Vec::new(),
        local: true,
    });
    let s = start().await;
    let r = s.client.get(format!("{}/api/v1/plugins/catalog", s.base)).bearer_auth(&s.token).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"]["code"], "catalog_not_open");
    assert!(body["error"]["hint"].as_str().is_some_and(|h| !h.is_empty()));
    let r = s
        .client
        .post(format!("{}/api/v1/plugins/catalog/install", s.base))
        .bearer_auth(&s.token)
        .json(&json!({ "id": "com.ana.invert" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(s.get("/plugins").await.json::<Value>().await.unwrap().as_array().is_some_and(|a| a.is_empty()));
}

/// Custom alert sandbox CSS canonicalizes comments and escapes before checking rules/fetches and drops bad blocks at render time.
#[test]
fn alert_sandbox_bootstrap_css_checks_and_drops_disallowed_blocks() {
    if std::process::Command::new("node").arg("--version").output().is_err() {
        return;
    }
    let bootstrap = include_str!("../assets/alert-sandbox-bootstrap.js");
    let probe = r#"
const fs = require('node:fs');
const src = fs.readFileSync(0, 'utf8');
const start = src.indexOf('function isHexDigit');
const end = src.indexOf('function fillTokens');
if (start === -1 || end === -1) throw new Error('missing CSS sanitizer block');
const MAX_CSS = 80000;
const BANNED_TAGS = { script: 1 };
const BANNED_ATTRS = { srcdoc: 1 };
const CSS_VALUE_ATTRS = {
  mask: 1,
  'mask-image': 1,
  filter: 1,
  'clip-path': 1,
  fill: 1,
  stroke: 1,
  marker: 1,
  'marker-start': 1,
  'marker-mid': 1,
  'marker-end': 1,
  cursor: 1,
  'shape-outside': 1,
  'offset-path': 1,
  color: 1,
  'stop-color': 1,
  'flood-color': 1,
  'lighting-color': 1,
};
const URL_ATTRS = { href: 1, src: 1 };
const HOSTS = ['cdn.discordapp.com'];
const fnBody =
  src.slice(start, end) +
  '\nreturn { stripCssComments, decodeCssEscapes, canonicalizeCss, checkAndCanonicalizeCss, sanitize };';
const {
  stripCssComments,
  decodeCssEscapes,
  canonicalizeCss,
  checkAndCanonicalizeCss,
  sanitize,
} = new Function(
  'MAX_CSS', 'BANNED_TAGS', 'BANNED_ATTRS', 'CSS_VALUE_ATTRS', 'URL_ATTRS', 'HOSTS', fnBody
)(MAX_CSS, BANNED_TAGS, BANNED_ATTRS, CSS_VALUE_ATTRS, URL_ATTRS, HOSTS);

function assertNoUnsafeOutput(label, input, out) {
  if (out === null) return;
  const l = out.toLowerCase();
  // Only the four string escapes (\\A , \\22 , \\27 , \\5C ) may remain.
  if (l.includes('evil.test') || l.includes('/*') || out.replace(/\\(?:A|22|27|5C) /g, '').includes('\\')) {
    throw new Error(`${label} kept unsafe marker for ${input} => ${out}`);
  }
  let at = l.indexOf('url(');
  while (at !== -1) {
    const inner = l.slice(at + 4).replace(/^[ \t\n\r\f]+/, '').replace(/^["']/, '');
    if (!inner.startsWith('data:image/')) {
      throw new Error(`${label} kept non-data:image url( for ${input} => ${out}`);
    }
    at = l.indexOf('url(', at + 4);
  }
}

// All attack payloads: after canonicalization they must be rejected or leave no url( to an outside host.
const attackPayloads = [
  // Round-1 payloads
  "body{content:'/*';background:url('https://evil.test/ping.png');content:'*/'}",
  'body{content:"/*";background:url("https://evil.test/ping.png");content:"*/"}',
  'body{background:url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png)*/}',
  'body{background:url(data:image/png;base64,AAA /* ) ; background: url(https://evil.test/ping.png) */)}',
  "body{content:'a\r';/*';background:url('https://evil.test/ping.png');content:'*/'}",
  'body{background:\\75rl(data:image/png;base64,AA/*);background:url(https://evil.test/p)/* */}',
  'body{background:u\\72l(data:image/png;base64,AA/*);background:url(https://evil.test/p)/* */}',
  'body{x:\\/*;background:url(https://evil.test/ping.png);y:*/}',
  'body{x:#url(data:image/png;base64,AAA")/*");background:url(https://evil.test/ping.png);y:/**/}',
  'body{x:@url(data:image/png;base64,AAA")/*");background:url(https://evil.test/ping.png);y:/**/}',
  // Round-2 payloads
  'body{x:<!--url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);y:*/)}',
  '<!--url(data:image/png;base64,AAA/*){}body{background:url(https://evil.test/ping.png)}a{x:*/}',
  'body{x:\u00a0url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);y:*/)}',
  'body{x:\u00a9url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);y:*/)}',
  'body{content:"\\61\n/*";background:url(https://evil.test/ping.png);content:"*/"}',
  'body{content:"\\a\n/*";background:url(https://evil.test/ping.png);content:"*/"}',
  'body{content:"\\61\r/*";background:url(https://evil.test/ping.png);content:"*/"}',
  'body{content:"\\61\r\n/*";background:url(https://evil.test/ping.png);content:"*/"}',
  'body{content:"\\61\x0c/*";background:url(https://evil.test/ping.png);content:"*/"}',
  'body{x:\\\\/*;background:url(https://evil.test/ping.png);y:*/}',
];
for (const c of attackPayloads) {
  assertNoUnsafeOutput('attackPayload', c, checkAndCanonicalizeCss(c, true));
}

// Cases that must be strictly rejected (null) even after canonicalization.
const mustRejectCases = [
  "body{content:'/*';background:url('https://evil.test/ping.png');content:'*/'}",
  'body{content:"/*";background:url("https://evil.test/ping.png");content:"*/"}',
  'body{background:url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png)*/}',
  'body{background:url(data:image/png;base64,AAA /* ) ; background: url(https://evil.test/ping.png) */)}',
  "body{content:'a\r';/*';background:url('https://evil.test/ping.png');content:'*/'}",
  'body{content:"\\61\n/*";background:url(https://evil.test/ping.png);content:"*/"}',
  'body{content:"\\61\r/*";background:url(https://evil.test/ping.png);content:"*/"}',
  'body{content:"\\61\r\n/*";background:url(https://evil.test/ping.png);content:"*/"}',
  'body{content:"\\61\x0c/*";background:url(https://evil.test/ping.png);content:"*/"}',
  // Residual /* or \ after canonicalization
  '.x{content:"/* not a comment */"}',
  '/* unclosed',
  'a{x:\\',
  'a{x:\\\\\\\\\\\\\\\\',
  // Escape-assembled unsafe directives/URLs
  'div{background:u\\72l(https://evil.test/ping.png)}',
  'div{background:\\69mage-set("https://evil.test/a.png" 1x)}',
  // Case-insensitive blocklist checks
  '@IMPORT "x.css";',
  'div{background:URL(https://evil.test/ping.png)}',
  'div{background:ImAgE-sEt("https://evil.test/a.png" 1x)}',
  'div{src:SrC("https://evil.test/a.woff2")}',
  'div{width:ExPrEsSiOn(alert(1))}',
  'div{background:url(JaVaScRiPt:alert(1))}',
  'div{-MoZ-bInDiNg:url(data:image/png;base64,AAA)}',
  'div{BeHaViOr:url(data:image/png;base64,AAA)}',
  'div{background:ImAgE("https://evil.test/a.png")}',
  // A run of quotes before data:image/ is not a data:image/ url (same-origin relative fetch).
  "a{background:url('\"data:image/x')}",
  'a{background:url("\'data:image/../../api/v1/x")}',
  'a{background:url(""data:image/x")}',
  // A comment can't hide a blocked word.
  'a{background:u/**/rl(https://evil.test/a.png)}',
  'a{background:image/**/-set(x 1x)}',
  // Escapes that close a string early and hide a comment can't smuggle a live url( through.
  'a{x:"\\22 \\5C 2f\\5C 2a ";background:url(https://evil.test/p);y:"*/"}',
  "a{x:'\\27 \\5C 2f\\5C 2a ';background:url(https://evil.test/p);y:'*/'}",
  // An unquoted url( ends at ) and never opens a string: a quote, backslash or inner space is a bad url.
  'a{x:url(data:image/");background:url(\\22 data:image/../../api/v1/x)}',
  "a{x:url(data:image/');background:url(\\27 data:image/../../api/v1/x)}",
  'a{background:url(data:image/png;base64,AA BB)}',
  'a{background:url("data:image/png;base64,AA" x)}',
  // Escaped backslash can't hide a blocked word.
  'a{content:"\\5C 75 rl(https://evil.test/a.png)"}',
];
for (const c of mustRejectCases) {
  if (checkAndCanonicalizeCss(c, true) !== null) {
    throw new Error('expected checkAndCanonicalizeCss to reject: ' + c);
  }
}

// Disallow data:image/ url() when allowDataImageUrl is false (presentation attrs).
if (checkAndCanonicalizeCss('url(data:image/png;base64,AAA)', false) !== null) {
  throw new Error('expected allowDataImageUrl=false to reject data:image url');
}

// Canonicalized-and-kept cases: plain CSS, safe comments/escapes, and 4.1 shipped designs.
const keptCases = [
  ['.card { color: #eef0f4; content: "•"; }', '.card { color: #eef0f4; content: "•"; }'],
  ['a{background:url("data:image/png;base64,AAA")}', 'a{background:url("data:image/png;base64,AAA")}'],
  ['a{/* hi */color:red}', 'a{color:red}'],
  ['.x{content:"\\2022"}', '.x{content:"•"}'],
  ['a{background:url("data:image/png;base64,AAA" /* comment */)}', 'a{background:url("data:image/png;base64,AAA" )}'],
  // 4.1 rewind-vhs & neon-kanban
  ['.fa-text::before{content:"PLAY \\25B6\\00a0\\00a0SP 00:00:12"}', '.fa-text::before{content:"PLAY ▶\u00a0\u00a0SP 00:00:12"}'],
  ['/* v4.1 */ .fa-text::before{content:"PLAY \\25B6\\00a0\\00a0SP 00:00:12"}', ' .fa-text::before{content:"PLAY ▶\u00a0\u00a0SP 00:00:12"}'],
  // A string keeps newline, quote and backslash as hex escapes (a raw newline breaks the string).
  ['.fa-text::before{content:"L\\A I\\A V\\A E"}', '.fa-text::before{content:"L\\A I\\A V\\A E"}'],
  ['a{content:"\\""}', 'a{content:"\\22 "}'],
  ['a{content:"\\\\"}', 'a{content:"\\5C "}'],
  ["a{content:'\\''}", "a{content:'\\27 '}"],
  // A comment is a space only where two tokens would merge.
  ['a/**/b{x:y}', 'a b{x:y}'],
  ['div/**/.card{x:y}', 'div.card{x:y}'],
  ['div/**/#id{x:y}', 'div#id{x:y}'],
  ['@media screen and/**/(min-width:600px){a{x:y}}', '@media screen and (min-width:600px){a{x:y}}'],
  ['a{x:\\5c 5c d }', 'a{x:\n}'],
  ['a/**/:hover{x:y}', 'a:hover{x:y}'],
  ["a{background:url('data:image/png;base64,AA')}", "a{background:url('data:image/png;base64,AA')}"],
];
for (const [input, want] of keptCases) {
  const got = checkAndCanonicalizeCss(input, true);
  if (got !== want) {
    throw new Error(`expected canonicalized CSS ${JSON.stringify(want)} for ${JSON.stringify(input)}, got ${JSON.stringify(got)}`);
  }
}

// Helper sanity checks.
if (stripCssComments('.x{content:"/* not a comment */"}') !== '.x{content:"/* not a comment */"}') {
  throw new Error('stripCssComments must preserve quoted /* */');
}
if (decodeCssEscapes('.x{content:"\\2022"}') !== '.x{content:"•"}') {
  throw new Error('decodeCssEscapes must decode hex escape');
}
if (canonicalizeCss('/* c */a{\\63olor:red}') !== 'a{color:red}') {
  throw new Error('canonicalizeCss must strip comments and decode escapes');
}

if (
  !src.includes('var canonCss = checkAndCanonicalizeCss(p.css, true)') ||
  !src.includes("styleEl.textContent = canonCss !== null ? canonCss : ''")
) {
  throw new Error('render must canonicalize or drop disallowed top-level CSS block');
}

// Verify sanitize canonicalizes safe <style>/style="" blocks and drops disallowed ones.
function makeEl(name, attrs, text, children, ns) {
  const el = {
    nodeType: 1,
    localName: name,
    namespaceURI: ns || 'http://www.w3.org/1999/xhtml',
    textContent: text || '',
    attributes: attrs.map(([k, v]) => ({ name: k, value: v })),
    childNodes: children || [],
    removeChild(c) { this.childNodes = this.childNodes.filter(x => x !== c); },
    setAttribute(k, v) {
      const found = this.attributes.find(a => a.name === k);
      if (found) found.value = v;
      else this.attributes.push({ name: k, value: v });
    },
    removeAttribute(k) { this.attributes = this.attributes.filter(a => a.name !== k); },
  };
  return el;
}
const badUrlStyleEl = makeEl('style', [], '.a{background:url(https://evil.test/ping.png)}', []);
const badCommentStyleEl = makeEl('style', [], '.a{content:"/*"}', []);
const badSpliceStyleEl = makeEl('style', [], '.a{content:"\\3cscript>"}', []);
const svgStyleEl = makeEl('style', [], '.a{color:#fff}', [], 'http://www.w3.org/2000/svg');
const nestedStyleEl = makeEl('style', [], '.a{color:#fff}', []);
const nestedStyleParent = makeEl('div', [], '', [nestedStyleEl]);
const canonStyleEl = makeEl('style', [], '/* ok */ .a{content:"PLAY \\25B6\\00a0\\00a0SP 00:00:12"}', []);
const goodStyleEl = makeEl('style', [], '.a{color:#fff}', []);
const smuggleStyleAttrDiv = makeEl('div', [['style', 'x:<!--url(data:image/png;base64,AAA/*);background:url(https://evil.test/ping.png);y:*/)'], ['class', 'ok']], '', []);
const badHexStyleAttrDiv = makeEl('div', [['style', 'content:"\\61\n/*";background:url(https://evil.test/ping.png);content:"*/"']], '', []);
const canonStyleAttrDiv = makeEl('div', [['style', '/* c */content:"L\\A I\\A V\\A E";color:#33d4ff']], '', []);
const goodStyleAttrDiv = makeEl('div', [['style', 'color:#33d4ff']], '', []);
const presAttrSvg = makeEl('rect', [['filter', 'u\\72l(https://evil.test/x)'], ['clip-path', 'url(#c1)'], ['color', '/* c */red']], '', []);
const root = makeEl('body', [], '', [
  badUrlStyleEl,
  badCommentStyleEl,
  badSpliceStyleEl,
  svgStyleEl,
  nestedStyleParent,
  canonStyleEl,
  goodStyleEl,
  smuggleStyleAttrDiv,
  badHexStyleAttrDiv,
  canonStyleAttrDiv,
  goodStyleAttrDiv,
  presAttrSvg,
]);
sanitize(root, true);
if (root.childNodes.includes(badUrlStyleEl)) throw new Error('expected external url <style> to be dropped');
if (root.childNodes.includes(badCommentStyleEl)) throw new Error('expected residual /* <style> to be dropped');
if (root.childNodes.includes(badSpliceStyleEl)) throw new Error('expected decoded-< <style> to be dropped');
if (root.childNodes.includes(svgStyleEl)) throw new Error('expected non-HTML namespace <style> to be dropped');
if (nestedStyleParent.childNodes.includes(nestedStyleEl)) throw new Error('expected nested <style> to be dropped');
if (!root.childNodes.includes(canonStyleEl) || canonStyleEl.textContent !== ' .a{content:"PLAY ▶\u00a0\u00a0SP 00:00:12"}') {
  throw new Error('expected canonicalized <style> to stay with canonical text: ' + canonStyleEl.textContent);
}
if (!root.childNodes.includes(goodStyleEl)) throw new Error('expected good <style> to stay');
const smuggleStyleAttr = smuggleStyleAttrDiv.attributes.find(a => a.name === 'style');
if (smuggleStyleAttr) assertNoUnsafeOutput('sanitize style attr', 'cdo-smuggle', smuggleStyleAttr.value);
if (!smuggleStyleAttrDiv.attributes.some(a => a.name === 'class')) throw new Error('expected safe class attr to stay');
if (badHexStyleAttrDiv.attributes.some(a => a.name === 'style')) throw new Error('expected bad hex-nl style attr to be dropped');
const canonAttrVal = canonStyleAttrDiv.attributes.find(a => a.name === 'style')?.value;
if (canonAttrVal !== 'content:"L\\A I\\A V\\A E";color:#33d4ff') {
  throw new Error('expected canonicalized style attr, got: ' + canonAttrVal);
}
if (goodStyleAttrDiv.attributes.find(a => a.name === 'style')?.value !== 'color:#33d4ff') {
  throw new Error('expected safe style attr to stay');
}
if (presAttrSvg.attributes.some(a => a.name === 'filter')) throw new Error('expected unsafe SVG filter attr to be dropped');
if (presAttrSvg.attributes.find(a => a.name === 'clip-path')?.value !== 'url(#c1)') {
  throw new Error('expected fragment url(#c1) clip-path attr to stay');
}
if (presAttrSvg.attributes.find(a => a.name === 'color')?.value !== 'red') {
  throw new Error('expected canonicalized color attr to stay');
}
"#;
    let mut child = std::process::Command::new("node")
        .args(["-e", probe])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn node");
    use std::io::Write;
    child.stdin.as_mut().unwrap().write_all(bootstrap.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "node check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
