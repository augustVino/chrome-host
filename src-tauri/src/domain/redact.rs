//! 敏感信息脱敏（纯函数、无 IO）——URL 与响应体落环前执行。
//!
//! 契约（AGENT-API.md「证据边界契约」同源披露）：
//! - **环内与 API 输出一律存脱敏后的内容**：所有入环 URL（请求 URL、attach
//!   页面 URL、Log 条目 URL——含 query 与 fragment）与 body 落环前单向脱敏
//!   （诊断环是长生命周期状态，密钥一旦入环会随查询/HAR/SSE 反复外泄；
//!   落环前脱敏让「查得到的一定安全」，无需信任每个消费面）；
//! - JSON 走**源码区间替换**而非 parse + reserialize：未命中敏感键的字节
//!   原样保留——64 位数字 ID（>2^53）的十进制文本不经任何数值转换，精度
//!   字节级不变；空白/键序/转义形态全部保持证据原貌。值域凭证（Bearer/
//!   k=v 形态出现在非敏感键的字符串值里）与文本模式共用同一扫描集；
//! - 拒绝语义优先于部分保留：结构化 body 不可解析 / 深于 24 层 / 非 JSON
//!   路径进来却是结构化形态 → 整体 `redact-failed`（宁可少证据，不可在
//!   无法定界的内容里留一个可能截断在密钥中间的前缀）。
//!
//! 无正则依赖：Bearer / k=v（含 k:v）/ XML 文本节点三类文本模式手写扫描
//! （依赖清单冻结，不为脱敏破例）。

/// URL 最大保留长度（字符数）；超长截断并追加可见标记（截断必须显式）
pub const URL_MAX_CHARS: usize = 2048;
/// JSON 脱敏的最大嵌套深度；更深整体拒绝（防御恶意深嵌套 DoS + 定界失败面）
pub const MAX_JSON_DEPTH: usize = 24;
/// 敏感值占位符（冻结契约值，API 消费方按此识别已脱敏）
pub const REDACTED: &str = "[redacted]";
/// URL 截断标记（追加在保留前缀之后）
pub const URL_TRUNCATED_MARK: &str = "[url-truncated]";

/// 敏感类别词（全小写；匹配按词whole-word，见 [`split_words`]）。
/// 取舍：`key` 单词会误伤 {"key": "...} 这类 KV 元数据（保守可接受）；
/// 不收录 `code`（业务状态码高频，误伤面过大）、`refresh`（refreshInterval
/// 等非密钥高频）。漏报即漏报——整体拒绝路径只兜 Unparseable/TooDeep/
/// Uncertain 三种定界失败，格式合法 JSON 里的词表漏报不会被拒绝兜住，
/// 因此词表按实测漏网补齐（passphrase/passcode/privatekey 连写形态）。
const SENSITIVE_WORDS: &[&str] = &[
    "token", "secret", "password", "passwd", "pwd", "auth", "authorization", "signature", "sign",
    "session", "credential", "credentials", "cookie", "bearer", "apikey", "key", "jwt", "ticket",
    "passphrase", "passcode", "privatekey",
];

/// 字段名是否敏感：HTML 实体归一 → 分词（camelCase/kebab/snake/点号）→
/// 类别词整词命中（含复数形态：tokens/keys/credentials 均命中其单数）。
/// `session*`（sessionId 等）按设计命中——会话标识即准凭证，保守可接受。
pub fn is_sensitive_key(key: &str) -> bool {
    let normalized = decode_entities(key);
    split_words(&normalized).iter().any(|w| {
        SENSITIVE_WORDS.contains(&w.as_str())
            || (w.ends_with('s')
                && w.len() > 1
                && SENSITIVE_WORDS.contains(&&w[..w.len() - 1]))
    })
}

/// 常见混淆实体归一（JS 侧拼接密钥名时用实体绕过静态扫描的手法）。
/// 只做无歧义子串替换——发生在分词**之前**，&period; 还原成 . 后即被当作
/// 分隔符，实体混淆即失效。
fn decode_entities(s: &str) -> String {
    // 顺序无关：这些实体名互不为前缀（&amp; 除外，但 amp 还原出 & 不参与匹配，
    // 还原它反而可能拼出新实体，不做）
    s.replace("&period;", ".")
        .replace("&colon;", ":")
        .replace("&semi;", ";")
        .replace("&comma;", ",")
        .replace("&lpar;", "(")
        .replace("&rpar;", ")")
        .replace("&num;", "#")
        .replace("&hyphen;", "-")
        .replace("&lowbar;", "_")
        .replace("&lsqb;", "[")
        .replace("&rsqb;", "]")
}

/// 分词：非字母数字处断词 + 驼峰断词（小写/数字后跟大写），全部小写化。
/// 连续大写缩写按标准规则断词：大写串的最后一个大写后紧跟小写时开口
/// （`X-CSRFToken` → x/csrf/token，`APIToken` → api/token，`SSOToken` → sso/token）。
/// `sessionToken` → [session, token]；`access_token`、`x-api-key`、
/// `access&period;token`（归一后）同构。
fn split_words(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut words = Vec::new();
    let mut cur = String::new();
    for (idx, &ch) in chars.iter().enumerate() {
        if !ch.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if ch.is_ascii_uppercase() && !cur.is_empty() {
            // cur 非空意味着上一个字符是字母数字
            let prev = chars[idx - 1];
            let next = chars.get(idx + 1).copied();
            let boundary = !prev.is_ascii_uppercase()
                || next.is_some_and(|n| n.is_ascii_lowercase());
            if boundary {
                words.push(std::mem::take(&mut cur));
            }
        }
        cur.push(ch.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// URL 脱敏：query 与 fragment 中敏感 key 的值 → `[redacted]`；'&' 与 ';'
/// 均作参数分隔符；超 2048 字符截断 + 标记。手工字符串处理，不经 URL
/// 解析器（parse + 重组会重排编码/规范化，破坏原始证据形态）。
pub fn redact_url(url: &str) -> String {
    let with_userinfo = redact_userinfo(url);
    let redacted = redact_query(&with_userinfo);
    if redacted.chars().count() > URL_MAX_CHARS {
        let head: String = redacted.chars().take(URL_MAX_CHARS).collect();
        format!("{head}{URL_TRUNCATED_MARK}")
    } else {
        redacted
    }
}

/// URL userinfo 密码脱敏：`scheme://user:pass@host` → `scheme://user:[redacted]@host`
/// （保留用户名，密码不外泄）；无冒号的纯 userinfo（可能本身就是 token）
/// 整体替为 `[redacted]`。只在 authority 区间（`://` 之后、首个 `/` `?` `#`
/// 之前）找 `@`，不碰路径与 query。
fn redact_userinfo(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_string();
    };
    let auth_start = scheme_end + 3;
    let auth_end = url[auth_start..]
        .find(|c| c == '/' || c == '?' || c == '#')
        .map(|i| auth_start + i)
        .unwrap_or(url.len());
    let authority = &url[auth_start..auth_end];
    let Some(at) = authority.rfind('@') else {
        return url.to_string();
    };
    let userinfo = &authority[..at];
    let hostport = &authority[at + 1..];
    let replacement = match userinfo.split_once(':') {
        Some((user, _pass)) => format!("{user}:{REDACTED}"),
        None => REDACTED.to_string(),
    };
    format!(
        "{}{}@{}{}",
        &url[..auth_start],
        replacement,
        hostport,
        &url[auth_end..]
    )
}

/// query/fragment 段脱敏（保留 base、参数序、分隔符与非敏感参数原样）。
/// fragment 与 query 同构处理：OAuth implicit flow 的 access_token 恰走
/// fragment（#access_token=eyJ...），只保 query 会留整段明文。
fn redact_query(url: &str) -> String {
    apply_replacements(url, &query_replacements(url, 0))
}

/// query/fragment 内敏感值的区间替换计划（字节区间，作用于传入文本）：
/// 脱敏点用区间表达而不直接拼接字符串——percent-encoded 内嵌视图需要把
/// 区间映射回原串字节偏移，未命中字节才能字节级原样。
fn query_replacements(url: &str, depth: usize) -> Vec<(usize, usize, String)> {
    let qpos = url.find('?');
    let hpos = url.find('#');
    let mut repls = Vec::new();
    match (qpos, hpos) {
        (Some(q), Some(h)) if q < h => {
            collect_pair_replacements(&url[q + 1..h], q + 1, depth, &mut repls);
            collect_pair_replacements(&url[h + 1..], h + 1, depth, &mut repls);
        }
        (Some(q), None) => collect_pair_replacements(&url[q + 1..], q + 1, depth, &mut repls),
        // '#' 在 '?' 之前（或无 '?'）：'?' 属 fragment 内容，'#' 后整段按
        // fragment 处理（无 '=' 的段原样）
        (_, Some(h)) => collect_pair_replacements(&url[h + 1..], h + 1, depth, &mut repls),
        (None, None) => {}
    }
    repls
}

/// '&' / ';' 分隔的 pair 序列逐段规划替换，分隔符形态原样保留（'&' 与 ';'
/// 混用时各归各）。';' 也作分隔符：部分框架/网关按分号解析 query，
/// `?file=x;access_token=abc` 若只按 '&' 切分会整段漏判。
fn collect_pair_replacements(
    s: &str,
    base: usize,
    depth: usize,
    out: &mut Vec<(usize, usize, String)>,
) {
    let mut off = 0usize;
    for chunk in s.split_inclusive(|c: char| c == '&' || c == ';') {
        let pair = match chunk.as_bytes().last() {
            Some(b'&') | Some(b';') => &chunk[..chunk.len() - 1],
            _ => chunk,
        };
        collect_one_pair(pair, base + off, depth, out);
        off += chunk.len();
    }
}

/// 单个 pair：键（首个 '=' 前）命中敏感词 → 值替换；非敏感键的值若内嵌
/// URL（含内嵌 query/fragment，原形或 percent-encoded）则下钻脱敏其内
/// 嵌敏感值（回跳 / next 参数携带 OAuth token 的常见形态）；其余原样。
/// 键名判定前做 percent-decode（`%74oken` → `token`），输出形态保持原样
fn collect_one_pair(
    pair: &str,
    base: usize,
    depth: usize,
    out: &mut Vec<(usize, usize, String)>,
) {
    let Some(epos) = pair.find('=') else {
        return;
    };
    let (k, v) = pair.split_at(epos);
    let value = &v[1..];
    if is_sensitive_key(&percent_decode_key(k)) {
        out.push((base + epos + 1, base + pair.len(), REDACTED.to_string()));
    } else {
        let redacted = redact_embedded_value(value, depth);
        if redacted != value {
            out.push((base + epos + 1, base + pair.len(), redacted));
        }
    }
}

/// 区间替换套用：未命中字节原样保留（替换按升序、互不重叠；越界或非字符
/// 边界区间丢弃）
fn apply_replacements(s: &str, repls: &[(usize, usize, String)]) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last = 0usize;
    for (start, end, rep) in repls {
        if *start < last
            || *end > s.len()
            || *start > *end
            || !s.is_char_boundary(*start)
            || !s.is_char_boundary(*end)
        {
            continue;
        }
        out.push_str(&s[last..*start]);
        out.push_str(rep);
        last = *end;
    }
    out.push_str(&s[last..]);
    out
}

/// 内嵌 URL 脱敏的最大下钻深度（raw 层级 / percent 解码层级共用）：
/// 超过后不再逐层下钻而是整值替换——防嵌套 URL 递归炸弹，同时不因深度
/// 上限放弃脱敏（否则深层藏密钥即可绕过）
const MAX_EMBED_DEPTH: usize = 8;

/// 非敏感键值的下钻脱敏：值形如 URL 或带 `?`/`#`（含 percent-encoded 形态
/// `%3F`/`%23`）时，递归脱敏其内嵌 query/fragment 的敏感值；普通文本值
/// （无分界特征）原样返回。
fn redact_embedded_value(value: &str, depth: usize) -> String {
    let has_raw = value.contains('?') || value.contains('#');
    // 含 '%' 即可能是 percent-encoded 内嵌值（含多层 %25 编码）：交给解码链
    // 自判，无分界/无命中时原样返回（普通值不误伤）
    let has_pct = value.contains('%');
    if !has_raw && !has_pct {
        return value.to_string();
    }
    if depth >= MAX_EMBED_DEPTH {
        // 深度上限：拒绝语义优先于部分保留（继续递归是递归炸弹；原样返回
        // 则深层密钥明文入环）
        return REDACTED.to_string();
    }
    if has_raw {
        let next = apply_replacements(value, &query_replacements(value, depth + 1));
        if next != value {
            return next;
        }
    }
    if has_pct {
        return redact_encoded_embedded(value, depth + 1);
    }
    value.to_string()
}

/// 是否存在 percent-encoded 的 query/fragment 分界（`%3F` / `%23`，大小写不敏感）
fn has_encoded_delimiter(s: &str) -> bool {
    let b = s.as_bytes();
    b.windows(3).any(|w| {
        w[0] == b'%'
            && ((w[1].eq_ignore_ascii_case(&b'3') && w[2].eq_ignore_ascii_case(&b'f'))
                || (w[1] == b'2' && w[2].eq_ignore_ascii_case(&b'3')))
    })
}

/// percent-encoded 内嵌值：迭代解码到最深层视图，在解码视图上定位敏感值
/// 区间并映射回原串字节偏移回写。取舍：未命中字节原样保留（不整串重编码，
/// 避免把无关转义大小写/形式规范化）；解码产物不是合法 UTF-8（截断的多字节
/// 转义）时放弃下钻（宁少改不错位）。
fn redact_encoded_embedded(value: &str, depth: usize) -> String {
    let mut cur = value.to_string();
    // 当前视图字节 → 原串字节区间（初始为恒等映射）
    let mut map: Vec<(usize, usize)> = (0..cur.len()).map(|i| (i, i + 1)).collect();
    let mut level = depth;
    while level < MAX_EMBED_DEPTH {
        let Some((decoded, spans)) = percent_decode_with_map(&cur) else {
            return value.to_string();
        };
        if decoded == cur {
            break; // 无更多转义（或非法转义原样透传）
        }
        let composed: Vec<(usize, usize)> =
            spans.iter().map(|&(s, e)| (map[s].0, map[e - 1].1)).collect();
        cur = decoded;
        map = composed;
        level += 1;
    }
    if has_encoded_delimiter(&cur) {
        // 解码层数已达上限仍残留编码分界：无法安全定界，整值替换
        return REDACTED.to_string();
    }
    let repls = query_replacements(&cur, level);
    if repls.is_empty() {
        return value.to_string();
    }
    let mut mapped: Vec<(usize, usize, String)> = Vec::with_capacity(repls.len());
    let mut last_end = 0usize;
    for (start, end, rep) in repls {
        if start >= end || end > map.len() {
            continue;
        }
        let orig_start = map[start].0;
        let orig_end = map[end - 1].1;
        if orig_start < last_end {
            continue;
        }
        mapped.push((orig_start, orig_end, rep));
        last_end = orig_end;
    }
    apply_replacements(value, &mapped)
}

/// percent-decode + 源字节区间映射：`spans[i]` = 解码后第 i 字节在原串中的
/// `[start, end)` 区间。非法转义按原字节透传（与 `percent_decode_key` 同口径）；
/// 解码产物非合法 UTF-8 返回 None（调用方放弃下钻）。
fn percent_decode_with_map(s: &str) -> Option<(String, Vec<(usize, usize)>)> {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                spans.push((i, i + 3));
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        spans.push((i, i + 1));
        i += 1;
    }
    let decoded = String::from_utf8(out).ok()?;
    Some((decoded, spans))
}

/// 键名用 percent-decode（`%XX`）；非法序列原样保留
fn percent_decode_key(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 脱敏拒绝原因（统一映射为 bodyReason: "redact-failed"）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedactReject {
    /// 结构化 body（JSON mime）语法不合法——无法安全定界字段
    Unparseable,
    /// 嵌套深于 [`MAX_JSON_DEPTH`]
    TooDeep,
    /// 非 JSON 路径进来却呈结构化形态（`{`/`[` 开头）——定界不可信
    Uncertain,
}

// ---------------------------------------------------------------------------
// JSON：源码区间替换 tokenizer
// ---------------------------------------------------------------------------

/// JSON body 脱敏。敏感字段名（[`is_sensitive_key`]）的值替换为 `"[redacted]"`
/// ——字符串/数字/true/false/null 一视同仁（数字形态的 PIN、验证码、遗留
/// 数字密钥与字符串同权；占位带引号，输出保持合法 JSON）；未命中的字符串
/// 值再过一遍文本模式凭证扫描（Bearer/k=v，见 [`redact_text_patterns`]）。
/// 其余字节原样（含 64 位大数、空白、键序）。数组元素继承外层敏感字名的
/// 脱敏（`{"tokens": ["a","b"]}`）；嵌套对象回到按自身键判定。
/// 语法不合法 / 深度超限 → 整体拒绝。
pub fn redact_json_body(src: &str) -> Result<String, RedactReject> {
    let mut r = JsonRedactor {
        chars: src.chars().collect(),
        pos: 0,
        out: String::with_capacity(src.len()),
    };
    match r.value(0, false) {
        Ok(()) => {
            r.ws();
            if r.pos == r.chars.len() {
                Ok(r.out)
            } else {
                Err(RedactReject::Unparseable) // 尾随垃圾
            }
        }
        Err(e) => Err(e),
    }
}

struct JsonRedactor {
    chars: Vec<char>,
    pos: usize,
    out: String,
}

impl JsonRedactor {
    /// 深度超限错误（区别于语法错误）
    fn too_deep() -> RedactReject {
        RedactReject::TooDeep
    }

    fn ws(&mut self) {
        while self.pos < self.chars.len() && self.chars[self.pos].is_whitespace() {
            // 空白是证据原貌的一部分：跳过即写入（未命中敏感键的字符全部原样）
            self.out.push(self.chars[self.pos]);
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    /// 解析一个值并写出到 out。`sensitive` = 外层字段名敏感（叶子值一律
    /// 脱敏：字符串/数字/布尔/null；容器回到自身键判定）。
    fn value(&mut self, depth: usize, sensitive: bool) -> Result<(), RedactReject> {
        if depth > MAX_JSON_DEPTH {
            return Err(Self::too_deep());
        }
        self.ws();
        match self.peek() {
            Some('{') => self.object(depth + 1),
            Some('[') => self.array(depth + 1, sensitive),
            Some('"') => {
                let (raw, decoded) = self.string()?;
                if sensitive {
                    self.out.push('"');
                    self.out.push_str(REDACTED);
                    self.out.push('"');
                } else {
                    // 值域内嵌凭证扫描（与文本模式共用模式集）：同一份
                    // Bearer/JWT 内容不应因载体是 JSON 字符串值而非 text/
                    // plain 就漏网。替换只发生在原始区间内——[redacted] 不含
                    // 引号/反斜杠，非命中字节原样，输出仍是合法 JSON 字符串
                    let inner = &raw[1..raw.len() - 1];
                    let scanned = redact_text_patterns(inner);
                    if scanned == inner {
                        self.out.push_str(&raw);
                    } else {
                        self.out.push('"');
                        self.out.push_str(&scanned);
                        self.out.push('"');
                    }
                }
                // decoded 仅用于键敏感性判定（object() 消费）；此处消歧
                let _ = decoded;
                Ok(())
            }
            Some(c) if c == '-' || c.is_ascii_digit() => self.number(sensitive),
            Some('t') => self.lit("true", sensitive),
            Some('f') => self.lit("false", sensitive),
            Some('n') => self.lit("null", sensitive),
            _ => Err(RedactReject::Unparseable),
        }
    }

    fn object(&mut self, depth: usize) -> Result<(), RedactReject> {
        if depth > MAX_JSON_DEPTH {
            return Err(Self::too_deep());
        }
        self.out.push('{');
        self.pos += 1;
        self.ws();
        if self.peek() == Some('}') {
            self.pos += 1;
            self.out.push('}');
            return Ok(());
        }
        loop {
            self.ws();
            if self.peek() != Some('"') {
                return Err(RedactReject::Unparseable);
            }
            let (raw_key, decoded) = self.string()?;
            self.out.push_str(&raw_key);
            self.ws();
            if self.peek() != Some(':') {
                return Err(RedactReject::Unparseable);
            }
            self.pos += 1;
            self.out.push(':');
            // 值的脱敏由键敏感性决定（字符串叶子；容器回到自身键判定）
            self.value(depth, is_sensitive_key(&decoded))?;
            self.ws();
            match self.peek() {
                Some(',') => {
                    self.pos += 1;
                    self.out.push(',');
                }
                Some('}') => {
                    self.pos += 1;
                    self.out.push('}');
                    return Ok(());
                }
                _ => return Err(RedactReject::Unparseable),
            }
        }
    }

    fn array(&mut self, depth: usize, sensitive: bool) -> Result<(), RedactReject> {
        if depth > MAX_JSON_DEPTH {
            return Err(Self::too_deep());
        }
        self.out.push('[');
        self.pos += 1;
        self.ws();
        if self.peek() == Some(']') {
            self.pos += 1;
            self.out.push(']');
            return Ok(());
        }
        loop {
            // 数组元素继承 sensitive：{"tokens": ["a"]} 的字符串即字段值本体；
            // 元素若是对象，value() 内部回到按自身键判定
            self.value(depth, sensitive)?;
            self.ws();
            match self.peek() {
                Some(',') => {
                    self.pos += 1;
                    self.out.push(',');
                }
                Some(']') => {
                    self.pos += 1;
                    self.out.push(']');
                    return Ok(());
                }
                _ => return Err(RedactReject::Unparseable),
            }
        }
    }

    /// 解析一个字符串字面量：返回 (原始切片含引号, 转义解码后内容)。
    /// 解码仅用于键敏感性判定，值内容永远不做解码改写。
    fn string(&mut self) -> Result<(String, String), RedactReject> {
        let start = self.pos;
        self.pos += 1; // 开引号
        let mut decoded = String::new();
        loop {
            let Some(c) = self.peek() else {
                return Err(RedactReject::Unparseable);
            };
            match c {
                '"' => {
                    self.pos += 1;
                    let raw: String = self.chars[start..self.pos].iter().collect();
                    return Ok((raw, decoded));
                }
                '\\' => {
                    self.pos += 1;
                    let Some(esc) = self.peek() else {
                        return Err(RedactReject::Unparseable);
                    };
                    match esc {
                        'u' => {
                            let hex: String = self
                                .chars
                                .get(self.pos + 1..self.pos + 5)
                                .map(|cs| cs.iter().collect())
                                .unwrap_or_default();
                            if hex.len() != 4 || !hex.chars().all(|h| h.is_ascii_hexdigit()) {
                                return Err(RedactReject::Unparseable);
                            }
                            let cp = u32::from_str_radix(&hex, 16).unwrap_or(0xFFFD);
                            decoded.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                            self.pos += 5;
                        }
                        'n' => {
                            decoded.push('\n');
                            self.pos += 1;
                        }
                        't' => {
                            decoded.push('\t');
                            self.pos += 1;
                        }
                        'r' => {
                            decoded.push('\r');
                            self.pos += 1;
                        }
                        'b' | 'f' => {
                            decoded.push('\u{FFFD}');
                            self.pos += 1;
                        }
                        other => {
                            decoded.push(other);
                            self.pos += 1;
                        }
                    }
                }
                '\n' => return Err(RedactReject::Unparseable), // 字符串内裸换行非法
                _ => {
                    decoded.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    /// 数字：源码区间原样转写（64 位精度保持的根），语法按 JSON 数字集；
    /// 敏感键下的数字叶子替换为带引号占位（裸 `[redacted]` 会把 body 变成
    /// 非法 JSON——消费方按 JSON 解析 HAR/body 时不能碎）
    fn number(&mut self, sensitive: bool) -> Result<(), RedactReject> {
        let start = self.pos;
        // 严格按 RFC 8259 number 文法：-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?
        // 宽松呑字符会把 1.2.3 / 2024-01-01 / 1e 当合法数字放行，破坏
        // 「语法不合法 → Unparseable」契约
        if self.peek() == Some('-') {
            self.pos += 1;
        }
        match self.peek() {
            Some('0') => self.pos += 1,
            Some('1'..='9') => {
                while matches!(self.peek(), Some('0'..='9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(RedactReject::Unparseable),
        }
        if self.peek() == Some('.') {
            self.pos += 1;
            if !matches!(self.peek(), Some('0'..='9')) {
                return Err(RedactReject::Unparseable);
            }
            while matches!(self.peek(), Some('0'..='9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some('+' | '-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some('0'..='9')) {
                return Err(RedactReject::Unparseable);
            }
            while matches!(self.peek(), Some('0'..='9')) {
                self.pos += 1;
            }
        }
        // 数字后紧跟字母 / 数字 / `.` / `+` / `-` 均非合法定界（如 01 / 1.2.3 / 1abc）
        if matches!(self.peek(), Some(c) if c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-')) {
            return Err(RedactReject::Unparseable);
        }
        if sensitive {
            self.out.push('"');
            self.out.push_str(REDACTED);
            self.out.push('"');
        } else {
            let raw: String = self.chars[start..self.pos].iter().collect();
            self.out.push_str(&raw);
        }
        Ok(())
    }

    fn lit(&mut self, word: &str, sensitive: bool) -> Result<(), RedactReject> {
        let got: String = self
            .chars
            .get(self.pos..self.pos + word.len())
            .map(|cs| cs.iter().collect())
            .unwrap_or_default();
        if got != word {
            return Err(RedactReject::Unparseable);
        }
        self.pos += word.len();
        if sensitive {
            self.out.push('"');
            self.out.push_str(REDACTED);
            self.out.push('"');
        } else {
            self.out.push_str(word);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 文本（非 JSON）：类密钥模式保守扫描
// ---------------------------------------------------------------------------

/// 文本 body 脱敏：结构化形态（`{`/`[` 开头）→ 整体拒绝（定界不可信，
/// 宁可少证据）；其余过文本模式集（Bearer / k=v 与 k:v / XML 文本节点）。
pub fn redact_text_body(src: &str) -> Result<String, RedactReject> {
    // BOM（U+FEFF）不是 is_whitespace：不先剥掉会让 `\u{feff}{...}` 绕过结构化
    // 形态判定与 Uncertain 拒绝。判定用剥 BOM 后的视图；输出仍按原文扫描
    // （BOM 属证据原貌，未命中区域原样保留）
    let body = src.strip_prefix('\u{feff}').unwrap_or(src);
    let trimmed = body.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return Err(RedactReject::Uncertain);
    }
    Ok(redact_text_patterns(src))
}

/// 文本模式集（Bearer → k=v / k:v → HTML input → XML 文本节点 → percent-encoded 内嵌 URL，
/// 逐层收敛）：JSON 路径的非敏感字符串值也复用同一模式集——同一份凭证
/// 不因载体 mime 不同而漏网
fn redact_text_patterns(src: &str) -> String {
    let pass1 = redact_bearer_tokens(src);
    let pass2 = redact_kv_patterns(&pass1);
    let pass3 = redact_html_input_values(&pass2);
    let pass4 = redact_xml_text_nodes(&pass3);
    redact_encoded_url_tokens(&pass4)
}

/// percent-encoded 内嵌 URL 形态（`next=https%3A%2F%2Fb%2Fx%3Ftoken%3DSECRET`）：
/// 按分隔符切 token，带 `%3F`/`%23` 的 token 走与 redact_url 相同的下钻
/// 脱敏（同一 class 输入在 URL / 文本 / JSON 路径结论一致）；其它字节原样。
fn redact_encoded_url_tokens(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut start: Option<usize> = None;
    for (idx, ch) in src.char_indices() {
        let sep = ch.is_whitespace()
            || matches!(
                ch,
                '"' | '\'' | '<' | '>' | ',' | ';' | '&' | '|' | '(' | ')' | '[' | ']' | '{' | '}'
            );
        if !sep {
            start.get_or_insert(idx);
            continue;
        }
        if let Some(a) = start.take() {
            push_drilled_token(&mut out, &src[a..idx]);
        }
        out.push(ch);
    }
    if let Some(a) = start {
        push_drilled_token(&mut out, &src[a..]);
    }
    out
}

fn push_drilled_token(out: &mut String, token: &str) {
    if token.contains('%') {
        out.push_str(&redact_embedded_value(token, 0));
    } else {
        out.push_str(token);
    }
}

/// `Bearer xxx`（词首大小写不敏感）→ `Bearer [redacted]`
fn redact_bearer_tokens(src: &str) -> String {
    const WORD: &str = "bearer";
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < chars.len() {
        let is_start = i == 0 || !chars[i - 1].is_ascii_alphanumeric();
        if is_start
            && chars.len() >= i + WORD.len()
            && chars[i..i + WORD.len()]
                .iter()
                .zip(WORD.chars())
                .all(|(a, b)| a.to_ascii_lowercase() == b)
        {
            let mut j = i + WORD.len();
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            let token_start = j;
            while j < chars.len() && !chars[j].is_whitespace() {
                j += 1;
            }
            if j > token_start {
                // 命中词与空白原样保留（证据原貌，大小写不变），仅凭证替换
                let kept: String = chars[i..token_start].iter().collect();
                out.push_str(&kept);
                out.push_str(REDACTED);
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// k=v 与 k:v 模式（含 `key="value"` 引号形态与 query 风格 `&` 终止）：
/// 标识符命中敏感类别词时值 → `[redacted]`（闭合引号原样保留）。
/// 键也允许带引号形态：`"password":"x"` 与 JSON 转义形态 `\"password\":\"x\"`
/// （键后可选闭合引号再匹配分隔符；值开/闭引号同样处理转义，输出保持原转义
/// 结构，嵌入 JSON 字符串时仍是合法 JSON）。
/// ':' 形态覆盖 YAML/properties/日志行（`password: hunter2`）——值域取到
/// 行尾（YAML 值可含空格，按词截断会把密钥后半留在环里）。
fn redact_kv_patterns(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < chars.len() {
        if let Some(hit) = match_sensitive_kv(&chars, i) {
            out.extend(&chars[i..hit.key_raw_end]);
            out.push(chars[hit.sep_index]);
            // 值的开引号（含转义反斜杠）原样补写；中间空白与既有行为一致地不保留
            let open_quotes: String = chars[hit.sep_index + 1..hit.value_start]
                .iter()
                .filter(|c| **c == '"' || **c == '\'' || **c == '\\')
                .collect();
            out.push_str(&open_quotes);
            out.push_str(REDACTED);
            i = hit.value_end;
            continue;
        }
        // 非命中位置：连续标识符整段原样输出（不逐字符重扫长标识符，避开 O(n²)）
        if is_ident_char(chars[i]) {
            let start = i;
            while i < chars.len() && is_ident_char(chars[i]) {
                i += 1;
            }
            out.extend(&chars[start..i]);
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

struct KvHit {
    /// 键原文结束位置（含可选闭合引号与转义前缀）
    key_raw_end: usize,
    sep_index: usize,
    /// 值内容起点（已跳过开引号）
    value_start: usize,
    /// 值内容终点（闭引号/终止符所在下标）
    value_end: usize,
}

/// 在 chars[i..] 匹配「敏感键 + 分隔符 + 值」；不是敏感 kv 返回 None
fn match_sensitive_kv(chars: &[char], i: usize) -> Option<KvHit> {
    let mut j = i;
    let quote;
    let escaped_quote;
    if chars.get(j) == Some(&'\\') && matches!(chars.get(j + 1), Some('"') | Some('\'')) {
        quote = chars[j + 1];
        escaped_quote = true;
        j += 2;
    } else if matches!(chars.get(j), Some('"') | Some('\'')) {
        quote = chars[j];
        escaped_quote = false;
        j += 1;
    } else {
        quote = '\0';
        escaped_quote = false;
    }
    let key_start = j;
    while j < chars.len() && is_ident_char(chars[j]) {
        j += 1;
    }
    let key: String = chars[key_start..j].iter().collect();
    if key.is_empty() {
        return None;
    }
    let close_len = if quote == '\0' {
        0
    } else if escaped_quote {
        if chars.get(j) != Some(&'\\') || chars.get(j + 1) != Some(&quote) {
            return None;
        }
        2
    } else {
        if chars.get(j) != Some(&quote) {
            return None;
        }
        1
    };
    let key_end = j + close_len;
    if !is_sensitive_key(&key) {
        return None;
    }
    let mut k = key_end;
    while k < chars.len() && (chars[k] == ' ' || chars[k] == '\t') {
        k += 1;
    }
    let sep = match chars.get(k) {
        Some('=') => '=',
        Some(':') => ':',
        _ => return None,
    };
    let sep_index = k;
    k += 1;
    while k < chars.len() && (chars[k] == ' ' || chars[k] == '\t') {
        k += 1;
    }
    let mut value_quote = '\0';
    let mut value_escaped = false;
    if chars.get(k) == Some(&'\\') && matches!(chars.get(k + 1), Some('"') | Some('\'')) {
        value_quote = chars[k + 1];
        value_escaped = true;
        k += 2;
    } else if matches!(chars.get(k), Some('"') | Some('\'')) {
        value_quote = chars[k];
        k += 1;
    }
    let value_start = k;
    let mut value_end = k;
    if value_quote != '\0' && value_escaped {
        // 外层是 JSON 字符串：内层值的闭引号形态是 `\"`
        while value_end < chars.len() {
            if chars[value_end] == '\\' && chars.get(value_end + 1) == Some(&value_quote) {
                break;
            }
            value_end += 1;
        }
    } else if value_quote != '\0' {
        while value_end < chars.len() {
            if chars[value_end] == '\\' && value_end + 1 < chars.len() {
                value_end += 2;
                continue;
            }
            if chars[value_end] == value_quote {
                break;
            }
            value_end += 1;
        }
    } else {
        while value_end < chars.len()
            && !(if sep == '=' {
                is_value_end(chars[value_end], '\0')
            } else {
                is_colon_value_end(chars[value_end], '\0')
            })
        {
            value_end += 1;
        }
    }
    if value_end <= value_start {
        return None;
    }
    Some(KvHit {
        key_raw_end: key_end,
        sep_index,
        value_start,
        value_end,
    })
}

/// `<input name="password" value="...">` / `<input type="password" value="...">`：
/// name 命中敏感类别词或 type=password 时，value 属性值 → `[redacted]`
/// （标签与属性名原样，引号形态保留）；其它标签不受影响
fn redact_html_input_values(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut rest = src;
    while let Some(lt) = rest.find('<') {
        out.push_str(&rest[..lt]);
        let after = &rest[lt..];
        let name_end = after[1..]
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .map(|i| i + 1)
            .unwrap_or(after.len());
        if !after[1..name_end].eq_ignore_ascii_case("input") {
            out.push('<');
            rest = &after[1..];
            continue;
        }
        let Some(gt) = after.find('>') else {
            out.push_str(after);
            return out;
        };
        out.push_str(&redact_input_tag(&after[..=gt]));
        rest = &after[gt + 1..];
    }
    out.push_str(rest);
    out
}

/// 重写单个 `<input ...>` 标签的 value 属性值（敏感字段时）；非敏感原样返回
fn redact_input_tag(tag: &str) -> String {
    let chars: Vec<char> = tag.chars().collect();
    let mut attrs: Vec<(String, Option<(usize, usize)>)> = Vec::new();
    let mut i = 1usize;
    while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '-' || chars[i] == ':') {
        i += 1;
    }
    while i < chars.len() {
        while i < chars.len() && !is_ident_char(chars[i]) {
            i += 1;
        }
        let name_start = i;
        while i < chars.len() && is_ident_char(chars[i]) {
            i += 1;
        }
        if i == name_start {
            break;
        }
        let name: String = chars[name_start..i].iter().collect::<String>().to_ascii_lowercase();
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        let mut value = None;
        if chars.get(i) == Some(&'=') {
            i += 1;
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            if matches!(chars.get(i), Some('"') | Some('\'')) {
                let q = chars[i];
                i += 1;
                let vs = i;
                while i < chars.len() && chars[i] != q {
                    i += 1;
                }
                value = Some((vs, i));
                if i < chars.len() {
                    i += 1;
                }
            } else {
                let vs = i;
                while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '>' {
                    i += 1;
                }
                value = Some((vs, i));
            }
        }
        attrs.push((name, value));
    }
    let sensitive = attrs.iter().any(|(n, v)| {
        let Some((vs, ve)) = v else {
            return false;
        };
        let val: String = chars[*vs..*ve].iter().collect();
        match n.as_str() {
            "name" => is_sensitive_key(&val),
            "type" => val.eq_ignore_ascii_case("password"),
            _ => false,
        }
    });
    if !sensitive {
        return tag.to_string();
    }
    let mut out = String::with_capacity(tag.len());
    let mut last = 0usize;
    for (n, v) in &attrs {
        if n != "value" {
            continue;
        }
        let Some((vs, ve)) = v else {
            continue;
        };
        if *vs < last {
            continue;
        }
        out.extend(&chars[last..*vs]);
        out.push_str(REDACTED);
        last = *ve;
    }
    out.extend(&chars[last..]);
    out
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'
}

/// '=' 形态的值终止：任意空白 / '&' / '<' / ',' / ';' / 闭合引号
fn is_value_end(c: char, quote: char) -> bool {
    c.is_whitespace()
        || c == '&'
        || c == '<'
        || c == ','
        || c == ';'
        || (quote != '\0' && c == quote)
        || (quote == '\0' && (c == '"' || c == '\''))
}

/// ':' 形态的值终止：行尾（YAML/properties 值 = 余下整行）/ '<'（XML 标签
/// 回开）/ 闭合引号。不以任意空白截断——多词值截断会泄漏密钥后半
fn is_colon_value_end(c: char, quote: char) -> bool {
    c == '\n'
        || c == '\r'
        || c == '<'
        || (quote != '\0' && c == quote)
        || (quote == '\0' && (c == '"' || c == '\''))
}

/// XML 文本节点：`<password>凭证</password>` / `<s:apiKey>sk-123</s:apiKey>`
/// 形态——元素名（含命名空间前缀，归一后整词判定）命中敏感词时，开闭标签
/// 之间的文本内容整体 → `[redacted]`（标签与属性原样保留，SAML/SOAP 常见
/// 载体）。自闭合、无同名片闭合标签时不动（定界失败不臆造）。
fn redact_xml_text_nodes(src: &str) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '<' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        // 闭合标签 / 注释 / 声明：交回主循环原样输出
        let Some(&c0) = chars.get(i + 1) else {
            out.push(chars[i]);
            i += 1;
            continue;
        };
        if c0 == '/' || c0 == '!' || c0 == '?' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        // 元素名（含 ':' 命名空间前缀）
        let mut j = i + 1;
        let name_start = j;
        while j < chars.len() && (is_ident_char(chars[j]) || chars[j] == ':') {
            j += 1;
        }
        if j == name_start {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let name: String = chars[name_start..j].iter().collect();
        // 属性区：扫到标签结束 '>'（含引号内的 '>' 时可能提前，可接受——
        // 只影响定界起点，内容仍受前序 pass 扫描）
        let mut k = j;
        while k < chars.len() && chars[k] != '>' {
            k += 1;
        }
        if k >= chars.len() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let open_tag: String = chars[i..=k].iter().collect();
        // 自闭合 <name/>：无文本内容
        if chars[k - 1] == '/' {
            out.push_str(&open_tag);
            i = k + 1;
            continue;
        }
        if is_sensitive_key(&name) {
            // 找同名片闭合标签 </name>（名字串全等，含命名空间）
            let close = format!("</{name}");
            if let Some(m) = find_substring(&chars, k + 1, &close) {
                let mut e = m + close.chars().count();
                while e < chars.len() && chars[e] != '>' {
                    e += 1;
                }
                if e < chars.len() {
                    out.push_str(&open_tag);
                    out.push_str(REDACTED);
                    let close_tag: String = chars[m..=e].iter().collect();
                    out.push_str(&close_tag);
                    i = e + 1;
                    continue;
                }
            }
            // 无同名闭合：定界失败，内容交给已跑过的 Bearer/k=v 扫描兜底
        }
        out.push_str(&open_tag);
        i = k + 1;
    }
    out
}

/// 字符数组内找子串（从 `from` 起），返回起始下标
fn find_substring(haystack: &[char], from: usize, needle: &str) -> Option<usize> {
    let n: Vec<char> = needle.chars().collect();
    if n.is_empty() || haystack.len() < n.len() {
        return None;
    }
    (from..=haystack.len() - n.len()).find(|&s| haystack[s..s + n.len()] == n[..])
}

// ---------------------------------------------------------------------------
// mime 判定与 body 脱敏入口
// ---------------------------------------------------------------------------

/// 文本类 mime 白名单（决定是否拉 body）。参数（`; charset=`）先剥离。
pub fn is_text_mime(mime: &str) -> bool {
    let base = mime.split(';').next().unwrap_or("").trim().to_lowercase();
    if base.is_empty() {
        return false;
    }
    base.starts_with("text/")
        || base == "application/json"
        || base == "application/xml"
        || base == "application/javascript"
        || base == "application/x-www+xml"
        || base == "application/yaml"
        || base.ends_with("+json")
        || base.ends_with("+xml")
}

/// JSON 形态 mime（决定脱敏走 tokenizer 还是文本模式）
pub fn is_json_mime(mime: &str) -> bool {
    let base = mime.split(';').next().unwrap_or("").trim().to_lowercase();
    base == "application/json" || base.ends_with("+json")
}

/// body 落环前的脱敏入口：JSON mime → tokenizer；其余（text/*、xml 等）→
/// 文本模式。拒绝（Unparseable/TooDeep/Uncertain）由调用方映射
/// bodyState: "unavailable" + reason: "redact-failed"。
pub fn redact_body(mime: Option<&str>, raw: &str) -> Result<String, RedactReject> {
    match mime {
        Some(m) if is_json_mime(m) => redact_json_body(raw),
        _ => redact_text_body(raw),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- 字段名敏感性 ----------

    #[test]
    fn sensitive_keys_match_categories_camelcase_and_entities() {
        for key in [
            "token",
            "accessToken",
            "access_token",
            "x-api-key",
            "sessionToken",
            "userPassword",
            "authSignature",
            "Authorization",
            "refresh-token",
            "jwt",
            "apiKey",
            "access&period;token",
            "pwd",
        ] {
            assert!(is_sensitive_key(key), "应判定敏感: {key}");
        }
        // 误伤面检查：整词匹配，不命中子串；sessionId 按设计命中（session 即准凭证）
        for key in ["author", "keyword", "monkey", "design", "signet", "value", "id", "page", "status"] {
            assert!(!is_sensitive_key(key), "不应误伤: {key}");
        }
    }

    // ---------- URL ----------

    #[test]
    fn redact_url_replaces_sensitive_query_values_only() {
        let out = redact_url("https://api.example.com/v1/u?token=abc123&foo=1&page=2");
        assert_eq!(
            out,
            "https://api.example.com/v1/u?token=[redacted]&foo=1&page=2"
        );
        // camelCase / 大小写不敏感
        let out = redact_url("https://a/x?sessionToken=s3cret&Signature=zz");
        assert_eq!(out, "https://a/x?sessionToken=[redacted]&Signature=[redacted]");
        // 非敏感参数、裸参数原样；fragment 同构脱敏（OAuth implicit 的
        // access_token 走 fragment，与 query 同一套判定）
        let out = redact_url("https://a/x?flag&q=kw#frag?token=1");
        assert_eq!(out, "https://a/x?flag&q=kw#frag?token=[redacted]");
        // 无 query 原样
        assert_eq!(redact_url("https://a/x"), "https://a/x");
    }

    /// 分号分隔参数与纯 fragment URL：部分网关按 ';' 解析 query（只按 '&'
    /// 切分时 `?file=x;access_token=abc` 整段漏判）；无 '?' 的 fragment
    /// 承载 URL（OAuth callback）同样要过脱敏
    #[test]
    fn redact_url_handles_semicolon_separators_and_fragment() {
        // 分号后携带敏感参数：逐段判定
        assert_eq!(
            redact_url("https://api.example.com/dl?file=x;access_token=abc123;foo=1"),
            "https://api.example.com/dl?file=x;access_token=[redacted];foo=1"
        );
        // 纯 fragment（无 query）：k=v 同构脱敏
        assert_eq!(
            redact_url("https://app.example.com/cb#access_token=eyJ.a.b&token_type=bearer"),
            "https://app.example.com/cb#access_token=[redacted]&token_type=[redacted]"
        );
        // '&' 与 ';' 混用、非敏感段原样（分隔符形态不变）
        assert_eq!(
            redact_url("https://a/x?a=1;b=2&c=3"),
            "https://a/x?a=1;b=2&c=3"
        );
        // 值内合法分号（非 k=v 段）不受影响
        assert_eq!(redact_url("https://a/x?q=a;b"), "https://a/x?q=a;b");
        // 空 query / 空 fragment 边界
        assert_eq!(redact_url("https://a/x?"), "https://a/x?");
        assert_eq!(redact_url("https://a/x#"), "https://a/x#");
    }

    #[test]
    fn redact_url_truncates_overlength_with_marker() {
        let long = format!("https://a/x?p={}", "v".repeat(URL_MAX_CHARS));
        let out = redact_url(&long);
        assert!(out.contains(URL_TRUNCATED_MARK), "截断必须显式标记");
        assert_eq!(
            out.chars().count(),
            URL_MAX_CHARS + URL_TRUNCATED_MARK.len()
        );
        // 未超长不标记
        let short = redact_url("https://a/x?token=1");
        assert!(!short.contains(URL_TRUNCATED_MARK));
    }

    // ---------- JSON tokenizer ----------

    #[test]
    fn json_redacts_sensitive_string_values_only() {
        let src = r#"{"token":"abc.def","user":{"name":"user","password":"p@ss"},"n":42}"#;
        let out = redact_json_body(src).unwrap();
        assert_eq!(
            out,
            r#"{"token":"[redacted]","user":{"name":"user","password":"[redacted]"},"n":42}"#
        );
    }

    /// 64 位数字 ID 精度：未命中敏感键的数字**字节级原样**（不 parse 不转写），
    /// 2^53+1 与超 u64 大数都不损失。
    #[test]
    fn json_preserves_64bit_numbers_byte_exact() {
        let src = r#"{"id":9007199254740993,"big":123456789012345678901234567890,"f":1.5}"#;
        let out = redact_json_body(src).unwrap();
        assert!(out.contains("\"id\":9007199254740993"), "{out}");
        assert!(
            out.contains("\"big\":123456789012345678901234567890"),
            "{out}"
        );
        assert!(out.contains("\"f\":1.5"));
    }

    /// 空白/键序/转义形态原样保留（证据原貌，仅替换敏感值区间）
    #[test]
    fn json_preserves_whitespace_and_layout() {
        let src = "{\n  \"b\" : 1,\n  \"a\": \"x\"\n}";
        let out = redact_json_body(src).unwrap();
        assert_eq!(out, src);
    }

    #[test]
    fn json_handles_escapes_in_keys_and_values() {
        // 转义混淆的键（\u0065 = 'e'）命中类别词
        let src = r#"{"tok\u0065n":"abc"}"#;
        let out = redact_json_body(src).unwrap();
        assert!(out.contains("[redacted]"), "{out}");
        // 值内转义不受影响（非敏感键原样）
        let src = r#"{"path":"a\"b\\c"}"#;
        assert_eq!(redact_json_body(src).unwrap(), src);
    }

    /// 敏感键下的非字符串值（数字 PIN/验证码、布尔、null）同权脱敏；
    /// 占位带引号——裸 [redacted] 会把 body 变成非法 JSON
    #[test]
    fn json_redacts_sensitive_non_string_values() {
        let src = r#"{"password":123456,"secret":987654321,"ok":true,"flag":false,"token":null,"apiKey":true,"n":42}"#;
        let out = redact_json_body(src).unwrap();
        assert_eq!(
            out,
            r#"{"password":"[redacted]","secret":"[redacted]","ok":true,"flag":false,"token":"[redacted]","apiKey":"[redacted]","n":42}"#
        );
        // 数组元素继承：数字叶子同样替换
        let out = redact_json_body(r#"{"tokens":[1,2],"ids":[3,4]}"#).unwrap();
        assert_eq!(out, r#"{"tokens":["[redacted]","[redacted]"],"ids":[3,4]}"#);
    }

    /// 词表实测漏网补齐：passphrase/passcode/privatekey 连写形态
    #[test]
    fn sensitive_keys_cover_passphrase_variants() {
        // 连写形态（分词后无 password/key 词根可命中）
        for key in ["passphrase", "passcode", "privatekey", "PASSCODE"] {
            assert!(is_sensitive_key(key), "应判定敏感: {key}");
        }
        // 分词形态（private_key）本就命中 key 词根；passPhrase 分词为
        // pass+phrase，pass 不入词表（passRate/passCount 误伤面）——边界如注释
        assert!(is_sensitive_key("private_key"));
        assert!(!is_sensitive_key("passPhrase"));
        // 误伤面不变
        assert!(!is_sensitive_key("passenger"));
        assert!(!is_sensitive_key("keyword"));
    }

    /// 值域内嵌凭证：非敏感键的字符串值也过文本模式集——同一份 JWT 不因
    /// 载体是 application/json（错误响应回显、日志型接口）而非 text/plain 漏网
    #[test]
    fn json_scans_string_values_for_embedded_credentials() {
        let out = redact_json_body(
            r#"{"error":"upstream rejected Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig"}"#,
        )
        .unwrap();
        assert_eq!(out, r#"{"error":"upstream rejected Bearer [redacted]"}"#);
        // k=v 形态
        let out = redact_json_body(r#"{"log":"ok token=abc123 done"}"#).unwrap();
        assert_eq!(out, r#"{"log":"ok token=[redacted] done"}"#);
        // XML 文本节点形态
        let out = redact_json_body(r#"{"payload":"<password>hunter2</password>"}"#).unwrap();
        assert_eq!(out, r#"{"payload":"<password>[redacted]</password>"}"#);
        // 无命中的值字节原样（含转义形态）
        let src = r#"{"path":"a\"b\\c"}"#;
        assert_eq!(redact_json_body(src).unwrap(), src);
    }

    #[test]
    fn json_array_elements_inherit_sensitive_key() {
        let src = r#"{"tokens":["a","b"],"ids":[1,2],"mixed":{"token":"x"}}"#;
        let out = redact_json_body(src).unwrap();
        assert_eq!(
            out,
            r#"{"tokens":["[redacted]","[redacted]"],"ids":[1,2],"mixed":{"token":"[redacted]"}}"#
        );
    }

    #[test]
    fn json_rejects_malformed_and_too_deep() {
        assert_eq!(
            redact_json_body(r#"{"ab""#),
            Err(RedactReject::Unparseable)
        );
        assert_eq!(redact_json_body("{"), Err(RedactReject::Unparseable));
        assert_eq!(
            redact_json_body("{} trailing"),
            Err(RedactReject::Unparseable)
        );
        // 深度边界：MAX_JSON_DEPTH 层合法，+1 拒绝（顶层数组记第 1 层）
        let ok_depth = format!("{}{}", "[".repeat(MAX_JSON_DEPTH - 1), "]".repeat(MAX_JSON_DEPTH - 1));
        assert!(redact_json_body(&ok_depth).is_ok(), "24 层内合法");
        let too_deep = format!("{}{}", "[".repeat(MAX_JSON_DEPTH + 1), "]".repeat(MAX_JSON_DEPTH + 1));
        assert_eq!(redact_json_body(&too_deep), Err(RedactReject::TooDeep));
    }

    /// JSON number 文法严格化：非法数字形态必须判 Unparseable，不能原样放行
    /// （否则 bodyState 误记为 available，破坏「语法不合法 → redact-failed」契约）
    #[test]
    fn json_rejects_malformed_numbers() {
        for src in [
            r#"{"a":1.2.3}"#,
            r#"{"a":2024-01-01}"#,
            r#"{"a":1e}"#,
            r#"{"a":1e+}"#,
            r#"{"a":1.}"#,
            r#"{"a":01}"#,
            r#"{"a":-}"#,
            r#"{"a":1abc}"#,
        ] {
            assert_eq!(
                redact_json_body(src),
                Err(RedactReject::Unparseable),
                "非法数字必须拒绝: {src}"
            );
        }
        // 合法形态原样保留（含 64 位大数与指数）
        for (src, expected) in [
            (r#"{"a":-0.5e+10}"#, r#"{"a":-0.5e+10}"#),
            (r#"{"a":0}"#, r#"{"a":0}"#),
            (r#"{"a":9007199254740993}"#, r#"{"a":9007199254740993}"#),
        ] {
            assert_eq!(redact_json_body(src).unwrap(), expected, "{src}");
        }
    }

    // ---------- 文本模式 ----------

    #[test]
    fn text_redacts_bearer_and_kv_patterns() {
        // 冒号形态在 kv pass 命中 Authorization（值域到行尾），先跑的 Bearer
        // 扫描产物一并被值域覆盖——两层叠加后整值归 [redacted]
        assert_eq!(
            redact_text_body("Authorization: Bearer abc.def.ghi").unwrap(),
            "Authorization:[redacted]"
        );
        assert_eq!(
            redact_text_body("bearer XYZ123 ok").unwrap(),
            "bearer [redacted] ok",
            "命中词大小写/空白原样保留"
        );
        assert_eq!(
            redact_text_body("token=abc123&foo=1").unwrap(),
            "token=[redacted]&foo=1"
        );
        // 引号形态（HTML 属性）
        assert_eq!(
            redact_text_body("<a data-token=\"sec\">x</a>").unwrap(),
            "<a data-token=\"[redacted]\">x</a>"
        );
        // 非敏感 k=v 不动
        assert_eq!(
            redact_text_body("page=2&size=10").unwrap(),
            "page=2&size=10"
        );
    }

    /// 冒号形态（YAML/properties/日志行）与 XML 文本节点：所在 mime
    /// （application/yaml、xml 系）均在拉取白名单内，字段型凭证的常见载体
    #[test]
    fn text_redacts_colon_form_and_xml_text_nodes() {
        // 冒号形态：值域到行尾（多词密钥不留后半）
        assert_eq!(
            redact_text_body("password: hunter2\nclient_secret: abc").unwrap(),
            "password:[redacted]\nclient_secret:[redacted]"
        );
        assert_eq!(
            redact_text_body("password: my secret phrase").unwrap(),
            "password:[redacted]"
        );
        // 引号值：闭合引号由主循环原样回接，行内后续内容保留
        assert_eq!(
            redact_text_body("password: \"hunter2\" next").unwrap(),
            "password:\"[redacted]\" next"
        );
        // 非敏感冒号行（时间戳、URL scheme）不受影响
        assert_eq!(
            redact_text_body("12:30:01 https://a/x ok").unwrap(),
            "12:30:01 https://a/x ok"
        );
        // XML 元素内容（含命名空间前缀）；非敏感元素与其内容原样
        assert_eq!(
            redact_text_body(
                "<s:Envelope><password>hunter2</password><apiKey>sk-123</apiKey><data id=\"1\">x</data></s:Envelope>"
            )
            .unwrap(),
            "<s:Envelope><password>[redacted]</password><apiKey>[redacted]</apiKey><data id=\"1\">x</data></s:Envelope>"
        );
        // 敏感元素嵌套内容整体替换（内容里的子元素不逐个漏判）
        assert_eq!(
            redact_text_body("<credentials><user>a</user></credentials>").unwrap(),
            "<credentials>[redacted]</credentials>"
        );
        // 自闭合与无闭合标签：定界失败不动（内容仍受 Bearer/k=v 扫描）
        assert_eq!(
            redact_text_body("<token/>ok").unwrap(),
            "<token/>ok"
        );
    }

    /// 带引号键、转义 JSON 键（嵌入 JSON 字符串值）与 HTML input 密码值：
    /// 不再因键后是引号而漏脱
    #[test]
    fn text_redacts_quoted_and_escaped_json_keys_and_html_inputs() {
        // JSON 文本形态（非 JSON mime 的日志/错误体）：带引号键
        assert_eq!(
            redact_text_body(r#"{"password":"hunter2"}"#).unwrap_err(),
            RedactReject::Uncertain,
            "首字符 {{ 在 text 路径仍整体拒绝"
        );
        assert_eq!(
            redact_text_body(r#"body "password":"hunter2" end"#).unwrap(),
            r#"body "password":"[redacted]" end"#
        );
        assert_eq!(
            redact_text_body("log 'token': 'abc' done").unwrap(),
            "log 'token':'[redacted]' done"
        );
        // 嵌套在 JSON 字符串值里的转义 JSON：保持合法 JSON 且不泄露
        let out = redact_json_body(r#"{"log":"{\"password\":\"hunter2\"}"}"#).unwrap();
        assert_eq!(out, r#"{"log":"{\"password\":\"[redacted]\"}"}"#);
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["log"], r#"{"password":"[redacted]"}"#, "输出仍是合法 JSON");
        // HTML input：name 命中敏感词或 type=password
        assert_eq!(
            redact_text_body(r#"<input name="password" value="hunter2">"#).unwrap(),
            r#"<input name="password" value="[redacted]">"#
        );
        assert_eq!(
            redact_text_body(r#"<input type="password" value="hunter2" id="p">"#).unwrap(),
            r#"<input type="password" value="[redacted]" id="p">"#
        );
        assert_eq!(
            redact_text_body(r#"<input name="user" value="bob">"#).unwrap(),
            r#"<input name="user" value="bob">"#,
            "非密码输入框不改"
        );
    }

    /// 连续大写缩写断词：X-CSRFToken / APIToken / SSOToken 不得合成一个不在词表的词
    #[test]
    fn sensitive_keys_split_uppercase_acronyms() {
        for key in ["X-CSRFToken", "APIToken", "SSOToken", "CSRFToken", "HTTPSession"] {
            assert!(is_sensitive_key(key), "应判定敏感: {key}");
        }
        assert_eq!(split_words("APIToken"), vec!["api", "token"]);
        assert_eq!(split_words("X-CSRFToken"), vec!["x", "csrf", "token"]);
        assert_eq!(split_words("SSOToken"), vec!["sso", "token"]);
        // 既有断词不变，误伤面不扩大
        assert_eq!(split_words("sessionToken"), vec!["session", "token"]);
        assert!(!is_sensitive_key("keyword"));
        assert!(!is_sensitive_key("passenger"));
    }

    /// BOM 不能绕过结构化形态判定；正文部分的 BOM 保留但扫描照常
    #[test]
    fn text_body_strips_bom_before_structured_check() {
        assert_eq!(
            redact_text_body("\u{feff}{\"token\":\"x\"}"),
            Err(RedactReject::Uncertain),
            "BOM + JSON 形态同样拒绝"
        );
        assert_eq!(
            redact_text_body("\u{feff}[1,2]"),
            Err(RedactReject::Uncertain)
        );
        assert_eq!(
            redact_text_body("\u{feff}token=abc").unwrap(),
            "\u{feff}token=[redacted]",
            "非结构化文本保留 BOM 原貌照常脱敏"
        );
    }

    /// query 键 percent-decode（`%74oken`）与 URL userinfo 密码脱敏
    #[test]
    fn redact_url_decodes_query_keys_and_redacts_userinfo() {
        assert_eq!(
            redact_url("https://a.example/x?%74oken=abc123&foo=1"),
            "https://a.example/x?%74oken=[redacted]&foo=1",
            "键解码判定，输出形态原样"
        );
        assert_eq!(
            redact_url("https://a.example/x?%61ccess_token=abc"),
            "https://a.example/x?%61ccess_token=[redacted]"
        );
        assert_eq!(
            redact_url("https://user:pass@example.com/x?token=1"),
            "https://user:[redacted]@example.com/x?token=[redacted]"
        );
        assert_eq!(
            redact_url("https://bob:secret@proxy.example.com:8080/p"),
            "https://bob:[redacted]@proxy.example.com:8080/p",
            "无 query 的 URL 也要脱 userinfo"
        );
        assert_eq!(
            redact_url("https://ghp_tokenvalue@example.com/x"),
            "https://[redacted]@example.com/x",
            "无冒号的纯 userinfo 也脱"
        );
    }

    /// 非 JSON 路径进来却呈结构化形态 → 整体拒绝（Uncertain）：
    /// 定界不可信时保留前缀可能恰好截断在密钥中间
    #[test]
    fn text_rejects_structured_looking_bodies() {
        assert_eq!(
            redact_text_body(r#"{"token": "abc""#),
            Err(RedactReject::Uncertain)
        );
        assert_eq!(redact_text_body(" [1,2]"), Err(RedactReject::Uncertain));
        // 普通文本不受影响
        assert!(redact_text_body("hello world").is_ok());
    }

    // ---------- 非敏感键内嵌 URL（回跳 / next 参数） ----------

    /// 非敏感键的值是完整 URL / 裸 query 时，其内嵌 query/fragment 里的敏感
    /// 值同样脱敏（OAuth 回跳参数携带 token 是常见形态）；外层键名/分隔符/
    /// 值形态原样
    #[test]
    fn redact_url_redacts_embedded_url_secrets_in_non_sensitive_values() {
        assert_eq!(
            redact_url("https://a.example/cb?next=https://b.example/x?access_token=SECRET"),
            "https://a.example/cb?next=https://b.example/x?access_token=[redacted]"
        );
        // fragment 承载的内嵌 URL（OAuth implicit 走 fragment）
        assert_eq!(
            redact_url("https://a.example/cb#next=https://b.example/x#access_token=SECRET"),
            "https://a.example/cb#next=https://b.example/x#access_token=[redacted]"
        );
        // 内嵌 URL 带多参：内层敏感参数脱敏、内层非敏感参数原样
        assert_eq!(
            redact_url("https://a.example/cb?next=https://b.example/x?access_token=SECRET&page=2"),
            "https://a.example/cb?next=https://b.example/x?access_token=[redacted]&page=2"
        );
        // 外层键敏感仍整体替换（现行为不变，即使值里嵌 URL）
        assert_eq!(
            redact_url("https://a.example/cb?token=https://b.example/x?token=SECRET"),
            "https://a.example/cb?token=[redacted]"
        );
        // 普通值不误伤（无 URL 特征 / 内层无敏感键）
        for unchanged in [
            "https://a.example/x?q=hello%20world",
            "https://a.example/x?next=/path?a=1",
            "https://a.example/x?q=color#fff",
            "https://a.example/x?q=what?",
            "https://a.example/x?page=2&size=10",
        ] {
            assert_eq!(redact_url(unchanged), unchanged, "不得误改: {unchanged}");
        }
    }

    /// percent-encoded 嵌套形态：`next=https%3A%2F%2Fb%2Fx%3Faccess_token%3DSECRET`
    /// ——编码视图定位敏感值区间，按原串区间回写（未命中字节原样，不整串重编码）
    #[test]
    fn redact_url_redacts_percent_encoded_embedded_url_secrets() {
        assert_eq!(
            redact_url("https://a.example/cb?next=https%3A%2F%2Fb.example%2Fx%3Faccess_token%3DSECRET"),
            "https://a.example/cb?next=https%3A%2F%2Fb.example%2Fx%3Faccess_token%3D[redacted]"
        );
        // 小写转义形态同判
        assert_eq!(
            redact_url("https://a.example/cb?next=https%3a%2f%2fb.example%2fx%3faccess_token%3dSECRET"),
            "https://a.example/cb?next=https%3a%2f%2fb.example%2fx%3faccess_token%3d[redacted]"
        );
        // 二次编码（回跳参数整串再编码一次）
        assert_eq!(
            redact_url("https://a.example/cb?next=https%253A%252F%252Fb.example%252Fx%253Faccess_token%253DSECRET"),
            "https://a.example/cb?next=https%253A%252F%252Fb.example%252Fx%253Faccess_token%253D[redacted]"
        );
        // fragment 编码分界 %23 同样覆盖
        assert_eq!(
            redact_url("https://a.example/cb?next=https%3A%2F%2Fb.example%2Fx%23access_token%3DSECRET"),
            "https://a.example/cb?next=https%3A%2F%2Fb.example%2Fx%23access_token%3D[redacted]"
        );
        // 普通 percent-encoded 值不误伤
        for unchanged in [
            "https://a.example/x?q=hello%20world",
            "https://a.example/x?next=%2Fpath%3Fa%3D1",
        ] {
            assert_eq!(redact_url(unchanged), unchanged, "不得误改: {unchanged}");
        }
    }

    /// 多层嵌套：阈值内逐层脱敏；超过深度上限不再逐层下钻而是整值替换 （防递归炸弹且不留明文）
    #[test]
    fn redact_url_embedded_nesting_is_bounded() {
        // 阈值内（两层嵌套）逐层保留结构
        assert_eq!(
            redact_url("https://a.example/cb?next=https://b.example/cb?next=https://c.example/x?access_token=SECRET"),
            "https://a.example/cb?next=https://b.example/cb?next=https://c.example/x?access_token=[redacted]"
        );
        // 深度炸弹：20 层嵌套必须终止、无明文、输出长度受控
        let mut nested = "https://a.example/x?access_token=SECRET".to_string();
        for _ in 0..20 {
            nested = format!("https://a.example/cb?next={nested}");
        }
        let out = redact_url(&nested);
        assert!(!out.contains("SECRET"), "深度上限下仍不得留明文: {out}");
        assert!(out.contains(REDACTED), "至少外层被脱敏: {out}");
        assert!(out.len() < nested.len() + 64, "输出不因嵌套膨胀");
        // percent-encoded 深度嵌套：整串编码一次后仍终止且无明文
        let enc = nested
            .replace('?', "%3F")
            .replace('#', "%23")
            .replace('=', "%3D");
        let out = redact_url(&format!("https://a.example/cb?next={enc}"));
        assert!(!out.contains("SECRET"), "编码深度嵌套仍不得留明文: {out}");
    }

    /// JSON / 文本模式与 redact_url 对同形输入一致：内嵌编码 URL 的敏感值
    /// 同样脱敏，输出仍可正常解析；普通值不误伤
    #[test]
    fn json_and_text_redact_embedded_encoded_url_secrets_consistently() {
        let out = redact_json_body(
            r#"{"next":"https%3A%2F%2Fb.example%2Fx%3Faccess_token%3DSECRET","note":"hello%20world"}"#,
        )
        .unwrap();
        assert_eq!(
            out,
            r#"{"next":"https%3A%2F%2Fb.example%2Fx%3Faccess_token%3D[redacted]","note":"hello%20world"}"#
        );
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            parsed["next"],
            "https%3A%2F%2Fb.example%2Fx%3Faccess_token%3D[redacted]",
            "输出仍是合法 JSON"
        );
        assert_eq!(
            redact_text_body("next=https%3A%2F%2Fb.example%2Fx%3Faccess_token%3DSECRET").unwrap(),
            "next=https%3A%2F%2Fb.example%2Fx%3Faccess_token%3D[redacted]"
        );
        assert_eq!(
            redact_text_body("next=https://b.example/x?access_token=SECRET").unwrap(),
            "next=https://b.example/x?access_token=[redacted]"
        );
        assert_eq!(
            redact_text_body("note=hello%20world").unwrap(),
            "note=hello%20world",
            "普通值不误伤"
        );
    }

    // ---------- mime ----------

    #[test]
    fn text_mime_whitelist_and_json_classification() {
        for mime in [
            "text/html",
            "text/plain; charset=utf-8",
            "application/json",
            "application/vnd.api+json",
            "application/xml",
            "application/atom+xml",
            "TEXT/CSS",
        ] {
            assert!(is_text_mime(mime), "应拉 body: {mime}");
        }
        for mime in ["image/png", "application/octet-stream", "", "font/woff2"] {
            assert!(!is_text_mime(mime), "不应拉 body: {mime}");
        }
        assert!(is_json_mime("application/json"));
        assert!(is_json_mime("application/ld+json; charset=utf8"));
        assert!(!is_json_mime("text/plain"));
        assert!(!is_json_mime("application/xml"));
    }

    /// 落环入口分流：JSON mime → tokenizer；text → 模式扫描 + 结构化拒绝
    #[test]
    fn redact_body_dispatches_by_mime() {
        assert_eq!(
            redact_body(Some("application/json"), r#"{"token":"x"}"#).unwrap(),
            r#"{"token":"[redacted]"}"#
        );
        assert_eq!(
            redact_body(Some("text/plain"), "Bearer xyz").unwrap(),
            "Bearer [redacted]"
        );
        // text mime + JSON 形态 → 拒绝
        assert_eq!(
            redact_body(Some("text/plain"), r#"{"token":"x"}"#),
            Err(RedactReject::Uncertain)
        );
        // mime 缺失按文本模式
        assert_eq!(redact_body(None, "a=1").unwrap(), "a=1");
    }
}
