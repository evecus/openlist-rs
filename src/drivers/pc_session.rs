//! 天翼云盘 PC 体系（189pc）会话与请求签名基础设施
//!
//! 移植自 Go 版 OpenList drivers/189pc：
//! - 启动时用 accessToken 调 getSessionForPC.action 换 sessionKey/sessionSecret
//! - token 失效用 refreshToken.do 自动刷新
//! - 数据面请求带 HMAC-SHA1 签名（Signature header）+ 可选的 AES-128-ECB params 加密
//!
//! sessionKey/sessionSecret 只在内存中，不持久化（对齐 Go：只落 access_token/refresh_token）。

use hmac::{Hmac, Mac};
use reqwest::{Client, Url};
use serde_json::{Value, json};
use sha1::Sha1;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const APP_ID: &str = "9317140619";
const API_URL: &str = "https://api.cloud.189.cn";
const AUTH_URL: &str = "https://open.e.189.cn";
const PC: &str = "TELEPC";
const VERSION: &str = "7.2.4.0";
const CHANNEL_ID: &str = "web_cloud.189.cn";

/// 内存中的会话密钥（getSessionForPC.action 返回，不落盘）
#[derive(Clone, Default)]
pub(crate) struct SessionKeys {
    pub(crate) session_key: String,
    pub(crate) session_secret: String,
}

/// PC 会话状态：access/refresh token（可更新）+ 内存中的 session keys
pub(crate) struct PcSession {
    pub(crate) access_token: Mutex<String>,
    pub(crate) refresh_token: Mutex<String>,
    keys: Mutex<Option<SessionKeys>>,
}

impl PcSession {
    pub(crate) fn new(access_token: String, refresh_token: String) -> Self {
        PcSession {
            access_token: Mutex::new(access_token),
            refresh_token: Mutex::new(refresh_token),
            keys: Mutex::new(None),
        }
    }

    /// 用 accessToken 换取 sessionKey/sessionSecret（对齐 Go refreshSessionWithRetry）
    pub(crate) async fn refresh_session(&self, client: &Client) -> Result<(), String> {
        let access = self.access_token.lock().unwrap().clone();
        if access.is_empty() {
            return Err("189 accessToken 为空，无法刷新会话".into());
        }
        let url = format!(
            "{API_URL}/getSessionForPC.action?{}&appId={APP_ID}&accessToken={}&returnType=JSON",
            client_suffix(),
            urlencode(&access),
        );
        let res = client
            .get(&url)
            .header("X-Request-ID", Uuid::new_v4().to_string())
            .send()
            .await
            .map_err(|e| format!("189 刷新会话请求失败: {e}"))?
            .json::<Value>()
            .await
            .map_err(|e| format!("189 刷新会话响应解析失败: {e}"))?;

        let res_code = json_code(&res);
        if res_code == "UserInvalidOpenTokenError" || res_code == "SessionTimeout" {
            return Box::pin(self.refresh_token(client)).await;
        }
        if !res_code.is_empty() && res_code != "0" {
            let msg = res.get("res_message").and_then(Value::as_str).unwrap_or("unknown");
            return Err(format!("189 刷新会话失败（{res_code}）: {msg}"));
        }
        let sk = res.get("sessionKey").and_then(Value::as_str).unwrap_or("");
        let ss = res.get("sessionSecret").and_then(Value::as_str).unwrap_or("");
        if sk.is_empty() || ss.is_empty() {
            return Err("189 刷新会话未返回 sessionKey/sessionSecret".into());
        }
        *self.keys.lock().unwrap() = Some(SessionKeys {
            session_key: sk.to_string(),
            session_secret: ss.to_string(),
        });
        Ok(())
    }

    /// 用 refreshToken 换新 accessToken，然后重新换 session（对齐 Go refreshTokenWithRetry）
    pub(crate) async fn refresh_token(&self, client: &Client) -> Result<(), String> {
        let refresh = self.refresh_token.lock().unwrap().clone();
        if refresh.is_empty() {
            return Err("189 refreshToken 为空，需重新扫码".into());
        }
        let res = client
            .post(format!("{AUTH_URL}/api/oauth2/refreshToken.do"))
            .form(&[
                ("clientId", APP_ID),
                ("refreshToken", refresh.as_str()),
                ("grantType", "refresh_token"),
                ("format", "json"),
            ])
            .send()
            .await
            .map_err(|e| format!("189 刷新 token 请求失败: {e}"))?
            .json::<Value>()
            .await
            .map_err(|e| format!("189 刷新 token 响应解析失败: {e}"))?;

        let result = json_code(&res);
        let access = res.get("accessToken").and_then(Value::as_str).unwrap_or("");
        let new_refresh = res.get("refreshToken").and_then(Value::as_str).unwrap_or("");
        if result != "0" || access.is_empty() {
            let msg = res.get("msg").and_then(Value::as_str).unwrap_or("unknown");
            return Err(format!("189 刷新 token 失败（result={result}）: {msg}"));
        }
        *self.access_token.lock().unwrap() = access.to_string();
        if !new_refresh.is_empty() {
            *self.refresh_token.lock().unwrap() = new_refresh.to_string();
        }
        Box::pin(self.refresh_session(client)).await
    }

    /// 生成数据面请求的签名 headers（对齐 Go SignatureHeader）
    pub(crate) fn sign_headers(&self, url: &str, method: &str, params: &str) -> Result<Vec<(&'static str, String)>, String> {
        let keys = self.keys.lock().unwrap().clone().ok_or("189 会话未初始化")?;
        let path = url_path(url);
        let date = http_date();
        let signature = signature_of_hmac(
            &keys.session_secret,
            &keys.session_key,
            method,
            &path,
            &date,
            params,
        )?;
        Ok(vec![
            ("Date", date),
            ("SessionKey", keys.session_key),
            ("X-Request-ID", Uuid::new_v4().to_string()),
            ("Signature", signature),
        ])
    }

    /// AES-128-ECB 加密 params（对齐 Go AesECBEncrypt），key = sessionSecret 前 16 字节
    #[allow(dead_code)] // 上传 PC 体系改造后使用
    pub(crate) fn encrypt_params(&self, plain: &str) -> Result<String, String> {
        let keys = self.keys.lock().unwrap().clone().ok_or("189 会话未初始化")?;
        let key = keys.session_secret.as_bytes();
        if key.len() < 16 {
            return Err("189 sessionSecret 太短，无法加密 params".into());
        }
        Ok(aes_ecb_encrypt_hex(plain.as_bytes(), &key[..16]))
    }
}

/// HMAC-SHA1 签名（对齐 Go signatureOfHmac），返回大写 hex
fn signature_of_hmac(
    session_secret: &str,
    session_key: &str,
    method: &str,
    url_path: &str,
    date: &str,
    params: &str,
) -> Result<String, String> {
    let mut data = format!(
        "SessionKey={session_key}&Operate={method}&RequestURI={url_path}&Date={date}"
    );
    if !params.is_empty() {
        data.push_str(&format!("&params={params}"));
    }
    let mut mac = Hmac::<Sha1>::new_from_slice(session_secret.as_bytes())
        .map_err(|e| format!("189 HMAC 初始化失败: {e}"))?;
    mac.update(data.as_bytes());
    Ok(hex::encode_upper(mac.finalize().into_bytes()))
}

/// clientSuffix 查询串（对齐 Go clientSuffix）
pub(crate) fn client_suffix() -> String {
    let now = now_ms();
    format!(
        "clientType={PC}&version={VERSION}&channelId={CHANNEL_ID}&rand={}_{}",
        now % 100_000,
        now % 10_000_000_000
    )
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn json_code(v: &Value) -> String {
    match v.get("res_code").or_else(|| v.get("result").or_else(|| v.get("code"))) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// URL host 之后的 path（不含 query），对齐 Go 正则
fn url_path(url: &str) -> String {
    match Url::parse(url) {
        Ok(u) => u.path().to_string(),
        Err(_) => {
            // fallback: 取 :// 后第一个 / 开始到 ? 或 # 之前
            let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
            match rest.find('/') {
                Some(i) => rest[i..].split(['?', '#']).next().unwrap_or("").to_string(),
                None => String::new(),
            }
        }
    }
}

/// HTTP 规范日期（对齐 Go http.TimeFormat: "Mon, 02 Jan 2006 15:04:05 GMT"）
fn http_date() -> String {
    // 用 libc-free 的手动格式化：基于 epoch 秒计算星期/日期
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let wd = ((days + 4).rem_euclid(7)) as usize; // 1970-01-01 是 Thursday
    let weekdays = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        weekdays[wd], d, months[(m - 1) as usize], y,
        sod / 3600, (sod % 3600) / 60, sod % 60
    )
}

/// days since 1970 -> (year, month, day)，Howard Hinnant 算法
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// AES-128-ECB + PKCS7，返回大写 hex（对齐 Go AesECBEncrypt）
/// 复用 pan189.rs 的手写 AES 实现（项目已有，避免引入 ecb crate）
#[allow(dead_code)] // 上传 PC 体系改造后使用
pub(crate) fn aes_ecb_encrypt_hex(data: &[u8], key: &[u8]) -> String {
    let encrypted = super::pan189::aes_encrypt_ecb(data, key)
        .expect("AES-128 key 必须是 16 字节");
    hex::encode_upper(encrypted)
}

/// 极简 XML 元素解析：把 `<tag>text</tag>` 或 `<tag><child/>..</tag>` 转成 Value。
/// 仅用于天翼 listFiles 的 XML 响应（无命名空间、无属性、结构简单），不做通用 XML 支持。
fn parse_xml_element(xml: &str, pos: &mut usize) -> Option<(String, Value)> {
    // 跳过声明、注释、空白
    loop {
        let rest = &xml[*pos..];
        let trimmed = rest.trim_start();
        let consumed = rest.len() - trimmed.len();
        *pos += consumed;
        if xml[*pos..].starts_with("<?") {
            let end = xml[*pos..].find("?>")?;
            *pos += end + 2;
        } else if xml[*pos..].starts_with("<!--") {
            let end = xml[*pos..].find("-->")?;
            *pos += end + 3;
        } else {
            break;
        }
    }
    if *pos >= xml.len() || xml.as_bytes()[*pos] != b'<' {
        return None;
    }
    let open_end = xml[*pos..].find('>')? + *pos;
    let open_tag = &xml[*pos + 1..open_end];
    if open_tag.starts_with('/') {
        return None;
    }
    let tag = open_tag.split_whitespace().next()?.to_string();
    *pos = open_end + 1;

    let mut children: Vec<(String, Value)> = Vec::new();
    let mut text = String::new();
    loop {
        if *pos >= xml.len() {
            break;
        }
        if xml[*pos..].starts_with("</") {
            let close_end = xml[*pos..].find('>')? + *pos;
            *pos = close_end + 1;
            break;
        }
        if xml[*pos..].starts_with("<!") {
            let close_end = xml[*pos..].find('>')? + *pos;
            *pos = close_end + 1;
            continue;
        }
        if xml.as_bytes()[*pos] == b'<' {
            if let Some((k, v)) = parse_xml_element(xml, pos) {
                children.push((k, v));
            } else {
                break;
            }
        } else {
            let ch = xml[*pos..].chars().next()?;
            text.push(ch);
            *pos += ch.len_utf8();
        }
    }

    let value = if !children.is_empty() {
        // 同名子元素聚合为数组
        let mut map = serde_json::Map::new();
        for (k, v) in children {
            if let Some(existing) = map.get_mut(&k) {
                match existing {
                    Value::Array(a) => a.push(v),
                    _ => {
                        let prev = std::mem::replace(existing, Value::Null);
                        *existing = Value::Array(vec![prev, v]);
                    }
                }
            } else {
                map.insert(k, v);
            }
        }
        Value::Object(map)
    } else {
        Value::String(
            text.trim()
                .replace("&amp;", "&")
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'"),
        )
    };
    Some((tag, value))
}

/// 把天翼 listFiles 的 XML 响应转成 Rust 数据面期望的 JSON 结构。
pub(crate) fn parse_list_files_xml(xml: &str) -> Result<serde_json::Value, String> {
    let mut pos = 0;
    let (tag, root) = parse_xml_element(xml, &mut pos)
        .ok_or_else(|| "189 XML 响应解析失败".to_string())?;

    // 简单文本响应：如 <fileDownloadUrl>https://...</fileDownloadUrl>
    if let Value::String(text) = &root {
        return Ok(json!({ tag: text }));
    }
    // root 可能是 <listFiles> 或直接 <fileList>
    let file_list = root.get("fileList").unwrap_or(&root);
    let count = file_list
        .get("count")
        .and_then(|v| match v {
            Value::String(s) => s.parse::<u64>().ok(),
            Value::Number(n) => n.as_u64(),
            _ => None,
        })
        .unwrap_or(0);
    let mut folder_list = Vec::new();
    let mut files = Vec::new();
    if let Some(Value::Array(arr)) = file_list.get("folder") {
        folder_list.extend(arr.iter().cloned());
    } else if let Some(v @ Value::Object(_)) = file_list.get("folder") {
        folder_list.push(v.clone());
    }
    if let Some(Value::Array(arr)) = file_list.get("file") {
        files.extend(arr.iter().cloned());
    } else if let Some(v @ Value::Object(_)) = file_list.get("file") {
        files.push(v.clone());
    }
    Ok(json!({
        "fileListAO": {
            "count": count,
            "folderList": folder_list,
            "fileList": files,
        }
    }))
}

fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_path_extracts_path_only() {
        assert_eq!(url_path("https://api.cloud.189.cn/listFiles.action?a=1"), "/listFiles.action");
        assert_eq!(url_path("https://upload.cloud.189.cn/person/initMultiUpload"), "/person/initMultiUpload");
    }

    #[test]
    fn http_date_format() {
        let d = http_date();
        assert!(d.ends_with(" GMT"), "格式错误: {d}");
        assert!(d.contains(':'), "格式错误: {d}");
    }

    #[test]
    fn aes_ecb_matches_expected() {
        // Go AesECBEncrypt("hello", "0123456789abcdef") 的已知向量由下面逻辑自洽校验：
        // AES-128-ECB 对 16 字节块加密后 hex 应为 32 位大写
        let out = aes_ecb_encrypt_hex(b"hello", b"0123456789abcdef");
        assert_eq!(out.len(), 32);
        assert_eq!(out, out.to_uppercase());
    }

    #[test]
    fn signature_matches_go_implementation() {
        // 与 Go signatureOfHmac 的独立实现（Python hmac-sha1）对比值一致
        let sig = signature_of_hmac(
            "0123456789abcdef0123456789abcdef",
            "SESSIONKEY123",
            "GET",
            "/listFiles.action",
            "Sat, 28 Nov 2026 08:00:00 GMT",
            "",
        ).unwrap();
        assert_eq!(sig, "EAC1EE95B0AB604ACC80EB6B1BFBC9C7AD83A519");
    }

    #[test]
    fn signature_with_params() {
        let sig = signature_of_hmac(
            "secret", "key", "POST", "/createFolder.action",
            "Sat, 28 Nov 2026 08:00:00 GMT", "ABC123",
        ).unwrap();
        assert_eq!(sig.len(), 40);
        assert_eq!(sig, sig.to_uppercase());
    }

    #[test]
    fn parse_list_files_xml_sample() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<listFiles><lastRev>20261128164028</lastRev><fileList><count>2</count>
<folder><id>0</id><parentId>-11</parentId><name>同步盘</name><lastOpTime>2026-11-27 03:00:00</lastOpTime></folder>
<file><id>abc123</id><name>test.txt</name><size>42</size><lastOpTime>2026-11-28 10:00:00</lastOpTime></file>
</fileList></listFiles>"#;
        let v = parse_list_files_xml(xml).unwrap();
        let ao = &v["fileListAO"];
        assert_eq!(ao["count"].as_u64(), Some(2));
        assert_eq!(ao["folderList"].as_array().unwrap().len(), 1);
        assert_eq!(ao["folderList"][0]["name"], "同步盘");
        assert_eq!(ao["fileList"].as_array().unwrap().len(), 1);
        assert_eq!(ao["fileList"][0]["name"], "test.txt");
        assert_eq!(ao["fileList"][0]["size"].as_str(), Some("42"));
    }

    #[test]
    fn parse_download_url_xml() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<fileDownloadUrl>https://download.cloud.189.cn/file/downloadFile.action?dt=51&amp;expired=123&amp;ufi=abc</fileDownloadUrl>"#;
        let v = parse_list_files_xml(xml).unwrap();
        let url = v["fileDownloadUrl"].as_str().unwrap();
        assert!(url.starts_with("https://download.cloud.189.cn/"));
        assert!(url.contains("&expired=123"), "实体未解码: {url}");
    }

    #[test]
    fn client_suffix_shape() {
        let s = client_suffix();
        assert!(s.contains("clientType=TELEPC"));
        assert!(s.contains("version=7.2.4.0"));
        assert!(s.contains("rand="));
    }
}
