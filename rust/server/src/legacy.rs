//! 旧版 `book.pkl` 读取与迁移（对应 book_store.py 的 legacy / migrate 逻辑）。
//!
//! Python 端把 `Book` dataclass 整本 pickle。这里实现一个只覆盖基础类型与
//! dataclass 对象（NEWOBJ / BUILD / GLOBAL）的最小 unpickler，读取旧书后迁移成
//! manifest v4 + chapters/NNNN.html，校验正文一致，再把 `book.pkl` 改名为
//! `book.pkl.bak`。

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Mutex;

use crate::book::{BookMetadata, TocEntry};
use crate::store::{self, NewBook, NewChapter};
use crate::txt_import::now_iso;

const LEGACY_NAME: &str = "book.pkl";
const MANIFEST_NAME: &str = "manifest.json";
const CHAPTERS_DIR: &str = "chapters";

static MIGRATE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone)]
struct Object {
    class: String,
    fields: Vec<(String, Val)>,
}

#[derive(Debug, Clone)]
enum Val {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Rc<String>),
    Bytes(Vec<u8>),
    List(Rc<RefCell<Vec<Val>>>),
    Tuple(Vec<Val>),
    Dict(Rc<RefCell<Vec<(Val, Val)>>>),
    Set(Rc<RefCell<Vec<Val>>>),
    Global(String, String),
    Object(Rc<RefCell<Object>>),
}

impl Val {
    fn str_value(&self) -> Option<String> {
        match self {
            Val::Str(value) => Some((**value).clone()),
            Val::Bytes(bytes) => Some(String::from_utf8_lossy(bytes).into_owned()),
            _ => None,
        }
    }

    fn as_string(&self) -> String {
        self.str_value().unwrap_or_else(|| match self {
            Val::Null => String::new(),
            Val::Bool(value) => value.to_string(),
            Val::Int(value) => value.to_string(),
            Val::Float(value) => value.to_string(),
            _ => String::new(),
        })
    }

    fn as_opt_string(&self) -> Option<String> {
        match self {
            Val::Null => None,
            _ => self.str_value(),
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            Val::Int(value) => Some(*value),
            Val::Bool(value) => Some(if *value { 1 } else { 0 }),
            Val::Str(text) => text.trim().parse::<i64>().ok(),
            _ => None,
        }
    }

    fn list_items(&self) -> Vec<Val> {
        match self {
            Val::List(items) => items.borrow().clone(),
            Val::Set(items) => items.borrow().clone(),
            Val::Tuple(items) => items.clone(),
            _ => Vec::new(),
        }
    }
}

impl Object {
    fn field(&self, name: &str) -> Option<Val> {
        let key = name.to_string();
        self.fields
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, value)| value.clone())
    }
}

struct Unpickler<'a> {
    data: &'a [u8],
    pos: usize,
    stack: Vec<Option<Val>>, // None = MARK
    memo: Vec<Option<Val>>,
}

impl<'a> Unpickler<'a> {
    fn new(data: &'a [u8]) -> Self {
        Unpickler {
            data,
            pos: 0,
            stack: Vec::new(),
            memo: Vec::new(),
        }
    }

    fn error(&self, message: &str) -> String {
        format!("读取 book.pkl 失败：{message}（偏移 {}）", self.pos)
    }

    fn peek(&self) -> Result<u8, String> {
        self.data
            .get(self.pos)
            .copied()
            .ok_or_else(|| self.error("数据意外结束"))
    }

    fn read_byte(&mut self) -> Result<u8, String> {
        let byte = self.peek()?;
        self.pos += 1;
        Ok(byte)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| self.error("长度溢出"))?;
        let slice = self
            .data
            .get(self.pos..end)
            .ok_or_else(|| self.error("数据意外结束"))?;
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u16_le(&mut self) -> Result<u16, String> {
        let bytes = self.read_bytes(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn read_i32_le(&mut self) -> Result<i32, String> {
        let bytes = self.read_bytes(4)?;
        Ok(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_u32_le(&mut self) -> Result<u32, String> {
        let bytes = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn read_u64_le(&mut self) -> Result<u64, String> {
        let bytes = self.read_bytes(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn read_line_bytes(&mut self) -> Result<Vec<u8>, String> {
        let start = self.pos;
        while self.pos < self.data.len() {
            if self.data[self.pos] == b'\n' {
                let line = self.data[start..self.pos].to_vec();
                self.pos += 1;
                return Ok(line);
            }
            self.pos += 1;
        }
        Err(self.error("数据意外结束"))
    }

    fn read_line_text(&mut self) -> Result<String, String> {
        let mut bytes = self.read_line_bytes()?;
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn read_long_le(&mut self, len: usize) -> Result<i64, String> {
        let bytes = self.read_bytes(len)?;
        if bytes.is_empty() {
            return Ok(0);
        }
        let negative = bytes[bytes.len() - 1] & 0x80 != 0;
        let mut value: i64 = if negative { -1 } else { 0 };
        for byte in bytes.iter().rev() {
            value = value.wrapping_shl(8).wrapping_add(*byte as i64);
        }
        // 超出 i64 时按低 64 位截断；这些值只用于 order 等普通整数
        Ok(value)
    }

    fn push(&mut self, value: Val) {
        self.stack.push(Some(value));
    }

    fn pop(&mut self) -> Result<Val, String> {
        match self.stack.pop() {
            Some(Some(value)) => Ok(value),
            Some(None) => Err(self.error("栈操作遇到 MARK")),
            None => Err(self.error("栈为空")),
        }
    }

    fn pop_mark_items(&mut self) -> Result<Vec<Val>, String> {
        let mut items = Vec::new();
        loop {
            match self.stack.pop() {
                Some(Some(value)) => items.push(value),
                Some(None) => break,
                None => return Err(self.error("缺少 MARK")),
            }
        }
        items.reverse();
        Ok(items)
    }

    fn memo_put(&mut self, index: usize, value: Val) -> Result<(), String> {
        if index > 1_000_000 {
            return Err(self.error("memo 下标异常"));
        }
        if self.memo.len() <= index {
            self.memo.resize(index + 1, None);
        }
        self.memo[index] = Some(value);
        Ok(())
    }

    fn memo_get(&self, index: usize) -> Result<Val, String> {
        self.memo
            .get(index)
            .and_then(|item| item.clone())
            .ok_or_else(|| self.error(&format!("memo 缺少下标 {index}")))
    }

    fn decode_py_string(&mut self, raw: &[u8], unicode_mode: bool) -> String {
        let mut out = String::new();
        let mut i = 0usize;
        while i < raw.len() {
            let byte = raw[i];
            if byte == b'\\' && i + 1 < raw.len() {
                i += 1;
                let esc = raw[i];
                match esc {
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'\\' => out.push('\\'),
                    b'\'' => out.push('\''),
                    b'"' => out.push('"'),
                    b'0'..=b'7' => {
                        let mut value = 0u32;
                        let mut count = 0;
                        while count < 3 && i < raw.len() {
                            let ch = raw[i];
                            if !(b'0'..=b'7').contains(&ch) {
                                break;
                            }
                            value = value * 8 + (ch - b'0') as u32;
                            i += 1;
                            count += 1;
                        }
                        i -= 1;
                        if let Some(ch) = char::from_u32(value) {
                            out.push(ch);
                        }
                    }
                    b'x' | b'u' | b'U' => {
                        let digits = match esc {
                            b'x' => 2,
                            b'u' => 4,
                            _ => 8,
                        };
                        let start = i + 1;
                        let end = (start + digits).min(raw.len());
                        if end - start == digits {
                            let text = String::from_utf8_lossy(&raw[start..end]);
                            if let Ok(value) = u32::from_str_radix(&text, 16) {
                                if let Some(ch) = char::from_u32(value) {
                                    out.push(ch);
                                }
                            }
                        }
                        i = end;
                        continue;
                    }
                    other => {
                        let _ = unicode_mode;
                        out.push(other as char);
                    }
                }
                i += 1;
            } else if unicode_mode && byte >= 0x80 {
                // \\uXXXX 之外的 UTF-8 片段
                let start = i;
                while i < raw.len() && raw[i] >= 0x80 {
                    i += 1;
                }
                out.push_str(&String::from_utf8_lossy(&raw[start..i]));
            } else {
                out.push(byte as char);
                i += 1;
            }
        }
        out
    }

    fn load(&mut self) -> Result<Val, String> {
        loop {
            let op = self.read_byte()?;
            match op {
                b'\x80' => {
                    let _protocol = self.read_u8()?;
                }
                b'\x95' => {
                    // FRAME: 8 字节长度，读取内容时不需要真的按帧处理
                    let _ = self.read_u64_le()?;
                }
                b'.' => break,
                b'\x85' => {
                    let a = self.pop()?;
                    self.push(Val::Tuple(vec![a]));
                }
                b'\x86' => {
                    let b = self.pop()?;
                    let a = self.pop()?;
                    self.push(Val::Tuple(vec![a, b]));
                }
                b'\x87' => {
                    let c = self.pop()?;
                    let b = self.pop()?;
                    let a = self.pop()?;
                    self.push(Val::Tuple(vec![a, b, c]));
                }
                b'N' => self.push(Val::Null),
                b'\x88' => self.push(Val::Bool(true)),
                b'\x89' => self.push(Val::Bool(false)),
                b'(' => self.stack.push(None),
                b'0' => {
                    let _ = self.pop()?;
                }
                b'1' => {
                    let _ = self.pop_mark_items()?;
                }
                b'2' => {
                    let top = self
                        .stack
                        .last()
                        .cloned()
                        .ok_or_else(|| self.error("栈为空"))?;
                    self.stack.push(top);
                }
                b')' => self.push(Val::Tuple(Vec::new())),
                b']' => self.push(Val::List(Rc::new(RefCell::new(Vec::new())))),
                b'}' => self.push(Val::Dict(Rc::new(RefCell::new(Vec::new())))),
                b'\x8f' => self.push(Val::Set(Rc::new(RefCell::new(Vec::new())))),
                b'J' => {
                    let value = self.read_i32_le()?;
                    self.push(Val::Int(value as i64));
                }
                b'K' => {
                    let value = self.read_u8()?;
                    self.push(Val::Int(value as i64));
                }
                b'M' => {
                    let value = self.read_u16_le()?;
                    self.push(Val::Int(value as i64));
                }
                b'I' => {
                    let text = self.read_line_text()?;
                    let value = match text.as_str() {
                        "00" => Val::Bool(false),
                        "01" => Val::Bool(true),
                        _ => Val::Int(text.trim().parse().unwrap_or(0)),
                    };
                    self.push(value);
                }
                b'L' => {
                    let text = self.read_line_text()?;
                    let trimmed = text.trim_end_matches('L');
                    self.push(Val::Int(trimmed.trim().parse().unwrap_or(0)));
                }
                b'\x8a' => {
                    let len = self.read_u8()? as usize;
                    let value = self.read_long_le(len)?;
                    self.push(Val::Int(value));
                }
                b'\x8b' => {
                    let len = self.read_i32_le()?;
                    if len < 0 {
                        return Err(self.error("LONG4 长度为负"));
                    }
                    let value = self.read_long_le(len as usize)?;
                    self.push(Val::Int(value));
                }
                b'F' => {
                    let text = self.read_line_text()?;
                    self.push(Val::Float(text.trim().parse().unwrap_or(0.0)));
                }
                b'G' => {
                    let bytes = self.read_bytes(8)?;
                    let mut raw = [0u8; 8];
                    raw.copy_from_slice(bytes);
                    self.push(Val::Float(f64::from_be_bytes(raw)));
                }
                b'X' => {
                    let len = self.read_u32_le()? as usize;
                    let bytes = self.read_bytes(len)?;
                    self.push(Val::Str(Rc::new(
                        String::from_utf8_lossy(bytes).into_owned(),
                    )));
                }
                b'\x8c' => {
                    let len = self.read_u8()? as usize;
                    let bytes = self.read_bytes(len)?;
                    self.push(Val::Str(Rc::new(
                        String::from_utf8_lossy(bytes).into_owned(),
                    )));
                }
                b'\x8d' => {
                    let len = self.read_u64_le()? as usize;
                    let bytes = self.read_bytes(len)?;
                    self.push(Val::Str(Rc::new(
                        String::from_utf8_lossy(bytes).into_owned(),
                    )));
                }
                b'V' => {
                    let bytes = self.read_line_bytes()?;
                    let text = self.decode_py_string(&bytes, true);
                    self.push(Val::Str(Rc::new(text)));
                }
                b'S' => {
                    let text = self.read_line_text()?;
                    let inner = text.trim();
                    let unquoted = if inner.len() >= 2
                        && ((inner.starts_with('\'') && inner.ends_with('\''))
                            || (inner.starts_with('"') && inner.ends_with('"')))
                    {
                        &inner[1..inner.len() - 1]
                    } else {
                        inner
                    };
                    let decoded = self.decode_py_string(unquoted.as_bytes(), false);
                    self.push(Val::Str(Rc::new(decoded)));
                }
                b'T' => {
                    let len = self.read_i32_le()?;
                    let bytes = self.read_bytes(len.max(0) as usize)?;
                    self.push(Val::Bytes(bytes.to_vec()));
                }
                b'U' => {
                    let len = self.read_u8()? as usize;
                    let bytes = self.read_bytes(len)?;
                    self.push(Val::Bytes(bytes.to_vec()));
                }
                b'B' => {
                    let len = self.read_u32_le()? as usize;
                    let bytes = self.read_bytes(len)?;
                    self.push(Val::Bytes(bytes.to_vec()));
                }
                b'C' => {
                    let len = self.read_u8()? as usize;
                    let bytes = self.read_bytes(len)?;
                    self.push(Val::Bytes(bytes.to_vec()));
                }
                b'\x8e' => {
                    let len = self.read_u64_le()? as usize;
                    let bytes = self.read_bytes(len)?;
                    self.push(Val::Bytes(bytes.to_vec()));
                }
                b'\x96' => {
                    let len = self.read_u64_le()? as usize;
                    let bytes = self.read_bytes(len)?;
                    self.push(Val::Bytes(bytes.to_vec()));
                }
                b'a' => {
                    let item = self.pop()?;
                    let list = self.pop()?;
                    if let Val::List(items) = list {
                        items.borrow_mut().push(item);
                        self.push(Val::List(items));
                    } else {
                        return Err(self.error("APPEND 目标不是 list"));
                    }
                }
                b'e' => {
                    let items = self.pop_mark_items()?;
                    let list = self.pop()?;
                    if let Val::List(target) = list {
                        target.borrow_mut().extend(items);
                        self.push(Val::List(target));
                    } else {
                        return Err(self.error("APPENDS 目标不是 list"));
                    }
                }
                b'l' => {
                    let items = self.pop_mark_items()?;
                    self.push(Val::List(Rc::new(RefCell::new(items))));
                }
                b't' => {
                    let items = self.pop_mark_items()?;
                    self.push(Val::Tuple(items));
                }
                b'd' => {
                    let items = self.pop_mark_items()?;
                    if items.len() % 2 != 0 {
                        return Err(self.error("DICT 键值数量不一致"));
                    }
                    let mut pairs = Vec::with_capacity(items.len() / 2);
                    let mut iter = items.into_iter();
                    while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
                        pairs.push((key, value));
                    }
                    self.push(Val::Dict(Rc::new(RefCell::new(pairs))));
                }
                b's' => {
                    let value = self.pop()?;
                    let key = self.pop()?;
                    let dict = self.pop()?;
                    if let Val::Dict(target) = dict {
                        let mut guard = target.borrow_mut();
                        if let Some(slot) = guard.iter_mut().find(|(k, _)| val_eq(k, &key)) {
                            slot.1 = value;
                        } else {
                            guard.push((key, value));
                        }
                        drop(guard);
                        self.push(Val::Dict(target));
                    } else {
                        return Err(self.error("SETITEM 目标不是 dict"));
                    }
                }
                b'u' => {
                    let items = self.pop_mark_items()?;
                    let dict = self.pop()?;
                    if items.len() % 2 != 0 {
                        return Err(self.error("SETITEMS 键值数量不一致"));
                    }
                    if let Val::Dict(target) = dict {
                        let mut guard = target.borrow_mut();
                        let mut iter = items.into_iter();
                        while let (Some(key), Some(value)) = (iter.next(), iter.next()) {
                            if let Some(slot) = guard.iter_mut().find(|(k, _)| val_eq(k, &key)) {
                                slot.1 = value;
                            } else {
                                guard.push((key, value));
                            }
                        }
                        drop(guard);
                        self.push(Val::Dict(target));
                    } else {
                        return Err(self.error("SETITEMS 目标不是 dict"));
                    }
                }
                b'\x90' => {
                    let items = self.pop_mark_items()?;
                    let set = self.pop()?;
                    if let Val::Set(target) = set {
                        target.borrow_mut().extend(items);
                        self.push(Val::Set(target));
                    } else {
                        return Err(self.error("ADDITEMS 目标不是 set"));
                    }
                }
                b'\x91' => {
                    let items = self.pop_mark_items()?;
                    self.push(Val::Set(Rc::new(RefCell::new(items))));
                }
                b'c' => {
                    let module = self.read_line_text()?;
                    let name = self.read_line_text()?;
                    self.push(Val::Global(module, name));
                }
                b'\x93' => {
                    let name = self.pop()?.as_string();
                    let module = self.pop()?.as_string();
                    self.push(Val::Global(module, name));
                }
                b'\x81' => {
                    let args = self.pop()?;
                    let cls = self.pop()?;
                    let Val::Global(module, name) = cls else {
                        return Err(self.error("NEWOBJ 的类不是全局对象"));
                    };
                    if !matches!(args, Val::Tuple(_)) {
                        return Err(self.error("NEWOBJ 参数不是 tuple"));
                    }
                    let obj = Object {
                        class: format!("{module}.{name}"),
                        fields: Vec::new(),
                    };
                    self.push(Val::Object(Rc::new(RefCell::new(obj))));
                }
                b'\x92' => {
                    let _kwargs = self.pop()?;
                    let args = self.pop()?;
                    let cls = self.pop()?;
                    let Val::Global(module, name) = cls else {
                        return Err(self.error("NEWOBJ_EX 的类不是全局对象"));
                    };
                    if !matches!(args, Val::Tuple(_)) {
                        return Err(self.error("NEWOBJ_EX 参数不是 tuple"));
                    }
                    let obj = Object {
                        class: format!("{module}.{name}"),
                        fields: Vec::new(),
                    };
                    self.push(Val::Object(Rc::new(RefCell::new(obj))));
                }
                b'b' => {
                    let state = self.pop()?;
                    let target = self.pop()?;
                    let Val::Object(obj_ref) = target else {
                        return Err(self.error("BUILD 目标不是对象"));
                    };
                    let state_dict = match state {
                        Val::Dict(items) => Some(items),
                        Val::Tuple(items) => items.into_iter().find_map(|item| match item {
                            Val::Dict(items) => Some(items),
                            _ => None,
                        }),
                        _ => None,
                    };
                    if let Some(items) = state_dict {
                        let mut obj = obj_ref.borrow_mut();
                        let pairs = items.borrow().clone();
                        for (key, value) in pairs {
                            let Some(key_text) = key.str_value() else {
                                continue;
                            };
                            if let Some(slot) =
                                obj.fields.iter_mut().find(|(k, _)| *k == key_text)
                            {
                                slot.1 = value;
                            } else {
                                obj.fields.push((key_text, value));
                            }
                        }
                    }
                    self.push(Val::Object(obj_ref));
                }
                b'R' => {
                    let args = self.pop()?;
                    let callable = self.pop()?;
                    let Val::Global(module, name) = callable else {
                        return Err(self.error("REDUCE 目标不是全局对象"));
                    };
                    let items = args.list_items();
                    let value = match name.as_str() {
                        "set" | "frozenset" => Val::Set(Rc::new(RefCell::new(
                            items
                                .into_iter()
                                .flat_map(|item| item.list_items())
                                .collect(),
                        ))),
                        "bytes" | "bytearray" => {
                            Val::Bytes(items.iter().flat_map(|v| v.as_string().into_bytes()).collect())
                        }
                        "str" => Val::Str(Rc::new(
                            items.first().map(|v| v.as_string()).unwrap_or_default(),
                        )),
                        "int" => Val::Int(
                            items
                                .first()
                                .and_then(Val::as_i64)
                                .unwrap_or_default(),
                        ),
                        "list" => Val::List(Rc::new(RefCell::new(
                            items.first().map(Val::list_items).unwrap_or_default(),
                        ))),
                        "tuple" => Val::Tuple(
                            items.first().map(Val::list_items).unwrap_or_default(),
                        ),
                        _ => {
                            return Err(self.error(&format!(
                                "不支持的 REDUCE：{module}.{name}"
                            )));
                        }
                    };
                    self.push(value);
                }
                b'p' => {
                    let line = self.read_line_text()?;
                    let index: usize = line
                        .trim()
                        .parse()
                        .map_err(|_| self.error("PUT 下标无效"))?;
                    let top = self.pop()?;
                    self.memo_put(index, top.clone())?;
                    self.push(top);
                }
                b'q' => {
                    let index = self.read_u8()? as usize;
                    let top = self.pop()?;
                    self.memo_put(index, top.clone())?;
                    self.push(top);
                }
                b'r' => {
                    let index = self.read_u32_le()? as usize;
                    let top = self.pop()?;
                    self.memo_put(index, top.clone())?;
                    self.push(top);
                }
                b'\x94' => {
                    let top = self
                        .stack
                        .last()
                        .cloned()
                        .ok_or_else(|| self.error("MEMOIZE 栈为空"))?;
                    let index = self.memo.len();
                    if let Some(value) = top {
                        self.memo_put(index, value)?;
                    } else {
                        return Err(self.error("MEMOIZE 顶层是 MARK"));
                    }
                }
                b'g' => {
                    let line = self.read_line_text()?;
                    let index: usize = line
                        .trim()
                        .parse()
                        .map_err(|_| self.error("GET 下标无效"))?;
                    let value = self.memo_get(index)?;
                    self.push(value);
                }
                b'h' => {
                    let index = self.read_u8()? as usize;
                    let value = self.memo_get(index)?;
                    self.push(value);
                }
                b'j' => {
                    let index = self.read_u32_le()? as usize;
                    let value = self.memo_get(index)?;
                    self.push(value);
                }
                b'P' => {
                    let _ = self.read_line_text()?;
                    return Err(self.error("不支持 PERSID"));
                }
                b'Q' => {
                    let _ = self.pop()?;
                    return Err(self.error("不支持 BINPERSID"));
                }
                b'\x97' | b'\x98' => {
                    // NEXT_BUFFER / READONLY_BUFFER：没有 out-of-band buffer 时忽略
                }
                other => {
                    return Err(self.error(&format!("不支持的 pickle opcode 0x{other:02x}")));
                }
            }
        }
        for item in self.stack.iter().rev() {
            if let Some(value) = item {
                return Ok(value.clone());
            }
        }
        Err(self.error("没有结果对象"))
    }
}

fn val_eq(a: &Val, b: &Val) -> bool {
    match (a, b) {
        (Val::Str(x), Val::Str(y)) => x == y,
        (Val::Bytes(x), Val::Bytes(y)) => x == y,
        _ => false,
    }
}

fn object_of(value: &Val, expected: &str) -> Result<Rc<RefCell<Object>>, String> {
    match value {
        Val::Object(obj) => {
            let class_matches = {
                let guard = obj.borrow();
                let short = guard.class.rsplit('.').next().unwrap_or("");
                short == expected
            };
            if class_matches {
                Ok(obj.clone())
            } else {
                Err(format!(
                    "book.pkl 对象类型不是 {expected}：{}",
                    obj.borrow().class
                ))
            }
        }
        _ => Err(format!("book.pkl 字段不是 {expected} 对象")),
    }
}

fn string_list(value: Option<Val>) -> Vec<Option<String>> {
    let Some(value) = value else {
        return Vec::new();
    };
    value
        .list_items()
        .into_iter()
        .filter_map(|item| item.as_opt_string())
        .map(Some)
        .collect()
}

fn toc_from_val(value: &Val) -> Result<TocEntry, String> {
    let obj = object_of(value, "TOCEntry")?;
    let guard = obj.borrow();
    let text = |name: &str| -> String {
        guard
            .field(name)
            .map(|value| value.as_string())
            .unwrap_or_default()
    };
    let children_raw = guard.field("children");
    let mut children = Vec::new();
    if let Some(raw) = children_raw {
        for child in raw.list_items() {
            children.push(toc_from_val(&child)?);
        }
    }
    Ok(TocEntry {
        title: text("title"),
        href: text("href"),
        file_href: text("file_href"),
        anchor: text("anchor"),
        children,
    })
}

fn toc_list_from_val(value: Option<Val>) -> Result<Vec<TocEntry>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let mut result = Vec::new();
    for item in value.list_items() {
        result.push(toc_from_val(&item)?);
    }
    Ok(result)
}

fn images_from_val(value: Option<Val>) -> Vec<(String, String)> {
    let Some(Val::Dict(pairs)) = value else {
        return Vec::new();
    };
    let guard = pairs.borrow();
    let mut out: Vec<(String, String)> = Vec::new();
    for (key, val) in guard.iter() {
        let (Some(key), Some(val)) = (key.str_value(), val.str_value()) else {
            continue;
        };
        if let Some(existing) = out.iter_mut().find(|(k, _)| *k == key) {
            existing.1 = val;
        } else {
            out.push((key, val));
        }
    }
    out
}

fn book_from_val(value: Val) -> Result<NewBook, String> {
    let book_obj = object_of(&value, "Book")?;
    let guard = book_obj.borrow();
    let metadata_raw = guard
        .field("metadata")
        .ok_or_else(|| "book.pkl 缺少 metadata".to_string())?;
    let metadata_obj = object_of(&metadata_raw, "BookMetadata")?;
    let metadata = {
        let metadata_guard = metadata_obj.borrow();
        let field = |name: &str| metadata_guard.field(name);
        let title = field("title")
            .and_then(|value| value.as_opt_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "Untitled".to_string());
        let language = field("language")
            .and_then(|value| value.as_opt_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "en".to_string());
        BookMetadata {
            title,
            language,
            authors: string_list(field("authors")),
            description: field("description").and_then(|value| value.as_opt_string()),
            publisher: field("publisher").and_then(|value| value.as_opt_string()),
            date: field("date").and_then(|value| value.as_opt_string()),
            identifiers: string_list(field("identifiers")),
            subjects: string_list(field("subjects")),
        }
    };

    let spine_raw = guard.field("spine").unwrap_or(Val::List(Rc::new(RefCell::new(Vec::new()))));
    let mut chapters = Vec::new();
    for (index, item) in spine_raw.list_items().into_iter().enumerate() {
        let chapter_obj = object_of(&item, "ChapterContent")?;
        let chapter = chapter_obj.borrow();
        let text = |name: &str| -> String {
            chapter
                .field(name)
                .map(|value| value.as_string())
                .unwrap_or_default()
        };
        let content = match chapter.field("content") {
            Some(Val::Null) | None => String::new(),
            Some(value) => value.as_string(),
        };
        chapters.push(NewChapter {
            id: text("id"),
            href: text("href"),
            title: text("title"),
            order: chapter
                .field("order")
                .and_then(|value| value.as_i64())
                .unwrap_or(index as i64),
            content,
        });
    }

    let toc = toc_list_from_val(guard.field("toc"))?;
    let images = images_from_val(guard.field("images"));
    let source_file = guard
        .field("source_file")
        .map(|value| value.as_string())
        .unwrap_or_default();
    let processed_at = guard
        .field("processed_at")
        .map(|value| value.as_string())
        .unwrap_or_default();

    Ok(NewBook {
        metadata,
        source_file,
        processed_at,
        toc,
        images,
        chapters,
    })
}

/// 解析 `book.pkl`，返回迁移后的内存书对象。`book.pkl` 不存在时返回 `Ok(None)`。
pub fn load_legacy(folder: &Path) -> Result<Option<NewBook>, String> {
    let path = folder.join(LEGACY_NAME);
    if !path.is_file() {
        return Ok(None);
    }
    let data = fs::read(&path).map_err(|err| format!("读取 book.pkl 失败：{err}"))?;
    let mut unpickler = Unpickler::new(&data);
    let value = unpickler.load()?;
    let book = book_from_val(value)?;
    Ok(Some(book))
}

fn count_toc(entries: &[TocEntry]) -> usize {
    entries
        .iter()
        .map(|entry| 1 + count_toc(&entry.children))
        .sum()
}

fn verify_manifest(folder: &Path, old: &NewBook) -> Result<(), String> {
    let manifest_text = fs::read_to_string(folder.join(MANIFEST_NAME))
        .map_err(|err| format!("迁移后无法通过 manifest 加载：{err}"))?;
    let manifest: serde_json::Value = serde_json::from_str(&manifest_text)
        .map_err(|err| format!("迁移后无法通过 manifest 加载：{err}"))?;
    let chapters = manifest
        .get("chapters")
        .and_then(|value| value.as_array())
        .ok_or_else(|| "迁移后 manifest 缺少章节列表".to_string())?;
    if chapters.len() != old.chapters.len() {
        return Err(format!(
            "章节数不一致：{} -> {}",
            old.chapters.len(),
            chapters.len()
        ));
    }
    let manifest_title = manifest
        .pointer("/metadata/title")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    if manifest_title != old.metadata.title {
        return Err("书名不一致".to_string());
    }
    let old_toc_count = count_toc(&old.toc);
    let new_toc_count = manifest
        .get("toc")
        .and_then(|value| value.as_array())
        .map(|entries| {
            fn walk(entries: &[serde_json::Value]) -> usize {
                entries
                    .iter()
                    .map(|entry| {
                        1 + entry
                            .get("children")
                            .and_then(|value| value.as_array())
                            .map(|children| walk(children))
                            .unwrap_or(0)
                    })
                    .sum()
            }
            walk(entries)
        })
        .unwrap_or(0);
    if old_toc_count != new_toc_count {
        return Err(format!(
            "目录条目数不一致：{} -> {}",
            old_toc_count, new_toc_count
        ));
    }
    let old_images = old.images.len();
    let new_images = manifest
        .get("images")
        .and_then(|value| value.as_object())
        .map(|map| map.len())
        .unwrap_or(0);
    if old_images != new_images {
        return Err("图片映射不一致".to_string());
    }
    for (index, chapter) in old.chapters.iter().enumerate() {
        let path = folder
            .join(CHAPTERS_DIR)
            .join(format!("{index:04}.html"));
        let content = fs::read(&path)
            .map_err(|err| format!("第 {index} 章读取失败：{err}"))?;
        if content != chapter.content.as_bytes() {
            return Err(format!("第 {index} 章正文不一致"));
        }
    }
    Ok(())
}

/// 把 `folder/book.pkl` 迁移成 manifest v4 + 分章 HTML；没有旧文件或已有 manifest 时返回 `Ok(None)`。
/// 成功后默认把 `book.pkl` 改名为 `book.pkl.bak`。
pub fn migrate_legacy(folder: &Path, delete_backup: bool) -> Result<Option<usize>, String> {
    let _guard = MIGRATE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    if folder.join(MANIFEST_NAME).is_file() || !folder.join(LEGACY_NAME).is_file() {
        return Ok(None);
    }
    let old = load_legacy(folder)?
        .ok_or_else(|| "没有 book.pkl".to_string())?;
    let chapters_dir = folder.join(CHAPTERS_DIR);
    let had_chapters = chapters_dir.is_dir();
    if let Err(err) = (|| -> Result<(), String> {
        store::save_book(folder, &old).map_err(|err| format!("写入书库失败：{err}"))?;
        verify_manifest(folder, &old)?;
        Ok(())
    })() {
        let _ = fs::remove_file(folder.join(MANIFEST_NAME));
        if !had_chapters {
            let _ = fs::remove_dir_all(&chapters_dir);
        }
        return Err(err);
    }

    let legacy = folder.join(LEGACY_NAME);
    if delete_backup {
        fs::remove_file(&legacy).map_err(|err| format!("删除 book.pkl 失败：{err}"))?;
    } else {
        let mut backup = folder.join(format!("{LEGACY_NAME}.bak"));
        if backup.exists() {
            let stamp = chrono::Local::now().format("%Y%m%d%H%M%S");
            backup = folder.join(format!("{LEGACY_NAME}.bak.{stamp}"));
        }
        let mut target: PathBuf = backup;
        if target.exists() {
            let stamp = chrono::Local::now().format("%Y%m%d%H%M%S%.6f");
            target = folder.join(format!("{LEGACY_NAME}.bak.{stamp}"));
        }
        fs::rename(&legacy, &target).map_err(|err| format!("备份 book.pkl 失败：{err}"))?;
    }
    Ok(Some(old.chapters.len()))
}

/// 旧书首次加载时自动迁移；失败只记录日志，不阻塞书库扫描。
pub fn migrate_on_load(folder: &Path) {
    if folder.join(MANIFEST_NAME).is_file() || !folder.join(LEGACY_NAME).is_file() {
        return;
    }
    let started = now_iso();
    match migrate_legacy(folder, false) {
        Ok(Some(chapters)) => {
            eprintln!(
                "[reader3] 已将 {} 从 book.pkl 迁移为 manifest（{chapters} 章，{started}）",
                folder.display()
            );
        }
        Ok(None) => {}
        Err(err) => eprintln!(
            "[reader3] 迁移 {} 的 book.pkl 失败：{err}",
            folder.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpickles_basic_values() {
        // pickle: {'a': [1, 'x'], 'b': True}
        let data: Vec<u8> = vec![
            0x80, 0x04, 0x7d, 0x94, 0x28, 0x8c, 0x01, b'a', 0x5d, 0x94, 0x28, 0x4b, 0x01,
            0x8c, 0x01, b'x', 0x65, 0x8c, 0x01, b'b', 0x88, 0x75, 0x2e,
        ];
        let mut u = Unpickler::new(&data);
        let value = u.load().unwrap();
        let Val::Dict(dict) = value else {
            panic!("expected dict");
        };
        let pairs = dict.borrow();
        assert_eq!(pairs.len(), 2);
    }
}
