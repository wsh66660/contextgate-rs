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

/// (数据类型, 操作) 分类表：按方法名。
fn classify(method: &str) -> Option<(&'static str, &'static str)> {
    match method {
        // RedisTemplate 直接方法
        "delete" => return Some(("unknown", "DELETE")),
        "hasKey" => return Some(("unknown", "EXISTS")),
        "expire" => return Some(("unknown", "EXPIRE")),
        "get" | "multiGet" => return Some(("unknown", "READ")),
        "set" | "del" => return Some(("unknown", "WRITE")),
        // Jedis/Lettuce 直连
        "hget" => return Some(("hash", "READ")),
        "hset" => return Some(("hash", "WRITE")),
        // Redisson 对象构造：操作取决于外层调用
        "getBucket" | "getMap" | "getLock" | "getQueue" | "getList" | "getSet" => {
            return Some(("unknown", "UNKNOWN"))
        }
        _ => None,
    }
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
    out.dedup_by(|a, b| a.file == b.file && a.line == b.line && a.key == b.key && a.operation == b.operation);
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

/// 收集方法体内 `String name = EXPR;` 局部变量（顺序扫描，按出现顺序求值）。
fn collect_locals(body: &str, cls: &JavaClass, returns: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut locals: BTreeMap<String, String> = BTreeMap::new();
    for seg in body.split(';') {
        let seg = seg.trim();
        let Some(eq) = seg.find('=') else { continue };
        let head = &seg[..eq];
        let rhs = &seg[eq + 1..];
        // 去掉前导 `final` / 类型：取类型段最后一个词作为变量名前的一个词……
        // 简化：`String name` 或 `String name` 前有 final；类型必须是 String 才参与 key 拼接
        let words: Vec<&str> = head.split_whitespace().collect();
        if words.len() < 2 {
            continue;
        }
        if !(words.iter().any(|w| *w == "String") && words.iter().any(|w| *w == "final" || is_ident(w))) {
            continue;
        }
        let name = words[words.len() - 1];
        if !is_ident(name) {
            continue;
        }
        if let Some((tpl, _)) = fold_key_expr(rhs, &cls.constants, &locals, returns) {
            locals.insert(name.to_string(), tpl);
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

        let mut hit: Option<(String, &'static str, String, bool)> = None; // (dataType, op, key_src, indirect)
        if on_chain && !name.is_empty() {
            // receiver 里出现的第一个客户端变量
            let base = recv.split('.').next().unwrap_or("").trim();
            let is_client = clients.contains_key(base) || base.to_lowercase().contains("redis");
            if is_client {
                // opsForXxx 链：数据结构从 receiver（redisTemplate.opsForValue()）推断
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
                if let Some((dt, op)) = classify(&name) {
                    // Redisson getBucket(k).get() 等：容器类型从 receiver 细化
                    let dt = if recv.contains("getBucket") { "bucket".to_string() }
                        else if recv.contains("getMap") { "map".to_string() }
                        else if recv.contains("getLock") { "lock".to_string() }
                        else if let Some(cdt) = chain_dt { cdt.to_string() }
                        else { dt.to_string() };
                    hit = Some((dt, op, args, false));
                }
            }
        }
        if let Some((data_type, op, key_src, indirect)) = hit {
            let (kidx, fidx) = key_field_index(&op, &data_type);
            let argv = split_args(&key_src);
            let key_arg = argv.get(kidx).cloned().unwrap_or_default();
            if let Some((tpl, conf)) = fold_key_expr(&key_arg, &cls.constants, &locals, returns) {
                let field = fidx
                    .and_then(|fi| argv.get(fi).cloned())
                    .and_then(|f| fold_key_expr(&f, &cls.constants, &locals, returns).map(|(t, _)| t));
                let line = m.line + chars[..i].iter().filter(|&&c| c == '\n').count() as u32;
                let end_line = m.line + chars[..args_end].iter().filter(|&&c| c == '\n').count() as u32;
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
                    indirect,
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
