//! 查询层：Redis / Config / 源码位置 的索引查询与渲染。CLI 与 MCP 共用。

use crate::model::Index;

/// key 模板匹配：查询串含 `{` 视为模板（按字面比较），
/// 否则视为具体值（或前缀），模板中的 `{var}` 折成通配。
pub fn key_matches(rec_key: &str, query: &str) -> bool {
    if query.contains('{') {
        return rec_key == query;
    }
    if rec_key == query {
        return true;
    }
    // 模板 -> 正则（{x} -> .+），用具体 key 匹配模板
    if rec_key.contains('{') {
        let mut pat = String::from("^");
        let mut chars = rec_key.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '{' {
                while let Some(x) = chars.next() {
                    if x == '}' {
                        break;
                    }
                }
                pat.push_str(".+");
            } else {
                pat.push_str(&regex::escape(&c.to_string()));
            }
        }
        pat.push('$');
        if let Ok(re) = regex::Regex::new(&pat) {
            return re.is_match(query);
        }
    }
    false
}

/// 配置 key 匹配：精确或层级前缀（app.redis 匹配 app.redis.host）。
pub fn config_key_matches(rec_key: &str, query: &str) -> bool {
    rec_key == query || rec_key.starts_with(&format!("{query}."))
}

/// 调用上下文：某个 `Class#method` 的直接调用者与可达 HTTP 路由
/// （来自统一的逆向索引，SQL/Redis/Config 共用）。
pub struct CallContext {
    pub direct_callers: Vec<String>,
    pub routes: Vec<String>,
}

/// 从逆向索引解析调用上下文（index.reverse 已在 scan 时预计算 BFS）。
pub fn resolve_call_context(index: &Index, owner: &str, method: &str) -> CallContext {
    let key = format!("{owner}#{method}");
    let entry = index.reverse.get(&key);
    let routes = entry
        .map(|e| {
            e.routes
                .iter()
                .map(|r| format!("{} {}", r.method, r.path))
                .collect()
        })
        .unwrap_or_default();
    CallContext {
        direct_callers: entry.map(|e| e.direct_callers.clone()).unwrap_or_default(),
        routes,
    }
}

/// 渲染一条记录的调用链上下文（有调用者或路由才输出）。
fn render_context(out: &mut String, ctx: &CallContext) {
    if ctx.direct_callers.is_empty() && ctx.routes.is_empty() {
        return;
    }
    if !ctx.direct_callers.is_empty() {
        out.push_str(&format!("    ↳ 调用者: {}\n", ctx.direct_callers.join(", ")));
    }
    if !ctx.routes.is_empty() {
        out.push_str(&format!("    ↳ 上游路由: {}\n", ctx.routes.join(", ")));
    }
}

pub fn render_redis(index: &Index, sub: &str, query: &str) -> String {
    let want_op = |op: &str| match sub {
        "writers" => op == "WRITE" || op == "INCREMENT",
        "readers" => op == "READ",
        "deletes" => op == "DELETE",
        "consumers" => op == "POP",
        "lockers" => op == "LOCK",
        _ => true,
    };
    let mut hits: Vec<_> = index
        .redis_records
        .iter()
        .filter(|r| key_matches(&r.key, query) && want_op(&r.operation))
        .collect();
    hits.sort_by(|a, b| (a.key.clone(), a.file.clone(), a.line).cmp(&(b.key.clone(), b.file.clone(), b.line)));
    if hits.is_empty() {
        return format!("未找到 Redis Key 匹配: {query}（先对项目根运行 scan）");
    }
    let mut out = format!("Redis [{sub}] \"{query}\" —— {} 处:\n", hits.len());
    for r in hits {
        out.push_str(&format!(
            "  {} | {} | {}:{} | {}#{} | {} | {}\n",
            r.operation,
            r.key,
            r.file,
            r.line,
            r.owner,
            r.method,
            r.data_type,
            r.confidence
        ));
        render_context(&mut out, &resolve_call_context(index, &r.owner, &r.method));
    }
    out.push_str("\n说明: OPERATION | KEY | 文件:行 | 类#方法 | 数据类型 | 置信度\n");
    out
}

pub fn render_config(index: &Index, sub: &str, query: &str) -> String {
    let records: Vec<_> = match sub {
        "undefined" => {
            // 被引用但无 DEFINITION 的 key
            index
                .config_records
                .iter()
                .filter(|r| {
                    r.operation != "DEFINITION"
                        && !index.config_records.iter().any(|d| {
                            d.operation == "DEFINITION"
                                && (d.key == r.key
                                    || d.key.starts_with(&format!("{}.", r.key))
                                    || r.key.starts_with(&format!("{}.", d.key)))
                        })
                })
                .collect()
        }
        "unused" => index
            .config_records
            .iter()
            .filter(|r| {
                r.operation == "DEFINITION"
                    && !index
                        .config_records
                        .iter()
                        .any(|u| u.operation != "DEFINITION" && (config_key_matches(&r.key, &u.key) || config_key_matches(&u.key, &r.key)))
            })
            .collect(),
        _ => index
            .config_records
            .iter()
            .filter(|r| config_key_matches(&r.key, query))
            .collect(),
    };
    if records.is_empty() {
        return match sub {
            "undefined" | "unused" => format!("config [{sub}]：无结果"),
            _ => format!("未找到配置 Key 匹配: {query}"),
        };
    }
    let mut out = format!("Config [{sub}]{} —— {} 条:\n", if query.is_empty() { String::new() } else { format!(" \"{query}\"") }, records.len());
    for r in records {
        out.push_str(&format!(
            "  {} | {} | {}:{} | {}#{} | {} | {}\n",
            r.operation, r.key, r.file, r.line, r.owner, r.method, r.source, r.confidence
        ));
        if !r.method.is_empty() {
            render_context(&mut out, &resolve_call_context(index, &r.owner, &r.method));
        }
    }
    out.push_str("\n说明: OPERATION | KEY | 文件:行 | 类 | 方法 | 来源 | 置信度\n");
    out
}

/// 源码位置反查：file:line -> 该位置关联的 SQL / Redis / Config 记录。
pub fn render_source_usages(index: &Index, loc: &str) -> String {
    let (file, line) = match loc.rsplit_once(':') {
        Some((f, l)) => (f.to_string(), l.parse::<u32>().unwrap_or(0)),
        None => return format!("位置格式应为 文件:行号，收到: {loc}"),
    };
    let contains = |f: &str, l: u32, e: u32| f == file && l <= line && line <= e.max(l);
    let mut out = format!("源码位置 {loc} 关联:\n");
    let sql_hits: Vec<_> = index
        .records
        .iter()
        .filter(|r| contains(&r.file, r.line, r.end_line))
        .collect();
    for r in &sql_hits {
        out.push_str(&format!("  SQL   | {} | {}#{} | {}:{}\n", r.kind, r.owner, r.method, r.file, r.line));
    }
    let redis_hits: Vec<_> = index
        .redis_records
        .iter()
        .filter(|r| contains(&r.file, r.line, r.end_line))
        .collect();
    for r in &redis_hits {
        out.push_str(&format!(
            "  REDIS | {} {} | {}#{} | {}:{}\n",
            r.operation, r.key, r.owner, r.method, r.file, r.line
        ));
    }
    let cfg_hits: Vec<_> = index
        .config_records
        .iter()
        .filter(|r| r.file == file && r.line.abs_diff(line) <= 2)
        .collect();
    for r in &cfg_hits {
        out.push_str(&format!("  CFG   | {} {} | {} | {}:{}\n", r.operation, r.key, r.source, r.file, r.line));
    }
    if sql_hits.is_empty() && redis_hits.is_empty() && cfg_hits.is_empty() {
        out.push_str("  （无直接关联记录）\n");
    }
    out
}
