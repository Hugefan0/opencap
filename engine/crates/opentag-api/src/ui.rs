//! The web UI: the files of `engine/ui/` (ADR-0010), compiled into the binary, so that one executable serves it. It has no
//! route of its own besides its files: it uses `/api/v1`. There is no inline script or style in it (Alpine.js runs as its
//! CSP build).
//!
//! A browser asks for every file each time the page is opened, and gets it only when it has another one: the answer is
//! `304 Not Modified` otherwise. Texts are sent compressed, and our own scripts without their comment lines.

mod script;

use std::borrow::Cow;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::sync::{LazyLock, OnceLock};

use axum::extract::Path;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;

use crate::answer::Problem;
use crate::state::App;
use crate::work::blocking;

/// `/` and `/ui` go to `/ui/`.
pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/", get(to_index))
        .route("/ui", get(to_index))
        .route("/ui/", get(|asked: HeaderMap| file("index.html".into(), asked)))
        .route("/ui/{*path}", get(|Path(path): Path<String>, asked: HeaderMap| file(path, asked)))
}

/// The first one who asks for a file waits until it is compressed.
async fn file(path: String, asked: HeaderMap) -> Result<Response, Problem> {
    blocking("the file", move || serve(&path, &asked)).await
}

async fn to_index() -> Redirect {
    Redirect::temporary("/ui/")
}

struct File {
    /// The path below `/ui/`.
    path: &'static str,
    /// The file's path below `engine/ui/` when it is a file of the bundle (the bundle test compares these with the disk);
    /// empty for a file that is compiled in from elsewhere (`schema/opentag-script.d.ts`).
    #[cfg_attr(not(test), allow(dead_code))] // read by the bundle test only
    disk: &'static str,
    mime: &'static str,
    bytes: &'static [u8],
    /// The bytes are stored compressed and always sent with `Content-Encoding: gzip`.
    gzipped: bool,
    /// What is worked out when the file is asked for the first time.
    sent: OnceLock<Sent>,
}

struct Sent {
    /// Tells this version of the file from any other. It is weak: the compressed file and the plain one have the same.
    tag: HeaderValue,
    /// None for a file that is stored compressed.
    gzip: Option<Vec<u8>>,
}

impl File {
    fn is_our_script(&self) -> bool {
        self.path.ends_with(".js") && !self.path.starts_with("vendor/")
    }

    /// What is sent of the file, before it is compressed. A script of our own goes without its comment lines, which would be
    /// nearly a tenth of what opening the web UI takes; every other file as it is, so what others wrote keeps its licence.
    fn body(&self) -> Cow<'static, [u8]> {
        if self.is_our_script() {
            script::without_comment_lines(self.bytes).into()
        } else {
            self.bytes.into()
        }
    }

    fn sent(&self) -> &Sent {
        self.sent.get_or_init(|| {
            let body = self.body();
            let mut hash = DefaultHasher::new();
            body.hash(&mut hash);
            let tag = HeaderValue::try_from(format!("W/\"{:016x}\"", hash.finish())).expect("hexadecimal digits");
            let gzip = (!self.gzipped).then(|| {
                let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                out.write_all(&body).and_then(|()| out.finish()).expect("a Vec takes everything")
            });
            Sent { tag, gzip }
        })
    }
}

/// Whether one of the values of a header with a list has this one. `;q=0` is a refusal.
fn lists(asked: &HeaderMap, name: HeaderName, wanted: &str) -> bool {
    let values = asked.get_all(name).iter().filter_map(|value| value.to_str().ok()).flat_map(|value| value.split(','));
    let mut values = values.map(|value| value.split_once(';').unwrap_or((value, "")));
    values.any(|(value, more)| value.trim() == wanted && !matches!(more.trim(), "q=0" | "q=0.0"))
}

macro_rules! file {
    ($path:literal, $mime:literal) => {
        File {
            path: $path,
            disk: $path,
            mime: $mime,
            bytes: include_bytes!(concat!("../../../ui/", $path)),
            gzipped: false,
            sent: OnceLock::new(),
        }
    };
}

/// A file stored gzipped on disk as `<path>.gz` and served under `<path>` with `Content-Encoding: gzip`: every browser
/// accepts it, the binary carries the compressed size, and nothing is decompressed in the engine.
macro_rules! gz {
    ($path:literal, $mime:literal) => {
        File {
            path: $path,
            disk: concat!($path, ".gz"),
            mime: $mime,
            bytes: include_bytes!(concat!("../../../ui/", $path, ".gz")),
            gzipped: true,
            sent: OnceLock::new(),
        }
    };
}

/// Our scripts that the page asks for only when somebody uses them: they are no part of opening the web UI.
#[cfg(test)]
const LATER: [&str; 12] = [
    "check.js",
    "datalogger.js",
    "line.js",
    "move.js",
    "picker.js",
    "streamcopy.js",
    "trace.js",
    "trendcharts.js",
    "trendmath.js",
    "trendplot.js",
    "trends.js",
    "users.js",
];

static FILES: LazyLock<Vec<File>> = LazyLock::new(|| {
    vec![
        file!("index.html", "text/html; charset=utf-8"),
        file!("app.js", "text/javascript; charset=utf-8"),
        file!("alarms.js", "text/javascript; charset=utf-8"),
        // the Data Logger page: log groups, table mapping, destinations and their backlog (docs/spec/data-logger.md)
        file!("datalogger.js", "text/javascript; charset=utf-8"),
        // the Trends page: its arithmetic, its drawing and the page (docs/spec/history-api.md)
        file!("trendmath.js", "text/javascript; charset=utf-8"),
        file!("trendplot.js", "text/javascript; charset=utf-8"),
        file!("trendcharts.js", "text/javascript; charset=utf-8"),
        file!("trends.js", "text/javascript; charset=utf-8"),
        // the OPC UA Server page: status against the limits, the limits, security, Trusted Clients (docs/northbound/opcua-server)
        file!("opcuaserver.js", "text/javascript; charset=utf-8"),
        // the North servers page: the Modbus TCP server, the IEC 104 server and the DNP3 outstation (docs/northbound/), read only
        file!("northservers.js", "text/javascript; charset=utf-8"),
        // the Connections tab of the Streams page and its dialog: where the streams send to (docs/configuration/streams.md)
        file!("connections.js", "text/javascript; charset=utf-8"),
        // the account of whoever is signed in: the menu at the name, the dialog for the own password (RFC 0005)
        file!("account.js", "text/javascript; charset=utf-8"),
        // the login page, the first login, and the dialog over a page whose session has ended (RFC 0005)
        file!("signin.js", "text/javascript; charset=utf-8"),
        // the page Users: the accounts of the node, for an admin (RFC 0005)
        file!("config.js", "text/javascript; charset=utf-8"),
        file!("roles.js", "text/javascript; charset=utf-8"),
        file!("users.js", "text/javascript; charset=utf-8"),
        // the page Writes, and the dialogs of the write path: change a value, make a tag writable, the requests that wait (RFC 0002)
        file!("writes.js", "text/javascript; charset=utf-8"),
        // the browse, auto-generate, generate-many and address-help dialogs (D-241), a mixin of the project tree page
        file!("browse.js", "text/javascript; charset=utf-8"),
        // the field check dialog of a device (the first-contact check of `field-check`, read only), a mixin of the project tree page
        file!("fieldcheck.js", "text/javascript; charset=utf-8"),
        file!("longlist.js", "text/javascript; charset=utf-8"),
        file!("move.js", "text/javascript; charset=utf-8"),
        file!("streamcopy.js", "text/javascript; charset=utf-8"),
        file!("timing.js", "text/javascript; charset=utf-8"),
        // the Channel properties dialog (D-766); loaded when it is first opened, as trace.js
        file!("line.js", "text/javascript; charset=utf-8"),
        // the hints and the outboxes on the check page (D-776)
        file!("check.js", "text/javascript; charset=utf-8"),
        // the tag picker (D-775), which app.js fetches when somebody opens it
        file!("picker.js", "text/javascript; charset=utf-8"),
        // the Trace tab of the event log (#137); the page does not load it, the tab does when it is opened
        file!("trace.js", "text/javascript; charset=utf-8"),
        // the Discover devices dialog of a channel (D-755), a mixin of the project tree page
        file!("discover.js", "text/javascript; charset=utf-8"),
        // the publishing settings of the Edit device dialog (SubDeviceId, topic, mode, interval, format), a mixin of the project tree page
        file!("publish.js", "text/javascript; charset=utf-8"),
        // the New Channel and New Device wizards (D-242), a mixin of the project tree page
        file!("wizard.js", "text/javascript; charset=utf-8"),
        // the derived-tag mixin of the tree view (docs/spec/derived-tags.md)
        file!("derived.js", "text/javascript; charset=utf-8"),
        // the colours; the launcher of the desktop app has them from the same file
        file!("tokens.css", "text/css; charset=utf-8"),
        file!("app.css", "text/css; charset=utf-8"),
        file!("i18n/en.json", "application/json"),
        file!("i18n/languages.json", "application/json"),
        file!("vendor/alpine-csp-3.17.5.min.js", "text/javascript; charset=utf-8"),
        file!("vendor/alpine-LICENSE.md", "text/markdown; charset=utf-8"),
        // the script editor (D-200): its own document with its own CSP, in a same-origin iframe of the stream pages
        file!("editor.html", "text/html; charset=utf-8"),
        file!("editor.js", "text/javascript; charset=utf-8"),
        file!("editor.css", "text/css; charset=utf-8"),
        // the script API's typing: schema/opentag-script.d.ts is the source of truth, compiled in as it is
        File {
            path: "editor/opentag-script.d.ts",
            disk: "",
            mime: "text/plain; charset=utf-8",
            bytes: include_bytes!("../../../../schema/opentag-script.d.ts"),
            gzipped: false,
            sent: OnceLock::new(),
        },
        gz!("vendor/monaco-0.58.0/monaco.js", "text/javascript; charset=utf-8"),
        gz!("vendor/monaco-0.58.0/monaco.css", "text/css; charset=utf-8"),
        gz!("vendor/monaco-0.58.0/ts.worker.js", "text/javascript; charset=utf-8"),
        gz!("vendor/monaco-0.58.0/editor.worker.js", "text/javascript; charset=utf-8"),
        gz!("vendor/monaco-0.58.0/codicon.ttf", "font/ttf"),
        file!("vendor/monaco-0.58.0/README.md", "text/markdown; charset=utf-8"),
        file!("vendor/monaco-0.58.0/monaco-LICENSE.txt", "text/plain; charset=utf-8"),
        file!("vendor/monaco-0.58.0/monaco-ThirdPartyNotices.txt", "text/plain; charset=utf-8"),
        file!("vendor/monaco-0.58.0/codicon-NOTICE.txt", "text/plain; charset=utf-8"),
    ]
});

/// On every file of the bundle.
const SECURITY_HEADERS: [(&str, &str); 4] = [
    (
        "content-security-policy",
        "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; \
         form-action 'self'; frame-ancestors 'none'; base-uri 'none'; object-src 'none'",
    ),
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "DENY"),
    ("referrer-policy", "same-origin"),
];

/// The script editor's document: Monaco builds `<style>` elements and `style` attributes, so this one document may use inline
/// styles; scripts stay `'self'` only (no `unsafe-eval`, no inline script, workers are same-origin files), and only the
/// pages of this origin may frame it. Every other file keeps [`SECURITY_HEADERS`] (D-200).
const EDITOR_SECURITY_HEADERS: [(&str, &str); 4] = [
    (
        "content-security-policy",
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; \
         worker-src 'self'; form-action 'none'; frame-ancestors 'self'; base-uri 'none'; object-src 'none'",
    ),
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "SAMEORIGIN"),
    ("referrer-policy", "same-origin"),
];

/// One file of the bundle by its path below `/ui/`.
fn serve(wanted: &str, asked: &HeaderMap) -> Response {
    let Some(file) = FILES.iter().find(|f| f.path == wanted) else {
        return Problem::new(StatusCode::NOT_FOUND, "Not Found").into_response();
    };
    let sent = file.sent();
    let known = sent.tag.to_str().is_ok_and(|tag| lists(asked, header::IF_NONE_MATCH, tag));
    let gzip = sent.gzip.as_deref().filter(|_| lists(asked, header::ACCEPT_ENCODING, "gzip"));
    let mut resp = match gzip {
        _ if known => StatusCode::NOT_MODIFIED.into_response(),
        Some(gzip) => gzip.into_response(),
        None => file.body().into_response(),
    };
    let h = resp.headers_mut();
    h.insert(header::ETAG, sent.tag.clone());
    h.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(file.mime));
    let headers = if wanted == "editor.html" { EDITOR_SECURITY_HEADERS } else { SECURITY_HEADERS };
    for (k, v) in headers {
        h.insert(HeaderName::from_static(k), HeaderValue::from_static(v));
    }
    if !known && (file.gzipped || gzip.is_some()) {
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    let keep = if wanted.starts_with("vendor/monaco-") {
        "public, max-age=31536000, immutable" // the version is in the path: a new version is a new URL
    } else {
        "no-cache" // it may be kept, and is asked for again each time
    };
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(keep));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundle_is_everything_under_engine_ui() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui");
        let mut on_disk = Vec::new();
        fn walk(dir: &std::path::Path, base: &std::path::Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, base, out);
                } else {
                    out.push(p.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/"));
                }
            }
        }
        walk(&root, &root, &mut on_disk);
        on_disk.sort();
        let mut listed: Vec<&str> = FILES.iter().map(|f| f.disk).filter(|d| !d.is_empty()).collect();
        listed.sort_unstable();
        assert_eq!(on_disk, listed, "a file under engine/ui is missing from FILES (or the reverse)");
    }

    fn header_of(resp: &Response, name: &str) -> String {
        resp.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
    }

    #[test]
    fn the_main_pages_keep_the_strict_policy_and_the_editor_document_has_its_own() {
        for path in ["index.html", "app.js", "editor.js", "vendor/monaco-0.58.0/monaco.js"] {
            let r = serve(path, &HeaderMap::new());
            let csp = header_of(&r, "content-security-policy");
            assert!(csp.contains("style-src 'self';") && !csp.contains("unsafe-inline"), "{path}: {csp}");
            assert!(csp.contains("frame-ancestors 'none'"), "{path}: {csp}");
            assert_eq!(header_of(&r, "x-frame-options"), "DENY", "{path}");
        }
        let r = serve("editor.html", &HeaderMap::new());
        let csp = header_of(&r, "content-security-policy");
        assert!(csp.contains("style-src 'self' 'unsafe-inline'"), "{csp}");
        assert!(csp.contains("script-src 'self';") && !csp.contains("unsafe-eval"), "{csp}");
        assert!(csp.contains("worker-src 'self'") && !csp.contains("blob:"), "{csp}");
        assert!(csp.contains("frame-ancestors 'self'") && csp.contains("default-src 'self'"), "{csp}");
        assert_eq!(header_of(&r, "x-frame-options"), "SAMEORIGIN");
        assert_eq!(header_of(&r, "cache-control"), "no-cache");
    }

    #[test]
    fn the_editor_document_has_no_inline_script_or_handler() {
        let html = String::from_utf8(serve_bytes("editor.html")).unwrap();
        let lower = html.to_lowercase();
        assert!(!lower.contains("<script>") && !lower.contains("javascript:"), "inline script in editor.html");
        for attr in [" onclick=", " onload=", " onerror=", " style="] {
            assert!(!lower.contains(attr), "editor.html uses {attr}");
        }
        for tag in lower.split("<script").skip(1) {
            let head = tag.split('>').next().unwrap_or("");
            assert!(head.contains(" src="), "a script tag without src: {head}");
        }
    }

    fn serve_bytes(path: &str) -> Vec<u8> {
        FILES.iter().find(|f| f.path == path).unwrap().bytes.to_vec()
    }

    #[test]
    fn monaco_is_served_gzipped_and_cached_by_its_versioned_path() {
        for (path, mime) in [
            ("vendor/monaco-0.58.0/monaco.js", "javascript"),
            ("vendor/monaco-0.58.0/ts.worker.js", "javascript"),
            ("vendor/monaco-0.58.0/editor.worker.js", "javascript"),
            ("vendor/monaco-0.58.0/monaco.css", "css"),
            ("vendor/monaco-0.58.0/codicon.ttf", "font/ttf"),
        ] {
            let r = serve(path, &HeaderMap::new());
            assert_eq!(r.status(), StatusCode::OK, "{path}");
            assert_eq!(header_of(&r, "content-encoding"), "gzip", "{path}");
            assert!(header_of(&r, "content-type").contains(mime), "{path}");
            assert_eq!(header_of(&r, "cache-control"), "public, max-age=31536000, immutable", "{path}");
            let bytes = serve_bytes(path);
            assert_eq!(&bytes[..2], &[0x1f, 0x8b], "{path} is not gzip data");
        }
    }

    fn asked(name: HeaderName, value: &str) -> HeaderMap {
        HeaderMap::from_iter([(name, value.parse().unwrap())])
    }

    #[test]
    fn a_text_is_compressed_for_those_who_take_it() {
        use std::io::Read;
        for (accepted, packed) in
            [("gzip, deflate, br", true), ("br;q=1.0, gzip;q=0.8", true), ("gzip;q=0", false), ("br", false)]
        {
            let r = serve("app.js", &asked(header::ACCEPT_ENCODING, accepted));
            assert_eq!(header_of(&r, "content-encoding"), if packed { "gzip" } else { "" }, "{accepted}");
            assert_eq!(header_of(&r, "vary"), "accept-encoding");
        }
        let file = FILES.iter().find(|f| f.path == "app.js").unwrap();
        let mut plain = Vec::new();
        flate2::read::GzDecoder::new(file.sent().gzip.as_deref().unwrap()).read_to_end(&mut plain).unwrap();
        assert!(plain == *file.body());
        // the page and what it loads at once, with some room to grow; it was 960 kB before it was compressed (D-734)
        let later =
            |f: &File| f.path.starts_with("vendor/monaco-") || f.path.starts_with("editor") || LATER.contains(&f.path);
        let first = FILES.iter().filter(|f| !later(f));
        let page = String::from_utf8(serve_bytes("index.html")).unwrap();
        // what is loaded when it is first used; the page must not name it
        assert!(LATER
            .iter()
            .all(|path| !page.contains(&format!("\"{path}\"")) && FILES.iter().any(|f| f.path == *path)));
        let size: usize = first.map(|f| f.sent().gzip.as_ref().unwrap().len()).sum();
        assert!(size < 300_000, "{size} bytes to open the web UI");
    }

    #[test]
    fn a_file_that_the_browser_has_is_not_sent_again() {
        for path in ["index.html", "app.js", "i18n/en.json", "editor.html", "vendor/monaco-0.58.0/monaco.js"] {
            let tag = header_of(&serve(path, &HeaderMap::new()), "etag");
            for list in [tag.clone(), format!("W/\"other\", {tag}")] {
                let r = serve(path, &asked(header::IF_NONE_MATCH, &list));
                assert_eq!(r.status(), StatusCode::NOT_MODIFIED, "{path}");
                assert_eq!((header_of(&r, "etag"), header_of(&r, "content-encoding")), (tag.clone(), String::new()));
                assert!(
                    !header_of(&r, "content-security-policy").is_empty() && !header_of(&r, "cache-control").is_empty()
                );
            }
            assert_eq!(serve(path, &asked(header::IF_NONE_MATCH, "W/\"other\"")).status(), StatusCode::OK, "{path}");
        }
        let tags: std::collections::HashSet<_> = FILES.iter().map(|f| f.sent().tag.clone()).collect();
        assert_eq!(tags.len(), FILES.len(), "two files with the same tag");
    }

    #[test]
    fn the_editor_types_come_from_the_script_api_schema_file() {
        let on_disk =
            std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../schema/opentag-script.d.ts"))
                .unwrap();
        assert_eq!(serve_bytes("editor/opentag-script.d.ts"), on_disk);
        assert!(String::from_utf8(on_disk).unwrap().contains("export default function shape(frame: Frame, ctx: Ctx)"));
    }
}
