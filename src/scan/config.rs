//! Config Analyzer：配置 Key 的定义与引用。
//!
//! 定义侧：application*/bootstrap* 的 yml/yaml/properties（层级 Key 展平）。
//! 引用侧：@Value、Environment.getProperty、Binder.bind、
//! @ConditionalOnProperty、@ConfigurationProperties（prefix + 字段）。

use crate::model::ConfigRecord;
use crate::scan::java::camel_to_snake;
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

/// 扫描 Java 源码中的配置引用（原始文本层面，逐文件）。
/// `files`: (相对路径, 原始源码)；`classes`: 已解析的类（用于归属与方法定位）。
pub fn scan_config_usages(files: &[(String, String)]) -> Vec<ConfigRecord> {
    let mut out = Vec::new();
    for (rel, src) in files {
        scan_java_file(rel, src, &mut out);
    }
    out
}

fn scan_java_file(rel: &str, src: &str, out: &mut Vec<ConfigRecord>) {
    let owner = rel
        .rsplit('/')
        .next()
        .unwrap_or(rel)
        .trim_end_matches(".java")
        .to_string();
    let chars: Vec<char> = src.chars().collect();

    // 类级 @ConditionalOnProperty(prefix = "a", name = "b") / (value = "a.b")
    for (key, line) in find_annotation_keys(src, "ConditionalOnProperty") {
        out.push(rec(rel, &owner, "", key, "CONDITION", "conditional", line, &chars));
    }
    // @ConfigurationProperties(prefix = "app.redis") -> 类内字段展平
    for (prefix, line) in find_config_prefixes(src, "ConfigurationProperties") {
        for (fname, ftype) in fields_after(src, find_annotation_end(src, "ConfigurationProperties")) {
            let variants = prop_key_variants(&prefix, &fname);
            let key = variants.last().cloned().unwrap_or_default();
            out.push(ConfigRecord {
                id: format!("{rel}:{}", line),
                key,
                operation: "READ".into(),
                property_type: Some(ftype),
                file: rel.to_string(),
                line,
                end_line: line,
                owner: owner.to_string(),
                method: String::new(),
                source: "configuration-properties".into(),
                confidence: "inferred".into(),
            });
        }
    }
    // @Value("${k}") / @Value("${k:default}")
    for (key, off) in find_value_keys(src) {
        let line = line_of(&chars, off);
        out.push(rec(rel, &owner, "", key, "READ", "annotation", line, &chars));
    }
    // environment.getProperty("k") / Binder.get(env).bind("k", ...)
    for (key, off) in find_call_string_args(src, &["getProperty", "getRequiredProperty"]) {
        let line = line_of(&chars, off);
        out.push(rec(rel, &owner, "", key, "READ", "environment", line, &chars));
    }
    for (key, off) in find_call_string_args(src, &["bind"]) {
        let line = line_of(&chars, off);
        out.push(rec(rel, &owner, "", key, "READ", "binder", line, &chars));
    }
}

fn rec(
    file: &str,
    owner: &str,
    method: &str,
    key: String,
    operation: &str,
    source: &str,
    line: u32,
    _chars: &[char],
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

/// `@Value("${k}")` 的 key 与偏移。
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
                    if let Some(k) = extract_placeholder(&lit) {
                        out.push((k, abs));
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

/// `${...}` 中的 key（含默认值折掉 :default）。
fn extract_placeholder(s: &str) -> Option<String> {
    let inner = s.trim().strip_prefix("${")?.strip_suffix('}')?;
    let key = inner.split(':').next().unwrap_or(inner);
    Some(key.trim().to_string())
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

/// @ConfigurationProperties 的 prefix 属性。
fn find_config_prefixes(src: &str, ann: &str) -> Vec<(String, u32)> {
    find_annotation_keys(src, ann)
        .into_iter()
        .map(|(k, l)| (k, l))
        .collect()
}

/// 注解之后（跳过类声明行）的字段：(字段名, 类型简单名)。
/// 简化：从注解位置起按 `;` 分段，找 `private/public Type name` 形式。
fn fields_after(src: &str, from: usize) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let tail = &src[from..];
    let limit = tail.find(" class ").unwrap_or(tail.len());
    for seg in tail[..limit].split(';') {
        let seg = seg.trim();
        if seg.contains('(') || seg.is_empty() {
            continue;
        }
        let words: Vec<&str> = seg.split_whitespace().collect();
        if words.len() >= 2 {
            if let Some(name) = words.last() {
                let ty = words[words.len() - 2]
                    .trim_start_matches("private")
                    .trim_start_matches("public");
                out.push((name.to_string(), ty.to_string()));
            }
        }
    }
    out
}

/// @ConfigurationProperties 注解结束的偏移（粗略：注解名位置 + 200 或行尾）。
fn find_annotation_end(src: &str, ann: &str) -> usize {
    src.find(&format!("@{ann}")).map(|p| p + ann.len() + 1).unwrap_or(0)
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
