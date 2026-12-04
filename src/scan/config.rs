//! Config Analyzer：配置 Key 的定义与引用。
//!
//! 定义侧：application*/bootstrap* 的 yml/yaml/properties（层级 Key 展平）。
//! 引用侧：@Value、Environment.getProperty、Binder.bind、
//! @ConditionalOnProperty、@ConfigurationProperties（prefix + 字段）。

use crate::model::ConfigRecord;
use crate::scan::java::{camel_to_snake, JavaClass};
use std::collections::BTreeMap;
use std::path::Path;

/// 扫描配置文件定义（yml/properties），返回记录。
pub fn scan_config_files(root: &Path) -> Vec<ConfigRecord> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| !crate::scan::java::is_excluded_dir(e))
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
    {
        let name = entry.file_name().to_string_lossy().to_string();
        let is_def = (name.starts_with("application") || name.starts_with("bootstrap"))
            && matches!(
                entry.path().extension().and_then(|e| e.to_str()),
                Some("yml" | "yaml" | "properties")
            );
        if !is_def {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(root)
            .unwrap_or(entry.path())
            .to_string_lossy()
            .replace('\\', "/");
        if let Ok(content) = std::fs::read_to_string(entry.path()) {
            if name.ends_with(".properties") {
                scan_properties(&content, &rel, &mut out);
            } else {
                scan_yaml(&content, &rel, &mut out);
            }
        }
    }
    out
}

/// properties：`a.b.c = value`。
fn scan_properties(content: &str, file: &str, out: &mut Vec<ConfigRecord>) {
    for (i, line) in content.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        let Some(eq) = line.find(['=', ':']) else { continue };
        let key = line[..eq].trim().to_string();
        if key.is_empty() {
            continue;
        }
        out.push(ConfigRecord {
            id: format!("{file}:{}", i + 1),
            key,
            operation: "DEFINITION".into(),
            property_type: None,
            file: file.to_string(),
            line: (i + 1) as u32,
            end_line: (i + 1) as u32,
            owner: file_name_of(file),
            method: String::new(),
            source: "properties".into(),
            confidence: "exact".into(),
        });
    }
}

/// 极简 YAML 展平：按缩进推导层级，`key:` 与 `key: value`；
/// 列表项 `- x` 跳过（v1 不索引集合元素下标）。
fn scan_yaml(content: &str, file: &str, out: &mut Vec<ConfigRecord>) {
    let mut stack: Vec<(usize, String)> = Vec::new(); // (indent, key)
    for (i, raw) in content.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim_end();
        if line.trim().is_empty() || line.trim().starts_with('-') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let body = line.trim();
        let Some(colon) = body.find(':') else { continue };
        let key = body[..colon].trim().to_string();
        let value = body[colon + 1..].trim().to_string();
        if key.is_empty() {
            continue;
        }
        // 维护层级栈
        while let Some((ind, _)) = stack.last() {
            if *ind >= indent {
                stack.pop();
            } else {
                break;
            }
        }
        let prefix = stack
            .iter()
            .map(|(_, k)| k.clone())
            .collect::<Vec<_>>()
            .join(".");
        if value.is_empty() {
            // 中间节点：只进栈，不产记录
            stack.push((indent, key.clone()));
            continue;
        }
        let full = if prefix.is_empty() { key } else { format!("{prefix}.{key}") };
        out.push(ConfigRecord {
            id: format!("{file}:{}", i + 1),
            key: full,
            operation: "DEFINITION".into(),
            property_type: None,
            file: file.to_string(),
            line: (i + 1) as u32,
            end_line: (i + 1) as u32,
            owner: file_name_of(file),
            method: String::new(),
            source: "yaml".into(),
            confidence: "exact".into(),
        });
    }
}

fn file_name_of(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// 扫描 Java 源码中的配置引用。复用 Java Parser 的解析结果：
/// 方法级引用（getProperty / bind）直接扫 `JavaMethod.body`（已去注释），
/// 精确归属到 `Class#method`；注解（@Value / @ConditionalOnProperty /
/// @ConfigurationProperties）在去注释的类源码上扫，消除注释误报。
pub fn scan_config_usages(
    classes: &[JavaClass],
    raw_by_file: &BTreeMap<String, String>,
) -> Vec<ConfigRecord> {
    let mut out = Vec::new();
    for cls in classes {
        // 方法体（已去注释）：引用归属到具体方法
        for m in &cls.methods {
            for (key, off) in find_call_string_args(&m.body, &["getProperty", "getRequiredProperty"]) {
                out.push(rec(
                    &cls.file,
                    &cls.name,
                    &m.name,
                    key,
                    "READ",
                    "environment",
                    m.body_start_line + m.body[..off].matches('\n').count() as u32,
                ));
            }
            for (key, off) in find_call_string_args(&m.body, &["bind"]) {
                out.push(rec(
                    &cls.file,
                    &cls.name,
                    &m.name,
                    key,
                    "READ",
                    "binder",
                    m.body_start_line + m.body[..off].matches('\n').count() as u32,
                ));
            }
        }
        // 类级/字段级注解：在去注释的原始文本上扫（配置 key 在字符串里，保留）
        let Some(src) = raw_by_file.get(&cls.file) else { continue };
        let cleaned = crate::scan::java::strip_comments(src);
        for (key, off) in find_value_keys(&cleaned) {
            // off 是 str.find 得到的 UTF-8 字节偏移，直接按字节切片数换行
            let line = cleaned[..off].matches('\n').count() as u32 + 1;
            out.push(rec(&cls.file, &cls.name, "", key, "READ", "annotation", line));
        }
        for (key, line) in find_annotation_keys(&cleaned, "ConditionalOnProperty") {
            out.push(rec(&cls.file, &cls.name, "", key, "CONDITION", "conditional", line));
        }
        // @ConfigurationProperties：直接用解析好的 fields，不重复解析类体；
        // 字段类型是项目内其它类（嵌套绑定）时递归展开属性路径
        if cls.annotations.iter().any(|a| a == "ConfigurationProperties") {
            let prefix = cls
                .ann_values
                .get("ConfigurationProperties")
                .cloned()
                .unwrap_or_default();
            resolve_properties(&prefix, cls, classes, &mut std::collections::HashSet::new(), &mut out);
        }
    }
    out
}

fn rec(
    file: &str,
    owner: &str,
    method: &str,
    key: String,
    operation: &str,
    source: &str,
    line: u32,
) -> ConfigRecord {
    ConfigRecord {
        id: format!("{file}:{line}:{source}"),
        key,
        operation: operation.into(),
        property_type: None,
        file: file.to_string(),
        line,
        end_line: line,
        owner: owner.to_string(),
        method: method.to_string(),
        source: source.into(),
        confidence: "exact".into(),
    }
}

/// 递归解析 ConfigurationProperties 属性路径：
/// 叶子字段生成 READ 记录；字段类型命中项目内其它类（嵌套对象，含
/// 内部静态类）时以 `prefix.field` 为新前缀递归展开（visited 防环）。
fn resolve_properties(
    prefix: &str,
    cls: &JavaClass,
    classes: &[JavaClass],
    visited: &mut std::collections::HashSet<String>,
    out: &mut Vec<ConfigRecord>,
) {
    if !visited.insert(cls.name.clone()) {
        return;
    }
    for (fname, ftype) in &cls.fields {
        let variants = prop_key_variants(prefix, fname);
        let key = variants.first().cloned().unwrap_or_default();
        if key.is_empty() {
            continue;
        }
        if let Some(nested) = classes.iter().find(|c| &c.name == ftype) {
            resolve_properties(&key, nested, classes, visited, out);
        } else {
            out.push(ConfigRecord {
                id: format!("{}:{}:{}", cls.file, cls.line, key),
                key,
                operation: "READ".into(),
                property_type: Some(ftype.clone()),
                file: cls.file.clone(),
                line: cls.line,
                end_line: cls.line,
                owner: cls.name.clone(),
                method: String::new(),
                source: "configuration-properties".into(),
                confidence: "inferred".into(),
            });
        }
    }
    visited.remove(&cls.name);
}

fn line_of(chars: &[char], off: usize) -> u32 {
    chars[..off.min(chars.len())].iter().filter(|&&c| c == '\n').count() as u32
        + 1
}

/// 在源码中找 `@Name(...)` 注解参数里的配置 key（prefix + name / value）。
fn find_annotation_keys(src: &str, ann: &str) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    let mut rest = src;
    let mut offset = 0usize;
    while let Some(p) = rest.find(&format!("@{ann}")) {
        let abs = offset + p;
        let tail = &src[abs..];
        // 取括号内文本
        if let Some(open) = tail.find('(') {
            if let Some(close) = tail[open..].find(')') {
                let inner = &tail[open + 1..open + close];
                let prefix = attr_value(inner, "prefix").unwrap_or_default();
                let names = attr_value(inner, "name").or_else(|| attr_value(inner, "value"));
                let line = (src[..abs].matches('\n').count() + 1) as u32;
                match names {
                    Some(n) => {
                        for nm in split_names(&n) {
                            let full = if prefix.is_empty() || nm.is_empty() {
                                format!("{prefix}{nm}")
                            } else {
                                format!("{prefix}.{nm}")
                            };
                            if !full.is_empty() && full != "." {
                                out.push((full, line));
                            }
                        }
                    }
                    None => {
                        if !prefix.is_empty() {
                            out.push((prefix, line));
                        }
                    }
                }
                offset = abs + open + close;
                rest = &src[offset..];
                continue;
            }
        }
        offset = abs + ann.len() + 1;
        rest = &src[offset..];
    }
    out
}

/// `@Value("...")` 的 key 与偏移：字符串中全部 `${...}` 占位符
/// （`@Value("${a}:${b}")` -> a、b；`:default` 默认值折掉）。
fn find_value_keys(src: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut rest = src;
    let mut base = 0usize;
    while let Some(p) = rest.find("@Value") {
        let abs = base + p;
        let tail = &src[abs..];
        if let Some(open) = tail.find('(') {
            if let Some(lit_end) = tail[open..].find(')') {
                let inner = &tail[open..open + lit_end];
                if let Some(lit) = crate::scan::java::first_string_literal(inner) {
                    // ${...} 占位符；SpEL 形式 #{environment.getProperty('k')} 单独识别
                    if lit.starts_with("#{") {
                        let inner_expr = lit.trim_start_matches("#{" ).trim_end_matches('}');
                        for (k, _) in find_call_string_args(inner_expr, &["getProperty"]) {
                            out.push((k, abs));
                        }
                    } else {
                        for k in extract_placeholders(&lit) {
                            out.push((k, abs));
                        }
                    }
                }
                base = abs + open + lit_end;
                rest = &src[base..];
                continue;
            }
        }
        base = abs + "@Value".len();
        rest = &src[base..];
    }
    out
}

/// `getProperty("k")` / `bind("k", ...)` 等调用第一个字符串实参。
fn find_call_string_args(src: &str, methods: &[&str]) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for m in methods {
        let pat = format!(".{m}(");
        let mut rest = src;
        let mut base = 0usize;
        while let Some(p) = rest.find(&pat) {
            let abs = base + p + 1;
            let tail = &src[abs + m.len() + 1..];
            if let Some(end) = tail.find(')') {
                if let Some(lit) = crate::scan::java::first_string_literal(&tail[..end]) {
                    // key 里带默认值的占位符 ${k:x} 不常见，直接取字面量
                    out.push((lit, abs));
                }
                base = abs + m.len() + 1 + end;
                rest = &src[base..];
            } else {
                break;
            }
        }
    }
    out
}

/// 提取字符串中全部 `${...}` 占位符的 key（默认值部分折掉）。
/// `@Value("${app.host}:${app.port}")` -> ["app.host", "app.port"]。
fn extract_placeholders(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(p) = rest.find("${") {
        let Some(close) = rest[p..].find('}') else { break };
        let inner = &rest[p + 2..p + close];
        let key = inner.split(':').next().unwrap_or(inner).trim();
        if !key.is_empty() {
            out.push(key.to_string());
        }
        rest = &rest[p + close + 1..];
    }
    out
}

fn attr_value(inner: &str, attr: &str) -> Option<String> {
    // 兼容 `attr="x"` 与 `attr = "x"` 两种写法
    let mut rest = inner;
    loop {
        let p = rest.find(attr)?;
        rest = &rest[p + attr.len()..];
        rest = rest.trim_start();
        if let Some(stripped) = rest.strip_prefix('=') {
            rest = stripped;
            break;
        }
        // 等号前有其他字符（如 prefix_x），继续找下一处
    }
    rest = rest.trim_start();
    if let Some(lit) = crate::scan::java::first_string_literal(rest) {
        return Some(lit);
    }
    // 裸标识符形式 name = KEY
    let v: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
    Some(v).filter(|s| !s.is_empty())
}

/// "a", "b" 形式的多值拆分（attr_value 可能已去掉引号，二者都兼容）。
fn split_names(s: &str) -> Vec<String> {
    s.split(',')
        .map(|x| x.trim().trim_matches('"').trim_matches('\'').to_string())
        .filter(|x| !x.is_empty())
        .collect()
}

/// camelCase 字段 -> kebab（首选，Spring relaxed binding 规范形式），
/// 同时保留小写直拼变体。
fn prop_key_variants(prefix: &str, field: &str) -> Vec<String> {
    let kebab = camel_to_snake(field).replace('_', "-");
    let mut v = vec![format!("{prefix}.{kebab}")];
    let lower = field.to_lowercase();
    if lower != kebab {
        v.push(format!("{prefix}.{lower}"));
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yaml_flattens_hierarchy() {
        let content = "app:\n  redis:\n    host: localhost\n    port: 6379\n";
        let mut out = Vec::new();
        scan_yaml(content, "application.yml", &mut out);
        let keys: Vec<&str> = out.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys, vec!["app.redis.host", "app.redis.port"]);
    }

    #[test]
    fn properties_extracts_keys() {
        let mut out = Vec::new();
        scan_properties("a.b = 1\n# comment\nc.d=2", "application.properties", &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].key, "a.b");
    }

    #[test]
    fn extracts_value_annotation() {
        let src = "class A {\n  @Value(\"${app.redis.host}\")\n  String host;\n}";
        let keys = find_value_keys(src);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0, "app.redis.host");
    }

    #[test]
    fn conditional_prefix_plus_name() {
        let src = "@ConditionalOnProperty(prefix = \"app.redis\", name = \"enabled\")\nclass A {}";
        let keys = find_annotation_keys(src, "ConditionalOnProperty");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].0, "app.redis.enabled");
    }

    #[test]
    fn field_names_flatten_to_kebab() {
        assert_eq!(prop_key_variants("app.redis", "maxPoolSize")[0], "app.redis.max-pool-size");
    }
}
