//! Redis Analyzer：识别 Spring Data Redis / Redisson / Jedis / Lettuce
//! 直接调用点，解析 Key 表达式为统一模板（user:info:{userId}），
//! 并区分 READ / WRITE / DELETE / EXISTS / EXPIRE / INCREMENT / UNKNOWN。
//!
//! Key 解析采用表达式传播：字面量、类级常量、String.format、
//! 方法内局部变量、同类单 return 包装方法（间接调用）。

use crate::model::RedisRecord;
use crate::scan::java::{JavaClass, JavaMethod};
use std::collections::BTreeMap;

/// 可作为 Redis 客户端的字段/变量类型（简单名）。
const CLIENT_TYPES: &[&str] = &[
    "RedisTemplate",
    "StringRedisTemplate",
    "ReactiveRedisTemplate",
    "ReactiveStringRedisTemplate",
    "RedissonClient",
    "Jedis",
    "RedisCommands",
    "StatefulRedisConnection",
];

/// Redis API 规则表：(数据结构, 方法名, 操作)。新增客户端/方法时只需扩表，
/// 核心扫描逻辑不变。`value`/`hash` 等由 opsForXxx() 链推断；
/// `direct` 为 RedisTemplate 顶层方法；`jedis` 为直连客户端；
/// `bucket/map/lock/queue/collection` 为 Redisson 对象方法。
const OPS: &[(&str, &str, &str)] = &[
    // RedisTemplate 顶层
    ("direct", "delete", "DELETE"),
    ("direct", "hasKey", "EXISTS"),
    ("direct", "expire", "EXPIRE"),
    ("direct", "getExpire", "READ"),
    // Value
    ("value", "get", "READ"),
    ("value", "multiGet", "READ"),
    ("value", "set", "WRITE"),
    ("value", "setIfAbsent", "WRITE"),
    ("value", "setIfPresent", "WRITE"),
    ("value", "increment", "INCREMENT"),
    ("value", "decrement", "INCREMENT"),
    // Hash
    ("hash", "get", "READ"),
    ("hash", "entries", "READ"),
    ("hash", "values", "READ"),
    ("hash", "hasKey", "EXISTS"),
    ("hash", "put", "WRITE"),
    ("hash", "putAll", "WRITE"),
    ("hash", "delete", "DELETE"),
    // List
    ("list", "leftPush", "WRITE"),
    ("list", "rightPush", "WRITE"),
    ("list", "range", "READ"),
    ("list", "index", "READ"),
    // 弹出是「读取并删除」的消费语义，独立于 READ/WRITE
    ("list", "leftPop", "POP"),
    ("list", "rightPop", "POP"),
    // Set
    ("set", "add", "WRITE"),
    ("set", "members", "READ"),
    ("set", "isMember", "READ"),
    ("set", "remove", "DELETE"),
    // ZSet
    ("zset", "add", "WRITE"),
    ("zset", "incrementScore", "INCREMENT"),
    ("zset", "range", "READ"),
    ("zset", "score", "READ"),
    ("zset", "rank", "READ"),
    ("zset", "remove", "DELETE"),
    // Jedis / Lettuce 直连
    ("jedis", "get", "READ"),
    ("jedis", "set", "WRITE"),
    ("jedis", "del", "DELETE"),
    ("jedis", "hget", "READ"),
    ("jedis", "hset", "WRITE"),
    // Redisson RBucket
    ("bucket", "get", "READ"),
    ("bucket", "set", "WRITE"),
    ("bucket", "isExists", "EXISTS"),
    ("bucket", "delete", "DELETE"),
    // Redisson RMap
    ("map", "get", "READ"),
    ("map", "put", "WRITE"),
    ("map", "putAll", "WRITE"),
    ("map", "remove", "DELETE"),
    // Redisson RLock
    ("lock", "lock", "LOCK"),
    ("lock", "tryLock", "LOCK"),
    ("lock", "forceLock", "LOCK"),
    ("lock", "unlock", "LOCK"),
    // Redisson RQueue / RList / RSet
    ("queue", "offer", "WRITE"),
    // 消费队列元素也是 POP 语义，不是普通读取
    ("queue", "poll", "POP"),
    ("queue", "peek", "READ"),
    ("collection", "add", "WRITE"),
    ("collection", "remove", "DELETE"),
    ("collection", "readAll", "READ"),
];

/// 按数据结构 + 方法名查操作。`data_type` 为 unknown（直连 get/set 等无法
/// 从调用点区分结构）时，回退到 jedis/direct 兜底规则。
fn lookup_op(data_type: &str, method: &str) -> Option<&'static str> {
    OPS.iter()
        .find(|(dt, m, _)| *m == method && (*dt == data_type || (data_type == "unknown" && matches!(*dt, "jedis" | "direct"))))
        .map(|(_, _, op)| *op)
}

/// (数据类型, 操作) 兜底分类：仅当方法名命中 unknown/jedis/direct 规则时
/// 返回，数据结构由调用点的链式 receiver 细化。
fn classify(method: &str) -> Option<(&'static str, &'static str)> {
    lookup_op("unknown", method).map(|op| ("unknown", op))
}

/// key 参数在参数列表中的下标（hash 的 put/get 前两位分别是 key 与 field）。
fn key_field_index(op: &str, data_type: &str) -> (usize, Option<usize>) {
    if data_type == "hash" && (op == "put" || op == "get") {
        return (0, Some(1));
    }
    (0, None)
}

/// 扫描所有类，产出 Redis 记录。
pub fn scan_redis(classes: &[JavaClass]) -> Vec<RedisRecord> {
    let mut out = Vec::new();
    for cls in classes {
        let returns = collect_return_templates(cls);
        for m in &cls.methods {
            scan_method(cls, m, &returns, &mut out);
        }
    }
    out.sort_by(|a, b| (a.file.clone(), a.line, a.id.clone()).cmp(&(b.file.clone(), b.line, b.id.clone())));
    // 同一行可能有多个不同操作（Hash field 不同、数据结构不同），完整字段去重
    out.dedup_by(|a, b| {
        a.file == b.file
            && a.line == b.line
            && a.owner == b.owner
            && a.method == b.method
            && a.key == b.key
            && a.field == b.field
            && a.data_type == b.data_type
            && a.operation == b.operation
    });
    out
}

/// 同类「单 return」包装方法：name -> key 模板。
fn collect_return_templates(cls: &JavaClass) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for m in &cls.methods {
        let t = m.body.trim();
        // 形如 return EXPR; 的单语句方法体
        let Some(expr) = t.strip_prefix("return").and_then(|e| e.trim().strip_suffix(';')) else {
            continue;
        };
        if expr.contains("return") {
            continue;
        }
        if let Some((tpl, _)) = fold_key_expr(expr, &cls.constants, &BTreeMap::new(), &BTreeMap::new()) {
            map.insert(m.name.clone(), tpl);
        }
    }
    map
}

/// 折叠一个 key 表达式 -> (模板, 置信度)。
/// exact：纯常量；inferred：含命名占位符；dynamic：含未解析片段（?）。
pub fn fold_key_expr(
    expr: &str,
    constants: &BTreeMap<String, String>,
    locals: &BTreeMap<String, String>,
    returns: &BTreeMap<String, String>,
) -> Option<(String, &'static str)> {
    let expr = expr.trim().trim_end_matches(';').trim();
    if expr.is_empty() {
        return None;
    }
    // String.format("fmt", args) -> fmt 中 %s/%d 折 {}
    if let Some(rest) = expr
        .strip_prefix("String.format(")
        .or_else(|| expr.strip_prefix("format("))
    {
        if expr.ends_with(')') {
            let inner = &rest[..rest.len() - 1];
            if let Some(fmt) = crate::scan::java::first_string_literal(inner) {
                let tpl = fmt
                    .replace("%s", "{}")
                    .replace("%d", "{}")
                    .replace("%n", "{}");
                let conf = if tpl.contains("{}") { "inferred" } else { "exact" };
                return Some((tpl, conf));
            }
        }
    }
    // 单一标识符：局部变量 / 常量 / 未知变量（命名占位符）
    if is_ident(expr) {
        if let Some(v) = locals.get(expr) {
            return Some((v.clone(), "inferred"));
        }
        if let Some(v) = constants.get(expr) {
            return Some((v.clone(), "exact"));
        }
        return Some((format!("{{{expr}}}"), "inferred"));
    }
    // 单一方法调用：同类包装方法
    if expr.ends_with(')') && !expr.contains('+') {
        if let Some(name) = extract_callee_name(expr) {
            if let Some(tpl) = returns.get(name) {
                return Some((tpl.clone(), "inferred"));
            }
        }
    }
    // 顶层 + 拼接
    let pieces = split_top_plus(expr);
    if pieces.len() > 1 {
        let mut out = String::new();
        let mut conf = "exact";
        for p in pieces {
            let p = p.trim();
            if p.is_empty() {
                continue;
            }
            if let Some((tpl, c)) = fold_key_expr(p, constants, locals, returns) {
                if c == "dynamic" {
                    conf = "dynamic";
                } else if c == "inferred" && conf != "dynamic" {
                    conf = "inferred";
                }
                out.push_str(&tpl);
            } else {
                out.push_str(&format!("{{{p}}}"));
                conf = "dynamic";
            }
        }
        return Some((out, conf));
    }
    // 单段：字面量
    if let Some(lit) = crate::scan::java::first_string_literal(expr) {
        return Some((lit, "exact"));
    }
    None
}

fn is_ident(s: &str) -> bool {
    !s.is_empty()
        && s.chars().next().map_or(false, |c| c.is_alphabetic() || c == '_')
        && s.chars().all(|c| c.is_alphanumeric() || c == '_')
        && !["true", "false", "null"].contains(&s)
}

/// `name(args...)` -> name
fn extract_callee_name(expr: &str) -> Option<&str> {
    let open = expr.find('(')?;
    let head = &expr[..open];
    let name = head.rsplit('.').next()?;
    if is_ident(name) {
        Some(name)
    } else {
        None
    }
}

/// 顶层（括号深度 0）按 + 切分。
fn split_top_plus(expr: &str) -> Vec<String> {
    let chars: Vec<char> = expr.chars().collect();
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut buf = String::new();
    let mut in_str = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            buf.push(c);
            if c == '\\' && i + 1 < chars.len() {
                buf.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                buf.push(c);
            }
            '(' => {
                depth += 1;
                buf.push(c);
            }
            ')' => {
                depth -= 1;
                buf.push(c);
            }
            '+' if depth == 0 => out.push(std::mem::take(&mut buf)),
            _ => buf.push(c),
        }
        i += 1;
    }
    out.push(buf);
    out
}

/// 轻量变量环境：顺序求值 + 重赋值覆盖 + 块级作用域。
/// - `String name = expr;` 声明并绑定；
/// - `name = expr;`（左侧为裸标识符且已绑定）重赋值覆盖；
/// - 进入 `{` 保存快照，退出 `}` 还原——块内同名变量遮蔽不会泄漏到块外。
fn collect_locals(body: &str, cls: &JavaClass, returns: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut locals: BTreeMap<String, String> = BTreeMap::new();
    let mut scope_stack: Vec<BTreeMap<String, String>> = Vec::new();
    // 按语句切分：以 ; / { / } 为界，记录界符
    let mut stmt = String::new();
    let mut in_str = false;
    let chars: Vec<char> = body.chars().collect();
    let mut i = 0usize;
    while i <= chars.len() {
        let (c, done) = if i < chars.len() { (chars[i], false) } else { (';', true) };
        i += 1;
        if !done {
            if in_str {
                stmt.push(c);
                if c == '\\' && i < chars.len() {
                    stmt.push(chars[i]);
                    i += 1;
                    continue;
                }
                if c == '"' {
                    in_str = false;
                }
                continue;
            }
            match c {
                '"' => {
                    in_str = true;
                    stmt.push(c);
                    continue;
                }
                ';' | '{' | '}' => { /* 语句边界，下方统一处理 */ }
                _ => {
                    stmt.push(c);
                    continue;
                }
            }
        }
        let seg = std::mem::take(&mut stmt);
        let boundary = if done { ';' } else { c };
        match boundary {
            '{' => {
                scope_stack.push(locals.clone());
            }
            '}' => {
                // 还原到进入块前：块内声明/覆盖一并撤销
                if let Some(outer) = scope_stack.pop() {
                    locals = outer;
                }
            }
            _ => {
                let Some(eq) = seg.find('=') else { continue };
                let head = seg[..eq].trim();
                let rhs = &seg[eq + 1..];
                let words: Vec<&str> = head.split_whitespace().collect();
                if words.len() >= 2 && words.iter().any(|w| *w == "String") {
                    // 声明：String name = expr（可含 final）
                    let name = words[words.len() - 1];
                    if is_ident(name) {
                        if let Some((tpl, _)) = fold_key_expr(rhs, &cls.constants, &locals, returns) {
                            locals.insert(name.to_string(), tpl);
                        }
                    }
                } else if words.len() == 1 && is_ident(head) && locals.contains_key(head) {
                    // 重赋值：覆盖既有绑定
                    if let Some((tpl, _)) = fold_key_expr(rhs, &cls.constants, &locals, returns) {
                        locals.insert(head.to_string(), tpl);
                    }
                }
            }
        }
    }
    locals
}

/// 单个方法内的 Redis 调用扫描。
fn scan_method(cls: &JavaClass, m: &JavaMethod, returns: &BTreeMap<String, String>, out: &mut Vec<RedisRecord>) {
    // 客户端变量：字段类型是客户端类型，或变量名含 redis
    let mut clients: BTreeMap<String, String> = BTreeMap::new(); // var -> type
    for (f, t) in &cls.fields {
        if CLIENT_TYPES.contains(&t.as_str()) || t.contains("Redis") || f.to_lowercase().contains("redis") {
            clients.insert(f.clone(), t.clone());
        }
    }
    let locals = collect_locals(&m.body, cls, returns);
    // Redisson 两层分析：`RBucket<User> b = client.getBucket(key);` 先记下
    // 变量 -> (数据结构, key 模板)，后续 b.set(v)/b.get() 用它定位真实 Key
    let redisson_objs = collect_redisson_objs(&m.body, cls, returns);
    let body = &m.body;
    let chars: Vec<char> = body.chars().collect();
    let mut i = 0usize;
    let mut seq = 0usize;
    while i < chars.len() {
        if chars[i] != '(' {
            i += 1;
            continue;
        }
        // 回溯方法名与 '.'
        let mut j = i;
        while j > 0 && (chars[j - 1].is_alphanumeric() || chars[j - 1] == '_') {
            j -= 1;
        }
        let name: String = chars[j..i].iter().collect();
        let on_chain = j >= 2 && chars[j - 1] == '.';
        // receiver：从 '.' 往前取到语句边界（; { } 或开头）
        let recv_end = j.saturating_sub(1);
        let mut recv_start = 0usize;
        let mut depth = 0i32;
        for k in (0..recv_end).rev() {
            match chars[k] {
                ')' => depth += 1,
                '(' => depth -= 1,
                ';' | '{' | '}' if depth == 0 => {
                    recv_start = k + 1;
                    break;
                }
                _ => {}
            }
        }
        let recv: String = chars[recv_start..recv_end].iter().collect();
        // 实参：平衡括号截取
        let arg_start = i + 1;
        let args_end = find_close(&chars, i).unwrap_or(i);
        let args: String = chars[arg_start..args_end].iter().collect();

        let mut hit: Option<(String, &'static str, String, Option<String>)> = None; // (dataType, op, key_src, 预解析 key 模板)
        if on_chain && !name.is_empty() {
            let base = recv.split('.').next().unwrap_or("").trim();
            // 1) Redisson 对象变量：key 来自构造调用（getBucket(key)），非本调用实参
            if let Some((dt, key_tpl)) = redisson_objs.get(base) {
                if let Some(op) = lookup_op(dt, &name) {
                    hit = Some((dt.clone(), op, String::new(), Some(key_tpl.clone())));
                }
            } else if clients.contains_key(base) || base.to_lowercase().contains("redis") {
                // 2) Redisson 构造链：redissonClient.getBucket(key).get()
                let ctor_dt = [
                    ("getBucket", "bucket"),
                    ("getMap", "map"),
                    ("getLock", "lock"),
                    ("getQueue", "queue"),
                    ("getList", "collection"),
                    ("getSet", "collection"),
                ]
                .iter()
                .find(|(ctor, _)| recv.contains(&format!(".{ctor}(")))
                .map(|(_, dt)| *dt);
                if let Some(dt) = ctor_dt {
                    if let Some(op) = lookup_op(dt, &name) {
                        // key 取构造调用的实参（getBucket 里的），不是外层 get/set 的
                        let ctor = ["getBucket", "getMap", "getLock", "getQueue", "getList", "getSet"]
                            .iter()
                            .find(|c| recv.contains(&format!(".{c}(")))
                            .copied()
                            .unwrap_or("");
                        let key_src = extract_call_args(&recv, ctor).unwrap_or_default();
                        hit = Some((dt.to_string(), op, key_src, None));
                    }
                } else {
                    // 3) opsForXxx 链：数据结构从 receiver（redisTemplate.opsForValue()）推断
                    let chain_dt = [
                        ("opsForValue()", "value"),
                        ("opsForHash()", "hash"),
                        ("opsForList()", "list"),
                        ("opsForSet()", "set"),
                        ("opsForZSet()", "zset"),
                    ]
                    .iter()
                    .find(|(s, _)| recv.contains(s))
                    .map(|(_, d)| d.to_string());
                    let resolved = if let Some(cdt) = &chain_dt {
                        lookup_op(cdt, &name).map(|op| (cdt.to_string(), op))
                    } else {
                        classify(&name).map(|(dt, op)| (dt.to_string(), op))
                    };
                    if let Some((dt, op)) = resolved {
                        hit = Some((dt, op, args, None));
                    }
                }
            }
        }
        if let Some((data_type, op, key_src, pre_resolved)) = hit {
            let (kidx, fidx) = key_field_index(&op, &data_type);
            let argv = split_args(&key_src);
            let key_arg = argv.get(kidx).cloned().unwrap_or_default();
            // 预解析模板（Redisson 变量）直接用；否则现场折叠实参
            let folded = pre_resolved
                .map(|tpl| (tpl, "inferred"))
                .or_else(|| fold_key_expr(&key_arg, &cls.constants, &locals, returns));
            if let Some((tpl, conf)) = folded {
                let field = fidx
                    .and_then(|fi| argv.get(fi).cloned())
                    .and_then(|f| fold_key_expr(&f, &cls.constants, &locals, returns).map(|(t, _)| t));
                let line = m.body_start_line + chars[..i].iter().filter(|&&c| c == '\n').count() as u32;
                let end_line = m.body_start_line + chars[..args_end].iter().filter(|&&c| c == '\n').count() as u32;
                let id = format!("{}#{}#{}", cls.name, m.name, seq);
                seq += 1;
                out.push(RedisRecord {
                    id,
                    key: tpl,
                    field,
                    expression: key_src.trim().to_string(),
                    data_type: data_type.to_string(),
                    operation: op.to_string(),
                    file: cls.file.clone(),
                    line,
                    end_line,
                    owner: cls.name.clone(),
                    method: m.name.clone(),
                    confidence: conf.to_string(),
                    indirect: false,
                });
            }
        }
        i += 1;
    }
}

/// 括号平衡的闭合下标。
fn find_close(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_str = false;
    for (k, &c) in chars.iter().enumerate().skip(open) {
        if in_str {
            if c == '\\' {
                continue;
            }
            if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
    }
    None
}

/// 取 `text` 中 `ctor(` 的顶层实参文本（括号平衡截取）。
fn extract_call_args(text: &str, ctor: &str) -> Option<String> {
    let open = text.find(&format!("{ctor}("))? + ctor.len();
    let chars: Vec<char> = text.chars().collect();
    let close = find_close(&chars, open)?;
    Some(chars[open + 1..close].iter().collect())
}

/// 收集方法体内 Redisson 对象声明：`RBucket<X> b = client.getBucket(key);`
/// -> b -> (bucket, key 模板)。同样覆盖 RMap / RLock / RQueue / RList / RSet。
fn collect_redisson_objs(
    body: &str,
    cls: &JavaClass,
    returns: &BTreeMap<String, String>,
) -> BTreeMap<String, (String, String)> {
    let mut out = BTreeMap::new();
    for seg in body.split(';') {
        let Some(ctor) = ["getBucket", "getMap", "getLock", "getQueue", "getList", "getSet"]
            .iter()
            .find(|c| seg.contains(&format!(".{c}(")))
        else {
            continue;
        };
        let Some(eq) = seg.find('=') else { continue };
        let Some(var) = seg[..eq].split_whitespace().last() else { continue };
        let var = var.trim().to_string();
        if !is_ident(&var) {
            continue;
        }
        let dt = match *ctor {
            "getBucket" => "bucket",
            "getMap" => "map",
            "getLock" => "lock",
            "getQueue" => "queue",
            _ => "collection",
        };
        let key_src = extract_call_args(seg, ctor).unwrap_or_default();
        if let Some((tpl, _)) = fold_key_expr(&key_src, &cls.constants, &BTreeMap::new(), returns) {
            out.insert(var, (dt.to_string(), tpl));
        }
    }
    out
}

/// 顶层逗号切分实参。
fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut buf = String::new();
    let mut in_str = false;
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            buf.push(c);
            if c == '\\' && i + 1 < chars.len() {
                buf.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                buf.push(c);
            }
            '(' => {
                depth += 1;
                buf.push(c);
            }
            ')' => {
                depth -= 1;
                buf.push(c);
            }
            ',' if depth == 0 => out.push(std::mem::take(&mut buf)),
            _ => buf.push(c),
        }
        i += 1;
    }
    out.push(buf);
    if out.len() == 1 && out[0].trim().is_empty() {
        out.clear();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_concat_with_placeholder() {
        let consts = BTreeMap::new();
        let locals = BTreeMap::new();
        let returns = BTreeMap::new();
        let (tpl, conf) = fold_key_expr("\"user:info:\" + userId", &consts, &locals, &returns).unwrap();
        assert_eq!(tpl, "user:info:{userId}");
        assert_eq!(conf, "inferred");
    }

    #[test]
    fn folds_const_and_literal() {
        let mut consts = BTreeMap::new();
        consts.insert("USER_KEY".to_string(), "user:info:".to_string());
        let locals = BTreeMap::new();
        let returns = BTreeMap::new();
        let (tpl, conf) = fold_key_expr("USER_KEY + id", &consts, &locals, &returns).unwrap();
        assert_eq!(tpl, "user:info:{id}");
        assert_eq!(conf, "inferred");
        let (tpl, conf) = fold_key_expr("\"user:info\"", &consts, &locals, &returns).unwrap();
        assert_eq!(tpl, "user:info");
        assert_eq!(conf, "exact");
    }

    #[test]
    fn folds_string_format() {
        let consts = BTreeMap::new();
        let locals = BTreeMap::new();
        let returns = BTreeMap::new();
        let (tpl, conf) = fold_key_expr("String.format(\"user:info:%s\", userId)", &consts, &locals, &returns).unwrap();
        assert_eq!(tpl, "user:info:{}");
        assert_eq!(conf, "inferred");
    }

    #[test]
    fn folds_unknown_piece_with_named_placeholders() {
        let consts = BTreeMap::new();
        let locals = BTreeMap::new();
        let returns = BTreeMap::new();
        let (tpl, conf) = fold_key_expr("prefix + \":\" + id", &consts, &locals, &returns).unwrap();
        assert_eq!(tpl, "{prefix}:{id}");
        assert_eq!(conf, "inferred");
    }

    #[test]
    fn splits_args_with_nested_parens() {
        let args = split_args("buildKey(id), map.get(\"x\") , 3");
        assert_eq!(args.len(), 3);
        assert_eq!(args[0].trim(), "buildKey(id)");
        assert_eq!(args[1].trim(), "map.get(\"x\")");
    }
}
