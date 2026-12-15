//! EPUB 导入管线（对应 reader3.py 的 `process_epub` + ebooklib 读取逻辑，
//! 以及 server.py 的 `_validate_epub`）。

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use roxmltree::{Document, Node, ParsingOptions};
use zip::result::ZipError;
use zip::ZipArchive;

use crate::book::{BookMetadata, TocEntry};
use crate::epub_util::{
    posix_dirname, posix_join, posix_normpath, posix_splitext, python_title, python_unquote,
    safe_image_filename, windows_basename,
};
use crate::html;
use crate::soup;
use crate::store::{NewBook, NewChapter};
use crate::txt_import;

const MAX_UNCOMPRESSED_BYTES: u64 = 1024 * 1024 * 1024;

const OPF_NS: &str = "http://www.idpf.org/2007/opf";
const DC_NS: &str = "http://purl.org/dc/elements/1.1/";
const DAISY_NS: &str = "http://www.daisy.org/z3986/2005/ncx/";
const CONTAINER_NS: &str = "urn:oasis:names:tc:opendocument:xmlns:container";

const IMAGE_MEDIA_TYPES: &[&str] = &[
    "image/jpeg",
    "image/jpg",
    "image/png",
    "image/svg+xml",
];

/// 与 ebooklib `EXTENSIONS` 相同的键顺序（dict 迭代顺序会影响同扩展名归属）。
const EXTENSIONS: &[(i32, &[&str])] = &[
    (1, &[".jpg", ".jpeg", ".gif", ".tiff", ".tif", ".png"]),
    (2, &[".css"]),
    (5, &[".svg"]),
    (6, &[".otf", ".woff", ".ttf"]),
    (3, &[".js"]),
    (4, &[".ncx"]),
    (7, &[".mov", ".mp4", ".avi", ".webm"]),
    (8, &[".mp3", ".ogg"]),
    (10, &[".jpg", ".jpeg", ".png"]),
    (11, &[".smil"]),
];

const COVER_BODY_HTML: &str = "<img alt=\"Cover\" src=\"\"/>\n";

/// 对应 server.py `_validate_epub`：仅检查 zip 结构、解压后总大小与是否有 HTML 条目。
pub fn validate_epub(path: &Path) -> Result<(), String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) => return Err(format!("读取 EPUB 失败：{err}")),
    };
    let mut archive = match ZipArchive::new(file) {
        Ok(archive) => archive,
        Err(ZipError::InvalidArchive(_)) | Err(ZipError::UnsupportedArchive(_)) => {
            return Err("不是有效的 EPUB 文件（无法解压）".to_string());
        }
        Err(ZipError::Io(_)) => {
            return Err("不是有效的 EPUB 文件（无法解压）".to_string());
        }
        Err(err) => return Err(format!("不是有效的 EPUB 文件（无法解压）：{err}")),
    };

    let mut total: u64 = 0;
    let mut has_html = false;
    for index in 0..archive.len() {
        let entry = match archive.by_index(index) {
            Ok(entry) => entry,
            Err(_) => return Err("不是有效的 EPUB 文件（无法解压）".to_string()),
        };
        total = total.saturating_add(entry.size());
        if total > MAX_UNCOMPRESSED_BYTES {
            return Err("EPUB 解压后体积过大，已拒绝导入".to_string());
        }
        let lower = entry.name().to_lowercase();
        if lower.ends_with(".html") || lower.ends_with(".xhtml") || lower.ends_with(".htm") {
            has_html = true;
        }
    }
    if !has_html {
        return Err("不是有效的 EPUB 文件（没有可阅读的 HTML 章节）".to_string());
    }
    Ok(())
}

struct ZipReader {
    archive: ZipArchive<File>,
}

impl ZipReader {
    fn new(file: File) -> Result<Self, String> {
        ZipArchive::new(file)
            .map(|archive| ZipReader { archive })
            .map_err(|err| err.to_string())
    }

    /// 对应 ebooklib `EpubReader.read_file`（先 normpath 再按名读取）。
    /// 条目不存在时返回 Python `KeyError` 风格的 `'<name>'`。
    fn read_file(&mut self, name: &str) -> Result<Vec<u8>, String> {
        let normalized = posix_normpath(name);
        let mut entry = match self.archive.by_name(&normalized) {
            Ok(entry) => entry,
            Err(ZipError::FileNotFound) => return Err(format!("'{normalized}'")),
            Err(ZipError::InvalidArchive(_)) => return Err(format!("'{normalized}'")),
            Err(err) => return Err(err.to_string()),
        };
        let mut buf = Vec::new();
        entry
            .read_to_end(&mut buf)
            .map_err(|err| err.to_string())?;
        Ok(buf)
    }
}

fn parse_xml(text: &str) -> Result<Document<'_>, String> {
    Document::parse_with_options(
        text,
        ParsingOptions {
            allow_dtd: true,
            nodes_limit: u32::MAX,
            ..Default::default()
        },
    )
    .map_err(|err| err.to_string())
}

fn extract_decl_encoding(prefix: &str) -> Option<String> {
    let lower = prefix.to_ascii_lowercase();
    let start = lower.find("<?xml")?;
    let end = lower[start..].find("?>")? + start;
    let decl = &lower[start..end];
    let enc_pos = decl.find("encoding")?;
    let rest = &decl[enc_pos + "encoding".len()..];
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let value_rest = &rest[1..];
    let value_end = value_rest.find(quote)?;
    Some(value_rest[..value_end].trim().to_string())
}

fn decode_utf32(bytes: &[u8], little_endian: bool) -> String {
    let mut out = String::new();
    let mut i = 0usize;
    while i + 4 <= bytes.len() {
        let chunk = [bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]];
        let cp = if little_endian {
            u32::from_le_bytes(chunk)
        } else {
            u32::from_be_bytes(chunk)
        };
        if let Some(ch) = char::from_u32(cp) {
            out.push(ch);
        }
        i += 4;
    }
    out
}

/// 按 BOM / XML 声明 / UTF-8 解码 XML 字节（approximation of lxml 编码探测）。
fn decode_xml_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        return decode_utf32(&bytes[4..], true);
    }
    if bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return decode_utf32(&bytes[4..], false);
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (text, _, _) = encoding_rs::UTF_16LE.decode(&bytes[2..]);
        return text.into_owned();
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (text, _, _) = encoding_rs::UTF_16BE.decode(&bytes[2..]);
        return text.into_owned();
    }
    if bytes.len() >= 4 && bytes[0] == 0x3C && bytes[1] == 0x00 && bytes[3] == 0x00 {
        let (text, _, _) = encoding_rs::UTF_16LE.decode(bytes);
        return text.into_owned();
    }
    if bytes.len() >= 4 && bytes[0] == 0x00 && bytes[1] == 0x3C && bytes[2] == 0x00 {
        let (text, _, _) = encoding_rs::UTF_16BE.decode(bytes);
        return text.into_owned();
    }
    let head_len = bytes.len().min(512);
    let ascii_head: String = bytes[..head_len]
        .iter()
        .map(|&byte| if byte < 0x80 { byte as char } else { '\u{FFFD}' })
        .collect();
    if let Some(encoding) = extract_decl_encoding(&ascii_head) {
        if !encoding.eq_ignore_ascii_case("utf-8") && !encoding.eq_ignore_ascii_case("utf8") {
            if let Some(enc) = encoding_rs::Encoding::for_label(encoding.as_bytes()) {
                let (text, _, _) = enc.decode(bytes);
                return text.into_owned();
            }
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn is_opf_node(node: &Node<'_, '_>, local: &str) -> bool {
    node.is_element()
        && node.tag_name().namespace() == Some(OPF_NS)
        && node.tag_name().name() == local
}

fn find_direct_opf<'a, 'b>(parent: Node<'a, 'b>, local: &str) -> Option<Node<'a, 'b>> {
    parent.children().find(|child| is_opf_node(child, local))
}

/// 从 `{OPF}metadata` 中按 ebooklib `_load_metadata` 的规则提取 DC 字段。
fn extract_metadata(metadata: Node<'_, '_>) -> Result<BookMetadata, String> {
    let has_dc = metadata.namespaces().any(|ns| ns.uri() == DC_NS);
    if !has_dc {
        return Err(format!("'{DC_NS}'"));
    }

    let mut entries: Vec<(String, Option<String>)> = Vec::new();
    for child in metadata.children().filter(Node::is_element) {
        let tag = child.tag_name();
        let ns = tag.namespace();
        let local = tag.name();
        let text = child.text().map(|value| value.to_string());

        // `t.tag == default_ns + "meta"` 只在无命名空间且本地名为 meta 时成立
        if ns.is_none() && local == "meta" {
            let Some(name_attr) = child.attribute("name") else {
                continue;
            };
            let (prefix, name) = match name_attr.find(':') {
                Some(pos) => (Some(&name_attr[..pos]), &name_attr[pos + 1..]),
                None => (None, name_attr),
            };
            let entry_ns = child
                .namespaces()
                .find(|ns| ns.name() == prefix)
                .map(|ns| ns.uri().to_string());
            if entry_ns.as_deref() == Some(DC_NS) {
                entries.push((name.to_string(), text));
            }
        } else {
            let entry_ns = match ns {
                Some(uri) => Some(uri.to_string()),
                None => child
                    .namespaces()
                    .find(|ns| ns.name().is_none())
                    .map(|ns| ns.uri().to_string()),
            };
            if entry_ns.as_deref() == Some(DC_NS) {
                entries.push((local.to_string(), text));
            }
        }
    }

    let values_for = |key: &str| -> Vec<Option<String>> {
        entries
            .iter()
            .filter(|(name, _)| name == key)
            .map(|(_, value)| value.clone())
            .collect()
    };
    let first_value = |key: &str| -> Option<Option<String>> { values_for(key).into_iter().next() };

    let title = first_value("title")
        .and_then(|value| value)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Untitled".to_string());
    let language = first_value("language")
        .and_then(|value| value)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "en".to_string());
    let authors = values_for("creator");
    let description = first_value("description").and_then(|value| value);
    let publisher = first_value("publisher").and_then(|value| value);
    let date = first_value("date").and_then(|value| value);
    let identifiers = values_for("identifier");
    let subjects = values_for("subject");

    Ok(BookMetadata {
        title,
        language,
        authors,
        description,
        publisher,
        date,
        identifiers,
        subjects,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    Html,
    Nav,
    CoverHtml,
    Ncx,
    Smil,
    CoverImage,
    Image,
    Other,
}

#[derive(Debug, Clone)]
struct Item {
    id: String,
    file_name: String,
    kind: ItemKind,
    content: Vec<u8>,
}

impl Item {
    fn item_type(&self) -> i32 {
        match self.kind {
            ItemKind::Html | ItemKind::Nav | ItemKind::CoverHtml => 9,
            ItemKind::CoverImage => 10,
            ItemKind::Image => 1,
            _ => guess_type_by_extension(&self.file_name),
        }
    }
}

fn guess_type_by_extension(file_name: &str) -> i32 {
    let (_, ext) = posix_splitext(file_name);
    let ext = ext.to_lowercase();
    for (item_type, exts) in EXTENSIONS {
        if exts.contains(&ext.as_str()) {
            return *item_type;
        }
    }
    0
}

struct IdCounters {
    html: u32,
    image: u32,
    statik: u32,
}

impl IdCounters {
    fn new() -> Self {
        IdCounters {
            html: 0,
            image: 0,
            statik: 0,
        }
    }
}

fn load_manifest(
    root: Node<'_, '_>,
    reader: &mut ZipReader,
    opf_dir: &str,
) -> Result<Vec<Item>, String> {
    let manifest = find_direct_opf(root, "manifest").ok_or_else(|| "manifest".to_string())?;
    let mut items: Vec<Item> = Vec::new();
    let mut counters = IdCounters::new();

    for node in manifest.children().filter(Node::is_element) {
        if !is_opf_node(&node, "item") {
            continue;
        }
        let media_type_raw = node.attribute("media-type").map(|value| value.to_string());
        let media_type = match media_type_raw.as_deref() {
            Some("image/jpg") => Some("image/jpeg".to_string()),
            Some(other) => Some(other.to_string()),
            None => None,
        };
        let properties_raw = node.attribute("properties").unwrap_or("");
        let properties: Vec<&str> = if properties_raw.is_empty() {
            Vec::new()
        } else {
            properties_raw.split(' ').collect()
        };
        let id_attr = node.attribute("id").map(|value| value.to_string());
        let href_raw = node
            .attribute("href")
            .ok_or_else(|| "'NoneType' object is not subscriptable".to_string())?
            .to_string();
        let href = python_unquote(&href_raw);

        let (mut id, file_name, kind, read_name) = match media_type.as_deref() {
            Some("application/x-dtbncx+xml") => (
                id_attr.clone(),
                href.clone(),
                ItemKind::Ncx,
                posix_join(opf_dir, &href),
            ),
            Some("application/smil+xml") => (
                id_attr.clone(),
                href.clone(),
                ItemKind::Smil,
                posix_join(opf_dir, &href),
            ),
            Some("application/xhtml+xml") => {
                if properties.contains(&"nav") {
                    (
                        id_attr.clone(),
                        href.clone(),
                        ItemKind::Nav,
                        posix_join(opf_dir, &href_raw),
                    )
                } else if properties.contains(&"cover") {
                    (
                        Some("cover".to_string()),
                        "cover.xhtml".to_string(),
                        ItemKind::CoverHtml,
                        posix_join(opf_dir, &href),
                    )
                } else {
                    (
                        id_attr.clone(),
                        href.clone(),
                        ItemKind::Html,
                        posix_join(opf_dir, &href),
                    )
                }
            }
            Some(media) if IMAGE_MEDIA_TYPES.contains(&media) => {
                if properties.contains(&"cover-image") {
                    (
                        id_attr.clone(),
                        href.clone(),
                        ItemKind::CoverImage,
                        posix_join(opf_dir, &href),
                    )
                } else {
                    (
                        id_attr.clone(),
                        href.clone(),
                        ItemKind::Image,
                        posix_join(opf_dir, &href),
                    )
                }
            }
            _ => (
                id_attr.clone(),
                href.clone(),
                ItemKind::Other,
                posix_join(opf_dir, &href),
            ),
        };

        if id.as_deref().map(|value| value.is_empty()).unwrap_or(true) {
            match kind {
                ItemKind::Html | ItemKind::Nav => {
                    id = Some(format!("chapter_{}", counters.html));
                    counters.html += 1;
                }
                ItemKind::Image => {
                    id = Some(format!("image_{}", counters.image));
                    counters.image += 1;
                }
                _ => {
                    id = Some(format!("static_{}", counters.statik));
                    counters.statik += 1;
                }
            }
        }

        let content = reader.read_file(&read_name)?;
        items.push(Item {
            id: id.unwrap_or_default(),
            file_name,
            kind,
            content,
        });
    }
    Ok(items)
}

enum RawToc {
    Link {
        title: String,
        href: String,
    },
    Section {
        title: String,
        href: String,
        children: Vec<RawToc>,
    },
}

fn split_href(href: &str) -> (String, String) {
    match href.find('#') {
        Some(index) => {
            let file_href = &href[..index];
            let rest = &href[index + 1..];
            let anchor = rest.split('#').next().unwrap_or("");
            (file_href.to_string(), anchor.to_string())
        }
        None => (href.to_string(), String::new()),
    }
}

fn toc_from_raw(items: Vec<RawToc>) -> Vec<TocEntry> {
    items
        .into_iter()
        .map(|item| match item {
            RawToc::Link { title, href } => {
                let (file_href, anchor) = split_href(&href);
                TocEntry {
                    title,
                    href,
                    file_href,
                    anchor,
                    children: Vec::new(),
                }
            }
            RawToc::Section {
                title,
                href,
                children,
            } => {
                let (file_href, anchor) = split_href(&href);
                TocEntry {
                    title,
                    href,
                    file_href,
                    anchor,
                    children: toc_from_raw(children),
                }
            }
        })
        .collect()
}

/// NCX `_get_children` 的返回：根节点返回列表，其余返回节点（Link 或带子节点的 Section）。
enum NcxResult {
    List(Vec<NcxNode>),
    Node(NcxNode),
}

enum NcxNode {
    Link { title: String, href: String },
    Section {
        title: String,
        href: String,
        children: Vec<NcxNode>,
    },
}

fn ncx_first_child_text(node: Node<'_, '_>) -> Result<String, String> {
    let first = node
        .children()
        .find(|child| !child.is_text())
        .ok_or_else(|| "list index out of range".to_string())?;
    Ok(first.text().unwrap_or("").to_string())
}

fn ncx_children(node: Node<'_, '_>, depth: usize) -> Result<NcxResult, String> {
    let mut label = String::new();
    let mut content = String::new();
    let mut children: Vec<NcxResult> = Vec::new();

    for child in node.children().filter(Node::is_element) {
        let tag = child.tag_name();
        if tag.namespace() != Some(DAISY_NS) {
            continue;
        }
        match tag.name() {
            "navLabel" => {
                label = ncx_first_child_text(child)?;
            }
            "content" => {
                content = child.attribute("src").unwrap_or("").to_string();
            }
            "navPoint" => {
                children.push(ncx_children(child, depth + 1)?);
            }
            _ => {}
        }
    }

    if !children.is_empty() {
        if depth == 0 {
            let mut list = Vec::with_capacity(children.len());
            for item in children {
                match item {
                    NcxResult::Node(node) => list.push(node),
                    NcxResult::List(nested) => list.extend(nested),
                }
            }
            return Ok(NcxResult::List(list));
        }
        let mut child_nodes = Vec::with_capacity(children.len());
        for item in children {
            match item {
                NcxResult::Node(node) => child_nodes.push(node),
                NcxResult::List(nested) => child_nodes.extend(nested),
            }
        }
        return Ok(NcxResult::Node(NcxNode::Section {
            title: label,
            href: content,
            children: child_nodes,
        }));
    }
    Ok(NcxResult::Node(NcxNode::Link {
        title: label,
        href: content,
    }))
}

fn ncx_nodes_to_raw(nodes: Vec<NcxNode>) -> Vec<RawToc> {
    nodes
        .into_iter()
        .map(|node| match node {
            NcxNode::Link { title, href } => RawToc::Link { title, href },
            NcxNode::Section {
                title,
                href,
                children,
            } => RawToc::Section {
                title,
                href,
                children: ncx_nodes_to_raw(children),
            },
        })
        .collect()
}

fn parse_ncx(content: &[u8]) -> Result<Vec<RawToc>, String> {
    let text = decode_xml_bytes(content);
    let doc = parse_xml(&text)?;
    let root = doc.root_element();
    let nav_map = root
        .children()
        .find(|child| {
            child.is_element()
                && child.tag_name().namespace() == Some(DAISY_NS)
                && child.tag_name().name() == "navMap"
        })
        .ok_or_else(|| "'NoneType' object has no attribute 'getchildren'".to_string())?;
    match ncx_children(nav_map, 0)? {
        NcxResult::List(nodes) => Ok(ncx_nodes_to_raw(nodes)),
        NcxResult::Node(_) => Err("'Link' object is not iterable".to_string()),
    }
}

fn parse_nav_list(
    doc: &html::LDoc,
    list_node: usize,
    base_path: &str,
) -> Result<Vec<RawToc>, String> {
    let mut items = Vec::new();
    for item_node in doc.child_elements(list_node, "li") {
        let sublist = doc.find_direct(item_node, "ol");
        let link = doc.find_direct(item_node, "a");
        if let Some(sub) = sublist {
            let first = doc
                .first_child_node(item_node)
                .ok_or_else(|| "child index out of range".to_string())?;
            let title = doc.text_content(first)?;
            let children = parse_nav_list(doc, sub, base_path)?;
            let href = link
                .and_then(|link_id| doc.attr(link_id, "href"))
                .filter(|href| !href.is_empty())
                .map(|href| posix_normpath(&posix_join(base_path, href)));
            items.push(RawToc::Section {
                title,
                href: href.unwrap_or_default(),
                children,
            });
        } else if let Some(link_id) = link {
            if let Some(href_raw) = doc.attr(link_id, "href") {
                if !href_raw.is_empty() {
                    let title = doc.text_content(link_id)?;
                    let href = posix_normpath(&posix_join(base_path, href_raw));
                    items.push(RawToc::Link { title, href });
                }
            }
        }
    }
    Ok(items)
}

fn has_section(items: &[RawToc]) -> bool {
    items.iter().any(|item| match item {
        RawToc::Section { .. } => true,
        RawToc::Link { .. } => false,
    })
}

/// 对应 `_parse_nav`：`navtype == "toc"` 返回目录；`"pages"` 只做解析校验（结果不进入 v4 manifest）。
fn parse_nav(content: &[u8], base_path: &str, navtype: &str) -> Result<Option<Vec<RawToc>>, String> {
    let doc = html::parse_html_bytes(content);
    if navtype == "toc" {
        let nav_node = doc
            .find_by_tag_and_any_attr("nav", "toc")
            .ok_or_else(|| "list index out of range".to_string())?;
        let ol = doc
            .find_direct(nav_node, "ol")
            .ok_or_else(|| "'NoneType' object has no attribute 'findall'".to_string())?;
        return Ok(Some(parse_nav_list(&doc, ol, base_path)?));
    }
    let Some(nav_node) = doc.find_by_tag_and_any_attr("nav", "page-list") else {
        return Ok(None);
    };
    let ol = doc
        .find_direct(nav_node, "ol")
        .ok_or_else(|| "'NoneType' object has no attribute 'findall'".to_string())?;
    let pages = parse_nav_list(&doc, ol, base_path)?;
    if has_section(&pages) {
        return Err("'tuple' object has no attribute 'href'".to_string());
    }
    Ok(Some(pages))
}

fn fallback_toc(items: &[Item]) -> Vec<TocEntry> {
    let mut toc = Vec::new();
    for item in items {
        if item.item_type() != 9 {
            continue;
        }
        let name = &item.file_name;
        let replaced = name
            .replace(".html", "")
            .replace(".xhtml", "")
            .replace('_', " ");
        toc.push(TocEntry {
            title: python_title(&replaced),
            href: name.clone(),
            file_href: name.clone(),
            anchor: String::new(),
            children: Vec::new(),
        });
    }
    toc
}

struct OrderedImageMap {
    entries: Vec<(String, String)>,
}

impl OrderedImageMap {
    fn new() -> Self {
        OrderedImageMap {
            entries: Vec::new(),
        }
    }

    fn insert(&mut self, key: String, value: String) {
        if let Some((_, existing)) = self.entries.iter_mut().find(|(k, _)| k == &key) {
            *existing = value;
        } else {
            self.entries.push((key, value));
        }
    }

    fn to_hash_map(&self) -> HashMap<String, String> {
        self.entries.iter().cloned().collect()
    }
}

/// 对应 reader3.py `process_epub(epub_path, output_dir)`。
pub fn process_epub(epub_path: &Path, output_dir: &Path) -> Result<NewBook, String> {
    let file = File::open(epub_path).map_err(|err| format!("读取 EPUB 失败：{err}"))?;
    let mut reader = ZipReader::new(file).map_err(|err| err.to_string())?;

    // 1. container.xml -> opf 路径
    let container_bytes = reader.read_file("META-INF/container.xml")?;
    let container_text = decode_xml_bytes(&container_bytes);
    let container_doc = parse_xml(&container_text)?;
    let mut opf_file = String::new();
    for node in container_doc.descendants().filter(Node::is_element) {
        if node.tag_name().namespace() == Some(CONTAINER_NS)
            && node.tag_name().name() == "rootfile"
            && node.attribute("media-type").is_some()
            && node.attribute("media-type") == Some("application/oebps-package+xml")
        {
            if let Some(full_path) = node.attribute("full-path") {
                opf_file = full_path.to_string();
            }
        }
    }
    let opf_dir = posix_dirname(&opf_file);

    // 2. OPF
    let opf_bytes = match reader.read_file(&opf_file) {
        Ok(bytes) => bytes,
        Err(_) => return Err("'Can not find container file'".to_string()),
    };
    let opf_text = decode_xml_bytes(&opf_bytes);
    let opf_doc = parse_xml(&opf_text)?;
    let package = opf_doc.root_element();

    let metadata_node = find_direct_opf(package, "metadata")
        .ok_or_else(|| "'NoneType' object has no attribute 'nsmap'".to_string())?;
    let metadata = extract_metadata(metadata_node)?;

    let items = load_manifest(package, &mut reader, &opf_dir)?;

    let spine_node = find_direct_opf(package, "spine")
        .ok_or_else(|| "'NoneType' object has no attribute '__iter__'".to_string())?;
    let spine: Vec<Option<String>> = spine_node
        .children()
        .filter(Node::is_element)
        .map(|node| node.attribute("idref").map(|value| value.to_string()))
        .collect();
    let toc_id = spine_node.attribute("toc").unwrap_or("").to_string();

    let find_item_by_id = |items: &[Item], id: Option<&str>| -> Option<usize> {
        let id = id?;
        items.iter().position(|item| item.id == id)
    };

    let nav_index = items.iter().position(|item| item.kind == ItemKind::Nav);

    // 3. TOC（与 ebooklib read_epub(ignore_ncx=True) 一致：
    //    有 nav 时只解析 nav；否则若有 spine@toc 则解析 NCX）
    let mut raw_toc: Vec<RawToc> = Vec::new();
    if let Some(nav_idx) = nav_index {
        let nav_item = &items[nav_idx];
        let base_path = posix_dirname(&nav_item.file_name);
        if let Some(toc) = parse_nav(&nav_item.content, &base_path, "toc")? {
            raw_toc = toc;
        }
        parse_nav(&nav_item.content, &base_path, "pages")?;
    } else if !toc_id.is_empty() {
        let Some(ncx_idx) = find_item_by_id(&items, Some(toc_id.as_str())) else {
            return Err("'NoneType' object has no attribute 'get_name'".to_string());
        };
        let ncx_item = &items[ncx_idx];
        let ncx_path = posix_join(&opf_dir, &ncx_item.file_name);
        let ncx_bytes = match reader.read_file(&ncx_path) {
            Ok(bytes) => bytes,
            Err(_) => return Err("'Can not find ncx file.'".to_string()),
        };
        raw_toc = parse_ncx(&ncx_bytes)?;
    }

    let mut toc = toc_from_raw(raw_toc);
    if toc.is_empty() {
        toc = fallback_toc(&items);
    }

    // 4. 图片提取
    if output_dir.exists() {
        let _ = fs::remove_dir_all(output_dir);
    }
    let images_dir = output_dir.join("images");
    fs::create_dir_all(&images_dir).map_err(|err| err.to_string())?;

    let mut image_map = OrderedImageMap::new();
    for item in &items {
        if item.item_type() != 1 {
            continue;
        }
        let original_fname = windows_basename(&item.file_name);
        let safe_fname = safe_image_filename(&original_fname);
        let local_path = images_dir.join(&safe_fname);
        fs::write(&local_path, &item.content).map_err(|err| err.to_string())?;
        let rel_path = format!("images/{safe_fname}");
        image_map.insert(item.file_name.clone(), rel_path.clone());
        image_map.insert(original_fname, rel_path);
    }
    let image_lookup = image_map.to_hash_map();

    // 5. 正文章节（按 spine 顺序）
    let mut chapters: Vec<NewChapter> = Vec::new();
    for (index, idref) in spine.iter().enumerate() {
        let Some(item_idx) = find_item_by_id(&items, idref.as_deref()) else {
            continue;
        };
        let item = &items[item_idx];
        if item.item_type() != 9 {
            continue;
        }
        let content = if item.kind == ItemKind::CoverHtml {
            COVER_BODY_HTML.to_string()
        } else {
            soup::process_chapter_html(&item.content, &image_lookup)
        };
        chapters.push(NewChapter {
            id: idref.clone().unwrap_or_default(),
            href: item.file_name.clone(),
            title: format!("Section {}", index + 1),
            order: index as i64,
            content,
        });
    }

    // 6. 汇总
    let source_file = epub_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(NewBook {
        metadata,
        source_file,
        processed_at: txt_import::now_iso(),
        toc,
        images: image_map.entries,
        chapters,
    })
}
