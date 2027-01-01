//! 通过 wmlUpdate 的 sidecar CLI 检查并安装新版本。
//!
//! 配置见仓库里的 `updates/updater.json`，安装到 `/usr/share/bowu/updater.json`
//! 或 `~/.config/bowu/updater.json`；也可以用 `WML_UPDATE_CONFIG` 指定。
//! `WML_UPDATE` 可指定 wml-update 可执行文件的位置。

use std::path::PathBuf;
use std::process::Command;

use qingqi::lang::tr;

fn config_path() -> Option<PathBuf> {
    let env = std::env::var_os("WML_UPDATE_CONFIG").or_else(|| std::env::var_os("BOWU_UPDATER_CONFIG"));
    if let Some(p) = env.filter(|p| !p.is_empty()) { return Some(PathBuf::from(p)); }
    let user = qingqi::config_dir().join("updater.json");
    if user.is_file() { return Some(user); }
    ["/usr/share/bowu/updater.json", "/etc/bowu/updater.json"].into_iter().map(PathBuf::from).find(|p| p.is_file())
}

/// One string field of one NDJSON line, for the fields wml-update writes.
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.split_once(&format!("\"{key}\":")).map(|x| x.1)?.trim_start();
    let rest = rest.strip_prefix('"')?;
    rest.find('"').map(|i| &rest[..i])
}

/// 检查并安装更新，成功时返回要展示给用户的说明。
pub fn apply() -> Result<String, String> {
    let cfg = config_path().ok_or_else(|| tr("Updater config updater.json not found", "找不到更新配置 updater.json").to_string())?;
    let bin = std::env::var_os("WML_UPDATE").unwrap_or_else(|| "wml-update".into());
    let out = Command::new(&bin)
        .arg("--config").arg(&cfg)
        .arg("--json").arg("update")
        .arg("--current-version").arg(crate::cli::VERSION)
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => tr("wml-update is not installed (https://github.com/yxxbc/wmlUpdate)", "未安装 wml-update，可从 https://github.com/yxxbc/wmlUpdate 获取").to_string(),
            _ => trf!("Couldn't run wml-update: {}", "无法运行 wml-update：{}", e),
        })?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let (mut result, mut error) = (None, None);
    for line in stdout.lines() {
        if !line.contains("\"type\"") { continue; }
        if line.contains("\"result\"") {
            result = Some(line);
        } else if line.contains("\"error\"") {
            error = Some(field(line, "message").unwrap_or("updater error").to_string());
        }
    }
    if let Some(e) = error { return Err(e); }
    let Some(line) = result else {
        let msg = stderr.trim();
        return Err(if msg.is_empty() { tr("wml-update gave no result", "wml-update 没有返回结果").to_string() } else { msg.to_string() });
    };
    let status = field(line, "status").unwrap_or("");
    let version = ["version", "new_version", "latest_version", "latest"].into_iter().find_map(|k| field(line, k)).unwrap_or("");
    Ok(match status {
        "up-to-date" | "up_to_date" | "no-update" | "no_update" | "none" | "current" => trf!("Already up to date ({})", "已是最新版本（{}）", crate::cli::VERSION),
        "updated" | "applied" | "installed" => trf!("Updated to {version}. Restart bowu to use it.", "已更新到 {version}，重启博物后生效。"),
        s if !version.is_empty() => trf!("Updater status: {s} ({version})", "更新程序状态：{s}（{version}）"),
        s => trf!("Updater status: {s}", "更新程序状态：{s}"),
    })
}
