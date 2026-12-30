//! WebDAV 同步后端适配器（实现 SyncBackend trait，使用 HTTP Basic Auth + PROPFIND/MKCOL/GET/PUT/DELETE）。

use std::time::Duration;

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, CONTROLS};
use reqwest::blocking::Client;
use reqwest::Method;

use crate::s3_client::{RemoteObject, SyncBackend};

const PATH_SEG: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

#[derive(Debug, Clone)]
pub struct WebDavConfig {
    pub endpoint: String,
    pub username: String,
    pub password: String,
    pub prefix: String,
}

pub struct WebDavBackend {
    cfg: WebDavConfig,
    base_url: String,
    base_path: String,
    client: Client,
}

impl WebDavBackend {
    pub fn new(cfg: WebDavConfig) -> Result<Self, String> {
        let ep = cfg.endpoint.trim().trim_end_matches('/').to_string();
        if ep.is_empty() || cfg.username.trim().is_empty() || cfg.password.is_empty() {
            return Err("请填写完整的 WebDAV 地址、用户名与密码".to_string());
        }
        let parsed = url::Url::parse(&ep).map_err(|e| format!("WebDAV 地址格式无效：{e}"))?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err("WebDAV 地址必须以 http:// 或 https:// 开头".to_string());
        }
        let base_path = parsed.path().trim_end_matches('/').to_string();
        let ua = if ep.contains("cstcloud.cn") {
            "Zotero/7.0"
        } else {
            "MoyuReader/0.2"
        };
        let client = Client::builder()
            .timeout(Duration::from_secs(60))
            .user_agent(ua)
            .build()
            .map_err(|e| format!("初始化 HTTP 客户端失败：{e}"))?;
        Ok(Self {
            cfg,
            base_url: ep,
            base_path,
            client,
        })
    }

    pub fn prefix(&self) -> String {
        let p = self.cfg.prefix.trim().trim_matches('/');
        if p.is_empty() {
            String::new()
        } else {
            format!("{p}/")
        }
    }

    fn build_url(&self, rel_path: &str) -> String {
        let clean = rel_path.trim_matches('/');
        if clean.is_empty() {
            return format!("{}/", self.base_url);
        }
        let encoded: Vec<String> = clean
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|seg| utf8_percent_encode(seg, PATH_SEG).to_string())
            .collect();
        let trailing = if rel_path.ends_with('/') { "/" } else { "" };
        format!("{}/{}{}", self.base_url, encoded.join("/"), trailing)
    }

    fn dir_exists(&self, dir_url: &str) -> Result<bool, String> {
        let propfind = Method::from_bytes(b"PROPFIND").map_err(|e| e.to_string())?;
        let body = r#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/></D:prop></D:propfind>"#;
        let resp = self
            .client
            .request(propfind, dir_url)
            .basic_auth(self.cfg.username.trim(), Some(&self.cfg.password))
            .header("Depth", "0")
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(body)
            .send()
            .map_err(|e| format!("WebDAV 请求失败：{e}"))?;
        let code = resp.status().as_u16();
        if code == 401 {
            return Err("WebDAV 认证失败（HTTP 401），请检查用户名或密码".to_string());
        }
        Ok(matches!(code, 200 | 207))
    }

    fn ensure_dir(&self, rel_dir: &str) -> Result<(), String> {
        let clean = rel_dir.trim_matches('/');
        if clean.is_empty() {
            return Ok(());
        }
        let mkcol = Method::from_bytes(b"MKCOL").map_err(|e| e.to_string())?;
        let mut cur = String::new();
        for seg in clean.split('/').filter(|s| !s.is_empty()) {
            if !cur.is_empty() {
                cur.push('/');
            }
            cur.push_str(seg);
            let dir_url = self.build_url(&format!("{cur}/"));
            if self.dir_exists(&dir_url)? {
                continue;
            }
            let resp = self
                .client
                .request(mkcol.clone(), &dir_url)
                .basic_auth(self.cfg.username.trim(), Some(&self.cfg.password))
                .send()
                .map_err(|e| format!("创建 WebDAV 目录失败：{e}"))?;
            let code = resp.status().as_u16();
            // 201 Created / 200 OK / 405 Method Not Allowed（目录已存在）/ 301 / 302 均继续
            if !matches!(code, 200 | 201 | 204 | 301 | 302 | 405) {
                let body = resp.text().unwrap_or_default();
                let hint = body.trim();
                if code == 403 {
                    return Err(format!(
                        "创建目录 {cur} 被拒绝（HTTP 403{}）：请尝试将「存储路径前缀」留空，或在网盘里手动新建 {cur} 目录",
                        if hint.is_empty() { String::new() } else { format!("：{hint}") }
                    ));
                }
                return Err(format!("创建 WebDAV 目录 {cur} 失败（HTTP {code}）"));
            }
        }
        Ok(())
    }
}

impl SyncBackend for WebDavBackend {
    fn test_connection(&self) -> Result<(), String> {
        let root_url = self.build_url("");
        let propfind = Method::from_bytes(b"PROPFIND").map_err(|e| e.to_string())?;
        let body = r#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/></D:prop></D:propfind>"#;
        let root_resp = self
            .client
            .request(propfind, &root_url)
            .basic_auth(self.cfg.username.trim(), Some(&self.cfg.password))
            .header("Depth", "0")
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(body)
            .send()
            .map_err(|e| format!("WebDAV 请求失败：{e}"))?;
        let status = root_resp.status();
        if status.as_u16() == 401 {
            return Err("WebDAV 认证失败（HTTP 401），请检查用户名或密码".to_string());
        }
        if !status.is_success() && status.as_u16() != 207 {
            let text = root_resp.text().unwrap_or_default();
            return Err(format!(
                "WebDAV 根目录连接失败（HTTP {status}）：{}",
                text.chars().take(120).collect::<String>()
            ));
        }
        let prefix = self.prefix();
        if !prefix.is_empty() {
            self.ensure_dir(&prefix)?;
        }
        Ok(())
    }

    fn list_objects(&self, prefix: &str) -> Result<Vec<RemoteObject>, String> {
        let dir_rel = if prefix.is_empty() || prefix.ends_with('/') {
            prefix.to_string()
        } else {
            format!("{prefix}/")
        };
        let target = self.build_url(&dir_rel);
        let propfind = Method::from_bytes(b"PROPFIND").map_err(|e| e.to_string())?;
        let body = r#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/></D:prop></D:propfind>"#;
        let resp = self
            .client
            .request(propfind, &target)
            .basic_auth(self.cfg.username.trim(), Some(&self.cfg.password))
            .header("Depth", "1")
            .header("Content-Type", "application/xml; charset=utf-8")
            .body(body)
            .send()
            .map_err(|e| format!("WebDAV 列举失败：{e}"))?;
        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(Vec::new());
        }
        if !status.is_success() && status.as_u16() != 207 {
            return Err(format!("WebDAV 列举失败（HTTP {status}）"));
        }
        let xml = resp.text().map_err(|e| format!("读取 WebDAV 响应失败：{e}"))?;
        parse_propfind_xml(&xml, &self.base_path, prefix)
    }

    fn get_object(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        let target = self.build_url(key);
        let resp = self
            .client
            .get(&target)
            .basic_auth(self.cfg.username.trim(), Some(&self.cfg.password))
            .send()
            .map_err(|e| format!("WebDAV 下载 {key} 失败：{e}"))?;
        let status = resp.status();
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(format!("WebDAV 下载 {key} 失败（HTTP {status}）"));
        }
        resp.bytes()
            .map(|b| Some(b.to_vec()))
            .map_err(|e| format!("读取 WebDAV 对象 {key} 失败：{e}"))
    }

    fn put_object(&self, key: &str, data: &[u8], content_type: &str) -> Result<(), String> {
        if let Some((parent, _)) = key.trim_matches('/').rsplit_once('/') {
            self.ensure_dir(parent)?;
        }
        let target = self.build_url(key);
        let resp = self
            .client
            .put(&target)
            .basic_auth(self.cfg.username.trim(), Some(&self.cfg.password))
            .header("Content-Type", content_type)
            .body(data.to_vec())
            .send()
            .map_err(|e| format!("WebDAV 上传 {key} 失败：{e}"))?;
        let status = resp.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(format!("WebDAV 上传 {key} 失败（HTTP {status}）"))
        }
    }

    fn delete_object(&self, key: &str) -> Result<(), String> {
        let target = self.build_url(key);
        let resp = self
            .client
            .delete(&target)
            .basic_auth(self.cfg.username.trim(), Some(&self.cfg.password))
            .send()
            .map_err(|e| format!("WebDAV 删除 {key} 失败：{e}"))?;
        let status = resp.status();
        if status.is_success() || status.as_u16() == 404 {
            Ok(())
        } else {
            Err(format!("WebDAV 删除 {key} 失败（HTTP {status}）"))
        }
    }
}

fn parse_propfind_xml(
    xml: &str,
    base_path: &str,
    prefix: &str,
) -> Result<Vec<RemoteObject>, String> {
    let doc = roxmltree::Document::parse(xml).map_err(|e| format!("解析 WebDAV XML 失败：{e}"))?;
    let mut out = Vec::new();
    let clean_base = base_path.trim_end_matches('/');
    let clean_prefix = prefix.trim_start_matches('/');

    for resp in doc
        .descendants()
        .filter(|n| n.tag_name().name().eq_ignore_ascii_case("response"))
    {
        let is_collection = resp
            .descendants()
            .any(|n| n.tag_name().name().eq_ignore_ascii_case("collection"));
        if is_collection {
            continue;
        }
        let Some(href_raw) = resp
            .descendants()
            .find(|n| n.tag_name().name().eq_ignore_ascii_case("href"))
            .and_then(|n| n.text())
        else {
            continue;
        };
        if href_raw.trim().ends_with('/') {
            continue;
        }
        let path_part = if let Ok(u) = url::Url::parse(href_raw.trim()) {
            u.path().to_string()
        } else {
            href_raw.trim().to_string()
        };
        let decoded = percent_decode_str(&path_part).decode_utf8_lossy().to_string();
        let rel = if !clean_base.is_empty() {
            decoded
                .strip_prefix(clean_base)
                .unwrap_or(&decoded)
                .trim_start_matches('/')
                .to_string()
        } else {
            decoded.trim_start_matches('/').to_string()
        };
        if !clean_prefix.is_empty() && !rel.starts_with(clean_prefix) {
            continue;
        }
        if !rel.is_empty() {
            out.push(RemoteObject { key: rel });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_propfind_xml_and_skips_collections() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<D:multistatus xmlns:D="DAV:">
  <D:response>
    <D:href>/dav/moyureader/books/</D:href>
    <D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat>
  </D:response>
  <D:response>
    <D:href>/dav/moyureader/books/book%201.zip</D:href>
    <D:propstat><D:prop><D:resourcetype/></D:prop></D:propstat>
  </D:response>
  <D:response>
    <D:href>/dav/moyureader/books/deleted.json</D:href>
    <D:propstat><D:prop><D:resourcetype/></D:prop></D:propstat>
  </D:response>
</D:multistatus>"#;

        let items = parse_propfind_xml(xml, "/dav", "moyureader/books/").unwrap();
        let keys: Vec<String> = items.into_iter().map(|i| i.key).collect();
        assert_eq!(
            keys,
            vec![
                "moyureader/books/book 1.zip".to_string(),
                "moyureader/books/deleted.json".to_string(),
            ]
        );
    }
}
