//! 轻量级多协议同步后端抽象与 AWS S3 SigV4 客户端（兼容 S3 / R2 / MinIO / OSS / COS）。

use std::time::Duration;

use chrono::Utc;
use hmac::{Hmac, Mac};
use reqwest::blocking::Client;
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone)]
pub struct RemoteObject {
    pub key: String,
}

/// 存储后端统一抽象，便于后续扩展 WebDAV 等同步协议。
pub trait SyncBackend {
    fn test_connection(&self) -> Result<(), String>;
    fn list_objects(&self, prefix: &str) -> Result<Vec<RemoteObject>, String>;
    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, String>;
    fn put_object(&self, key: &str, data: &[u8], content_type: &str) -> Result<(), String>;
    fn delete_object(&self, key: &str) -> Result<(), String>;
}

#[derive(Debug, Clone)]
pub struct S3Config {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub prefix: String,
    pub access_key: String,
    pub secret_key: String,
    pub path_style: bool,
}

pub struct S3Backend {
    cfg: S3Config,
    client: Client,
}

impl S3Backend {
    pub fn new(cfg: S3Config) -> Result<Self, String> {
        if cfg.endpoint.is_empty()
            || cfg.bucket.is_empty()
            || cfg.access_key.is_empty()
            || cfg.secret_key.is_empty()
        {
            return Err("请填写完整的 S3 Endpoint、Bucket、Access Key 与 Secret Key".to_string());
        }
        let ua = if cfg.endpoint.contains("cstcloud.cn") {
            "rclone/v1.68.0"
        } else {
            "MoyuReader/0.2"
        };
        let client = Client::builder()
            .http1_only()
            .timeout(Duration::from_secs(60))
            .user_agent(ua)
            .build()
            .map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))?;
        Ok(Self { cfg, client })
    }

    pub fn prefix(&self) -> String {
        let p = self.cfg.prefix.trim().trim_matches('/');
        if p.is_empty() {
            String::new()
        } else {
            format!("{p}/")
        }
    }

    fn parse_endpoint(&self) -> Result<(String, String, String), String> {
        let parsed = url::Url::parse(self.cfg.endpoint.trim_end_matches('/'))
            .map_err(|e| format!("S3 Endpoint 格式无效：{e}"))?;
        let scheme = parsed.scheme().to_string();
        let host = parsed
            .host_str()
            .ok_or_else(|| "S3 Endpoint 缺少主机名".to_string())?
            .to_string();
        let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
        let base_path = parsed.path().trim_end_matches('/').to_string();
        Ok((scheme, format!("{host}{port}"), base_path))
    }

    fn build_url_and_path(&self, key: Option<&str>) -> Result<(String, String, String), String> {
        let (scheme, host_port, base_path) = self.parse_endpoint()?;
        let encoded_key = key.map(encode_s3_key).unwrap_or_default();
        if self.cfg.path_style {
            let path = if encoded_key.is_empty() {
                format!("{base_path}/{}", self.cfg.bucket)
            } else {
                format!("{base_path}/{}/{}", self.cfg.bucket, encoded_key)
            };
            let url = format!("{scheme}://{host_port}{path}");
            Ok((url, host_port, path))
        } else {
            let host = format!("{}.{host_port}", self.cfg.bucket);
            let path = if encoded_key.is_empty() {
                if base_path.is_empty() {
                    "/".to_string()
                } else {
                    format!("{base_path}/")
                }
            } else {
                format!("{base_path}/{encoded_key}")
            };
            let url = format!("{scheme}://{host}{path}");
            Ok((url, host, path))
        }
    }

    fn signed_request(
        &self,
        method: &str,
        key: Option<&str>,
        query_params: &[(&str, &str)],
        body: &[u8],
        content_type: Option<&str>,
    ) -> Result<reqwest::blocking::Response, String> {
        let (base_url, host_header, canonical_uri) = self.build_url_and_path(key)?;
        let mut sorted_q: Vec<(String, String)> = query_params
            .iter()
            .map(|(k, v)| (aws_pct_encode(k), aws_pct_encode(v)))
            .collect();
        sorted_q.sort();
        let canonical_query = sorted_q
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");

        let full_url = if canonical_query.is_empty() {
            base_url
        } else {
            format!("{base_url}?{canonical_query}")
        };

        let now = Utc::now();
        let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
        let date_stamp = now.format("%Y%m%d").to_string();
        let region = if self.cfg.region.trim().is_empty() {
            "us-east-1"
        } else {
            self.cfg.region.trim()
        };
        let payload_hash = hex_sha256(body);

        let mut headers_to_sign: Vec<(String, String)> = vec![
            ("host".to_string(), host_header.clone()),
            ("x-amz-content-sha256".to_string(), payload_hash.clone()),
            ("x-amz-date".to_string(), amz_date.clone()),
        ];
        if let Some(ct) = content_type {
            headers_to_sign.push(("content-type".to_string(), ct.to_string()));
        }
        headers_to_sign.sort_by(|a, b| a.0.cmp(&b.0));

        let canonical_headers = headers_to_sign
            .iter()
            .map(|(k, v)| format!("{k}:{v}\n"))
            .collect::<String>();
        let signed_headers = headers_to_sign
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>()
            .join(";");

        let canonical_request = format!(
            "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
        );
        let scope = format!("{date_stamp}/{region}/s3/aws4_request");
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            hex_sha256(canonical_request.as_bytes())
        );

        let k_date = hmac_sha256(format!("AWS4{}", self.cfg.secret_key).as_bytes(), date_stamp.as_bytes());
        let k_region = hmac_sha256(&k_date, region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = to_hex(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.cfg.access_key
        );

        let mut req = match method {
            "GET" => self.client.get(&full_url),
            "PUT" => self.client.put(&full_url).body(body.to_vec()),
            "DELETE" => self.client.delete(&full_url),
            other => return Err(format!("不支持的 HTTP 方法：{other}")),
        };
        req = req
            .header("Host", &host_header)
            .header("x-amz-date", &amz_date)
            .header("x-amz-content-sha256", &payload_hash)
            .header("Authorization", auth);
        if let Some(ct) = content_type {
            req = req.header("Content-Type", ct);
        }
        req.send().map_err(|e| format!("S3 请求失败：{e}"))
    }

    fn list_objects_v2(&self, prefix: &str) -> Result<Vec<RemoteObject>, String> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut params = vec![("list-type", "2"), ("prefix", prefix)];
            let token_ref;
            if let Some(t) = &token {
                token_ref = t.clone();
                params.push(("continuation-token", &token_ref));
            }
            let resp = self.signed_request("GET", None, &params, b"", None)?;
            let status = resp.status();
            let text = resp.text().map_err(|e| format!("读取 S3 响应失败：{e}"))?;
            if !status.is_success() {
                return Err(format!("列举对象失败（HTTP {status}）：{}", summarize_xml_err(&text)));
            }
            let (keys, truncated, next_token) = parse_list_xml(&text, "NextContinuationToken")?;
            out.extend(keys.into_iter().map(|key| RemoteObject { key }));
            if !truncated {
                break;
            }
            token = next_token;
            if token.is_none() {
                break;
            }
        }
        Ok(out)
    }

    fn list_objects_v1(&self, prefix: &str) -> Result<Vec<RemoteObject>, String> {
        let mut out = Vec::new();
        let mut marker: Option<String> = None;
        loop {
            let mut params = vec![("prefix", prefix)];
            let marker_ref;
            if let Some(m) = &marker {
                marker_ref = m.clone();
                params.push(("marker", &marker_ref));
            }
            let resp = self.signed_request("GET", None, &params, b"", None)?;
            let status = resp.status();
            let text = resp.text().map_err(|e| format!("读取 S3 响应失败：{e}"))?;
            if !status.is_success() {
                return Err(format!("列举对象失败（HTTP {status}）：{}", summarize_xml_err(&text)));
            }
            let (mut keys, truncated, next_marker) = parse_list_xml(&text, "NextMarker")?;
            let last_key = keys.last().cloned();
            out.extend(keys.drain(..).map(|key| RemoteObject { key }));
            if !truncated {
                break;
            }
            marker = next_marker.or(last_key);
            if marker.is_none() {
                break;
            }
        }
        Ok(out)
    }
}

fn parse_list_xml(text: &str, next_tag: &str) -> Result<(Vec<String>, bool, Option<String>), String> {
    let doc = roxmltree::Document::parse(text).map_err(|e| format!("解析 S3 XML 失败：{e}"))?;
    let mut keys = Vec::new();
    for node in doc.descendants().filter(|n| n.has_tag_name("Contents")) {
        if let Some(key) = node
            .children()
            .find(|c| c.has_tag_name("Key"))
            .and_then(|c| c.text())
        {
            keys.push(key.to_string());
        }
    }
    let truncated = doc
        .descendants()
        .find(|n| n.has_tag_name("IsTruncated"))
        .and_then(|n| n.text())
        == Some("true");
    let next = doc
        .descendants()
        .find(|n| n.has_tag_name(next_tag))
        .and_then(|n| n.text())
        .map(str::to_string);
    Ok((keys, truncated, next))
}

impl SyncBackend for S3Backend {
    fn test_connection(&self) -> Result<(), String> {
        let prefix = self.prefix();
        let resp = self.signed_request(
            "GET",
            None,
            &[("list-type", "2"), ("max-keys", "1"), ("prefix", &prefix)],
            b"",
            None,
        )?;
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        let text = resp.text().unwrap_or_default();
        // 部分 S3 网关不支持或禁止 ListObjectsV2，回退尝试 ListObjects v1
        if matches!(status.as_u16(), 400 | 403 | 405 | 501) {
            let v1 = self.signed_request(
                "GET",
                None,
                &[("max-keys", "1"), ("prefix", &prefix)],
                b"",
                None,
            )?;
            if v1.status().is_success() {
                return Ok(());
            }
            let v1_status = v1.status();
            let v1_text = v1.text().unwrap_or_default();
            return Err(format!(
                "连接失败（HTTP {v1_status}）：{}",
                summarize_xml_err(&v1_text)
            ));
        }
        Err(format!("连接失败（HTTP {status}）：{}", summarize_xml_err(&text)))
    }

    fn list_objects(&self, prefix: &str) -> Result<Vec<RemoteObject>, String> {
        match self.list_objects_v2(prefix) {
            Ok(items) => Ok(items),
            Err(err) => {
                // 若 v2 失败，尝试 ListObjects v1 兼容部分自建/网盘 S3 网关
                self.list_objects_v1(prefix).map_err(|_| err)
            }
        }
    }

    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        let resp = self.signed_request("GET", Some(key), &[], b"", None)?;
        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            return Err(format!("下载对象 {key} 失败（HTTP {status}）：{}", summarize_xml_err(&text)));
        }
        resp.bytes()
            .map(|b| Some(b.to_vec()))
            .map_err(|e| format!("读取对象 {key} 失败：{e}"))
    }

    fn put_object(&self, key: &str, data: &[u8], content_type: &str) -> Result<(), String> {
        let resp = self.signed_request("PUT", Some(key), &[], data, Some(content_type))?;
        let status = resp.status();
        if status.is_success() {
            Ok(())
        } else {
            let text = resp.text().unwrap_or_default();
            Err(format!("上传对象 {key} 失败（HTTP {status}）：{}", summarize_xml_err(&text)))
        }
    }

    fn delete_object(&self, key: &str) -> Result<(), String> {
        let resp = self.signed_request("DELETE", Some(key), &[], b"", None)?;
        let status = resp.status();
        if status.is_success() || status.as_u16() == 404 {
            Ok(())
        } else {
            let text = resp.text().unwrap_or_default();
            Err(format!("删除对象 {key} 失败（HTTP {status}）：{}", summarize_xml_err(&text)))
        }
    }
}

fn summarize_xml_err(text: &str) -> String {
    if let Ok(doc) = roxmltree::Document::parse(text) {
        let code = doc.descendants().find(|n| n.has_tag_name("Code")).and_then(|n| n.text());
        let msg = doc.descendants().find(|n| n.has_tag_name("Message")).and_then(|n| n.text());
        if code.is_some() || msg.is_some() {
            return format!("{}: {}", code.unwrap_or("Error"), msg.unwrap_or(""));
        }
    }
    text.chars().take(180).collect()
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC 任意长度密钥");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn hex_sha256(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    to_hex(&hasher.finalize())
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn aws_pct_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'~' | b'.' => {
                out.push(*b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn encode_s3_key(key: &str) -> String {
    key.trim_start_matches('/')
        .split('/')
        .map(aws_pct_encode)
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_s3_key_segments() {
        assert_eq!(encode_s3_key("moyureader/books/abc 1.zip"), "moyureader/books/abc%201.zip");
    }
}
