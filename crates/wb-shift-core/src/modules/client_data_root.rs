//! WorkBuddy 客户端数据根的运行时覆盖：环境变量 → 检测缓存 → 默认家目录。
//!
//! # 为什么需要它
//!
//! 国内版客户端 5.13 起支持把数据根迁到自定义目录（2026-12-22 本机实测：迁移到
//! `D:\WorkBuddyData`，Electron 的 userData = `<数据根>\app`，登录态在
//! `<数据根>\auth\`，根下有 `workbuddy.db` 与 `.migrated` 迁移标记）。国际版同样
//! 可能迁移（2026-12-25 实证：`WorkBuddyAI-app.exe` 与国内版共用迁移后的数据根，
//! 缓存按档位分键）。而
//! [`WbVariant::data_root_at`] 只会算默认家目录 `~/.workbuddy`，「是否已迁移」的判定
//! 也只看默认位置——迁移过的机器上工具会把新凭据写进旧位置，客户端不再读它，
//! **切号静默失效**（Shift 提示切换成功，客户端账号不变，2026-12-22 用户实证）。
//!
//! # 覆盖优先级（[`resolve_for`]）
//!
//! 1. 环境变量 [`CN_DATA_ROOT_ENV`] / [`AI_DATA_ROOT_ENV`]：用户显式指认，最权威；
//! 2. 检测缓存 `<store_root>/client_data_root.json`：从**运行中客户端**的
//!    `--user-data-dir=<数据根>\app` 启动参数反推数据根（Windows：Toolhelp 快照 +
//!    读 PEB 命令行，毫秒级、不起子进程），成功后落盘跨进程复用——与
//!    `workbuddy_exe.json` / `client_path_probe.json` 同一模式；
//! 3. 都没有 → 默认家目录（[`WbVariant::data_root_at`]），与覆盖机制引入前逐字一致。
//!
//! # 检测时机（[`refresh_cache`]）
//!
//! 检测需要客户端**正在运行**才有输入，而切号流程会先关客户端再写凭据。挂在
//! `auth_file::read_auth_file`（切号前置闸 / 页头状态 / 保活都会经过）并在 60 秒内
//! 节流，保证「关进程之前」缓存已经落好；客户端没在跑时检测拿不到输入，**保留已有
//! 缓存**（数据根不会因为客户端退出而改变），也**绝不写负缓存**——这里判错的代价是
//! 把凭据写到客户端不读的位置，宁可回落默认值也不要猜。
//!
//! 单测与沙箱一律跳过检测：单测构建（`cfg(test)`）直接空转；沙箱（`WB_SHIFT_HOME`
//! 非空，含 `tauri dev` 的默认沙箱）不碰真实客户端进程——否则沙箱里的切号用例会
//! 检测到开发者机器上真实运行的数据根并把缓存写进沙箱，后续断言「落在注入目录下」
//! 的用例与真实数据全被带偏。想在沙箱里验证覆盖链路，用环境变量显式指认即可。

use std::path::{Path, PathBuf};
#[cfg(not(test))]
use std::sync::atomic::{AtomicI64, Ordering};

use serde_json::{json, Value};

use crate::modules::config::store_dir;
#[cfg(not(test))]
use crate::modules::config::{atomic_write, now_ms, HOME_ENV_VAR};
use crate::modules::variant::WbVariant;

/// 国内版数据根的环境变量（与 `WB_SHIFT_HOME` 同一命名风格）。
pub const CN_DATA_ROOT_ENV: &str = "WB_SHIFT_CN_DATA_ROOT";
/// 国际版数据根的环境变量。
pub const AI_DATA_ROOT_ENV: &str = "WB_SHIFT_AI_DATA_ROOT";

/// 缓存文件名（与 `workbuddy_exe.json`、`client_path_probe.json` 同级）。
const CACHE_FILE_NAME: &str = "client_data_root.json";

/// 探测节流窗口：60 秒。与 `client_path_probe` 的负缓存同数量级——窗口内的重复读取
/// （页头轮询、保活循环逐账号读取）不再做任何进程查询。
#[cfg(not(test))]
const REFRESH_THROTTLE_MS: i64 = 60_000;

/// 进程内节流时间戳，**按档位独立**：两档位的数据根缓存是两个键，国内版的探测
/// 不能把 60 秒窗口内的国际版探测一起挡掉（否则先读国内版再切国际版时，国际版
/// 拿不到自己的缓存，只能回落默认根）。跨进程不需要：两个宿主各自节流，重复
/// 探测的代价只是毫秒级快照。
#[cfg(not(test))]
static LAST_REFRESH_AT_MS: [AtomicI64; 2] = [AtomicI64::new(0), AtomicI64::new(0)];

/// 节流槽位下标（与 `WbVariant::ALL` 顺序一致；两处必须同源增减）。
#[cfg(not(test))]
fn throttle_slot(variant: WbVariant) -> usize {
    match variant {
        WbVariant::Cn => 0,
        WbVariant::Ai => 1,
    }
}

fn cache_file() -> PathBuf {
    store_dir().join(CACHE_FILE_NAME)
}

fn env_name(variant: WbVariant) -> &'static str {
    match variant {
        WbVariant::Cn => CN_DATA_ROOT_ENV,
        WbVariant::Ai => AI_DATA_ROOT_ENV,
    }
}

/// 缓存里的档位键名：与 `workbuddy_exe.json` 同形（`cn` / `ai`），便于排查时对照。
fn cache_key(variant: WbVariant) -> &'static str {
    variant.exe_cache_key()
}

/// 解析客户端数据根：环境变量 → 检测缓存 → 默认家目录（[`WbVariant::data_root_at`]）。
///
/// 调用方注入家目录（生产 = `config::home_dir()`，认 `WB_SHIFT_HOME`）；前两级覆盖
/// 都与环境无关，因此沙箱里只要没设 [`CN_DATA_ROOT_ENV`]、沙箱存储根下没有缓存文件，
/// 结果就与覆盖机制引入前逐字一致——既有单测的沙箱断言不受影响。
pub(crate) fn resolve_for(variant: WbVariant, home: &Path) -> PathBuf {
    if let Some(root) = env_override(variant) {
        return root;
    }
    if let Some(root) = cached_override(variant) {
        return root;
    }
    variant.data_root_at(home)
}

fn env_override(variant: WbVariant) -> Option<PathBuf> {
    let raw = std::env::var(env_name(variant)).ok()?;
    env_override_value(&raw)
}

/// 纯函数：环境变量值 → 路径（空白值无效）。
fn env_override_value(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

fn cached_override(variant: WbVariant) -> Option<PathBuf> {
    let text = std::fs::read_to_string(cache_file()).ok()?;
    parse_cache_json(&text, variant)
}

/// 纯函数：缓存 JSON → 某档位的数据根（损坏 / 缺键 / 空值一律 `None`）。
///
/// 这份文件是派生状态，手改坏了直接按「没有缓存」处理，下次探测成功会整体重写。
fn parse_cache_json(text: &str, variant: WbVariant) -> Option<PathBuf> {
    let root: Value = serde_json::from_str(text).ok()?;
    let path = root.get(cache_key(variant))?.get("path")?.as_str()?.trim();
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

/// 纯函数：把某档位的覆盖并入缓存内容（其余档位保持不变）。
fn upsert_cache_json(text: &str, variant: WbVariant, root: &Path, detected_at_ms: i64) -> String {
    let mut obj = serde_json::from_str::<Value>(text)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    if let Some(obj) = obj.as_object_mut() {
        obj.insert(
            cache_key(variant).to_string(),
            json!({
                "path": root.to_string_lossy(),
                "detectedAt": detected_at_ms,
            }),
        );
    }
    serde_json::to_string_pretty(&obj).unwrap_or_default()
}

/// 从运行中的客户端反推数据根并写入缓存（探测失败 = 保留旧缓存，见文件头）。
pub(crate) fn refresh_cache(variant: WbVariant) {
    #[cfg(test)]
    {
        // 单测构建一律空转：单元测试跑在装了客户端的开发机上，探测成功会写真实
        // 存储根的缓存，把 `data_root()` 的字面量断言与其它并行用例全部带偏。
        let _ = variant;
    }
    #[cfg(not(test))]
    refresh_cache_impl(variant);
}

#[cfg(not(test))]
fn refresh_cache_impl(variant: WbVariant) {
    // 沙箱（WB_SHIFT_HOME 非空：测试 / 一键启动的 D 盘沙箱 / tauri dev 默认沙箱）
    // 不碰真实客户端进程；沙箱里要验证覆盖链路用环境变量显式指认。
    if std::env::var_os(HOME_ENV_VAR).is_some_and(|value| !value.is_empty()) {
        return;
    }
    let now = now_ms();
    let slot = throttle_slot(variant);
    let last = LAST_REFRESH_AT_MS[slot].load(Ordering::Relaxed);
    if now.saturating_sub(last) < REFRESH_THROTTLE_MS {
        return;
    }
    // 抢到节流名额的线程去探测；没抢到的直接返回（探测是毫秒级，不值得排队）。
    if LAST_REFRESH_AT_MS[slot]
        .compare_exchange(last, now, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let Some(root) = detect_from_running(variant) else {
        return;
    };
    let file = cache_file();
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    if parse_cache_json(&text, variant) == Some(root.clone()) {
        return;
    }
    let _ = std::fs::create_dir_all(store_dir());
    let _ = atomic_write(&file, &upsert_cache_json(&text, variant, &root, now_ms()));
}

/// 枚举本档位运行中的客户端进程，从启动参数反推数据根。
///
/// 只做读操作（Toolhelp 快照 + 读 PEB 命令行），不起子进程；探测失败返回 `None`，
/// 调用方保留旧缓存。
#[cfg(all(target_os = "windows", not(test)))]
fn detect_from_running(variant: WbVariant) -> Option<PathBuf> {
    use crate::modules::process::{process_command_line, snapshot_rows_for_images};

    let images: Vec<String> = variant
        .windows_process_image_names()
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    for row in snapshot_rows_for_images(&images) {
        let Some(command_line) = process_command_line(row.pid) else {
            continue;
        };
        let Some(user_data_dir) = user_data_dir_from_cmdline(&command_line) else {
            continue;
        };
        for candidate in user_data_dir_candidates(&user_data_dir) {
            if is_plausible_client_root(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(all(not(target_os = "windows"), not(test)))]
fn detect_from_running(_variant: WbVariant) -> Option<PathBuf> {
    // 非 Windows 的命令行采集未实现（国内版迁移到自定义目录的场景目前只在 Windows
    // 实测过）；环境变量与缓存两级覆盖仍然可用。
    None
}

/// 纯函数：进程命令行 → `--user-data-dir=` 的值（多个同名 flag 取第一个能解析出值的）。
///
/// Electron 写法是 `--user-data-dir="D:\path with space\app"`（带空格的路径加引号），
/// 也兼容不加引号的形态（读到空白为止）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn user_data_dir_from_cmdline(command_line: &str) -> Option<String> {
    const FLAG: &str = "--user-data-dir=";
    let mut search_from = 0;
    while let Some(offset) = command_line[search_from..].find(FLAG) {
        let value_start = search_from + offset + FLAG.len();
        let rest = &command_line[value_start..];
        let value = if let Some(stripped) = rest.strip_prefix('"') {
            stripped.split('"').next().unwrap_or(stripped)
        } else {
            rest.split_whitespace().next().unwrap_or_default()
        };
        // 空值，或者「flag 后面直接跟了下一个参数」（`--user-data-dir= --lang=zh`）都
        // 不算有效值；继续找下一个同名 flag，全部落空才算没有。
        let value = value.trim();
        if !value.is_empty() && !value.starts_with("--") {
            return Some(value.to_string());
        }
        search_from = value_start;
        if search_from >= command_line.len() {
            break;
        }
    }
    None
}

/// 纯函数：user-data-dir → 数据根候选（观测布局父目录优先，其次它本身）。
///
/// 观测布局：userData = `<数据根>\app`。先试父目录，再试 user-data-dir 本身
/// （万一某版本没有 `app` 这层叶子）。顺序由调用方按存在性校验逐个消费。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn user_data_dir_candidates(user_data_dir: &str) -> Vec<PathBuf> {
    let trimmed = user_data_dir.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    // 尾部多余的分隔符会让 parent() 变成自身，先归一。
    let trimmed = trimmed.trim_end_matches(['\\', '/']);
    let dir = PathBuf::from(trimmed);
    let mut candidates = Vec::new();
    if let Some(parent) = dir.parent() {
        candidates.push(parent.to_path_buf());
    }
    candidates.push(dir);
    candidates
}

/// 候选目录是否长得像客户端数据根。
///
/// 两条证据任一即可：`auth/` 子目录存在（迁移后的登录态目录），或客户端数据库
/// `workbuddy.db` 存在（文件名与 `session/paths.rs` 的客户端 DB 口径同源）。
/// 这只是**存在性**校验——探测输入本身来自客户端进程的启动参数，误判概率极低；
/// 校验的目的是把「flag 指到了别的地方」（如插件自带的 userData）挡在缓存外。
#[cfg(all(target_os = "windows", not(test)))]
fn is_plausible_client_root(root: &Path) -> bool {
    root.join("auth").is_dir() || root.join("workbuddy.db").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- 环境变量 ----------

    #[test]
    fn env_override_rejects_blank_values() {
        assert!(env_override_value("").is_none());
        assert!(env_override_value("   ").is_none());
        assert_eq!(
            env_override_value(r" D:\WorkBuddyData "),
            Some(PathBuf::from(r"D:\WorkBuddyData"))
        );
    }

    // ---------- 命令行解析 ----------

    #[test]
    fn parses_quoted_user_data_dir_with_spaces() {
        let cmd = r#""D:\wb\WorkBuddy\versions\5.13.2\WorkBuddy-app.exe" --type=renderer --user-data-dir="D:\WorkBuddyData\app" --lang=zh-CN"#;
        assert_eq!(
            user_data_dir_from_cmdline(cmd).as_deref(),
            Some(r"D:\WorkBuddyData\app")
        );
    }

    #[test]
    fn parses_unquoted_user_data_dir() {
        let cmd = r"WorkBuddy-app.exe --user-data-dir=D:\WorkBuddyData\app --lang=zh-CN";
        assert_eq!(
            user_data_dir_from_cmdline(cmd).as_deref(),
            Some(r"D:\WorkBuddyData\app")
        );
    }

    #[test]
    fn missing_flag_yields_none() {
        assert_eq!(
            user_data_dir_from_cmdline(r"exe --type=renderer --lang=zh"),
            None
        );
        // 空值与「flag 后紧跟下一个参数」都按没有处理，不能把 `--lang=zh` 当成路径。
        assert_eq!(user_data_dir_from_cmdline("exe --user-data-dir="), None);
        assert_eq!(
            user_data_dir_from_cmdline("exe --user-data-dir=   --lang=zh"),
            None
        );
    }

    #[test]
    fn candidates_prefer_parent_then_self_and_trim_trailing_separator() {
        let udd = user_data_dir_from_cmdline(r#"--user-data-dir="D:\WorkBuddyData\app""#)
            .expect("flag parsed");
        let candidates = user_data_dir_candidates(&udd);
        assert_eq!(candidates[0], PathBuf::from(r"D:\WorkBuddyData"));
        assert_eq!(candidates[1], PathBuf::from(r"D:\WorkBuddyData\app"));

        let bare = user_data_dir_candidates(r"D:\WorkBuddyData\app\");
        assert_eq!(bare[0], PathBuf::from(r"D:\WorkBuddyData"));
        assert_eq!(user_data_dir_candidates(""), Vec::<PathBuf>::new());
    }

    // ---------- 缓存 ----------

    const CN: WbVariant = WbVariant::Cn;
    const AI: WbVariant = WbVariant::Ai;

    #[test]
    fn cache_round_trip_keeps_variants_isolated() {
        let empty = "";
        let one = upsert_cache_json(empty, CN, Path::new(r"D:\WorkBuddyData"), 1_000);
        assert_eq!(
            parse_cache_json(&one, CN),
            Some(PathBuf::from(r"D:\WorkBuddyData"))
        );
        assert_eq!(parse_cache_json(&one, AI), None, "另一档位不受影响");

        let two = upsert_cache_json(&one, AI, Path::new(r"D:\WorkBuddyDataAi"), 2_000);
        assert_eq!(
            parse_cache_json(&two, CN),
            Some(PathBuf::from(r"D:\WorkBuddyData")),
            "国内版不得被覆盖"
        );
        assert_eq!(
            parse_cache_json(&two, AI),
            Some(PathBuf::from(r"D:\WorkBuddyDataAi"))
        );
    }

    #[test]
    fn corrupt_or_missing_cache_reads_as_none() {
        assert_eq!(parse_cache_json("not-json", CN), None);
        assert_eq!(parse_cache_json(r#"{"cn":{}}"#, CN), None);
        assert_eq!(parse_cache_json(r#"{"cn":{"path":""}}"#, CN), None);
        assert_eq!(parse_cache_json(r#"{"cn":{"path":"  "}}"#, CN), None);
        assert_eq!(
            parse_cache_json(r#"{"cn":{"path":"D:\\x"}}"#, CN),
            Some(PathBuf::from(r"D:\x"))
        );
    }

    /// 重写同一档位时整格替换（path + detectedAt 一起更新），不残留旧字段。
    #[test]
    fn upsert_replaces_entry_for_same_variant() {
        let first = upsert_cache_json("", CN, Path::new(r"D:\old"), 1);
        let second = upsert_cache_json(&first, CN, Path::new(r"D:\new"), 2);
        let root: Value = serde_json::from_str(&second).unwrap();
        assert_eq!(root["cn"]["path"], r"D:\new");
        assert_eq!(root["cn"]["detectedAt"], 2);
    }
}
