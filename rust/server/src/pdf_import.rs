use crate::store::NewBook;
use crate::txt_import;

/// 从 PDF 字节流提取纯文本并复用 TXT 分章/分段逻辑生成 NewBook。
pub fn process_pdf(data: &[u8], source_name: &str) -> Result<NewBook, String> {
    if data.is_empty() {
        return Err("PDF 文件为空".to_string());
    }
    let extracted = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem(data))
        .map_err(|_| "PDF 解析失败，文件可能已损坏或受加密保护".to_string())?
        .map_err(|err| format!("PDF 解析失败：{err}"))?;

    let trimmed = extracted.trim();
    if trimmed.is_empty() {
        return Err("PDF 中未提取到可读文本（暂不支持纯扫描图片型 PDF）".to_string());
    }

    txt_import::process_txt(trimmed.as_bytes(), source_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_pdf() {
        assert!(process_pdf(b"", "empty.pdf").is_err());
    }
}
