//! 天翼云盘（189）扫码登录（对齐 OpenList Go 版 drivers/189pc 的 QR 登录路径）
//!
//! 流程：
//! 1. init_base_params：访问 unifyLoginForPC.action，取 lt / reqId / paramId / referer
//! 2. getUUID.do：取 uuid / encryuuid；二维码内容即 uuid
//! 3. qrcodeLoginState.do：轮询扫码状态（-106 待扫 / -11002 待确认 / 0 成功）
//! 4. 成功后返回 redirectUrl，由调用方走 follow_login_redirect 换 session cookie
//!
//! 所有请求复用同一个 cookie jar（lt/reqId 与登录态绑定）。

use reqwest::cookie::Jar;
use reqwest::{Client, Url};
use serde_json::Value;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const APP_ID: &str = "9317140619";
const QR_CLIENT_TYPE: &str = "1";
const RETURN_URL: &str = "https://m.cloud.189.cn/zhuanti/2020/loginErrorPc/index.html";
const AUTH_URL: &str = "https://open.e.189.cn";
const WEB_URL: &str = "https://cloud.189.cn";
const UA: &str = "Mozilla/5.0 (Macintosh; Apple macOS 26_1_0) AppleWebKit/537.36 (KHTML, like Gecko) Safari/537.36 Chrome/142.0.0.0 OpenList/425.6.30";

fn timestamp_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// formatDate: "YYYY-MM-DDHH:mm:ss.SSS"（UTC，无分隔符，对齐 Go 版 help.go）
fn format_date(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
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
    format!("{year:04}-{m:02}-{d:02}{h:02}:{min:02}:{s:02}.{millis:03}")
}

fn query_value(url: &Url, key: &str) -> String {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

/// 扫码成功换到的长期凭据（对齐 Go 版 AppSessionResp 的 token 部分）
#[derive(Clone, Debug, Default)]
pub(crate) struct QrTokens {
    pub(crate) access_token: String,
    pub(crate) refresh_token: String,
}

/// 扫码会话：一次扫码周期内复用的参数与 HTTP 客户端
pub(crate) struct QrSession {
    client: Client,
    lt: String,
    req_id: String,
    param_id: String,
    referer: String,
    uuid: String,
    encry_uuid: String,
}

impl QrSession {
    /// 初始化基础参数并向服务端申请二维码 uuid
    pub(crate) async fn begin() -> Result<Self, String> {
        let jar = Arc::new(Jar::default());
        let client = Client::builder()
            .cookie_provider(jar)
            .user_agent(UA)
            .build()
            .map_err(|e| format!("创建 HTTP 客户端失败: {e}"))?;

        let url = format!(
            "{WEB_URL}/api/portal/unifyLoginForPC.action?appId={APP_ID}&clientType=10020&returnURL={return_url}&timeStamp={ts}",
            return_url = urlencode(RETURN_URL),
            ts = timestamp_ms(),
        );
        let res = client
            .get(&url)
            .header("Accept", "application/json;charset=UTF-8")
            .header("Referer", WEB_URL)
            .send()
            .await
            .map_err(|e| format!("189 扫码初始化请求失败: {e}"))?;
        let final_url = res.url().clone();

        let lt = query_value(&final_url, "lt");
        let req_id = query_value(&final_url, "reqId");
        let referer = final_url.to_string();
        let param_id = if lt.is_empty() || req_id.is_empty() {
            // 老页面：参数写在页面变量中
            if lt.is_empty() {
                return Err("189 扫码初始化失败：登录页缺少 lt（页面结构可能已变更）".into());
            }
            String::new()
        } else {
            // 新页面：paramId 需要从 appConf.do 获取
            let conf = client
                .post(format!("{AUTH_URL}/api/logbox/oauth2/appConf.do"))
                .header("lt", &lt)
                .header("REQID", &req_id)
                .header("Referer", &referer)
                .header("Origin", AUTH_URL)
                .form(&[("version", "2.0"), ("appKey", APP_ID)])
                .send()
                .await
                .map_err(|e| format!("189 appConf 请求失败: {e}"))?
                .json::<Value>()
                .await
                .map_err(|e| format!("189 appConf 响应解析失败: {e}"))?;
            let result = conf.get("result").and_then(Value::as_str).unwrap_or("");
            if result != "0" {
                let msg = conf.get("msg").and_then(Value::as_str).unwrap_or("unknown");
                return Err(format!("189 appConf 失败: {msg}"));
            }
            conf.pointer("/data/paramId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        if lt.is_empty() || req_id.is_empty() {
            return Err("189 扫码初始化失败：缺少 lt / reqId".into());
        }

        let qr = client
            .post(format!("{AUTH_URL}/api/logbox/oauth2/getUUID.do"))
            .headers(login_headers(&lt, &req_id, &referer))
            .form(&[("appId", APP_ID)])
            .send()
            .await
            .map_err(|e| format!("189 getUUID 请求失败: {e}"))?
            .json::<Value>()
            .await
            .map_err(|e| format!("189 getUUID 响应解析失败: {e}"))?;

        let uuid = qr
            .get("uuid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let encry_uuid = qr
            .get("encryuuid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if uuid.is_empty() {
            return Err(format!("189 getUUID 未返回 uuid: {qr}"));
        }

        Ok(Self {
            client,
            lt,
            req_id,
            param_id,
            referer,
            uuid,
            encry_uuid,
        })
    }

    /// 二维码内容：uuid 文本（前端负责编码成二维码图片）
    pub(crate) fn qr_data(&self) -> &str {
        &self.uuid
    }

    /// 查询扫码状态：Ok(None)=待扫码/待确认，Ok(Some(tokens))=成功并已换到长期 token
    pub(crate) async fn check_state(&self) -> Result<Option<QrTokens>, String> {
        let now = timestamp_ms();
        let state = self
            .client
            .post(format!("{AUTH_URL}/api/logbox/oauth2/qrcodeLoginState.do"))
            .headers(login_headers(&self.lt, &self.req_id, &self.referer))
            .form(&[
                ("appId", APP_ID),
                ("clientType", QR_CLIENT_TYPE),
                ("returnUrl", RETURN_URL),
                ("paramId", self.param_id.as_str()),
                ("uuid", self.uuid.as_str()),
                ("encryuuid", self.encry_uuid.as_str()),
                ("cb_SaveName", "3"),
                ("isOauth2", "false"),
                ("state", ""),
                ("date", format_date(now).as_str()),
                ("timeStamp", now.to_string().as_str()),
            ])
            .send()
            .await
            .map_err(|e| format!("189 扫码状态查询失败: {e}"))?
            .json::<Value>()
            .await
            .map_err(|e| format!("189 扫码状态响应解析失败: {e}"))?;

        let status = state.get("status").and_then(Value::as_i64).unwrap_or(-1);
        match status {
            0 => {
                let redirect_url = state
                    .get("redirectUrl")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if redirect_url.is_empty() {
                    return Err("扫码成功但未返回回调地址".into());
                }
                // 回调地址一次性，必须立刻换成长效 token（对齐 Go getSessionByRedirectURL）
                Ok(Some(Self::exchange_redirect_for_tokens(&self.client, redirect_url).await?))
            }
            -106 | -11002 => Ok(None),
            -11001 => Err("二维码已过期，请刷新后重试".into()),
            _ => {
                let msg = state.get("msg").and_then(Value::as_str).unwrap_or("");
                Err(format!("扫码登录失败（status={status}）: {msg}"))
            }
        }
    }

    /// 用一次性 redirectUrl 换取长效 accessToken / refreshToken。
    /// 对齐 Go getSessionByRedirectURL：POST api.cloud.189.cn/getSessionForPC.action，
    /// 带 clientSuffix，无 HMAC 签名。
    async fn exchange_redirect_for_tokens(
        client: &Client,
        redirect_url: &str,
    ) -> Result<QrTokens, String> {
        let now = timestamp_ms();
        let rand = format!("{}_{}", now % 100_000, now % 10_000_000_000);
        let res = client
            .post(format!(
                "https://api.cloud.189.cn/getSessionForPC.action?clientType=TELEPC&version=7.2.4.0&channelId=web_cloud.189.cn&rand={rand}&returnType=JSON&redirectURL={}",
                urlencode(redirect_url)
            ))
            .header("X-Request-ID", uuid::Uuid::new_v4().to_string())
            .send()
            .await
            .map_err(|e| format!("189 换取会话失败: {e}"))?
            .json::<Value>()
            .await
            .map_err(|e| format!("189 换取会话响应解析失败: {e}"))?;

        let res_code = res
            .get("res_code")
            .and_then(|v| match v {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .unwrap_or_default();
        let access = res.get("accessToken").and_then(Value::as_str).unwrap_or("");
        let refresh = res.get("refreshToken").and_then(Value::as_str).unwrap_or("");
        if access.is_empty() || refresh.is_empty() {
            let msg = res.get("res_message").and_then(Value::as_str).unwrap_or("unknown");
            return Err(format!("189 换取 token 失败（res_code={res_code}）: {msg}"));
        }
        Ok(QrTokens {
            access_token: access.to_string(),
            refresh_token: refresh.to_string(),
        })
    }
}

fn login_headers(lt: &str, req_id: &str, referer: &str) -> reqwest::header::HeaderMap {
    let mut h = reqwest::header::HeaderMap::new();
    if let Ok(v) = req_id.parse() {
        h.insert("REQID", v);
    }
    if let Ok(v) = lt.parse() {
        h.insert("lt", v);
    }
    if let Ok(v) = referer.parse() {
        h.insert("Referer", v);
    }
    h.insert("Accept", "application/json;charset=UTF-8".parse().unwrap());
    h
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
    fn date_format_matches_go_layout() {
        // 对齐 Go time.Format("2006-01-0215:04:05.000")，UTC
        assert_eq!(format_date(784_111_777_123), "1994-11-0608:49:37.123");
    }

    #[test]
    fn urlencode_keeps_unreserved() {
        assert_eq!(
            urlencode("https://m.cloud.189.cn/a b"),
            "https%3A%2F%2Fm.cloud.189.cn%2Fa%20b"
        );
    }
}
