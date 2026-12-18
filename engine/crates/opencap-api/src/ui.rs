//! The web UI: a static bundle (`engine/ui/`, ADR-0010, copied from the Python engine's
//! `src/opencap/api/ui/`) compiled into the binary, so a single executable serves it. It uses
//! only `/api/v1`. No inline script or style (Alpine.js runs as its CSP build).

use axum::http::{header, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};

struct File {
    /// The path below `/ui/`.
    path: &'static str,
    /// The file's path below `engine/ui/` when it is a file of the bundle (the bundle test compares these with the disk);
    /// empty for a file that is compiled in from elsewhere (`schema/opencap-script.d.ts`).
    #[cfg_attr(not(test), allow(dead_code))] // read by the bundle test only
    disk: &'static str,
    mime: &'static str,
    bytes: &'static [u8],
    /// `Some("gzip")`: the bytes are stored compressed and sent with `Content-Encoding: gzip`.
    encoding: Option<&'static str>,
}

macro_rules! file {
    ($path:literal, $mime:literal) => {
        File {
            path: $path,
            disk: $path,
            mime: $mime,
            bytes: include_bytes!(concat!("../../../ui/", $path)),
            encoding: None,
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
            encoding: Some("gzip"),
        }
    };
}

static FILES: &[File] = &[
    file!("index.html", "text/html; charset=utf-8"),
    file!("app.js", "text/javascript; charset=utf-8"),
    file!("alarms.js", "text/javascript; charset=utf-8"),
    // the Data Logger page: log groups, table mapping, destinations and their backlog (docs/spec/data-logger.md)
    file!("datalogger.js", "text/javascript; charset=utf-8"),
    // the OPC UA Server page: status against the limits, the limits, security, Trusted Clients (docs/northbound/opcua-server)
    file!("opcuaserver.js", "text/javascript; charset=utf-8"),
    // the North servers page: the Modbus TCP server, the IEC 104 server and the DNP3 outstation (docs/northbound/), read only
    file!("northservers.js", "text/javascript; charset=utf-8"),
    // the browse, auto-generate, generate-many and address-help dialogs (D-241), a mixin of the project tree page
    file!("browse.js", "text/javascript; charset=utf-8"),
    // the field check dialog of a device (the first-contact check of `field-check`, read only), a mixin of the project tree page
    file!("fieldcheck.js", "text/javascript; charset=utf-8"),
    // the publishing settings of the Edit device dialog (SubDeviceId, topic, mode, interval, format), a mixin of the project tree page
    file!("publish.js", "text/javascript; charset=utf-8"),
    // the New Channel and New Device wizards (D-242), a mixin of the project tree page
    file!("wizard.js", "text/javascript; charset=utf-8"),
    // the derived-tag mixin of the tree view (docs/spec/derived-tags.md)
    file!("derived.js", "text/javascript; charset=utf-8"),
    file!("app.css", "text/css; charset=utf-8"),
    file!("i18n/en.json", "application/json"),
    file!("i18n/languages.json", "application/json"),
    file!("vendor/alpine-csp-3.17.5.min.js", "text/javascript; charset=utf-8"),
    file!("vendor/alpine-LICENSE.md", "text/markdown; charset=utf-8"),
    // the script editor (D-200): its own document with its own CSP, in a same-origin iframe of the stream pages
    file!("editor.html", "text/html; charset=utf-8"),
    file!("editor.js", "text/javascript; charset=utf-8"),
    file!("editor.css", "text/css; charset=utf-8"),
    // the script API's typing: schema/opencap-script.d.ts is the source of truth, compiled in as it is
    File {
        path: "editor/opencap-script.d.ts",
        disk: "",
        mime: "text/plain; charset=utf-8",
        bytes: include_bytes!("../../../../schema/opencap-script.d.ts"),
        encoding: None,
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
];

/// On every file of the bundle (Python `UI_HEADERS`).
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

/// `/ui` and `/` go to the bundle's index.
pub fn to_ui() -> Response {
    Redirect::temporary("/ui/").into_response()
}

/// One file of the bundle by its path below `/ui/` (empty = the index).
pub fn serve(path: &str) -> Response {
    let wanted = if path.is_empty() { "index.html" } else { path };
    let Some(file) = FILES.iter().find(|f| f.path == wanted) else {
        return (StatusCode::NOT_FOUND, axum::Json(serde_json::json!({"detail": "Not Found"}))).into_response();
    };
    let mut resp = (StatusCode::OK, file.bytes).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(file.mime));
    let headers = if wanted == "editor.html" { EDITOR_SECURITY_HEADERS } else { SECURITY_HEADERS };
    for (k, v) in headers {
        h.insert(HeaderName::from_static(k), HeaderValue::from_static(v));
    }
    if let Some(enc) = file.encoding {
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static(enc));
    }
    if wanted == "index.html" || wanted == "editor.html" {
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    } else if wanted.starts_with("vendor/monaco-") {
        // the version is in the path: a new version is a new URL
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=31536000, immutable"));
    }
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
            let r = serve(path);
            let csp = header_of(&r, "content-security-policy");
            assert!(csp.contains("style-src 'self';") && !csp.contains("unsafe-inline"), "{path}: {csp}");
            assert!(csp.contains("frame-ancestors 'none'"), "{path}: {csp}");
            assert_eq!(header_of(&r, "x-frame-options"), "DENY", "{path}");
        }
        let r = serve("editor.html");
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
            let r = serve(path);
            assert_eq!(r.status(), StatusCode::OK, "{path}");
            assert_eq!(header_of(&r, "content-encoding"), "gzip", "{path}");
            assert!(header_of(&r, "content-type").contains(mime), "{path}");
            assert_eq!(header_of(&r, "cache-control"), "public, max-age=31536000, immutable", "{path}");
            let bytes = serve_bytes(path);
            assert_eq!(&bytes[..2], &[0x1f, 0x8b], "{path} is not gzip data");
        }
        // an uncompressed file carries no encoding
        assert_eq!(header_of(&serve("app.js"), "content-encoding"), "");
    }

    #[test]
    fn the_editor_types_come_from_the_script_api_schema_file() {
        let on_disk =
            std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../schema/opencap-script.d.ts"))
                .unwrap();
        assert_eq!(serve_bytes("editor/opencap-script.d.ts"), on_disk);
        assert!(String::from_utf8(on_disk).unwrap().contains("export default function shape(frame: Frame, ctx: Ctx)"));
    }
}
