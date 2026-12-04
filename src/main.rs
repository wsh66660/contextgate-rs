//! ContextGate (Rust)：SQL ↔ 源码 静态索引。
//!
//! 用法：
//!   contextgate scan <项目根> [-o index.json]   扫描项目，生成索引（默认 <项目根>/.contextgate/index.json）
//!   contextgate find <index.json> "<SQL>"      用实际执行的 SQL 反查源码位置
//!   contextgate find <项目根> "<SQL>"          便捷形式：自动加载 <项目根>/.contextgate/index.json
//!   contextgate mcp                            MCP stdio server（scan/find 暴露为 tool）

mod matcher;
mod mcp;
mod model;
mod query;
mod scan;
mod sqlfeat;
mod store;

use std::path::{Path, PathBuf};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        print_usage();
        std::process::exit(1);
    }
    match args[0].as_str() {
        "scan" => cmd_scan(&args[1..]),
        "find" => cmd_find(&args[1..]),
        "redis" => cmd_redis(&args[1..]),
        "config" => cmd_config(&args[1..]),
        "usages" => cmd_usages(&args[1..]),
        "mcp" => mcp::run(),
        "--help" | "-h" | "help" => print_usage(),
        other => {
            eprintln!("未知子命令: {other}");
            print_usage();
            std::process::exit(1);
        }
    }
}

fn print_usage() {
    println!(
        "ContextGate (Rust) — SQL / Redis / 配置 ↔ 源码 静态索引\n\n\
用法:\n  contextgate scan <项目根> [-o index.json]   一次扫描 SQL、Redis、配置、调用图\n  \
contextgate find <index.json 或 项目根> \"<SQL>\"\n  \
contextgate redis <find|usages|writers|readers|deletes> <目标> \"<key>\"\n  \
contextgate config <find|usages|undefined|unused> <目标> [key]\n  \
contextgate usages <目标> \"<文件:行号>\"      源码位置反查关联资源\n  \
contextgate mcp            （MCP stdio server）\n\n\
示例:\n  \
contextgate scan examples/demo-project\n  \
contextgate find examples/demo-project \"UPDATE users SET wallet_balance = 100.5 WHERE id = 42\"\n  \
contextgate redis writers examples/demo-project \"user:info:{{userId}}\"\n  \
contextgate config undefined examples/demo-project"
    );
}

fn default_index_path(root: &Path) -> PathBuf {
    root.join(".contextgate").join("index.json")
}

/// 传 index.json 或 项目根都行，归一成 index.json 路径。
fn resolve_index_path(target: &Path) -> PathBuf {
    if target.is_file() {
        target.to_path_buf()
    } else {
        default_index_path(target)
    }
}

/// 执行扫描并保存，返回人读摘要。CLI 与 MCP 共用。
fn do_scan(root: &Path, out: &Path) -> Result<String, String> {
    if !root.is_dir() {
        return Err(format!("项目根不是目录: {}", root.display()));
    }
    let t0 = std::time::Instant::now();
    let index = scan::scan_project(root);
    store::save(&index, out).map_err(|e| format!("保存索引失败: {e}"))?;
    let redis_reads = index.redis_records.iter().filter(|r| r.operation == "READ").count();
    let cfg_defs = index.config_records.iter().filter(|r| r.operation == "DEFINITION").count();
    let cfg_refs = index.config_records.iter().filter(|r| r.operation != "DEFINITION").count();
    Ok(format!(
        "扫描完成: {} 条 SQL 记录 / {} 条 Redis 操作（{} 读）/ {} 配置定义 + {} 配置引用 / {} 条调用边 / {} 条路由 / {} 个实体 -> {}（{}ms）",
        index.records.len(),
        index.redis_records.len(),
        redis_reads,
        cfg_defs,
        cfg_refs,
        index.call_graph.len(),
        index.routes.len(),
        index.entities.len(),
        out.display(),
        t0.elapsed().as_millis()
    ))
}

/// 加载索引并反查，返回渲染文本。CLI 与 MCP 共用。
fn do_find(index_path: &Path, query: &str) -> Result<String, String> {
    let hits = find_hits(index_path, query)?;
    let index = store::load(index_path).map_err(|e| format!("加载索引失败: {e}"))?;
    Ok(matcher::render_hits(&index, query, &hits))
}

/// 加载索引并反查，返回机器可读 JSON 字符串（`find --json`）。
fn do_find_json(index_path: &Path, query: &str) -> Result<String, String> {
    let hits = find_hits(index_path, query)?;
    let index = store::load(index_path).map_err(|e| format!("加载索引失败: {e}"))?;
    serde_json::to_string_pretty(&matcher::hits_to_json(&index, query, &hits))
        .map_err(|e| format!("序列化失败: {e}"))
}

/// 共用：加载索引 + 打分。
fn find_hits(index_path: &Path, query: &str) -> Result<Vec<matcher::MatchHit>, String> {
    if !index_path.is_file() {
        return Err(format!(
            "索引不存在: {}（先对项目根运行 scan）",
            index_path.display()
        ));
    }
    let index = store::load(index_path).map_err(|e| format!("加载索引失败: {e}"))?;
    Ok(matcher::find_sql(&index, query, 8))
}

fn cmd_scan(args: &[String]) {
    if args.is_empty() {
        eprintln!("用法: contextgate scan <项目根> [-o index.json]");
        std::process::exit(1);
    }
    let root = PathBuf::from(&args[0]);
    let out = match args.iter().position(|a| a == "-o") {
        Some(i) if i + 1 < args.len() => PathBuf::from(&args[i + 1]),
        _ => default_index_path(&root),
    };
    match do_scan(&root, &out) {
        Ok(summary) => println!("{summary}"),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

fn cmd_find(args: &[String]) {
    // --json：机器可读输出（服务端/脚本解析）
    let json_mode = args.first().map(|s| s.as_str()) == Some("--json");
    let rest = if json_mode { &args[1..] } else { args };
    if rest.len() < 2 {
        eprintln!("用法: contextgate find [--json] <index.json 或 项目根> \"<SQL>\"");
        std::process::exit(1);
    }
    let index_path = resolve_index_path(Path::new(&rest[0]));
    let query = rest[1..].join(" ");
    let result = if json_mode {
        do_find_json(&index_path, &query)
    } else {
        do_find(&index_path, &query)
    };
    match result {
        Ok(text) => println!("{text}"),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

/// redis find|usages|writers|readers|deletes|consumers|lockers <项目根或 index.json> "<key>"
/// `--json` 可出现在任意位置，输出机器可读 JSON
fn cmd_redis(args: &[String]) {
    let json_mode = args.iter().any(|a| a == "--json");
    let rest: Vec<&String> = args.iter().filter(|a| *a != "--json").collect();
    if rest.len() < 2 {
        eprintln!("用法: contextgate redis [--json] <find|usages|writers|readers|deletes|consumers|lockers> <项目根或 index.json> \"<key>\"");
        std::process::exit(1);
    }
    let (sub, target, query) = (rest[0].as_str(), rest[1], rest[2..].iter().map(|s| s.to_string()).collect::<Vec<_>>().join(" "));
    let index_path = resolve_index_path(Path::new(target));
    match load_index(&index_path) {
        Ok(index) => {
            let text = if json_mode {
                query::render_redis_json(&index, sub, &query)
            } else {
                query::render_redis(&index, sub, &query)
            };
            println!("{text}");
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

/// config find|usages|undefined|unused <项目根或 index.json> [key]
/// `--json` 可出现在任意位置，输出机器可读 JSON
fn cmd_config(args: &[String]) {
    let json_mode = args.iter().any(|a| a == "--json");
    let rest: Vec<&String> = args.iter().filter(|a| *a != "--json").collect();
    if rest.len() < 2 {
        eprintln!("用法: contextgate config [--json] <find|usages|undefined|unused> <项目根或 index.json> [key]");
        std::process::exit(1);
    }
    let sub = rest[0].as_str();
    let target = rest[1];
    let query = rest.get(2..).map(|s| s.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(" ")).unwrap_or_default();
    let index_path = resolve_index_path(Path::new(target));
    match load_index(&index_path) {
        Ok(index) => {
            let text = if json_mode {
                query::render_config_json(&index, sub, &query)
            } else {
                query::render_config(&index, sub, &query)
            };
            println!("{text}");
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

/// usages <项目根或 index.json> "文件:行号" —— 源码位置反查关联资源
fn cmd_usages(args: &[String]) {
    if args.len() < 2 {
        eprintln!("用法: contextgate usages <项目根或 index.json> \"<文件:行号>\"");
        std::process::exit(1);
    }
    let index_path = resolve_index_path(Path::new(&args[0]));
    match load_index(&index_path) {
        Ok(index) => println!("{}", query::render_source_usages(&index, &args[1])),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

fn load_index(index_path: &Path) -> Result<model::Index, String> {
    if !index_path.is_file() {
        return Err(format!(
            "索引不存在: {}（先对项目根运行 scan）",
            index_path.display()
        ));
    }
    store::load(index_path).map_err(|e| format!("加载索引失败: {e}"))
}
