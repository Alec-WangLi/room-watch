//! F7-B2：应用内更新（GitHub Releases）。
//!
//! - `check_update_blocking`：GET `releases/latest`，比较版本、挑选 `-setup.exe` 资产；
//! - 下载：后台线程流式写 `<root>/var/updates/<asset>.part`，完成 rename，进度存
//!   `Mutex<UpdateProgress>`（挂在 `AppState.update_progress` 上），由前端 `get_update_progress` 轮询；
//! - 安装：要求 status==ready 且文件存在 → 写 marker `<root>/var/state/update_relaunch`（内容当前版本，
//!   供 NSIS 装完拉起 rw-app）→ `setup.exe /S` 静默安装（不继承句柄）。
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::AppState;

pub const REPO: &str = "Alec-WangLi/room-watch";
pub const LATEST_API_URL: &str = "https://api.github.com/repos/Alec-WangLi/room-watch/releases/latest";
/// 匿名 GitHub API 限流（60 次/小时/IP）时的备用源：公开 Atom feed（不限流）。
pub const RELEASES_ATOM_URL: &str = "https://github.com/Alec-WangLi/room-watch/releases.atom";
pub const RELEASE_DOWNLOAD_PREFIX: &str = "https://github.com/Alec-WangLi/room-watch/releases/download/";
pub const NOTES_MAX_CHARS: usize = 4000;
const CHUNK_SIZE: usize = 64 * 1024;

pub type SharedProgress = Arc<Mutex<UpdateProgress>>;

pub fn new_progress() -> SharedProgress {
    Arc::new(Mutex::new(UpdateProgress::default()))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    pub release_name: String,
    pub notes: String,
    pub published_at: String,
    pub html_url: String,
    pub asset_name: String,
    pub asset_size: u64,
    pub asset_url: String,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateProgress {
    /// idle | downloading | ready | error
    pub status: String,
    pub version: String,
    pub downloaded: u64,
    pub total: u64,
    pub percent: f64,
    pub path: String,
    pub error: Option<String>,
}

impl Default for UpdateProgress {
    fn default() -> Self {
        Self {
            status: "idle".into(),
            version: String::new(),
            downloaded: 0,
            total: 0,
            percent: 0.0,
            path: String::new(),
            error: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetPick {
    pub name: String,
    pub url: String,
    pub size: u64,
}

// ---------------------------------------------------------------- pure helpers

/// 解析 `x.y.z` 版本（去前导 v/V，忽略 `-beta` 之类后缀）。
pub fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let t = raw.trim();
    let t = t.strip_prefix('v').or_else(|| t.strip_prefix('V')).unwrap_or(t);
    let mut parts: Vec<u64> = Vec::new();
    let mut cur = String::new();
    for ch in t.chars() {
        if ch.is_ascii_digit() {
            cur.push(ch);
        } else if ch == '.' && !cur.is_empty() {
            parts.push(cur.parse::<u64>().ok()?);
            cur.clear();
            if parts.len() == 3 {
                break;
            }
        } else {
            break;
        }
    }
    if parts.len() < 3 {
        if !cur.is_empty() && parts.len() == 2 {
            parts.push(cur.parse::<u64>().ok()?);
        }
        if parts.len() < 3 {
            return None;
        }
    }
    Some((parts[0], parts[1], parts[2]))
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// 从 GitHub release assets 里只挑精确版本安装包 `room-watch-<ver>-setup.exe`；找不到返回 None，绝不退选其它版本。
pub fn pick_setup_asset(assets: &[serde_json::Value], version: &str) -> Option<AssetPick> {
    let v = version.trim().trim_start_matches(['v', 'V']);
    let exact = format!("room-watch-{v}-setup.exe");
    for a in assets {
        let name = a.get("name").and_then(|x| x.as_str()).unwrap_or("");
        if name != exact {
            continue;
        }
        let url = a.get("browser_download_url").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let size = a.get("size").and_then(|x| x.as_u64()).unwrap_or(0);
        if url.is_empty() {
            continue;
        }
        return Some(AssetPick { name: name.to_string(), url, size });
    }
    None
}

/// GitHub API 请求头（User-Agent 必填）。
pub fn api_headers(current_version: &str) -> Vec<(&'static str, String)> {
    vec![
        ("User-Agent", format!("room-watch/{current_version}")),
        ("Accept", "application/vnd.github+json".into()),
    ]
}

/// 下载请求校验：URL 必须指向本仓库 release 资产，文件名必须是 `*-setup.exe` 且无路径分隔符。
pub fn validate_download_request(asset_url: &str, asset_name: &str) -> Result<(), String> {
    let url = asset_url.trim();
    if !url.starts_with(RELEASE_DOWNLOAD_PREFIX) {
        return Err("下载地址不合法（只允许本仓库 GitHub Releases 资产）".into());
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("下载地址不合法（含空白或控制字符）".into());
    }
    if url[RELEASE_DOWNLOAD_PREFIX.len()..].contains("..") {
        return Err("下载地址不合法（含 ..）".into());
    }
    let name = asset_name.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err("安装包文件名不合法".into());
    }
    if !name.ends_with("-setup.exe") {
        return Err("安装包文件名不合法（需以 -setup.exe 结尾）".into());
    }
    Ok(())
}

/// 更新包落盘路径：`<root>/var/updates/<asset_name>`。
pub fn update_file_path(root: &Path, asset_name: &str) -> PathBuf {
    root.join("var").join("updates").join(asset_name)
}

/// installer 装完后的拉起标记：`<root>/var/state/update_relaunch`。
pub fn relaunch_marker_path(root: &Path) -> PathBuf {
    root.join("var").join("state").join("update_relaunch")
}

pub fn write_relaunch_marker(root: &Path, current_version: &str) -> Result<(), String> {
    let path = relaunch_marker_path(root);
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).map_err(|e| format!("创建 {} 失败：{e}", p.display()))?;
    }
    fs::write(&path, format!("{}\n", current_version.trim())).map_err(|e| format!("写入 {} 失败：{e}", path.display()))
}

fn percent_of(downloaded: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        ((downloaded as f64 / total as f64) * 100.0).clamp(0.0, 100.0)
    }
}

// ---------------------------------------------------------------- progress state machine

/// 开始下载：置 downloading；已在下载中 → `Err("正在下载中")`。
pub fn begin_download(progress: &SharedProgress, version: &str, total: u64) -> Result<(), String> {
    let mut p = progress.lock().map_err(|_| "进度状态锁损坏".to_string())?;
    if p.status == "downloading" {
        return Err("正在下载中".into());
    }
    *p = UpdateProgress {
        status: "downloading".into(),
        version: version.to_string(),
        downloaded: 0,
        total,
        percent: 0.0,
        path: String::new(),
        error: None,
    };
    Ok(())
}

pub fn fail_download(progress: &SharedProgress, err: &str) {
    if let Ok(mut p) = progress.lock() {
        p.status = "error".into();
        p.error = Some(err.to_string());
    }
}

/// 把 reader 按 64KB 块写入 `.part` 文件并更新进度；返回总字节数。
pub fn copy_to_part<R: Read>(
    mut reader: R,
    part: &Path,
    progress: &SharedProgress,
    mut on_progress: impl FnMut(&UpdateProgress),
) -> Result<u64, String> {
    if let Some(parent) = part.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建目录 {} 失败：{e}", parent.display()))?;
    }
    let mut file = fs::File::create(part).map_err(|e| format!("创建临时文件失败：{e}"))?;
    let mut buf = vec![0u8; CHUNK_SIZE];
    let mut downloaded: u64 = 0;
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("下载读取失败：{e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| format!("写入安装包失败：{e}"))?;
        downloaded += n as u64;
        let snapshot = {
            let mut p = progress.lock().map_err(|_| "进度状态锁损坏".to_string())?;
            p.downloaded = downloaded;
            if p.total == 0 {
                p.total = downloaded;
            }
            p.percent = percent_of(downloaded, p.total);
            p.clone()
        };
        on_progress(&snapshot);
    }
    file.flush().map_err(|e| format!("写入安装包失败：{e}"))?;
    Ok(downloaded)
}

/// `.part` → 最终文件，状态置 ready。
pub fn finalize_download(part: &Path, final_path: &Path, progress: &SharedProgress) -> Result<(), String> {
    if final_path.exists() {
        let _ = fs::remove_file(final_path);
    }
    fs::rename(part, final_path).map_err(|e| format!("重命名安装包失败：{e}"))?;
    let mut p = progress.lock().map_err(|_| "进度状态锁损坏".to_string())?;
    p.status = "ready".into();
    p.path = final_path.to_string_lossy().to_string();
    p.error = None;
    p.percent = 100.0;
    Ok(())
}

// ---------------------------------------------------------------- HTTP

fn tls_config() -> ureq::tls::TlsConfig {
    ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).build()
}

fn agent(global_timeout: Option<Duration>, connect_timeout: Option<Duration>) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(global_timeout)
        .timeout_connect(connect_timeout)
        .http_status_as_error(false)
        .tls_config(tls_config())
        .build()
        .into()
}

fn guard<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(_) => Err("更新客户端内部错误（已拦截异常）".to_string()),
    }
}

/// 纯解析：GitHub `releases/latest` JSON → `UpdateInfo`（要求有 `tag_name`）。
pub fn parse_release_json(v: &serde_json::Value, current_version: &str) -> Result<UpdateInfo, String> {
    let obj = v.as_object().ok_or_else(|| "发布信息格式错误（非 JSON 对象）".to_string())?;
    let tag = obj.get("tag_name").and_then(|x| x.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty());
    let tag = tag.ok_or_else(|| "发布信息缺少 tag_name".to_string())?;
    let latest_version = tag.trim_start_matches(['v', 'V']).to_string();
    let assets = obj.get("assets").and_then(|a| a.as_array()).cloned().unwrap_or_default();
    let has_update = is_newer(&latest_version, current_version);
    let pick = pick_setup_asset(&assets, &latest_version);
    let (asset_name, asset_size, asset_url, sha256) = match (has_update, pick) {
        (true, None) => {
            return Err(format!(
                "Release 缺少精确版本安装包 room-watch-{latest_version}-setup.exe，已拒绝更新（不再退选其它版本安装包）"
            ));
        }
        (_, Some(p)) => {
            let asset_val = assets
                .iter()
                .find(|a| a.get("name").and_then(|x| x.as_str()) == Some(p.name.as_str()));
            let sha256 = asset_val.and_then(extract_sha256_digest);
            (p.name, p.size, p.url, sha256)
        }
        (false, None) => (String::new(), 0, String::new(), None),
    };
    let notes = crate::truncate_chars(
        obj.get("body").and_then(|x| x.as_str()).unwrap_or("").trim(),
        NOTES_MAX_CHARS,
    );
    Ok(UpdateInfo {
        current_version: current_version.trim().to_string(),
        latest_version: latest_version.clone(),
        has_update,
        release_name: obj
            .get("name")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("room-watch {latest_version}")),
        notes,
        published_at: obj.get("published_at").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        html_url: obj.get("html_url").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        asset_name,
        asset_size,
        asset_url,
        sha256,
    })
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

fn strip_html_to_text(html: &str) -> String {
    // 先把实体反转义（&lt;h2&gt; -> <h2>），再把常见块级标签换成换行，去掉所有标签，最后再反转义一次正文实体。
    let decoded_once = xml_unescape(html);
    let lower = decoded_once.to_ascii_lowercase();
    let mut with_breaks = String::with_capacity(decoded_once.len());
    let mut i = 0usize;
    while i < decoded_once.len() {
        if lower[i..].starts_with("<br") || lower[i..].starts_with("</p") || lower[i..].starts_with("</li") || lower[i..].starts_with("</h") || lower[i..].starts_with("<tr") {
            if let Some(end) = decoded_once[i..].find('>') {
                with_breaks.push('\n');
                i += end + 1;
                continue;
            }
        }
        let ch = decoded_once[i..].chars().next().unwrap();
        with_breaks.push(ch);
        i += ch.len_utf8();
    }
    let mut out = String::with_capacity(with_breaks.len());
    let mut in_tag = false;
    for ch in with_breaks.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    let decoded = xml_unescape(&out);
    // 压缩多余空行并逐行 trim。
    let mut lines: Vec<String> = Vec::new();
    for line in decoded.lines() {
        let t = line.trim();
        if t.is_empty() {
            if lines.last().map(|l| !l.is_empty()).unwrap_or(false) {
                lines.push(String::new());
            }
        } else {
            lines.push(t.to_string());
        }
    }
    while lines.last().map(|l| l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    lines.join("\n")
}

fn extract_between<'a>(s: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = s.find(open)? + open.len();
    let end = s[start..].find(close)? + start;
    Some(&s[start..end])
}

/// 纯解析：GitHub Releases Atom feed → `UpdateInfo`（API 限流时的备用源）。
/// 跳过 tag 含 `-` 的预发布版本；资产名/下载地址按本仓库命名约定构造。
pub fn parse_atom_feed(xml: &str, current_version: &str) -> Result<UpdateInfo, String> {
    let mut rest = xml;
    while let Some(e0) = rest.find("<entry") {
        let after = &rest[e0..];
        let entry_end = match after.find("</entry>") {
            Some(i) => i + "</entry>".len(),
            None => break,
        };
        let entry = &after[..entry_end];
        rest = &after[entry_end..];

        let id_raw = extract_between(entry, "<id>", "</id>").unwrap_or("").trim();
        let tag_from_id = id_raw.rsplit('/').next().unwrap_or("").trim();
        let link_href = entry
            .find("<link")
            .and_then(|i| extract_between(&entry[i..], "href=\"", "\""))
            .unwrap_or("")
            .trim()
            .to_string();
        let tag_from_link = link_href.rsplit("/tag/").next().filter(|_| link_href.contains("/tag/")).unwrap_or("");
        let tag = if tag_from_id.starts_with(['v', 'V']) || tag_from_id.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
            tag_from_id.to_string()
        } else {
            tag_from_link.to_string()
        };
        let tag = tag.trim().trim_start_matches(['v', 'V']);
        if tag.is_empty() || tag.contains('-') || parse_version(tag).is_none() {
            continue; // 预发布/非法条目跳过
        }
        let latest_version = tag.to_string();
        let title_raw = extract_between(entry, "<title>", "</title>").unwrap_or("").trim();
        let title = xml_unescape(title_raw);
        let updated = extract_between(entry, "<updated>", "</updated>").unwrap_or("").trim().to_string();
        let content_html = extract_between(entry, "<content", "</content>")
            .and_then(|s| s.find('>').map(|i| &s[i + 1..]))
            .unwrap_or("");
        let notes = crate::truncate_chars(strip_html_to_text(content_html).trim(), NOTES_MAX_CHARS);
        let asset_name = format!("room-watch-{latest_version}-setup.exe");
        let asset_url = format!("{RELEASE_DOWNLOAD_PREFIX}v{latest_version}/{asset_name}");
        let html_url = if link_href.starts_with("https://github.com/") {
            link_href
        } else {
            format!("https://github.com/Alec-WangLi/room-watch/releases/tag/v{latest_version}")
        };
        return Ok(UpdateInfo {
            current_version: current_version.trim().to_string(),
            has_update: is_newer(&latest_version, current_version),
            release_name: if title.is_empty() { format!("room-watch {latest_version}") } else { title },
            notes,
            published_at: updated,
            html_url,
            asset_name,
            asset_size: 0,
            asset_url,
            latest_version,
            sha256: None,
        });
    }
    Err("发布源未包含可用版本".into())
}

fn check_update_atom_blocking(current_version: &str) -> Result<UpdateInfo, String> {
    let ag = agent(Some(Duration::from_secs(20)), Some(Duration::from_secs(10)));
    let mut req = ag.get(RELEASES_ATOM_URL).header("Accept", "application/atom+xml");
    req = req.header("User-Agent", format!("room-watch/{current_version}"));
    let mut resp = req.call().map_err(|e| format!("备用源网络错误：{e}"))?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string().map_err(|e| format!("备用源读取失败：{e}"))?;
    if status != 200 {
        return Err(format!("备用源 HTTP {status}"));
    }
    parse_atom_feed(&body, current_version)
}

/// 同步检查最新版本（connect / global 超时 ≤20s）；API 失败（限流/网络）时回退 releases.atom。
pub fn check_update_blocking(current_version: &str) -> Result<UpdateInfo, String> {
    guard(|| {
        let api_result = (|| -> Result<UpdateInfo, String> {
            let ag = agent(Some(Duration::from_secs(20)), Some(Duration::from_secs(10)));
            let mut req = ag.get(LATEST_API_URL);
            for (k, v) in api_headers(current_version) {
                req = req.header(k, v);
            }
            let mut resp = req.call().map_err(|e| format!("检查更新失败（网络错误）：{e}"))?;
            let status = resp.status().as_u16();
            let body = resp
                .body_mut()
                .read_to_string()
                .map_err(|e| format!("检查更新失败（读取响应失败）：{e}"))?;
            match status {
                200 => {
                    let v: serde_json::Value =
                        serde_json::from_str(&body).map_err(|e| format!("发布信息解析失败：{e}"))?;
                    parse_release_json(&v, current_version)
                }
                404 => Err("未找到发布版本".into()),
                403 | 429 => Err(format!(
                    "GitHub API 限流或网络受限（HTTP {status}），请稍后再试"
                )),
                s if (200..300).contains(&s) => {
                    let v: serde_json::Value =
                        serde_json::from_str(&body).map_err(|e| format!("发布信息解析失败：{e}"))?;
                    parse_release_json(&v, current_version)
                }
                s => Err(format!("检查更新失败（HTTP {s}）")),
            }
        })();
        match api_result {
            Ok(info) => Ok(info),
            Err(api_err) => match check_update_atom_blocking(current_version) {
                Ok(info) => Ok(info),
                Err(atom_err) => Err(format!("{api_err}；备用源也失败：{atom_err}")),
            },
        }
    })
}

/// 下载线程主体（兼容旧签名包装）：未提供 expected_sha256 时下载完成后拉取 `<asset_url>.sha256` 校验。
pub fn run_download_blocking(
    progress: &SharedProgress,
    root: &Path,
    asset_url: &str,
    asset_name: &str,
    version: &str,
    on_progress: impl Fn(&UpdateProgress),
) -> Result<(), String> {
    run_download_blocking_with_sha256(progress, root, asset_url, asset_name, version, None, on_progress)
}

/// 拉取 `<asset_url>.sha256`（短超时 agent；严格限制官方 Release 前缀与 4096 字节读取上限）。
fn fetch_expected_sha256_sidecar(asset_url: &str, asset_name: &str) -> Result<String, String> {
    let sha_url = format!("{}.sha256", asset_url.trim());
    if !sha_url.starts_with(RELEASE_DOWNLOAD_PREFIX)
        || sha_url.chars().any(|c| c.is_control() || c.is_whitespace())
        || sha_url[RELEASE_DOWNLOAD_PREFIX.len()..].contains("..")
    {
        return Err("SHA-256 校验文件地址不合法（只允许本仓库 GitHub Releases 下载前缀）".into());
    }
    let ag = agent(Some(Duration::from_secs(30)), Some(Duration::from_secs(10)));
    let mut resp = ag.get(&sha_url).call().map_err(|e| format!("获取 SHA-256 校验文件失败（网络错误）：{e}"))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!(
            "获取 SHA-256 校验文件失败（HTTP {status}）：Release 需包含 {asset_name}.sha256 资产，已拒绝安装未验哈希安装包"
        ));
    }
    let mut buf: Vec<u8> = Vec::new();
    {
        let reader = resp.body_mut().as_reader();
        let mut limited = reader.take(4096);
        limited.read_to_end(&mut buf).map_err(|e| format!("读取 SHA-256 校验文件失败：{e}"))?;
    }
    let text = String::from_utf8(buf).map_err(|_| "SHA-256 校验文件不是有效 UTF-8".to_string())?;
    parse_sha256_text(&text, asset_name).map_err(|e| format!("解析 SHA-256 校验文件失败：{e}"))
}

/// 带 SHA-256 校验的下载线程主体：写 `.part` 并核对 Content-Length 后强制验哈希，通过才 rename 并置 ready。
pub fn run_download_blocking_with_sha256(
    progress: &SharedProgress,
    root: &Path,
    asset_url: &str,
    asset_name: &str,
    version: &str,
    expected_sha256: Option<&str>,
    on_progress: impl Fn(&UpdateProgress),
) -> Result<(), String> {
    validate_download_request(asset_url, asset_name)?;
    let expected_pre = match expected_sha256 {
        Some(raw) => Some(normalize_expected_sha256(raw)?),
        None => None,
    };
    let name = asset_name.trim();
    let final_path = update_file_path(root, name);
    let part = final_path.with_extension("exe.part");
    begin_download(progress, version, 0)?;
    let result = guard(|| {
        let ag = agent(Some(Duration::from_secs(40 * 60)), Some(Duration::from_secs(20)));
        let resp = ag.get(asset_url).call().map_err(|e| format!("下载失败（网络错误）：{e}"))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(format!("下载失败（HTTP {status}）"));
        }
        let declared = resp.body().content_length().unwrap_or(0);
        {
            let mut p = progress.lock().map_err(|_| "进度状态锁损坏".to_string())?;
            p.total = declared;
        }
        let mut resp = resp;
        let n = copy_to_part(resp.body_mut().as_reader(), &part, progress, &on_progress)?;
        if declared > 0 && n != declared {
            return Err(format!("下载不完整（{n}/{declared} 字节）"));
        }
        let hex = match &expected_pre {
            Some(h) => h.clone(),
            None => fetch_expected_sha256_sidecar(asset_url, name)?,
        };
        verify_part_before_finalize(&part, &final_path, &hex, progress)?;
        Ok(())
    });
    if let Err(e) = &result {
        let _ = fs::remove_file(&part);
        fail_download(progress, e);
        if let Ok(p) = progress.lock() {
            on_progress(&p);
        }
    } else if let Ok(p) = progress.lock() {
        on_progress(&p);
    }
    result
}

/// 安装前置校验（含便携禁装）+ 写 marker + 启动安装器（不等待退出；进程退出与重启由 NSIS 控制）。
pub fn install_update_impl(state: &AppState) -> Result<(), String> {
    let (status, path) = {
        let p = state.update_progress.lock().map_err(|_| "进度状态锁损坏".to_string())?;
        (p.status.clone(), p.path.clone())
    };
    if status != "ready" {
        return Err("安装包尚未下载完成".into());
    }
    if path.trim().is_empty() {
        return Err("安装包路径为空".into());
    }
    let exe = PathBuf::from(&path);
    if !exe.is_file() {
        return Err(format!("安装包文件不存在：{}", exe.display()));
    }
    if !is_installed_layout(&state.tool_dir) {
        return Err("当前为绿色便携版（缺少 installed.flag），不支持一键安装器更新；请下载新版 zip 手动解压覆盖".into());
    }
    let nsis_args = build_nsis_update_args(&state.root)?;
    write_relaunch_marker(&state.root, &state.version)?;
    let mut cmd = Command::new(&exe);
    for a in nsis_args {
        cmd.arg(a);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.inherit_handles(false);
    }
    cmd.spawn().map_err(|e| format!("启动安装器失败：{e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    #[test]
    fn parse_version_handles_v_prefix_and_suffixes() {
        assert_eq!(parse_version("v0.2.10"), Some((0, 2, 10)));
        assert_eq!(parse_version("0.2.9"), Some((0, 2, 9)));
        assert_eq!(parse_version("V1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("0.2.3-beta.1"), Some((0, 2, 3)));
        assert_eq!(parse_version("  0.2.3  "), Some((0, 2, 3)));
        assert_eq!(parse_version("1.2"), None);
        assert_eq!(parse_version("x.y.z"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn is_newer_compares_semver_tuples() {
        assert!(is_newer("v0.2.10", "0.2.9"));
        assert!(is_newer("0.3.0", "0.2.99"));
        assert!(!is_newer("0.2.3", "v0.2.3"));
        assert!(!is_newer("0.2.2", "0.2.3"));
        assert!(!is_newer("garbage", "0.2.3"));
        assert!(!is_newer("0.2.4", "garbage"));
    }

    fn asset(name: &str, url: &str, size: u64) -> serde_json::Value {
        serde_json::json!({"name": name, "browser_download_url": url, "size": size})
    }

    #[test]
    fn pick_setup_asset_only_matches_exact_version() {
        let assets = vec![
            asset("room-watch-0.2.5-setup.exe", "https://example.com/a.exe", 10),
            asset("room-watch-0.2.4-setup.exe", "https://example.com/b.exe", 20),
            asset("notes.txt", "https://example.com/n.txt", 1),
        ];
        let exact = pick_setup_asset(&assets, "0.2.4").expect("exact");
        assert_eq!(exact.name, "room-watch-0.2.4-setup.exe");
        assert_eq!(exact.url, "https://example.com/b.exe");
        assert_eq!(exact.size, 20);
        assert!(pick_setup_asset(&assets, "v0.2.4").is_some());
        assert!(pick_setup_asset(&assets, "0.9.9").is_none());
        assert!(pick_setup_asset(&[asset("notes.txt", "https://example.com/n", 1)], "0.2.4").is_none());
        assert!(pick_setup_asset(&[], "0.2.4").is_none());
    }

    #[test]
    fn api_headers_include_ua_and_accept() {
        let h = api_headers("0.2.3");
        assert!(h.iter().any(|(k, v)| *k == "User-Agent" && v == "room-watch/0.2.3"), "{h:?}");
        assert!(h.iter().any(|(k, v)| *k == "Accept" && v == "application/vnd.github+json"), "{h:?}");
    }

    #[test]
    fn validate_download_request_enforces_prefix_and_name() {
        let ok_url = "https://github.com/Alec-WangLi/room-watch/releases/download/v0.2.4/room-watch-0.2.4-setup.exe";
        assert!(validate_download_request(ok_url, "room-watch-0.2.4-setup.exe").is_ok());
        for bad in [
            "http://github.com/Alec-WangLi/room-watch/releases/download/v0.2.4/room-watch-0.2.4-setup.exe",
            "https://github.com/evil/room-watch/releases/download/v0.2.4/room-watch-0.2.4-setup.exe",
            "https://github.com/Alec-WangLi/room-watch/releases/download/../../x-setup.exe",
            "https://example.com/room-watch-0.2.4-setup.exe",
            "",
        ] {
            assert!(validate_download_request(bad, "room-watch-0.2.4-setup.exe").is_err(), "should reject url {bad}");
        }
        for bad_name in ["room-watch-0.2.4.exe", "..\\room-watch-0.2.4-setup.exe", "a/room-watch-0.2.4-setup.exe", "", "x-setup.exe/.."] {
            assert!(validate_download_request(ok_url, bad_name).is_err(), "should reject name {bad_name}");
        }
    }

    #[test]
    fn update_paths_live_under_var_updates_and_state() {
        let root = Path::new("D:/rw-root");
        assert_eq!(update_file_path(root, "room-watch-0.2.4-setup.exe"), root.join("var/updates/room-watch-0.2.4-setup.exe"));
        assert_eq!(relaunch_marker_path(root), root.join("var/state/update_relaunch"));
        let tmp = std::env::temp_dir().join(format!("rw-app-updater-{}-{}", std::process::id(), crate::now_ms()));
        std::fs::create_dir_all(&tmp).unwrap();
        write_relaunch_marker(&tmp, "0.2.3").unwrap();
        let txt = std::fs::read_to_string(relaunch_marker_path(&tmp)).unwrap();
        assert_eq!(txt.trim(), "0.2.3");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn progress_state_machine_blocks_concurrent_downloads() {
        let progress: SharedProgress = Arc::new(Mutex::new(UpdateProgress::default()));
        assert_eq!(progress.lock().unwrap().status, "idle");
        begin_download(&progress, "0.2.4", 200_000).unwrap();
        {
            let p = progress.lock().unwrap();
            assert_eq!(p.status, "downloading");
            assert_eq!(p.version, "0.2.4");
            assert_eq!(p.total, 200_000);
            assert_eq!(p.downloaded, 0);
        }
        let err = begin_download(&progress, "0.2.4", 200_000).unwrap_err();
        assert!(err.contains("正在下载中"), "{err}");
        fail_download(&progress, "网络中断");
        {
            let p = progress.lock().unwrap();
            assert_eq!(p.status, "error");
            assert_eq!(p.error.as_deref(), Some("网络中断"));
        }
        // 出错后可重试
        let tmp = std::env::temp_dir().join(format!("rw-app-dl-{}-{}", std::process::id(), crate::now_ms()));
        std::fs::create_dir_all(&tmp).unwrap();
        begin_download(&progress, "0.2.4", 200_000).unwrap();
        let part = tmp.join("room-watch-0.2.4-setup.exe.part");
        let final_path = tmp.join("room-watch-0.2.4-setup.exe");
        let mut seen: Vec<u64> = Vec::new();
        let n = copy_to_part(Cursor::new(vec![7u8; 200_000]), &part, &progress, |p| seen.push(p.downloaded)).unwrap();
        assert_eq!(n, 200_000);
        assert!(!seen.is_empty() && *seen.last().unwrap() == 200_000, "{seen:?}");
        finalize_download(&part, &final_path, &progress).unwrap();
        assert!(final_path.is_file());
        assert!(!part.exists(), "part 应被 rename");
        let p = progress.lock().unwrap();
        assert_eq!(p.status, "ready");
        assert_eq!(p.downloaded, 200_000);
        assert!((p.percent - 100.0).abs() < 1e-6, "{}", p.percent);
        assert_eq!(p.path, final_path.to_string_lossy().to_string());
        assert_eq!(p.error, None);
        drop(p);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_release_json_builds_update_info() {
        let body = serde_json::json!({
            "tag_name": "v0.2.4",
            "name": "room-watch v0.2.4",
            "body": "修复若干问题\n- 新功能",
            "published_at": "2026-01-02T03:04:05Z",
            "html_url": "https://github.com/Alec-WangLi/room-watch/releases/tag/v0.2.4",
            "assets": [
                {"name": "room-watch-0.2.4-setup.exe", "browser_download_url": "https://github.com/Alec-WangLi/room-watch/releases/download/v0.2.4/room-watch-0.2.4-setup.exe", "size": 12345678},
                {"name": "room-watch-0.2.4-setup.exe.sig", "browser_download_url": "https://github.com/Alec-WangLi/room-watch/releases/download/v0.2.4/room-watch-0.2.4-setup.exe.sig", "size": 100}
            ]
        });
        let info = parse_release_json(&body, "0.2.3").unwrap();
        assert!(info.has_update);
        assert_eq!(info.current_version, "0.2.3");
        assert_eq!(info.latest_version, "0.2.4");
        assert_eq!(info.release_name, "room-watch v0.2.4");
        assert!(info.notes.contains("新功能"));
        assert_eq!(info.published_at, "2026-01-02T03:04:05Z");
        assert!(info.html_url.ends_with("/v0.2.4"));
        assert_eq!(info.asset_name, "room-watch-0.2.4-setup.exe");
        assert_eq!(info.asset_size, 12345678);
        assert!(info.asset_url.contains("/v0.2.4/room-watch-0.2.4-setup.exe"));
        assert_eq!(info.sha256, None);
        // 已是最新
        let same = parse_release_json(&body, "0.2.4").unwrap();
        assert!(!same.has_update);
        // 有更新但缺精确 setup 资产 → 明确 Err；已是最新时缺资产仍可返回 has_update=false
        let no_asset = serde_json::json!({"tag_name": "v0.2.9", "assets": []});
        assert!(parse_release_json(&no_asset, "0.2.3").is_err());
        let same_no_asset = parse_release_json(&no_asset, "0.2.9").unwrap();
        assert!(!same_no_asset.has_update);
        // notes 截断
        let long = serde_json::json!({"tag_name": "v0.2.9", "body": "x".repeat(9000), "assets": [
            {"name": "room-watch-0.2.9-setup.exe", "browser_download_url": "https://github.com/Alec-WangLi/room-watch/releases/download/v0.2.9/room-watch-0.2.9-setup.exe", "size": 10}
        ]});
        let info3 = parse_release_json(&long, "0.2.3").unwrap();
        assert!(info3.notes.chars().count() <= 4001, "{}", info3.notes.chars().count());
        // 非对象 / 缺 tag_name
        assert!(parse_release_json(&serde_json::json!({"assets": []}), "0.2.3").is_err());
        assert!(parse_release_json(&serde_json::json!("nope"), "0.2.3").is_err());
    }

    #[test]
    fn install_requires_ready_state_and_existing_file() {
        let tmp = std::env::temp_dir().join(format!("rw-app-install-{}-{}", std::process::id(), crate::now_ms()));
        std::fs::create_dir_all(&tmp).unwrap();
        let st = AppState::new(tmp.clone()).with_tool_dir(tmp.join("no-tools"));
        assert!(install_update_impl(&st).is_err(), "idle 状态不可安装");
        {
            let mut p = st.update_progress.lock().unwrap();
            p.status = "ready".into();
            p.version = "0.2.4".into();
            p.path = tmp.join("var/updates/missing-setup.exe").to_string_lossy().to_string();
        }
        let err = install_update_impl(&st).unwrap_err();
        assert!(err.contains("不存在") || err.contains("文件"), "{err}");
        assert!(!relaunch_marker_path(&tmp).exists(), "失败不写 marker");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_atom_feed_picks_latest_non_prerelease_and_builds_asset() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <id>tag:github.com,2008:Repository/1/v0.3.0</id>
    <updated>2026-12-27T00:00:00Z</updated>
    <link rel="alternate" type="text/html" href="https://github.com/Alec-WangLi/room-watch/releases/tag/v0.3.0"/>
    <title>v0.3.0 &amp; 修复</title>
    <content type="html">&lt;h2&gt;本次更新&lt;/h2&gt;&lt;p&gt;新增&lt;/p&gt;&lt;ul&gt;&lt;li&gt;条目A&lt;/li&gt;&lt;/ul&gt; &amp; 说明</content>
  </entry>
  <entry>
    <id>tag:github.com,2008:Repository/1/v0.2.0</id>
    <title>v0.2.0</title>
  </entry>
</feed>"#;
        let info = parse_atom_feed(xml, "0.2.6").unwrap();
        assert_eq!(info.latest_version, "0.3.0");
        assert!(info.has_update);
        assert_eq!(info.release_name, "v0.3.0 & 修复");
        assert_eq!(info.asset_name, "room-watch-0.3.0-setup.exe");
        assert_eq!(info.asset_url, "https://github.com/Alec-WangLi/room-watch/releases/download/v0.3.0/room-watch-0.3.0-setup.exe");
        assert_eq!(info.html_url, "https://github.com/Alec-WangLi/room-watch/releases/tag/v0.3.0");
        assert_eq!(info.published_at, "2026-12-27T00:00:00Z");
        assert_eq!(info.sha256, None);
        assert!(info.notes.contains("本次更新") && info.notes.contains("条目A") && info.notes.contains("& 说明"), "{}", info.notes);
        assert!(!info.notes.contains("<"), "{}", info.notes);
        let same = parse_atom_feed(xml, "0.3.0").unwrap();
        assert!(!same.has_update);
        assert!(parse_atom_feed("<feed></feed>", "0.2.6").is_err());
    }

    #[test]
    fn parse_atom_feed_skips_prerelease_entries() {
        let xml = r#"<feed>
  <entry><id>tag:github.com,2008:Repository/1/v0.9.0-beta</id><title>beta</title></entry>
  <entry><id>tag:github.com,2008:Repository/1/v0.2.7</id><title>v0.2.7</title></entry>
</feed>"#;
        let info = parse_atom_feed(xml, "0.2.6").unwrap();
        assert_eq!(info.latest_version, "0.2.7");
        assert_eq!(info.html_url, "https://github.com/Alec-WangLi/room-watch/releases/tag/v0.2.7");
    }
}

// ---------------------------------------------------------------- T7 SHA-256 / layout / NSIS helpers

/// 从 GitHub API 资产 JSON 的 `"digest": "sha256:<64hex>"` 提取小写 hex；非法或缺失返回 None。
pub fn extract_sha256_digest(value: &serde_json::Value) -> Option<String> {
    let s = value.get("digest")?.as_str()?.trim();
    let prefix = s.get(..7)?;
    if !prefix.eq_ignore_ascii_case("sha256:") {
        return None;
    }
    let hex = s.get(7..)?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(hex.to_ascii_lowercase())
}

/// 校验并归一可选 SHA-256 字符串（允许可选 `sha256:` 前缀，要求恰好 64 位 hex），返回小写 hex。
pub fn normalize_expected_sha256(input: &str) -> Result<String, String> {
    let t = input.trim();
    let hex = match t.get(..7).filter(|p| p.eq_ignore_ascii_case("sha256:")) {
        Some(_) => t[7..].trim(),
        None => t,
    };
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("SHA-256 哈希格式不合法（需 64 位十六进制）：{input}"));
    }
    Ok(hex.to_ascii_lowercase())
}

/// 解析 `.sha256` 校验文件文本：支持 `<64hex>  <name>`、`<64hex> *<name>` 与单空格分隔；去 BOM；
/// 若有文件名列（取 basename）必须等于 expected_name；空/多行冲突/长度或格式不对均 Err。
pub fn parse_sha256_text(text: &str, expected_name: &str) -> Result<String, String> {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines: Vec<&str> = body.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    if lines.len() != 1 {
        return Err(format!("SHA-256 校验文件应恰好有 1 行非空内容，实际 {} 行", lines.len()));
    }
    let line = lines[0];
    let split_idx = line.find(|c: char| c.is_whitespace()).unwrap_or(line.len());
    let hex_raw = &line[..split_idx];
    if hex_raw.len() != 64 || !hex_raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("SHA-256 校验文件哈希列须为 64 位十六进制".into());
    }
    let mut rest = line[split_idx..].trim_start();
    if let Some(stripped) = rest.strip_prefix('*') {
        rest = stripped.trim_start();
    }
    let name_part = rest.trim().trim_matches('"');
    if !name_part.is_empty() {
        let base = name_part.rsplit(['/', '\\']).next().unwrap_or(name_part);
        if base != expected_name {
            return Err(format!("校验文件对应文件名 {base} 与待安装包 {expected_name} 不一致，拒绝安装"));
        }
    }
    Ok(hex_raw.to_ascii_lowercase())
}

/// 流式计算文件 SHA-256，返回 64 位小写 hex。
pub fn sha256_file_hex(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let mut file = fs::File::open(path).map_err(|e| format!("打开待校验文件失败 {}：{e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("读取待校验文件失败 {}：{e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

/// 校验文件 SHA-256 与期望 hex（大小写不敏感）一致。
pub fn verify_sha256_file(path: &Path, expected_hex: &str) -> Result<(), String> {
    let expected = normalize_expected_sha256(expected_hex)?;
    let actual = sha256_file_hex(path)?;
    if actual != expected {
        return Err(format!("安装包 SHA-256 哈希校验不一致（期望 {expected}，实际 {actual}），已拒绝安装"));
    }
    Ok(())
}

/// 安装前/改名前校验 `.part`：失败删除该 `.part`、进度置 error，绝不 rename；通过才 finalize_download。
pub fn verify_part_before_finalize(
    part: &Path,
    final_path: &Path,
    expected_hex: &str,
    progress: &SharedProgress,
) -> Result<(), String> {
    match verify_sha256_file(part, expected_hex) {
        Ok(()) => finalize_download(part, final_path, progress),
        Err(e) => {
            let _ = fs::remove_file(part);
            fail_download(progress, &e);
            Err(e)
        }
    }
}

/// 是否安装版程序布局：程序安装目录 `tool_dir` 下存在 `installed.flag`（不是数据根 `state.root`）。
pub fn is_installed_layout(tool_dir: &Path) -> bool {
    tool_dir.join("installed.flag").is_file()
}

/// 构造 NSIS 静默更新参数：保留自定义数据根，恢复期望监控与 marker 重启 UI。
pub fn build_nsis_update_args(root: &Path) -> Result<Vec<String>, String> {
    if root.as_os_str().is_empty() {
        return Err("数据根目录为空，无法构造安装参数".into());
    }
    let raw_s = root.to_string_lossy();
    if raw_s.chars().any(|c| matches!(c, '"' | '\0' | '\r' | '\n')) {
        return Err(format!("数据根目录含非法字符（引号/换行/NUL）：{raw_s}"));
    }
    let abs = if root.is_absolute() {
        root.to_path_buf()
    } else {
        std::env::current_dir().map_err(|e| format!("获取当前目录失败：{e}"))?.join(root)
    };
    let lex = crate::normalize_lexical(&abs).ok_or_else(|| "数据根目录词法规范化失败".to_string())?;
    let mut norm = lex.to_string_lossy().replace('/', "\\");
    if norm.chars().any(|c| matches!(c, '"' | '\0' | '\r' | '\n')) {
        return Err("规范化后的数据根目录含非法字符".into());
    }
    while norm.len() > 1 && (norm.ends_with('\\') || norm.ends_with('/')) {
        let drive_root = norm.len() == 3 && norm.as_bytes().get(1) == Some(&b':');
        let trimmed = norm.trim_end_matches(['\\', '/']);
        let unc_share_root = trimmed.starts_with("\\\\") && trimmed.matches('\\').count() == 2;
        if drive_root || unc_share_root {
            break;
        }
        norm.pop();
    }
    Ok(vec![
        "/S".into(),
        format!("/RWDATAROOT={norm}"),
        "/RWREL=1".into(),
        "/RWINSTALLED=1".into(),
    ])
}

#[cfg(test)]
mod t7_tests {
    use super::*;
    use std::fs;

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rw-t7-upd-{tag}-{}-{}", std::process::id(), crate::now_ms()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn release_json_digest_extraction_and_missing_exact_asset() {
        let hex = "aB".repeat(32);
        let lower = "ab".repeat(32);
        let v: serde_json::Value = serde_json::from_str(&format!(r#"{{
            "tag_name": "v0.3.0",
            "assets": [
                {{"name": "room-watch-0.2.9-setup.exe", "browser_download_url": "https://github.com/Alec-WangLi/room-watch/releases/download/v0.3.0/room-watch-0.2.9-setup.exe", "size": 111}},
                {{"name": "room-watch-0.3.0-setup.exe", "browser_download_url": "https://github.com/Alec-WangLi/room-watch/releases/download/v0.3.0/room-watch-0.3.0-setup.exe", "size": 222, "digest": "sha256:{hex}"}}
            ]
        }}"#)).unwrap();
        let info = parse_release_json(&v, "0.2.10").unwrap();
        assert!(info.has_update);
        assert_eq!(info.asset_name, "room-watch-0.3.0-setup.exe");
        assert_eq!(info.sha256.as_deref(), Some(lower.as_str()));

        for bad_digest in ["sha256:xyz", "md5:0123456789abcdef", "", "0123456789abcdef"] {
            assert_eq!(extract_sha256_digest(&serde_json::json!({"digest": bad_digest})), None, "{bad_digest}");
        }
        assert_eq!(extract_sha256_digest(&serde_json::json!({"digest": format!("SHA256:{hex}")})), Some(lower.clone()));
        assert_eq!(extract_sha256_digest(&serde_json::json!({})), None);

        let no_digest: serde_json::Value = serde_json::json!({"tag_name": "v0.3.1", "assets": [
            {"name": "room-watch-0.3.1-setup.exe", "browser_download_url": "https://github.com/Alec-WangLi/room-watch/releases/download/v0.3.1/room-watch-0.3.1-setup.exe", "size": 5}
        ]});
        let ni = parse_release_json(&no_digest, "0.2.10").unwrap();
        assert!(ni.has_update && ni.sha256.is_none());

        let wrong_only: serde_json::Value = serde_json::json!({"tag_name": "v0.3.2", "assets": [
            {"name": "room-watch-0.3.0-setup.exe", "browser_download_url": "https://github.com/Alec-WangLi/room-watch/releases/download/v0.3.2/room-watch-0.3.0-setup.exe", "size": 5}
        ]});
        let err = parse_release_json(&wrong_only, "0.2.10").unwrap_err();
        assert!(err.contains("精确版本安装包") || err.contains("room-watch-0.3.2-setup.exe"), "{err}");
    }

    #[test]
    fn parse_sha256_text_formats_and_rejections() {
        let hex = "0123456789abcdef".repeat(4);
        let upper = hex.to_uppercase();
        let name = "room-watch-0.3.0-setup.exe";
        for s in [
            format!("{hex}  {name}\n"),
            format!("{hex} *{name}\n"),
            format!("{hex} {name}"),
            format!("\u{feff}{upper}  D:/downloads/{name}\n"),
            format!("{hex}  sub\\dir\\{name}"),
            format!("{hex}"),
        ] {
            assert_eq!(parse_sha256_text(&s, name).unwrap(), hex, "input={s:?}");
        }
        for bad in [
            "".to_string(),
            "   \n\r\n".to_string(),
            format!("{hex}  other-setup.exe"),
            format!("{}  {name}", &hex[..63]),
            format!("{hex}0  {name}"),
            format!("z{}", &hex[1..]),
            format!("{hex}  {name}\n{hex}  {name}\n"),
            format!("{}  {name}\n{}  {name}\n", hex, "f".repeat(64)),
        ] {
            assert!(parse_sha256_text(&bad, name).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn normalize_expected_sha256_rules() {
        let hex = "AB".repeat(32);
        assert_eq!(normalize_expected_sha256(&hex).unwrap(), "ab".repeat(32));
        assert_eq!(normalize_expected_sha256(&format!("  sha256:{}  ", "ab".repeat(32))).unwrap(), "ab".repeat(32));
        for bad in ["", "abcd", &"a".repeat(63), &"a".repeat(65), "sha256:zzzz", "sha256:"] {
            assert!(normalize_expected_sha256(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sha256_file_vectors_and_verify_mismatch() {
        let d = tmp_dir("hash");
        let p = d.join("f.bin");
        fs::write(&p, b"").unwrap();
        assert_eq!(sha256_file_hex(&p).unwrap(), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert!(verify_sha256_file(&p, &"E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855").is_ok());
        fs::write(&p, b"abc").unwrap();
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(sha256_file_hex(&p).unwrap(), abc);
        assert!(verify_sha256_file(&p, abc).is_ok());
        assert!(verify_sha256_file(&p, "bad").is_err());
        fs::write(&p, b"abd").unwrap();
        let err = verify_sha256_file(&p, abc).unwrap_err();
        assert!(err.contains("SHA-256") || err.contains("sha256") || err.contains("哈希"), "{err}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn verify_part_before_finalize_never_promotes_bad_hash() {
        let d = tmp_dir("part");
        let part = d.join("x-setup.exe.part");
        let fin = d.join("x-setup.exe");
        let progress = new_progress();
        begin_download(&progress, "0.3.0", 3).unwrap();
        fs::write(&part, b"abc").unwrap();
        let wrong = "0".repeat(64);
        let _err = verify_part_before_finalize(&part, &fin, &wrong, &progress).unwrap_err();
        assert!(!part.exists(), "校验失败必须删除 .part");
        assert!(!fin.exists(), "校验失败绝不可 rename 正式文件");
        {
            let p = progress.lock().unwrap();
            assert_eq!(p.status, "error");
            assert!(p.error.is_some());
        }

        begin_download(&progress, "0.3.0", 3).unwrap();
        fs::write(&part, b"abc").unwrap();
        verify_part_before_finalize(&part, &fin, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", &progress).unwrap();
        assert!(fin.is_file() && !part.exists());
        assert_eq!(progress.lock().unwrap().status, "ready");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn portable_layout_detect_and_install_rejected() {
        let d = tmp_dir("portable");
        let tool = d.join("tool_dir");
        fs::create_dir_all(&tool).unwrap();
        assert!(!is_installed_layout(&tool));
        fs::write(tool.join("installed.flag"), b"installed=1").unwrap();
        assert!(is_installed_layout(&tool));
        fs::remove_file(tool.join("installed.flag")).unwrap();

        let dummy = d.join("room-watch-0.9.9-setup.exe");
        fs::write(&dummy, b"definitely-not-a-pe-binary").unwrap();
        let st = AppState::new(d.clone()).with_tool_dir(tool.clone());
        {
            let mut p = st.update_progress.lock().unwrap();
            p.status = "ready".into();
            p.path = dummy.to_string_lossy().to_string();
        }
        let err = install_update_impl(&st).unwrap_err();
        assert!(err.contains("绿色便携版") && err.contains("installed.flag"), "{err}");
        assert!(!relaunch_marker_path(&d).exists(), "便携拒绝时不可写 marker");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn build_nsis_update_args_normalizes_and_rejects_quotes() {
        let args = build_nsis_update_args(Path::new("D:\\a b\\中文\\")).unwrap();
        assert_eq!(args, vec!["/S".to_string(), "/RWDATAROOT=D:\\a b\\中文".to_string(), "/RWREL=1".to_string(), "/RWINSTALLED=1".to_string()]);
        let drive = build_nsis_update_args(Path::new("D:\\")).unwrap();
        assert_eq!(drive[1], "/RWDATAROOT=D:\\");
        let fwd = build_nsis_update_args(Path::new("D:/root/sub/")).unwrap();
        assert_eq!(fwd[1], "/RWDATAROOT=D:\\root\\sub");
        for bad in ["D:\\a\"b", "D:\\a\rb", "D:\\a\nb", "D:\\a\0b"] {
            assert!(build_nsis_update_args(Path::new(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn nsis_static_contract_and_bom_crlf() {
        let raw = include_bytes!("../../scripts/installer/room-watch.nsi");
        assert!(raw.starts_with(&[0xEF, 0xBB, 0xBF]), "NSI 必须带 UTF-8 BOM");
        let body = std::str::from_utf8(&raw[3..]).unwrap();
        assert!(!body.replace("\r\n", "").contains('\n'), "NSI 行尾应为 CRLF");
        for needle in [
            "FileFunc.nsh",
            "/RWDATAROOT=",
            "$RW_DATA_ROOT\\var\\state\\update_relaunch",
            "--root \"$RW_DATA_ROOT\"",
            ".onInstFailed",
        ] {
            assert!(body.contains(needle), "NSI 缺少 {needle}");
        }
        assert!(!body.contains("start --if-desired --root \"$LOCALAPPDATA\\room-watch\""), "NSI 不应再硬编码默认 root 恢复监控");
    }

    #[test]
    fn nsis_rwdataroot_fallback_offsets_match_literal_len() {
        let raw = include_bytes!("../../scripts/installer/room-watch.nsi");
        assert!(raw.starts_with(&[0xEF, 0xBB, 0xBF]));
        let body = std::str::from_utf8(&raw[3..]).unwrap();
        assert_eq!("\"/RWDATAROOT=".len(), 13);
        for good in ["IntOp $3 $3 - 13", "StrCpy $5 $0 13 $4", "IntOp $6 $4 + 13"] {
            assert!(body.contains(good), "NSI fallback 缺少正确偏移常量: {good}");
        }
        for bad in ["IntOp $3 $3 - 14", "StrCpy $5 $0 14 $4", "IntOp $6 $4 + 14"] {
            assert!(!body.contains(bad), "NSI fallback 仍残留 off-by-one 常量: {bad}");
        }
    }
}
