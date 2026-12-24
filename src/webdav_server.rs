//! WebDAV 服务端只读层（挂载本服务：访达「连接服务器」/ Windows 映射网络驱动器）
//!
//! - 仅实现只读方法：OPTIONS / PROPFIND(Depth 0,1) / GET / HEAD
//! - 路径方案与 OpenList 兼容层一致：`/dav/{*path}`，第一层为账号备注名
//! - 鉴权：HTTP Basic，用户名/密码复用面板账号（`AppState.auth`）
//! - 下载直接复用 `api::proxy_stream`：保留 Range、重定向与本地/协议驱动的流式中转
//! - 不引入 XML / 时间库：手写 207 multistatus XML 与 RFC 9110 IMF-fixdate

use crate::api::{proxy_stream, stream_segments};
use crate::compat::{normalize_path, path_encode, percent_decode};
use crate::config::Entry;
use crate::state::AppState;
use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode},
    response::{IntoResponse, Response},
};
use base64::Engine;

/// WebDAV 能力声明：1 = 基础，2 = 支持LOCK等扩展（本实现只读，声明 1 即可）
const DAV_HEADER: &str = "1";
const ALLOW_HEADER: &str = "OPTIONS, PROPFIND, GET, HEAD";

// ---------- 鉴权 ----------

/// 解析 Basic 认证头，返回 (username, password)
fn parse_basic(headers: &HeaderMap) -> Option<(String, String)> {
    let raw = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Basic ")?
        .trim();
    let bytes = base64::engine::general_purpose::STANDARD.decode(raw).ok()?;
    let cred = std::str::from_utf8(&bytes).ok()?;
    let (user, pass) = cred.split_once(':')?;
    Some((user.to_string(), pass.to_string()))
}

fn check_auth(st: &AppState, headers: &HeaderMap) -> bool {
    let Some((user, pass)) = parse_basic(headers) else {
        return false;
    };
    let auth = st.auth.read().unwrap();
    user == auth.user && pass == auth.pass
}

fn unauthorized() -> Response {
    let mut resp = (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    resp.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"OpenList\", charset=\"UTF-8\""),
    );
    resp
}

// ---------- 路径与 XML 辅助 ----------

/// 从 URI path 中剥离 `/dav` 前缀，percent-decode 并归一为虚拟路径（以 / 开头）
fn virtual_path(uri_path: &str) -> String {
    let rest = uri_path.strip_prefix("/dav").unwrap_or(uri_path);
    normalize_path(&percent_decode(rest))
}

/// WebDAV href：必须以 / 开头，按段 percent-encode；目录以 / 结尾
fn dav_href(vpath: &str, is_dir: bool) -> String {
    let mut href = String::from("/dav");
    if vpath != "/" {
        href.push('/');
        href.push_str(&path_encode(vpath.trim_start_matches('/')));
    }
    if is_dir && !href.ends_with('/') {
        href.push('/');
    }
    href
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// 毫秒时间戳 → IMF-fixdate（RFC 9110 §5.6.7）：`Sun, 06 Nov 1994 08:49:37 GMT`
/// 手写而非引入 chrono/httpdate：复用 compat.rs 的 civil_from_days 思路，改 UTC 并补星期。
fn http_date(ms: i64) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = if m <= 2 { y + 1 } else { y };

    let (h, min, s) = (sod / 3600, (sod % 3600) / 60, sod % 60);
    let wday = (days + 4).rem_euclid(7) as usize; // 1970-01-01 是 Thursday
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        DAYS[wday],
        d,
        MONTHS[(m - 1) as usize],
        year,
        h,
        min,
        s
    )
}

struct DavEntry {
    href: String,
    name: String,
    is_dir: bool,
    size: u64,
    modified: Option<i64>,
}

fn entry_to_dav(parent: &str, e: &Entry) -> DavEntry {
    let vpath = if parent == "/" {
        format!("/{}", e.name)
    } else {
        format!("{}/{}", parent.trim_end_matches('/'), e.name)
    };
    DavEntry {
        href: dav_href(&vpath, e.is_dir),
        name: e.name.clone(),
        is_dir: e.is_dir,
        size: e.size,
        modified: e.updated_at,
    }
}

fn multistatus(entries: &[DavEntry]) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n<D:multistatus xmlns:D=\"DAV:\">",
    );
    for e in entries {
        out.push_str("<D:response><D:href>");
        out.push_str(&xml_escape(&e.href));
        out.push_str("</D:href><D:propstat><D:prop><D:displayname>");
        out.push_str(&xml_escape(&e.name));
        out.push_str("</D:displayname><D:resourcetype>");
        if e.is_dir {
            out.push_str("<D:collection/>");
        }
        out.push_str("</D:resourcetype>");
        if !e.is_dir {
            out.push_str("<D:getcontentlength>");
            out.push_str(&e.size.to_string());
            out.push_str("</D:getcontentlength>");
        }
        if let Some(ms) = e.modified {
            out.push_str("<D:getlastmodified>");
            out.push_str(&http_date(ms));
            out.push_str("</D:getlastmodified>");
        }
        out.push_str("</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>");
    }
    out.push_str("</D:multistatus>");
    out
}

fn bad_gateway(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_GATEWAY, msg.into()).into_response()
}

// ---------- 方法处理 ----------

fn options() -> Response {
    let mut resp = StatusCode::OK.into_response();
    let h = resp.headers_mut();
    h.insert("DAV", HeaderValue::from_static(DAV_HEADER));
    h.insert(header::ALLOW, HeaderValue::from_static(ALLOW_HEADER));
    h.insert("MS-Author-Via", HeaderValue::from_static("DAV"));
    resp
}

fn parse_depth(headers: &HeaderMap) -> Result<&'static str, (StatusCode, &'static str)> {
    let depth = headers
        .get("Depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("1")
        .trim();
    match depth {
        "0" => Ok("0"),
        "1" => Ok("1"),
        "infinity" => Err((StatusCode::FORBIDDEN, "Depth: infinity is not supported")),
        _ => Err((StatusCode::BAD_REQUEST, "Invalid Depth header")),
    }
}

async fn propfind(st: &AppState, headers: &HeaderMap, vpath: &str) -> Response {
    let depth = match parse_depth(headers) {
        Ok(d) => d,
        Err(resp) => return resp.into_response(),
    };

    let mut entries: Vec<DavEntry> = Vec::new();
    if vpath == "/" {
        // 虚拟根：自身 + （Depth 1 时）各账号目录
        entries.push(DavEntry {
            href: dav_href("/", true),
            name: "OpenList".to_string(),
            is_dir: true,
            size: 0,
            modified: None,
        });
        if depth == "1" {
            match st.compat_list_dir("/").await {
                Ok(children) => {
                    entries.extend(children.iter().map(|e| entry_to_dav("/", e)));
                }
                Err(e) => return bad_gateway(e),
            }
        }
    } else {
        let (_, entry) = match st.resolve_path(vpath).await {
            Ok(v) => v,
            Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
        };
        entries.push(DavEntry {
            href: dav_href(vpath, entry.is_dir),
            name: entry.name.clone(),
            is_dir: entry.is_dir,
            size: entry.size,
            modified: entry.updated_at,
        });
        if depth == "1" && entry.is_dir {
            match st.compat_list_dir(vpath).await {
                Ok(children) => {
                    entries.extend(children.iter().map(|e| entry_to_dav(vpath, e)));
                }
                Err(e) => return bad_gateway(e),
            }
        }
    }

    let body = multistatus(&entries);
    (
        StatusCode::MULTI_STATUS,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        body,
    )
        .into_response()
}

async fn get_file(st: &AppState, vpath: &str, headers: &HeaderMap, head_only: bool) -> Response {
    let (acc_id, entry) = match st.resolve_path(vpath).await {
        Ok(v) => v,
        Err(e) => return (StatusCode::NOT_FOUND, e).into_response(),
    };
    if entry.is_dir {
        return (StatusCode::BAD_REQUEST, "Is a directory").into_response();
    }
    let driver = match st.get_driver(&acc_id).await {
        Ok(d) => d,
        Err(e) => return bad_gateway(e),
    };
    // HEAD 只探测响应头，不启动分段下载
    let segments = if head_only { 1 } else { stream_segments(st) };
    match proxy_stream(&driver, &entry, headers, "inline", segments).await {
        Ok(resp) if head_only => {
            let (parts, _) = resp.into_parts();
            Response::from_parts(parts, Body::empty())
        }
        Ok(resp) => resp,
        Err((code, msg)) => (code, msg).into_response(),
    }
}

/// WebDAV 统一入口：axum 0.8 的 MethodFilter 不支持 PROPFIND 等扩展方法，
/// 因此用 `routing::any` 挂此 handler，在内部按方法分派。
pub(crate) async fn handler(State(st): State<AppState>, req: Request<Body>) -> Response {
    let method = req.method().clone();
    let headers = req.headers().clone();
    let uri_path = req.uri().path().to_string();

    // OPTIONS 免鉴权：客户端需要先探测能力，随后才会带 Basic 重试
    if method == Method::OPTIONS {
        return options();
    }
    if !check_auth(&st, &headers) {
        return unauthorized();
    }

    let vpath = virtual_path(&uri_path);
    if method == Method::GET || method == Method::HEAD {
        return get_file(&st, &vpath, &headers, method == Method::HEAD).await;
    }
    if method.as_str() == "PROPFIND" {
        return propfind(&st, &headers, &vpath).await;
    }

    let mut resp = (StatusCode::METHOD_NOT_ALLOWED, "Method not allowed").into_response();
    resp.headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static(ALLOW_HEADER));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_date_rfc_vector() {
        assert_eq!(http_date(784_111_777_000), "Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
    }

    #[test]
    fn http_date_negative_and_leap_day() {
        // 1968-02-29（闰日）UTC，以及 1970 前一秒
        assert_eq!(http_date(-58_060_800_000), "Thu, 29 Feb 1968 00:00:00 GMT");
        assert_eq!(http_date(-1000), "Wed, 31 Dec 1969 23:59:59 GMT");
    }

    #[test]
    fn xml_escape_special_chars() {
        assert_eq!(xml_escape("a&b<c>\"d'e"), "a&amp;b&lt;c&gt;&quot;d&apos;e");
    }

    #[test]
    fn dav_href_encodes_path_segments() {
        assert_eq!(dav_href("/", true), "/dav/");
        assert_eq!(
            dav_href("/测试 dir/文件.txt", false),
            "/dav/%E6%B5%8B%E8%AF%95%20dir/%E6%96%87%E4%BB%B6.txt"
        );
        assert_eq!(dav_href("/账号", true), "/dav/%E8%B4%A6%E5%8F%B7/");
    }

    #[test]
    fn virtual_path_decodes_and_normalizes() {
        assert_eq!(virtual_path("/dav"), "/");
        assert_eq!(virtual_path("/dav/"), "/");
        assert_eq!(
            virtual_path("/dav/%E6%B5%8B%E8%AF%95/文件.txt"),
            "/测试/文件.txt"
        );
    }

    #[test]
    fn parse_basic_decodes_credentials() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic YWRtaW46c2VjcmV0"),
        );
        assert_eq!(
            parse_basic(&headers),
            Some(("admin".to_string(), "secret".to_string()))
        );
    }

    #[test]
    fn parse_basic_rejects_malformed() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer xyz"),
        );
        assert_eq!(parse_basic(&headers), None);
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Basic bm9fY29sb24="),
        );
        assert_eq!(parse_basic(&headers), None);
    }
}
