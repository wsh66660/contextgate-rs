//! 数据模型：索引中每一条记录的结构定义。
//!
//! 核心思想：扫描阶段把源码中所有可能产生 SQL 的「发射点」提炼为
//! `SqlRecord`（SQL 模板 + 表/列特征 + 源码位置），查询阶段把一条
//! 实际执行的 SQL 提炼为同样的特征，两边做打分匹配。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 一条 SQL 发射点记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlRecord {
    /// 唯一 id：`Class#method` 或 XML `namespace.id`
    pub id: String,
    /// SQL 来源类别：annotation / xml / jdbc-template / mp-wrapper / mp-builtin
    pub kind: String,
    /// 提取出的 SQL 模板（MyBatis 动态标签已拍平为内部文本；未知值折为 `?`）
    pub sql: String,
    /// 归一化骨架 token 序列（字面量折叠为 ?，空白归一）。
    /// 索引文件中不落盘——可由 sql 即时派生（占索引体积一半以上），
    /// load 时由 store::hydrate 统一填充；旧版索引带此字段也能正常读取。
    #[serde(default, skip_serializing)]
    pub skeleton: Vec<String>,
    /// 涉及的表（小写）
    pub tables: Vec<String>,
    /// 触碰的列（小写）
    pub columns: Vec<String>,
    /// 源码文件（相对项目根）
    pub file: String,
    /// 起始行号（1-based）
    pub line: u32,
    /// 尾行号（1-based：XML 为闭合标签所在行，注解为注解结束行，调用点为语句分号所在行）。
    /// 旧索引缺省时由 store::hydrate 补为等于 line
    #[serde(default)]
    pub end_line: u32,
    /// 所属类/接口的简单名
    pub owner: String,
    /// 方法名（XML 语句为 id 属性）
    pub method: String,
    /// MyBatis-Plus 内置方法合成的保守记录（SELECT * 等），匹配时降权
    pub mp_builtin: bool,
    /// 动态 SQL（含 <if>/<foreach> 或 Wrapper 链）标记：骨架只是形状近似
    pub dynamic: bool,
}

/// 调用图边：caller -> callee（`Class#method` 形式）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallEdge {
    pub caller: String,
    pub callee: String,
}

/// HTTP 路由入口。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Route {
    pub method: String,
    pub path: String,
    pub controller: String,
    pub handler: String,
}

/// 实体 -> 表 映射。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntityTable {
    pub entity: String,
    pub table: String,
    pub file: String,
}

/// 一条 Redis Key 操作记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedisRecord {
    /// 唯一 id：`Class#method#序号`
    pub id: String,
    /// key 模板：user:info:{userId}
    pub key: String,
    /// Hash Field 模板（仅 hash 类操作有值，与 Key 分开索引）
    #[serde(default)]
    pub field: Option<String>,
    /// 原始表达式（如 `"user:info:" + userId`）
    pub expression: String,
    /// value / hash / list / set / zset / lock 等
    pub data_type: String,
    /// READ / WRITE / DELETE / EXISTS / EXPIRE / INCREMENT / UNKNOWN
    pub operation: String,
    pub file: String,
    /// 调用所在行（1-based）
    pub line: u32,
    /// 尾行（语句分号所在行）
    #[serde(default)]
    pub end_line: u32,
    /// 所属类简单名
    pub owner: String,
    /// 方法名
    pub method: String,
    /// exact / inferred / dynamic
    pub confidence: String,
    /// 是否通过其他方法/封装间接调用
    pub indirect: bool,
}

/// 一条配置 Key 记录（定义或引用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigRecord {
    /// 唯一 id
    pub id: String,
    /// 配置 key：app.redis.host
    pub key: String,
    /// DEFINITION / READ / WRITE / CONDITION
    pub operation: String,
    /// String / Integer / Boolean ...
    pub property_type: Option<String>,
    pub file: String,
    pub line: u32,
    #[serde(default)]
    pub end_line: u32,
    /// 所属类/配置文件名
    pub owner: String,
    /// 方法名（配置文件定义时为空串）
    pub method: String,
    /// annotation / environment / binder / conditional / yaml / properties
    pub source: String,
    /// exact / inferred / dynamic
    pub confidence: String,
}

/// 逆向索引条目：某个 `Class#method` 的直接调用者 + 可达路由。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReverseEntry {
    pub direct_callers: Vec<String>,
    pub routes: Vec<Route>,
}

/// 方法定位：调用者/被调者的完整定位信息（find 展示与跳转用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MethodLoc {
    /// 完整包名（如 com.creditcard.notice.domain.compose.service）
    pub package: String,
    /// 源码文件（相对项目根）
    pub file: String,
    /// 方法声明起始行（1-based）
    pub line: u32,
}

/// 整张索引地图。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Index {
    /// 索引结构版本（1 = 仅 SQL；2 = 含 redis_records/config_records）。
    /// 加载时供版本检查与后续迁移使用，旧索引缺省视为 1
    #[serde(default)]
    pub schema_version: u32,
    pub project: String,
    pub generated_at: String,
    pub records: Vec<SqlRecord>,
    /// Redis Key 操作记录（升级后新增，旧索引缺省为空）
    #[serde(default)]
    pub redis_records: Vec<RedisRecord>,
    /// 配置 Key 记录（升级后新增，旧索引缺省为空）
    #[serde(default)]
    pub config_records: Vec<ConfigRecord>,
    pub call_graph: Vec<CallEdge>,
    pub routes: Vec<Route>,
    pub entities: Vec<EntityTable>,
    /// mapper/调用者 逆向索引（scan 时预计算）
    #[serde(default)]
    pub reverse: BTreeMap<String, ReverseEntry>,
    /// SQL 文本去重池：相同模板只存一份原文，重复记录以 `@p{n}` 占位，
    /// load 时由 store::hydrate 还原（大项目/多环境重复 XML 时显著省体积）
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sql_pool: BTreeMap<String, String>,
    /// 方法定位表：`Class#method` -> 包名/文件/行号。调用图与逆向索引只存
    /// `Class#method`，渲染 find 结果时查此表拼出完整限定定位
    /// （如 com.xx.TemplateService.getDecoratedMessage(TemplateService.java:50)）
    #[serde(default)]
    pub method_index: BTreeMap<String, MethodLoc>,
}

impl Index {
    pub fn new(project: &str, generated_at: String) -> Self {
        Index {
            schema_version: 2,
            project: project.to_string(),
            generated_at,
            records: Vec::new(),
            redis_records: Vec::new(),
            config_records: Vec::new(),
            call_graph: Vec::new(),
            routes: Vec::new(),
            entities: Vec::new(),
            reverse: BTreeMap::new(),
            sql_pool: BTreeMap::new(),
            method_index: BTreeMap::new(),
        }
    }
}
