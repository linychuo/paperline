// SPDX-License-Identifier: GPL-2.0-or-later

//! 最小 IPP 编解码（M1）。
//!
//! 只覆盖打印服务需要的部分：操作属性、作业属性、打印机属性，以及
//! 常见的值类型（integer/boolean/enum/text/name/uri/charset/language/mime）。

pub const OP_PRINT_JOB: u16 = 0x0002;
pub const OP_VALIDATE_JOB: u16 = 0x0004;
pub const OP_CREATE_JOB: u16 = 0x0005;
pub const OP_SEND_DOCUMENT: u16 = 0x0006;
pub const OP_CANCEL_JOB: u16 = 0x0008;
pub const OP_GET_JOB_ATTRIBUTES: u16 = 0x0009;
pub const OP_GET_JOBS: u16 = 0x000A;
pub const OP_GET_PRINTER_ATTRIBUTES: u16 = 0x000B;
/// Get-Printers（扩展操作）。
pub const OP_GET_PRINTERS: u16 = 0x4002;

pub const GROUP_OPERATION: u8 = 0x01;
pub const GROUP_JOB: u8 = 0x02;
pub const GROUP_END: u8 = 0x03;
pub const GROUP_PRINTER: u8 = 0x04;

/// 属性分组。
#[derive(Debug, Clone, Copy)]
pub enum Group {
    Operation,
    Job,
    Printer,
}

impl Group {
    pub fn tag(self) -> u8 {
        match self {
            Group::Operation => GROUP_OPERATION,
            Group::Job => GROUP_JOB,
            Group::Printer => GROUP_PRINTER,
        }
    }
}

pub const TAG_INTEGER: u8 = 0x21;
pub const TAG_BOOLEAN: u8 = 0x22;
pub const TAG_ENUM: u8 = 0x23;
pub const TAG_TEXT: u8 = 0x41;
pub const TAG_NAME: u8 = 0x42;
pub const TAG_URI: u8 = 0x45;
pub const TAG_CHARSET: u8 = 0x47;
pub const TAG_NATURAL_LANG: u8 = 0x48;
pub const TAG_MIME: u8 = 0x49;
pub const TAG_KEYWORD: u8 = 0x44;
/// octetString。
pub const TAG_OCTET_STRING: u8 = 0x30;
/// rangeOfInteger。
pub const TAG_RANGE: u8 = 0x33;
/// Resolution（crossfeed i32 + feed i32 + unit u8）。
pub const TAG_RESOLUTION: u8 = 0x32;
/// 集合开始（RFC 8011）。
pub const TAG_BEGIN_COLLECTION: u8 = 0x34;
/// 集合结束。
pub const TAG_END_COLLECTION: u8 = 0x37;
/// 集合成员名。
pub const TAG_MEMBERNAME: u8 = 0x4A;

/// 状态码。
pub const STATUS_OK: u16 = 0x0000;
pub const STATUS_OK_IGNORED: u16 = 0x0001;
pub const STATUS_BAD_REQUEST: u16 = 0x0400;
/// client-error-attributes-or-values-not-supported
pub const STATUS_ATTR_NOT_SUPPORTED: u16 = 0x040B;
pub const STATUS_NOT_FOUND: u16 = 0x0406;
pub const STATUS_CONFLICT: u16 = 0x0409;
/// client-error-document-format-not-supported（无可用过滤链）。
pub const STATUS_DOC_FORMAT_NOT_SUPPORTED: u16 = 0x040A;
/// client-error-not-possible（copies 等取值超出支持范围）。
pub const STATUS_NOT_POSSIBLE: u16 = 0x0404;
pub const STATUS_INTERNAL: u16 = 0x0500;

/// 一条已解析的属性（tag + 名称 + 原始值字节）。
///
/// 集合属性（`tag == TAG_BEGIN_COLLECTION`）把成员放在 `members` 里，
/// 每个成员也是 `Attr`（可嵌套集合）。
#[derive(Debug, Clone)]
pub struct Attr {
    pub tag: u8,
    pub name: String,
    pub value: Vec<u8>,
    pub members: Vec<Attr>,
}

impl Attr {
    /// 构造无成员的普通属性。
    pub fn new(tag: u8, name: impl Into<String>, value: Vec<u8>) -> Self {
        Self {
            tag,
            name: name.into(),
            value,
            members: Vec::new(),
        }
    }

    /// 取集合成员（按名字，忽略大小写）。
    pub fn member(&self, name: &str) -> Option<&Attr> {
        self.members
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name))
    }

    pub fn as_i32(&self) -> Option<i32> {
        match self.tag {
            TAG_INTEGER | TAG_ENUM if self.value.len() == 4 => {
                Some(i32::from_be_bytes(self.value[0..4].try_into().unwrap()))
            }
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self.tag {
            TAG_BOOLEAN if self.value.len() == 1 => Some(self.value[0] != 0),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<String> {
        match self.tag {
            TAG_TEXT | TAG_NAME | TAG_URI | TAG_CHARSET | TAG_NATURAL_LANG | TAG_MIME
            | TAG_KEYWORD => Some(String::from_utf8_lossy(&self.value).into_owned()),
            _ => None,
        }
    }
}

/// 一个 IPP 请求。
#[derive(Debug)]
pub struct Request {
    pub operation: u16,
    pub request_id: u32,
    pub attrs: Vec<Attr>,
    /// 文档数据在原始 body 中的起始偏移。`Request` 不拥有 body，
    /// 避免为 64MB 级文档再复制一份。
    pub data_start: usize,
    /// 文档数据长度。
    pub data_len: usize,
}

impl Request {
    pub fn parse(body: &[u8]) -> Option<Request> {
        if body.len() < 8 {
            return None;
        }
        let operation = u16::from_be_bytes([body[2], body[3]]);
        let request_id = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
        let mut attrs = Vec::new();
        let mut pos = 8;
        let mut count = 0usize;
        // 顶层属性组必须以 operation-attributes-tag 结束（0x03）。
        if parse_attrs(body, &mut pos, &mut attrs, 0, &mut count)? != ParseEnd::GroupEnd {
            return None;
        }
        let data_start = pos;
        let data_len = body.len().saturating_sub(data_start);
        Some(Request {
            operation,
            request_id,
            attrs,
            data_start,
            data_len,
        })
    }

    /// 文档数据在原始 body 中的切片（不复制）。
    pub fn data<'a>(&self, body: &'a [u8]) -> &'a [u8] {
        body.get(self.data_start..self.data_start.saturating_add(self.data_len))
            .unwrap_or(&[])
    }

    pub fn get(&self, name: &str) -> Option<&Attr> {
        self.attrs
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case(name))
    }
    pub fn get_str(&self, name: &str) -> Option<String> {
        self.get(name).and_then(|a| a.as_str())
    }

    /// 读取某个属性的**所有**值（多值属性，如 `print-color-mode`）。
    pub fn get_all_str(&self, name: &str) -> Vec<String> {
        self.attrs
            .iter()
            .filter(|a| a.name.eq_ignore_ascii_case(name))
            .filter_map(|a| a.as_str())
            .collect()
    }
    pub fn get_i32(&self, name: &str) -> Option<i32> {
        self.get(name).and_then(|a| a.as_i32())
    }
}

/// 属性解析终止原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParseEnd {
    /// operation-attributes-tag 结束（0x03）。
    GroupEnd,
    /// 集合结束（0x37）。
    EndCollection,
    /// 数据结束。
    Eof,
}

fn read_u16(body: &[u8], pos: &mut usize) -> Option<u16> {
    if *pos + 2 > body.len() {
        return None;
    }
    let v = u16::from_be_bytes([body[*pos], body[*pos + 1]]);
    *pos += 2;
    Some(v)
}

fn read_bytes<'a>(body: &'a [u8], pos: &mut usize, len: usize) -> Option<&'a [u8]> {
    if *pos + len > body.len() {
        return None;
    }
    let s = &body[*pos..*pos + len];
    *pos += len;
    Some(s)
}

fn read_name(body: &[u8], pos: &mut usize) -> Option<String> {
    let n = read_u16(body, pos)? as usize;
    Some(String::from_utf8_lossy(read_bytes(body, pos, n)?).into_owned())
}

/// 集合最大嵌套深度。IPP 属性集合实际最多几层，超过说明是恶意报文；
/// 递归解析无上限会栈溢出（未认证远程可触发）。
const MAX_COLLECTION_DEPTH: usize = 64;

/// 单条 IPP 请求的属性条数上限。
///
/// body 上限是 64MB，但每条最小属性只要 5 字节：不限条数时 64MB 可以塞进
/// 约 1300 万条属性，每条 `Attr` 约 80 字节 → 未认证远程 OOM abort。
const MAX_ATTRS: usize = 4096;

/// 解析一层属性（顶层或集合内）。集合用 `begin/end-collection` 包裹。
fn parse_attrs(
    body: &[u8],
    pos: &mut usize,
    attrs: &mut Vec<Attr>,
    depth: usize,
    count: &mut usize,
) -> Option<ParseEnd> {
    loop {
        if *pos >= body.len() {
            return Some(ParseEnd::Eof);
        }
        let tag = body[*pos];
        *pos += 1;
        if tag == GROUP_END {
            return Some(ParseEnd::GroupEnd);
        }
        if tag < 0x10 {
            continue; // 其它分组标签，属性仍连续
        }
        match tag {
            TAG_END_COLLECTION => return Some(ParseEnd::EndCollection),
            TAG_BEGIN_COLLECTION => {
                if depth >= MAX_COLLECTION_DEPTH {
                    return None;
                }
                let name = read_name(body, pos)?;
                if read_u16(body, pos)? != 0 {
                    return None; // begin-collection 的值必须为空
                }
                let mut members = Vec::new();
                if parse_members(body, pos, &mut members, depth + 1, count)?
                    != ParseEnd::EndCollection
                {
                    return None;
                }
                *count += 1;
                if *count > MAX_ATTRS {
                    return None;
                }
                attrs.push(Attr {
                    tag,
                    name,
                    value: Vec::new(),
                    members,
                });
            }
            // 成员名只能出现在集合内
            TAG_MEMBERNAME => return None,
            _ => {
                let name = read_name(body, pos)?;
                let vlen = read_u16(body, pos)? as usize;
                let value = read_bytes(body, pos, vlen)?.to_vec();
                *count += 1;
                if *count > MAX_ATTRS {
                    return None;
                }
                attrs.push(Attr {
                    tag,
                    name,
                    value,
                    members: Vec::new(),
                });
            }
        }
    }
}

/// 解析集合成员序列，直到 `end-collection`。
fn parse_members(
    body: &[u8],
    pos: &mut usize,
    members: &mut Vec<Attr>,
    depth: usize,
    count: &mut usize,
) -> Option<ParseEnd> {
    loop {
        if *pos >= body.len() {
            return Some(ParseEnd::Eof);
        }
        let tag = body[*pos];
        *pos += 1;
        if tag == TAG_END_COLLECTION {
            return Some(ParseEnd::EndCollection);
        }
        if tag == GROUP_END {
            return Some(ParseEnd::GroupEnd);
        }
        if tag < 0x10 {
            continue;
        }
        if tag != TAG_MEMBERNAME {
            return None;
        }
        // memberName：name 长度必须为 0，值是成员名
        if read_u16(body, pos)? != 0 {
            return None;
        }
        let mname = {
            let n = read_u16(body, pos)? as usize;
            String::from_utf8_lossy(read_bytes(body, pos, n)?).into_owned()
        };
        // 成员值：name 长度必须为 0
        if *pos >= body.len() {
            return None;
        }
        let vtag = body[*pos];
        *pos += 1;
        if vtag < 0x10 {
            return None;
        }
        if read_u16(body, pos)? != 0 {
            return None;
        }
        if vtag == TAG_BEGIN_COLLECTION {
            if depth >= MAX_COLLECTION_DEPTH {
                return None;
            }
            if read_u16(body, pos)? != 0 {
                return None;
            }
            let mut sub = Vec::new();
            if parse_members(body, pos, &mut sub, depth + 1, count)? != ParseEnd::EndCollection {
                return None;
            }
            *count += 1;
            if *count > MAX_ATTRS {
                return None;
            }
            members.push(Attr {
                tag: vtag,
                name: mname,
                value: Vec::new(),
                members: sub,
            });
        } else {
            let vlen = read_u16(body, pos)? as usize;
            let value = read_bytes(body, pos, vlen)?.to_vec();
            *count += 1;
            if *count > MAX_ATTRS {
                return None;
            }
            members.push(Attr {
                tag: vtag,
                name: mname,
                value,
                members: Vec::new(),
            });
        }
    }
}

/// 集合成员：普通值成员或嵌套集合成员（如 `media-col`）。
#[derive(Clone)]
pub enum CollectionMember {
    /// (成员名, 值 tag, 值字节)
    Attr(String, u8, Vec<u8>),
    /// (成员名, 嵌套成员)
    Collection(String, Vec<CollectionMember>),
}

impl CollectionMember {
    pub fn attr(name: &str, tag: u8, value: Vec<u8>) -> Self {
        Self::Attr(name.to_string(), tag, value)
    }

    pub fn collection(name: &str, members: Vec<CollectionMember>) -> Self {
        Self::Collection(name.to_string(), members)
    }
}

/// 写一个集合成员：`memberAttrName` + 值；值本身可以是嵌套集合。
fn push_member(buf: &mut Vec<u8>, member: &CollectionMember) {
    let (name, nested) = match member {
        CollectionMember::Attr(name, _, _) => (name, None),
        CollectionMember::Collection(name, members) => (name, Some(members)),
    };
    let Ok(nlen) = u16::try_from(name.len()) else {
        eprintln!("paperline: 跳过超长的 IPP 集合成员名");
        return;
    };
    // memberAttrName：name 长度为 0，值为成员名
    buf.push(TAG_MEMBERNAME);
    buf.extend_from_slice(&0u16.to_be_bytes());
    buf.extend_from_slice(&nlen.to_be_bytes());
    buf.extend_from_slice(name.as_bytes());
    match nested {
        None => {
            let CollectionMember::Attr(_, tag, val) = member else {
                // 嵌套集合成员出现在无嵌套上下文：跳过并告警，不 panic。
                eprintln!("paperline: 跳过非法 IPP 集合成员（嵌套集合不在集合值内）");
                return;
            };
            let Ok(vlen) = u16::try_from(val.len()) else {
                eprintln!("paperline: 跳过超长的 IPP 集合成员值");
                return;
            };
            buf.push(*tag);
            buf.extend_from_slice(&0u16.to_be_bytes());
            buf.extend_from_slice(&vlen.to_be_bytes());
            buf.extend_from_slice(val);
        }
        Some(members) => {
            buf.push(TAG_BEGIN_COLLECTION);
            buf.extend_from_slice(&0u16.to_be_bytes());
            buf.extend_from_slice(&0u16.to_be_bytes());
            for m in members {
                push_member(buf, m);
            }
            buf.push(TAG_END_COLLECTION);
            buf.extend_from_slice(&0u16.to_be_bytes());
            buf.extend_from_slice(&0u16.to_be_bytes());
        }
    }
}

/// 响应构建器。
pub struct Response {
    buf: Vec<u8>,
}

impl Response {
    pub fn new(status: u16, request_id: u32) -> Self {
        let mut buf = Vec::new();
        buf.extend_from_slice(&[2, 0]); // IPP/2.0
        buf.extend_from_slice(&status.to_be_bytes());
        buf.extend_from_slice(&request_id.to_be_bytes());
        Self { buf }
    }

    pub fn group(mut self, group: Group) -> Self {
        self.buf.push(group.tag());
        self
    }

    pub fn attr(mut self, tag: u8, name: &str, value: &[u8]) -> Self {
        // IPP 的长度字段是 u16。配置异常超长时**跳过该属性**，而不是
        // `as u16` 截断后写出畸形响应（客户端按截断长度解析会错位）。
        let Ok(nlen) = u16::try_from(name.len()) else {
            eprintln!("paperline: 跳过超长的 IPP 属性名 ({} bytes)", name.len());
            return self;
        };
        let Ok(vlen) = u16::try_from(value.len()) else {
            eprintln!("paperline: 跳过超长的 IPP 属性值 ({} bytes)", value.len());
            return self;
        };
        self.buf.push(tag);
        self.buf.extend_from_slice(&nlen.to_be_bytes());
        self.buf.extend_from_slice(name.as_bytes());
        self.buf.extend_from_slice(&vlen.to_be_bytes());
        self.buf.extend_from_slice(value);
        self
    }

    pub fn integer(self, name: &str, v: i32) -> Self {
        self.attr(TAG_INTEGER, name, &v.to_be_bytes())
    }
    pub fn boolean(self, name: &str, v: bool) -> Self {
        self.attr(TAG_BOOLEAN, name, &[v as u8])
    }
    pub fn enumv(self, name: &str, v: i32) -> Self {
        self.attr(TAG_ENUM, name, &v.to_be_bytes())
    }
    pub fn text(self, name: &str, v: &str) -> Self {
        self.attr(TAG_TEXT, name, v.as_bytes())
    }
    pub fn nameless(self, tag: u8, v: &[u8]) -> Self {
        self.attr(tag, "", v)
    }

    /// 追加一个集合值（`begin-collection` … `end-collection`）。
    ///
    /// `name` 为空表示「同一属性的后续值」（多值集合的第 2+ 个值）。
    fn collection_value(mut self, name: &str, members: &[CollectionMember]) -> Self {
        let Ok(nlen) = u16::try_from(name.len()) else {
            eprintln!("paperline: 跳过超长的 IPP 集合属性名");
            return self;
        };
        self.buf.push(TAG_BEGIN_COLLECTION);
        self.buf.extend_from_slice(&nlen.to_be_bytes());
        self.buf.extend_from_slice(name.as_bytes());
        self.buf.extend_from_slice(&0u16.to_be_bytes()); // 集合值长度固定为 0
        for m in members {
            push_member(&mut self.buf, m);
        }
        self.buf.push(TAG_END_COLLECTION);
        self.buf.extend_from_slice(&0u16.to_be_bytes());
        self.buf.extend_from_slice(&0u16.to_be_bytes());
        self
    }

    /// 多值集合属性（如 `job-presets-supported`）。
    pub fn collection(mut self, name: &str, values: &[Vec<CollectionMember>]) -> Self {
        for (i, members) in values.iter().enumerate() {
            let n = if i == 0 { name } else { "" };
            self = self.collection_value(n, members);
        }
        self
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.buf.push(GROUP_END);
        self.buf
    }
}

/// 编码单条属性（tag + 名称 + 值）。
pub fn encode_attr(tag: u8, name: &str, value: &[u8]) -> Vec<u8> {
    // IPP 长度字段是 u16；超长时截断到字段上限并告警，保证长度与实际数据
    // 一致（不能静默用 `len() as u16` 回绕成畸形包）。
    let nb = name.as_bytes();
    let nlen = u16::try_from(nb.len()).unwrap_or(u16::MAX) as usize;
    let vlen = u16::try_from(value.len()).unwrap_or(u16::MAX) as usize;
    if nlen != nb.len() || vlen != value.len() {
        eprintln!(
            "paperline: 警告：IPP 属性超长，已截断（name {}->{nlen}, value {}->{vlen}）",
            nb.len(),
            value.len()
        );
    }
    let mut out = Vec::new();
    out.push(tag);
    out.extend_from_slice(&(nlen as u16).to_be_bytes());
    out.extend_from_slice(&nb[..nlen]);
    out.extend_from_slice(&(vlen as u16).to_be_bytes());
    out.extend_from_slice(&value[..vlen]);
    out
}

/// 构造发往网络打印机的 `Print-Job` 请求头（属性组 + `0x03`，不含文档数据）。
/// 文档数据随后直接流式追加，避免把整个文档读进内存。
pub fn build_print_job_head(
    printer_uri: &str,
    user: &str,
    job_name: &str,
    doc_format: &str,
) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&[2, 0]);
    body.extend_from_slice(&OP_PRINT_JOB.to_be_bytes());
    body.extend_from_slice(&1u32.to_be_bytes());
    body.push(GROUP_OPERATION);
    body.extend_from_slice(&encode_attr(TAG_CHARSET, "attributes-charset", b"utf-8"));
    body.extend_from_slice(&encode_attr(
        TAG_NATURAL_LANG,
        "attributes-natural-language",
        b"en",
    ));
    body.extend_from_slice(&encode_attr(TAG_URI, "printer-uri", printer_uri.as_bytes()));
    body.extend_from_slice(&encode_attr(
        TAG_NAME,
        "requesting-user-name",
        user.as_bytes(),
    ));
    body.extend_from_slice(&encode_attr(TAG_NAME, "job-name", job_name.as_bytes()));
    body.extend_from_slice(&encode_attr(
        TAG_MIME,
        "document-format",
        doc_format.as_bytes(),
    ));
    body.push(GROUP_END);
    body
}

/// 构造发往网络打印机的 `Print-Job` 请求体（IPP/2.0）。
pub fn build_print_job(
    printer_uri: &str,
    user: &str,
    job_name: &str,
    doc_format: &str,
    data: &[u8],
) -> Vec<u8> {
    let mut body = build_print_job_head(printer_uri, user, job_name, doc_format);
    body.extend_from_slice(data);
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造 `depth` 层嵌套的 begin-collection 报文。
    fn nested_collection_wire(depth: usize) -> Vec<u8> {
        let mut b = vec![2, 0];
        b.extend_from_slice(&OP_PRINT_JOB.to_be_bytes());
        b.extend_from_slice(&1u32.to_be_bytes());
        b.push(GROUP_OPERATION);
        // 顶层 begin-collection：name = "a"
        b.push(TAG_BEGIN_COLLECTION);
        b.extend_from_slice(&1u16.to_be_bytes());
        b.push(b'a');
        b.extend_from_slice(&0u16.to_be_bytes());
        for _ in 0..depth {
            // memberName：name 长度 0，值 = "m"
            b.push(TAG_MEMBERNAME);
            b.extend_from_slice(&0u16.to_be_bytes());
            b.extend_from_slice(&1u16.to_be_bytes());
            b.push(b'm');
            // 成员值：begin-collection（name/value 长度均为 0）
            b.push(TAG_BEGIN_COLLECTION);
            b.extend_from_slice(&0u16.to_be_bytes());
            b.extend_from_slice(&0u16.to_be_bytes());
        }
        for _ in 0..=depth {
            b.push(TAG_END_COLLECTION);
            b.extend_from_slice(&0u16.to_be_bytes());
            b.extend_from_slice(&0u16.to_be_bytes());
        }
        b.push(GROUP_END);
        b
    }

    #[test]
    fn parse_accepts_reasonable_collection_nesting() {
        let body = nested_collection_wire(10);
        assert!(Request::parse(&body).is_some(), "10 层集合应正常解析");
    }

    #[test]
    fn parse_rejects_deep_collection_nesting() {
        // 未认证远程可发深度嵌套集合；超过上限必须返回 None（→ 400），
        // 不能栈溢出 abort。
        let body = nested_collection_wire(MAX_COLLECTION_DEPTH + 10);
        assert!(
            Request::parse(&body).is_none(),
            "超过 {} 层嵌套应拒绝",
            MAX_COLLECTION_DEPTH
        );
    }

    #[test]
    fn collection_nested_member_wire() {
        // job-presets-supported 里的 media-col 是嵌套集合成员，编码必须符合
        // RFC 8011：memberAttrName + beginCollection … endCollection。
        let resp = Response::new(0, 1)
            .group(Group::Printer)
            .collection(
                "job-presets-supported",
                &[vec![
                    CollectionMember::attr("preset-name", TAG_NAME, b"Color".to_vec()),
                    CollectionMember::collection(
                        "media-col",
                        vec![CollectionMember::attr(
                            "media-type",
                            TAG_KEYWORD,
                            b"stationery".to_vec(),
                        )],
                    ),
                ]],
            )
            .finish();

        let mut expected = vec![2, 0, 0, 0, 0, 0, 0, 1, GROUP_PRINTER];
        expected.extend_from_slice(&[TAG_BEGIN_COLLECTION, 0, 21]);
        expected.extend_from_slice(b"job-presets-supported");
        expected.extend_from_slice(&[0, 0]);
        expected.extend_from_slice(&[TAG_MEMBERNAME, 0, 0, 0, 11]);
        expected.extend_from_slice(b"preset-name");
        expected.extend_from_slice(&[TAG_NAME, 0, 0, 0, 5]);
        expected.extend_from_slice(b"Color");
        expected.extend_from_slice(&[TAG_MEMBERNAME, 0, 0, 0, 9]);
        expected.extend_from_slice(b"media-col");
        expected.extend_from_slice(&[TAG_BEGIN_COLLECTION, 0, 0, 0, 0]);
        expected.extend_from_slice(&[TAG_MEMBERNAME, 0, 0, 0, 10]);
        expected.extend_from_slice(b"media-type");
        expected.extend_from_slice(&[TAG_KEYWORD, 0, 0, 0, 10]);
        expected.extend_from_slice(b"stationery");
        expected.extend_from_slice(&[TAG_END_COLLECTION, 0, 0, 0, 0]);
        expected.extend_from_slice(&[TAG_END_COLLECTION, 0, 0, 0, 0]);
        expected.push(GROUP_END);

        assert_eq!(resp, expected);
    }

    #[test]
    fn parse_rejects_attribute_count_explosion() {
        // 64MB body 里塞几万条最小属性（5 字节/条）会让 Attr 分配放大到 GB。
        let mut body = vec![2, 0];
        body.extend_from_slice(&OP_PRINT_JOB.to_be_bytes());
        body.extend_from_slice(&1u32.to_be_bytes());
        body.push(GROUP_OPERATION);
        for _ in 0..=MAX_ATTRS {
            body.extend_from_slice(&[TAG_NAME, 0, 0, 0, 0]); // tag + 空名 + 空值
        }
        body.push(GROUP_END);
        assert!(Request::parse(&body).is_none(), "超过属性上限应拒绝");
    }

    #[test]
    fn print_job_head_plus_data_equals_full_body() {
        let head = build_print_job_head(
            "ipp://host:631/printers/x",
            "alice",
            "job",
            "application/pdf",
        );
        let mut full = head.clone();
        full.extend_from_slice(b"%PDF-1.4");
        assert_eq!(
            build_print_job(
                "ipp://host:631/printers/x",
                "alice",
                "job",
                "application/pdf",
                b"%PDF-1.4"
            ),
            full
        );
    }

    #[test]
    fn parse_truncated_request_returns_none() {
        // 只有 tag，没有 name 长度
        let b = vec![2, 0, 0x00, 0x0b, 0, 0, 0, 1, 0x47];
        assert!(Request::parse(&b).is_none());
        // name 长度 5 但实际只剩 1 字节
        let c = vec![2, 0, 0x00, 0x0b, 0, 0, 0, 1, 0x42, 0x00, 0x05, b'a'];
        assert!(Request::parse(&c).is_none());
    }
}
